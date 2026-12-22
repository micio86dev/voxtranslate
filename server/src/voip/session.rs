//! Attaching a telephone to a room (spec 0111, D3, R14–R18).
//!
//! This is the join between two things that were built separately: the room, which already
//! knows how to translate between peers, and the media bridge, which already knows how to
//! turn phone audio into engine audio. What was missing is that they happen at different
//! times.
//!
//! The room and its phone peer are created when the call is **dialled**. The media socket
//! arrives later — after the far end answers, from the provider's network, on a connection
//! that carries no session of ours. So the pieces the socket will need are parked here in
//! between, keyed by call id, and the ticket in the URL is what proves a connection may
//! claim them.
//!
//! ## Why an in-memory registry is right here, and where its limit is
//!
//! A live media socket is inherently attached to one process: it is a stream, not a record.
//! If the process dies the socket dies, on any architecture. What must survive a restart is
//! the call's *state and money*, and that is in Postgres — R27 is about the record, not the
//! stream.
//!
//! The real constraint is different and it is inherited, not introduced: **rooms are
//! in-memory per instance** across the whole product, so the media socket has to reach the
//! same instance that holds the call's room. Today the deployment is single-replica
//! (`docs/gdpr-readiness-2026-09.md` §1 says so), which is why this works. When rooms
//! become distributed, this registry moves with them — and that sentence is here so the
//! coupling is found by reading rather than by an outage.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

use crate::db::Pool;
use crate::deepgram::SpeakerCtx;
use crate::engine::{EngineRegistry, SessionDeps, SessionOutcome, TranslationEngine};
use crate::rooms::{Peer, PeerTx, Visibility, OUT_CHANNEL_CAP, PHONE_PEER_ID_PREFIX};
use crate::telephony::MediaCodec;
use crate::voip::media::{self, BridgeHandles, Leg};
use crate::voip::service;
use crate::voip::state::FailureReason;

/// The name shown for the telephone participant in the room and the transcript.
///
/// Deliberately not the number: the room's peer list reaches every participant and the
/// transcript is exported. The number lives on `voip_calls`, behind authorisation.
pub const PHONE_PEER_NAME: &str = "Phone";

/// Everything the media socket will need, parked between dial and connect.
pub struct PendingLeg {
    pub call_id: Uuid,
    /// The `call_sessions` row, so the transcript lands against the same session as every
    /// other kind of call.
    pub session_id: Uuid,
    pub org_id: Uuid,
    pub user_id: Option<Uuid>,
    pub room: String,
    pub peer_id: String,
    pub conn: Uuid,
    pub engine_id: String,
    /// What the telephone SPEAKS — the recipient's language. The engine translates out of
    /// this into the room's other languages, which is the caller's.
    pub phone_language: String,
    /// What the operator speaks, when the call knows it. `None` for an inbound call nobody
    /// has answered: both language columns hold the CALLER's language there.
    pub operator_language: Option<String>,
    /// The phone peer's room channel. Everything the room sends this peer arrives here;
    /// [`media::pump`] keeps the one message a telephone can render.
    pub from_room: Receiver<String>,
}

/// Legs waiting for their media socket.
#[derive(Default)]
pub struct LiveCalls {
    pending: Mutex<HashMap<Uuid, PendingLeg>>,
}

impl LiveCalls {
    pub fn new() -> Self {
        Self::default()
    }

    /// Who picked up speaks this: the caller is translated into it from now on. A call that came
    /// in is parked before anybody has answered, so it cannot be known earlier.
    pub fn set_operator_language(&self, call_id: Uuid, language: &str) {
        if let Some(leg) = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&call_id)
        {
            leg.operator_language = Some(language.to_string());
        }
    }

    /// Park a leg. Replacing an existing entry for the same call is deliberate: a
    /// reconnect after a media drop re-parks, and the stale receiver should go.
    pub fn park(&self, leg: PendingLeg) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(leg.call_id, leg);
    }

    /// Claim a parked leg. Removing rather than borrowing is what makes a second socket
    /// for the same call impossible — the ticket is single-use and so is this.
    pub fn take(&self, call_id: Uuid) -> Option<PendingLeg> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&call_id)
    }

    /// Read a parked leg's room and peer without claiming it.
    ///
    /// The ticket is minted against these two, and minting must not consume the leg — the
    /// socket that redeems the ticket is what claims it.
    pub fn peek(&self, call_id: Uuid) -> Option<(String, String)> {
        let m = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        m.get(&call_id).map(|l| (l.room.clone(), l.peer_id.clone()))
    }

    /// Drop a parked leg that will never be claimed — the call failed before answering.
    /// Without this a refused call leaks its receiver until the process restarts.
    pub fn discard(&self, call_id: Uuid) {
        self.take(call_id);
    }

    pub fn len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A telephone peer that is already in its room, waiting for the call rows to exist.
///
/// Returned by [`create_phone_peer`] and consumed by [`LiveCalls::park`]. Between those two
/// the caller owns it, and owning it means being responsible for [`abandon`] if the
/// transaction that was supposed to create the call fails.
pub struct PhonePeer {
    /// **The room's session id, which becomes the call's.**
    ///
    /// This is the reason the peer is created before the database row rather than after.
    /// A room mints its own session id on creation, and the browser caller — who joins by
    /// the ordinary WebSocket path — takes that id for its transcript events. If the
    /// `call_sessions` row were inserted with an id of its own, the two halves of the same
    /// conversation would be written under two different sessions and the call detail page
    /// would show only the telephone's side.
    pub session_id: Uuid,
    pub room: String,
    pub peer_id: String,
    pub conn: Uuid,
    from_room: Receiver<String>,
}

/// Create the room and put the telephone in it.
///
/// The peer is a full room member, which is the entire trick: from here on the engines,
/// the subtitle fan-out, the transcript writer and the meter treat the telephone exactly
/// as they treat a browser. Nothing downstream knows the difference.
#[allow(clippy::result_unit_err)] // `()` = "room full", exactly as `RoomManager::join`
pub fn create_phone_peer(
    rooms: &crate::rooms::RoomManager,
    room: &str,
    engine_id: &str,
    phone_language: &str,
) -> Result<PhonePeer, ()> {
    let peer_id = format!("{PHONE_PEER_ID_PREFIX}{}", Uuid::new_v4().simple());
    let conn = Uuid::new_v4();
    let (tx, from_room, _overflow) = PeerTx::channel(OUT_CHANNEL_CAP);

    let peer = Peer {
        id: peer_id.clone(),
        conn,
        name: PHONE_PEER_NAME.to_string(),
        lang: phone_language.to_string(),
        // The telephone has no account. `None` is also what keeps the transcript's user
        // attribution honest about who was actually there.
        user_id: None,
        engine: engine_id.to_string(),
        avatar_url: None,
        cartesia_voice_id: None,
        tx,
        // Not speaking until audio actually arrives on the socket.
        speaking: Arc::new(AtomicBool::new(false)),
    };

    // Private, always. A telephone call is not something to advertise in `/rooms`.
    let joined = rooms.join(room, peer, Visibility::Private)?;

    Ok(PhonePeer {
        session_id: joined.session_id,
        room: room.to_string(),
        peer_id,
        conn,
        from_room,
    })
}

/// Removes a phone peer unless the call it belongs to actually got off the ground.
///
/// `dial` fails in a dozen places — a database error, the concurrency re-check inside the
/// admission lock, an empty credit pool, a provider refusal — and every one of them is a
/// `?` or an early return. A guard is used instead of cleanup at each site because the
/// failure that matters is the one nobody remembered to handle.
pub struct PeerGuard<'a> {
    rooms: &'a crate::rooms::RoomManager,
    room: String,
    peer_id: String,
    conn: Uuid,
    armed: bool,
}

impl<'a> PeerGuard<'a> {
    pub fn new(rooms: &'a crate::rooms::RoomManager, peer: &PhonePeer) -> Self {
        Self {
            rooms,
            room: peer.room.clone(),
            peer_id: peer.peer_id.clone(),
            conn: peer.conn,
            armed: true,
        }
    }

    /// The call is live; the room now belongs to it.
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PeerGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.rooms.remove(&self.room, &self.peer_id, self.conn);
        }
    }
}

impl LiveCalls {
    /// Park a created peer against the call that now exists for it.
    #[allow(clippy::too_many_arguments)]
    pub fn park_peer(
        &self,
        peer: PhonePeer,
        call_id: Uuid,
        org_id: Uuid,
        user_id: Option<Uuid>,
        engine_id: &str,
        phone_language: &str,
        operator_language: Option<&str>,
    ) {
        self.park(PendingLeg {
            call_id,
            session_id: peer.session_id,
            org_id,
            user_id,
            room: peer.room,
            peer_id: peer.peer_id,
            conn: peer.conn,
            engine_id: engine_id.to_string(),
            phone_language: phone_language.to_string(),
            operator_language: operator_language.map(str::to_string),
            from_room: peer.from_room,
        });
    }
}

