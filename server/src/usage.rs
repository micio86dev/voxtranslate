//! Real-time usage metering for a single speaking session.
//!
//! While a user is actively speaking (an upstream engine session is open), the meter
//! deducts credits every `interval_secs`. It pushes a `balance_update` to the
//! speaker after each charge, warns once with `low_balance` when crossing the
//! threshold, and on exhaustion emits `balance_exhausted` and signals the caller
//! (via `exhaust_tx`) to drop the audio session — the WebRTC call stays up.
//!
//! Guests aren't billed; with `GUEST_MAX_MINUTES` set they get a time cap via
//! [`run_guest_meter`] instead (cumulative across speaking bursts).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rust_decimal::prelude::ToPrimitive;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::rooms::PeerTx;
use uuid::Uuid;

use crate::billing::{usd, BillingError, BillingService};
use crate::protocol::ServerMessage;

/// Who this meter charges and how its per-tick stream count is derived.
#[derive(Clone)]
pub enum MeterScope {
    /// Speaker-pays (spec 0093): bill the speaker while they speak, scaling by the
    /// distinct target languages for per-language engines. Kept for the gated
    /// cutover to listener-pays (spec 0099 §5).
    Speaker {
        speaker_id: String,
        speaker_lang: String,
        /// Bill per distinct target language instead of a flat rate. The Premium
        /// engine opens one paid OpenAI session per language, so a group call
        /// genuinely costs the speaker more — the charge scales with the room.
        scale_by_target_count: bool,
    },
    /// Listener-pays (spec 0099): bill the listener for the active cross-language
    /// sources they are receiving right now, at the listener's own engine rate.
    /// One stream per currently-speaking peer whose language differs from the
    /// listener's — symmetric to the speaker's `scale_by_target_count`. The
    /// listener's language is read LIVE each tick (auto-detect / set_lang can move
    /// it), so only the stable id is stored.
    Listener { listener_id: String },
}

/// Who a metered tick is charged to.
///
/// Two ledgers that never mix: a person's balance is `DECIMAL` USD, an
/// organization's pool is `INTEGER` credits at 100 = $1. The tick computes one
/// cost either way; only the account it lands on differs.
#[derive(Clone)]
pub enum Payer {
    /// The participant themselves, against their own USD balance.
    User { user_id: Uuid, session_id: Uuid },
    /// The organization sponsoring this room, against its credit pool. Nobody
    /// in the room is charged — a B2B host pays for everyone they invited,
    /// guests included, which is exactly why those guests have no time cap.
    Org {
        org_id: Uuid,
        session_id: Option<Uuid>,
    },
}

/// Per-session metering parameters.
#[derive(Clone)]
pub struct MeterConfig {
    pub interval_secs: u64,
    pub rate_per_second: f64,
    pub low_balance_threshold: f64,
    /// When `Some`, the meter derives its per-tick billable stream count from the
    /// live room and skips ticks with nothing to translate.
    pub rooms: Option<std::sync::Arc<crate::rooms::RoomManager>>,
    pub room: String,
    /// Who is billed and how the stream count is computed.
    pub scope: MeterScope,
}

/// How many translation streams to bill for this tick, or `None` to skip the tick
/// entirely (everyone shares the speaker's language → nothing is translated).
/// `scale_per_language` engines (Premium) bill one stream per distinct target
/// language; others bill a single flat stream regardless of fan-out. Pure — for
/// tests. `targets` is the distinct languages present (excluding the speaker by id;
/// `"auto"` is already filtered out by the room).
pub fn billable_streams(
    targets: &[String],
    speaker_lang: &str,
    scale_per_language: bool,
) -> Option<usize> {
    let distinct = targets
        .iter()
        .filter(|t| t.as_str() != speaker_lang)
        .count();
    if distinct == 0 {
        return None;
    }
    Some(if scale_per_language { distinct } else { 1 })
}

/// The cumulative speaking cap that applies to this peer, in seconds.
///
/// The cap exists so anonymous use cannot run up an unbounded bill that nobody
/// owns. Two things therefore lift it, for the same reason: being signed in (the
/// bill has an owner), or being in a room an organization is sponsoring (the
/// customer booked the meeting, invited these people, and is paying for them —
/// capping their guests would be capping the customer's own meeting).
pub fn guest_cap_secs(
    guest_max_minutes: Option<u64>,
    is_guest: bool,
    sponsored: bool,
) -> Option<u64> {
    if !is_guest || sponsored {
        return None;
    }
    guest_max_minutes.map(|m| m.saturating_mul(60))
}

