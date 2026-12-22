//! The **Pro** engine: OpenAI GPT-Realtime-Translate (spec 0093).
//!
//! End-to-end speech-to-speech (the "Pro" tier). For one speaker we open **one OpenAI
//! realtime session per distinct target language** in the room (deduped, capped by a
//! process-wide semaphore), stream the speaker's PCM16 audio to all of them, and
//! map each session's transcript deltas to room subtitles. Because OpenAI emits
//! append-only deltas with no segment boundary, captions are segmented by an idle
//! debounce. Translated **audio** deltas are forwarded to listeners. Its stable
//! persisted id is the literal `"premium"` ([`super::OPENAI_ID`]) — a historical
//! value from before the Pro/Premium label swap, kept so billing data stays valid.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::{SinkExt as _, StreamExt as _};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval, sleep, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::config::OpenAiConfig;
use crate::deepgram::SpeakerCtx;
use crate::glossary::GlossaryService;
use crate::protocol::ServerMessage;
use crate::rooms::RoomManager;
use crate::transcripts::{EventKind, TranscriptEvent, TranscriptService};
use crate::translator::Translator;

use super::metadata::{EngineCapabilities, EngineMetadata};
use super::openai::{self, OaSink, OaSource, OpenAiEvent};
use super::{
    reconcile_langs, with_standing_target, PrimaryClaim, SessionDeps, SessionOutcome,
    TranscriptWriter, TranslationEngine, OPENAI_ID,
};

/// Capacity of the speaker's bounded audio channel (mirrors the Standard path).
const AUDIO_CHANNEL_CAP: usize = 256;

/// Per-session audio buffer. Each language session drains its own copy; if one
/// stalls (slow/reconnecting), its buffer fills and we drop its chunks rather than
/// back-pressuring the other sessions or the speaker.
const PER_SESSION_AUDIO_CAP: usize = 128;

/// Idle gap (ms) after which the accumulated transcript is flushed as a final
/// caption — OpenAI sends no segment/`done` boundary, so a pause delimits a
/// sentence (an idle-gap boundary, like a streaming ASR's utterance-end signal).
const SEGMENT_IDLE_MS: u64 = 900;

/// Reconnect backoff bounds (ms) and the cap on *consecutive* failed re-opens
/// before a language session gives up (a persistent failure, e.g. a bad key).
const RECONNECT_BASE_MS: u64 = 500;
const RECONNECT_MAX_MS: u64 = 8000;
const MAX_OPEN_FAILURES: u32 = 6;

/// How often a live session re-checks the room's target languages. Targets are fixed
/// at the first `Start`, so a peer who joins (or whose `auto` language resolves)
/// *after* the speaker began talking would never be translated for — a new language is
/// added/removed within this interval instead. Cheap (a room-map read per active
/// speaker); 1 s keeps a new joiner's wait short.
const RECONCILE_MS: u64 = 1000;

/// Why a single OpenAI connection ended.
enum ConnOutcome {
    /// The speaker stopped (audio channel closed) — the session is done.
    AudioClosed,
    /// The connection dropped unexpectedly — reconnect with backoff.
    Dropped,
}

/// OpenAI GPT-Realtime-Translate, behind the engine trait.
pub struct ProEngine {
    meta: EngineMetadata,
    config: OpenAiConfig,
    /// Process-wide cap on concurrent OpenAI sessions (group-room backpressure).
    sessions: Arc<Semaphore>,
}

impl ProEngine {
    pub fn new(config: &OpenAiConfig) -> Self {
        // OpenAI's 13 realtime-translate output languages, from the shared map (spec 0102).
        let langs: Vec<String> = super::langmap::tier_output_langs("pro");
        let meta = EngineMetadata {
            id: OPENAI_ID.to_string(),
            display_name: "Pro".to_string(),
            tier: "pro".to_string(),
            description: "Natural speech-to-speech translation by OpenAI \
                          GPT-Realtime-Translate — translated voice and matching \
                          subtitles generated together."
                .to_string(),
            cost_per_minute: config.cost_per_minute,
            markup: config.markup,
            input_languages: langs.clone(),
            output_languages: langs,
            capabilities: EngineCapabilities {
                translated_audio: true,
                cost_scales_per_language: true,
                client_direct: false,
                max_room_size: 4,
            },
        };
        Self {
            meta,
            config: config.clone(),
            sessions: Arc::new(Semaphore::new(config.max_sessions.max(1))),
        }
    }
}

#[async_trait]
impl TranslationEngine for ProEngine {
    fn metadata(&self) -> &EngineMetadata {
        &self.meta
    }

    async fn start_session(&self, ctx: SpeakerCtx, deps: SessionDeps) -> SessionOutcome {
        // INITIAL target languages = distinct OTHER languages in the room, excluding
        // the speaker's own (translating to the source language is a no-op).
        // `run_session` then reconciles these live against room membership, so a peer
        // who joins (or whose `auto` resolves) after Start is picked up too.
        // Listener-pays (spec 0099): a paid OpenAI session is opened for a language
        // only when a listener of that language chose THIS engine; otherwise every
        // distinct other language (legacy speaker-pays).
        let mut targets = if deps.listener_pays {
            deps.rooms
                .target_langs_for_engine(&ctx.room, &ctx.speaker_id, OPENAI_ID)
        } else {
            deps.rooms.get_room_languages(&ctx.room, &ctx.speaker_id)
        };
        targets = with_standing_target(targets, ctx.standing_target.as_deref());
        targets.retain(|l| l != &ctx.speaker_lang);
        tracing::info!(
            speaker = %ctx.speaker_id,
            source = %ctx.speaker_lang,
            ?targets,
            "pro: start_session"
        );

        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(AUDIO_CHANNEL_CAP);

        // Reserve one upstream-session permit per INITIAL target language —
        // all-or-nothing and WITHOUT blocking (spec 0094). If we can't get them all
        // right now the engine is at capacity, so the caller falls back to Standard
        // rather than queueing the speaker silently. Dropping `initial` on the early
        // return releases any we already took. Empty targets (alone / all same
        // language) reserve nothing — zero cost — but we still spawn the session so it
        // picks up later joiners by reconcile.
        let mut initial = Vec::with_capacity(targets.len());
        for lang in targets {
            match self.sessions.clone().try_acquire_owned() {
                Ok(permit) => initial.push((lang, permit)),
                Err(_) => return SessionOutcome::AtCapacity,
            }
        }

        tokio::spawn(run_session(
            self.config.clone(),
            ctx,
            deps,
            self.sessions.clone(),
            initial,
            audio_rx,
        ));
        SessionOutcome::Started(audio_tx)
    }
}