/// Open a speaking session for the phone leg, retrying once on the default engine if
/// `requested` reports [`SessionOutcome::AtCapacity`] or [`SessionOutcome::Failed`].
///
/// Mirrors the capacity fallback the browser tiers already run in `lib.rs` (spec 0094:
/// Premium/Pro `AtCapacity` → retry on Standard), extended here to `Failed` too — a phone
/// call has no listener to show a downgrade message to, so silently losing the call is
/// strictly worse than silently switching it to Standard. The retry is skipped when
/// `requested` already IS the default: retrying the same engine with the same inputs
/// would just fail again, and that case is what the caller's own teardown is for.
///
/// Production (2026-09-16, two outbound calls minutes apart): a phone leg's stored engine
/// was Cartesia (Enhanced) — the only client-direct engine, whose provider runs in a
/// BROWSER a telephone call does not have — and `start_session` unconditionally returning
/// `Failed` for it (see `engine::cartesia`'s module docs) hung the call up the instant the
/// recipient granted consent. `EngineRegistry::resolve_for_phone` now keeps a client-direct
/// engine from ever being dialled in the first place; this is the second half of the same
/// fix, for a genuine Pro/Premium `AtCapacity` and for any call dialled before that fix.
///
/// `build_ctx`/`build_deps` are closures rather than one-shot values because a retry needs
/// its own fresh [`SpeakerCtx`]/[`SessionDeps`] — the first attempt's are consumed by
/// `start_session` whether or not it succeeds.
///
/// **This function persists nothing.** It only reports which engine actually opened the
/// session. When that differs from the requested one, `run_leg` re-attributes the call
/// afterwards: `reprice_fallback` rewrites `voip_calls.engine_id` and `quoted_price_per_min`
/// to the engine that serves the call, so settlement (`voip::webhook::settle`) and the
/// per-engine analytics both reflect what the customer actually received.
async fn open_engine_session(
    engines: &EngineRegistry,
    call_id: Uuid,
    requested: std::sync::Arc<dyn TranslationEngine>,
    build_ctx: impl Fn() -> SpeakerCtx,
    build_deps: impl Fn() -> SessionDeps,
) -> (SessionOutcome, std::sync::Arc<dyn TranslationEngine>) {
    let outcome = requested.start_session(build_ctx(), build_deps()).await;
    if !matches!(outcome, SessionOutcome::AtCapacity | SessionOutcome::Failed) {
        return (outcome, requested);
    }
    let fallback = engines.default();
    if fallback.metadata().id == requested.metadata().id {
        return (outcome, requested);
    }
    tracing::warn!(
        call_id = %call_id,
        requested_engine = %requested.metadata().id,
        fallback_engine = %fallback.metadata().id,
        "phone leg engine unavailable; retrying on the default engine"
    );
    let outcome = fallback.start_session(build_ctx(), build_deps()).await;
    (outcome, fallback)
}

/// Tear a leg down after BOTH the requested engine and its fallback failed to open a
/// session (`open_engine_session` already tried both). Removing the room peer and marking
/// the call `failed`/`engine_unavailable` are the only two things left to do — factored
/// out of `run_leg` so this exact path is testable without a media socket.
///
/// Ending the call is not optional here. Removing the peer alone would leave a row that
/// still reads as live: it keeps consuming a concurrency slot, keeps the customer's
/// credits held, and keeps the carrier billing us — until the maximum-duration reaper
/// notices, up to an hour later.
async fn fail_unavailable_engine(
    state: &crate::AppState,
    leg: &PendingLeg,
    engine: &str,
) -> media::MediaError {
    crate::metrics::record_voip_provider_error();
    tracing::error!(
        call_id = %leg.call_id,
        engine = %engine,
        "could not open a translation session for the phone leg"
    );
    state.rooms.remove(&leg.room, &leg.peer_id, leg.conn);
    end_call(state, leg.call_id, FailureReason::EngineUnavailable).await;
    media::MediaError::Malformed("translation session unavailable".into())
}

/// Reprice a call whose phone leg fell back to `fallback_engine` — see
/// `service::reprice_after_fallback`'s doc comment for the pricing side. This wrapper only
/// owns the WARN logging the owner asked for (call id, requested engine, fallback engine,
/// old and new price) and the config/pool plumbing; a call reached this far because
/// `state.telephony`/`state.pool` are already known-good (a phone leg cannot exist
/// otherwise), so a missing `state.config.voip` here would itself be a programming error —
/// logged rather than panicked on, because a pricing miss must never take a connected call
/// down.
///
/// Callers run this DETACHED, never inline: by the time a fallback has opened a session the
/// recipient is connected and has granted consent, and this makes three database round
/// trips with no timeout of their own. A fallback happens when Pro/Premium is at capacity —
/// exactly when the pool is most likely to be under pressure — and awaiting it would hold
/// the live call's translated audio for as long as the pool makes it wait. The reprice is
/// idempotent and self-guarded (`service::reprice_after_fallback`), so nothing depends on
/// it finishing before the bridge starts.
async fn reprice_fallback(
    state: &crate::AppState,
    call_id: Uuid,
    requested_engine: &str,
    fallback_engine: &crate::engine::EngineMetadata,
) {
    let (Some(cfg), Some(pool)) = (state.config.voip.as_ref(), state.pool.as_ref()) else {
        tracing::warn!(
            call_id = %call_id,
            requested_engine = %requested_engine,
            fallback_engine = %fallback_engine.id,
            "phone leg fell back to a different engine but has no VoIP config/pool to reprice against"
        );
        return;
    };

    match service::reprice_after_fallback(pool, cfg, call_id, requested_engine, fallback_engine)
        .await
    {
        Some(r) => tracing::warn!(
            call_id = %call_id,
            requested_engine = %requested_engine,
            fallback_engine = %fallback_engine.id,
            old_price_per_minute = %r.old_price_per_minute,
            new_price_per_minute = %r.new_price_per_minute,
            applied = r.applied,
            "phone leg fell back to a different engine mid-call; repriced the call to match"
        ),
        None => tracing::warn!(
            call_id = %call_id,
            requested_engine = %requested_engine,
            fallback_engine = %fallback_engine.id,
            "phone leg fell back to a different engine mid-call, but could not be repriced — \
             keeping the original quote"
        ),
    }
}

/// Every phone call's room is named with this prefix and a random id.
pub const PHONE_ROOM_PREFIX: &str = "ph-";

/// The call behind a phone room, as a browser joining that room needs to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneRoom {
    pub call_id: Uuid,
    pub org_id: Uuid,
    /// The tier the call is priced and translated on. Not the joiner's to choose.
    pub engine_id: String,
    pub live: bool,
}

/// Look up the call a room belongs to. `None` for any room that is not a phone call's, which
/// includes one a person happened to name `ph-…` themselves.
pub async fn phone_room(pool: &Pool, room: &str) -> Result<Option<PhoneRoom>, sqlx::Error> {
    if !room.starts_with(PHONE_ROOM_PREFIX) {
        return Ok(None);
    }
    let row: Option<(Uuid, Uuid, String, bool)> = sqlx::query_as(
        "SELECT c.id, c.org_id, c.engine_id, c.status NOT IN ('completed', 'failed')
           FROM voip_calls c JOIN call_sessions s ON s.id = c.session_id
          WHERE s.room = $1 AND s.kind = 'phone'
          ORDER BY c.started_at DESC LIMIT 1",
    )
    .bind(room)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(call_id, org_id, engine_id, live)| PhoneRoom {
        call_id,
        org_id,
        engine_id,
        live,
    }))
}

/// Whether a call has finished. A call that no longer exists has.
pub async fn call_is_over(pool: &Pool, call_id: Uuid) -> Result<bool, sqlx::Error> {
    let over: Option<bool> = sqlx::query_scalar(
        "SELECT status IN ('completed', 'failed') FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_optional(pool)
    .await?;
    Ok(over.unwrap_or(true))
}

/// Whether `user_id` belongs to the organisation, in any role.
pub async fn is_org_member(pool: &Pool, org_id: Uuid, user_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM organization_members WHERE org_id = $1 AND user_id = $2)",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
}

/// Why a browser may not enter a phone room, as the code its client shows.
///
/// The room name used to be the whole key: anyone holding it could listen in on a customer's
/// telephone call. Now it takes a member of the organisation that placed the call. The one
/// exception is a deployment that offers video, where the recipient is INVITED by a signed
/// link and arrives without an account.
pub fn refuse_phone_room(room: &PhoneRoom, is_member: bool, video: bool) -> Option<&'static str> {
    if !room.live {
        return Some("call_ended");
    }
    if !is_member && !video {
        return Some("not_a_member");
    }
    None
}

/// Take the phone leg out of its room and tell the room it is over.
///
/// Broadcasts [`ServerMessage::PeerLeft`] then [`ServerMessage::PhoneCallEnded`] — in that
/// order, so tile bookkeeping happens before a client that also handles the definitive-end
/// signal decides to leave — but only on a REAL departure (`LeaveOutcome::Left` or
/// `LeftPhoneOnly`). A [`crate::rooms::LeaveOutcome::Superseded`] leg (already replaced by
/// a same-id reconnect) broadcasts nothing: the room continues uninterrupted with the
/// superseding connection. Returns the outcome so the caller can log/branch on it; see
/// `run_leg`'s call site for how `reason` is derived from the pump's exit.
pub fn remove_phone_leg_and_notify(
    rooms: &crate::rooms::RoomManager,
    room: &str,
    peer_id: &str,
    conn: Uuid,
    call_id: Uuid,
    reason: Option<FailureReason>,
) -> crate::rooms::LeaveOutcome {
    let outcome = rooms.remove(room, peer_id, conn);
    // `Superseded` means nobody actually left (a same-id reconnect already replaced this
    // conn) — the room continues uninterrupted with the superseding connection, exactly
    // like the ordinary `PeerLeft` broadcast at `lib.rs`'s ws teardown already does.
    if matches!(
        outcome,
        crate::rooms::LeaveOutcome::Left(_) | crate::rooms::LeaveOutcome::LeftPhoneOnly(_)
    ) {
        rooms.broadcast(
            room,
            &crate::protocol::ServerMessage::PeerLeft {
                peer_id: peer_id.to_string(),
            }
            .to_json(),
        );
        // An ordinary hangup is not a `FailureReason` (the call completed; inventing one
        // would leak a non-failure into a column whose whole purpose is failures), so
        // only a real failure borrows its wire string from the existing enum — the wire
        // string, `voip_calls.failure_reason` and the client's `KNOWN_REASONS` can never
        // drift apart.
        let reason = reason
            .map(|r| r.as_str().to_string())
            .unwrap_or_else(|| "remote_hangup".to_string());
        rooms.broadcast(
            room,
            &crate::protocol::ServerMessage::PhoneCallEnded {
                peer_id: peer_id.to_string(),
                call_id: call_id.to_string(),
                reason,
            }
            .to_json(),
        );
    }
    outcome
}