/// Charge whoever is paying for one session. Runs until `cancel` resolves
/// (Stop / disconnect) or the account runs out.
#[allow(clippy::too_many_arguments)] // cohesive per-session metering context
pub async fn run_usage_meter(
    billing: BillingService,
    payer: Payer,
    cfg: MeterConfig,
    out_tx: PeerTx,
    exhaust_tx: UnboundedSender<()>,
    mut cancel: oneshot::Receiver<()>,
) {
    let interval = cfg.interval_secs.max(1);
    let mut ticker = tokio::time::interval(Duration::from_secs(interval));
    ticker.tick().await; // consume the immediate first tick (charge in arrears)
    let mut warned_low = false;
    // Org billing only: the sub-cent tail between ticks. See `CreditAccumulator`.
    let mut org_credits = crate::business::credits::CreditAccumulator::default();

    loop {
        tokio::select! {
            _ = &mut cancel => break,
            _ = ticker.tick() => {
                // Decide how many translation streams to bill. When everyone shares
                // the speaker's language nothing is translated → skip the tick.
                // Premium scales the charge by the number of distinct target
                // languages (one paid OpenAI session each); others bill flat.
                let streams = match cfg.rooms.as_ref() {
                    Some(rooms) => match &cfg.scope {
                        MeterScope::Speaker {
                            speaker_id,
                            speaker_lang,
                            scale_by_target_count,
                        } => {
                            let targets = rooms.get_room_languages(&cfg.room, speaker_id);
                            match billable_streams(&targets, speaker_lang, *scale_by_target_count) {
                                Some(n) => n,
                                None => continue,
                            }
                        }
                        // Listener-pays (spec 0099): bill for the cross-language
                        // sources this listener is receiving right now, using their
                        // LIVE language. None active (or the listener left) → nothing
                        // to translate for them → skip the tick.
                        MeterScope::Listener { listener_id } => {
                            let Some(lang) = rooms.peer_lang(&cfg.room, listener_id) else {
                                continue;
                            };
                            match rooms.active_source_count(&cfg.room, listener_id, &lang) {
                                0 => continue,
                                n => n,
                            }
                        }
                    },
                    None => 1,
                };
                let amount = usd(cfg.rate_per_second * interval as f64 * streams as f64);
                match &payer {
                    Payer::User {
                        user_id,
                        session_id,
                    } => match billing
                        .deduct_usage(*user_id, Some(*session_id), interval as i32, amount)
                        .await
                    {
                        Ok(balance) => {
                            let bal = balance.to_f64().unwrap_or(0.0);
                            let _ =
                                out_tx.send(ServerMessage::BalanceUpdate { balance: bal }.to_json());
                            if !warned_low && bal < cfg.low_balance_threshold {
                                warned_low = true;
                                let _ =
                                    out_tx.send(ServerMessage::LowBalance { balance: bal }.to_json());
                            }
                        }
                        Err(BillingError::InsufficientFunds) => {
                            let _ = out_tx.send(ServerMessage::BalanceExhausted.to_json());
                            let _ = exhaust_tx.send(());
                            break;
                        }
                        Err(e) => {
                            tracing::error!("usage deduct failed: {e}");
                            break;
                        }
                    },
                    // Sponsored room: the org pays. The participant gets no
                    // balance push — it is not their money and not their number
                    // to act on — but the audio still has to stop if the pool
                    // empties, so exhaustion is signalled the same way.
                    Payer::Org {
                        org_id,
                        session_id,
                    } => {
                        let credits = org_credits.take(amount);
                        if credits == 0 {
                            continue; // still under a cent; charge it next tick
                        }
                        match crate::business::credits::deduct_org_credits(
                            billing.pool(),
                            *org_id,
                            credits,
                            "call_translation",
                            *session_id,
                            None,
                            "Sponsored call translation",
                        )
                        .await
                        {
                            Ok(crate::business::credits::OrgCharge::Charged { .. }) => {}
                            Ok(crate::business::credits::OrgCharge::Insufficient { .. }) => {
                                tracing::info!(%org_id, "sponsored room: org credits exhausted");
                                let _ = out_tx.send(ServerMessage::BalanceExhausted.to_json());
                                let _ = exhaust_tx.send(());
                                break;
                            }
                            Err(e) => {
                                tracing::error!("org usage deduct failed: {e}");
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Whether a guest has already used up its cumulative speaking allowance. `false` when no
/// cap applies (signed in, sponsored, or no cap configured). The server asks this before it
/// lets a guest start speaking again, so a client that ignores `balance_exhausted` cannot
/// keep a translation session open or earn a fresh interval by re-starting.
pub fn guest_cap_reached(cap_secs: Option<u64>, spent: Option<&Arc<AtomicU64>>) -> bool {
    match (cap_secs, spent) {
        (Some(cap), Some(spent)) => spent.load(Ordering::SeqCst) >= cap,
        _ => false,
    }
}

/// Cap a guest's cumulative speaking time. `spent` accumulates across speaking
/// bursts; once it reaches `cap_secs` the audio is stopped (no billing).
pub async fn run_guest_meter(
    spent: Arc<AtomicU64>,
    cap_secs: u64,
    interval_secs: u64,
    out_tx: PeerTx,
    exhaust_tx: UnboundedSender<()>,
    mut cancel: oneshot::Receiver<()>,
) {
    let interval = interval_secs.max(1);
    let mut ticker = tokio::time::interval(Duration::from_secs(interval));
    ticker.tick().await;
    // When the current (unfinished) interval began. A guest who stops before every tick and
    // starts again would otherwise never be charged a single second, because time is only
    // added on a full tick.
    let mut interval_began = std::time::Instant::now();

    loop {
        tokio::select! {
            _ = &mut cancel => {
                // Rounded UP: truncating makes every sub-second burst free, and a client
                // that bursts under a second never reaches the cap.
                let partial = interval_began.elapsed().as_millis().div_ceil(1000) as u64;
                spent.fetch_add(partial, Ordering::SeqCst);
                break;
            }
            _ = ticker.tick() => {
                interval_began = std::time::Instant::now();
                let total = spent.fetch_add(interval, Ordering::SeqCst) + interval;
                if total >= cap_secs {
                    let _ = out_tx.send(ServerMessage::BalanceExhausted.to_json());
                    let _ = exhaust_tx.send(());
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_guest_who_stops_before_the_tick_is_still_charged_the_time_spoken() {
        let spent = Arc::new(AtomicU64::new(0));
        let (out_tx, _out_rx, _o) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, _exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        // A long tick, so the guest stops well before the first one.
        let task = tokio::spawn(run_guest_meter(
            spent.clone(),
            600,
            60,
            out_tx,
            exhaust_tx,
            cancel_rx,
        ));
        tokio::time::sleep(Duration::from_millis(2100)).await;
        let _ = cancel_tx.send(());
        task.await.unwrap();
        assert!(
            spent.load(Ordering::SeqCst) >= 2,
            "short bursts must count toward the cap, got {}",
            spent.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn a_guest_cap_is_reached_only_when_one_applies_and_is_used_up() {
        let spent = Arc::new(AtomicU64::new(599));
        assert!(!guest_cap_reached(Some(600), Some(&spent)));
        spent.store(600, Ordering::SeqCst);
        assert!(guest_cap_reached(Some(600), Some(&spent)));
        // No cap (signed in / sponsored / unconfigured) is never "reached".
        assert!(!guest_cap_reached(None, Some(&spent)));
        assert!(!guest_cap_reached(Some(600), None));
    }

    #[test]
    fn billable_streams_flat_vs_per_language() {
        let two = vec!["en".to_string(), "fr".to_string()];
        // All same language as the speaker → nothing to translate → skip.
        assert_eq!(billable_streams(&["it".to_string()], "it", true), None);
        assert_eq!(billable_streams(&[], "it", true), None);
        // Flat engines (Standard) bill one stream regardless of how many targets.
        assert_eq!(billable_streams(&two, "it", false), Some(1));
        // Per-language engines (Premium) bill one stream per distinct target — a
        // group call with two other languages costs 2× a 1:1 call.
        assert_eq!(billable_streams(&two, "it", true), Some(2));
        // The speaker's own language among the targets isn't a billable stream.
        assert_eq!(
            billable_streams(&["it".to_string(), "en".to_string()], "it", true),
            Some(1)
        );
    }

    #[tokio::test]
    async fn guest_meter_stops_at_cap() {
        let spent = Arc::new(AtomicU64::new(0));
        let (out_tx, mut out_rx, _out_overflow) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, mut exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();

        // cap 2s, tick 1s -> exhausts after the second tick.
        tokio::time::timeout(
            Duration::from_secs(5),
            run_guest_meter(spent.clone(), 2, 1, out_tx, exhaust_tx, cancel_rx),
        )
        .await
        .expect("meter should finish at cap");

        assert!(exhaust_rx.try_recv().is_ok(), "exhaust signalled");
        let msg = out_rx.try_recv().expect("a message was sent");
        assert!(msg.contains("balance_exhausted"));
        assert!(spent.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn only_an_unsponsored_guest_is_capped() {
        // A guest in an ordinary room: capped, because nobody owns their bill.
        assert_eq!(guest_cap_secs(Some(10), true, false), Some(600));
        // The same guest in a room a B2B customer is paying for: no cap. Capping
        // them would be capping the customer's own meeting.
        assert_eq!(guest_cap_secs(Some(10), true, true), None);
        // Signed-in users are never capped — they are billed instead.
        assert_eq!(guest_cap_secs(Some(10), false, false), None);
        assert_eq!(guest_cap_secs(Some(10), false, true), None);
        // No cap configured means no cap, sponsored or not.
        assert_eq!(guest_cap_secs(None, true, false), None);
    }

    /// DB-gated: a SPONSORED room charges the organization, not the participant,
    /// and nobody in the room is told a balance — it is not their money. When the
    /// pool runs dry the audio still has to stop, so exhaustion is signalled the
    /// same way it is for a person.
    #[tokio::test]
    async fn org_sponsored_meter_charges_the_pool_and_stops_when_it_empties() {
        use rust_decimal::Decimal;
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let svc = BillingService::new(pool.clone(), Decimal::ZERO);

        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'O', 0) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@x.com", Uuid::new_v4()))
        .fetch_one(&pool)
        .await
        .unwrap();
        // 3 credits = $0.03 in the pool.
        let org: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations (name, slug, owner_id, credits_balance)
             VALUES ('Sponsor Co', $1, $2, 3) RETURNING id",
        )
        .bind(format!("spon-{}", Uuid::new_v4().simple()))
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // The org ledger's `session_id` is a FOREIGN KEY into `call_sessions` —
        // the room-lifetime id — NOT `usage_sessions`. Passing the wrong one does
        // not mislabel the row, it violates the constraint and the charge fails.
        let call_session = Uuid::new_v4();
        sqlx::query("INSERT INTO call_sessions (id, room) VALUES ($1, 'sponsored-room')")
            .bind(call_session)
            .execute(&pool)
            .await
            .unwrap();

        let (out_tx, mut out_rx, _out_overflow) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, mut exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let cfg = MeterConfig {
            interval_secs: 1,
            // $0.02 per 1s tick = 2 credits: the 3-credit pool covers one tick,
            // then cannot cover the next.
            rate_per_second: 0.02,
            low_balance_threshold: 1.0,
            rooms: None,
            room: String::new(),
            scope: MeterScope::Speaker {
                speaker_id: String::new(),
                speaker_lang: String::new(),
                scale_by_target_count: false,
            },
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            run_usage_meter(
                svc,
                Payer::Org {
                    org_id: org,
                    session_id: Some(call_session),
                },
                cfg,
                out_tx,
                exhaust_tx,
                cancel_rx,
            ),
        )
        .await
        .expect("meter finishes when the pool empties");

        let mut msgs = Vec::new();
        while let Ok(m) = out_rx.try_recv() {
            msgs.push(m);
        }
        assert!(
            !msgs.iter().any(|m| m.contains("balance_update")),
            "a participant in a sponsored room is never shown the org's balance"
        );
        assert!(
            msgs.iter().any(|m| m.contains("balance_exhausted")),
            "the audio still has to stop when the sponsor runs out"
        );
        assert!(exhaust_rx.try_recv().is_ok(), "exhaust signalled");

        let left: i32 =
            sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
                .bind(org)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(left, 1, "one 2-credit tick charged, the second refused");

        // The charge lands on the ORG ledger under its own type and points at the
        // call it paid for, so a sponsored meeting is attributable on the invoice
        // rather than an anonymous debit.
        let rows: Vec<(String, i32, Option<Uuid>)> = sqlx::query_as(
            "SELECT type, amount, session_id FROM organization_credits_transactions
             WHERE org_id = $1",
        )
        .bind(org)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![("call_translation".to_string(), -2, Some(call_session))],
            "one signed ledger row for the one affordable tick, linked to the call"
        );
    }

    /// DB-gated regression: the org ledger's `session_id` is a FOREIGN KEY into
    /// `call_sessions`, the room-lifetime id. Handing it a `usage_sessions` id —
    /// a different table, a different uuid — does not mislabel the row, it
    /// violates the constraint, and every tick then fails: the sponsor is charged
    /// NOTHING and the meter gives up. Shipped exactly that way for an hour.
    #[tokio::test]
    async fn a_usage_session_id_is_not_a_call_session_id() {
        use rust_decimal::Decimal;
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let svc = BillingService::new(pool.clone(), Decimal::ZERO);

        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'O', 0) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@x.com", Uuid::new_v4()))
        .fetch_one(&pool)
        .await
        .unwrap();
        let org: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations (name, slug, owner_id, credits_balance)
             VALUES ('Wrong Id Co', $1, $2, 500) RETURNING id",
        )
        .bind(format!("wrong-{}", Uuid::new_v4().simple()))
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // A perfectly valid usage_sessions row — and a perfectly wrong reference.
        let usage_session = svc.create_session(owner, "r", "standard").await.unwrap();

        let charged = crate::business::credits::deduct_org_credits(
            &pool,
            org,
            2,
            "call_translation",
            Some(usage_session),
            None,
            "should not be accepted",
        )
        .await;
        assert!(
            charged.is_err(),
            "a usage_sessions id must be rejected by the call_sessions FK, not \
             silently stored"
        );

        let left: i32 =
            sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
                .bind(org)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            left, 500,
            "and nothing is deducted when the link is invalid"
        );
    }

    /// DB-gated: a billed meter deducts each interval, pushes `balance_update`,
    /// warns once with `low_balance`, and finally `balance_exhausted` + signals.
    /// Uses real 1s intervals (≈3s) with an aggressive rate so the balance drains
    /// in three ticks. Skipped without `DATABASE_URL`.
    #[tokio::test]
    async fn billed_meter_update_low_then_exhaust() {
        use rust_decimal::Decimal;
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let svc = BillingService::new(pool.clone(), Decimal::ZERO);

        let uid: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'M', $3) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@x.com", Uuid::new_v4()))
        .bind(Decimal::new(30, 2)) // 0.30
        .fetch_one(&pool)
        .await
        .unwrap();
        // Tag this session with the Premium engine (spec 0093) — asserted below.
        let sid = svc.create_session(uid, "room-m", "premium").await.unwrap();

        let (out_tx, mut out_rx, _out_overflow) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, mut exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let cfg = MeterConfig {
            interval_secs: 1,
            rate_per_second: 0.125, // 0.125 per 1s tick: 0.30 -> 0.175 -> 0.05 -> exhaust
            low_balance_threshold: 1.0,
            rooms: None,
            room: String::new(),
            scope: MeterScope::Speaker {
                speaker_id: String::new(),
                speaker_lang: String::new(),
                scale_by_target_count: false,
            },
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            run_usage_meter(
                svc,
                Payer::User {
                    user_id: uid,
                    session_id: sid,
                },
                cfg,
                out_tx,
                exhaust_tx,
                cancel_rx,
            ),
        )
        .await
        .expect("meter finishes on exhaust");

        let mut msgs = Vec::new();
        while let Ok(m) = out_rx.try_recv() {
            msgs.push(m);
        }
        assert!(msgs.iter().any(|m| m.contains("balance_update")), "update");
        let lows = msgs.iter().filter(|m| m.contains("low_balance")).count();
        assert_eq!(lows, 1, "low_balance warns exactly once");
        assert!(
            msgs.iter().any(|m| m.contains("balance_exhausted")),
            "exhaust"
        );
        assert!(exhaust_rx.try_recv().is_ok(), "exhaust signalled");

        // Two successful 1s deductions were recorded against the session, and the
        // engine tag (spec 0093) persisted.
        let (secs, cost, balance, engine_id): (i32, Decimal, Decimal, String) = sqlx::query_as(
            "SELECT s.speaking_seconds, s.cost, u.balance, s.engine_id
             FROM usage_sessions s JOIN users u ON u.id = s.user_id
             WHERE s.id = $1",
        )
        .bind(sid)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(secs, 2);
        assert_eq!(cost, Decimal::new(25, 2)); // 0.25
        assert_eq!(balance, Decimal::new(5, 2)); // 0.05, never negative
        assert_eq!(engine_id, "premium"); // tagged at create_session
    }

    /// Listener-pays scope (spec 0099): the meter bills nothing while no source is
    /// speaking, then scales by the active cross-language sources. DB-gated (a real
    /// deduction), so skipped without `DATABASE_URL`. Drives the scale purely from
    /// the room's speaking-state.
    #[tokio::test]
    async fn listener_scope_bills_per_active_source() {
        use crate::rooms::{RoomManager, Visibility};
        use rust_decimal::Decimal;
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let svc = BillingService::new(pool.clone(), Decimal::ZERO);

        // A Premium listener `me` (en) with two cross-language speakers (it, fr).
        let rooms = Arc::new(RoomManager::new());
        let speaking_it = Arc::new(std::sync::atomic::AtomicBool::new(true)); // it speaking
        let speaking_fr = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let peer = |id: &str, lang: &str, sp: Arc<std::sync::atomic::AtomicBool>| {
            let (tx, rx, _o) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
            std::mem::forget(rx);
            crate::rooms::Peer {
                id: id.into(),
                conn: Uuid::new_v4(),
                name: id.into(),
                lang: lang.into(),
                user_id: None,
                engine: "premium".into(),
                avatar_url: None,
                cartesia_voice_id: None,
                tx,
                speaking: sp,
            }
        };
        rooms
            .join(
                "r",
                peer(
                    "me",
                    "en",
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                ),
                Visibility::Private,
            )
            .unwrap();
        rooms
            .join(
                "r",
                peer("itspk", "it", speaking_it.clone()),
                Visibility::Private,
            )
            .unwrap();
        rooms
            .join(
                "r",
                peer("frspk", "fr", speaking_fr.clone()),
                Visibility::Private,
            )
            .unwrap();

        let uid: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'L', $3) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@x.com", Uuid::new_v4()))
        .bind(Decimal::new(100, 2)) // 1.00
        .fetch_one(&pool)
        .await
        .unwrap();
        let sid = svc.create_session(uid, "r", "premium").await.unwrap();

        let (out_tx, _out_rx, _o) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, _exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let cfg = MeterConfig {
            interval_secs: 1,
            rate_per_second: 0.10,
            low_balance_threshold: 0.0,
            rooms: Some(rooms.clone()),
            room: "r".into(),
            scope: MeterScope::Listener {
                listener_id: "me".into(),
            },
        };
        let h = tokio::spawn(run_usage_meter(
            svc,
            Payer::User {
                user_id: uid,
                session_id: sid,
            },
            cfg,
            out_tx,
            exhaust_tx,
            cancel_rx,
        ));

        // One it source speaking for ~1 tick → ~0.10. Let the second speaker join in.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        speaking_fr.store(true, std::sync::atomic::Ordering::Relaxed); // now 2 sources
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let _ = cancel_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;

        // ≥1 tick at 1 source (0.10) + ≥1 tick at 2 sources (0.20) was billed: the
        // balance dropped by at least 0.30 from 1.00. Exact timing is loose, so we
        // assert the per-source scaling held (cost > a single-source-only run).
        let (cost, balance): (Decimal, Decimal) = sqlx::query_as(
            "SELECT s.cost, u.balance FROM usage_sessions s JOIN users u ON u.id = s.user_id WHERE s.id=$1",
        )
        .bind(sid)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            cost >= Decimal::new(30, 2),
            "billed per active source, got {cost}"
        );
        assert!(balance <= Decimal::new(70, 2));
    }

    #[tokio::test]
    async fn guest_meter_cancels_cleanly() {
        let spent = Arc::new(AtomicU64::new(0));
        let (out_tx, _out_rx, _out_overflow) = PeerTx::channel(crate::rooms::OUT_CHANNEL_CAP);
        let (exhaust_tx, mut exhaust_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        let handle = tokio::spawn(run_guest_meter(
            spent, 3600, 1, out_tx, exhaust_tx, cancel_rx,
        ));
        // Cancel before the cap is ever reached.
        drop(cancel_tx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("meter exits on cancel")
            .unwrap();
        assert!(exhaust_rx.try_recv().is_err(), "no exhaust on cancel");
    }
}
