//! Provider webhook ingestion (spec 0111, R24–R27).
//!
//! Three properties, and each one is a bug that costs money if it is missing:
//!
//! - **Verified** (R24). An unsigned, mis-signed or stale webhook changes nothing. The
//!   endpoint accepts call-control instructions from the internet; without this it accepts
//!   them from anyone.
//! - **Idempotent** (R25). Providers redeliver. Idempotency here is a `UNIQUE` constraint
//!   on `(provider, provider_event_id)`, **not** an application-level "have we seen this?"
//!   check — two workers processing the same redelivery concurrently would both pass such
//!   a check, and one of them would settle the reservation twice.
//! - **Monotonic** (R26). Events arrive out of business order. The lifecycle function
//!   ([`crate::voip::state::next`]) refuses to go backwards, so a late `ringing` cannot
//!   un-answer a call that is being billed.
//!
//! Everything happens in one transaction: the ledger row, the state change and the
//! settlement commit together or not at all. A crash between them would otherwise leave a
//! call whose credits were released twice, or never.

use chrono::Utc;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use crate::db::Pool;
use crate::telephony::{
    LegId, ProviderEvent, ProviderEventKind, TelephonyProvider, WebhookError, WebhookHeaders,
};
use crate::voip::analysis;
use crate::voip::pricing;
use crate::voip::reservation;
use crate::voip::state::{next, CallEvent, CallState};

/// What ingesting one webhook did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ingest {
    /// Recorded, and the call moved.
    Applied {
        call_id: Uuid,
        before: CallState,
        after: CallState,
    },
    /// Recorded, but the lifecycle did not move — a duplicate of an event we already
    /// applied, one that arrived late, or one that carries information without changing
    /// state (a recording URL, a DTMF digit).
    Recorded { call_id: Uuid, state: CallState },
    /// The provider has sent this exact event id before. Nothing was written.
    Duplicate { call_id: Option<Uuid> },
    /// No call matches this leg. Recorded nowhere and acknowledged anyway: a webhook for a
    /// call that predates this deployment, or one belonging to another environment sharing
    /// the account, must not be retried forever.
    Unknown,
}

/// Verify, record and apply one webhook.
///
/// Returns the verified event alongside the outcome. The caller needs it — the answer
/// event is what starts the media stream — and handing it back is what keeps the signature
/// from being checked twice for one delivery.
pub async fn ingest(
    pool: &Pool,
    provider: &dyn TelephonyProvider,
    headers: &WebhookHeaders,
    body: &[u8],
) -> Result<(Ingest, ProviderEvent), WebhookError> {
    let event = provider.verify_webhook(headers, body, Utc::now())?;
    let outcome = apply(pool, &event)
        .await
        .map_err(|e| WebhookError::Malformed {
            detail: e.to_string(),
        })?;
    Ok((outcome, event))
}

/// The database half, split out so tests can drive it with a constructed event and
/// without a signature.
pub async fn apply(pool: &Pool, event: &ProviderEvent) -> Result<Ingest, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Resolve the call. `client_state` is OUR correlation id and is authoritative; the leg
    // id is the fallback for events that predate us attaching one.
    let call: Option<CallRow> = resolve_call(&mut tx, event).await?;

    let Some((call_id, session_id, status_raw, price_per_min, answered_at, by_minute)) = call
    else {
        // Kept, not dropped: an event for a call we cannot find is either a replay of
        // something that was purged or a call placed outside this system, and "we saw it"
        // is what an audit needs. Only ids and types — no payload, no numbers.
        sqlx::query(
            "INSERT INTO voip_unmatched_events
                (provider, provider_event_id, leg_id, event_type, occurred_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (provider, provider_event_id) DO NOTHING",
        )
        .bind(event.provider)
        .bind(&event.event_id)
        .bind(event.leg_id.as_str())
        .bind(event_type_name(&event.kind))
        .bind(event.occurred_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Ingest::Unknown);
    };

    // The idempotency gate. `ON CONFLICT DO NOTHING RETURNING` yields no row when the
    // event id is already present, and the database — not this code — is what makes that
    // safe under concurrency.
    let inserted = sqlx::query(
        "INSERT INTO voip_provider_events
            (provider, provider_event_id, call_id, leg_id, event_type, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (provider, provider_event_id) DO NOTHING
         RETURNING id",
    )
    .bind(event.provider)
    .bind(&event.event_id)
    .bind(call_id)
    .bind(event.leg_id.as_str())
    .bind(event_type_name(&event.kind))
    .bind(event.occurred_at)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = inserted else {
        // Normal, and its RATIO to accepted events is the signal: a spike means the
        // provider believes we are not acknowledging.
        crate::metrics::record_voip_webhook_duplicate();
        tx.commit().await?;
        return Ok(Ingest::Duplicate {
            call_id: Some(call_id),
        });
    };
    let event_row_id: Uuid = row.get("id");

    let before = CallState::parse(&status_raw).unwrap_or(CallState::Created);
    let lifecycle = lifecycle_event(&event.kind);
    let after = lifecycle.and_then(|e| next(before, e));

    // Information-carrying columns move regardless of whether the lifecycle did: a
    // recording saved after hangup still belongs on the call.
    apply_side_effects(&mut tx, call_id, event).await?;

    let outcome = match after {
        Some(new_state) => {
            let now = Utc::now();
            let answered = if new_state == CallState::Answered && answered_at.is_none() {
                Some(event.occurred_at)
            } else {
                answered_at
            };
            let ended = new_state.is_terminal().then_some(event.occurred_at);
            let duration = match (answered, ended) {
                (Some(a), Some(e)) => Some(pricing::billable_seconds(e - a, by_minute)),
                _ => None,
            };

            sqlx::query(
                "UPDATE voip_calls
                 SET status = $2,
                     answered_at = COALESCE(answered_at, $3),
                     ended_at = COALESCE(ended_at, $4),
                     duration_seconds = COALESCE(duration_seconds, $5),
                     failure_reason = COALESCE(failure_reason, $6),
                     updated_at = $7
                 WHERE id = $1",
            )
            .bind(call_id)
            .bind(new_state.as_str())
            .bind(if new_state == CallState::Answered {
                Some(event.occurred_at)
            } else {
                None
            })
            .bind(ended)
            .bind(duration)
            .bind(hangup_reason(&event.kind))
            .bind(now)
            .execute(&mut *tx)
            .await?;

            match new_state {
                CallState::Answered => {
                    crate::metrics::record_voip_connected();
                    // Post-dial delay: the first thing a recipient notices, and the first
                    // thing a bad international route degrades.
                    if let Some(a) = answered {
                        let started: Option<chrono::DateTime<Utc>> =
                            sqlx::query_scalar("SELECT started_at FROM voip_calls WHERE id = $1")
                                .bind(call_id)
                                .fetch_optional(&mut *tx)
                                .await?
                                .flatten();
                        if let Some(st) = started {
                            let ms = (a - st).num_milliseconds().max(0) as u64;
                            crate::metrics::record_voip_setup_ms(ms);
                        }
                    }
                }
                CallState::Failed => crate::metrics::record_voip_failed(),
                CallState::Bridged => {}
                _ => {}
            }

            if new_state.is_terminal() {
                settle(
                    &mut tx,
                    call_id,
                    session_id,
                    new_state,
                    price_per_min,
                    duration.unwrap_or(0),
                )
                .await?;
            }

            Ingest::Applied {
                call_id,
                before,
                after: new_state,
            }
        }
        None => Ingest::Recorded {
            call_id,
            state: before,
        },
    };

    // Record what the event did, so a lifecycle can be replayed later without having to
    // guess which deliveries were no-ops.
    let after_name = match &outcome {
        Ingest::Applied { after, .. } => after.as_str(),
        _ => before.as_str(),
    };
    sqlx::query(
        "UPDATE voip_provider_events SET state_before = $2, state_after = $3 WHERE id = $1",
    )
    .bind(event_row_id)
    .bind(before.as_str())
    .bind(after_name)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(outcome)
}

/// `(call id, session id, status, quoted price/min, answered_at, network sold per started minute)`.
type CallRow = (
    Uuid,
    Uuid,
    String,
    Option<Decimal>,
    Option<chrono::DateTime<Utc>>,
    bool,
);

async fn resolve_call(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &ProviderEvent,
) -> Result<Option<CallRow>, sqlx::Error> {
    // Our own correlation id first: the provider echoes it back, and it survives a leg
    // being replaced (a redirect, a second leg) in a way the leg id does not.
    if let Some(state) = event.client_state.as_deref() {
        if let Ok(id) = Uuid::parse_str(state) {
            let row = fetch_call(tx, id).await?;
            if row.is_some() {
                // Make sure this leg is recorded against the call, so a later event that
                // arrives without a client_state still resolves.
                sqlx::query(
                    "UPDATE voip_calls
                     SET provider_leg_ids = CASE WHEN $2 = ANY(provider_leg_ids)
                                                 THEN provider_leg_ids
                                                 ELSE array_append(provider_leg_ids, $2) END
                     WHERE id = $1",
                )
                .bind(id)
                .bind(event.leg_id.as_str())
                .execute(&mut **tx)
                .await?;
                return Ok(row);
            }
        }
    }
    fetch_call_by_leg(tx, &event.leg_id).await
}

/// The predicate used to be a `&str` parameter interpolated with `format!`. There was
/// exactly one caller, passing a literal — so the parameter bought no flexibility and
/// cost a function whose signature accepts arbitrary SQL. A reader has to go and check
/// every call site to know it is safe, and the next caller has no reason not to pass
/// something worse. The query is fixed now, so there is nothing to check.
async fn fetch_call(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<Option<CallRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, session_id, status, quoted_price_per_min, answered_at,
                quoted_per_started_minute IS NOT NULL
         FROM voip_calls WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
}

async fn fetch_call_by_leg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    leg: &LegId,
) -> Result<Option<CallRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, session_id, status, quoted_price_per_min, answered_at,
                quoted_per_started_minute IS NOT NULL
         FROM voip_calls WHERE $1 = ANY(provider_leg_ids) FOR UPDATE",
    )
    .bind(leg.as_str())
    .fetch_optional(&mut **tx)
    .await
}

