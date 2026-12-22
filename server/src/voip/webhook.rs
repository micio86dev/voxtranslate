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

    let Some((call_id, session_id, status_raw, price_per_min, answered_at)) = call else {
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
                (Some(a), Some(e)) => Some((e - a).num_seconds().max(0) as i32),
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

/// `(call id, session id, status, quoted price/min, answered_at)`.
type CallRow = (
    Uuid,
    Uuid,
    String,
    Option<Decimal>,
    Option<chrono::DateTime<Utc>>,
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
        "SELECT id, session_id, status, quoted_price_per_min, answered_at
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
        "SELECT id, session_id, status, quoted_price_per_min, answered_at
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
        let price = price_per_min.unwrap_or(Decimal::ZERO);
        pricing::settle_credits(price, duration_secs.max(0) as u64)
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

/// The VoIP housekeeping loop: end overrunning calls, then close orphaned holds.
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

            match reap_overrunning_calls(pool, provider, batch).await {
                Ok(0) => {}
                Ok(n) => tracing::warn!(count = n, "ended calls past their maximum duration"),
                Err(e) => tracing::error!(error = %e, "voip duration reaper failed"),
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

        match settle_ai_analysis_state(pool, batch).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "settled AI analysis states"),
            Err(e) => tracing::error!(error = %e, "voip ai analysis state sweep failed"),
        }

        match enqueue_ai_analysis(&state, batch).await {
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
            match reconcile_costs(pool, provider, &state.config, batch).await {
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
    /// AI analysis asked for, never queued, no error recorded, long after the call ended.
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
            count(*) FILTER (WHERE ai_analysis_requested AND ai_analysis_enqueued_at IS NULL
                               AND ai_analysis_error IS NULL AND status IN ('completed', 'failed')
                               AND ended_at < now() - interval '1 hour'),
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

/// Most times an analysis is retried before it is reported as failed.
const AI_MAX_ATTEMPTS: i32 = 3;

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
                   AND c2.transcription_reason IS NULL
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

/// Give every requested analysis an honest end state, in three passes.
///
/// Before this, an analysis that could not run looked exactly like one that had not run
/// YET: the dashboard showed "generating" for ever. A call with nothing to analyse, a job
/// that failed transiently and a job that failed for good are three different facts and the
/// customer is owed the right one.
///
/// 1. **No transcript** — the call ended long enough ago that none is coming (capture was
///    declined, or the engine produced no speech). Recorded as `no_transcript` and the call
///    is stamped so the enqueue sweep stops reconsidering it.
/// 2. **Transient failure** — the model or the platform failed BEFORE any charge (the report
///    deducts credits only after it has generated), so retrying costs the customer nothing.
///    Up to [`AI_MAX_ATTEMPTS`], then it stays failed.
/// 3. **Final failure** — a non-transient error, or retries used up: the job's reason is
///    copied onto the call so the detail page can show it.
pub async fn settle_ai_analysis_state(pool: &Pool, limit: i64) -> Result<usize, sqlx::Error> {
    let limit = limit.clamp(1, 200);
    let mut touched = 0usize;

    let none = sqlx::query(
        "UPDATE voip_calls c
            SET ai_analysis_enqueued_at = COALESCE(c.ai_analysis_enqueued_at, now()),
                ai_analysis_error = 'no_transcript', updated_at = now()
          WHERE c.id IN (
                SELECT c2.id FROM voip_calls c2
                 WHERE c2.ai_analysis_requested AND c2.ai_analysis_enqueued_at IS NULL
                   AND c2.ai_analysis_error IS NULL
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
    touched += none as usize;

    // Transient: re-open the call for the enqueue sweep. The failed job row is reclaimed by
    // `ai::jobs::claim`, which treats a terminal job as free.
    let retried = sqlx::query(
        "UPDATE voip_calls c
            SET ai_analysis_enqueued_at = NULL,
                ai_analysis_attempts = c.ai_analysis_attempts + 1,
                ai_analysis_last_attempt_at = now(), ai_analysis_error = NULL,
                updated_at = now()
          WHERE c.id IN (
                SELECT c2.id FROM voip_calls c2
                  JOIN ai_jobs j ON j.session_id = c2.session_id
                                AND j.feature IN ('report', 'sentiment')
                 WHERE c2.ai_analysis_requested AND c2.ai_analysis_enqueued_at IS NOT NULL
                   AND j.status = 'failed' AND j.error IN ('groq', 'unavailable', 'db')
                   AND c2.ai_analysis_attempts < $1
                   -- Back off: 2, 4, 6 minutes after the last attempt.
                   AND COALESCE(c2.ai_analysis_last_attempt_at, j.updated_at)
                       < now() - make_interval(mins => 2 * (c2.ai_analysis_attempts + 1))
                 LIMIT $2)",
    )
    .bind(AI_MAX_ATTEMPTS)
    .bind(limit)
    .execute(pool)
    .await?
    .rows_affected();
    touched += retried as usize;

    // Final: a failure that will not be retried is written onto the call.
    let failed = sqlx::query(
        "UPDATE voip_calls c
            SET ai_analysis_error = j.error, updated_at = now()
           FROM ai_jobs j
          WHERE j.session_id = c.session_id AND j.feature IN ('report', 'sentiment')
            AND j.status = 'failed' AND c.ai_analysis_requested
            AND c.ai_analysis_enqueued_at IS NOT NULL
            AND c.ai_analysis_error IS DISTINCT FROM j.error
            AND (j.error NOT IN ('groq', 'unavailable', 'db')
                 OR c.ai_analysis_attempts >= $1)",
    )
    .bind(AI_MAX_ATTEMPTS)
    .execute(pool)
    .await?
    .rows_affected();
    touched += failed as usize;

    Ok(touched)
}

/// Enqueue the AI analysis for finished calls whose caller asked for one (spec 0111, R23).
///
/// A sweep rather than a webhook side effect, and that is not a shortcut. The analysis
/// reads the *finished* transcript, and a transcript is finished when the room closes —
/// which happens on a timer (`RoomManager::prune`), not on the carrier's hangup event.
/// Enqueueing from the hangup webhook would routinely summarise a transcript that is still
/// being written.
///
/// It **spends the customer's credits**, so two things are load-bearing. The consent is
/// the tick the caller made at dial time with the price in front of them — there is no
/// second confirmation, because a report nobody asked for twice is worse than one they
/// asked for once. And `ai_analysis_enqueued_at` is stamped when the job is claimed, so a
/// call is considered exactly once even though the sweep runs every minute forever.
pub async fn enqueue_ai_analysis(
    state: &crate::AppState,
    batch: i64,
) -> Result<usize, sqlx::Error> {
    let (Some(pool), Some(svc)) = (state.pool.as_ref(), state.transcripts.as_ref()) else {
        return Ok(0);
    };
    let Some(cfg) = state.config.billing.as_ref() else {
        // No billing configured means no way to charge for it, and generating it free is
        // not a decision a sweep gets to make.
        return Ok(0);
    };

    // `ended_at` on the SESSION, not the call: the call ends when the carrier says so, the
    // transcript ends when the room does. Waiting for the later of the two is what stops
    // this summarising half a conversation.
    let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, bool, bool)> = sqlx::query_as(
        "SELECT c.id, c.session_id, c.user_id, c.source_language,
                c.ai_summary_requested, c.ai_sentiment_requested
         FROM voip_calls c
         JOIN call_sessions s ON s.id = c.session_id
         WHERE c.ai_analysis_requested
           AND c.ai_analysis_enqueued_at IS NULL
           AND c.status IN ('completed', 'failed')
           AND s.ended_at IS NOT NULL
           AND EXISTS (SELECT 1 FROM transcript_events te
                       WHERE te.session_id = c.session_id AND te.event_type = 'speech')
         ORDER BY s.ended_at
         LIMIT $1",
    )
    .bind(batch.clamp(1, 100))
    .fetch_all(pool)
    .await?;

    let mut enqueued = 0usize;
    for (call_id, session_id, user_id, lang, want_summary, want_sentiment) in rows {
        // No account means nobody to charge and nobody to deliver it to. Stamped anyway so
        // the sweep stops reconsidering a row it can never act on.
        let Some(user_id) = user_id else {
            mark_ai_enqueued(pool, call_id).await?;
            continue;
        };

        let export = match svc.export(session_id).await {
            Ok(Some(doc)) if !doc.events.is_empty() => doc,
            // Purged by retention, or empty after all. Either way there is nothing to
            // summarise and nothing to wait for.
            Ok(_) => {
                mark_ai_enqueued(pool, call_id).await?;
                continue;
            }
            Err(e) => {
                tracing::error!(%call_id, error = %e, "transcript export failed; will retry");
                continue;
            }
        };

        let cost = crate::ai::report::report_cost(&cfg.ai, export.session.duration_seconds);
        let params_key = format!("md\u{1f}{lang}\u{1f}");

        // Stamped BEFORE the claim. A crash between the two costs the customer a report
        // they paid nothing for; the other order costs them a second charge on every sweep
        // until the process stops crashing.
        mark_ai_enqueued(pool, call_id).await?;

        // Only the half that was asked for. The checkbox used to be one switch and ran both;
        // now a summary alone is a summary alone, and nothing is charged for a sentiment read
        // nobody opted into.
        let report_claim = if want_summary {
            crate::ai::jobs::claim(pool, session_id, user_id, "report", &params_key).await
        } else {
            Ok(crate::ai::jobs::Claim::AlreadyRunning(Uuid::nil()))
        };
        match report_claim {
            Ok(crate::ai::jobs::Claim::Owned(job_id)) => {
                let st = state.clone();
                let p = pool.clone();
                let lang = lang.clone();
                tokio::spawn(crate::ai::jobs::run(p.clone(), job_id, async move {
                    crate::api::run_report_inner(
                        st,
                        session_id,
                        user_id,
                        export,
                        cost,
                        "md".to_string(),
                        lang,
                        None,
                    )
                    .await
                }));
                enqueued += 1;
            }
            // Someone opened the call and pressed the button first. Theirs is the same
            // report; charging for a second one would be charging twice for one thing.
            Ok(crate::ai::jobs::Claim::AlreadyRunning(_)) => {}
            Err(e) => tracing::error!(%call_id, error = %e, "ai analysis claim failed"),
        }

        // Owner decision (1.58.5): "AI summary + sentiment" must produce BOTH — before
        // this, only the report above ever ran, and the checkbox silently dropped its
        // other half. Reuses `ai::sentiment`'s own cost function and background body (the
        // same ones `POST /api/sessions/{id}/sentiment` uses) rather than a second pricing
        // path to drift out of sync with the first. Re-exports the transcript here rather
        // than cloning `export` above (`TranscriptExport` isn't `Clone`) — cheap on a sweep
        // that runs once a minute, and it is exactly what the manual endpoint does too.
        //
        // TEXT-ONLY (AI Act, docs/ai-act-realtime-audio-exemption.md): this export is the
        // transcript's text, the very same shape the report job just read — never audio.
        let sentiment_source = if want_sentiment {
            svc.export(session_id).await
        } else {
            Ok(None)
        };
        match sentiment_source {
            Ok(Some(sentiment_export)) if !sentiment_export.events.is_empty() => {
                // Same cache-then-charge contract `sentiment_generate` enforces: a call
                // whose sentiment was already produced (e.g. requested manually before
                // this sweep tick ran) must not be billed a second time just because the
                // sweep also asked for it. `ai_analysis_enqueued_at` above already makes
                // the SWEEP itself run this exactly once per call; this guards the other
                // half — a manual request racing ahead of it.
                //
                // The lookup fails CLOSED: if it errors (pool exhausted, query timeout) we
                // cannot tell "not analyzed yet" from "already analyzed", and guessing the
                // former is exactly how a second charge would slip through. Skip instead.
                let already_analyzed =
                    match crate::ai::sentiment::get_sentiment(pool, session_id).await {
                        Ok(existing) => existing.is_some(),
                        Err(e) => {
                            tracing::error!(
                                %call_id,
                                error = %e,
                                "sentiment cache lookup failed; not charging for a second analysis"
                            );
                            true
                        }
                    };
                if !already_analyzed {
                    let sentiment_cost = crate::ai::sentiment::sentiment_cost(
                        &cfg.ai,
                        sentiment_export.session.participants.len(),
                        sentiment_export.session.duration_seconds,
                    );
                    match crate::ai::jobs::claim(pool, session_id, user_id, "sentiment", "").await {
                        Ok(crate::ai::jobs::Claim::Owned(job_id)) => {
                            let st = state.clone();
                            let p = pool.clone();
                            tokio::spawn(crate::ai::jobs::run(p.clone(), job_id, async move {
                                crate::api::run_sentiment_inner(
                                    st,
                                    session_id,
                                    user_id,
                                    sentiment_export,
                                    sentiment_cost,
                                )
                                .await
                            }));
                        }
                        Ok(crate::ai::jobs::Claim::AlreadyRunning(_)) => {}
                        Err(e) => {
                            tracing::error!(%call_id, error = %e, "ai sentiment claim failed")
                        }
                    }
                }
            }
            Ok(_) => {} // purged, or truly empty — nothing to analyze.
            Err(e) => {
                tracing::error!(%call_id, error = %e, "sentiment transcript export failed")
            }
        }
    }
    Ok(enqueued)
}

async fn mark_ai_enqueued(pool: &Pool, call_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE voip_calls SET ai_analysis_enqueued_at = now(), updated_at = now()
         WHERE id = $1 AND ai_analysis_enqueued_at IS NULL",
    )
    .bind(call_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record what a finished call actually cost us, and shout if we sold it below the floor.
///
/// R12. The margin guard is only worth anything if somebody checks the *realised* number:
/// pricing proves the quote respects the floor, but the quote is built from the rate deck,
/// and the invoice is built from what the carrier actually did.
///
/// **This is a no-op with Telnyx today.** That provider rates asynchronously through batched
/// usage reports and its adapter reports per-leg CDR as `Unsupported` rather than inventing
/// a zero — so affected calls stay `actual_provider_cost_usd IS NULL`, which reads as
/// *unreconciled* rather than as profitable. The path is wired and tested against the mock
/// so that the day the usage report lands, the alarm already exists.
pub async fn reconcile_costs(
    pool: &Pool,
    provider: &dyn crate::telephony::TelephonyProvider,
    config: &crate::config::Config,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    let Some(voip) = config.voip.as_ref() else {
        return Ok(0);
    };
    let Ok(margin) = pricing::MarginPolicy::new(
        pricing::usd_from_config(voip.min_gross_margin),
        pricing::usd_from_config(voip.cost_safety_buffer),
    ) else {
        return Ok(0);
    };

    let rows: Vec<(Uuid, Vec<String>, Option<Decimal>)> = sqlx::query_as(
        "SELECT id, provider_leg_ids, customer_charge_usd
         FROM voip_calls
         WHERE status = 'completed'
           AND actual_provider_cost_usd IS NULL
           AND ended_at IS NOT NULL
           AND ended_at > now() - interval '7 days'
         ORDER BY ended_at DESC
         LIMIT $1",
    )
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;

    let mut done = 0;
    for (call_id, legs, charged) in rows {
        let mut cost = Decimal::ZERO;
        let mut any = false;
        for leg in &legs {
            match provider.fetch_cdr(&LegId::new(leg.clone())).await {
                Ok(Some(cdr)) => {
                    cost += cdr.cost;
                    any = true;
                }
                // Not rated yet is the normal state for a minute or two after hangup.
                Ok(None) => {}
                // The provider cannot tell us at all. Leave the row unreconciled rather
                // than writing a zero that would read as "this call was free".
                Err(e) => {
                    // Say so on the calls themselves, once they are old enough that "not
                    // rated yet" no longer explains the gap, so a finance reader sees an
                    // open item with a reason instead of a blank. Never a cost.
                    sqlx::query(
                        "UPDATE voip_calls
                            SET provider_cost_status = 'unavailable',
                                provider_cost_reason = 'provider_cost_not_exposed'
                          WHERE status = 'completed' AND actual_provider_cost_usd IS NULL
                            AND ended_at < now() - interval '1 hour'
                            AND provider_cost_status IS DISTINCT FROM 'unavailable'",
                    )
                    .execute(pool)
                    .await?;
                    tracing::debug!(error = %e, "provider cannot report per-call cost");
                    return Ok(done);
                }
            }
        }
        if !any {
            continue;
        }

        let charge = charged.unwrap_or(Decimal::ZERO);
        let realised = pricing::realised_margin(charge, cost);
        sqlx::query(
            "UPDATE voip_calls
             SET actual_provider_cost_usd = $2, gross_margin = $3, updated_at = now(),
                 provider_cost_status = 'reconciled', provider_cost_reason = NULL
             WHERE id = $1",
        )
        .bind(call_id)
        .bind(cost)
        .bind(realised)
        .execute(pool)
        .await?;

        if !margin.is_respected(charge, cost) {
            // Never absorbed quietly: a call sold below the floor is a pricing fact
            // somebody has to see. The call id is safe to log; the number is not, and is
            // not here.
            crate::metrics::record_voip_margin_breach();
            tracing::error!(
                %call_id,
                charged = %charge,
                cost = %cost,
                realised = ?realised,
                floor = %margin.min_gross_margin(),
                "translated call settled BELOW the configured gross-margin floor"
            );
        }
        done += 1;
    }
    Ok(done)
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
         ORDER BY c.answered_at
         LIMIT $1",
    )
    .bind(limit.clamp(1, 200))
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
    /// `(call, session, quoted price, answered_at, ending since)`.
    type EndingRow = (
        Uuid,
        Uuid,
        Option<Decimal>,
        chrono::DateTime<Utc>,
        chrono::DateTime<Utc>,
    );
    let rows: Vec<EndingRow> = sqlx::query_as(
        "SELECT id, session_id, quoted_price_per_min, answered_at, updated_at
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
    for (call_id, session_id, price, answered_at, ending_since) in rows {
        let mut tx = pool.begin().await?;
        // The call ended when we asked for the hangup (the row has not moved since), not
        // when this sweep noticed: billing to the sweep clock would charge the customer
        // for the grace period and the sweep interval on top of the real call.
        let now = ending_since.max(answered_at);
        let duration = (now - answered_at).num_seconds().max(0) as i32;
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

    /// A finished call that asked for an analysis, for the settle-state tests.
    async fn finished_with_analysis(f: &Fx, minutes_ago: i32) {
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ai_analysis_requested = TRUE,
                 transcription_status = 'ready',
                 ended_at = now() - make_interval(mins => $2) WHERE id = $1",
        )
        .bind(f.call)
        .bind(minutes_ago)
        .execute(&f.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_analysis_with_nothing_to_analyse_ends_as_no_transcript_not_as_pending() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        // Too soon: a transcript may still be arriving.
        finished_with_analysis(&f, 0).await;
        settle_ai_analysis_state(&f.pool, 200).await.unwrap();
        let e: Option<String> =
            sqlx::query_scalar("SELECT ai_analysis_error FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(e, None);

        finished_with_analysis(&f, 30).await;
        settle_transcripts(&f.pool, 500).await.unwrap();
        settle_ai_analysis_state(&f.pool, 200).await.unwrap();
        let (e, enq, ts, tr): (
            Option<String>,
            Option<chrono::DateTime<Utc>>,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT ai_analysis_error, ai_analysis_enqueued_at, transcription_status,
                        transcription_reason FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(e.as_deref(), Some("no_transcript"));
        assert!(
            enq.is_some(),
            "stamped so the enqueue sweep stops looking at it"
        );
        // And the transcript that "finished" with no speech says so.
        assert_eq!(ts, "failed");
        assert_eq!(tr.as_deref(), Some("no_speech_captured"));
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

    async fn failed_job(f: &Fx, error: &str) {
        let user: Uuid = sqlx::query_scalar("SELECT user_id FROM voip_calls WHERE id = $1")
            .bind(f.call)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO ai_jobs (session_id, user_id, feature, params_key, status, error,
                                  updated_at)
             VALUES ($1, $2, 'report', 'md', 'failed', $3, now() - interval '1 hour')
             ON CONFLICT (session_id, feature, params_key)
             DO UPDATE SET status = 'failed', error = $3, updated_at = now() - interval '1 hour'",
        )
        .bind(f.session)
        .bind(user)
        .bind(error)
        .execute(&f.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_transient_analysis_failure_is_retried_a_bounded_number_of_times_then_reported() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ai_analysis_requested = TRUE,
                 ai_analysis_enqueued_at = now() - interval '2 hours', ended_at = now() - interval '2 hours'
             WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();
        with_speech(&f).await;
        failed_job(&f, "groq").await;

        // Attempt 1: re-opened for the enqueue sweep, error cleared.
        settle_ai_analysis_state(&f.pool, 200).await.unwrap();
        let (n, enq): (i32, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
            "SELECT ai_analysis_attempts, ai_analysis_enqueued_at FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        // At least once: the sweep is global and the database is shared, so a concurrent
        // test's pass may have run it too. What matters is that it was re-opened.
        assert!(n >= 1, "attempts {n}");
        assert!(enq.is_none(), "re-opened so the sweep claims the job again");

        // The sweep ran and failed again, three times over: no more retries, and the
        // reason is on the call.
        sqlx::query(
            "UPDATE voip_calls SET ai_analysis_attempts = 3,
                 ai_analysis_enqueued_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();
        failed_job(&f, "groq").await;
        settle_ai_analysis_state(&f.pool, 200).await.unwrap();
        let (n, e): (i32, Option<String>) = sqlx::query_as(
            "SELECT ai_analysis_attempts, ai_analysis_error FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(n, 3, "bounded");
        assert_eq!(e.as_deref(), Some("groq"));
    }

    #[tokio::test]
    async fn a_failure_that_is_not_transient_is_reported_at_once_and_never_retried() {
        let Some(f) = setup(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ai_analysis_requested = TRUE,
                 ai_analysis_enqueued_at = now() - interval '2 hours', ended_at = now() - interval '2 hours'
             WHERE id = $1",
        )
        .bind(f.call)
        .execute(&f.pool)
        .await
        .unwrap();
        with_speech(&f).await;
        failed_job(&f, "insufficient_credits").await;
        settle_ai_analysis_state(&f.pool, 200).await.unwrap();
        let (n, e): (i32, Option<String>) = sqlx::query_as(
            "SELECT ai_analysis_attempts, ai_analysis_error FROM voip_calls WHERE id = $1",
        )
        .bind(f.call)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(n, 0);
        assert_eq!(e.as_deref(), Some("insufficient_credits"));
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
                codec: None,
                hangup_cause: None,
            },
        );

        let before = margin_breaches();
        let done = reconcile_costs(&f.pool, &p, &reconcile_config(), 50)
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
        reconcile_costs(&f.pool, &p, &reconcile_config(), 50)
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