/// Build the `SessionDeps` for the phone leg's one and only engine session.
///
/// Always `listener_pays: false` — deliberately NOT `state.config.listener_pays`. A phone
/// leg opens exactly one engine session (never a Standard-plus-premium fan-out like the
/// browser speaker path in `lib.rs`), so the raw global flag scoped its targets to
/// listeners who ALSO picked THAT engine (`standard.rs`'s `target_langs_for_engine`) —
/// and the web caller commonly joins the room on a different engine (their own UI
/// preference), which is exactly the 2026-09-21 silent-phone-party incident: the phone
/// party's speech translated into an empty target set. This mirrors `lib.rs`'s
/// `any_premium_ok` gate: "no premium engine running (here: can't run) -> serve everyone".
fn phone_session_deps(
    state: &crate::AppState,
    call_id: Uuid,
    transcript_writer: crate::engine::TranscriptWriter,
) -> SessionDeps {
    SessionDeps {
        rooms: state.rooms.clone(),
        moderator: state.moderator.clone(),
        // Gated PER EVENT on the call's own stamp, not decided once here: see
        // `TranscriptService::for_call`.
        transcripts: state.transcripts.as_ref().map(|t| t.for_call(call_id)),
        participant_row: None,
        listener_pays: false,
        translator: state.translator.clone(),
        transcript_writer,
    }
}

/// Take a claimed leg all the way to a running bridge.
///
/// Opens the engine session for the telephone as a *speaker*, then hands the socket to
/// [`media::pump`]. The engine's output for the caller's language reaches the caller's own
/// peer channel by the room's ordinary fan-out — nothing here forwards it, which is why
/// there is no place for raw audio to cross.
pub async fn run_leg<S, E>(
    state: &crate::AppState,
    leg: PendingLeg,
    codec: MediaCodec,
    socket: S,
) -> Result<(), media::MediaError>
where
    S: futures::Sink<String, Error = E> + futures::Stream<Item = Result<String, E>> + Unpin + Send,
{
    // `resolve_for_phone` keeps a client-direct engine out of `engine_id` for every call
    // dialled from here on, but `leg.engine_id` below is just whatever the row already
    // holds — a call already in flight when that shipped, or one written by a path that
    // doesn't call it, can still name one. `open_engine_session` recovers that case, and,
    // separately, a genuine Pro/Premium `AtCapacity` — an unrelated failure with the same
    // shape (the engine can't open a session right now), handled by the same retry.
    let engine = state.engines.resolve(Some(&leg.engine_id));

    let build_ctx = || SpeakerCtx {
        room: leg.room.clone(),
        speaker_id: leg.peer_id.clone(),
        speaker_name: PHONE_PEER_NAME.to_string(),
        speaker_lang: leg.phone_language.clone(),
        session_id: leg.session_id,
        // The telephone has no account, so nothing is attributed to a user id.
        speaker_user_id: None,
        glossary: state.glossary.clone(),
        // A telephone conversation is cut like a call, not like Talk to Anyone: captions
        // should land fast, and a clipped sentence is a caption problem rather than a beat
        // of silence.
        segmentation: None,
        // The operator's language, whether or not their browser is in the room: without it
        // a call nobody has joined yet translates and transcribes nothing at all.
        standing_target: leg.operator_language.clone(),
    };

    // **The transcript service is withheld unless this call may keep words.**
    //
    // The engine persists a segment whenever it holds a transcript service — see
    // `engine::standard::record_segment`, which gates on `transcripts.is_some()` and
    // nothing else. Handing it one unconditionally would write every syllable of a
    // telephone conversation into `transcript_events` from the first word: before the
    // disclosure has been spoken, before a press-key gate could be answered, and even for
    // an org that never asked for transcription at all. The consent machinery stamps
    // columns and gates the carrier's recorder; it has no reach into this pipeline, so
    // the gate has to be here, at the only place that decides what the engine is given —
    // and it is asked per event (`TranscriptService::for_call`), because the stamp lands
    // after this session has already opened.
    //
    // `transcription_started_at` is the authority, not the request: it is written by
    // `voip::disclosure::start_capture` only after the disclosure is on the record and,
    // where a gate applies, granted.
    // Built once and cloned into every attempt below (including a fallback retry), so a
    // downgrade to the default engine still elects itself as this turn's writer instead
    // of losing the claim to nobody. See `engine::TranscriptWriter`.
    let transcript_writer = crate::engine::TranscriptWriter::default();
    let build_deps = || phone_session_deps(state, leg.call_id, transcript_writer.clone());

    let (outcome, active_engine) =
        open_engine_session(&state.engines, leg.call_id, engine, &build_ctx, &build_deps).await;

    // A fallback that actually served the call must be billed as itself, not as whatever
    // was requested — see `service::reprice_after_fallback`'s doc comment for why this is
    // safe to do here (no re-admission, same formula `build_quote` uses at dial time) and
    // why it never raises the price the customer already agreed to. Detached so a slow
    // pool cannot delay the bridge of a call that is already connected.
    if matches!(outcome, SessionOutcome::Started(_)) && active_engine.metadata().id != leg.engine_id
    {
        let st = state.clone();
        let call_id = leg.call_id;
        let requested = leg.engine_id.clone();
        let fallback = active_engine.metadata().clone();
        tokio::spawn(async move {
            reprice_fallback(&st, call_id, &requested, &fallback).await;
        });
    }

    let to_engine = match outcome {
        SessionOutcome::Started(tx) => tx,
        // Reached only once BOTH the requested engine and the default have failed
        // (`open_engine_session` already retried on the default when the two differ).
        // Standard — the default — never reports `AtCapacity` on its own, so getting here
        // means the upstream is genuinely unavailable.
        SessionOutcome::AtCapacity | SessionOutcome::Failed => {
            return Err(
                fail_unavailable_engine(state, &leg, active_engine.metadata().id.as_str()).await,
            );
        }
    };

    // Digits are consumed by the consent gate. Bounded and small: a keypad produces a
    // handful of events, and a full channel here means nobody is listening for them.
    let (digits, digit_rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(consume_digits(digit_rx));

    let result = media::pump(
        socket,
        Leg::new(codec),
        BridgeHandles {
            to_engine,
            from_room: leg.from_room,
            digits,
        },
    )
    .await;

    // The socket is gone: so is the telephone. Leaving the peer would keep the room open
    // with a participant nobody can hear. `remove_phone_leg_and_notify` also broadcasts
    // the departure (spec: translated-voip "Phone Leg Departure Notification") — the
    // surviving web peer(s) learn of it from the room's own fan-out instead of waiting on
    // the 1500ms REST poll. `reason` mirrors the `match &result` below (Decision A3):
    // a provider-side hangup carries no `FailureReason` (an ordinary hangup is not a
    // failure), while a room-ended or errored pump reports `media_lost`, matching the
    // `end_call` call below for the same exit.
    let leg_reason = match &result {
        Ok(media::PumpExit::ProviderEnded) => None,
        Ok(media::PumpExit::RoomEnded) | Err(_) => Some(FailureReason::MediaLost),
    };
    remove_phone_leg_and_notify(
        &state.rooms,
        &leg.room,
        &leg.peer_id,
        leg.conn,
        leg.call_id,
        leg_reason,
    );
    crate::metrics::record_voip_media_disconnect();

    // What happens next depends on WHY the pump ended, not just that it did.
    //
    // Production (2026-09-15, one call): the media socket closed at 20:23:23.242; the
    // carrier's own hangup webhooks landed at .901 and .994 — under a second later. The
    // comment this replaces assumed the opposite order ("a normal hangup closes this
    // socket too", i.e. `end_call` would already be a no-op by the time it ran). It is
    // not: media close reliably PRECEDES the hangup webhook, so failing the call the
    // instant the socket closes wins the race against a webhook that was already on its
    // way — the row is marked `failed/media_lost` with no duration and no settlement, and
    // the carrier bills us for a call our own records say never connected.
    //
    // A room-ended pump (the peer was removed out from under a still-open socket — the
    // room decided, not the carrier) has no such webhook coming, so it is failed
    // immediately exactly as before. So is a pump that returned `Err`: something went
    // wrong with the stream itself, not with an ordinary hangup.
    match &result {
        Ok(media::PumpExit::ProviderEnded) => {
            // Spawned so this function's return — and whatever called it — is not held
            // up by the grace window; see `finish_after_pump`'s doc comment for why the
            // wait itself is still bounded.
            let call_id = leg.call_id;
            let st = state.clone();
            tokio::spawn(async move {
                finish_after_pump(
                    &st,
                    call_id,
                    media::PumpExit::ProviderEnded,
                    MEDIA_LOST_GRACE,
                )
                .await;
            });
        }
        Ok(media::PumpExit::RoomEnded) | Err(_) => {
            end_call(state, leg.call_id, FailureReason::MediaLost).await;
        }
    }
    result.map(|_| ())
}

/// How long to wait, after the media stream ends on the PROVIDER side, for the carrier's
/// own hangup webhook to settle the call before ending it ourselves.
///
/// Observed in production (2026-09-15): the media socket closes roughly 0.7s BEFORE the
/// carrier's hangup webhook arrives. The wait still has to be bounded, not indefinite —
/// a stream that dies while the call is genuinely still up (a dead handset, a crashed
/// provider leg) must not keep billing until the max-duration reaper notices, up to an
/// hour later. Ten seconds is generous against an observed ~0.7s gap while staying far
/// short of anything a customer would notice as "the call hung around after I hung up".
const MEDIA_LOST_GRACE: Duration = Duration::from_millis(10_000);

/// How often [`finish_after_pump`] re-checks the row while waiting out the grace window.
/// A poll rather than a blind sleep-then-end: a webhook that lands early ends the wait
/// early instead of every provider-ended call paying the full grace regardless.
const MEDIA_LOST_GRACE_POLL: Duration = Duration::from_millis(250);

/// The post-pump decision, split out of `run_leg` so it can be driven directly in a test
/// against a real database and `webhook::apply`, without a socket, a room or a provider.
///
/// `grace` is a parameter rather than always [`MEDIA_LOST_GRACE`] so a test can wait
/// milliseconds instead of the real ~10s window.
async fn finish_after_pump(
    state: &crate::AppState,
    call_id: Uuid,
    exit: media::PumpExit,
    grace: Duration,
) {
    if exit == media::PumpExit::ProviderEnded {
        if let Some(pool) = state.pool.as_ref() {
            let deadline = tokio::time::Instant::now() + grace;
            loop {
                if call_is_terminal(pool, call_id).await == Some(true) {
                    // The carrier's hangup webhook already settled the row — completed
                    // with a real duration, or failed for its own reason. `end_call`
                    // below would be a no-op anyway, but returning early skips the rest
                    // of the wait.
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(MEDIA_LOST_GRACE_POLL.min(grace)).await;
            }
        }
    }
    // Either the room ended it, the pump errored, there is no pool to poll, or the grace
    // window elapsed with no webhook. `end_call` is a no-op on a call already terminal —
    // the ordinary outcome when the webhook DID land inside the grace window — and ends
    // it for real otherwise, which is the case a media stream that dies mid-call exists
    // to cover.
    end_call(state, call_id, FailureReason::MediaLost).await;
}

/// Whether a call's row is already in a terminal state, for [`finish_after_pump`]'s poll.
/// `None` on any uncertainty (no row, a query error) so the wait runs its full course
/// rather than ending early on a guess.
async fn call_is_terminal(pool: &crate::db::Pool, call_id: Uuid) -> Option<bool> {
    let status: String = sqlx::query_scalar("SELECT status FROM voip_calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(pool)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(%call_id, error = %e, "could not poll call status while waiting for a hangup webhook");
            None
        })?;
    Some(matches!(status.as_str(), "completed" | "failed"))
}

/// End a call from the media side: hang the carrier's leg up, mark the row terminal, and
/// release the credit hold.
///
/// All three, or none of them is worth doing. A row left non-terminal keeps a concurrency
/// slot and a credit hold; a carrier leg left up keeps billing; and doing only the
/// database half would tell the customer their money was returned while the call was
/// still running.
///
/// Every step is idempotent and none is fatal: the ordinary path through here is a call
/// that has *already* ended, whose hangup webhook closed everything a moment earlier.
async fn end_call(state: &crate::AppState, call_id: Uuid, reason: FailureReason) {
    let Some(pool) = state.pool.as_ref() else {
        return;
    };

    if let (Some(provider), Some(pid)) = (
        state.telephony.as_deref(),
        provider_leg(state, call_id).await,
    ) {
        if let Err(e) = provider.hangup(&crate::telephony::LegId::new(pid)).await {
            tracing::debug!(%call_id, error = %e, "hangup while ending a call from the bridge failed");
        }
    }

    let row: Option<(Uuid,)> = sqlx::query_as(
        "UPDATE voip_calls
         SET status = 'failed',
             failure_reason = COALESCE(failure_reason, $2),
             ended_at = COALESCE(ended_at, now()),
             updated_at = now()
         WHERE id = $1 AND status NOT IN ('completed', 'failed')
         RETURNING session_id",
    )
    .bind(call_id)
    .bind(reason.as_str())
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::error!(%call_id, error = %e, "could not mark a call failed from the bridge");
        None
    });

    // Only when THIS call actually moved the row. Releasing a hold on a call someone else
    // just settled would give the credits back twice.
    if let Some((session_id,)) = row {
        if let Err(e) = crate::voip::reservation::release(pool, call_id, session_id).await {
            tracing::error!(%call_id, error = %e, "could not release the credit hold");
        }
    }
}