/// Columns that move on information-carrying events, whatever the lifecycle does.
async fn apply_side_effects(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call_id: Uuid,
    event: &ProviderEvent,
) -> Result<(), sqlx::Error> {
    match &event.kind {
        ProviderEventKind::Hangup { .. } => {
            // Why it ended, as the provider said it. COALESCE: the first report wins, so a
            // redelivery or a second leg's hangup cannot overwrite the cause of the first.
            sqlx::query(
                "UPDATE voip_calls
                 SET hangup_cause = COALESCE(hangup_cause, $2),
                     sip_code = COALESCE(sip_code, $3)
                 WHERE id = $1",
            )
            .bind(call_id)
            .bind(event.detail.hangup_cause.as_deref())
            .bind(event.detail.sip_code)
            .execute(&mut **tx)
            .await?;

            // Hung up while the consent question was still open. Nobody agreed, so this is
            // a timeout by another name — terminal, capture off — rather than a `pending`
            // that nothing will ever resolve (the sweep only looks at live calls).
            let abandoned = sqlx::query(
                "UPDATE voip_calls
                    SET consent_status = 'timeout', consent_received_at = now(),
                        consent_method = 'hangup',
                        recording_status = CASE WHEN recording_status = 'pending'
                                                THEN 'none' ELSE recording_status END,
                        transcription_status = CASE WHEN transcription_status = 'live'
                                                    THEN 'none' ELSE transcription_status END
                  WHERE id = $1 AND consent_status = 'pending'",
            )
            .bind(call_id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if abandoned > 0 {
                tracing::info!(%call_id, "recipient hung up before answering the consent question");
            }
        }
        ProviderEventKind::RecordingFailed => {
            // Never downgrade a recording that already landed: a late error for a retried
            // attempt must not erase a file we hold.
            sqlx::query(
                "UPDATE voip_calls
                    SET recording_status = 'failed', recording_error = 'provider_error',
                        updated_at = now()
                  WHERE id = $1 AND recording_status IN ('pending', 'recording')",
            )
            .bind(call_id)
            .execute(&mut **tx)
            .await?;
            tracing::warn!(%call_id, "the provider could not record this call");
        }
        ProviderEventKind::RecordingStarted => {
            sqlx::query(
                "UPDATE voip_calls
                 SET recording_status = 'recording',
                     recording_started_at = COALESCE(recording_started_at, $2)
                 WHERE id = $1",
            )
            .bind(call_id)
            .bind(event.occurred_at)
            .execute(&mut **tx)
            .await?;
        }
        // A recording that lands after hangup is the normal case, not an anomaly: the
        // provider finishes writing the file once the call is over.
        ProviderEventKind::RecordingSaved {
            url, recording_id, ..
        } => {
            // The handle is the point. A phone recording lives on the CARRIER's disk, not
            // in our object storage, and `voip_calls.user_id` is ON DELETE SET NULL — so
            // erasing the caller's account does not cascade this row away. Without an id
            // recorded here, the erased person's recorded voice would outlive them with
            // nothing able to name it. Same failure migration 053 fixed for uploads.
            sqlx::query(
                "UPDATE voip_calls
                 SET recording_status = 'saved',
                     provider_recording_url = NULLIF($2, ''),
                     provider_recording_id = COALESCE($3, provider_recording_id),
                     updated_at = now()
                 WHERE id = $1",
            )
            .bind(call_id)
            .bind(url)
            .bind(recording_id.as_deref())
            .execute(&mut **tx)
            .await?;

            if recording_id.is_none() {
                // Loud on purpose: a recording exists and erasure cannot reach it.
                tracing::error!(
                    %call_id,
                    "recording saved with no provider id — it cannot be deleted by erasure"
                );
                crate::metrics::record_voip_unerasable_recording();
            }
        }
        _ => {}
    }
    Ok(())
}

/// Close the credit hold, in the SAME transaction as the state change.
///
/// Atomic on purpose: a crash between "the call is completed" and "the hold is settled"
/// would leave a finished call still holding the customer's credits. The sweep below can
/// recover that, but only after a delay the customer sees in their balance — so the happy
/// path does not rely on it.
async fn settle(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    call_id: Uuid,
    session_id: Uuid,
    final_state: CallState,
    price_per_min: Option<Decimal>,
    duration_secs: i32,
) -> Result<(), sqlx::Error> {
    // A call that never connected owes nothing, whatever the clock says.
    let credits = if final_state == CallState::Completed {
        // Read here, so no caller can settle a call and forget it. NULL: quoted before the
        // rule, charged by the second as it was quoted.
        let per_started: Option<Decimal> =
            sqlx::query_scalar("SELECT quoted_per_started_minute FROM voip_calls WHERE id = $1")
                .bind(call_id)
                .fetch_one(&mut **tx)
                .await?;
        pricing::credits_ceil(pricing::owed_with_started_minutes(
            price_per_min.unwrap_or(Decimal::ZERO),
            per_started.unwrap_or(Decimal::ZERO),
            duration_secs.max(0) as u64,
        ))
    } else {
        0
    };

    sqlx::query(
        "UPDATE voip_calls SET credits_consumed = $2, customer_charge_usd = $3 WHERE id = $1",
    )
    .bind(call_id)
    .bind(credits)
    .bind(pricing::credits_to_usd(credits))
    .execute(&mut **tx)
    .await?;

    // The reservation module owns the accounting identities; this only decides the amount.
    if final_state == CallState::Completed {
        reservation::settle_tx(tx, call_id, session_id, credits).await?;
    } else {
        reservation::release_tx(tx, call_id, session_id).await?;
    }
    Ok(())
}

/// End a call WE decided is over, billing it for the time it was connected. A hangup webhook
/// that lands afterwards finds it finished and changes nothing.
pub async fn complete_and_settle(pool: &Pool, call_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<(Uuid, Option<Decimal>, i32)> = sqlx::query_as(
        "UPDATE voip_calls
            SET status = 'completed', ring_deadline_at = NULL, updated_at = now(),
                ended_at = COALESCE(ended_at, now()),
                duration_seconds = COALESCE(duration_seconds, (
                    SELECT CASE WHEN quoted_per_started_minute IS NULL THEN FLOOR(s)
                                ELSE CEIL(s) END
                      FROM (SELECT GREATEST(0, EXTRACT(EPOCH FROM
                                (COALESCE(ended_at, now()) - answered_at))) AS s) e)::int, 0)
          WHERE id = $1 AND status NOT IN ('completed', 'failed')
          RETURNING session_id, quoted_price_per_min, duration_seconds",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((session_id, price, seconds)) = row {
        settle(
            &mut tx,
            call_id,
            session_id,
            CallState::Completed,
            price,
            seconds,
        )
        .await?;
    }
    tx.commit().await
}

/// How long before its limit a call is ended. The network is charged per started minute: a
/// call ended just past the limit would pay for one minute more than it was allowed.
const CAP_LEAD_SECS: i64 = 15;

/// End calls that reach their maximum duration, checked often enough that none goes past it.
/// Its own loop: the housekeeping one asks the carrier questions and can take a while.
pub async fn run_duration_reaper(state: crate::AppState, batch: i64) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let (Some(pool), Some(provider)) = (state.pool.as_ref(), state.telephony.as_deref()) else {
            continue;
        };
        match reap_overrunning_calls(pool, provider, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::warn!(count = n, "ended calls at their maximum duration"),
            Err(e) => tracing::error!(error = %e, "voip duration reaper failed"),
        }
    }
}

