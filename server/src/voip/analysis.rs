//! The AI analysis of a finished phone call: a summary, a sentiment read, or both.
//!
//! Each half is a row in `voip_ai_tasks` that starts `waiting`, runs, and **always ends** —
//! `ready`, or `failed` with a reason. Two passes run every minute: [`settle_ai_tasks`] works
//! out what is true of every open task, then [`enqueue_ai_analysis`] starts the ones that are
//! due. Nothing here waits on anything in memory, so a deploy in the middle of a job costs a
//! retry and not a call that reads "being generated" for ever.
//!
//! **It spends the caller's money**, which decides two rules. The tick at dial time is the
//! consent to charge, so a half nobody ticked is never run. And the halves never share a
//! fate: retrying a failed sentiment must not run — and bill — a summary that already exists.

use std::time::Duration;

use uuid::Uuid;

use crate::db::Pool;

/// Runs a task gets before it is reported as failed: the first and two retries.
pub const MAX_ATTEMPTS: i32 = 3;

/// A running task whose job shows no heartbeat for this long died with its process. The job
/// heartbeats every minute (`ai::jobs`), so a slow one is never mistaken for a dead one.
const DEAD_AFTER_MINS: i32 = 3;

/// The longest one half may take. A phone call is short; a model that has not answered in
/// four minutes is not about to, and without a ceiling the heartbeat keeps it alive for ever.
const JOB_DEADLINE: Duration = Duration::from_secs(240);

/// A task that never got to start by now is blocked by something other than time (no billing
/// configured, no transcript service). Said out loud rather than left waiting.
const NEVER_STARTED_MINS: i32 = 30;

/// The report format, one of the two `session_reports` accepts (and the one the button uses,
/// so a person asking for the same report joins this job instead of paying for a second).
const REPORT_FORMAT: &str = "structured";

/// Failures worth another run: ours or the model's, and always before any charge. Anything
/// else (`insufficient_credits`, `no_transcript`) would only fail again.
const TRANSIENT: [&str; 5] = ["groq", "unavailable", "db", "interrupted", "timeout"];

/// Open a task for every half that a finished call asked for. Idempotent.
async fn open_tasks(pool: &Pool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO voip_ai_tasks (call_id, feature)
         SELECT c.id, f.feature
           FROM voip_calls c
          CROSS JOIN LATERAL (VALUES ('report', c.ai_summary_requested),
                                     ('sentiment', c.ai_sentiment_requested))
                AS f(feature, wanted)
          WHERE c.ai_analysis_requested AND f.wanted
            AND c.status IN ('completed', 'failed')
            AND c.ended_at > now() - interval '7 days'
         ON CONFLICT (call_id, feature) DO NOTHING",
    )
    .execute(pool)
    .await?
    .rows_affected())
}

