//! Org analytics summary (spec 0106, Phase-1 dashboard KPIs + charts).
//!
//! One admin-gated endpoint that aggregates the data the dashboard already owns —
//! `call_sessions` (volume/minutes/transcripts/recordings) and the org credit
//! ledger (spend by type) — into KPI totals plus small time/category series the
//! dashboard renders without a charting dependency.

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;
use uuid::Uuid;

use crate::business::{db_err, not_found, require_pool, require_role, ADMIN};
use crate::middleware::AuthUser;
use crate::AppState;

#[derive(Deserialize, Default)]
pub struct AnalyticsQuery {
    /// Look-back window in days (default 30, clamped 1..=365).
    days: Option<i64>,
}

/// Everything that counts as a conversation, meetings and phone calls alike, one row each.
///
/// Every number on the overview is taken from THIS set. They used to be taken from meetings
/// only, with the phone added beside them as a single figure: a team that telephones saw
/// "4 phone calls" above an empty chart, no projects and no transcripts.
///
/// A phone call's length is the time it was connected, not the time its room existed (which
/// includes the ringing). A transcript or a recording counts when there is one to open. Test
/// calls are left out. `$1` = organisation, `$2` = days.
const ACTIVITY: &str = "WITH activity AS (
    SELECT cs.started_at, cs.project_id, FALSE AS phone,
           GREATEST(COALESCE(EXTRACT(EPOCH FROM (cs.ended_at - cs.started_at)), 0), 0)::bigint
               AS seconds,
           (cs.transcript_status = 'ready' OR (cs.transcript_status = 'none' AND EXISTS (
                SELECT 1 FROM transcript_events te
                 WHERE te.session_id = cs.id AND te.event_type = 'speech'))) AS transcript,
           cs.recording_storage_path IS NOT NULL AS recording
      FROM call_sessions cs
     WHERE cs.org_id = $1 AND cs.kind = 'call'
       AND cs.started_at >= now() - make_interval(days => $2::int)
    UNION ALL
    SELECT c.started_at, c.project_id, TRUE,
           COALESCE(c.duration_seconds, 0)::bigint,
           c.transcription_status = 'ready',
           c.recording_status = 'saved' AND c.provider_recording_id IS NOT NULL
      FROM voip_calls c
     WHERE c.org_id = $1 AND NOT c.is_test
       AND c.started_at >= now() - make_interval(days => $2::int)
)";

/// Whole minutes for display, rounded to the nearest. Rounded ONCE, from the summed seconds:
/// rounding every call and adding the results is how two pages come to disagree.
fn minutes(seconds: i64) -> i64 {
    (seconds + 30) / 60
}

#[derive(FromRow)]
struct Totals {
    phone: bool,
    calls: i64,
    seconds: i64,
    transcripts: i64,
    recordings: i64,
}

#[derive(FromRow)]
struct DayPoint {
    day: String,
    calls: i64,
    seconds: i64,
}

#[derive(FromRow, Serialize)]
struct TypeSpend {
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    kind: String,
    spent: i64,
}

#[derive(FromRow)]
struct ProjectStat {
    project_id: Uuid,
    name: String,
    calls: i64,
    seconds: i64,
}

#[derive(FromRow, Serialize)]
struct Collaborator {
    name: String,
    calls: i64,
}

#[derive(FromRow, Serialize)]
struct WebinarKpis {
    /// Finalized broadcasts in the window (webinars with a session record).
    webinars_hosted: i64,
    /// Largest single-broadcast peak audience.
    peak_viewers_max: i64,
    /// Σ broadcast wall-clock hours.
    total_broadcast_hours: f64,
    /// Σ audience watch hours across all participants of those broadcasts.
    total_watch_hours: f64,
    /// Σ webinar-session cost (org-credit currency, 100 = $1). This is the cost of
    /// the broadcasts, matching what `webinar_sessions.cost_credits` recorded — the
    /// authoritative per-run charge, not the ledger sum (an insufficient-balance run
    /// still records `cost_credits` but skips the ledger deduction, per migration 048).
    webinar_spend: i64,
}