/// The VoIP housekeeping loop: calls nobody closed, then orphaned holds. Ending calls that
/// reach their limit is [`run_duration_reaper`], which cannot wait for this one.
///
/// Both jobs exist because a webhook is not a guarantee. A provider that never sends the
/// hangup — or a process that died mid-transaction — leaves a call that is live in our
/// records forever, holding the customer's credits and, worse, still being charged for by
/// the carrier. Nothing in the request path can notice that; only a clock can.
pub async fn run_sweep(state: crate::AppState, interval: std::time::Duration, batch: i64) {
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let Some(pool) = state.pool.as_ref() else {
            continue;
        };

        // Numbers whose month is up (spec 0115 R6). Deliberately outside the
        // `telephony` guard: a renewal is a charge against our own ledger and must keep
        // happening even if the provider is momentarily unbuildable.
        if let Some(cfg) = state.config.voip.as_ref() {
            match crate::voip::numbers::renew_due(
                pool,
                state.telephony.as_deref(),
                cfg.number_grace_days,
                batch,
            )
            .await
            {
                Ok((0, 0)) => {}
                Ok((renewed, suspended)) => {
                    tracing::info!(renewed, suspended, "voip number renewals processed")
                }
                Err(e) => tracing::error!("voip number renewal sweep failed: {e}"),
            }
        }

        if let Some(provider) = state.telephony.as_deref() {
            // Regulatory requirements reconcile (spec 0119, design D5/D6). Gated by its
            // own kill switch — never the requirements ROUTES themselves, only the
            // background sweep and the webhook nudge (`inbound_webhook`). Inside the
            // `telephony` guard because it needs a live provider to poll.
            if state
                .config
                .voip
                .as_ref()
                .is_some_and(|cfg| cfg.regulatory_reconcile)
            {
                match crate::voip::regulatory::reconcile_due(pool, provider, batch).await {
                    Ok(summary) if summary.is_empty() => {}
                    Ok(summary) => tracing::info!(?summary, "voip regulatory reconcile"),
                    Err(e) => tracing::error!(error = %e, "voip regulatory reconcile failed"),
                }
                match crate::voip::regulatory::reclaim_stale_groups(pool).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(count = n, "reclaimed stale requirement-group claims"),
                    Err(e) => tracing::error!(error = %e, "voip requirement-group reclaim failed"),
                }
            }

            // Inbound calls nobody came to (spec 0116 R4). Only a clock can notice an
            // absence, which is the same reason `fail_stalled_calls` exists.
            match crate::voip::inbound::sweep_unanswered(&state, pool, provider, batch).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(missed = n, "inbound calls nobody answered"),
                Err(e) => tracing::error!("inbound ring sweep failed: {e}"),
            }

            // A consent gate nobody answered. The carrier's own gather timeout produces an
            // event on some routes and nothing at all on others, and either way the task
            // that opened the gate may be gone — so the deadline is enforced from the row.
            // A grace of twice the gather window absorbs a slow carrier without leaving a
            // call waiting on a key that is never coming.
            match crate::voip::disclosure::time_out_pending_consent(
                &state,
                pool,
                provider,
                (crate::voip::disclosure::GATHER_TIMEOUT_SECS as i64) * 2,
                batch,
            )
            .await
            {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "closed consent gates nobody answered"),
                Err(e) => tracing::error!(error = %e, "voip consent timeout sweep failed"),
            }

            match crate::voip::capture::settle_recordings(pool, provider, batch).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "settled phone recordings"),
                Err(e) => tracing::error!(error = %e, "voip recording settle sweep failed"),
            }
        }

        match fail_stalled_calls(pool, batch).await {
            Ok(ids) if ids.is_empty() => {}
            Ok(ids) => {
                tracing::warn!(
                    count = ids.len(),
                    "failed calls that never left the dialling state"
                );
                // The in-memory half. A parked leg holds the phone peer's room channel, so
                // until it is taken the room cannot be pruned either — one silent provider
                // would otherwise cost a leg, a peer and a room for the life of the
                // process.
                for id in ids {
                    crate::voip::session::reclaim(&state, id);
                }
            }
            Err(e) => tracing::error!(error = %e, "voip stall reaper failed"),
        }

        match close_stuck_ending_calls(pool, batch).await {
            Ok(ids) if ids.is_empty() => {}
            Ok(ids) => {
                tracing::warn!(
                    count = ids.len(),
                    "completed calls whose hangup webhook never arrived"
                );
                for id in ids {
                    crate::voip::session::reclaim(&state, id);
                }
            }
            Err(e) => tracing::error!(error = %e, "voip ending reaper failed"),
        }

        match settle_finished_calls(pool, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::warn!(count = n, "settled credit holds a webhook had left open"),
            Err(e) => tracing::error!(error = %e, "voip settlement sweep failed"),
        }

        // Before the analysis passes: they read the state this one decides.
        match settle_transcripts(pool, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "settled phone transcripts"),
            Err(e) => tracing::error!(error = %e, "voip transcript settle sweep failed"),
        }

        match analysis::settle_ai_tasks(pool, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "settled AI analysis states"),
            Err(e) => tracing::error!(error = %e, "voip ai analysis state sweep failed"),
        }

        match analysis::enqueue_ai_analysis(&state, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "queued AI analysis for finished calls"),
            Err(e) => tracing::error!(error = %e, "voip ai analysis sweep failed"),
        }

        // Never fatal and never blocking: a count and a stable code an alert can match on.
        match report_stuck_states(pool).await {
            Ok(r) => r.log(),
            Err(e) => tracing::error!(error = %e, "voip stuck-state report failed"),
        }

        if let Some(provider) = state.telephony.as_deref() {
            match crate::voip::cost::reconcile_costs(pool, provider, &state.config, batch).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "reconciled calls against provider cost"),
                Err(e) => tracing::error!(error = %e, "voip cost reconcile failed"),
            }
        }
    }
}

/// How many calls are sitting in a state that should have resolved by now.
///
/// Each of these used to be invisible: the call looked fine and the dashboard said
/// "generating" or showed nothing. The sweeps above repair what they can; this names what
/// they left behind, with a stable `code` an alert rule can match on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StuckStates {
    /// Transcript still `live` long after the call ended.
    pub transcript: i64,
    /// AI analysis still waiting or running long after the call ended.
    pub analysis: i64,
    /// A completed call the carrier has not been matched against for hours.
    pub provider_cost_missing: i64,
}

impl StuckStates {
    pub fn is_clean(&self) -> bool {
        *self == Self::default()
    }

    fn log(&self) {
        if self.transcript > 0 {
            tracing::error!(
                code = "voip_stuck_transcript",
                count = self.transcript,
                "calls with a transcript stuck live"
            );
        }
        if self.analysis > 0 {
            tracing::error!(
                code = "voip_stuck_analysis",
                count = self.analysis,
                "calls whose AI analysis never ran"
            );
        }
        if self.provider_cost_missing > 0 {
            tracing::warn!(
                code = "voip_provider_cost_missing",
                count = self.provider_cost_missing,
                "completed calls with no provider cost matched"
            );
        }
    }
}

/// Count calls stuck in each unresolved state. Read-only.
pub async fn report_stuck_states(pool: &Pool) -> Result<StuckStates, sqlx::Error> {
    report_stuck_states_in(pool, None).await
}