/// Decide what is true of every open task. Returns how many rows moved.
pub async fn settle_ai_tasks(pool: &Pool, limit: i64) -> Result<usize, sqlx::Error> {
    let limit = limit.clamp(1, 500);
    let transient: Vec<String> = TRANSIENT.iter().map(|s| s.to_string()).collect();
    let mut moved = open_tasks(pool).await?;

    // 1. The result exists. True whoever produced it — this sweep, or a person who pressed
    //    the button — and true even of a task already written off as failed.
    moved += sqlx::query(
        "UPDATE voip_ai_tasks t SET status = 'ready', error = NULL, updated_at = now()
           FROM voip_calls c
          WHERE c.id = t.call_id AND t.status <> 'ready'
            AND CASE t.feature
                WHEN 'report' THEN EXISTS (SELECT 1 FROM session_reports r
                                            WHERE r.session_id = c.session_id)
                ELSE EXISTS (SELECT 1 FROM session_sentiments s
                              WHERE s.session_id = c.session_id) END",
    )
    .execute(pool)
    .await?
    .rows_affected();

    // 2. Nothing to analyse. The transcript's own verdict, not a second timer.
    moved += sqlx::query(
        "UPDATE voip_ai_tasks t
            SET status = 'failed', error = 'no_transcript', updated_at = now()
           FROM voip_calls c
          WHERE c.id = t.call_id AND t.status = 'waiting'
            AND c.transcription_status IN ('failed', 'none')",
    )
    .execute(pool)
    .await?
    .rows_affected();
    // …and the reverse: words that arrived late make the analysis possible after all.
    moved += sqlx::query(
        "UPDATE voip_ai_tasks t
            SET status = 'waiting', error = NULL, next_attempt_at = now(), updated_at = now()
           FROM voip_calls c
          WHERE c.id = t.call_id AND t.status = 'failed' AND t.error = 'no_transcript'
            AND c.transcription_status = 'ready' AND c.ended_at > now() - interval '1 day'",
    )
    .execute(pool)
    .await?
    .rows_affected();

    // 3. How the run ended. `verdict` is the job's own reason, or `interrupted` when the job
    //    is gone or silent. A job that says `done` with no stored result is the one case
    //    that is NOT retried: it was charged, and running it again would charge again. The
    //    ledger has the last word on that, because charging and saving are two steps and a
    //    process can die between them.
    moved += sqlx::query(
        "WITH v AS (
            SELECT t.call_id, t.feature, t.attempts,
                   CASE WHEN EXISTS (SELECT 1 FROM credit_transactions ct
                                      WHERE ct.session_id = c.session_id
                                        AND ct.feature = 'ai_' || t.feature)
                             THEN 'result_not_saved'
                        WHEN j.status = 'failed' THEN COALESCE(j.error, 'groq')
                        WHEN j.status = 'done' THEN 'result_not_saved'
                        ELSE 'interrupted' END AS verdict
              FROM voip_ai_tasks t
              JOIN voip_calls c ON c.id = t.call_id
              LEFT JOIN LATERAL (
                    SELECT status, error, updated_at FROM ai_jobs j
                     WHERE j.session_id = c.session_id AND j.feature = t.feature
                     ORDER BY j.updated_at DESC LIMIT 1) j ON TRUE
             WHERE t.status = 'running'
               AND (j.status IN ('failed', 'done')
                    OR (t.started_at < now() - make_interval(mins => $1)
                        AND (j.updated_at IS NULL
                             OR j.updated_at < now() - make_interval(mins => $1))))
             LIMIT $4)
         UPDATE voip_ai_tasks t
            SET status = CASE WHEN v.verdict = ANY($2) AND v.attempts < $3
                              THEN 'waiting' ELSE 'failed' END,
                error = v.verdict,
                next_attempt_at = now() + make_interval(mins => v.attempts),
                updated_at = now()
           FROM v WHERE t.call_id = v.call_id AND t.feature = v.feature",
    )
    .bind(DEAD_AFTER_MINS)
    .bind(&transient)
    .bind(MAX_ATTEMPTS)
    .bind(limit)
    .execute(pool)
    .await?
    .rows_affected();

    // 4. Never got to start at all.
    let stuck = sqlx::query(
        "UPDATE voip_ai_tasks t SET status = 'failed', error = 'unavailable', updated_at = now()
           FROM voip_calls c
          WHERE c.id = t.call_id AND t.status = 'waiting' AND t.attempts = 0
            AND t.next_attempt_at < now() - make_interval(mins => $1)
            AND c.ended_at < now() - make_interval(mins => $1)",
    )
    .bind(NEVER_STARTED_MINS)
    .execute(pool)
    .await?
    .rows_affected();
    if stuck > 0 {
        tracing::error!(
            code = "voip_ai_never_started",
            count = stuck,
            "phone analyses that nothing was able to start"
        );
    }
    Ok((moved + stuck) as usize)
}

/// A task that is due, with what it needs to run.
type Due = (Uuid, String, Uuid, Option<Uuid>, String);

