//! What a phone call kept, after the fact: finding a recording whose delivery notice was
//! lost, and transcribing a call again from its recording.
//!
//! Both exist because a capture used to be able to vanish without a word. The provider
//! announces a finished recording with ONE webhook; when that is lost the call read
//! "recording" for ever. And a transcript that failed live had no second chance, even with
//! the whole conversation sitting on the provider's disk.

use std::collections::HashMap;

use uuid::Uuid;

use crate::db::Pool;
use crate::telephony::{LegId, TelephonyProvider};
use crate::transcripts::{EventKind, TranscriptEvent};

/// How long after hangup a recording may still be on its way before we go and look for it.
const RECORDING_WAIT_MINS: i32 = 10;

/// Lookups per pass: they are network calls inside the sweep that also ends overrunning calls.
const MAX_PER_PASS: i64 = 10;

/// After this long a recording nobody can find is reported as not delivered.
const RECORDING_GIVE_UP_HOURS: i32 = 24;

/// While a transcript is being rebuilt, `transcription_reason` says so, which is also what
/// keeps the settle sweep from calling it empty in the meantime.
pub const FROM_RECORDING: &str = "from_recording";

/// Resolve recordings that never reported back. Returns how many calls moved.
///
/// Asked of the provider first, because the file usually exists: it is the notice that was
/// lost, and the customer paid for the recording. Only when the provider has nothing does the
/// call say so. A webhook that turns up later still wins — `RecordingSaved` overwrites this.
pub async fn settle_recordings(
    pool: &Pool,
    provider: &dyn TelephonyProvider,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    // Wanted, never started: the call was not answered, or ended before the recipient did.
    let never = sqlx::query(
        "UPDATE voip_calls
            SET recording_status = 'none', recording_reason = COALESCE(recording_reason,
                    CASE WHEN answered_at IS NULL THEN 'not_answered' ELSE 'not_started' END),
                updated_at = now()
          WHERE recording_status = 'pending' AND status IN ('completed', 'failed')
            AND ended_at < now() - make_interval(mins => $1)",
    )
    .bind(RECORDING_WAIT_MINS)
    .execute(pool)
    .await?
    .rows_affected() as usize;

    let due: Vec<(Uuid, Vec<String>, bool)> = sqlx::query_as(
        "SELECT id, provider_leg_ids, ended_at < now() - make_interval(hours => $3)
           FROM voip_calls
          WHERE recording_status = 'recording' AND status IN ('completed', 'failed')
            AND ended_at < now() - make_interval(mins => $1)
          ORDER BY updated_at LIMIT $2",
    )
    .bind(RECORDING_WAIT_MINS)
    .bind(limit.clamp(1, MAX_PER_PASS))
    .bind(RECORDING_GIVE_UP_HOURS)
    .fetch_all(pool)
    .await?;

    let mut moved = never;
    for (call_id, legs, give_up) in due {
        let mut found = None;
        let mut asked = true;
        // Down or slowing us down says nothing about the file, however long ago the call was.
        let mut transient = false;
        for leg in &legs {
            match provider.find_recording(&LegId::new(leg.clone())).await {
                Ok(Some(id)) => {
                    found = Some(id);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    // Not an answer: leave the call as it is and ask again next time.
                    tracing::warn!(%call_id, error = %e, "could not look for a lost recording");
                    asked = false;
                    transient |= e.is_transient();
                }
            }
        }
        let done = match (&found, asked) {
            (Some(id), _) => {
                tracing::info!(%call_id, "found a recording whose delivery notice was lost");
                sqlx::query(
                    "UPDATE voip_calls
                        SET recording_status = 'saved', provider_recording_id = $2,
                            recording_error = NULL, updated_at = now()
                      WHERE id = $1 AND recording_status = 'recording'",
                )
                .bind(call_id)
                .bind(id)
                .execute(pool)
                .await?
            }
            (None, false) if transient || !give_up => {
                // To the back of the queue, and no more questions this minute.
                sqlx::query("UPDATE voip_calls SET updated_at = now() WHERE id = $1")
                    .bind(call_id)
                    .execute(pool)
                    .await?;
                break;
            }
            (None, _) => {
                tracing::error!(
                    code = "voip_recording_not_delivered",
                    %call_id,
                    "a recording was started and the provider has no file for it"
                );
                sqlx::query(
                    "UPDATE voip_calls
                        SET recording_status = 'failed', recording_error = 'not_delivered',
                            updated_at = now()
                      WHERE id = $1 AND recording_status = 'recording'",
                )
                .bind(call_id)
                .execute(pool)
                .await?
            }
        };
        moved += done.rows_affected() as usize;
    }
    Ok(moved)
}

/// Why a transcript cannot be rebuilt, as a stable code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryRefusal {
    /// It is not in a failed state.
    NothingToRetry,
    /// The recipient's consent, or the request, never covered a transcript.
    NotConsented,
    /// There is no recording to transcribe.
    NoRecording,
}