/// The same count, optionally narrowed to one organisation.
pub async fn report_stuck_states_in(
    pool: &Pool,
    org_id: Option<Uuid>,
) -> Result<StuckStates, sqlx::Error> {
    let (transcript, analysis, provider_cost_missing): (i64, i64, i64) = sqlx::query_as(
        "SELECT
            count(*) FILTER (WHERE transcription_status = 'live'
                               AND ended_at < now() - interval '30 minutes'),
            count(*) FILTER (WHERE status IN ('completed', 'failed')
                               AND ended_at < now() - interval '1 hour'
                               AND EXISTS (SELECT 1 FROM voip_ai_tasks t
                                            WHERE t.call_id = voip_calls.id
                                              AND t.status IN ('waiting', 'running'))),
            count(*) FILTER (WHERE status = 'completed' AND provider_cost_status IS NULL
                               AND ended_at < now() - interval '3 hours')
           FROM voip_calls
          WHERE ended_at > now() - interval '7 days'
            AND ($1::uuid IS NULL OR org_id = $1)",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await?;
    Ok(StuckStates {
        transcript,
        analysis,
        provider_cost_missing,
    })
}

/// How long after a call ends we keep waiting for speech before saying there was none.
///
/// The last words leave the engine within seconds of the socket closing and are written in
/// batches every few seconds; ninety covers a slow translation of the final sentence. It was
/// fifteen minutes, during which the page claimed a transcript that did not exist.
const TRANSCRIPT_WAIT_SECS: i32 = 90;

/// How long after a call ends the words already stored are considered complete.
const TRANSCRIPT_SETTLE_SECS: i32 = 20;

/// Close the transcript of every finished call with what is TRUE of it.
///
/// The hangup used to flip `live` to `ready` on its own, without looking: a call whose audio
/// never reached an engine read "available" and opened onto nothing. Now the hangup leaves
/// the call at `live` — shown as processing — and this decides, from the rows that exist:
///
/// - speech stored, and the writer has had time to finish → `ready`;
/// - nothing after [`TRANSCRIPT_WAIT_SECS`] → `failed`, `no_speech_captured`;
/// - words that arrive later than that still win, so `failed` can become `ready`. The reverse
///   only corrects a `ready` with nothing behind it.
///
/// It also closes the conversation's session. That normally happens when the last peer leaves
/// the room in memory, which never happens when the phone leaves last or a deploy lands
/// mid-call — and the analysis waits for exactly that stamp.
pub async fn settle_transcripts(pool: &Pool, limit: i64) -> Result<usize, sqlx::Error> {
    let limit = limit.clamp(1, 500);
    let closed = sqlx::query(
        "UPDATE call_sessions s SET ended_at = c.ended_at
           FROM voip_calls c
          WHERE c.session_id = s.id AND s.ended_at IS NULL
            AND c.status IN ('completed', 'failed')
            AND c.ended_at < now() - make_interval(secs => $1)",
    )
    .bind(TRANSCRIPT_WAIT_SECS as f64)
    .execute(pool)
    .await?
    .rows_affected();

    let ready = sqlx::query(
        "UPDATE voip_calls c
            SET transcription_status = 'ready', transcription_reason = NULL, updated_at = now()
          WHERE c.id IN (
                SELECT c2.id FROM voip_calls c2
                 WHERE (c2.transcription_status = 'live'
                        OR (c2.transcription_status = 'failed'
                            AND c2.transcription_reason = 'no_speech_captured'))
                   AND c2.status IN ('completed', 'failed')
                   AND c2.ended_at < now() - make_interval(secs => $1)
                   AND EXISTS (SELECT 1 FROM transcript_events te
                                WHERE te.session_id = c2.session_id
                                  AND te.event_type = 'speech')
                 LIMIT $2)",
    )
    .bind(TRANSCRIPT_SETTLE_SECS as f64)
    .bind(limit)
    .execute(pool)
    .await?
    .rows_affected();

    let empty = sqlx::query(
        "UPDATE voip_calls c
            SET transcription_status = 'failed', transcription_reason = 'no_speech_captured',
                updated_at = now()
          WHERE c.id IN (
                SELECT c2.id FROM voip_calls c2
                 WHERE c2.transcription_status IN ('live', 'ready')
                   -- A rebuild from the recording is given ten minutes; past that its
                   -- process is gone.
                   AND (c2.transcription_reason IS NULL
                        OR (c2.transcription_reason = 'from_recording'
                            AND c2.updated_at < now() - interval '10 minutes'))
                   AND c2.status IN ('completed', 'failed')
                   AND c2.ended_at < now() - make_interval(secs => $1)
                   AND NOT EXISTS (SELECT 1 FROM transcript_events te
                                    WHERE te.session_id = c2.session_id
                                      AND te.event_type = 'speech')
                 LIMIT $2)",
    )
    .bind(TRANSCRIPT_WAIT_SECS as f64)
    .bind(limit)
    .execute(pool)
    .await?
    .rows_affected();
    if empty > 0 {
        tracing::warn!(
            code = "voip_transcript_empty",
            count = empty,
            "calls asked for a transcript and no speech was captured"
        );
    }
    Ok((closed + ready + empty) as usize)
}

/// End calls that have run past the shorter of the org's and the deployment's limit.
///
/// The cap is enforced here rather than on a timer per call: a timer lives in the process
/// that placed the call and dies with it, which is precisely the case the cap exists for.
/// Hanging up is best-effort per leg — the far party may already have gone — and the
/// authoritative state change still arrives as the resulting hangup webhook, so this never
/// races the provider into an inconsistent record.
pub async fn reap_overrunning_calls(
    pool: &Pool,
    provider: &dyn crate::telephony::TelephonyProvider,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    let rows: Vec<(Uuid, Vec<String>)> = sqlx::query_as(
        "SELECT c.id, c.provider_leg_ids
         FROM voip_calls c
         LEFT JOIN voip_org_settings s ON s.org_id = c.org_id
         WHERE c.status IN ('answered', 'bridged', 'ending')
           AND c.answered_at IS NOT NULL
           AND c.answered_at < now() - make_interval(mins => COALESCE(s.max_call_minutes, 60))
                                     + make_interval(secs => $2)
         ORDER BY c.answered_at
         LIMIT $1",
    )
    .bind(limit.clamp(1, 200))
    .bind(CAP_LEAD_SECS as f64)
    .fetch_all(pool)
    .await?;

    let mut ended = 0;
    for (call_id, legs) in rows {
        for leg in legs {
            let _ = provider.hangup(&LegId::new(leg)).await;
        }
        // Recorded now so a provider that never sends the hangup still leaves an honest
        // reason on the row; the state itself moves when the webhook lands.
        sqlx::query(
            "UPDATE voip_calls
             SET status = 'ending',
                 failure_reason = COALESCE(failure_reason, 'max_duration_reached'),
                 updated_at = now()
             WHERE id = $1 AND status IN ('answered', 'bridged')",
        )
        .bind(call_id)
        .execute(pool)
        .await?;
        ended += 1;
    }
    Ok(ended)
}

/// How long a call may sit un-answered before we give up on it.
///
/// Generously longer than any dial timeout: the point is not to race the provider, it is
/// to catch a call the provider never spoke about again.
const STALL_GRACE_SECS: i64 = 600;

/// Fail calls that never got past dialling.
///
/// The failure mode this exists for is quiet and expensive: the provider accepts a dial and
/// then says nothing — no answer, no hangup, no error. The row sits in `dialing` forever.
/// Nothing in the request path can notice, and because a non-terminal call counts towards
/// **every** concurrency cap, one such row permanently consumes a slot. Enough of them and
/// the deployment stops dialling altogether, with no error anywhere that explains why.
///
/// Marking them failed also releases their credit hold on the next pass of the settlement
/// sweep, so the customer's money does not sit stranded behind a provider's silence.
///
/// Returns the ids it failed, because the row is only half the cleanup: a call that never
/// answered still has a phone leg parked in `LiveCalls` and a peer sitting in a room, and
/// neither can be reclaimed from a pool alone.
pub async fn fail_stalled_calls(pool: &Pool, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE voip_calls
         SET status = 'failed',
             failure_reason = COALESCE(failure_reason, 'provider_unavailable'),
             ended_at = COALESCE(ended_at, now()),
             updated_at = now()
         WHERE id IN (
            SELECT id FROM voip_calls
            WHERE status IN ('created', 'dialing', 'ringing')
              AND answered_at IS NULL
              AND started_at < now() - make_interval(secs => $1)
            ORDER BY started_at
            LIMIT $2
         )
         RETURNING id",
    )
    .bind(STALL_GRACE_SECS as f64)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// How long a call may sit in `ending` before we stop waiting for the hangup webhook.
const ENDING_GRACE_SECS: i64 = 180;

/// Close calls stuck in `ending` because the provider's hangup webhook never arrived.
///
/// `ending` means "we asked for the hangup". The state moves on when the provider's
/// `call.hangup` lands; if that delivery is lost, the call stays live in our records for
/// ever — holding a concurrency slot and the customer's credit hold, while the carrier has
/// long since stopped the clock. The call DID connect (`answered_at` is set), so it is
/// completed and billed for the time it was answered, never released for free.
pub async fn close_stuck_ending_calls(pool: &Pool, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
    /// `(call, session, quoted price, answered_at, ending since, per started minute)`.
    type EndingRow = (
        Uuid,
        Uuid,
        Option<Decimal>,
        chrono::DateTime<Utc>,
        chrono::DateTime<Utc>,
        bool,
    );
    let rows: Vec<EndingRow> = sqlx::query_as(
        "SELECT id, session_id, quoted_price_per_min, answered_at, updated_at,
                quoted_per_started_minute IS NOT NULL
           FROM voip_calls
          WHERE status = 'ending' AND answered_at IS NOT NULL
            AND updated_at < now() - make_interval(secs => $1)
          ORDER BY updated_at
          LIMIT $2",
    )
    .bind(ENDING_GRACE_SECS as f64)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;

    let mut closed = Vec::new();
    for (call_id, session_id, price, answered_at, ending_since, by_minute) in rows {
        let mut tx = pool.begin().await?;
        // The call ended when we asked for the hangup (the row has not moved since), not
        // when this sweep noticed: billing to the sweep clock would charge the customer
        // for the grace period and the sweep interval on top of the real call.
        let now = ending_since.max(answered_at);
        let duration = pricing::billable_seconds(now - answered_at, by_minute);
        // Guarded on the state, so a hangup webhook that lands meanwhile wins and this
        // becomes a no-op rather than a second settlement.
        let moved = sqlx::query(
            "UPDATE voip_calls
                SET status = 'completed', ended_at = COALESCE(ended_at, $2),
                    duration_seconds = COALESCE(duration_seconds, $3),
                    hangup_cause = COALESCE(hangup_cause, 'unreported'),
                    updated_at = now()
              WHERE id = $1 AND status = 'ending'",
        )
        .bind(call_id)
        .bind(now)
        .bind(duration)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if moved == 1 {
            settle(
                &mut tx,
                call_id,
                session_id,
                CallState::Completed,
                price,
                duration,
            )
            .await?;
            closed.push(call_id);
        }
        tx.commit().await?;
    }
    Ok(closed)
}

/// Close any hold left open on a call that has already finished.
///
/// A recovery sweep, not the happy path — [`apply`] settles atomically. This exists for
/// the cases the webhook cannot cover: the process died mid-transaction, the hangup
/// webhook never arrived and a reaper ended the call, or a hold was taken for a dial that
/// then failed before any event was recorded. Idempotent, because `reservation::settle`
/// is: running it twice reports the original settlement and moves no money.
pub async fn settle_finished_calls(pool: &Pool, limit: i64) -> Result<usize, sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, i32, String)> = sqlx::query_as(
        "SELECT c.id, c.session_id, c.credits_consumed, c.status
         FROM voip_calls c
         JOIN voip_credit_reservations r ON r.call_id = c.id AND r.state = 'held'
         WHERE c.status IN ('completed', 'failed')
         ORDER BY c.ended_at NULLS LAST
         LIMIT $1",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;

    let mut closed = 0;
    for (call_id, session_id, credits, status) in rows {
        if status == "completed" {
            reservation::settle(pool, call_id, session_id, credits).await?;
        } else {
            reservation::release(pool, call_id, session_id).await?;
        }
        closed += 1;
    }
    Ok(closed)
}