/// Start every analysis that is due. Returns how many jobs were started.
///
/// A sweep rather than a webhook side effect, and that is not a shortcut: the analysis reads
/// the *finished* transcript, and the last words are written after the carrier's hangup.
pub async fn enqueue_ai_analysis(
    state: &crate::AppState,
    batch: i64,
) -> Result<usize, sqlx::Error> {
    let (Some(pool), Some(svc)) = (state.pool.as_ref(), state.transcripts.as_ref()) else {
        return Ok(0);
    };
    let Some(cfg) = state.config.billing.as_ref() else {
        // No billing configured means no way to charge for it, and generating it free is
        // not a decision a sweep gets to make. `settle_ai_tasks` reports it.
        return Ok(0);
    };
    open_tasks(pool).await?;

    let due: Vec<Due> = sqlx::query_as(
        "SELECT t.call_id, t.feature, c.session_id, c.user_id, c.source_language
           FROM voip_ai_tasks t
           JOIN voip_calls c ON c.id = t.call_id
           JOIN call_sessions s ON s.id = c.session_id
          WHERE t.status = 'waiting' AND t.next_attempt_at <= now() AND t.attempts < $2
            AND s.ended_at IS NOT NULL
            AND EXISTS (SELECT 1 FROM transcript_events te
                         WHERE te.session_id = c.session_id AND te.event_type = 'speech')
          ORDER BY t.next_attempt_at
          LIMIT $1",
    )
    .bind(batch.clamp(1, 100))
    .bind(MAX_ATTEMPTS)
    .fetch_all(pool)
    .await?;

    let mut started = 0usize;
    for (call_id, feature, session_id, user_id, lang) in due {
        // No account means nobody to charge and nobody to deliver it to.
        let Some(user_id) = user_id else {
            finish(pool, call_id, &feature, "no_owner").await?;
            continue;
        };
        let export = match svc.export(session_id).await {
            Ok(Some(doc)) if !doc.events.is_empty() => doc,
            Ok(_) => {
                finish(pool, call_id, &feature, "no_transcript").await?;
                continue;
            }
            Err(e) => {
                tracing::error!(%call_id, error = %e, "transcript export failed; will retry");
                continue;
            }
        };

        // Taken BEFORE the claim, and only if still waiting: two sweeps cannot both start it,
        // and a crash between the two leaves a running task with no job, which the settle
        // pass recognises and retries.
        let taken = sqlx::query(
            "UPDATE voip_ai_tasks
                SET status = 'running', attempts = attempts + 1, started_at = now(),
                    error = NULL, updated_at = now()
              WHERE call_id = $1 AND feature = $2 AND status = 'waiting'",
        )
        .bind(call_id)
        .bind(&feature)
        .execute(pool)
        .await?
        .rows_affected();
        if taken == 0 {
            continue;
        }
        sqlx::query(
            "UPDATE voip_calls SET ai_analysis_enqueued_at = COALESCE(ai_analysis_enqueued_at, now())
              WHERE id = $1",
        )
        .bind(call_id)
        .execute(pool)
        .await?;

        let is_report = feature == "report";
        let params_key = if is_report {
            format!("{REPORT_FORMAT}\u{1f}{lang}\u{1f}")
        } else {
            String::new()
        };
        let job_id =
            match crate::ai::jobs::claim(pool, session_id, user_id, &feature, &params_key).await {
                Ok(crate::ai::jobs::Claim::Owned(id)) => id,
                // Someone opened the call and pressed the button first. Theirs is the same
                // analysis; its outcome settles this task too.
                Ok(crate::ai::jobs::Claim::AlreadyRunning(_)) => continue,
                Err(e) => {
                    tracing::error!(%call_id, %feature, error = %e, "ai analysis claim failed");
                    continue;
                }
            };

        let st = state.clone();
        let ai = cfg.ai.clone();
        tokio::spawn(crate::ai::jobs::run(pool.clone(), job_id, async move {
            // TEXT-ONLY (AI Act, docs/ai-act-realtime-audio-exemption.md): both halves read
            // the transcript's words, never audio.
            let work = async {
                if is_report {
                    let cost = crate::ai::report::report_cost(&ai, export.session.duration_seconds);
                    crate::api::run_report_inner(
                        st,
                        session_id,
                        user_id,
                        export,
                        cost,
                        REPORT_FORMAT.to_string(),
                        lang,
                        None,
                    )
                    .await
                } else {
                    let cost = crate::ai::sentiment::sentiment_cost(
                        &ai,
                        export.session.participants.len(),
                        export.session.duration_seconds,
                    );
                    crate::api::run_sentiment_inner(st, session_id, user_id, export, cost).await
                }
            };
            tokio::time::timeout(JOB_DEADLINE, work)
                .await
                .unwrap_or_else(|_| Err(crate::ai::jobs::JobFailure::new("timeout")))
        }));
        started += 1;
    }
    Ok(started)
}

async fn finish(pool: &Pool, call_id: Uuid, feature: &str, error: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE voip_ai_tasks SET status = 'failed', error = $3, updated_at = now()
          WHERE call_id = $1 AND feature = $2 AND status = 'waiting'",
    )
    .bind(call_id)
    .bind(feature)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Give the failed halves of a call a fresh set of attempts. Returns how many were reopened;
/// a half that is ready or already on its way is left alone, so pressing twice is harmless.
pub async fn retry(pool: &Pool, call_id: Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE voip_ai_tasks
            SET status = 'waiting', error = NULL, attempts = 0, next_attempt_at = now(),
                updated_at = now()
          WHERE call_id = $1 AND status = 'failed'
            AND error NOT IN ('no_transcript', 'no_owner', 'result_not_saved')",
    )
    .bind(call_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// The state of each requested half, as the API reports it.
pub async fn states(pool: &Pool, session_id: Uuid) -> Result<serde_json::Value, sqlx::Error> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT t.feature, t.status, t.error FROM voip_ai_tasks t
           JOIN voip_calls c ON c.id = t.call_id
          WHERE c.session_id = $1",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut out = serde_json::Map::new();
    for (feature, status, error) in rows {
        // A retry in progress is still "being generated"; the reason of the attempt that
        // failed is noise until there is no attempt left.
        let error = if status == "failed" { error } else { None };
        out.insert(
            feature,
            serde_json::json!({ "status": status, "error": error }),
        );
    }
    Ok(serde_json::Value::Object(out))
}