/// Coordinator for one speaker: keep one self-contained, reconnecting task per
/// *currently-present* target language and fan the speaker's captured PCM16 to all of
/// them — while **reconciling** the language set against live room membership so a late
/// joiner (or a now-resolved `auto` language) starts being translated for without
/// restarting the existing sessions. `initial` carries the targets known at `Start`
/// (each with a pre-acquired permit); it may be empty.
async fn run_session(
    config: OpenAiConfig,
    ctx: SpeakerCtx,
    deps: SessionDeps,
    sessions: Arc<Semaphore>,
    initial: Vec<(String, OwnedSemaphorePermit)>,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
) {
    // lang → its audio feed. A language session self-exits (flush, close the OpenAI
    // session, release its permit) when its feed sender is dropped, so removing a
    // language is just a map removal. `primary` is the role of echoing the speaker's own
    // words back to them — held by one language session at a time so the echo isn't
    // duplicated, and handed on rather than stranded when that session ends.
    let mut active: HashMap<String, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let primary = PrimaryClaim::default();
    for (lang, permit) in initial {
        spawn_lang_session(&config, &deps, &ctx, lang, permit, &mut active, &primary);
    }

    let mut reconcile = interval(Duration::from_millis(RECONCILE_MS));
    reconcile.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            chunk = audio_rx.recv() => match chunk {
                // Fan each captured PCM16 chunk to every session. `try_send` so one
                // stalled / reconnecting session never blocks the others (its buffer
                // just drops).
                Some(chunk) => {
                    for feed in active.values() {
                        let _ = feed.try_send(chunk.clone());
                    }
                }
                // Speaker stopped: dropping `active` closes every feed → each task
                // flushes, closes its OpenAI session, releases its permit, and exits.
                None => return,
            },
            _ = reconcile.tick() => {
                let mut want = if deps.listener_pays {
                    deps.rooms
                        .target_langs_for_engine(&ctx.room, &ctx.speaker_id, OPENAI_ID)
                } else {
                    deps.rooms.get_room_languages(&ctx.room, &ctx.speaker_id)
                };
                want = with_standing_target(want, ctx.standing_target.as_deref());
                want.retain(|l| l != &ctx.speaker_lang);
                let active_keys: HashSet<String> = active.keys().cloned().collect();
                let (to_drop, to_add) = reconcile_langs(&active_keys, &want);
                // Drop languages whose listeners all left / switched away: removing the
                // feed sender ends that task and frees its permit.
                for lang in &to_drop {
                    active.remove(lang);
                    // Hand the speaker-echo role back now: this session is going away,
                    // and a survivor re-elects itself the moment it next needs it.
                    primary.release(lang);
                }
                // Add newly-present languages, best-effort: if the engine is at capacity
                // right now, skip and retry next tick when a permit frees (never tear
                // down the languages already streaming).
                for lang in to_add {
                    match sessions.clone().try_acquire_owned() {
                        Ok(permit) => {
                            spawn_lang_session(&config, &deps, &ctx, lang, permit, &mut active, &primary);
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

/// Spawn the reconnecting upstream task for one target `lang`, register its audio
/// feed in `active`, and hand it the engine's `primary` claim — the session that echoes
/// the speaker's own words takes that role on demand rather than being told at spawn.
fn spawn_lang_session(
    config: &OpenAiConfig,
    deps: &SessionDeps,
    ctx: &SpeakerCtx,
    lang: String,
    permit: OwnedSemaphorePermit,
    active: &mut HashMap<String, mpsc::Sender<Vec<u8>>>,
    primary: &PrimaryClaim,
) {
    let (feed_tx, feed_rx) = mpsc::channel::<Vec<u8>>(PER_SESSION_AUDIO_CAP);
    let reader = SessionReader {
        lang: lang.clone(),
        primary: primary.clone(),
        rooms: deps.rooms.clone(),
        transcripts: deps.transcripts.clone(),
        room: ctx.room.clone(),
        speaker_id: ctx.speaker_id.clone(),
        speaker_name: ctx.speaker_name.clone(),
        source_lang: ctx.speaker_lang.clone(),
        standing_target: ctx.standing_target.clone(),
        session_id: ctx.session_id,
        speaker_user_id: ctx.speaker_user_id,
        listener_pays: deps.listener_pays,
        translator: deps.translator.clone(),
        glossary: ctx.glossary.clone(),
        writer: deps.transcript_writer.clone(),
        writer_id: TranscriptWriter::next_id(),
    };
    tokio::spawn(session_task(config.clone(), reader, feed_rx, permit));
    active.insert(lang, feed_tx);
}

/// One target language: keep an OpenAI session alive across transient drops,
/// reconnecting with capped exponential backoff. Exits when the speaker stops or
/// after too many consecutive failed re-opens.
async fn session_task(
    config: OpenAiConfig,
    reader: SessionReader,
    feed_rx: mpsc::Receiver<Vec<u8>>,
    permit: OwnedSemaphorePermit,
) {
    let (writer, writer_id) = (reader.writer.clone(), reader.writer_id);
    let (primary, lang) = (reader.primary.clone(), reader.lang.clone());
    reconnect_loop(config, reader, feed_rx, permit).await;
    // Give the speaker-echo role back. Keyed by language, so a language dropped and
    // re-added inside one teardown could see this release free the NEW session's hold —
    // harmless, because the claim is then simply vacant and the next session to emit
    // takes it. Two sessions can never hold it at once, which is the property that
    // matters.
    primary.release(&lang);
    // Hand the transcript claim back however this session ended, so the turn's remaining
    // sessions re-elect a writer instead of going unrecorded.
    writer.release(&writer_id);
}

async fn reconnect_loop(
    config: OpenAiConfig,
    reader: SessionReader,
    mut feed_rx: mpsc::Receiver<Vec<u8>>,
    _permit: OwnedSemaphorePermit,
) {
    let mut failures: u32 = 0;
    loop {
        match openai::open_session(&config, &reader.lang).await {
            Ok((sink, source)) => {
                failures = 0; // a successful connect resets the failure budget
                match run_connection(sink, source, &mut feed_rx, &reader).await {
                    ConnOutcome::AudioClosed => return,
                    ConnOutcome::Dropped => {
                        tracing::warn!(lang = %reader.lang, "openai session dropped — reconnecting");
                        reader.primary.release(&reader.lang);
                    }
                }
            }
            Err(e) => {
                failures += 1;
                tracing::warn!(lang = %reader.lang, failures, "openai open failed: {e}");
                if failures >= MAX_OPEN_FAILURES {
                    tracing::error!(lang = %reader.lang, "openai session giving up");
                    return;
                }
            }
        }
        // Backoff before the next attempt. A speaker who stopped mid-backoff is
        // detected on the next connection (its first recv yields a closed channel),
        // or right here when the feed channel has closed.
        let backoff = (RECONNECT_BASE_MS << failures.min(4)).min(RECONNECT_MAX_MS);
        sleep(Duration::from_millis(backoff)).await;
        if feed_rx.is_closed() {
            return;
        }
    }
}

/// Drive one live OpenAI connection: forward audio, map transcript/audio deltas to
/// subtitles, and segment captions by idle debounce. Returns how it ended so the
/// caller can reconnect or finish.
async fn run_connection(
    mut sink: OaSink,
    mut source: OaSource,
    feed_rx: &mut mpsc::Receiver<Vec<u8>>,
    reader: &SessionReader,
) -> ConnOutcome {
    let mut original = String::new(); // speaker's words (input transcript)
    let mut translated = String::new(); // this session's output language
    let mut dirty = false;
    let mut audio_seq: u64 = 0; // orders translated-audio chunks for the client
    let idle = sleep(Duration::from_millis(SEGMENT_IDLE_MS));
    tokio::pin!(idle);

    loop {
        tokio::select! {
            chunk = feed_rx.recv() => match chunk {
                Some(c) => {
                    let _ = sink.send(Message::text(openai::audio_append_json(&c))).await;
                }
                None => {
                    // Speaker stopped: flush, ask the server to close, finish.
                    if dirty {
                        reader.flush_final(&original, &translated);
                    }
                    let _ = sink.send(Message::text(openai::session_close_json())).await;
                    let _ = sink.close().await;
                    return ConnOutcome::AudioClosed;
                }
            },
            msg = source.next() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => {
                        if dirty { reader.flush_final(&original, &translated); }
                        return ConnOutcome::Dropped;
                    }
                    Some(Ok(_)) => continue, // ping/pong/binary
                    Some(Err(e)) => {
                        tracing::warn!("openai stream error: {e}");
                        if dirty { reader.flush_final(&original, &translated); }
                        return ConnOutcome::Dropped;
                    }
                };
                match openai::parse_openai_event(text.as_str()) {
                    OpenAiEvent::InputTranscriptDelta(d) => {
                        original.push_str(&d);
                        dirty = true;
                        if reader.is_primary() {
                            reader.emit_interim_to_speaker(&original);
                            reader.emit_interim_to_source_listeners(&original);
                        }
                        idle.as_mut().reset(Instant::now() + Duration::from_millis(SEGMENT_IDLE_MS));
                    }
                    OpenAiEvent::OutputTranscriptDelta(d) => {
                        translated.push_str(&d);
                        dirty = true;
                        reader.emit_interim_to_lang(&translated, &original);
                        idle.as_mut().reset(Instant::now() + Duration::from_millis(SEGMENT_IDLE_MS));
                    }
                    OpenAiEvent::OutputAudioDelta(pcm) => {
                        reader.emit_audio(audio_seq, &pcm);
                        audio_seq += 1;
                    }
                    // A `closed` we didn't initiate (our own close path returns
                    // above without reading it) is an unexpected drop → reconnect.
                    OpenAiEvent::Closed => {
                        if dirty { reader.flush_final(&original, &translated); }
                        return ConnOutcome::Dropped;
                    }
                    // Errors are documented as recoverable (the session stays open),
                    // so log and keep going rather than tearing down.
                    OpenAiEvent::Error(e) => {
                        tracing::warn!(lang = %reader.lang, "openai session error: {e}");
                    }
                    OpenAiEvent::Other => {}
                }
            }
            _ = &mut idle => {
                if dirty {
                    reader.flush_final(&original, &translated);
                    original.clear();
                    translated.clear();
                    dirty = false;
                }
                idle.as_mut().reset(Instant::now() + Duration::from_secs(3600));
            }
        }
    }
}

/// Emit context for one language session — turns transcript/audio into subtitles.
#[derive(Clone)]
struct SessionReader {
    lang: String,
    /// The speaker-echo role for THIS engine, shared with its sibling language
    /// sessions. Asked per event via [`Self::is_primary`] — never cached, because the
    /// holder changes when a language leaves the room or an upstream drops.
    primary: PrimaryClaim,
    rooms: Arc<RoomManager>,
    transcripts: Option<TranscriptService>,
    room: String,
    speaker_id: String,
    speaker_name: String,
    source_lang: String,
    /// See [`SpeakerCtx::standing_target`].
    standing_target: Option<String>,
    session_id: Uuid,
    speaker_user_id: Option<Uuid>,
    /// Listener-pays (spec 0099): deliver this OpenAI output only to the listeners
    /// who chose OpenAI ("Pro"), not every listener of the language (a Standard or
    /// Gemini listener of the same language is served by their own engine).
    listener_pays: bool,
    /// Groq fallback for the subtitle TEXT when OpenAI ships an empty output
    /// transcript for a segment (see [`Self::flush_final`]), and the source of the
    /// stored segment's translation map (see [`Self::record_segment`]).
    translator: Translator,
    /// Room glossary, applied to the stored translations as `handle_chat` does for chat.
    glossary: Option<GlossaryService>,
    /// Who persists this turn's segments, shared with every other language session AND
    /// every other engine running on the same speaker. See [`TranscriptWriter`].
    writer: TranscriptWriter,
    /// This session's identity within that claim.
    writer_id: u64,
}

impl SessionReader {
    /// Whether this session currently owes the speaker their own words back (and owes a
    /// source-language caption to the listeners who share the speaker's language).
    ///
    /// Asked per event rather than decided once at spawn: the holder is whichever sibling
    /// session took the role, and it moves when a language leaves the room or an upstream
    /// connection drops. A vacant role is taken here, so the job never goes unowned while
    /// sessions are still running.
    fn is_primary(&self) -> bool {
        self.primary.owns(&self.lang)
    }

    /// Deliver one output frame to this language's listeners. In listener-pays mode
    /// that's the `(lang, OpenAI)` subset; otherwise every listener of the language.
    fn deliver(&self, message: &str) {
        if self.listener_pays {
            self.rooms
                .broadcast_to_lang_engine(&self.room, &self.lang, OPENAI_ID, message);
        } else {
            self.rooms
                .broadcast_to_lang(&self.room, &self.lang, message);
        }
    }

    /// Live translated caption to the listeners of this session's language.
    fn emit_interim_to_lang(&self, translated: &str, original: &str) {
        self.deliver(
            &ServerMessage::SubtitleInterim {
                speaker_id: self.speaker_id.clone(),
                speaker_name: self.speaker_name.clone(),
                text: translated.to_string(),
                lang: self.source_lang.clone(),
                // `text` is a translation here, so the ORIGINAL rides along and a
                // dual-language client can stream both lines instead of waiting a
                // whole idle gap for the final.
                original: (!original.trim().is_empty()).then(|| original.trim().to_string()),
            }
            .to_json(),
        );
    }

    /// Forward one translated-audio chunk to the listeners of this language. The
    /// PCM was base64-decoded on parse (validating it); re-encode for the JSON
    /// frame the client plays via its AudioWorklet.
    fn emit_audio(&self, seq: u64, pcm16: &[u8]) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(pcm16);
        self.deliver(
            &ServerMessage::TranslatedAudio {
                speaker_id: self.speaker_id.clone(),
                lang: self.lang.clone(),
                seq,
                pcm16_b64: b64,
            }
            .to_json(),
        );
    }

    /// Live original caption back to the speaker (their own words).
    fn emit_interim_to_speaker(&self, original: &str) {
        self.rooms.relay_to_peer(
            &self.room,
            &self.speaker_id,
            &ServerMessage::SubtitleInterim {
                speaker_id: self.speaker_id.clone(),
                speaker_name: self.speaker_name.clone(),
                text: original.to_string(),
                lang: self.source_lang.clone(),
                original: None,
            }
            .to_json(),
        );
    }

    /// Deliver an ORIGINAL-language caption to LISTENERS whose output language is the
    /// speaker's source language. No per-language session serves them (source→source is
    /// not translated), so without this they'd see nothing while the speaker uses Pro —
    /// unlike Standard, which captions everyone. The speaker is excluded (they get their
    /// own via `emit_interim_to_speaker`); in listener-pays only same-language Pro
    /// listeners are targeted, so a Standard listener's own captions aren't doubled.
    fn deliver_source(&self, message: &str) {
        if self.listener_pays {
            self.rooms.broadcast_to_lang_engine_except(
                &self.room,
                &self.source_lang,
                OPENAI_ID,
                &self.speaker_id,
                message,
            );
        } else {
            self.rooms.broadcast_to_lang_except(
                &self.room,
                &self.source_lang,
                &self.speaker_id,
                message,
            );
        }
    }

    /// Live original caption to same-language listeners (see [`deliver_source`]).
    fn emit_interim_to_source_listeners(&self, original: &str) {
        self.deliver_source(
            &ServerMessage::SubtitleInterim {
                speaker_id: self.speaker_id.clone(),
                speaker_name: self.speaker_name.clone(),
                text: original.to_string(),
                lang: self.source_lang.clone(),
                original: None,
            }
            .to_json(),
        );
    }

    /// Final original caption to same-language listeners: a `subtitle_final` whose
    /// translations map carries the SOURCE language = the original text, so those listeners
    /// resolve `translations[my_lang]` to it. Does NOT record — the per-target `flush_final`
    /// already persists the segment once.
    fn flush_final_to_source_listeners(&self, original: &str) {
        let original = original.trim();
        if original.is_empty() {
            return;
        }
        let mut translations = HashMap::new();
        translations.insert(self.source_lang.clone(), original.to_string());
        self.deliver_source(
            &ServerMessage::SubtitleFinal {
                speaker_id: self.speaker_id.clone(),
                speaker_name: self.speaker_name.clone(),
                original: original.to_string(),
                lang: self.source_lang.clone(),
                translations,
            }
            .to_json(),
        );
    }

    /// Finalize a segment: record it (once) and broadcast a `subtitle_final` to
    /// the listeners of this language. The translations map carries this one
    /// language; each language's listeners get their own targeted message — so a
    /// listener never sees text that differs from the audio they hear.
    ///
    /// OpenAI's gpt-realtime-translate intermittently ships an EMPTY output
    /// transcript for a segment even though it translated the AUDIO fine, leaving the
    /// caption with no translated text — so the client falls back to the untranslated
    /// original ("Pro subtitles show the original, never the translation"). When that
    /// happens we recover the caption text off the reliable Groq path (the same one
    /// the Standard tier uses) in a spawned task, so the audio pipeline is never
    /// stalled waiting on it. If Groq also fails we deliver the empty translation, so
    /// behaviour is never worse than today.
    fn flush_final(&self, original: &str, translated: &str) {
        let original = original.trim().to_string();
        let translated = translated.trim().to_string();
        if translated.is_empty() && original.is_empty() {
            return;
        }
        // Same-language listeners are captioned in the original immediately (they hear
        // the speaker's real voice — no translation involved), regardless of whether
        // the translated text below needs recovering.
        if self.is_primary() {
            self.flush_final_to_source_listeners(&original);
        }
        // Timestamp the segment now (when spoken), not after any Groq round-trip, so
        // transcript ordering matches reality.
        let ts = Utc::now();
        if !translated.is_empty() {
            self.emit_translated(&original, &translated, ts);
            return;
        }
        // Empty upstream transcript → recover the caption text via Groq without
        // blocking the audio loop. `SessionReader` is cheap to clone (Arc/String).
        let reader = self.clone();
        tokio::spawn(async move {
            let recovered = reader
                .translator
                .translate_one(&original, &reader.source_lang, &reader.lang, None)
                .await
                .map(|(text, _hit)| text)
                .unwrap_or_default();
            reader.emit_translated(&original, &recovered, ts);
        });
    }

    /// Persist this utterance to the transcript — from the ONE session of the turn that
    /// holds the writer claim, so a room with N target languages (or two engines under
    /// listener-pays) stores one row per utterance instead of N identical ones.
    ///
    /// The stored translations come from Groq rather than from this session's realtime
    /// output: this session only knows its own target language, so persisting what it has
    /// would store a single-key map and lose every other language in the room.
    /// `translate_fanout` seeds the map with the source language too, so a viewer who
    /// shares the speaker's language reads the original words.
    ///
    /// Fire-and-forget — the Groq round-trip never sits on the caption path. `ts` is the
    /// caller's spoken-at stamp, so transcript order survives the await.
    fn record_segment(&self, original: &str, ts: DateTime<Utc>) {
        let original = original.trim().to_string();
        if original.is_empty() {
            return;
        }
        let Some(svc) = self.transcripts.clone() else {
            return;
        };
        if !self.writer.owns(&self.writer_id) {
            return;
        }
        let targets = with_standing_target(
            self.rooms.get_room_languages(&self.room, &self.speaker_id),
            self.standing_target.as_deref(),
        );
        let glossary = self.glossary.as_ref().and_then(|g| g.cached(&self.room));
        let translator = self.translator.clone();
        let source_lang = self.source_lang.clone();
        let (speaker_id, speaker_name) = (self.speaker_id.clone(), self.speaker_name.clone());
        let (session_id, speaker_user_id) = (self.session_id, self.speaker_user_id);
        tokio::spawn(async move {
            let translations = translator
                .translate_fanout(&original, &source_lang, &targets, glossary.as_deref())
                .await;
            svc.record(TranscriptEvent {
                session_id,
                kind: EventKind::Speech,
                speaker_peer_id: speaker_id,
                speaker_user_id,
                speaker_name,
                original_text: original,
                original_lang: source_lang,
                translations,
                ts,
            });
        });
    }

    /// Record the segment (once) and deliver the translated `subtitle_final` to this
    /// language's listeners. `translated` may be empty (upstream AND the Groq fallback
    /// both blank) — the client then shows the original source line. Shared by the
    /// synchronous path and the empty-transcript recovery in [`Self::flush_final`].
    fn emit_translated(&self, original: &str, translated: &str, ts: DateTime<Utc>) {
        let mut translations = HashMap::new();
        translations.insert(self.lang.clone(), translated.to_string());
        self.record_segment(original, ts);
        self.deliver(
            &ServerMessage::SubtitleFinal {
                speaker_id: self.speaker_id.clone(),
                speaker_name: self.speaker_name.clone(),
                original: original.to_string(),
                lang: self.source_lang.clone(),
                translations,
            }
            .to_json(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moderation::Moderator;
    use crate::rooms::{Peer, PeerTx, RoomManager, Visibility};

    fn cfg(max_sessions: usize) -> OpenAiConfig {
        OpenAiConfig {
            api_key: "k".into(),
            model: "gpt-realtime-translate".into(),
            cost_per_minute: 0.04,
            markup: 0.5,
            max_sessions,
            realtime_base_url: crate::config::OPENAI_DEFAULT_REALTIME_BASE.into(),
            voice: None,
        }
    }

    fn join_peer(rm: &RoomManager, room: &str, id: &str, lang: &str) {
        let (tx, rx, _ovf) = PeerTx::channel(8);
        std::mem::forget(rx); // keep the sender alive so the peer isn't pruned
        let peer = Peer {
            id: id.into(),
            conn: Uuid::new_v4(),
            name: id.into(),
            lang: lang.into(),
            user_id: None,
            engine: "standard".to_string(),
            avatar_url: None,
            cartesia_voice_id: None,
            tx,
            speaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        rm.join(room, peer, Visibility::Private).unwrap();
    }

    fn deps(rm: RoomManager) -> SessionDeps {
        SessionDeps {
            rooms: Arc::new(rm),
            moderator: Arc::new(Moderator::from_env()),
            transcripts: None,
            participant_row: None,
            listener_pays: false,
            translator: Translator::new(crate::groq::Groq::new(
                "k".into(),
                "openai/gpt-oss-20b".into(),
            )),
            transcript_writer: Default::default(),
        }
    }

    fn speaker_ctx(room: &str, id: &str, lang: &str) -> SpeakerCtx {
        SpeakerCtx {
            room: room.into(),
            speaker_id: id.into(),
            speaker_name: id.into(),
            speaker_lang: lang.into(),
            session_id: Uuid::new_v4(),
            speaker_user_id: None,
            glossary: None,
            segmentation: None,
            standing_target: None,
        }
    }

    #[tokio::test]
    async fn at_capacity_returns_atcapacity() {
        // One permit, already taken → no free upstream session for the one target
        // language, so the caller is told to fall back to Standard (spec 0094).
        let engine = ProEngine::new(&cfg(1));
        let _held = engine.sessions.clone().acquire_owned().await.unwrap();

        let rm = RoomManager::new();
        join_peer(&rm, "r", "spk", "it");
        join_peer(&rm, "r", "lis", "en"); // one distinct target language

        let out = engine
            .start_session(speaker_ctx("r", "spk", "it"), deps(rm))
            .await;
        assert!(matches!(out, SessionOutcome::AtCapacity));
    }

    #[tokio::test]
    async fn no_targets_returns_started() {
        // Speaker alone → nothing to translate → Started (no permit, no upstream
        // session, no cost), so the call flows normally.
        let engine = ProEngine::new(&cfg(4));
        let rm = RoomManager::new();
        join_peer(&rm, "r", "spk", "it");

        let out = engine
            .start_session(speaker_ctx("r", "spk", "it"), deps(rm))
            .await;
        assert!(matches!(out, SessionOutcome::Started(_)));
    }

    /// Join a peer and keep its receiver so the test can assert what it was sent.
    fn join_peer_rx(
        rm: &RoomManager,
        room: &str,
        id: &str,
        lang: &str,
    ) -> tokio::sync::mpsc::Receiver<String> {
        let (tx, rx, _ovf) = PeerTx::channel(8);
        let peer = Peer {
            id: id.into(),
            conn: Uuid::new_v4(),
            name: id.into(),
            lang: lang.into(),
            user_id: None,
            engine: "standard".to_string(),
            avatar_url: None,
            cartesia_voice_id: None,
            tx,
            speaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        rm.join(room, peer, Visibility::Private).unwrap();
        rx
    }

    /// A primary reader for speaker `spk` (source `it`) translating into `target_lang`,
    /// in speaker-pays mode (delivers to every listener of the language).
    fn reader(rm: Arc<RoomManager>, target_lang: &str) -> SessionReader {
        SessionReader {
            lang: target_lang.into(),
            primary: Default::default(),
            rooms: rm,
            transcripts: None,
            room: "r".into(),
            speaker_id: "spk".into(),
            speaker_name: "spk".into(),
            source_lang: "it".into(),
            standing_target: None,
            session_id: Uuid::new_v4(),
            speaker_user_id: None,
            listener_pays: false,
            translator: Translator::new(crate::groq::Groq::new(
                "k".into(),
                "openai/gpt-oss-20b".into(),
            )),
            glossary: None,
            writer: Default::default(),
            writer_id: TranscriptWriter::next_id(),
        }
    }

    #[tokio::test]
    async fn flush_final_delivers_translation_to_foreign_listener() {
        // Healthy path: OpenAI supplied the translated transcript, so a foreign listener
        // receives a `subtitle_final` whose translations map carries THEIR language — the
        // caption they read is the translation, not the untranslated original.
        let rm = Arc::new(RoomManager::new());
        join_peer(&rm, "r", "spk", "it");
        let mut r_lis = join_peer_rx(&rm, "r", "lis", "en");

        reader(rm.clone(), "en").flush_final("ciao a tutti", "hello everyone");

        let msg = r_lis.try_recv().expect("foreign listener captioned");
        assert!(
            msg.contains(r#""type":"subtitle_final""#),
            "is a final: {msg}"
        );
        assert!(
            msg.contains("hello everyone"),
            "carries the translation, not just the original: {msg}"
        );
    }

    #[tokio::test]
    async fn flush_final_ignores_a_fully_empty_segment() {
        // Nothing spoken AND nothing translated → no caption at all (never a blank frame).
        let rm = Arc::new(RoomManager::new());
        join_peer(&rm, "r", "spk", "it");
        let mut r_lis = join_peer_rx(&rm, "r", "lis", "en");

        reader(rm.clone(), "en").flush_final("   ", "  ");

        assert!(r_lis.try_recv().is_err(), "empty segment delivers nothing");
    }

    // -----------------------------------------------------------------------
    // Against the stand-in provider
    //
    // Everything above this point is a pure function or a capacity check: the
    // socket to OpenAI was the wall. `OPENAI_REALTIME_BASE_URL` moves it to
    // `realtime_mock`, so the same client code that production runs drives the
    // session, the reader, the reconnect and the teardown — only the host differs.
    // -----------------------------------------------------------------------

    use crate::engine::realtime_mock::{Dialect, RealtimeMock, Reply};

    /// [`cfg`], pointed at a stand-in instead of OpenAI.
    fn cfg_against(mock: &RealtimeMock, max_sessions: usize) -> OpenAiConfig {
        OpenAiConfig {
            realtime_base_url: mock.base_url(),
            ..cfg(max_sessions)
        }
    }

    /// Start a Pro session for an Italian speaker with one English listener, and
    /// return the audio sink plus the listener's receiver.
    async fn session_with(
        mock: &RealtimeMock,
    ) -> (
        tokio::sync::mpsc::Sender<Vec<u8>>,
        tokio::sync::mpsc::Receiver<String>,
    ) {
        let rm = Arc::new(RoomManager::new());
        join_peer(&rm, "r", "spk", "it");
        let listener = join_peer_rx(&rm, "r", "lis", "en");

        let engine = ProEngine::new(&cfg_against(mock, 4));
        let mut deps = deps(RoomManager::new());
        deps.rooms = rm;
        let tx = match engine
            .start_session(speaker_ctx("r", "spk", "it"), deps)
            .await
        {
            SessionOutcome::Started(tx) => tx,
            SessionOutcome::AtCapacity => panic!("session did not start: at capacity"),
            _ => panic!("session did not start"),
        };
        (tx, listener)
    }

    /// Read frames until one satisfies `wanted`, or give up.
    async fn wait_for(
        rx: &mut tokio::sync::mpsc::Receiver<String>,
        wanted: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let deadline = Duration::from_secs(5);
        while let Ok(Some(msg)) = tokio::time::timeout(deadline, rx.recv()).await {
            if wanted(&msg) {
                return Some(msg);
            }
        }
        None
    }

    #[tokio::test]
    async fn a_session_configures_its_output_language_before_sending_audio() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        let (tx, _lis) = session_with(&mock).await;
        let _ = tx.send(vec![0u8; 320]).await;
        sleep(Duration::from_millis(300)).await;

        // `session.update` must land first: it carries the output language AND the
        // input-transcription model, without which OpenAI never sends the speaker's
        // own words and `original` is silently always empty.
        let frames = mock.received();
        assert!(!frames.is_empty(), "the engine never spoke to the provider");
        assert!(
            frames[0].contains("session.update"),
            "first frame should configure the session: {}",
            frames[0]
        );
        assert!(
            frames[0].contains("transcription"),
            "input transcription must be enabled: {}",
            frames[0]
        );
        assert!(
            frames[0].contains("\"en\""),
            "output language: {}",
            frames[0]
        );
    }

    #[tokio::test]
    async fn audio_reaches_the_provider_as_base64_appends() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        let (tx, _lis) = session_with(&mock).await;
        let _ = tx.send(vec![7u8; 640]).await;
        sleep(Duration::from_millis(300)).await;

        assert!(
            mock.saw_type("session.input_audio_buffer.append"),
            "frames: {:?}",
            mock.received()
        );
    }

    #[tokio::test]
    async fn a_translated_transcript_reaches_a_foreign_listener() {
        // The whole point of the engine, end to end: Italian in, English caption
        // out, over the real client and the real reader.
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        mock.reply_with(vec![Reply::Transcript {
            original: "ciao a tutti".into(),
            translated: "hello everyone".into(),
        }]);
        let (tx, mut lis) = session_with(&mock).await;

        let _ = tx.send(vec![0u8; 320]).await;
        // Let the deltas arrive before closing: the final flush emits what has
        // accumulated, and closing in the same breath races the first fragment.
        sleep(Duration::from_millis(400)).await;
        drop(tx); // closing the feed forces the final flush

        let msg = wait_for(&mut lis, |m| m.contains(r#""type":"subtitle_final""#))
            .await
            .expect("foreign listener received a final caption");
        assert!(
            msg.contains("hello everyone"),
            "the caption is the translation: {msg}"
        );
    }

    #[tokio::test]
    async fn translated_audio_reaches_a_foreign_listener() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        mock.reply_with(vec![
            Reply::Transcript {
                original: "ciao".into(),
                translated: "hello".into(),
            },
            Reply::Audio(vec![1, 2, 3, 4, 5, 6, 7, 8]),
        ]);
        let (tx, mut lis) = session_with(&mock).await;

        let _ = tx.send(vec![0u8; 320]).await;

        let msg = wait_for(&mut lis, |m| m.contains("translated_audio"))
            .await
            .expect("foreign listener received translated speech");
        assert!(msg.contains("pcm16_b64"), "carries the audio: {msg}");
    }

    #[tokio::test]
    async fn closing_the_feed_asks_the_provider_to_close_too() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        let (tx, _lis) = session_with(&mock).await;
        let _ = tx.send(vec![0u8; 320]).await;
        sleep(Duration::from_millis(200)).await;
        drop(tx);
        sleep(Duration::from_millis(500)).await;

        // A leaked upstream session keeps costing money after the speaker has gone.
        assert!(
            mock.saw_type("session.close"),
            "frames: {:?}",
            mock.received()
        );
    }

    #[tokio::test]
    async fn an_upstream_drop_is_reconnected_rather_than_ending_the_session() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        mock.reply_with(vec![Reply::Drop]);
        let (tx, _lis) = session_with(&mock).await;

        let _ = tx.send(vec![0u8; 320]).await;
        sleep(Duration::from_secs(2)).await;

        // The provider hung up mid-call. The speaker is still talking, so the engine
        // opens another socket instead of leaving the room silent.
        assert!(
            mock.connections() >= 2,
            "expected a reconnect, saw {} connection(s)",
            mock.connections()
        );
    }

    #[tokio::test]
    async fn a_provider_error_frame_does_not_take_the_session_down() {
        let mock = RealtimeMock::start(Dialect::OpenAi).await;
        mock.reply_with(vec![
            Reply::Error("transient upstream hiccup".into()),
            Reply::Transcript {
                original: "ciao".into(),
                translated: "hello".into(),
            },
        ]);
        let (tx, mut lis) = session_with(&mock).await;

        let _ = tx.send(vec![0u8; 320]).await;
        sleep(Duration::from_millis(400)).await;
        drop(tx);

        // Most realtime errors are recoverable; dropping the room on the first one
        // would turn a hiccup into a dead call.
        let msg = wait_for(&mut lis, |m| m.contains(r#""type":"subtitle_final""#)).await;
        assert!(msg.is_some(), "the session survived the error frame");
    }

    /// End-to-end proof that a foreign listener actually RECEIVES a translated
    /// `subtitle_final` from the real Pro pipeline — the exact behaviour the
    /// `audio.input.transcription` fix restores. Hits real OpenAI + Groq, so it is
    /// `#[ignore]`d (never runs in CI). Run locally:
    /// `OPENAI_API_KEY=… GROQ_API_KEY=… PRO_TEST_PCM=/path/sample_24k.pcm \
    ///   cargo test --lib -- --ignored --nocapture real_openai_pro_listener`
    /// where the PCM is mono s16le @ 24 kHz of an Italian speaker.
    #[tokio::test]
    #[ignore = "hits real OpenAI + Groq; set OPENAI_API_KEY, GROQ_API_KEY, PRO_TEST_PCM"]
    async fn real_openai_pro_listener_receives_translated_subtitle() {
        let config = OpenAiConfig {
            api_key: std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY"),
            model: std::env::var("OPENAI_REALTIME_MODEL")
                .unwrap_or_else(|_| "gpt-realtime-translate".into()),
            cost_per_minute: 0.04,
            markup: 0.5,
            max_sessions: 4,
            realtime_base_url: crate::config::OPENAI_DEFAULT_REALTIME_BASE.into(),
            voice: None,
        };
        let pcm = std::fs::read(std::env::var("PRO_TEST_PCM").expect("PRO_TEST_PCM"))
            .expect("read PRO_TEST_PCM");

        let rm = Arc::new(RoomManager::new());
        join_peer(&rm, "r", "spk", "it");
        let mut r_lis = join_peer_rx(&rm, "r", "lis", "en"); // foreign (EN) listener

        let deps = SessionDeps {
            rooms: rm.clone(),
            moderator: Arc::new(Moderator::from_env()),
            transcripts: None,
            participant_row: None,
            listener_pays: false,
            translator: Translator::new(crate::groq::Groq::new(
                std::env::var("GROQ_API_KEY").expect("GROQ_API_KEY"),
                std::env::var("GROQ_TRANSLATION_MODEL")
                    .unwrap_or_else(|_| "openai/gpt-oss-20b".into()),
            )),
            transcript_writer: Default::default(),
        };

        let engine = ProEngine::new(&config);
        let tx = match engine
            .start_session(speaker_ctx("r", "spk", "it"), deps)
            .await
        {
            SessionOutcome::Started(tx) => tx,
            _ => panic!("session did not start"),
        };

        // Drain the listener CONTINUOUSLY into a buffer — the peer channel is bounded
        // (cap 8) and drops on overflow, so interim + translated-audio frames would evict
        // the final if we only read at the end.
        let collected = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = collected.clone();
        let drainer = tokio::spawn(async move {
            while let Ok(Some(m)) =
                tokio::time::timeout(Duration::from_secs(20), r_lis.recv()).await
            {
                if m.contains(r#""type":"subtitle_final""#) {
                    sink.lock().unwrap().push(m);
                }
            }
        });

        // Stream the sample as ~40 ms PCM16 frames at ~2× realtime.
        for frame in pcm.chunks(1920) {
            let _ = tx.send(frame.to_vec()).await;
            sleep(Duration::from_millis(20)).await;
        }
        sleep(Duration::from_secs(3)).await; // let transcripts + idle-flush land
        drop(tx); // closing the feed forces a final flush + OpenAI close
        sleep(Duration::from_secs(3)).await; // allow the final flush to be delivered
        drainer.abort();

        let finals = collected.lock().unwrap();
        let msg = finals
            .last()
            .cloned()
            .expect("foreign listener received a subtitle_final");
        eprintln!(
            "RECEIVED {} subtitle_final frame(s); last: {msg}",
            finals.len()
        );
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        let translated = v["translations"]["en"].as_str().unwrap_or_default();
        assert!(
            !translated.trim().is_empty(),
            "the caption carries a NON-EMPTY English translation (this is what the \
             input-transcription fix guarantees even when OpenAI's output transcript is \
             empty): {msg}"
        );
    }
}