fn lifecycle_event(kind: &ProviderEventKind) -> Option<CallEvent> {
    Some(match kind {
        ProviderEventKind::Initiated => CallEvent::Dialed,
        ProviderEventKind::Ringing => CallEvent::Ringing,
        ProviderEventKind::Answered => CallEvent::Answered,
        ProviderEventKind::MediaStarted => CallEvent::MediaEstablished,
        ProviderEventKind::Hangup { cause } => CallEvent::Hangup {
            reason: Some(*cause),
        },
        // Media stopping, a recording landing, a digit arriving: information, not
        // lifecycle. Recorded, but they move nothing.
        ProviderEventKind::MediaStopped
        | ProviderEventKind::RecordingStarted
        | ProviderEventKind::RecordingFailed
        | ProviderEventKind::RecordingSaved { .. }
        | ProviderEventKind::Dtmf { .. }
        | ProviderEventKind::GatherTimedOut
        | ProviderEventKind::Unhandled { .. } => return None,
        // An incoming call has no lifecycle to move: there is no call row yet. Admission
        // creates one (`inbound::admit`), and the events that follow drive it from there.
        ProviderEventKind::Incoming { .. } => return None,
        // Describes an ORDER, not a call leg — there is no call lifecycle to move at all.
        // `inbound_webhook` reads this kind directly (design D5's nudge); `apply` above
        // never resolves a call for it (`leg_id` is empty) and writes nothing.
        ProviderEventKind::NumberOrderCompleted { .. } => return None,
    })
}

fn hangup_reason(kind: &ProviderEventKind) -> Option<&'static str> {
    match kind {
        ProviderEventKind::Hangup { cause } => Some(cause.as_str()),
        _ => None,
    }
}