/// Hang up the phone leg of a call whose room was just torn down because the last HUMAN
/// left it (hotfix 1.59.1) — `session_id` is exactly what [`crate::rooms::RoomManager::remove`]
/// hands back in that case, the same id the caller uses to finalize the transcript.
///
/// Deliberately mirrors `voip::routes::hangup` (the dashboard's own "Hang up" button), not
/// `end_call`: this only REQUESTS the hangup and touches nothing in `voip_calls`. The
/// authoritative state change is still the carrier's own hangup webhook, settling the call
/// exactly like any ordinary end — marking it `failed` here (as `end_call` would) is what
/// 7312a3e2 fixed for the media-lost race, and doing it here would reintroduce the same
/// bug: a call that ran a normal duration recorded as failed and unbilled while the
/// carrier still bills us for it.
///
/// A no-op, not an error, when `session_id` matches no live `voip_calls` row — every
/// ordinary (non-phone) room's leave runs through this too.
pub async fn hangup_orphaned_leg(state: &crate::AppState, session_id: Uuid) {
    let (Some(pool), Some(provider)) = (state.pool.as_ref(), state.telephony.as_deref()) else {
        return;
    };
    let legs: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT provider_leg_ids FROM voip_calls
         WHERE session_id = $1 AND status NOT IN ('completed', 'failed')",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::error!(
            %session_id,
            error = %e,
            "could not look up the phone leg for a room orphaned by the last human leaving"
        );
        None
    });
    let Some(legs) = legs else {
        return;
    };
    for leg in legs {
        // Best effort per leg, exactly like `voip::routes::hangup`: the far party may
        // already have hung up, and that race must not stop us tearing down the rest.
        if let Err(e) = provider.hangup(&crate::telephony::LegId::new(leg)).await {
            tracing::debug!(
                %session_id,
                error = %e,
                "hangup for a room orphaned by the last human leaving failed"
            );
        }
    }
}

/// How long a phone-only room (hotfix 1.59.1's [`crate::rooms::LeaveOutcome::LeftPhoneOnly`])
/// waits for the departing human's SAME peer id to reconnect before the room is actually
/// torn down and [`hangup_orphaned_leg`] is called for real.
///
/// This covers a different failure than [`MEDIA_LOST_GRACE`]: not the carrier's own hangup
/// webhook, but a transient WebSocket drop on the HUMAN side — a mobile network handoff, or
/// a WiFi adapter reset that fires an immediate TCP RST. That path is detected and torn
/// down by `lib.rs`'s ws-close handler right away, well before [`crate::WS_IDLE_TIMEOUT`]
/// (45s) would ever fire, so the 45s idle timeout is not the number to reason from here —
/// it already reconnects long before that.
///
/// What actually bounds a genuine reconnect: the client's own backoff opens its first retry
/// after `RECONNECT_BASE_MS` (1s, jittered down to as little as ~0.5s — see
/// `client/src/scripts/talk/conversation.ts`), then still has to complete a WebSocket
/// handshake and rejoin the room. This codebase already answered the closely-related
/// question of "was that a real departure or a transient drop" once before, client-side:
/// `PEER_LEAVE_GRACE_MS` (#233, `client/src/scripts/app.ts`) holds a peer's tile for 4s
/// before believing a `peer_left` is real. Hanging up a live PSTN leg is a costlier, less
/// reversible action than flickering a video tile, so this doubles that margin — 8s
/// comfortably covers a slower reconnect (DHCP renewal after a WiFi reset, a mobile
/// handoff) while staying far short of anything a caller would perceive as "the call hung
/// up and came back", and inside `WS_PING_INTERVAL` (15s) so it never overlaps with the
/// unrelated idle-timeout path.
pub const PHONE_ORPHAN_GRACE: Duration = Duration::from_millis(8_000);

/// How often [`finish_after_phone_orphan`] re-checks the room while waiting out the grace
/// window — same cadence as [`MEDIA_LOST_GRACE_POLL`], for the same reason: a reconnect
/// that lands early ends the wait early instead of every departure paying the full grace.
const PHONE_ORPHAN_GRACE_POLL: Duration = Duration::from_millis(250);

/// The post-departure decision for a phone-only room, split out so a test can drive it
/// directly with a short `grace` instead of the real ~8s window — same shape as
/// [`finish_after_pump`].
///
/// Polls [`crate::rooms::RoomManager::has_human_peer`] on [`PHONE_ORPHAN_GRACE_POLL`]'s
/// cadence and returns early — doing nothing else — the moment a human is back (the SAME
/// peer id reconnected into the SAME room, per `RoomManager::join`'s doc comment). That
/// "nothing else" is load-bearing for the transcript too: finalizing it earlier, on the
/// immediate departure, would close it out from under a call a reconnect is about to
/// resume into. Only if the grace window elapses with nobody back does it actually tear
/// the room down (via [`crate::rooms::RoomManager::end_orphaned_phone_room`], which
/// independently re-checks the same condition against the room's CURRENT state — closing
/// the exact race this exists to close) and, only then, hang up the phone leg by reusing
/// [`hangup_orphaned_leg`] as-is, and finalize the transcript session — both gated on the
/// same "really gone" decision.
pub async fn finish_after_phone_orphan(
    state: &crate::AppState,
    room_id: &str,
    session_id: Uuid,
    grace: Duration,
) {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        if state.rooms.has_human_peer(room_id) {
            // A genuine reconnect landed — nothing to hang up, the room (and its
            // transcript) is exactly as it was before this leave.
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(PHONE_ORPHAN_GRACE_POLL.min(grace)).await;
    }
    if state
        .rooms
        .end_orphaned_phone_room(room_id, session_id)
        .is_some()
    {
        hangup_orphaned_leg(state, session_id).await;
        if let Some(svc) = state.transcripts.as_ref() {
            if let Err(e) = svc.finalize_session(session_id).await {
                tracing::error!("finalize transcript session {session_id} failed: {e}");
            }
        }
    }
}