/// `GET /api/business/organizations/{org_id}/analytics?days=30` (admin+).
/// Spend is financial data, so this matches the credits endpoint's ADMIN gate.
pub async fn summary(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<AnalyticsQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let days = q.days.unwrap_or(30).clamp(1, 365);

    let by_kind: Vec<Totals> = sqlx::query_as(&format!(
        "{ACTIVITY}
         SELECT phone, count(*)::bigint AS calls, COALESCE(sum(seconds), 0)::bigint AS seconds,
                count(*) FILTER (WHERE transcript)::bigint AS transcripts,
                count(*) FILTER (WHERE recording)::bigint AS recordings
           FROM activity GROUP BY phone"
    ))
    .bind(org_id)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let sum = |f: fn(&Totals) -> i64| -> i64 { by_kind.iter().map(f).sum() };
    let side = |phone: bool| {
        let t = by_kind.iter().find(|t| t.phone == phone);
        let seconds = t.map_or(0, |t| t.seconds);
        json!({
            "calls": t.map_or(0, |t| t.calls),
            "seconds": seconds,
            "minutes": minutes(seconds),
        })
    };
    // Said on the page, so a call that is missing from it is missing for a stated reason.
    let test_calls = crate::voip::analytics::excluded_test_calls(pool, org_id, days)
        .await
        .map_err(db_err)?;

    // Spend by ledger type (consumption only → negative amounts, reported as a
    // positive number).
    let by_type: Vec<TypeSpend> = sqlx::query_as(
        // A call's hold is a charge and its release is the part handed back, so the release
        // is netted into `voip_hold` rather than ignored (it is positive, and a plain
        // `amount < 0` filter dropped it — overstating what phone calls cost).
        "SELECT CASE WHEN type = 'voip_hold_release' THEN 'voip_hold' ELSE type END AS type,
                COALESCE(SUM(-amount), 0)::bigint AS spent
         FROM organization_credits_transactions
         WHERE org_id = $1 AND (amount < 0 OR type = 'voip_hold_release')
           AND created_at >= now() - make_interval(days => $2::int)
         GROUP BY 1
         ORDER BY spent DESC",
    )
    .bind(org_id)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let credits_spent: i64 = by_type.iter().map(|t| t.spent).sum();

    // Per day (ascending) for the trend chart.
    let by_day: Vec<DayPoint> = sqlx::query_as(&format!(
        "{ACTIVITY}
         SELECT to_char(date_trunc('day', started_at), 'YYYY-MM-DD') AS day,
                count(*)::bigint AS calls, COALESCE(sum(seconds), 0)::bigint AS seconds
           FROM activity GROUP BY 1 ORDER BY 1"
    ))
    .bind(org_id)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let by_day: Vec<_> = by_day
        .into_iter()
        .map(|d| {
            json!({"day": d.day, "calls": d.calls, "seconds": d.seconds,
                   "minutes": minutes(d.seconds)})
        })
        .collect();

    // Busiest projects in the window.
    let top_projects: Vec<ProjectStat> = sqlx::query_as(&format!(
        "{ACTIVITY}
         SELECT p.id AS project_id, p.name AS name, count(*)::bigint AS calls,
                COALESCE(sum(a.seconds), 0)::bigint AS seconds
           FROM activity a JOIN projects p ON p.id = a.project_id
          GROUP BY p.id, p.name
          ORDER BY calls DESC, seconds DESC, p.name
          LIMIT 8"
    ))
    .bind(org_id)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let top_projects: Vec<_> = top_projects
        .into_iter()
        .map(|p| {
            json!({"project_id": p.project_id, "name": p.name, "calls": p.calls,
                   "seconds": p.seconds, "minutes": minutes(p.seconds)})
        })
        .collect();

    // Webinar KPIs for the same window (spec: Webinar Analytics, Phase D). Added as
    // a `webinars` sub-object rather than a breaking reshape of `kpis`. Broadcasts
    // are counted from the finalized `webinar_sessions` rollup (one row per run);
    // watch hours sum every participant of those runs. Left joins keep a broadcast
    // with zero recorded participants counted (its watch hours are just 0).
    let webinars: WebinarKpis = sqlx::query_as(
        "SELECT
             count(*)::bigint AS webinars_hosted,
             COALESCE(MAX(s.peak_viewers), 0)::bigint AS peak_viewers_max,
             COALESCE(SUM(s.duration_seconds), 0)::double precision / 3600.0 AS total_broadcast_hours,
             COALESCE(SUM(s.cost_credits), 0)::bigint AS webinar_spend,
             COALESCE((
                 SELECT SUM(wp.total_watch_seconds)
                 FROM webinar_participants wp
                 JOIN webinar_sessions s2 ON s2.webinar_id = wp.webinar_id
                 WHERE s2.org_id = $1
                   AND s2.created_at >= now() - make_interval(days => $2::int)
             ), 0)::double precision / 3600.0 AS total_watch_hours
         FROM webinar_sessions s
         WHERE s.org_id = $1
           AND s.created_at >= now() - make_interval(days => $2::int)",
    )
    .bind(org_id)
    .bind(days)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;

    Ok(Json(json!({
        "range_days": days,
        "kpis": {
            "calls": sum(|t| t.calls),
            "minutes": minutes(sum(|t| t.seconds)),
            "transcripts": sum(|t| t.transcripts),
            "recordings": sum(|t| t.recordings),
            "credits_spent": credits_spent,
        },
        "credits_by_type": by_type,
        // The two halves of `kpis.calls`: they always add up to it.
        "meetings": side(false),
        "phone": side(true),
        "test_calls_excluded": test_calls,
        "calls_by_day": by_day,
        "top_projects": top_projects,
        "webinars": webinars,
    }))
    .into_response())
}