fn event_type_name(kind: &ProviderEventKind) -> String {
    match kind {
        ProviderEventKind::Initiated => "initiated".into(),
        ProviderEventKind::Ringing => "ringing".into(),
        ProviderEventKind::Answered => "answered".into(),
        ProviderEventKind::Hangup { .. } => "hangup".into(),
        ProviderEventKind::MediaStarted => "media_started".into(),
        ProviderEventKind::MediaStopped => "media_stopped".into(),
        ProviderEventKind::RecordingStarted => "recording_started".into(),
        ProviderEventKind::RecordingFailed => "recording_failed".into(),
        ProviderEventKind::RecordingSaved { .. } => "recording_saved".into(),
        ProviderEventKind::Dtmf { .. } => "dtmf".into(),
        ProviderEventKind::GatherTimedOut => "gather_timed_out".into(),
        ProviderEventKind::Incoming { .. } => "incoming".into(),
        // Kept verbatim so a renamed provider event shows up in analytics as itself.
        ProviderEventKind::Unhandled { raw_type } => format!("unhandled:{raw_type}"),
        ProviderEventKind::NumberOrderCompleted { .. } => "number_order_completed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telephony::mock::MOCK_ID;
    use crate::voip::state::FailureReason;

    /// One fixture per test, with its own leg id and its own event-id namespace.
    ///
    /// Both matter: `(provider, provider_event_id)` is UNIQUE **globally**, which is the
    /// correct production semantic — a provider event id identifies one delivery, not one
    /// delivery per call — and every fixture shares one database. Fixed ids made tests
    /// resolve each other's calls.
    struct Fx {
        pool: Pool,
        org: Uuid,
        session: Uuid,
        call: Uuid,
        tag: String,
    }

    impl Fx {
        fn leg(&self) -> LegId {
            LegId::new(format!("leg-{}", self.tag))
        }

        fn event(&self, id: &str, kind: ProviderEventKind) -> ProviderEvent {
            ProviderEvent {
                provider: MOCK_ID,
                detail: Default::default(),
                event_id: format!("{}-{id}", self.tag),
                leg_id: self.leg(),
                client_state: None,
                occurred_at: Utc::now(),
                kind,
            }
        }
    }

    /// DB-gated. The database must have **pgvector** — a plain `postgres:16` makes these
    /// skip silently and still print `ok`.
    async fn setup(credits: i32, price: &str) -> Option<Fx> {
        let tag = Uuid::new_v4().simple().to_string();
        let url = std::env::var("DATABASE_URL").ok()?;
        let pool = crate::db::connect(&url).await.ok()?;
        crate::db::migrate(&pool).await.ok()?;

        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'Owner', 0) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@example.test", Uuid::new_v4()))
        .fetch_one(&pool)
        .await
        .unwrap();

        let org: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations (name, slug, owner_id, credits_balance)
             VALUES ('VoIP Co', $1, $2, $3) RETURNING id",
        )
        .bind(format!("voip-{}", Uuid::new_v4().simple()))
        .bind(user)
        .bind(credits)
        .fetch_one(&pool)
        .await
        .unwrap();

        let session = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO call_sessions (id, room, org_id, kind) VALUES ($1, $2, $3, 'phone')",
        )
        .bind(session)
        .bind(format!("ph-{}", Uuid::new_v4().simple()))
        .bind(org)
        .execute(&pool)
        .await
        .unwrap();

        let call: Uuid = sqlx::query_scalar(
            "INSERT INTO voip_calls
                (session_id, org_id, user_id, provider, direction, recipient_e164,
                 recipient_pseudonym, recipient_country, source_language, target_language,
                 engine_id, status, quoted_price_per_min, provider_leg_ids)
             VALUES ($1, $2, $3, 'mock', 'outbound', '+8613800138000', 'abc', 'CN', 'it',
                     'zh', 'standard', 'dialing', $4, ARRAY[$5])
             RETURNING id",
        )
        .bind(session)
        .bind(org)
        .bind(user)
        .bind(price.parse::<Decimal>().unwrap())
        .bind(format!("leg-{tag}"))
        .fetch_one(&pool)
        .await
        .unwrap();

        Some(Fx {
            pool,
            org,
            session,
            call,
            tag,
        })
    }

    async fn status(pool: &Pool, call: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM voip_calls WHERE id = $1")
            .bind(call)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn balance(pool: &Pool, org: Uuid) -> i32 {
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_lifecycle_event_moves_the_call_and_is_recorded() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let out = apply(&f.pool, &f.event("e1", ProviderEventKind::Answered))
            .await
            .unwrap();
        assert_eq!(
            out,
            Ingest::Applied {
                call_id: f.call,
                before: CallState::Dialing,
                after: CallState::Answered
            }
        );
        assert_eq!(status(&f.pool, f.call).await, "answered");

        let answered: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT answered_at FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(answered.is_some(), "answered_at is stamped");
    }

    #[tokio::test]
    async fn a_redelivered_event_writes_nothing_the_second_time() {
        // R25. The provider WILL redeliver. Without the UNIQUE constraint two workers
        // would both apply it and one would settle the reservation twice.
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let e = f.event("dup-1", ProviderEventKind::Answered);
        assert!(matches!(
            apply(&f.pool, &e).await.unwrap(),
            Ingest::Applied { .. }
        ));
        assert_eq!(
            apply(&f.pool, &e).await.unwrap(),
            Ingest::Duplicate {
                call_id: Some(f.call)
            }
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM voip_provider_events WHERE provider_event_id = $1",
        )
        .bind(&e.event_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(rows, 1, "exactly one ledger row");
    }

    #[tokio::test]
    async fn a_late_ringing_cannot_un_answer_a_billed_call() {
        // R26. The regression: `ringing` overtaking `answered` would stop the meter on a
        // call the carrier is charging us for.
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        apply(&f.pool, &f.event("a", ProviderEventKind::Answered))
            .await
            .unwrap();
        let out = apply(&f.pool, &f.event("b", ProviderEventKind::Ringing))
            .await
            .unwrap();
        assert_eq!(
            out,
            Ingest::Recorded {
                call_id: f.call,
                state: CallState::Answered
            }
        );
        assert_eq!(status(&f.pool, f.call).await, "answered");
    }

    #[tokio::test]
    async fn a_recording_that_lands_after_hangup_is_stored_not_rejected() {
        // The normal case: the provider finishes writing the file once the call is over.
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        apply(&f.pool, &f.event("a", ProviderEventKind::Answered))
            .await
            .unwrap();
        apply(
            &f.pool,
            &f.event(
                "h",
                ProviderEventKind::Hangup {
                    cause: FailureReason::Unmapped,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(status(&f.pool, f.call).await, "completed");

        let out = apply(
            &f.pool,
            &f.event(
                "r",
                ProviderEventKind::RecordingSaved {
                    url: "https://x/rec.mp3".into(),
                    recording_id: Some("rec-abc".into()),
                    duration_secs: 42,
                },
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out, Ingest::Recorded { .. }), "{out:?}");
        // The durable handle is the whole reason this event is stored at all: without it
        // the recording outlives every pointer to it and no retention pass can delete it.
        let handle: Option<String> =
            sqlx::query_scalar("SELECT provider_recording_id FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(handle.as_deref(), Some("rec-abc"));

        let rec: String =
            sqlx::query_scalar("SELECT recording_status FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(rec, "saved");
        assert_eq!(
            status(&f.pool, f.call).await,
            "completed",
            "and the call was not resurrected"
        );
    }

    #[tokio::test]
    async fn an_unknown_leg_is_acknowledged_rather_than_retried_forever() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let mut e = f.event("x", ProviderEventKind::Answered);
        e.leg_id = LegId::new(format!("other-env-{}", f.tag));
        assert_eq!(apply(&f.pool, &e).await.unwrap(), Ingest::Unknown);
    }

    #[tokio::test]
    async fn our_correlation_id_resolves_the_call_and_records_the_leg() {
        // client_state survives a leg being replaced in a way the leg id does not.
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let mut e = f.event("cs", ProviderEventKind::Answered);
        let fresh = format!("fresh-{}", f.tag);
        e.leg_id = LegId::new(&fresh);
        e.client_state = Some(f.call.to_string());

        assert!(matches!(
            apply(&f.pool, &e).await.unwrap(),
            Ingest::Applied { .. }
        ));
        let legs: Vec<String> =
            sqlx::query_scalar("SELECT provider_leg_ids FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(legs.contains(&fresh));

        // …and a later event with no client_state now resolves by that leg alone.
        let mut e2 = f.event(
            "cs2",
            ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        );
        e2.leg_id = LegId::new(&fresh);
        assert!(matches!(
            apply(&f.pool, &e2).await.unwrap(),
            Ingest::Applied { .. }
        ));
    }

    #[tokio::test]
    async fn hanging_up_before_answer_fails_the_call_and_refunds_everything() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        reservation::reserve(&f.pool, f.org, f.call, f.session, None, 50)
            .await
            .unwrap();
        assert_eq!(balance(&f.pool, f.org).await, 950);

        apply(
            &f.pool,
            &f.event(
                "h",
                ProviderEventKind::Hangup {
                    cause: FailureReason::Busy,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(status(&f.pool, f.call).await, "failed");
        // Settled in the SAME transaction as the state change, so the refund is already
        // visible — the customer does not watch a stale balance until a sweep runs.
        assert_eq!(
            balance(&f.pool, f.org).await,
            1000,
            "a call nobody answered owes nothing"
        );
        assert!(
            reservation::open_for_call(&f.pool, f.call)
                .await
                .unwrap()
                .is_none(),
            "the recovery sweep has nothing left to do on the happy path"
        );
        let reason: Option<String> =
            sqlx::query_scalar("SELECT failure_reason FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("busy"));
    }

    #[tokio::test]
    async fn a_completed_call_settles_against_its_measured_duration() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        assert_eq!(balance(&f.pool, f.org).await, 700);

        let answered_at = Utc::now() - chrono::Duration::seconds(120);
        let mut a = f.event("a", ProviderEventKind::Answered);
        a.occurred_at = answered_at;
        apply(&f.pool, &a).await.unwrap();

        let mut h = f.event(
            "h",
            ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        );
        h.occurred_at = answered_at + chrono::Duration::seconds(120);
        apply(&f.pool, &h).await.unwrap();

        assert_eq!(status(&f.pool, f.call).await, "completed");
        let (secs, credits): (Option<i32>, i32) = sqlx::query_as(
            "SELECT duration_seconds, credits_consumed FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(secs, Some(120));
        // 2 minutes at $0.60/min = $1.20 = 120 credits.
        assert_eq!(credits, 120);

        settle_finished_calls(&f.pool, 10).await.unwrap();
        assert_eq!(
            balance(&f.pool, f.org).await,
            880,
            "1000 - 120 actually used; the other 180 held came back"
        );
    }

    /// Production, 22 Dec 2026: 31 s to Spain on Standard, billed 60 s by the carrier.
    #[tokio::test]
    async fn the_network_part_is_charged_by_the_started_minute_only_if_quoted_so() {
        for (per_started, elapsed_ms, seconds, credits) in [
            (Some("0.040563"), 31_000, 31, 5),
            (Some("0.040563"), 60_000, 60, 6),
            // Into the second minute by a fraction: the carrier counts two.
            (Some("0.040563"), 60_400, 61, 10),
            // Quoted before the rule existed: by the second, as agreed.
            (None, 31_000, 31, 3),
            (None, 60_400, 60, 6),
        ] {
            let Some(f) = setup(1000, "0.050463").await else {
                eprintln!("skipping — no DATABASE_URL");
                return;
            };
            sqlx::query("UPDATE voip_calls SET quoted_per_started_minute = $2 WHERE id = $1")
                .bind(f.call)
                .bind(per_started.map(|p| p.parse::<Decimal>().unwrap()))
                .execute(&f.pool)
                .await
                .unwrap();
            reservation::reserve(&f.pool, f.org, f.call, f.session, None, 60)
                .await
                .unwrap();
            let answered_at = Utc::now() - chrono::Duration::seconds(120);
            let mut a = f.event("a", ProviderEventKind::Answered);
            a.occurred_at = answered_at;
            apply(&f.pool, &a).await.unwrap();
            let mut h = f.event(
                "h",
                ProviderEventKind::Hangup {
                    cause: FailureReason::Unmapped,
                },
            );
            h.occurred_at = answered_at + chrono::Duration::milliseconds(elapsed_ms);
            apply(&f.pool, &h).await.unwrap();
            let got: (Option<i32>, i32) = sqlx::query_as(
                "SELECT duration_seconds, credits_consumed FROM voip_calls WHERE id = $1",
            )
            .bind(f.call)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(
                got,
                (Some(seconds), credits),
                "{per_started:?} {elapsed_ms} ms"
            );
            assert_eq!(
                balance(&f.pool, f.org).await,
                1000 - i64::from(credits) as i32
            );
        }
    }

    #[tokio::test]
    async fn a_call_is_ended_before_its_limit_starts_another_minute() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let provider =
            crate::telephony::mock::MockTelephonyProvider::new(b"x", chrono::Duration::minutes(5));
        // No settings row: the limit is 60 minutes.
        for (answered_secs_ago, ended) in [(3500, "answered"), (3590, "ending")] {
            sqlx::query(
                "UPDATE voip_calls SET status = 'answered',
                        answered_at = now() - make_interval(secs => $2) WHERE id = $1",
            )
            .bind(f.call)
            .bind(f64::from(answered_secs_ago))
            .execute(&f.pool)
            .await
            .unwrap();
            reap_overrunning_calls(&f.pool, &provider, 200)
                .await
                .unwrap();
            assert_eq!(status(&f.pool, f.call).await, ended);
        }
    }

    #[tokio::test]
    async fn the_providers_reason_for_hanging_up_is_kept_and_the_first_report_wins() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let mut a = f.event("a", ProviderEventKind::Answered);
        a.occurred_at = Utc::now() - chrono::Duration::seconds(10);
        apply(&f.pool, &a).await.unwrap();

        let mut h = f.event(
            "h",
            ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        );
        h.detail = crate::telephony::EventDetail {
            hangup_cause: Some("normal_clearing".into()),
            sip_code: Some(200),
            hangup_source: Some("callee".into()),
        };
        apply(&f.pool, &h).await.unwrap();

        // A later, different report (second leg, late redelivery under a new id).
        let mut h2 = f.event(
            "h2",
            ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        );
        h2.detail = crate::telephony::EventDetail {
            hangup_cause: Some("call_rejected".into()),
            sip_code: Some(603),
            hangup_source: None,
        };
        apply(&f.pool, &h2).await.unwrap();

        let (cause, sip): (Option<String>, Option<i32>) =
            sqlx::query_as("SELECT hangup_cause, sip_code FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(cause.as_deref(), Some("normal_clearing"));
        assert_eq!(sip, Some(200));
    }

    #[tokio::test]
    async fn an_event_for_an_unknown_call_is_recorded_once_and_changes_nothing() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let mut e = f.event("ghost", ProviderEventKind::Answered);
        e.leg_id = LegId::new(format!("nobody-{}", f.tag));
        assert!(matches!(apply(&f.pool, &e).await.unwrap(), Ingest::Unknown));
        assert!(matches!(apply(&f.pool, &e).await.unwrap(), Ingest::Unknown));

        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM voip_unmatched_events WHERE provider_event_id = $1",
        )
        .bind(&e.event_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "a replay is absorbed, not stored twice");
        assert_eq!(
            status(&f.pool, f.call).await,
            "dialing",
            "no other call moved"
        );
    }

    #[tokio::test]
    async fn a_recording_error_is_recorded_but_never_erases_a_recording_we_hold() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query("UPDATE voip_calls SET recording_status = 'recording' WHERE id = $1")
            .bind(f.call)
            .execute(&f.pool)
            .await
            .unwrap();
        apply(&f.pool, &f.event("r1", ProviderEventKind::RecordingFailed))
            .await
            .unwrap();
        let (st, err): (String, Option<String>) = sqlx::query_as(
            "SELECT recording_status, recording_error FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(st, "failed");
        assert_eq!(err.as_deref(), Some("provider_error"));

        // A recording that was saved is never downgraded by a late error.
        sqlx::query("UPDATE voip_calls SET recording_status = 'saved' WHERE id = $1")
            .bind(f.call)
            .execute(&f.pool)
            .await
            .unwrap();
        apply(&f.pool, &f.event("r2", ProviderEventKind::RecordingFailed))
            .await
            .unwrap();
        let st: String =
            sqlx::query_scalar("SELECT recording_status FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(st, "saved");
    }

    /// One line of speech, so the call has a transcript and a concurrent "no transcript" pass
    /// (the sweep is global and the test database is shared) cannot claim it.
    async fn with_speech(f: &Fx) {
        sqlx::query(
            "INSERT INTO transcript_events
                (session_id, event_type, speaker_peer_id, speaker_name, original_text,
                 original_lang, ts)
             VALUES ($1, 'speech', 'p', 'P', 'hello', 'en', now())",
        )
        .bind(f.session)
        .execute(&f.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_call_stuck_in_ending_is_completed_billed_and_settled_exactly_once() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        // Answered 12 minutes ago, hangup requested 10 minutes ago (so a 2-minute call),
        // and the provider's hangup webhook lost. Billing runs to the hangup request, never
        // to this sweep: the 10 silent minutes are not the customer's to pay for.
        sqlx::query(
            "UPDATE voip_calls SET status = 'ending',
                 answered_at = now() - interval '12 minutes',
                 updated_at = now() - interval '10 minutes'
             WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();

        // A wide batch: the database is shared, and the oldest stuck rows go first.
        // Another test's pass may close this row first (the reaper is global and the
        // database shared), so the outcome is asserted, not who produced it.
        close_stuck_ending_calls(&f.pool, 200).await.unwrap();
        assert_eq!(status(&f.pool, f.call).await, "completed");
        let (credits, cause): (i32, Option<String>) =
            sqlx::query_as("SELECT credits_consumed, hangup_cause FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(cause.as_deref(), Some("unreported"));
        // ~2 minutes at $0.60/min: billed, never released for free.
        assert!((115..=125).contains(&credits), "billed {credits}");

        // Second pass: nothing left to close, no second settlement.
        assert!(close_stuck_ending_calls(&f.pool, 200)
            .await
            .unwrap()
            .iter()
            .all(|id| *id != f.call));
        settle_finished_calls(&f.pool, 50).await.unwrap();
        let after = balance(&f.pool, f.org).await;
        settle_finished_calls(&f.pool, 50).await.unwrap();
        assert_eq!(balance(&f.pool, f.org).await, after);
        assert_eq!(after, 1000 - credits);
    }

    #[tokio::test]
    async fn a_call_that_only_just_started_ending_is_left_to_the_webhook() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query(
            "UPDATE voip_calls SET status = 'ending', answered_at = now() - interval '30 seconds',
                 updated_at = now() WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();
        close_stuck_ending_calls(&f.pool, 50).await.unwrap();
        assert_eq!(status(&f.pool, f.call).await, "ending");
    }

    #[tokio::test]
    async fn an_ended_call_is_ready_only_when_somebody_was_heard() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query("UPDATE voip_calls SET transcription_status = 'live' WHERE id = $1")
            .bind(f.call)
            .execute(&f.pool)
            .await
            .unwrap();
        let answered_at = Utc::now() - chrono::Duration::seconds(30);
        let mut a = f.event("a", ProviderEventKind::Answered);
        a.occurred_at = answered_at;
        apply(&f.pool, &a).await.unwrap();
        let live: String =
            sqlx::query_scalar("SELECT transcription_status FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(live, "live", "still transcribing while the call is up");

        let mut h = f.event(
            "h",
            ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        );
        h.occurred_at = answered_at + chrono::Duration::seconds(30);
        apply(&f.pool, &h).await.unwrap();
        let ended: String =
            sqlx::query_scalar("SELECT transcription_status FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        // The hangup alone proves nothing about the words: still processing.
        assert_eq!(ended, "live");

        async fn state(f: &Fx) -> (String, Option<String>, bool) {
            sqlx::query_as(
                "SELECT c.transcription_status, c.transcription_reason, s.ended_at IS NOT NULL
                   FROM voip_calls c JOIN call_sessions s ON s.id = c.session_id
                  WHERE c.id = $1",
            )
            .bind(f.call)
            .fetch_one(&f.pool)
            .await
            .unwrap()
        }
        // Nobody was heard. It says so, and the session is closed though the phone left last.
        sqlx::query("UPDATE voip_calls SET ended_at = now() - interval '3 minutes' WHERE id = $1")
            .bind(f.call)
            .execute(&f.pool)
            .await
            .unwrap();
        settle_transcripts(&f.pool, 500).await.unwrap();
        assert_eq!(
            state(&f).await,
            ("failed".into(), Some("no_speech_captured".into()), true)
        );
        // Words that were only slow to arrive still win.
        with_speech(&f).await;
        settle_transcripts(&f.pool, 500).await.unwrap();
        assert_eq!(state(&f).await, ("ready".into(), None, true));
    }

    #[tokio::test]
    async fn the_settlement_sweep_is_safe_to_run_twice() {
        // It exists precisely to recover from a crash between the state change and the
        // settlement, so running it again must not refund again.
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        apply(
            &f.pool,
            &f.event(
                "h",
                ProviderEventKind::Hangup {
                    cause: FailureReason::NoAnswer,
                },
            ),
        )
        .await
        .unwrap();

        // `apply` already settled it, so there is nothing left to reopen…
        let after_apply = balance(&f.pool, f.org).await;
        assert!(reservation::open_for_call(&f.pool, f.call)
            .await
            .unwrap()
            .is_none());
        // …and running the sweep twice moves no money on this call.
        //
        // Asserted on THIS call's balance rather than on the sweep's return count: the
        // sweep is global and the suite runs in parallel against one database, so a count
        // would be measuring other tests.
        settle_finished_calls(&f.pool, 50).await.unwrap();
        settle_finished_calls(&f.pool, 50).await.unwrap();
        assert_eq!(
            balance(&f.pool, f.org).await,
            after_apply,
            "and moves no money"
        );
    }

    #[tokio::test]
    async fn the_sweep_recovers_a_hold_orphaned_by_a_crash() {
        // The case the sweep actually exists for: the process died between marking the
        // call terminal and settling, or a reaper ended a call whose hangup webhook never
        // arrived. Simulated by taking a hold on a call that is already completed.
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', credits_consumed = 40, \
             ended_at = now() WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();
        reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        assert_eq!(balance(&f.pool, f.org).await, 700);

        // Swept until THIS call's hold is closed, not once with an assertion on the
        // return count. The sweep is global, batched and ordered by `ended_at`, and the
        // suite runs in parallel against one database — so a single batch can fill with
        // other tests' calls before reaching this one, and a count would be measuring
        // them rather than this. Repeating is also what production does: the sweep runs
        // on a timer, and one pass was never the contract. (Same reasoning as
        // `the_settlement_sweep_is_safe_to_run_twice` below.)
        let mut closed = false;
        for _ in 0..10 {
            settle_finished_calls(&f.pool, 500).await.unwrap();
            if reservation::open_for_call(&f.pool, f.call)
                .await
                .unwrap()
                .is_none()
            {
                closed = true;
                break;
            }
        }
        assert!(closed, "the sweep never closed this call's hold");
        assert_eq!(
            balance(&f.pool, f.org).await,
            960,
            "1000 - the 40 credits the call actually consumed"
        );
        assert!(reservation::open_for_call(&f.pool, f.call)
            .await
            .unwrap()
            .is_none());
        // And it does not charge this call again.
        settle_finished_calls(&f.pool, 200).await.unwrap();
        assert_eq!(balance(&f.pool, f.org).await, 960);
    }

    /// A config with VoIP on and the default 20% floor.
    fn reconcile_config() -> crate::config::Config {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        let mut c = crate::config::Config::test_with_billing(&url, "reconcile-secret", 0.0);
        c.voip = Some(crate::config::VoipConfig::test_default());
        c
    }

    #[tokio::test]
    async fn a_call_sold_below_the_floor_is_recorded_and_shouted_about() {
        // R12. The quote is priced from the rate deck; the invoice is priced by what the
        // carrier actually did. The guard is only worth something if somebody compares them.
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let leg = f.leg();
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ended_at = now(),
                 customer_charge_usd = 0.10, credits_consumed = 10 WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();

        let p = crate::telephony::mock::MockTelephonyProvider::default();
        // Cost 0.09 against a charge of 0.10 → 10% margin, under the 20% floor.
        p.set_cdr(
            &leg,
            crate::telephony::Cdr {
                leg_id: leg.clone(),
                billed_seconds: 60,
                cost: "0.09".parse().unwrap(),
                rate_per_minute: None,
                codec: None,
                hangup_cause: None,
            },
        );

        let before = margin_breaches();
        let done = crate::voip::cost::reconcile_costs(&f.pool, &p, &reconcile_config(), 200)
            .await
            .unwrap();
        assert!(done >= 1);

        let (cost, margin): (Option<Decimal>, Option<Decimal>) = sqlx::query_as(
            "SELECT actual_provider_cost_usd, gross_margin FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(cost, Some("0.09".parse().unwrap()));
        assert_eq!(margin, Some("0.100000".parse().unwrap()));

        // The breach is counted, not just logged — it is money.
        assert!(
            margin_breaches() > before,
            "a below-floor settlement must move voip_margin_breaches_total"
        );
    }

    /// Read one counter out of the exposition, so the assertion is about THIS counter
    /// rather than about the whole payload differing (which parallel tests would also
    /// cause, passing for the wrong reason).
    fn margin_breaches() -> u64 {
        crate::metrics::render(0, 0)
            .lines()
            .find_map(|l| l.strip_prefix("voxtranslate_voip_margin_breaches_total "))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn a_provider_that_cannot_report_cost_leaves_the_call_unreconciled() {
        // Never a zero: a zero would show the call at 100% margin, which is a far more
        // confident claim than "we do not know yet".
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ended_at = now(),
                 customer_charge_usd = 0.10 WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();

        // The mock returns None for a leg with no CDR set — "not rated yet".
        let p = crate::telephony::mock::MockTelephonyProvider::default();
        crate::voip::cost::reconcile_costs(&f.pool, &p, &reconcile_config(), 200)
            .await
            .unwrap();

        let cost: Option<Decimal> =
            sqlx::query_scalar("SELECT actual_provider_cost_usd FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(cost, None, "unreconciled, not free");
    }

    #[tokio::test]
    async fn the_event_ledger_records_what_each_delivery_did() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        apply(&f.pool, &f.event("a", ProviderEventKind::Answered))
            .await
            .unwrap();
        apply(&f.pool, &f.event("b", ProviderEventKind::Ringing))
            .await
            .unwrap();

        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT event_type, state_before, state_after FROM voip_provider_events
             WHERE call_id = $1 ORDER BY received_at",
        )
        .bind(f.call)
        .fetch_all(&f.pool)
        .await
        .unwrap();

        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            (
                "answered".into(),
                Some("dialing".into()),
                Some("answered".into())
            )
        );
        // The no-op is recorded AS a no-op, so a replay does not have to guess.
        assert_eq!(
            rows[1],
            (
                "ringing".into(),
                Some("answered".into()),
                Some("answered".into())
            )
        );
    }

    #[tokio::test]
    async fn an_unmodelled_provider_event_is_kept_under_its_own_name() {
        let Some(f) = setup(1000, "0.05").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        apply(
            &f.pool,
            &f.event(
                "u",
                ProviderEventKind::Unhandled {
                    raw_type: "call.machine.detection.ended".into(),
                },
            ),
        )
        .await
        .unwrap();
        let kind: String = sqlx::query_scalar(
            "SELECT event_type FROM voip_provider_events WHERE provider_event_id = $1",
        )
        .bind(format!("{}-u", f.tag))
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(kind, "unhandled:call.machine.detection.ended");
    }
}