impl RetryRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NothingToRetry => "nothing_to_retry",
            Self::NotConsented => "transcript_not_consented",
            Self::NoRecording => "recording_unavailable",
        }
    }
}

/// Take a failed transcript for rebuilding, if that is allowed. Returns the recording id.
///
/// `transcription_started_at` is the authority, exactly as it is live: it exists only when the
/// disclosure was on the record and consent, where asked for, was given.
pub async fn begin_retranscription(
    pool: &Pool,
    call_id: Uuid,
) -> Result<Result<String, RetryRefusal>, sqlx::Error> {
    let row: Option<(String, bool, String, Option<String>)> = sqlx::query_as(
        "SELECT transcription_status, transcription_started_at IS NOT NULL,
                recording_status, provider_recording_id
           FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_optional(pool)
    .await?;
    let Some((status, consented, rec_status, rec_id)) = row else {
        return Ok(Err(RetryRefusal::NothingToRetry));
    };
    if status != "failed" {
        return Ok(Err(RetryRefusal::NothingToRetry));
    }
    if !consented {
        return Ok(Err(RetryRefusal::NotConsented));
    }
    let Some(rec_id) = rec_id.filter(|_| rec_status == "saved") else {
        return Ok(Err(RetryRefusal::NoRecording));
    };
    let taken = sqlx::query(
        "UPDATE voip_calls SET transcription_status = 'live', transcription_reason = $2,
                updated_at = now()
          WHERE id = $1 AND transcription_status = 'failed'",
    )
    .bind(call_id)
    .bind(FROM_RECORDING)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(if taken == 1 {
        Ok(rec_id)
    } else {
        Err(RetryRefusal::NothingToRetry)
    })
}

/// Transcribe a call from its recording and store it as the call's transcript.
///
/// Not charged: the live transcript the customer already asked for is what failed.
pub async fn retranscribe(state: &crate::AppState, call_id: Uuid, recording_id: &str) {
    if let Err(e) = try_retranscribe(state, call_id, recording_id).await {
        tracing::error!(code = "voip_retranscription_failed", %call_id, error = %e,
                        "could not rebuild a transcript from its recording");
        if let Some(pool) = state.pool.as_ref() {
            let marked = sqlx::query(
                "UPDATE voip_calls SET transcription_status = 'failed',
                        transcription_reason = 'retry_failed', updated_at = now()
                  WHERE id = $1 AND transcription_status = 'live'",
            )
            .bind(call_id)
            .execute(pool)
            .await;
            if let Err(e) = marked {
                tracing::error!(%call_id, "could not record a failed rebuild: {e}");
            }
        }
    }
}

async fn try_retranscribe(
    state: &crate::AppState,
    call_id: Uuid,
    recording_id: &str,
) -> Result<(), String> {
    let provider = state.telephony.as_deref().ok_or("no provider")?;
    let link = provider
        .recording_download_url(recording_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the provider no longer has the recording")?;
    let heard =
        crate::deepgram::transcribe_url_diarized(&state.http, &state.config, &link.url).await?;
    store_utterances(state, call_id, &heard).await
}

/// Write what was heard as the call's transcript lines, translated for the operator.
pub async fn store_utterances(
    state: &crate::AppState,
    call_id: Uuid,
    heard: &crate::deepgram::DiarizedTranscript,
) -> Result<(), String> {
    let pool = state.pool.as_ref().ok_or("no database")?;
    let svc = state.transcripts.as_ref().ok_or("no transcript service")?;
    if heard.utterances.is_empty() {
        sqlx::query(
            "UPDATE voip_calls SET transcription_status = 'failed',
                    transcription_reason = 'no_speech_captured', updated_at = now()
              WHERE id = $1",
        )
        .bind(call_id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    }
    // The recorded leg is the telephone, and everything on it is in the recipient's language:
    // their own words, and the operator's already translated for them.
    let (session_id, operator_lang, phone_lang, from): (
        Uuid,
        String,
        String,
        chrono::DateTime<chrono::Utc>,
    ) = sqlx::query_as(
        "SELECT session_id, source_language, target_language,
                    COALESCE(recording_started_at, answered_at, started_at)
               FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let spoken = heard.language.clone().unwrap_or(phone_lang);
    let targets = vec![operator_lang];
    for u in &heard.utterances {
        let translations: HashMap<String, String> = state
            .translator
            .translate_fanout(&u.text, &spoken, &targets, None)
            .await;
        svc.record(TranscriptEvent {
            session_id,
            kind: EventKind::Speech,
            speaker_peer_id: format!("recording-{}", u.speaker),
            speaker_user_id: None,
            speaker_name: format!("Speaker {}", u.speaker + 1),
            original_text: u.text.clone(),
            original_lang: spoken.clone(),
            translations,
            ts: from + chrono::Duration::milliseconds(u.start_ms),
        });
    }
    svc.flush().await;
    sqlx::query(
        "UPDATE voip_calls SET transcription_status = 'ready', transcription_reason = NULL,
                updated_at = now() WHERE id = $1",
    )
    .bind(call_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}