/// `GET /api/business/organizations/{org_id}/members/{user_id}/analytics?days=30`
/// (admin+). Per-member trend: time in calls, who they collaborated with, and the
/// credits they personally triggered (since 019, ledger rows carry an actor).
pub async fn member_summary(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, target)): Path<(Uuid, Uuid)>,
    Query(q): Query<AnalyticsQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let days = q.days.unwrap_or(30).clamp(1, 365);

    // The target must be a member of this org.
    let who: Option<(String, String)> = sqlx::query_as(
        "SELECT u.name, u.email FROM users u
         JOIN organization_members m ON m.user_id = u.id
         WHERE m.org_id = $1 AND u.id = $2",
    )
    .bind(org_id)
    .bind(target)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let (name, email) = who.ok_or_else(|| not_found("member not found"))?;

    // Calls joined + minutes in calls (open rows fall back to the call's end / now).
    let (meetings, meeting_seconds): (i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT sp.session_id)::bigint,
                COALESCE(SUM(EXTRACT(EPOCH FROM
                    (COALESCE(sp.left_at, cs.ended_at, now()) - sp.joined_at))), 0)::bigint
         FROM session_participants sp
         JOIN call_sessions cs ON cs.id = sp.session_id
         WHERE cs.org_id = $1 AND cs.kind = 'call' AND sp.user_id = $2
           AND sp.joined_at >= now() - make_interval(days => $3::int)",
    )
    .bind(org_id)
    .bind(target)
    .bind(days)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;

    // The phone calls they placed or answered, counted as they are everywhere else.
    let (phone_calls, phone_seconds): (i64, i64) = sqlx::query_as(
        "SELECT count(*)::bigint, COALESCE(sum(duration_seconds), 0)::bigint
           FROM voip_calls
          WHERE org_id = $1 AND user_id = $2 AND NOT is_test
            AND started_at >= now() - make_interval(days => $3::int)",
    )
    .bind(org_id)
    .bind(target)
    .bind(days)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;

    // Credits this member personally triggered, bucketed by type. The part of a call's hold
    // that is handed back is written by the system, with no actor, so it is found through the
    // hold it belongs to: without it a one-minute call read as the ten minutes it reserved.
    let by_type: Vec<TypeSpend> = sqlx::query_as(
        "SELECT CASE WHEN t.type = 'voip_hold_release' THEN 'voip_hold' ELSE t.type END AS type,
                COALESCE(SUM(-t.amount), 0)::bigint AS spent
         FROM organization_credits_transactions t
         WHERE t.org_id = $1
           AND t.created_at >= now() - make_interval(days => $3::int)
           AND ((t.actor_id = $2 AND t.amount < 0)
                OR (t.type = 'voip_hold_release' AND EXISTS (
                    SELECT 1 FROM organization_credits_transactions h
                     WHERE h.org_id = $1 AND h.type = 'voip_hold' AND h.actor_id = $2
                       AND h.session_id = t.session_id)))
         GROUP BY 1
         ORDER BY spent DESC",
    )
    .bind(org_id)
    .bind(target)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let credits_spent: i64 = by_type.iter().map(|t| t.spent).sum();

    // Who they shared calls with most (by distinct shared sessions). `IS DISTINCT
    // FROM` excludes the member's own (re-joined) rows and includes guests.
    let collaborators: Vec<Collaborator> = sqlx::query_as(
        "SELECT other.name AS name, count(DISTINCT other.session_id)::bigint AS calls
         FROM session_participants me
         JOIN session_participants other
           ON other.session_id = me.session_id AND other.user_id IS DISTINCT FROM me.user_id
         JOIN call_sessions cs ON cs.id = me.session_id
         WHERE cs.org_id = $1 AND cs.kind = 'call' AND me.user_id = $2
           AND me.joined_at >= now() - make_interval(days => $3::int)
         GROUP BY other.name
         ORDER BY calls DESC, name
         LIMIT 10",
    )
    .bind(org_id)
    .bind(target)
    .bind(days)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;

    Ok(Json(json!({
        "range_days": days,
        "user": { "id": target, "name": name, "email": email },
        "calls": meetings + phone_calls,
        "minutes_in_calls": minutes(meeting_seconds + phone_seconds),
        "phone": { "calls": phone_calls, "seconds": phone_seconds },
        "credits_spent": credits_spent,
        "credits_by_type": by_type,
        "collaborators": collaborators,
    }))
    .into_response())
}