/// The carrier's leg id for a call, so the bridge can end it without holding one.
async fn provider_leg(state: &crate::AppState, call_id: Uuid) -> Option<String> {
    let pool = state.pool.as_ref()?;
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT provider_leg_ids[array_upper(provider_leg_ids, 1)]
         FROM voip_calls WHERE id = $1 AND status NOT IN ('completed', 'failed')",
    )
    .bind(call_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Whether this call has actually been permitted to keep a transcript.
///
/// Public so the invariant can be asserted directly: it is the single gate between a
/// telephone conversation and `transcript_events`, and it is worth a test of its own.
///
/// Fails closed on every uncertainty — no database, an unreadable row, a query error. A
/// call that transcribes nothing is a lost feature; a call that transcribes someone who
/// was never asked is the thing this whole module exists to prevent.
pub async fn transcription_permitted(state: &crate::AppState, call_id: Uuid) -> bool {
    let Some(pool) = state.pool.as_ref() else {
        return false;
    };
    match sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
        "SELECT transcription_started_at FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_optional(pool)
    .await
    {
        Ok(Some(stamp)) => stamp.is_some(),
        Ok(None) => false,
        Err(e) => {
            tracing::error!(%call_id, error = %e, "could not read consent state; not transcribing");
            false
        }
    }
}

/// Drain DTMF arriving on the MEDIA socket.
///
/// Not the consent gate. The gate is driven by `call.dtmf.received` **webhooks** — see
/// `telephony::TelephonyProvider::gather`, whose contract says digits arrive that way, and
/// `voip::routes::inbound_webhook`, which is what calls `disclosure::on_dtmf`. Digits that
/// appear in-band on the media stream are a second, redundant copy of the same keypresses
/// and are deliberately not acted on: two sources resolving one gate is how a decision
/// gets made twice.
///
/// They are still drained, because an unread channel makes `try_send` fail on every
/// keypress and the media pump would log a full channel for something nobody wants.
async fn consume_digits(mut rx: tokio::sync::mpsc::Receiver<char>) {
    while let Some(d) = rx.recv().await {
        tracing::debug!(digit = %d, "voip dtmf");
    }
}

/// Take a leg out of the registry and its peer out of the room, for a call that is over.
///
/// The registry is not self-cleaning and cannot be. A parked leg holds the phone peer's
/// room `Receiver`, so `RoomManager::prune` — which reclaims a room once its peers'
/// channels close — can never reclaim a room whose leg is still parked. A call that is
/// dialled and then never answered (the provider accepts and goes quiet, which is the
/// exact case `webhook::fail_stalled_calls` exists for) would otherwise hold a leg, a
/// peer and a room for the life of the process.
///
/// Safe to call for a call that was never parked, or whose socket already claimed it.
pub fn reclaim(state: &crate::AppState, call_id: Uuid) {
    if let Some(leg) = state.voip_calls.take(call_id) {
        state.rooms.remove(&leg.room, &leg.peer_id, leg.conn);
        tracing::debug!(%call_id, "reclaimed a phone leg whose call ended before its media socket");
    }
}

// ---------------------------------------------------------------------------
// Arming the media socket
// ---------------------------------------------------------------------------

/// Ask the provider to open its media socket against us, once the far end has answered.
///
/// Not before: a stream started while the phone is still ringing carries ringback, and the
/// provider bills the streaming operation from the moment it starts.
///
/// The URL is built here and only here, from `VOIP_MEDIA_WS_BASE` plus a freshly minted
/// single-use ticket. Nothing a client sent reaches it — an attacker-chosen `stream_url`
/// would make the telephony provider a confused deputy pointed at whatever host they like.
pub async fn arm_media(
    state: &crate::AppState,
    cfg: &crate::config::VoipConfig,
    provider: &dyn crate::telephony::TelephonyProvider,
    call_id: Uuid,
    leg: &crate::telephony::LegId,
) {
    let Some((room, peer_id)) = state.voip_calls.peek(call_id) else {
        // The leg was never parked, or a socket already claimed it. Both are survivable and
        // neither is worth failing the webhook over — a webhook we reject is retried, and
        // retrying this would not create the leg.
        tracing::warn!(%call_id, "call answered with no phone leg parked; no media started");
        return;
    };

    let ticket = crate::voip::token::issue(
        &cfg.media_ticket_key,
        call_id,
        leg.as_str(),
        &room,
        &peer_id,
        chrono::Utc::now().timestamp(),
    );
    let url = crate::voip::token::media_url(&cfg.media_ws_base, &ticket);

    let req = crate::telephony::MediaStreamConfig {
        url,
        // Requested, not guaranteed: the route decides, and `Leg::renegotiate` adopts
        // whatever the `start` frame actually reports.
        codec: crate::telephony::MediaCodec::L16,
        // Inbound only. `Both` would send us the translated audio we just played, and the
        // engine would translate the translation.
        track: crate::telephony::MediaTrack::Inbound,
        bidirectional: true,
    };

    if let Err(e) = provider.start_media_stream(leg, req).await {
        crate::metrics::record_voip_provider_error();
        // The call is up and both parties can hear ringing silence. Nothing here can fix
        // that, but leaving the leg parked would hold a room open for a socket that will
        // never arrive.
        tracing::error!(%call_id, error = %e, "could not start the media stream; the call has no audio path");
        // Claim the leg rather than discarding it: taking it back yields the connection id,
        // and removing a peer with the wrong one would evict whoever reconnected under
        // that peer id instead.
        if let Some(leg) = state.voip_calls.take(call_id) {
            state.rooms.remove(&leg.room, &leg.peer_id, leg.conn);
        }
        // Name the stage that broke, so the call's page says "no audio path" instead of
        // "generating" forever. Only a transcript that was still expected is touched.
        if let Some(pool) = state.pool.as_ref() {
            let _ = sqlx::query(
                "UPDATE voip_calls
                    SET transcription_status = 'failed',
                        transcription_reason = COALESCE(transcription_reason, 'media_start_failed'),
                        updated_at = now()
                  WHERE id = $1 AND transcription_status = 'live'",
            )
            .bind(call_id)
            .execute(pool)
            .await;
        }
    }
}

// ---------------------------------------------------------------------------
// The socket
// ---------------------------------------------------------------------------

/// An axum WebSocket seen as the text-frame channel [`media::pump`] expects.
///
/// The media protocol is JSON text frames throughout. Ping/pong and any binary frame are
/// skipped rather than surfaced: a keep-alive must not look like a malformed media frame
/// and take the call's audio down.
pub struct TextSocket(pub axum::extract::ws::WebSocket);

impl futures::Stream for TextSocket {
    type Item = Result<String, axum::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use axum::extract::ws::Message;
        use std::task::Poll;
        loop {
            match std::pin::Pin::new(&mut self.0).poll_next(cx) {
                Poll::Ready(Some(Ok(Message::Text(t)))) => {
                    return Poll::Ready(Some(Ok(t.to_string())))
                }
                Poll::Ready(Some(Ok(Message::Close(_)))) | Poll::Ready(None) => {
                    return Poll::Ready(None)
                }
                Poll::Ready(Some(Ok(_))) => continue,
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl futures::Sink<String> for TextSocket {
    type Error = axum::Error;

    fn poll_ready(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_ready(cx)
    }

    fn start_send(mut self: std::pin::Pin<&mut Self>, item: String) -> Result<(), Self::Error> {
        std::pin::Pin::new(&mut self.0).start_send(axum::extract::ws::Message::Text(item.into()))
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::RoomManager;

    // ---- `phone_session_deps` — the silent-phone-party regression (2026-09-21) ---------
    //
    // Production: a web caller joined the room on `cartesia` (their UI preference) while
    // the server ran the phone leg on `standard` (`resolve_for_phone` substitution). With
    // `LISTENER_PAYS=1`, forwarding that raw flag into the phone leg's ONE engine session
    // scoped its targets to listeners who ALSO chose `standard` — none did — so the phone
    // party's speech was never translated for the web caller. A phone leg never fans out
    // to more than one engine, so it must always serve every listener, exactly like the
    // "no premium engine running" branch `lib.rs` takes when `any_premium_ok` is false.

    #[test]
    fn phone_leg_deps_ignore_the_global_listener_pays_flag() {
        let mut cfg = crate::config::Config::test_with_billing("", &"x".repeat(32), 0.0);
        cfg.listener_pays = true;
        let state = crate::AppState::new(cfg);

        let deps = phone_session_deps(
            &state,
            Uuid::new_v4(),
            crate::engine::TranscriptWriter::default(),
        );

        assert!(
            !deps.listener_pays,
            "a phone leg's single engine session must always serve every listener, not just \
             ones who also picked the phone leg's own engine"
        );
    }

    fn park_one(live: &LiveCalls, call: Uuid) {
        let (_tx, rx, _o) = PeerTx::channel(4);
        live.park(PendingLeg {
            call_id: call,
            session_id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            user_id: None,
            room: "r".into(),
            peer_id: "p".into(),
            conn: Uuid::new_v4(),
            engine_id: "standard".into(),
            phone_language: "zh".into(),
            operator_language: None,
            from_room: rx,
        });
    }

    #[test]
    fn a_parked_leg_can_be_claimed_exactly_once() {
        // The ticket in the URL is single-use; so is the leg it points at. Two sockets for
        // one call would both feed the same engine session.
        let live = LiveCalls::new();
        let call = Uuid::new_v4();
        park_one(&live, call);

        assert!(live.take(call).is_some());
        assert!(live.take(call).is_none(), "a second socket finds nothing");
        assert!(live.is_empty());
    }

    #[test]
    fn re_parking_replaces_the_stale_receiver() {
        // A reconnect after a media drop parks again. Keeping the old receiver would leave
        // the room writing into a channel nobody drains.
        let live = LiveCalls::new();
        let call = Uuid::new_v4();
        park_one(&live, call);
        park_one(&live, call);
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn minting_a_ticket_does_not_consume_the_leg() {
        // The ticket is minted while the answer webhook is being handled; the socket that
        // redeems it connects afterwards. If reading the room and peer claimed the leg,
        // the socket would arrive to find nothing and the call would be silent.
        let live = LiveCalls::new();
        let call = Uuid::new_v4();
        park_one(&live, call);

        let (room, peer) = live.peek(call).expect("parked");
        assert_eq!(room, "r");
        assert_eq!(peer, "p");
        assert_eq!(live.len(), 1, "peeking must leave the leg parked");
        assert!(
            live.take(call).is_some(),
            "and the socket can still claim it"
        );
    }

    #[test]
    fn a_call_that_never_answers_can_be_discarded() {
        // Otherwise a refused call leaks its receiver until the process restarts.
        let live = LiveCalls::new();
        let call = Uuid::new_v4();
        park_one(&live, call);
        live.discard(call);
        assert!(live.is_empty());
        // Discarding twice is harmless — teardown paths run more than once.
        live.discard(call);
    }

    #[test]
    fn the_call_session_is_the_room_session() {
        // The load-bearing one. The browser caller joins this same room by the ordinary
        // WebSocket path and takes the ROOM's session id for its transcript events. If the
        // call is filed under a different id, the caller's half of the conversation is
        // written somewhere the call detail page never looks.
        let rooms = RoomManager::new();
        let peer = create_phone_peer(&rooms, "ph-test-1", "standard", "zh").expect("new room");

        assert_eq!(
            Some(peer.session_id),
            rooms.session_id("ph-test-1"),
            "the call must be filed under the room's own session id, not one of its own"
        );
    }

    #[test]
    fn the_telephone_joins_as_an_ordinary_peer() {
        let rooms = RoomManager::new();
        let peer = create_phone_peer(&rooms, "ph-test-2", "standard", "zh").expect("new room");

        assert!(peer.peer_id.starts_with("phone-"));
        assert_eq!(rooms.active_peers(), 1);

        let snap = rooms
            .peer_snapshot("ph-test-2", &peer.peer_id)
            .expect("the peer is in the room");
        assert_eq!(
            snap.lang, "zh",
            "the phone speaks the RECIPIENT's language — that is what the engine translates out of"
        );
        assert_eq!(
            snap.name, PHONE_PEER_NAME,
            "the number is never the display name — the peer list reaches everyone in the room"
        );
    }

    #[test]
    fn the_room_is_private() {
        // A telephone call must not appear in `/rooms`. Public rooms are also account-only,
        // and a telephone has no account.
        let rooms = RoomManager::new();
        create_phone_peer(&rooms, "ph-test-3", "standard", "it").unwrap();
        assert!(
            rooms.public_rooms().is_empty(),
            "a phone room must never be advertised"
        );
    }

    #[test]
    fn a_refused_dial_leaves_no_peer_behind() {
        // `dial` fails in a dozen places after the peer exists — a database error, the
        // concurrency re-check inside the admission lock, an empty credit pool, a provider
        // refusal — and the guard is what covers all of them, including the one nobody
        // remembered. Dropping it must take the peer, and with it the room.
        let rooms = RoomManager::new();
        let peer = create_phone_peer(&rooms, "ph-test-4", "standard", "it").unwrap();
        assert_eq!(rooms.active_peers(), 1);

        drop(PeerGuard::new(&rooms, &peer));

        assert_eq!(rooms.active_peers(), 0);
        assert_eq!(rooms.active_rooms(), 0);
    }

    #[test]
    fn a_dial_that_succeeds_keeps_its_peer() {
        // The other half: disarming is what hands the room's lifetime over to the call.
        let rooms = RoomManager::new();
        let peer = create_phone_peer(&rooms, "ph-test-4b", "standard", "it").unwrap();

        PeerGuard::new(&rooms, &peer).disarm();

        assert_eq!(
            rooms.active_peers(),
            1,
            "a live call must keep its telephone"
        );
    }

    #[test]
    fn parking_a_created_peer_carries_the_room_session_id() {
        let rooms = RoomManager::new();
        let live = LiveCalls::new();
        let peer = create_phone_peer(&rooms, "ph-test-5", "standard", "zh").unwrap();
        let session_id = peer.session_id;
        let call_id = Uuid::new_v4();

        live.park_peer(
            peer,
            call_id,
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            "standard",
            "zh",
            Some("it"),
        );

        let parked = live.take(call_id).expect("parked under its call id");
        assert_eq!(parked.session_id, session_id);
        assert_eq!(parked.phone_language, "zh");
        assert_eq!(parked.operator_language.as_deref(), Some("it"));
        assert!(
            parked.user_id.is_some(),
            "the CALLER is recorded on the leg even though the phone peer has no account"
        );
    }

    // ---- `open_engine_session` — the hang-up-on-Cartesia regression -------------------
    //
    // Production (2026-09-16, two outbound calls): the phone leg's engine was Cartesia
    // (Enhanced, client-direct) and `start_session` on it always returns `Failed` — so the
    // call hung up instantly, with no `<engine>: start_session` line ever logged, the
    // moment the recipient granted consent. These pin the fallback that now runs instead
    // of an immediate hang-up, with no database and no media socket involved.

    /// A [`TranslationEngine`] whose outcome and call count are fixed at construction —
    /// enough to prove which engine `open_engine_session` actually tried, and how often,
    /// without a real Qwen/OpenAI/Gemini session.
    struct FakeEngine {
        meta: crate::engine::EngineMetadata,
        outcome: fn() -> SessionOutcome,
        attempts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TranslationEngine for FakeEngine {
        fn metadata(&self) -> &crate::engine::EngineMetadata {
            &self.meta
        }

        async fn start_session(&self, _ctx: SpeakerCtx, _deps: SessionDeps) -> SessionOutcome {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (self.outcome)()
        }
    }

    fn fake_meta(id: &str) -> crate::engine::EngineMetadata {
        crate::engine::EngineMetadata {
            id: id.into(),
            display_name: id.into(),
            tier: "t".into(),
            description: String::new(),
            cost_per_minute: 0.0,
            markup: 0.0,
            input_languages: vec![],
            output_languages: vec![],
            capabilities: crate::engine::EngineCapabilities {
                translated_audio: false,
                cost_scales_per_language: false,
                client_direct: false,
                max_room_size: 4,
            },
        }
    }

    fn always_started() -> SessionOutcome {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        SessionOutcome::Started(tx)
    }

    /// A no-database `SpeakerCtx`/`SessionDeps` pair, freshly built on every call —
    /// exactly the shape `run_leg` hands `open_engine_session`.
    fn test_ctx_and_deps() -> (impl Fn() -> SpeakerCtx, impl Fn() -> SessionDeps) {
        let rooms = std::sync::Arc::new(RoomManager::new());
        let moderator = std::sync::Arc::new(crate::moderation::Moderator::from_env());
        let translator = crate::translator::Translator::new(crate::groq::Groq::new(
            "test-key".into(),
            "openai/gpt-oss-20b".into(),
        ));
        let build_ctx = move || SpeakerCtx {
            room: "r".into(),
            speaker_id: "p".into(),
            speaker_name: PHONE_PEER_NAME.to_string(),
            speaker_lang: "zh".into(),
            session_id: Uuid::new_v4(),
            speaker_user_id: None,
            glossary: None,
            segmentation: None,
            standing_target: None,
        };
        let build_deps = move || SessionDeps {
            rooms: rooms.clone(),
            moderator: moderator.clone(),
            transcripts: None,
            participant_row: None,
            listener_pays: false,
            translator: translator.clone(),
            transcript_writer: Default::default(),
        };
        (build_ctx, build_deps)
    }

    #[tokio::test]
    async fn a_failed_engine_falls_back_to_the_default_instead_of_hanging_up() {
        let mut registry = EngineRegistry::new("standard");
        registry.register(std::sync::Arc::new(FakeEngine {
            meta: fake_meta("standard"),
            outcome: always_started,
            attempts: Default::default(),
        }));

        let requested = std::sync::Arc::new(FakeEngine {
            meta: fake_meta("premium"), // the Pro tier's persisted id
            outcome: || SessionOutcome::Failed,
            attempts: Default::default(),
        });
        let requested_for_asserts = requested.clone();
        let (build_ctx, build_deps) = test_ctx_and_deps();

        let (outcome, active) =
            open_engine_session(&registry, Uuid::new_v4(), requested, build_ctx, build_deps).await;

        assert!(
            matches!(outcome, SessionOutcome::Started(_)),
            "the call must recover on the default engine, not hang up"
        );
        assert_eq!(active.metadata().id, "standard");
        assert_eq!(
            requested_for_asserts
                .attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the requested engine is tried exactly once before falling back"
        );
    }

    #[tokio::test]
    async fn an_at_capacity_engine_falls_back_to_the_default_instead_of_hanging_up() {
        // Same shape as the `Failed` case above, for the outcome Pro/Premium actually
        // report under real load (spec 0094) — proving the phone leg gets the identical
        // second chance the browser tiers already have in `lib.rs`.
        let mut registry = EngineRegistry::new("standard");
        registry.register(std::sync::Arc::new(FakeEngine {
            meta: fake_meta("standard"),
            outcome: always_started,
            attempts: Default::default(),
        }));

        let requested = std::sync::Arc::new(FakeEngine {
            meta: fake_meta("gemini_live_translate"), // the Premium tier's persisted id
            outcome: || SessionOutcome::AtCapacity,
            attempts: Default::default(),
        });
        let (build_ctx, build_deps) = test_ctx_and_deps();

        let (outcome, active) =
            open_engine_session(&registry, Uuid::new_v4(), requested, build_ctx, build_deps).await;

        assert!(matches!(outcome, SessionOutcome::Started(_)));
        assert_eq!(active.metadata().id, "standard");
    }

    #[tokio::test]
    async fn the_default_engine_is_not_retried_against_itself() {
        // If the default engine is the one that failed, retrying it with the same inputs
        // would just fail again — that case is what the caller's own teardown is for.
        let only = std::sync::Arc::new(FakeEngine {
            meta: fake_meta("standard"),
            outcome: || SessionOutcome::Failed,
            attempts: Default::default(),
        });
        let mut registry = EngineRegistry::new("standard");
        registry.register(only.clone());
        let (build_ctx, build_deps) = test_ctx_and_deps();

        let (outcome, active) = open_engine_session(
            &registry,
            Uuid::new_v4(),
            only.clone(),
            build_ctx,
            build_deps,
        )
        .await;

        assert!(matches!(outcome, SessionOutcome::Failed));
        assert_eq!(active.metadata().id, "standard");
        assert_eq!(
            only.attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no retry when the failed engine already is the default"
        );
    }

    #[tokio::test]
    async fn when_both_the_requested_and_default_engine_fail_the_outcome_stays_failed() {
        // The other half of the contract `run_leg` relies on: `open_engine_session` must
        // not paper over a genuine outage by inventing success, and it must not retry
        // either engine a second time (each is worth exactly one attempt). `run_leg`'s own
        // teardown for this outcome — remove the peer, mark the call
        // `failed`/`engine_unavailable` — is proven separately, DB-gated, by
        // `fail_unavailable_engine`'s own test below: this one is the pure contract.
        let default_engine = std::sync::Arc::new(FakeEngine {
            meta: fake_meta("standard"),
            outcome: || SessionOutcome::Failed,
            attempts: Default::default(),
        });
        let mut registry = EngineRegistry::new("standard");
        registry.register(default_engine.clone());

        let requested = std::sync::Arc::new(FakeEngine {
            meta: fake_meta("premium"),
            outcome: || SessionOutcome::AtCapacity,
            attempts: Default::default(),
        });
        let requested_for_asserts = requested.clone();
        let (build_ctx, build_deps) = test_ctx_and_deps();

        let (outcome, active) =
            open_engine_session(&registry, Uuid::new_v4(), requested, build_ctx, build_deps).await;

        assert!(
            matches!(outcome, SessionOutcome::Failed),
            "no success may be manufactured when neither engine can open a session"
        );
        assert_eq!(
            active.metadata().id,
            "standard",
            "run_leg's teardown log names the engine actually tried last"
        );
        assert_eq!(
            requested_for_asserts
                .attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the requested engine is tried exactly once, not retried"
        );
        assert_eq!(
            default_engine
                .attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the default is tried exactly once, not retried"
        );
    }

    // ---- `fail_unavailable_engine` — the total-failure teardown -----------------------
    //
    // `open_engine_session`'s pure test above proves the outcome stays `Failed`; this
    // proves what `run_leg` does about it once it does: no media socket needed, because
    // `run_leg` reaches this call BEFORE it ever touches one.

    #[tokio::test]
    async fn both_engines_failing_still_tears_the_call_down_with_engine_unavailable() {
        // Same DB-gated fixture `finish_after_pump`'s tests below use — declared further
        // down in this module, but visible here regardless of textual order.
        let Some(f) = setup_answered(1000, "0.0500").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        crate::voip::reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();

        let state = f.state();
        let (_tx, rx, _o) = PeerTx::channel(4);
        let leg = PendingLeg {
            call_id: f.call,
            session_id: f.session,
            org_id: f.org,
            user_id: None,
            room: format!("ph-{}", f.tag),
            peer_id: "p".into(),
            conn: Uuid::new_v4(),
            engine_id: "standard".into(),
            phone_language: "zh".into(),
            operator_language: None,
            from_room: rx,
        };

        let err = fail_unavailable_engine(&state, &leg, "standard").await;
        assert!(matches!(err, media::MediaError::Malformed(_)));

        let (status, reason) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(status, "failed");
        assert_eq!(reason.as_deref(), Some("engine_unavailable"));
    }

    // ---- `finish_after_pump` — the normal-hangup-vs-failed-call regression -----------
    //
    // The production incident this covers (2026-09-15): a call answered ~56s earlier had
    // its media socket close, `run_leg` immediately called `end_call`, and the carrier's
    // hangup webhooks — which landed under a second later — found the row already
    // `failed`/`media_lost` and could do nothing. The dashboard showed a failed call with
    // no duration and no charge, while the carrier billed us for it.

    /// DB-gated, same fixture shape as `voip::webhook`'s tests: a plain `postgres:16`
    /// (no pgvector) makes migrations fail and this silently returns `None`, which is why
    /// every test below prints its own "skipping" line rather than just returning.
    struct Fx {
        pool: crate::db::Pool,
        org: Uuid,
        session: Uuid,
        call: Uuid,
        tag: String,
    }

    impl Fx {
        /// A `state` wired to this fixture's own pool and nothing else — `finish_after_pump`
        /// and `end_call` only ever touch `state.pool` and `state.telephony`, and leaving
        /// `telephony` `None` is exactly what a config with no VoIP provider produces.
        fn state(&self) -> crate::AppState {
            let cfg = crate::config::Config::test_with_billing("", "x".repeat(32).as_str(), 0.0);
            let mut state = crate::AppState::new(cfg);
            state.pool = Some(self.pool.clone());
            state
        }

        /// Same as [`Self::state`] but with a telephony provider wired in, for
        /// `hangup_orphaned_leg`'s tests — the only ones in this module that actually
        /// need to observe a provider call.
        fn state_with_telephony(
            &self,
            provider: Arc<dyn crate::telephony::TelephonyProvider>,
        ) -> crate::AppState {
            let mut state = self.state();
            state.telephony = Some(provider);
            state
        }
    }

    /// Builds a call already `answered` ~56s ago — the state `run_leg` finds itself in
    /// when the media pump returns, in both the regression and its fix.
    async fn setup_answered(credits: i32, price: &str) -> Option<Fx> {
        setup_answered_with_session(Uuid::new_v4(), credits, price).await
    }

    /// Same as [`setup_answered`], but under a caller-chosen session id — for
    /// `finish_after_phone_orphan`'s tests, which need the DB row filed under the SAME
    /// session id as a real `RoomManager` room (exactly how `create_phone_peer` mints it
    /// in production: the room's session id becomes the call's, not the other way round).
    async fn setup_answered_with_session(session: Uuid, credits: i32, price: &str) -> Option<Fx> {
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

        sqlx::query(
            "INSERT INTO call_sessions (id, room, org_id, kind) VALUES ($1, $2, $3, 'phone')",
        )
        .bind(session)
        .bind(format!("ph-{}", Uuid::new_v4().simple()))
        .bind(org)
        .execute(&pool)
        .await
        .unwrap();

        let answered_at = chrono::Utc::now() - chrono::Duration::seconds(56);
        let call: Uuid = sqlx::query_scalar(
            "INSERT INTO voip_calls
                (session_id, org_id, user_id, provider, direction, recipient_e164,
                 recipient_pseudonym, recipient_country, source_language, target_language,
                 engine_id, status, quoted_price_per_min, provider_leg_ids, answered_at,
                 started_at)
             VALUES ($1, $2, $3, 'mock', 'outbound', '+8613800138000', 'abc', 'CN', 'it',
                     'zh', 'standard', 'answered', $4, ARRAY[$5], $6, $6)
             RETURNING id",
        )
        .bind(session)
        .bind(org)
        .bind(user)
        .bind(price.parse::<rust_decimal::Decimal>().unwrap())
        .bind(format!("leg-{tag}"))
        .bind(answered_at)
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

    async fn call_status_and_reason(
        pool: &crate::db::Pool,
        call: Uuid,
    ) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, failure_reason FROM voip_calls WHERE id = $1")
            .bind(call)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn org_balance(pool: &crate::db::Pool, org: Uuid) -> i32 {
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Same shape as `transcripts::tests`' own `ended_at` probe: `finalize_session`
    /// stamps this column, and a phone `call_sessions` row (unlike a guest one) is
    /// never purged, so it stays queryable either way.
    async fn transcript_ended_at(
        pool: &crate::db::Pool,
        session_id: Uuid,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        sqlx::query_scalar("SELECT ended_at FROM call_sessions WHERE id = $1")
            .bind(session_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_hangup_webhook_that_lands_inside_the_grace_completes_the_call_not_fails_it() {
        // THE regression: a prompt hangup webhook (~0.7s behind the media socket closing,
        // in production) must be allowed to settle the call as a real, billable
        // conversation — not lose a race against an immediate `end_call`.
        let Some(f) = setup_answered(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        crate::voip::reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        assert_eq!(org_balance(&f.pool, f.org).await, 700);

        let state = f.state();
        let grace_task = tokio::spawn({
            let state = state.clone();
            let call_id = f.call;
            async move {
                finish_after_pump(
                    &state,
                    call_id,
                    media::PumpExit::ProviderEnded,
                    std::time::Duration::from_millis(500),
                )
                .await;
            }
        });

        // Well inside the 500ms grace, and comfortably longer than the ~0.7s production
        // gap would need if this were milliseconds instead of the real seconds.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let hangup = crate::telephony::ProviderEvent {
            provider: crate::telephony::mock::MOCK_ID,
            detail: Default::default(),
            event_id: format!("{}-hangup", f.tag),
            leg_id: crate::telephony::LegId::new(format!("leg-{}", f.tag)),
            client_state: Some(f.call.to_string()),
            occurred_at: chrono::Utc::now(),
            kind: crate::telephony::ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        };
        crate::voip::webhook::apply(&f.pool, &hangup).await.unwrap();

        grace_task.await.unwrap();

        let (status, reason) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(
            status, "completed",
            "the webhook settled it, not the grace timeout"
        );
        assert_ne!(reason.as_deref(), Some("media_lost"));

        let duration: Option<i32> =
            sqlx::query_scalar("SELECT duration_seconds FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(duration.is_some(), "a real call has a real duration");

        assert!(
            crate::voip::reservation::open_for_call(&f.pool, f.call)
                .await
                .unwrap()
                .is_none(),
            "the hold was settled, not just released"
        );
        assert_eq!(
            org_balance(&f.pool, f.org).await,
            1000 - duration.unwrap() as i32, // 0.60/min = 1 credit/sec at this price
            "the call was billed for what it actually used"
        );
    }

    #[tokio::test]
    async fn no_hangup_webhook_inside_the_grace_still_fails_the_call_and_refunds_the_hold() {
        // The complement: a media stream that dies for real, with no carrier webhook
        // coming at all, must still end up `failed/media_lost` with its hold released —
        // the grace window bounds the wait, it does not remove the fallback.
        let Some(f) = setup_answered(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        crate::voip::reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();
        assert_eq!(org_balance(&f.pool, f.org).await, 700);

        let state = f.state();
        finish_after_pump(
            &state,
            f.call,
            media::PumpExit::ProviderEnded,
            std::time::Duration::from_millis(150),
        )
        .await;

        let (status, reason) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(status, "failed");
        assert_eq!(reason.as_deref(), Some("media_lost"));

        assert!(
            crate::voip::reservation::open_for_call(&f.pool, f.call)
                .await
                .unwrap()
                .is_none(),
            "the hold must not stay open on a call nobody is settling"
        );
        assert_eq!(
            org_balance(&f.pool, f.org).await,
            1000,
            "nothing was billed — the hold came back in full"
        );
    }

    #[tokio::test]
    async fn a_room_ended_pump_fails_the_call_immediately_no_grace() {
        // The other exit reason: the room decided, not the carrier, so there is no
        // webhook to wait for. This must behave exactly as the old unconditional
        // `end_call` did — immediately, regardless of grace.
        let Some(f) = setup_answered(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        crate::voip::reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();

        let state = f.state();
        let started = std::time::Instant::now();
        finish_after_pump(
            &state,
            f.call,
            media::PumpExit::RoomEnded,
            std::time::Duration::from_secs(10),
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a room-ended pump must not wait out the provider-ended grace at all"
        );

        let (status, reason) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(status, "failed");
        assert_eq!(reason.as_deref(), Some("media_lost"));
    }

    // ---- `hangup_orphaned_leg` — hotfix 1.59.1 ----------------------------------------
    //
    // The production gap this covers: a human places a phone call from the B2B
    // dashboard, joins the room's video upgrade in a second tab, then closes that tab
    // without clicking "Hang up". `RoomManager::remove` now tears the room down when
    // only the `phone-` peer remains, but tearing the room down doesn't touch the
    // carrier — something has to actually ask it to hang up. That's this function.

    #[tokio::test]
    async fn a_human_leaving_an_orphaned_phone_room_hangs_up_the_leg_without_failing_the_call() {
        // The fix must not repeat 7312a3e2's mistake: WE are the ones ending this call
        // (not the media pump noticing a lost stream), so it would be easy to reach for
        // `end_call` and mark it `failed` on the spot. That is exactly wrong for a call
        // that ran a normal duration — it must settle normally, via the carrier's own
        // hangup webhook, same as any ordinary call end.
        let Some(f) = setup_answered(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        crate::voip::reservation::reserve(&f.pool, f.org, f.call, f.session, None, 300)
            .await
            .unwrap();

        let provider = Arc::new(crate::telephony::mock::MockTelephonyProvider::default());
        let state = f.state_with_telephony(provider.clone());

        hangup_orphaned_leg(&state, f.session).await;

        let hangups = provider
            .commands()
            .into_iter()
            .filter(|c| matches!(c, crate::telephony::mock::MockCommand::Hangup(_)))
            .count();
        assert_eq!(
            hangups, 1,
            "exactly one hangup requested for the orphaned leg"
        );

        // Not touched by us — still exactly where a live call sits, ready for the
        // carrier's own webhook to settle it normally.
        let (status, _) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(
            status, "answered",
            "not marked failed by requesting the hangup"
        );

        // The carrier's hangup webhook then arrives, same as any ordinary call end.
        let hangup = crate::telephony::ProviderEvent {
            provider: crate::telephony::mock::MOCK_ID,
            detail: Default::default(),
            event_id: format!("{}-hangup", f.tag),
            leg_id: crate::telephony::LegId::new(format!("leg-{}", f.tag)),
            client_state: Some(f.call.to_string()),
            occurred_at: chrono::Utc::now(),
            kind: crate::telephony::ProviderEventKind::Hangup {
                cause: FailureReason::Unmapped,
            },
        };
        crate::voip::webhook::apply(&f.pool, &hangup).await.unwrap();

        let (status, reason) = call_status_and_reason(&f.pool, f.call).await;
        assert_eq!(status, "completed", "settled normally, not failed");
        assert_ne!(reason.as_deref(), Some("media_lost"));

        let duration: Option<i32> =
            sqlx::query_scalar("SELECT duration_seconds FROM voip_calls WHERE id = $1")
                .bind(f.call)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(duration.is_some(), "a real call has a real duration");

        assert_eq!(
            org_balance(&f.pool, f.org).await,
            1000 - duration.unwrap() as i32,
            "billed for what it actually used, not refunded as an unbilled failure"
        );
    }

    #[tokio::test]
    async fn hangup_orphaned_leg_is_a_no_op_for_a_session_with_no_live_call() {
        // Every leave in every room — not just phone-call ones — runs through this, so a
        // session id that matches no `voip_calls` row (an ordinary human-only room) must
        // be silent, never an error and never a spurious hangup.
        let Some(f) = setup_answered(1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let provider = Arc::new(crate::telephony::mock::MockTelephonyProvider::default());
        let state = f.state_with_telephony(provider.clone());

        hangup_orphaned_leg(&state, Uuid::new_v4()).await;

        assert!(
            provider.commands().is_empty(),
            "no live call for that session id — nothing to hang up"
        );
    }

    // ---- `finish_after_phone_orphan` — hotfix 1.59.1's reconnect-race fix ------------
    //
    // `RoomManager::remove` reports `LeftPhoneOnly` instead of tearing the room down
    // synchronously, precisely so a transient WebSocket drop (mobile handoff, a WiFi
    // adapter reset) gets a chance to reconnect first. This is the grace check itself,
    // driven against a LIVE `RoomManager` + database, with a millisecond-scale `grace`
    // standing in for the real `PHONE_ORPHAN_GRACE`.

    #[tokio::test]
    async fn a_reconnect_within_the_grace_window_aborts_the_hangup() {
        let rooms = crate::rooms::RoomManager::new();
        let phone = create_phone_peer(&rooms, "ph-grace-1", "standard", "zh").expect("new room");

        let Some(f) = setup_answered_with_session(phone.session_id, 1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };

        let provider = Arc::new(crate::telephony::mock::MockTelephonyProvider::default());
        let mut state = f.state_with_telephony(provider.clone());
        state.rooms = Arc::new(rooms);
        state.transcripts = Some(crate::transcripts::TranscriptService::new(f.pool.clone()));

        let grace_task = tokio::spawn({
            let state = state.clone();
            let room = phone.room.clone();
            let session_id = phone.session_id;
            async move {
                finish_after_phone_orphan(
                    &state,
                    &room,
                    session_id,
                    std::time::Duration::from_millis(500),
                )
                .await;
            }
        });

        // Well inside the 500ms grace: the SAME peer id reconnects into the SAME room,
        // exactly like an ordinary `join()` from a fresh socket.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let (tx, rx, _overflow) = PeerTx::channel(OUT_CHANNEL_CAP);
        std::mem::forget(rx); // keep the sender alive for the duration of the test
        let human = Peer {
            id: "a".into(),
            conn: Uuid::new_v4(),
            name: "A".into(),
            lang: "it".into(),
            user_id: None,
            engine: "standard".into(),
            avatar_url: None,
            cartesia_voice_id: None,
            tx,
            speaking: Arc::new(AtomicBool::new(false)),
        };
        state
            .rooms
            .join(&phone.room, human, Visibility::Private)
            .unwrap();

        grace_task.await.unwrap();

        assert!(
            provider.commands().is_empty(),
            "a human reconnected before the grace window elapsed — nothing must be hung up"
        );
        assert_eq!(
            state.rooms.active_rooms(),
            1,
            "the room must survive the reconnect, not get torn down underneath it"
        );
        assert!(
            state.rooms.has_human_peer(&phone.room),
            "and the human must still be in it"
        );
        assert!(
            transcript_ended_at(&f.pool, phone.session_id)
                .await
                .is_none(),
            "a reconnect finds the room exactly as before this leave — its transcript \
             included, not closed out from under a call that is still going"
        );
    }

    #[tokio::test]
    async fn no_reconnect_before_the_grace_window_hangs_up_and_tears_the_room_down() {
        let rooms = crate::rooms::RoomManager::new();
        let phone = create_phone_peer(&rooms, "ph-grace-2", "standard", "zh").expect("new room");

        let Some(f) = setup_answered_with_session(phone.session_id, 1000, "0.60").await else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };

        let provider = Arc::new(crate::telephony::mock::MockTelephonyProvider::default());
        let mut state = f.state_with_telephony(provider.clone());
        state.rooms = Arc::new(rooms);
        state.transcripts = Some(crate::transcripts::TranscriptService::new(f.pool.clone()));

        finish_after_phone_orphan(
            &state,
            &phone.room,
            phone.session_id,
            std::time::Duration::from_millis(150),
        )
        .await;

        let hangups = provider
            .commands()
            .into_iter()
            .filter(|c| matches!(c, crate::telephony::mock::MockCommand::Hangup(_)))
            .count();
        assert_eq!(
            hangups, 1,
            "nobody reconnected — exactly one hangup requested for the orphaned leg"
        );
        assert_eq!(
            state.rooms.active_rooms(),
            0,
            "and the room itself ends up torn down, not left dangling"
        );
        assert!(
            transcript_ended_at(&f.pool, phone.session_id)
                .await
                .is_some(),
            "nobody reconnected — the transcript is finalized exactly once, alongside the hangup"
        );
    }
}
