//! HTTP surface for translated telephone calls (spec 0111).
//!
//! Registered only when VoIP is enabled and a provider could be built, so turning the
//! feature off is a real kill switch: the routes are absent and a request 404s, rather
//! than reaching a handler that has to remember to check a flag.
//!
//! Authorization follows the Business API convention exactly — `require_role` on the org
//! in the path, never on an org id taken from a body. Non-admin members see only the
//! calls they placed (R28).

// Every handler returns `Result<Response, Response>` — the Business API convention, and
// what `business/mod.rs` allows for the same reason.
#![allow(clippy::result_large_err)]

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;
use uuid::Uuid;

use crate::business::{db_err, not_found, require_pool, require_role, ADMIN, MEMBER};
use crate::middleware::AuthUser;
use crate::telephony::{WebhookHeaders, E164};
use crate::voip::service::{self, DialOptions, VoipError};
use crate::voip::{
    analytics as voip_analytics, consent, contacts, numbers as number_mgmt, pricing, regulatory,
    webhook,
};
use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/business/organizations/{org_id}/voip/quote",
            post(quote),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls",
            post(dial).get(history),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}",
            get(detail),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/recording",
            get(recording_url).delete(delete_recording),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/answer",
            post(answer_inbound),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/hangup",
            post(hangup),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/test",
            axum::routing::put(mark_test),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/ai/retry",
            post(retry_analysis),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/transcript/retry",
            post(retry_transcript),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/dtmf",
            post(send_dtmf),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/calls/{call_id}/video-invite",
            post(video_invite),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/analytics",
            get(voip_analytics::summary),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/diagnostics",
            get(diagnostics),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/settings",
            get(get_settings).put(put_settings),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers",
            get(numbers).post(number_mgmt::buy),
        )
        // The address book (spec 0114). `lookup` is registered BEFORE the `{contact_id}`
        // route, or axum reads "lookup" as an id and answers 400 for a path that exists.
        // Buying, verifying and keeping numbers (spec 0115). `search` is registered before
        // `{number_id}` for the same reason `lookup` is: otherwise axum reads the word as
        // an id.
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/search",
            get(number_mgmt::search),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}",
            axum::routing::delete(number_mgmt::release),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/routing",
            get(number_mgmt::get_routing).put(number_mgmt::put_routing),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/inbound",
            axum::routing::put(crate::voip::numbers::set_inbound),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/incoming",
            get(incoming),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/hours",
            get(number_mgmt::get_hours)
                .put(number_mgmt::put_hours)
                .delete(number_mgmt::clear_hours),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/renewal",
            post(number_mgmt::set_renewal),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/verify",
            post(number_mgmt::verify),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/verify/check",
            post(number_mgmt::verify_check),
        )
        // Self-service completion of provider regulatory requirements (spec 0119).
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/requirements",
            get(regulatory::get_requirements).put(regulatory::put_requirements),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/requirements/submit",
            post(regulatory::submit_requirements),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/requirements/refresh",
            post(regulatory::refresh_requirements),
        )
        // Document stream-through (Phase 6, D9/D10): `DefaultBodyLimit` is a safety net
        // one MiB above the 10 MiB file cap `regulatory::upload_requirement_document`
        // itself enforces byte-by-byte while streaming — this layer only catches a
        // request whose multipart framing overhead alone would blow the file cap.
        .route(
            "/api/business/organizations/{org_id}/voip/numbers/{number_id}/requirements/documents",
            post(regulatory::upload_requirement_document)
                .layer(DefaultBodyLimit::max(regulatory::DOCUMENT_BODY_LIMIT)),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/contacts",
            get(contacts::list).post(contacts::create),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/contacts/lookup",
            get(contacts::lookup),
        )
        .route(
            "/api/business/organizations/{org_id}/voip/contacts/{contact_id}",
            get(contacts::detail)
                .patch(contacts::update)
                .delete(contacts::remove),
        )
        // Unauthenticated by design: the provider cannot present a session. The Ed25519
        // signature IS the authentication, and it is verified before anything is read.
        .route("/api/voip/webhooks/{provider}", post(inbound_webhook))
        // Unauthenticated because the person redeeming it has no account and is not meant
        // to need one — a telephone recipient invited into a browser room. The signed,
        // short-lived ticket in the path is the whole of the authorisation.
        .route("/api/voip/video/{ticket}", get(redeem_video_invite))
        // Also unauthenticated by design, and for the same reason: the connection comes
        // from the carrier's media plane, which carries no session of ours. The ticket in
        // the path IS the authentication — signed by us, single-use, valid for sixty
        // seconds, and bound to one call, one leg and one peer.
        .route("/voip/media/{ticket}", get(media_socket))
}

/// A refusal carrying a **stable machine-readable code**, never prose.
///
/// `err_response` below already states the rule and the reason: a policy refusal's prose
/// would be untranslatable, so only the code crosses the boundary. The handlers in this
/// file used the shared `bad_request`/`forbidden` helpers instead, which emit raw English
/// as `text/plain` — untranslatable by definition, and unparseable by the dashboard, which
/// reads `{ error }` and therefore rendered every one of them as the generic message.
///
/// Codes added here must also gain copy in the dashboard's five locales; the client keeps
/// its list in `phone-dialer.ts`'s `KNOWN_REASONS`, so an unrecognised code degrades to
/// the generic string rather than printing itself at a customer.
pub(crate) fn refuse(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

/// `require_project` and project tenancy, checked identically wherever a call is priced
/// or placed.
///
/// Extracted because `quote` promised "the same gate as dial" and did not run this one:
/// an organisation with `require_project` got a cheerful price and then a refusal.
async fn check_project(
    pool: &crate::db::Pool,
    org_id: Uuid,
    require_project: bool,
    project_id: Option<Uuid>,
) -> Result<(), Response> {
    if require_project && project_id.is_none() {
        return Err(refuse(StatusCode::BAD_REQUEST, "project_required"));
    }
    if let Some(project_id) = project_id {
        let ok: Option<bool> =
            sqlx::query_scalar("SELECT true FROM projects WHERE id = $1 AND org_id = $2")
                .bind(project_id)
                .bind(org_id)
                .fetch_optional(pool)
                .await
                .map_err(db_err)?;
        if ok.is_none() {
            return Err(refuse(StatusCode::BAD_REQUEST, "project_not_in_org"));
        }
    }
    Ok(())
}

/// A refusal that also tells the admin WHY and what the org can still spend.
///
/// `error` stays the stable code both dialers localise. `reason_detail` is the specific
/// cause (`subscription_inactive`, `rate_expired`…) and `balance_credits` is sent even on a
/// refusal, so the dialer never has to show a dash for credits the org plainly has.
fn refusal_response(e: VoipError, detail: Option<&'static str>, balance: Option<i32>) -> Response {
    let code = e.code();
    let status = err_response(e).status();
    (
        status,
        Json(json!({
            "error": code,
            "reason_detail": detail,
            "balance_credits": balance,
        })),
    )
        .into_response()
}

fn err_response(e: VoipError) -> Response {
    if matches!(e, VoipError::Refused(_)) {
        // Counted apart from `failed`: a rising refusal rate is usually a customer hitting
        // a limit they set, while a rising failure rate is usually us or the carrier.
        crate::metrics::record_voip_refused();
    }
    let status = match &e {
        VoipError::BadNumber(_) => StatusCode::BAD_REQUEST,
        VoipError::Refused(_) => StatusCode::PAYMENT_REQUIRED,
        VoipError::Misconfigured(_) => StatusCode::SERVICE_UNAVAILABLE,
        VoipError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
    };
    // Only the stable machine-readable code crosses the boundary. A database error's text
    // is not an API payload, and a policy refusal's prose would be untranslatable.
    (status, Json(json!({ "error": e.code() }))).into_response()
}

/// The provider, or a 404 that matches "the feature is off".
fn provider(state: &AppState) -> Result<&dyn crate::telephony::TelephonyProvider, Response> {
    state
        .telephony
        .as_deref()
        .ok_or_else(|| not_found("voip is not enabled"))
}

/// What this deployment can capture on a phone call at all.
fn capture_available(state: &AppState) -> serde_json::Value {
    let voip = state.config.voip.as_ref();
    let provider_records = state
        .telephony
        .as_deref()
        .is_some_and(|p| p.metadata().capabilities.recording);
    json!({
        "recording": provider_records && voip.is_some_and(|c| c.recording_enabled),
        "transcription": voip.is_some_and(|c| c.transcription_enabled),
    })
}

fn cfg(state: &AppState) -> Result<&crate::config::VoipConfig, Response> {
    state
        .config
        .voip
        .as_ref()
        .ok_or_else(|| not_found("voip is not enabled"))
}

#[derive(Debug, Deserialize)]
pub struct QuoteBody {
    destination: String,
    #[serde(default)]
    engine_id: Option<String>,
    #[serde(default)]
    target_language: Option<String>,
    // A gate cannot check inputs it was not given. These two are what made `quote`'s
    // promise of "the same gate as dial" untrue: without them it could not run
    // `require_project` or resolve a caller id, so both refusals waited until the
    // customer had read a price and pressed Call.
    #[serde(default)]
    project_id: Option<Uuid>,
    #[serde(default)]
    caller_id: Option<String>,
    #[serde(default)]
    record: bool,
    #[serde(default)]
    transcribe: bool,
    #[serde(default)]
    ai_analysis: bool,
    /// Each half on its own. Absent = follow `ai_analysis`, so an older client that only
    /// knows the single switch keeps getting exactly what it asked for.
    #[serde(default)]
    ai_summary: Option<bool>,
    #[serde(default)]
    ai_sentiment: Option<bool>,
    #[serde(default)]
    estimated_minutes: Option<i32>,
}

/// `POST …/voip/quote` — price a call without placing it.
///
/// Runs the **same** gate as [`dial`], so the dialer cannot show a price for a call that
/// would then be refused. A quote that is cheerful about a call the policy forbids is
/// worse than no quote.
///
/// That means all three of them, not just the policy gate: `policy::check` via
/// `check_and_quote`, `check_project`, and caller-id resolution. The last two were
/// dial-only until spec 0112, which made this comment a claim the code did not keep.
pub async fn quote(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<QuoteBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    let cfg = cfg(&state)?;
    let provider = provider(&state)?;

    let dest = E164::parse(&body.destination).map_err(|e| err_response(VoipError::BadNumber(e)))?;

    let origin = origin_digits(
        pool,
        org_id,
        body.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    .map_err(db_err)?;
    let world = service::load_world(pool, cfg, org_id, user.user_id, &dest, origin.as_deref())
        .await
        .map_err(db_err)?;

    // `for_phone`, not `resolve`: a client-direct engine (Cartesia/Enhanced) can never serve
    // a phone leg, and the quote must price the engine `dial` will store and bill. An engine
    // the caller NAMED is used as named or refused — never swapped (2026-12-21: "Enhanced"
    // was quoted, stored and billed as Standard).
    let chosen = state
        .engines
        .for_phone(
            body.engine_id.as_deref(),
            world.org.default_engine_id.as_deref(),
        )
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, e.code()))?;
    let engine = chosen.engine.clone();

    let opts = DialOptions {
        destination: body.destination.clone(),
        source_language: String::new(),
        target_language: body.target_language.clone().unwrap_or_default(),
        engine_id: engine.metadata().id.clone(),
        project_id: None,
        caller_id: None,
        record: body.record,
        transcribe: body.transcribe,
        ai_analysis: body.ai_analysis
            || body.ai_summary == Some(true)
            || body.ai_sentiment == Some(true),
        ai_summary: body.ai_summary.unwrap_or(body.ai_analysis),
        ai_sentiment: body.ai_sentiment.unwrap_or(body.ai_analysis),
        estimated_minutes: body.estimated_minutes.unwrap_or(10),
        // A quote never dials, so it never needs the key.
        attempt_key: None,
    };
    let intent = service::capture_intent(cfg, &world.org, &opts);
    let reasons = service::capture_reasons(cfg, &world.org, &opts);
    let minutes = service::hold_minutes(opts.estimated_minutes, &world.org, cfg);

    let subscription_active = crate::business::credits::org_subscription_active(pool, org_id)
        .await
        .map_err(db_err)?;

    // Read BEFORE the gate, so a refusal can still carry it: the dialer used to print "—"
    // for the org's credits whenever a quote was refused. The caller is already a member of
    // this org (`require_role`), so this tells them nothing they could not see anyway.
    let balance: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    let in_rollout = cfg.beta_org_ids.iter().any(|id| id == &org_id.to_string());

    let q = service::check_and_quote(
        cfg,
        &world,
        &dest,
        engine.metadata(),
        intent,
        subscription_active,
        in_rollout,
        // No tier can guarantee EU-only processing today; see docs/voip-data-flow.md.
        // Sourced here rather than hardcoded deeper so it flips in one place.
        false,
        provider.metadata().eu_telephony,
        minutes,
    )
    .map_err(|e| {
        let detail = service::refusal_detail(
            &e,
            &world,
            &dest,
            subscription_active,
            in_rollout,
            false,
            provider.metadata().eu_telephony,
        );
        refusal_response(e, detail, Some(balance))
    })?;

    // AFTER the policy gate, never before it. `policy::check` puts entitlement first so a
    // prober learns their organisation is not entitled before they learn anything else;
    // running these ahead of it would tell an unentitled caller which of our settings they
    // had got wrong. Proven by `an_org_without_a_live_subscription_still_cannot_dial`.
    check_project(pool, org_id, world.org.require_project, body.project_id).await?;

    // Only a caller id the requester actually NAMED. Presenting a number you cannot prove
    // you own is the refusal with a regulator behind it, and quoting it as fine and then
    // refusing the dial is exactly the mismatch this gate exists to remove.
    //
    // Deliberately NOT the "this org owns no number yet" case: that is a setup state, and
    // refusing to show a price to a paying customer who has not bought a number is hostile
    // — see `a_subscribed_org_can_quote_without_anyone_writing_a_settings_row`. `dial`
    // still refuses it, at the point where it actually matters.
    if body.caller_id.is_some() {
        resolve_caller_id(
            pool,
            org_id,
            body.caller_id.as_deref(),
            provider.metadata().default_caller_id.as_deref(),
        )
        .await?;
    }

    let presented_caller: Option<String> = resolve_caller_id(
        pool,
        org_id,
        body.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    .ok()
    .map(|e| e.as_str().to_string());

    let disclosure = consent::plan(
        world.org.consent_policy,
        intent,
        true,
        &opts.target_language,
    );

    let bd = world
        .rate
        .as_ref()
        .map(|r| pricing::breakdown(&q, r.raw_cost_per_minute));
    let caller_id_options = caller_id_options(
        pool,
        org_id,
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    .map_err(db_err)?;

    Ok(Json(json!({
        // The per-minute price split into lines that SUM to `price_per_minute`: translation,
        // the carrier's destination rate, the stale-deck safety margin, and the remainder
        // (media, recording, storage, rounding). Shown by the dialer so the number the
        // customer is quoted is explainable rather than just asserted.
        "breakdown": bd.as_ref().map(|b| b.lines()),
        // Numbers the caller may present, the org's default first. `source` tells the UI
        // whether it is the org's own or the deployment's shared line.
        "caller_id_options": caller_id_options,
        // The masked form, never the full number: this payload reaches a browser console
        // and, from there, any log the customer's own tooling keeps.
        "destination": dest.masked(),
        "country": dest.region(),
        "price_per_minute": q.price_per_minute,
        // How much of it is charged for every minute started; the rest is by the second.
        "per_started_minute": q.per_started_minute(),
        "currency": "USD",
        "reserve_credits": q.reserve_credits,
        "estimated_minutes": q.estimated_minutes,
        "balance_credits": balance,
        "engine_id": engine.metadata().id,
        // Set when the organisation's stored default tier cannot serve a phone call and the
        // deployment default is being quoted instead. The dialer says so.
        "ignored_default_engine": chosen.ignored_default,
        // Priced from a rate older than the fresh window (+safety margin). Shown, not hidden.
        "rate_stale": world.rate_detail.outcome == service::RateOutcome::Stale,
        "rate_age_days": world.rate_detail.age_secs.map(|s| s / 86_400),
        "recording": intent.recording,
        "transcription": intent.transcription,
        // Per capture, why it is NOT on for this quote (null = it is). The dialer greys the
        // option and says why instead of letting a ticked box silently do nothing.
        // The number the recipient's phone will show, resolved by the same rule the dial
        // uses. Soft: a quote still prices a call whose caller id is unresolved (that is a
        // setup state the dial refuses), it just has nothing to show. The org's own number,
        // so nothing private.
        "caller_id_presented": presented_caller,
        "capture_blocked": {
            "recording": reasons.recording,
            "transcription": reasons.transcription,
            "ai_analysis": reasons.ai_analysis,
        },
        "consent_policy": world.org.consent_policy.as_str(),
        "disclosure_language": disclosure.body.map(|_| disclosure.language.clone()),
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct DiagnosticsQuery {
    /// The destination to explain, E.164. A `+` must be sent as `%2B` in a URL; a bare `+`
    /// reaches the server as a space, and this endpoint accepts that too.
    to: String,
    /// The tier to price. Absent = the organisation's default.
    #[serde(default)]
    engine_id: Option<String>,
    /// The number to present as caller id. Absent = whatever a call would use.
    #[serde(default)]
    caller_id: Option<String>,
}

/// `GET …/voip/diagnostics?to=+34…` (admin+) — why would a call to this number be refused?
///
/// Runs exactly what `quote` runs, but reports every layer instead of stopping at the
/// first: entitlement, destination permission, the rate row that matched (and how old it
/// is), the state of the deck, the caller numbers, and the credits. Places no call and
/// reserves nothing, so it is the safe way to check a destination after fixing the deck.
pub async fn diagnostics(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<DiagnosticsQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let cfg = cfg(&state)?;
    let provider = provider(&state)?;

    // A `+` that was not percent-encoded arrives as a space (`+34…` → ` 34…`). Restoring it
    // is safe — a destination never legitimately starts with a space — and it removes the
    // most common reason this endpoint looked broken.
    let raw_to = if q.to.starts_with(' ') {
        format!("+{}", q.to.trim_start())
    } else {
        q.to.clone()
    };
    let dest = E164::parse(&raw_to).map_err(|e| err_response(VoipError::BadNumber(e)))?;
    // The diagnostics expose carrier rates and routing; who looked is part of the record.
    // The destination is masked: an audit trail must not become a second address book.
    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.diagnostics.viewed",
        "organization",
        org_id,
        json!({ "destination": dest.masked() }),
    );
    let origin = origin_digits(
        pool,
        org_id,
        q.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    .map_err(db_err)?;
    let world = service::load_world(pool, cfg, org_id, user.user_id, &dest, origin.as_deref())
        .await
        .map_err(db_err)?;
    let subscription_active = crate::business::credits::org_subscription_active(pool, org_id)
        .await
        .map_err(db_err)?;
    let in_rollout = cfg.beta_org_ids.iter().any(|id| id == &org_id.to_string());

    // What the dialer would quote for this destination and tier — through the SAME gate
    // `quote` runs, so this panel and the dialer cannot disagree.
    let (engine_json, quote_json) = match state.engines.for_phone(
        q.engine_id.as_deref(),
        world.org.default_engine_id.as_deref(),
    ) {
        Err(e) => (
            json!({"requested": q.engine_id, "error": e.code()}),
            serde_json::Value::Null,
        ),
        Ok(chosen) => {
            let engine = chosen.engine.clone();
            let opts = DialOptions {
                destination: dest.as_str().to_string(),
                source_language: String::new(),
                target_language: String::new(),
                engine_id: engine.metadata().id.clone(),
                project_id: None,
                caller_id: None,
                record: false,
                transcribe: false,
                ai_analysis: false,
                ai_summary: false,
                ai_sentiment: false,
                estimated_minutes: 10,
                attempt_key: None,
            };
            let intent = service::capture_intent(cfg, &world.org, &opts);
            let minutes = service::hold_minutes(opts.estimated_minutes, &world.org, cfg);
            let quoted = service::check_and_quote(
                cfg,
                &world,
                &dest,
                engine.metadata(),
                intent,
                subscription_active,
                in_rollout,
                false,
                provider.metadata().eu_telephony,
                minutes,
            );
            let quote_json = match quoted {
                Ok(qt) => {
                    let bd = world
                        .rate
                        .as_ref()
                        .map(|r| pricing::breakdown(&qt, r.raw_cost_per_minute));
                    json!({
                        "ok": true,
                        "price_per_minute": qt.price_per_minute,
                        "per_started_minute": qt.per_started_minute(),
                        "provider_cost_per_minute": qt.cost.total(),
                        "reserve_credits": qt.reserve_credits,
                        "estimated_minutes": qt.estimated_minutes,
                        "markup_amount": bd.as_ref().map(|b| b.markup_amount),
                        "markup_percent": bd.as_ref().map(|b| b.markup_percent),
                        "breakdown": bd.as_ref().map(|b| b.lines()),
                    })
                }
                Err(e) => json!({"ok": false, "refusal": format!("{e:?}")}),
            };
            (
                json!({
                    "id": engine.metadata().id,
                    "display_name": engine.metadata().display_name,
                    "ignored_default": chosen.ignored_default,
                }),
                quote_json,
            )
        }
    };
    // The number a call would present, or the reason none could be.
    let caller = match resolve_caller_id(
        pool,
        org_id,
        q.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    {
        // Admin-only route (`require_role(ADMIN)` above), so the exact number is shown: it
        // is the org's own line or the deployment's, never a third party's. The masked
        // form stays alongside for anything that copies this into a log.
        Ok(n) => json!({"resolved": n.as_str(), "masked": n.masked(), "ok": true}),
        Err(_) => json!({"resolved": null, "ok": false}),
    };

    let ctx = service::dial_context(
        &dest,
        &world,
        subscription_active,
        in_rollout,
        false,
        provider.metadata().eu_telephony,
    );
    let permission = crate::voip::policy::check(&ctx);
    let permission_detail = crate::voip::policy::refusal_detail(&ctx);

    let number_type: Option<String> = match &world.rate_detail.matched_prefix {
        Some(prefix) => sqlx::query_scalar(
            "SELECT number_type FROM voip_rates WHERE provider = $1 AND prefix = $2 LIMIT 1",
        )
        .bind(&cfg.provider)
        .bind(prefix)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?,
        None => None,
    };

    let deck = service::rate_deck_health(pool, &cfg.provider)
        .await
        .map_err(db_err)?;
    let numbers: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, count(*) FROM voip_numbers WHERE org_id = $1 GROUP BY status",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let balance: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;

    let rate = world.rate.as_ref();
    Ok(Json(json!({
        "destination": dest.masked(),
        // The number as the carrier would be asked to dial it (admin-only route).
        "normalized_destination": dest.as_str(),
        "country": dest.region(),
        "number_type": number_type,
        "provider": {
            "id": provider.metadata().id,
            "region": provider.metadata().region,
            "eu_telephony": provider.metadata().eu_telephony,
        },
        "engine": engine_json,
        "quote": quote_json,
        "caller_id": caller,
        "permission": {
            "allowed": permission.is_ok(),
            "reason": permission.err().map(|r| r.as_str()),
            "detail": permission_detail,
            "subscription_active": subscription_active,
            "org_enabled": world.org.policy.enabled,
        },
        "rate": {
            "outcome": format!("{:?}", world.rate_detail.outcome),
            "matched_prefix": world.rate_detail.matched_prefix,
            "age_secs": world.rate_detail.age_secs,
            "origination": rate.map(|r| r.origination.clone()),
            "cost_per_minute": rate.map(|r| r.cost_per_minute),
            // What the carrier's deck says, before the stale margin.
            "raw_cost_per_minute": rate.map(|r| r.raw_cost_per_minute),
            "stale_margin_percent": rate
                .filter(|r| r.stale)
                .map(|_| cfg.rate_stale_margin * 100.0),
            "fetched_at": rate.map(|r| r.fetched_at),
            // When a fresh row turns stale, and when a stale one stops pricing at all.
            "fresh_until": rate.map(|r| r.fetched_at + chrono::Duration::seconds(cfg.rate_max_age_secs)),
            "expires_at": rate.map(|r| r.fetched_at + chrono::Duration::seconds(cfg.rate_stale_max_age_secs)),
            "description": rate.map(|r| r.description.clone()),
            "stale": rate.map(|r| r.stale),
            // The price of a call the carrier already invoiced, standing in for the deck's.
            "observed": rate.map(|r| r.observed),
            "origin_known": origin.is_some(),
        },
        "deck": deck.map(|(rows, age)| json!({
            "rows": rows,
            "age_secs": age.num_seconds(),
            "fresh_max_secs": cfg.rate_max_age_secs,
            "stale_max_secs": cfg.rate_stale_max_age_secs,
        })),
        "numbers_by_status": numbers.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
        "balance_credits": balance,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct DialBody {
    destination: String,
    source_language: String,
    target_language: String,
    #[serde(default)]
    engine_id: Option<String>,
    #[serde(default)]
    project_id: Option<Uuid>,
    #[serde(default)]
    caller_id: Option<String>,
    #[serde(default)]
    record: bool,
    #[serde(default)]
    transcribe: bool,
    #[serde(default)]
    ai_analysis: bool,
    /// Each half on its own. Absent = follow `ai_analysis`, so an older client that only
    /// knows the single switch keeps getting exactly what it asked for.
    #[serde(default)]
    ai_summary: Option<bool>,
    #[serde(default)]
    ai_sentiment: Option<bool>,
    #[serde(default)]
    estimated_minutes: Option<i32>,
    /// One key per click of "Call"; a repeat returns the existing call. 8-100 printable
    /// ASCII characters.
    #[serde(default)]
    attempt_key: Option<String>,
}

/// `POST …/voip/calls` — place a call.
pub async fn dial(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<DialBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    let cfg = cfg(&state)?;
    let provider = provider(&state)?;

    // The key is client-supplied and stored: bounded, and printable ASCII only.
    if let Some(k) = body.attempt_key.as_deref() {
        let ok = (8..=100).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic());
        if !ok {
            return Err(refuse(StatusCode::BAD_REQUEST, "bad_attempt_key"));
        }
    }

    let dest = E164::parse(&body.destination).map_err(|e| err_response(VoipError::BadNumber(e)))?;

    let origin = origin_digits(
        pool,
        org_id,
        body.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await
    .map_err(db_err)?;
    let world = service::load_world(pool, cfg, org_id, user.user_id, &dest, origin.as_deref())
        .await
        .map_err(db_err)?;

    check_project(pool, org_id, world.org.require_project, body.project_id).await?;

    // Same rule as `quote`: used as named, or refused. See `EngineRegistry::for_phone`.
    let chosen = state
        .engines
        .for_phone(
            body.engine_id.as_deref(),
            world.org.default_engine_id.as_deref(),
        )
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, e.code()))?;
    let engine = chosen.engine.clone();

    // Caller id must be a number this org owns and that the provider has verified.
    // Anything else would be caller-id spoofing, which is illegal in most of our markets
    // — so it is resolved from the database, never taken from the request body as-is.
    let caller_id = resolve_caller_id(
        pool,
        org_id,
        body.caller_id.as_deref(),
        provider.metadata().default_caller_id.as_deref(),
    )
    .await?;

    let opts = DialOptions {
        destination: body.destination.clone(),
        source_language: body.source_language.clone(),
        target_language: body.target_language.clone(),
        engine_id: engine.metadata().id.clone(),
        project_id: body.project_id,
        caller_id: Some(caller_id.as_str().to_string()),
        record: body.record,
        transcribe: body.transcribe,
        ai_analysis: body.ai_analysis
            || body.ai_summary == Some(true)
            || body.ai_sentiment == Some(true),
        ai_summary: body.ai_summary.unwrap_or(body.ai_analysis),
        ai_sentiment: body.ai_sentiment.unwrap_or(body.ai_analysis),
        estimated_minutes: body.estimated_minutes.unwrap_or(10),
        attempt_key: body.attempt_key.clone(),
    };
    // A recording that was asked for and cannot be made is refused BEFORE the phone rings.
    // It used to be dropped without a word: the caller believed the call was recorded, and
    // found out afterwards. Recording only — a transcript is on by default in the dialer, so
    // refusing it would refuse ordinary calls.
    match service::capture_reasons(cfg, &world.org, &opts).recording {
        Some("org_disabled") => {
            return Err(refuse(
                StatusCode::CONFLICT,
                "recording_unavailable_organization",
            ))
        }
        Some("deployment_disabled") => {
            return Err(refuse(
                StatusCode::CONFLICT,
                "recording_unavailable_deployment",
            ))
        }
        _ => {}
    }
    let intent = service::capture_intent(cfg, &world.org, &opts);
    let minutes = service::hold_minutes(opts.estimated_minutes, &world.org, cfg);

    let subscription_active = crate::business::credits::org_subscription_active(pool, org_id)
        .await
        .map_err(db_err)?;

    let balance: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    let in_rollout = cfg.beta_org_ids.iter().any(|id| id == &org_id.to_string());

    let q = service::check_and_quote(
        cfg,
        &world,
        &dest,
        engine.metadata(),
        intent,
        subscription_active,
        in_rollout,
        false,
        provider.metadata().eu_telephony,
        minutes,
    )
    .map_err(|e| {
        let detail = service::refusal_detail(
            &e,
            &world,
            &dest,
            subscription_active,
            in_rollout,
            false,
            provider.metadata().eu_telephony,
        );
        refusal_response(e, detail, Some(balance))
    })?;

    let created = service::dial(
        pool,
        provider,
        cfg,
        org_id,
        user.user_id,
        &dest,
        &caller_id,
        &opts,
        &world,
        &q,
        intent,
        &dest.pseudonym(&cfg.pseudonym_key),
        &state.rooms,
        &state.voip_calls,
    )
    .await
    .map_err(err_response)?;

    // One structured line per call placed, with everything an on-call needs to answer
    // "which call was that and what was it priced from" without touching the database.
    // The destination is the pseudonym and the prefix, never the number.
    tracing::info!(
        call_id = %created.call_id,
        org_id = %org_id,
        engine_id = %opts.engine_id,
        country = %dest.region(),
        recipient = %dest.pseudonym(&cfg.pseudonym_key),
        price_per_minute = %created.price_per_minute,
        reserved_credits = created.reserved_credits,
        attempt_key_present = opts.attempt_key.is_some(),
        "voip call placed"
    );

    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.call.started",
        "voip_call",
        created.call_id,
        // The pseudonym, never the number: audit rows are exported and read widely.
        json!({
            "country": dest.region(),
            "recipient": dest.pseudonym(&cfg.pseudonym_key),
            "engine_id": opts.engine_id,
            "recording": intent.recording,
            "transcription": intent.transcription,
            "reserved_credits": created.reserved_credits,
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "call_id": created.call_id,
            "session_id": created.session_id,
            // The room to join. A phone call is a room with a telephone in it; the caller
            // is an ordinary browser peer and joins it the ordinary way.
            "room": created.room,
            "status": created.status.as_str(),
            "reserved_credits": created.reserved_credits,
            "price_per_minute": created.price_per_minute,
        })),
    )
        .into_response())
}

/// Digits of the number a call would be placed FROM, for origination-aware pricing.
/// Soft by design: it never refuses (that is `resolve_caller_id`'s job) and an org with no
/// number yet simply prices from the global row.
async fn origin_digits(
    pool: &crate::db::Pool,
    org_id: Uuid,
    requested: Option<&str>,
    provider_default: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT e164 FROM voip_numbers
         WHERE org_id = $1 AND status <> 'released' AND outbound_enabled
           AND verification_status = 'verified' AND ($2::text IS NULL OR e164 = $2)
         ORDER BY is_default DESC, created_at
         LIMIT 1",
    )
    .bind(org_id)
    .bind(requested)
    .fetch_optional(pool)
    .await?;
    Ok(owned
        .or_else(|| {
            requested
                .is_none()
                .then(|| provider_default.map(str::to_string))
                .flatten()
        })
        .map(|n| n.chars().filter(char::is_ascii_digit).collect::<String>())
        .filter(|d| !d.is_empty()))
}

/// The numbers an operator may choose to present, org default first. The deployment's own
/// line is offered only as the fallback when the org owns none, which mirrors
/// [`resolve_caller_id`] so what is listed is exactly what a dial would accept.
async fn caller_id_options(
    pool: &crate::db::Pool,
    org_id: Uuid,
    provider_default: Option<&str>,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let owned: Vec<(String, bool)> = sqlx::query_as(
        "SELECT e164, is_default FROM voip_numbers
         WHERE org_id = $1 AND outbound_enabled AND status <> 'released'
           AND verification_status = 'verified'
         ORDER BY is_default DESC, created_at",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    if !owned.is_empty() {
        return Ok(owned
            .into_iter()
            .map(|(e164, is_default)| json!({"e164": e164, "default": is_default, "source": "organization"}))
            .collect());
    }
    Ok(provider_default
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| vec![json!({"e164": n, "default": true, "source": "deployment"})])
        .unwrap_or_default())
}

/// Resolve the presented caller id from numbers the org actually owns.
async fn resolve_caller_id(
    pool: &crate::db::Pool,
    org_id: Uuid,
    requested: Option<&str>,
    provider_default: Option<&str>,
) -> Result<E164, Response> {
    let row: Option<String> = match requested {
        Some(want) => sqlx::query_scalar(
            "SELECT e164 FROM voip_numbers
             WHERE org_id = $1 AND e164 = $2 AND outbound_enabled AND status <> 'released'
               AND verification_status = 'verified'",
        )
        .bind(org_id)
        .bind(want)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?,
        None => sqlx::query_scalar(
            "SELECT e164 FROM voip_numbers
             WHERE org_id = $1 AND outbound_enabled AND status <> 'released'
               AND verification_status = 'verified'
             ORDER BY is_default DESC, created_at
             LIMIT 1",
        )
        .bind(org_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?,
    };

    // Falling back to the deployment's own number is deliberate and narrow: it belongs to
    // the operator, so it cannot impersonate anyone. A number the CALLER named that we
    // cannot verify is refused outright — arbitrary caller-id spoofing is illegal in most
    // of our markets.
    //
    // The fallback comes from the PROVIDER's metadata rather than from a provider-specific
    // environment variable: `TELNYX_DEFAULT_CALLER_ID` is a Telnyx name, and provider names
    // stop at the `telephony::` boundary.
    let raw = match (row, requested) {
        (Some(n), _) => n,
        (None, Some(_)) => {
            return Err(refuse(StatusCode::FORBIDDEN, "caller_id_unverified"));
        }
        (None, None) => provider_default
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "caller_id_missing"))?,
    };

    E164::parse(&raw).map_err(|e| err_response(VoipError::BadNumber(e)))
}

#[derive(Debug, Default, Deserialize)]
pub struct HistoryQuery {
    project_id: Option<Uuid>,
    page: Option<i64>,
    limit: Option<i64>,
}

#[derive(Debug, Serialize, FromRow)]
struct CallRow {
    id: Uuid,
    status: String,
    failure_reason: Option<String>,
    direction: String,
    recipient_country: String,
    /// Display form only. The full number is deliberately NOT in the list payload — a
    /// history page is the most-exported view in the product.
    recipient_masked: String,
    source_language: String,
    target_language: String,
    engine_id: String,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    credits_consumed: i32,
    recording_status: String,
    transcription_status: String,
    consent_status: String,
    project_id: Option<Uuid>,
    project_name: Option<String>,
    /// Nobody answered in time (spec 0116). A fact on the row rather than something the
    /// list infers from a zero duration — a call that connected and lasted no time is not
    /// the same event as one nobody picked up.
    missed: bool,
    /// Who it was, when the address book knew (spec 0114).
    contact_name: Option<String>,
}

/// `GET …/voip/calls` — paginated history. Non-admins see only their own calls (R28).
pub async fn history(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<HistoryQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");

    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let page = q.page.unwrap_or(1).max(1);

    let rows: Vec<CallRow> = sqlx::query_as(
        "SELECT c.id, c.status, c.failure_reason, c.direction, c.recipient_country,
                '+' || substring(ltrim(c.recipient_e164, '+') from 1 for 2) || '••••' ||
                    right(c.recipient_e164, 4) AS recipient_masked,
                c.source_language, c.target_language, c.engine_id, c.started_at,
                c.ended_at, c.duration_seconds, c.credits_consumed, c.recording_status,
                c.transcription_status, c.consent_status, c.project_id,
                p.name AS project_name, c.missed, ct.name AS contact_name
         FROM voip_calls c
         LEFT JOIN projects p ON p.id = c.project_id
         LEFT JOIN voip_contacts ct ON ct.id = c.contact_id
         WHERE c.org_id = $1
           AND ($2::uuid IS NULL OR c.project_id = $2)
           AND ($3 OR c.user_id = $4)
         ORDER BY c.started_at DESC
         LIMIT $5 OFFSET $6",
    )
    .bind(org_id)
    .bind(q.project_id)
    .bind(is_admin)
    .bind(user.user_id)
    .bind(limit)
    .bind((page - 1) * limit)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;

    Ok(Json(json!({ "calls": rows, "page": page, "limit": limit })).into_response())
}

#[derive(Debug, Serialize, FromRow)]
struct CallDetailRow {
    id: Uuid,
    session_id: Uuid,
    /// So a caller who reloaded the page can get back into a call that is still live.
    room: Option<String>,
    status: String,
    failure_reason: Option<String>,
    direction: String,
    /// The full number. Returned by this endpoint only.
    recipient_e164: String,
    recipient_country: String,
    source_language: String,
    target_language: String,
    engine_id: String,
    started_at: DateTime<Utc>,
    answered_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    credits_consumed: i32,
    /// The number the call was placed FROM — the one the recipient saw.
    caller_e164: Option<String>,
    /// Credits held when the call was placed. `None` for calls that predate the column.
    reserved_credits: Option<i32>,
    /// Why the provider says it ended, verbatim (`normal_clearing`, `user_busy`, …) and the
    /// SIP code. `None` = not reported, which is not the same as a clean hangup.
    hangup_cause: Option<String>,
    sip_code: Option<i32>,
    /// How consent was given (`dtmf`, `announcement`, …); `None` when the call predates it.
    consent_method: Option<String>,
    /// What the customer was shown at dial time: tier, matched prefix, rate age, stale flag,
    /// price per minute. The detail reads THIS, so estimate and detail cannot disagree.
    quote_snapshot: Option<serde_json::Value>,
    /// The carrier's leg ids, for a support conversation with the provider.
    provider_leg_ids: Vec<String>,
    /// Which carrier ran the call, and the region it ran in (a residency claim that can be
    /// checked afterwards), and the seconds the carrier billed — all facts about the call,
    /// none of them our cost.
    provider: String,
    provider_region: Option<String>,
    billed_sec: Option<i32>,
    /// Why the provider's cost is not final yet (`provider_cost_not_exposed`, …). A reason
    /// code, never an amount: our cost and margin stay on the server.
    provider_cost_reason: Option<String>,
    /// Why each capture is NOT happening (`not_requested`, `org_disabled`,
    /// `deployment_disabled`, `needs_transcript`), or null when it is. Lets the detail page
    /// explain an absent recording instead of hiding the section.
    recording_reason: Option<String>,
    transcription_reason: Option<String>,
    ai_analysis_reason: Option<String>,
    /// The analysis job's own state, so a failure is visible and bounded.
    ai_analysis_attempts: i32,
    ai_analysis_error: Option<String>,
    recording_error: Option<String>,
    quoted_price_per_min: Option<Decimal>,
    /// The part of it charged per started minute. Null: charged entirely by the second.
    quoted_per_started_minute: Option<Decimal>,
    /// `"pending"` until the provider rates the leg, then `"final"`.
    ///
    /// Deliberately a **status and not a number**. What the leg cost us
    /// (`actual_provider_cost_usd`) and the margin we made on it (`gross_margin`) are
    /// business-internal and stay on the server — the same rule `engine/metadata.rs`
    /// enforces for the engine catalogue with `engine_info_never_leaks_cost_or_markup`.
    /// What the customer agreed to (`quoted_price_per_min`) and what they paid
    /// (`credits_consumed`) are theirs, and both are still here. Spec 0112 R6.
    cost_status: String,
    recording_status: String,
    /// True only when there is an actual recording to fetch: `recording_status = 'saved'`
    /// AND a provider handle still exists. Telnyx recordings were captured (webhook.rs's
    /// RecordingSaved handler) but never surfaced here — the dashboard had no way to know
    /// one existed, let alone play it (fixed 1.58.5, spec 0111 R21). Mirrors exactly what
    /// `business::retention::sweep_voip_recordings_once` clears on purge (`recording_status
    /// = 'deleted'`, `provider_recording_id = NULL`), so a purged recording reads as
    /// unavailable again rather than as a dangling "yes" `GET …/recording` can't serve.
    recording_available: bool,
    transcription_status: String,
    /// Left out of the analytics by an admin. Still billed, still in the history.
    is_test: bool,
    /// Whether the caller ticked "AI summary + sentiment" at dial time (spec 0111 R23).
    /// Without this the dashboard could not tell "not requested" apart from "requested
    /// but still generating" — both read as no report/sentiment yet — and showed the same
    /// blank AI section either way (fixed 1.58.5, alongside the sweep gap that made the
    /// sentiment half of that request never run at all).
    ai_analysis_requested: bool,
    consent_status: String,
    project_id: Option<Uuid>,
    /// The project's name, so the detail page can say which project the call belongs to.
    project_name: Option<String>,
    /// Who was called, when the address book knew (spec 0114). Null after the contact is
    /// deleted — the call outlives the convenience data that described it.
    contact_id: Option<Uuid>,
    contact_name: Option<String>,
}

/// `GET …/voip/calls/{id}` — one call, with the money detail.
pub async fn detail(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");

    // `org_id` in the WHERE clause is the tenancy boundary: a call id from another org
    // returns 404, not the row.
    let row: Option<CallDetailRow> = sqlx::query_as(
        // `room` only while the call is live: it is a join handle, and handing one out
        // for a call that is over invites someone into a room nobody is in.
        "SELECT c.id, c.session_id,
                CASE WHEN c.status NOT IN ('completed', 'failed') THEN s.room END AS room,
                c.status, c.failure_reason, c.direction, c.recipient_e164,
                c.recipient_country, c.source_language, c.target_language, c.engine_id,
                c.started_at, c.answered_at, c.ended_at, c.duration_seconds, c.credits_consumed,
                c.caller_e164, c.reserved_credits, c.hangup_cause, c.sip_code,
                c.consent_method, c.quote_snapshot, c.provider_leg_ids,
                c.provider, c.provider_region, c.billed_sec, c.provider_cost_reason,
                c.recording_reason, c.transcription_reason, c.ai_analysis_reason,
                c.ai_analysis_attempts, c.ai_analysis_error, c.recording_error,
                c.quoted_price_per_min, c.quoted_per_started_minute,
                CASE WHEN c.actual_provider_cost_usd IS NULL THEN 'pending' ELSE 'final' END
                    AS cost_status,
                c.recording_status,
                (c.recording_status = 'saved' AND c.provider_recording_id IS NOT NULL)
                    AS recording_available,
                c.transcription_status, c.is_test, c.ai_analysis_requested, c.consent_status,
                c.project_id, p.name AS project_name, c.contact_id, ct.name AS contact_name
         FROM voip_calls c
         JOIN call_sessions s ON s.id = c.session_id
         LEFT JOIN projects p ON p.id = c.project_id
         LEFT JOIN voip_contacts ct ON ct.id = c.contact_id
         WHERE c.id = $1 AND c.org_id = $2 AND ($3 OR c.user_id = $4)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    let Some(r) = row else {
        return Err(not_found("call not found"));
    };

    // The full number IS returned here, and only here: the detail view is the record the
    // customer paid for, and a sales rep has to be able to see who they called. The list
    // view and every log carry the masked or pseudonymous form instead.
    //
    // Our provider cost and our margin are NOT returned, to anyone, at any role — see
    // `CallDetailRow::cost_status`. Reconciliation is reported as `pending` rather than as
    // a zero, because a zero reads as "this call was free", which is a very different
    // claim from "the provider has not rated it yet". See docs/voip-telnyx-setup.md §7.
    let ai = crate::voip::analysis::states(pool, r.session_id)
        .await
        .map_err(db_err)?;
    let mut body = serde_json::to_value(&r).unwrap_or_default();
    body["ai_tasks"] = ai;
    Ok(Json(body).into_response())
}

#[derive(Debug, Deserialize)]
pub struct MarkTest {
    is_test: bool,
}

/// `PUT …/voip/calls/{id}/test` (admin+) — count this call as business activity, or not.
///
/// Analytics only: the call stays in the history and on the bill, because it happened and the
/// carrier charged for it.
pub async fn mark_test(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<MarkTest>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let changed = sqlx::query(
        "UPDATE voip_calls SET is_test = $3, updated_at = now() WHERE id = $1 AND org_id = $2",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(body.is_test)
    .execute(pool)
    .await
    .map_err(db_err)?
    .rows_affected();
    if changed == 0 {
        return Err(not_found("call not found"));
    }
    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.call.marked_test",
        "voip_call",
        call_id,
        json!({ "is_test": body.is_test }),
    );
    Ok(Json(json!({ "is_test": body.is_test })).into_response())
}

/// `POST …/voip/calls/{id}/ai/retry` — run the failed half of a call's analysis again.
///
/// Only the person who placed the call: the analysis is charged to the account that asked for
/// it, and an administrator must not be able to spend a colleague's balance.
pub async fn retry_analysis(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    let mine: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM voip_calls WHERE id = $1 AND org_id = $2 AND user_id = $3)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(user.user_id)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;
    if !mine {
        return Err(not_found("call not found"));
    }
    let reopened = crate::voip::analysis::retry(pool, call_id)
        .await
        .map_err(db_err)?;
    if reopened == 0 {
        return Err(refuse(StatusCode::CONFLICT, "nothing_to_retry"));
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "reopened": reopened }))).into_response())
}

/// `POST …/voip/calls/{id}/transcript/retry` — rebuild a failed transcript from the recording.
///
/// The same people who may read the call may ask: it costs nobody anything.
pub async fn retry_transcript(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");
    let visible: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM voip_calls
                         WHERE id = $1 AND org_id = $2 AND ($3 OR user_id = $4))",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;
    if !visible {
        return Err(not_found("call not found"));
    }
    if state.config.deepgram_key.is_empty() {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "transcription_unavailable",
        ));
    }
    let recording_id = crate::voip::capture::begin_retranscription(pool, call_id)
        .await
        .map_err(db_err)?
        .map_err(|r| refuse(StatusCode::CONFLICT, r.code()))?;
    let st = state.clone();
    tokio::spawn(async move {
        crate::voip::capture::retranscribe(&st, call_id, &recording_id).await;
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "status": "processing" })),
    )
        .into_response())
}

/// `GET …/voip/calls/{id}/recording` — a fresh, short-lived URL for a saved recording
/// (spec 0111 R21, fixed 1.58.5).
///
/// The provider's own URL is never persisted and handed out later: on Telnyx it is
/// itself a presigned link good for only a few minutes (docs/voip-telnyx-setup.md), so
/// the value `voip_calls.provider_recording_url` stashed at RecordingSaved time is
/// already stale by the time anyone opens the call in the dashboard. This mints a new
/// one, on demand, from the durable `provider_recording_id` handle instead.
pub async fn recording_url(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");
    let telephony = provider(&state)?;

    // Same auth/role/org-scoping as `detail` above, including the same non-admin
    // "only calls I placed" restriction — a recording is part of the call record, not a
    // separately-scoped resource.
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT recording_status, provider_recording_id FROM voip_calls
         WHERE id = $1 AND org_id = $2 AND ($3 OR user_id = $4)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    // Cross-org / doesn't exist / not this member's call: 404 "call not found", exactly
    // like `detail` — a 403 here would itself confirm the call id exists.
    let Some((status, recording_id)) = row else {
        return Err(not_found("call not found"));
    };
    // Not actually saved, or saved with no durable handle (see `CallDetailRow::
    // recording_available` for why both matter): nothing to fetch. A stable JSON code
    // rather than the plain-text `not_found`, because the dashboard needs to branch on
    // this one specifically (KNOWN_REASONS convention, see `refuse` above).
    let (Some(recording_id), true) = (recording_id, status == "saved") else {
        return Err(refuse(StatusCode::NOT_FOUND, "recording_unavailable"));
    };

    match telephony.recording_download_url(&recording_id).await {
        Ok(Some(dl)) => {
            // Listening to a recorded conversation is itself an auditable act: who, which
            // call, when. The URL is never logged.
            crate::business::audit::log_audit_event(
                pool,
                org_id,
                user.user_id,
                "voip.recording.played",
                "voip_call",
                call_id,
                json!({}),
            );
            Ok(Json(json!({
                "url": dl.url,
                "expires_at": dl.expires_at.to_rfc3339(),
            }))
            .into_response())
        }
        // The provider has nothing to hand out (purged there, or no link yet) — same
        // refusal as "not saved" above; the caller cannot tell these apart and does not
        // need to.
        Ok(None) => Err(refuse(StatusCode::NOT_FOUND, "recording_unavailable")),
        Err(e) => {
            tracing::error!(%call_id, error = %e, "recording download url fetch failed");
            Err(refuse(StatusCode::BAD_GATEWAY, "recording_unavailable"))
        }
    }
}

/// `DELETE …/voip/calls/{id}/recording` (admin+) — erase a call's recording now.
///
/// Bytes first, pointer second, exactly as the retention sweep does: the carrier's copy is
/// deleted before the handle is forgotten, so a failed delete leaves the handle in place to
/// retry rather than stranding audio nobody can name. The call, its transcript and its
/// billing are untouched — only the audio goes.
pub async fn delete_recording(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let telephony = provider(&state)?;

    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT provider_recording_id FROM voip_calls WHERE id = $1 AND org_id = $2",
    )
    .bind(call_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some((handle,)) = row else {
        return Err(not_found("call not found"));
    };
    let Some(handle) = handle else {
        return Err(refuse(StatusCode::NOT_FOUND, "recording_unavailable"));
    };

    if let Err(e) = telephony.delete_recording(&handle).await {
        tracing::error!(%call_id, error = %e, "recording delete failed at the provider");
        return Err(refuse(StatusCode::BAD_GATEWAY, "recording_delete_failed"));
    }
    sqlx::query(
        "UPDATE voip_calls
            SET recording_status = 'deleted', provider_recording_id = NULL,
                provider_recording_url = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(call_id)
    .execute(pool)
    .await
    .map_err(db_err)?;

    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.recording.deleted",
        "voip_call",
        call_id,
        json!({}),
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Serialize, FromRow)]
struct NumberRow {
    id: Uuid,
    e164: String,
    country: String,
    label: Option<String>,
    is_default: bool,
    inbound_enabled: bool,
    outbound_enabled: bool,
    verification_status: String,
    /// The lifecycle (spec 0115). `pending_regulatory` is its own state because saying
    /// "active" while a regulator is the blocker is a lie with a fine attached.
    status: String,
    status_reason: Option<String>,
    regulatory_requirement: Option<String>,
    /// What the customer pays each month — the price recorded when the number was bought,
    /// never today's. Our own cost and the markup stay on the server.
    customer_monthly_usd: Option<Decimal>,
    next_renewal_at: Option<DateTime<Utc>>,
    /// The customer chose not to renew: the line ends at `next_renewal_at`.
    cancel_at_period_end: bool,
}

/// `GET …/voip/numbers` — the organisation's own telephone numbers (spec 0112 R3).
///
/// Read-only. Searching, buying, verifying and releasing numbers are spec 0115; this
/// exists because without it the dialer's caller-id select had exactly one hardcoded
/// option and could not name a number the organisation actually owns.
///
/// Every row is returned, including the ones that may not be presented as caller id yet,
/// each carrying the state that says so. Filtering them out here would hide a number stuck
/// in `pending` from the admin who needs to chase it. Which rows are *usable* is decided
/// by `resolve_caller_id` on the way out, and mirrored in the client as a pure function —
/// this endpoint reports, it does not adjudicate.
///
/// The numbers are returned in full. R23's masking rule is about the **recipient's**
/// number in logs and lists; these belong to the organisation asking for them, and a
/// caller id you cannot read is not a caller id you can choose.
#[derive(Debug, Default, Deserialize)]
pub struct NumbersQuery {
    /// Give-backs are kept as rows (the history of what the org owned) but are not part of
    /// its working inventory, so they are hidden unless asked for.
    #[serde(default)]
    include_released: bool,
}

pub async fn numbers(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<NumbersQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;

    let rows: Vec<NumberRow> = sqlx::query_as(
        "SELECT id, e164, country, label, is_default, inbound_enabled, outbound_enabled,
                verification_status, status, status_reason, regulatory_requirement,
                customer_monthly_usd, next_renewal_at, cancel_at_period_end
         FROM voip_numbers
         WHERE org_id = $1 AND ($2 OR status <> 'released')
         ORDER BY is_default DESC, created_at",
    )
    .bind(org_id)
    .bind(q.include_released)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;

    // The line a call is actually presented from when the org has no usable number of its
    // own. Said here, on the page that lists numbers, so "you own nothing" and "your calls
    // show +34…" can no longer sit on two screens as a contradiction. An admin sees the
    // number itself; a member only that a shared line exists.
    let is_admin = matches!(
        require_role(pool, org_id, user.user_id, MEMBER)
            .await?
            .as_str(),
        "admin" | "owner"
    );
    let usable_own = caller_id_options(pool, org_id, None)
        .await
        .map_err(db_err)?;
    let default_line = if usable_own.is_empty() {
        provider(&state)
            .ok()
            .and_then(|p| p.metadata().default_caller_id.clone())
            .and_then(|n| crate::telephony::E164::parse(n.trim()).ok())
            .map(|n| {
                json!({
                    "provided_by": "voxtranslate",
                    "e164": if is_admin { Some(n.as_str().to_string()) } else { None },
                    "masked": n.masked(),
                })
            })
    } else {
        None
    };

    Ok(Json(json!({
        "numbers": rows,
        "default_line": default_line,
        // Why the "takes calls" switch is locked, or null when it is not.
        "inbound_blocker": crate::voip::numbers::inbound_blocker(&state),
    }))
    .into_response())
}

/// `GET …/voip/incoming` — the calls ringing for ME right now.
pub async fn incoming(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    /// `(call, caller, caller's name if known, our number, caller's language)`.
    type Ringing = (Uuid, String, Option<String>, Option<String>, String);
    let rows: Vec<Ringing> = sqlx::query_as(
        "SELECT c.id, c.recipient_e164, ct.name, c.caller_e164, c.target_language
           FROM voip_calls c LEFT JOIN voip_contacts ct ON ct.id = c.contact_id
          WHERE c.org_id = $1 AND c.direction = 'inbound' AND c.answered_by IS NULL
            AND NOT c.missed AND c.status NOT IN ('completed', 'failed')
            AND c.ring_deadline_at > now() AND $2 = ANY(c.rang_user_ids)
          ORDER BY c.started_at LIMIT 10",
    )
    .bind(org_id)
    .bind(user.user_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let calls: Vec<_> = rows
        .into_iter()
        .map(|(id, from, name, to, language)| {
            let masked = E164::parse(&from).map(|n| n.masked()).unwrap_or_default();
            json!({ "id": id, "from": name.unwrap_or(masked), "to": to, "language": language })
        })
        .collect();
    Ok(Json(json!({ "calls": calls })).into_response())
}

/// Hold the credits, note the language, connect the line. The caller undoes a failure.
#[allow(clippy::too_many_arguments)]
async fn connect_claimed(
    state: &AppState,
    pool: &crate::db::Pool,
    provider: &dyn crate::telephony::TelephonyProvider,
    org_id: Uuid,
    call_id: Uuid,
    user_id: Uuid,
    legs: &[String],
    language: Option<String>,
) -> Result<(), Response> {
    let vcfg = cfg(state)?;
    let engine = state.engines.default();
    let org = service::load_org_settings(pool, org_id)
        .await
        .map_err(db_err)?;
    let records: bool =
        sqlx::query_scalar("SELECT recording_status <> 'none' FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    // Paid for before it is connected, exactly like a call going out.
    let held = crate::voip::inbound::hold_for(
        pool,
        vcfg,
        call_id,
        Some(user_id),
        Some(engine.metadata()),
        records,
        service::hold_minutes(10, &org, vcfg),
    )
    .await
    .map_err(db_err)?;
    if held.is_none() {
        return Err(refuse(StatusCode::PAYMENT_REQUIRED, "insufficient_credits"));
    }
    if let Some(lang) = language
        .map(|l| l.trim().to_lowercase())
        .filter(|l| (2..=8).contains(&l.len()) && l != "auto")
    {
        sqlx::query("UPDATE voip_calls SET source_language = $2 WHERE id = $1")
            .bind(call_id)
            .bind(&lang)
            .execute(pool)
            .await
            .map_err(db_err)?;
        state.voip_calls.set_operator_language(call_id, &lang);
    }
    // The carrier line is answered only now, by the person who picked up: until this point
    // the caller has heard ringing and nobody has been billed for a connected call.
    for leg in legs {
        let leg_id = crate::telephony::LegId::new(leg.clone());
        if let Err(e) = provider.answer(&leg_id).await {
            // The caller may have hung up while it rang, or the carrier refused.
            tracing::warn!(call = %call_id, "inbound answer failed: {e:?}");
            return Err(refuse(StatusCode::BAD_GATEWAY, "answer_failed"));
        }
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
pub struct AnswerBody {
    /// What the person picking up speaks. The caller is translated into it.
    #[serde(default)]
    language: Option<String>,
}

/// `POST …/voip/calls/{id}/answer` — I am taking this call (spec 0116 R3).
///
/// Records WHO picked up, which is what makes a missed call a fact rather than an
/// inference: `answered_by IS NULL` past the ring deadline is the definition the sweep
/// uses. First to claim it wins — the `answered_by IS NULL` in the WHERE is the race
/// guard, so two people pressing at once cannot both be the answerer.
pub async fn answer_inbound(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
    body: Option<Json<AnswerBody>>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;

    let provider = provider(&state)?;
    let claimed: Option<(Option<String>, Vec<String>, Uuid)> = sqlx::query_as(
        "UPDATE voip_calls c
            SET answered_by = $3, ring_deadline_at = NULL, user_id = $3, updated_at = now()
          FROM call_sessions s
          WHERE c.id = $1 AND c.org_id = $2 AND c.session_id = s.id
            AND c.direction = 'inbound' AND c.answered_by IS NULL
            -- Once the ring window has been given up on (`missed`) the call belongs to the
            -- sweep: either hung up or taking a message. Claiming it then would race the
            -- sweep's hangup, and a recording nobody stops.
            AND c.missed = FALSE
            AND c.status NOT IN ('completed', 'failed')
          RETURNING s.room, c.provider_leg_ids, s.id",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    // Somebody else already took it, or it is over. Not an error — two colleagues reaching
    // for the same ringing call is the normal case, not a fault.
    let Some((room, legs, session_id)) = claimed else {
        return Err(refuse(StatusCode::CONFLICT, "already_answered"));
    };

    // Everything between the claim and the connected line. Whatever fails, the claim and any
    // hold go back: a call with an answerer and no line is one nobody can take and no sweep
    // looks at, while the caller listens to it ring.
    let language = body.and_then(|Json(b)| b.language);
    let connected = connect_claimed(
        &state,
        pool,
        provider,
        org_id,
        call_id,
        user.user_id,
        &legs,
        language,
    );
    if let Err(refusal) = connected.await {
        if let Err(e) = crate::voip::reservation::release(pool, call_id, session_id).await {
            tracing::error!(call = %call_id, "could not release the hold: {e}");
        }
        if let Err(e) = sqlx::query(
            "UPDATE voip_calls
                SET answered_by = NULL, user_id = NULL,
                    ring_deadline_at = now() + interval '5 seconds'
              WHERE id = $1 AND status NOT IN ('completed', 'failed')",
        )
        .bind(call_id)
        .execute(pool)
        .await
        {
            // Loud, because only a human can untangle it.
            tracing::error!(call = %call_id, "could not release the claim: {e}");
        }
        return Err(refusal);
    }

    // The notice, the consent question and the audio path follow from the carrier's `answered`
    // event, on the same road as a call going out. Speaking here as well said it twice.

    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.call.answered",
        "voip_call",
        call_id,
        json!({ "direction": "inbound" }),
    );

    Ok(Json(json!({ "room": room })).into_response())
}

/// `POST …/voip/calls/{id}/hangup`.
pub async fn hangup(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");
    let provider = provider(&state)?;

    let legs: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT provider_leg_ids FROM voip_calls
         WHERE id = $1 AND org_id = $2 AND ($3 OR user_id = $4)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    let Some(legs) = legs else {
        return Err(not_found("call not found"));
    };

    for leg in legs {
        // Best effort per leg: the far party may already have hung up one of them, and
        // that race must not stop us tearing down the other.
        let _ = provider.hangup(&crate::telephony::LegId::new(leg)).await;
    }

    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.call.hangup_requested",
        "voip_call",
        call_id,
        json!({}),
    );

    // The authoritative state change comes from the hangup webhook. Marking it here would
    // race the provider and could settle a call that is still connected.
    Ok(Json(json!({ "requested": true })).into_response())
}

#[derive(Deserialize)]
pub struct DtmfBody {
    digits: String,
}

/// `POST …/voip/calls/{id}/dtmf` — the operator's keypad.
///
/// Only the call's own member (or an admin), only while the far party is connected, and only
/// the characters a keypad has (`0-9 * # A-D`, plus `w` for a half-second pause) — never a
/// free-form string handed to the carrier. Capped at 32 so one request cannot hold a line.
pub async fn send_dtmf(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<DtmfBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");
    let provider = provider(&state)?;

    let digits = body.digits.trim().to_string();
    if digits.is_empty()
        || digits.len() > 32
        || !digits
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | 'A'..='D' | 'w'))
    {
        return Err(refuse(StatusCode::BAD_REQUEST, "bad_dtmf"));
    }

    let row: Option<(String, Vec<String>)> = sqlx::query_as(
        "SELECT status, provider_leg_ids FROM voip_calls
         WHERE id = $1 AND org_id = $2 AND ($3 OR user_id = $4)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some((status, legs)) = row else {
        return Err(not_found("call not found"));
    };
    if !matches!(status.as_str(), "answered" | "bridged") {
        return Err(refuse(StatusCode::CONFLICT, "call_not_connected"));
    }

    for leg in legs {
        match provider
            .send_dtmf(&crate::telephony::LegId::new(leg), &digits)
            .await
        {
            Ok(()) => {}
            Err(crate::telephony::ProviderError::Unsupported { .. }) => {
                return Err(refuse(StatusCode::NOT_IMPLEMENTED, "dtmf_unsupported"));
            }
            Err(e) => {
                tracing::error!(%call_id, error = %e, "sending DTMF failed");
                return Err(refuse(StatusCode::BAD_GATEWAY, "dtmf_failed"));
            }
        }
    }
    // The digits are not logged: they can be a PIN.
    tracing::info!(%call_id, count = digits.len(), "operator sent DTMF");
    // That keys were pressed, never WHICH: digits can be a PIN or a card number.
    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.call.dtmf_sent",
        "voip_call",
        call_id,
        json!({ "count": digits.chars().count() }),
    );
    Ok(Json(json!({ "sent": true })).into_response())
}

/// `GET …/voip/settings` (member) and `PUT` (admin).
pub async fn get_settings(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    let s = service::load_org_settings(pool, org_id)
        .await
        .map_err(db_err)?;
    // `None` and `0` both mean "keep until an admin deletes it": the purge only acts on a
    // positive number of days.
    let retention: Option<i32> = sqlx::query_scalar(
        "SELECT recording_retention_days FROM voip_org_settings WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?
    .flatten();
    Ok(Json(json!({
        "enabled": s.policy.enabled,
        "home_country": s.home_country,
        "allowed_countries": s.policy.allowed_countries,
        "blocked_countries": s.policy.blocked_countries,
        "allow_international": s.policy.allow_international,
        "consent_policy": s.consent_policy.as_str(),
        "consent_refused_action": s.consent_refused_action.as_str(),
        "recording_enabled": s.recording_enabled,
        "transcription_enabled": s.transcription_enabled,
        "ai_analysis_enabled": s.ai_analysis_enabled,
        "ai_summary_enabled": s.ai_summary_enabled,
        "ai_sentiment_enabled": s.ai_sentiment_enabled,
        "max_call_minutes": s.max_call_minutes,
        "max_concurrent_per_user": s.policy.max_concurrent_per_user,
        "max_concurrent_per_org": s.policy.max_concurrent_per_org,
        "default_engine_id": s.default_engine_id,
        "require_project": s.require_project,
        "recording_retention_days": retention,
        // What this deployment can do at all, whatever the organisation chose. Without it an
        // admin could switch recording on, a caller could tick it, a recipient could consent
        // to it — and nothing would be recorded.
        "capture_available": capture_available(&state),
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct SettingsBody {
    enabled: bool,
    #[serde(default)]
    home_country: Option<String>,
    #[serde(default)]
    allowed_countries: Vec<String>,
    #[serde(default)]
    blocked_countries: Vec<String>,
    #[serde(default = "yes")]
    allow_international: bool,
    #[serde(default)]
    consent_policy: Option<String>,
    #[serde(default)]
    consent_refused_action: Option<String>,
    #[serde(default)]
    recording_enabled: bool,
    // NOT `default = "yes"`. An admin who omits this field has said nothing about
    // transcription, and `OrgSettings::default_for_new_org` is explicit that capture stays
    // off until somebody asks for it. Migration 059 brings the column default into line.
    #[serde(default)]
    transcription_enabled: bool,
    #[serde(default)]
    ai_analysis_enabled: bool,
    /// The two halves, separately. Both absent = the old single switch decides both, so a
    /// client that predates the split behaves exactly as before.
    #[serde(default)]
    ai_summary_enabled: Option<bool>,
    #[serde(default)]
    ai_sentiment_enabled: Option<bool>,
    #[serde(default)]
    max_call_minutes: Option<i32>,
    #[serde(default)]
    max_concurrent_per_user: Option<i32>,
    #[serde(default)]
    max_concurrent_per_org: Option<i32>,
    #[serde(default)]
    default_engine_id: Option<String>,
    #[serde(default)]
    require_project: bool,
    /// How long a call recording is kept. Omitted = unchanged; `0` = keep until deleted by
    /// hand; otherwise 1..=3650 days, after which the retention sweep purges it.
    #[serde(default)]
    recording_retention_days: Option<i32>,
}

fn yes() -> bool {
    true
}

pub async fn put_settings(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<SettingsBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    // Refuse the incoherent combination at the boundary rather than letting the call-time
    // escalation quietly override an admin's setting on every call.
    let policy =
        consent::ConsentPolicy::parse(body.consent_policy.as_deref().unwrap_or("press_key"));
    if policy == consent::ConsentPolicy::Disabled
        && (body.recording_enabled || body.transcription_enabled)
    {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "consent_required_for_capture",
        ));
    }

    // The org's default tier is what a call uses when the dialer names none. Storing one a
    // phone call cannot run (voice cloning is meetings-only) would only be set aside later;
    // refuse it where the admin can see why.
    //
    // Only a CHANGE is checked. An org may already hold a default stored before this rule
    // existed; resending it unchanged on an unrelated save must not lock the admin out of
    // every setting. Dialing sets such a default aside (see `for_phone`) rather than using it.
    if let Some(id) = body.default_engine_id.as_deref().filter(|i| !i.is_empty()) {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT default_engine_id FROM voip_org_settings WHERE org_id = $1")
                .bind(org_id)
                .fetch_optional(pool)
                .await
                .map_err(db_err)?
                .flatten();
        if stored.as_deref() != Some(id) {
            state
                .engines
                .for_phone(Some(id), None)
                .map_err(|e| refuse(StatusCode::BAD_REQUEST, e.code()))?;
        }
    }

    let countries_ok = |list: &[String]| {
        list.iter()
            .all(|c| c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic()))
    };
    if !countries_ok(&body.allowed_countries) || !countries_ok(&body.blocked_countries) {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_country_code"));
    }
    if let Some(home) = &body.home_country {
        if !countries_ok(std::slice::from_ref(home)) {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid_country_code"));
        }
    }

    let upper: Vec<String> = body
        .allowed_countries
        .iter()
        .map(|c| c.to_uppercase())
        .collect();
    let blocked: Vec<String> = body
        .blocked_countries
        .iter()
        .map(|c| c.to_uppercase())
        .collect();

    if body
        .recording_retention_days
        .is_some_and(|d| !(0..=3650).contains(&d))
    {
        return Err(refuse(StatusCode::BAD_REQUEST, "bad_retention"));
    }

    let summary_on = body.ai_summary_enabled.unwrap_or(body.ai_analysis_enabled);
    let sentiment_on = body
        .ai_sentiment_enabled
        .unwrap_or(body.ai_analysis_enabled);

    sqlx::query(
        "INSERT INTO voip_org_settings
            (org_id, enabled, home_country, allowed_countries, blocked_countries,
             allow_international, consent_policy, consent_refused_action, recording_enabled,
             transcription_enabled, ai_analysis_enabled, max_call_minutes,
             max_concurrent_per_user, max_concurrent_per_org, default_engine_id,
             require_project, recording_retention_days, ai_summary_enabled, ai_sentiment_enabled)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,
                 COALESCE($12, 60), COALESCE($13, 2), COALESCE($14, 10), $15, $16,
                 COALESCE($17, 90), $18, $19)
         ON CONFLICT (org_id) DO UPDATE SET
            enabled = EXCLUDED.enabled,
            home_country = EXCLUDED.home_country,
            allowed_countries = EXCLUDED.allowed_countries,
            blocked_countries = EXCLUDED.blocked_countries,
            allow_international = EXCLUDED.allow_international,
            consent_policy = EXCLUDED.consent_policy,
            consent_refused_action = EXCLUDED.consent_refused_action,
            recording_enabled = EXCLUDED.recording_enabled,
            transcription_enabled = EXCLUDED.transcription_enabled,
            ai_analysis_enabled = EXCLUDED.ai_analysis_enabled,
            ai_summary_enabled = EXCLUDED.ai_summary_enabled,
            ai_sentiment_enabled = EXCLUDED.ai_sentiment_enabled,
            max_call_minutes = EXCLUDED.max_call_minutes,
            max_concurrent_per_user = EXCLUDED.max_concurrent_per_user,
            max_concurrent_per_org = EXCLUDED.max_concurrent_per_org,
            default_engine_id = EXCLUDED.default_engine_id,
            require_project = EXCLUDED.require_project,
            recording_retention_days = COALESCE($17, voip_org_settings.recording_retention_days),
            updated_at = now()",
    )
    .bind(org_id)
    .bind(body.enabled)
    .bind(body.home_country.as_ref().map(|c| c.to_uppercase()))
    .bind(&upper)
    .bind(&blocked)
    .bind(body.allow_international)
    .bind(policy.as_str())
    .bind(
        consent::RefusedAction::parse(
            body.consent_refused_action
                .as_deref()
                .unwrap_or("continue_unrecorded"),
        )
        .as_str(),
    )
    .bind(body.recording_enabled)
    .bind(body.transcription_enabled)
    .bind(summary_on || sentiment_on)
    .bind(body.max_call_minutes)
    .bind(body.max_concurrent_per_user)
    .bind(body.max_concurrent_per_org)
    .bind(body.default_engine_id.as_deref())
    .bind(body.require_project)
    .bind(body.recording_retention_days)
    .bind(summary_on)
    .bind(sentiment_on)
    .execute(pool)
    .await
    .map_err(db_err)?;

    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.settings.updated",
        "voip_org_settings",
        org_id,
        json!({
            "enabled": body.enabled,
            "recording_enabled": body.recording_enabled,
            "transcription_enabled": body.transcription_enabled,
            "consent_policy": policy.as_str(),
            "recording_retention_days": body.recording_retention_days,
        }),
    );

    get_settings(State(state), user, Path(org_id)).await
}

/// `POST /api/voip/webhooks/{provider}` — the provider's callback.
///
/// Unauthenticated in the session sense and authenticated cryptographically: the Ed25519
/// signature is checked before the body is parsed. Always answers 200 once verified, even
/// for an event it does nothing with — a provider that is told "error" retries forever.
pub async fn inbound_webhook(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let provider = provider(&state)?;

    if provider.metadata().id != provider_id {
        return Err(not_found("unknown provider"));
    }

    let h = WebhookHeaders {
        signature: header(&headers, "telnyx-signature-ed25519")
            .or_else(|| header(&headers, "x-signature")),
        timestamp: header(&headers, "telnyx-timestamp").or_else(|| header(&headers, "x-timestamp")),
    };

    match webhook::ingest(pool, provider, &h, &body).await {
        Ok((outcome, event)) => {
            tracing::debug!(?outcome, "voip webhook");

            // Somebody is calling US (spec 0116). There is no call row yet, so `apply`
            // above answered `Unknown` — admission is what creates one. Done here rather
            // than inside `apply` because it needs the room map, the engine registry and
            // the provider, none of which a database-only function has.
            if let crate::telephony::ProviderEventKind::Incoming { from, to } = &event.kind {
                match crate::voip::inbound::admit(&state, pool, provider, &event.leg_id, from, to)
                    .await
                {
                    Ok(call_id) => tracing::info!(call = %call_id, "inbound call admitted"),
                    Err(reason) => {
                        // Hung up, and nothing written. A stranger who dialled a wrong
                        // number is owed a normal busy tone, not a row in somebody's
                        // history — and not an explanation of our schema either.
                        tracing::info!(reason = reason.as_str(), "inbound call refused");
                        let _ = provider.hangup(&event.leg_id).await;
                    }
                }
            }
            // The far end just picked up. Everything else about the call already worked
            // without this line — it rang, it billed, it settled, it appeared in history —
            // and it did all of that in silence. This is the audio path.
            if let webhook::Ingest::Applied {
                call_id,
                after: crate::voip::state::CallState::Answered,
                ..
            } = outcome
            {
                // Answered by the machine that takes messages: nobody is there to translate
                // for, and the prompt it plays is its own disclosure.
                let taking_a_message: bool =
                    sqlx::query_scalar("SELECT missed FROM voip_calls WHERE id = $1")
                        .bind(call_id)
                        .fetch_optional(pool)
                        .await
                        .unwrap_or_else(|e| {
                            // The answer is already on the record and will not be delivered
                            // again, so failing here would leave a connected, billed call
                            // with no notice and no audio.
                            tracing::error!(%call_id, "voicemail check failed, treating as a conversation: {e}");
                            None
                        })
                        .unwrap_or(false);
                if taking_a_message {
                    return Ok(StatusCode::OK.into_response());
                }
                // **Disclosure first, media second.** Not a preference — an ordering the
                // audio path depends on.
                //
                // The engine session is handed a transcript service only if the row
                // already says transcription is permitted (`session::run_leg`), and it
                // cannot be given one afterwards. So a call whose gate is still open must
                // not open its engine session yet: it would be created un-permitted, and
                // the recipient pressing 1 a second later could not change that — a
                // granted call would produce no transcript at all.
                //
                // The cost is a few seconds of silence for the caller at the start of a
                // gated call. During those seconds the recipient is listening to the
                // announcement rather than talking, so there is nothing to translate.
                let delivery = match crate::voip::disclosure::announce_on_answer(
                    pool,
                    provider,
                    call_id,
                    &event.leg_id,
                )
                .await
                {
                    Ok(d) => d,
                    Err(e) => {
                        // The call is up and nothing was captured, which is the safe side
                        // of this failure. Logged rather than returned: a 5xx would make
                        // the provider redeliver the answer event, and the second delivery
                        // is a duplicate that changes nothing.
                        crate::metrics::record_voip_disclosure_failure();
                        tracing::error!(%call_id, error = %e, "consent announcement step failed");
                        crate::voip::disclosure::Delivery::NotAnnounced {
                            reason: "disclosure_write_failed",
                        }
                    }
                };

                // Everything except an open gate arms now. An open gate arms when the
                // digit lands, or when the sweep gives up waiting for it.
                if !matches!(
                    delivery,
                    crate::voip::disclosure::Delivery::AwaitingConsent { .. }
                ) {
                    if let Ok(vcfg) = cfg(&state) {
                        crate::voip::session::arm_media(
                            &state,
                            vcfg,
                            provider,
                            call_id,
                            &event.leg_id,
                        )
                        .await;
                    }
                }
            }
            // A call that is over releases its phone leg. The common case is not a crash:
            // it is a recipient who was busy, rejected the call, or never picked up — all
            // of which end the call before any media socket exists to claim the leg.
            if let webhook::Ingest::Applied { call_id, after, .. } = &outcome {
                if after.is_terminal() {
                    crate::voip::session::reclaim(&state, *call_id);
                }
            }

            // A number order finished at the provider (spec 0119 "Webhook Fast-Path",
            // design D5). Read directly from the event kind because `apply()` above
            // resolves nothing for it (`leg_id` is empty) — this is the ONLY thing the
            // webhook does with it: nudge the affected numbers' next reconcile check
            // forward. The sweep is what actually reads live status and applies it.
            if let crate::telephony::ProviderEventKind::NumberOrderCompleted {
                sub_order_ids, ..
            } = &event.kind
            {
                if cfg(&state).map(|c| c.regulatory_reconcile).unwrap_or(false) {
                    match crate::voip::regulatory::nudge(
                        pool,
                        provider.metadata().id,
                        sub_order_ids,
                    )
                    .await
                    {
                        Ok(n) => tracing::debug!(count = n, "voip regulatory nudge from webhook"),
                        Err(e) => tracing::error!(error = %e, "voip regulatory nudge failed"),
                    }
                }
            }

            // A keypad digit while a consent gate is open is the recipient answering, and so
            // is the carrier giving up on one.
            let answer = match (&outcome, &event.kind) {
                (
                    webhook::Ingest::Recorded { call_id, .. },
                    crate::telephony::ProviderEventKind::Dtmf { digit },
                ) => Some((
                    *call_id,
                    crate::voip::disclosure::on_dtmf(
                        pool,
                        provider,
                        *call_id,
                        &event.leg_id,
                        *digit,
                        event.occurred_at,
                    )
                    .await,
                )),
                (
                    webhook::Ingest::Recorded { call_id, .. },
                    crate::telephony::ProviderEventKind::GatherTimedOut,
                ) => Some((
                    *call_id,
                    crate::voip::disclosure::on_timeout(
                        pool,
                        provider,
                        *call_id,
                        Some(&event.leg_id),
                    )
                    .await,
                )),
                _ => None,
            };
            if let Some((call_id, settled)) = answer {
                match settled {
                    // The gate is settled, so the engine session can finally be opened —
                    // knowing whether it may keep words. `EndCall` is the one outcome that
                    // arms nothing: the recipient refused and org policy says the call ends.
                    Ok(Some(crate::voip::consent::AfterConsent::StartCapture))
                    | Ok(Some(crate::voip::consent::AfterConsent::ContinueWithoutCapture)) => {
                        if let Ok(vcfg) = cfg(&state) {
                            crate::voip::session::arm_media(
                                &state,
                                vcfg,
                                provider,
                                call_id,
                                &event.leg_id,
                            )
                            .await;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(%call_id, error = %e, "could not resolve the consent gate")
                    }
                }
            }
            Ok(StatusCode::OK.into_response())
        }
        Err(e) if e.is_retryable() => {
            // We could not process a webhook that may well be valid. 503 so the provider
            // redelivers — a 401 here would tell it "this will never verify" and the event
            // would be lost, leaving the call non-terminal with credits held.
            tracing::warn!(error = e.code(), "voip webhook could not be processed");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": e.code() })),
            )
                .into_response())
        }
        // A REFUSED webhook is a 401, not a 5xx: the provider must not retry something
        // that will never verify, and a 5xx would make it try for hours.
        Err(e) => {
            // A sustained non-zero rate here means someone who cannot sign is posting to
            // the endpoint, which is worth an alert on its own.
            crate::metrics::record_voip_webhook_rejected();
            Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": e.code() }))).into_response())
        }
    }
}

/// `POST …/voip/calls/{id}/video-invite` — offer the recipient a browser room.
///
/// Returns a link the caller passes on however they like. There is no channel from here to
/// a telephone: they are already talking to the person, so reading it out or sending it
/// through whatever they already use is the delivery mechanism. An SMS integration would
/// be a second provider surface and a per-message charge, and is not required for this to
/// work.
///
/// **Nothing here touches the call.** No carrier command, no media change, no billing
/// row — an upgrade that fails leaves two people on the telephone exactly as they were,
/// which is what D9 requires.
pub async fn video_invite(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, call_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let cfg = cfg(&state)?;
    let role = require_role(pool, org_id, user.user_id, MEMBER).await?;
    let is_admin = matches!(role.as_str(), "admin" | "owner");

    if !cfg.video_enabled {
        // Off is off: 404, the same answer the whole feature gives when it is disabled,
        // rather than a refusal that confirms the call exists.
        return Err(not_found("video is not enabled"));
    }

    // Tenancy in the WHERE clause, and the room only while the call is live: inviting
    // someone into a room whose call is over puts them alone in an empty conversation.
    let room: Option<Option<String>> = sqlx::query_scalar(
        "SELECT CASE WHEN c.status NOT IN ('completed', 'failed') THEN s.room END
         FROM voip_calls c
         JOIN call_sessions s ON s.id = c.session_id
         WHERE c.id = $1 AND c.org_id = $2 AND ($3 OR c.user_id = $4)",
    )
    .bind(call_id)
    .bind(org_id)
    .bind(is_admin)
    .bind(user.user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    let Some(Some(room)) = room else {
        // One 404 for "no such call", "not yours" and "already over". A different answer
        // for each would tell an unauthorised caller which of the three it was.
        return Err(not_found("call not found"));
    };

    let (ticket, expires) =
        crate::voip::video::issue(&cfg.video_invite_key, call_id, &room, chrono::Utc::now());
    let api_base = crate::voip::video::api_base_from_ws(&cfg.media_ws_base);
    let url = crate::voip::video::invite_url(&api_base, &ticket);

    // Audited: someone was invited into a conversation, and who offered is a fact worth
    // keeping. The URL is NOT recorded — it is a live capability, and an audit log is read
    // by more people than the call was.
    crate::business::audit::log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.video_invite",
        "voip_call",
        call_id,
        json!({ "expires_at": expires }),
    );

    Ok(Json(json!({ "url": url, "expires_at": expires })).into_response())
}

/// `GET /api/voip/video/{ticket}` — redeem an invitation and go to the room.
///
/// A redirect rather than a JSON body, because the person opening it is a human with a
/// link, not a client with a parser.
pub async fn redeem_video_invite(
    State(state): State<AppState>,
    Path(ticket): Path<String>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    let cfg = cfg(&state)?;

    let invite = crate::voip::video::verify(
        &cfg.video_invite_key,
        &ticket,
        chrono::Utc::now().timestamp(),
    )
    .map_err(|e| {
        tracing::warn!(reason = e.code(), "video invite refused");
        not_found("this invitation is no longer valid")
    })?;

    // The signature proves the room was ours to give. Whether it is still worth giving is
    // a separate question, and only the database can answer it.
    let live: Option<bool> = sqlx::query_scalar(
        "SELECT status NOT IN ('completed', 'failed') FROM voip_calls WHERE id = $1",
    )
    .bind(invite.call_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    if live != Some(true) {
        return Err(not_found("this invitation is no longer valid"));
    }

    let to = crate::voip::video::join_url(&state.config.app_base_url, &invite.room);
    Ok((StatusCode::SEE_OTHER, [(axum::http::header::LOCATION, to)]).into_response())
}

/// Serve one phone leg's media socket.
///
/// Everything that authorises this connection is in the ticket, which is why the handler
/// can be this short: redeem it, claim the leg it names, and hand the socket to the bridge.
/// A ticket that is forged, expired, or already spent gets a 404 rather than a 401 — the
/// endpoint should not confirm to an unauthenticated caller that a call exists at all.
pub async fn media_socket(
    State(state): State<AppState>,
    Path(ticket): Path<String>,
    ws: axum::extract::WebSocketUpgrade,
) -> Response {
    let Some(cfg) = state.config.voip.as_ref() else {
        return not_found("voip is not configured");
    };

    let redeemed = state.voip_tickets.redeem(
        &cfg.media_ticket_key,
        &ticket,
        chrono::Utc::now().timestamp(),
    );
    let Ok(t) = redeemed else {
        crate::metrics::record_voip_webhook_rejected();
        tracing::warn!("media socket presented an unusable ticket");
        return not_found("no such media session");
    };

    let Some(leg) = state.voip_calls.take(t.call_id) else {
        // Redeemed but unclaimable: the call failed between the answer and the connection,
        // or a socket already has it. Either way there is nothing to bridge.
        tracing::warn!(call_id = %t.call_id, "media socket for a call with no parked leg");
        return not_found("no such media session");
    };

    // The ticket names a room and a peer as well as a call, and `token.rs` documents that
    // binding as a security property. Checking it is what makes the claim true rather than
    // aspirational: today one call has one leg, but modes 2 and 3 in the spec put two legs
    // on one call, and a ticket minted for one of them must not be able to claim the other.
    if t.room != leg.room || t.peer_id != leg.peer_id {
        tracing::error!(
            call_id = %t.call_id,
            "media ticket does not match the parked leg it claimed"
        );
        crate::voip::session::reclaim(&state, t.call_id);
        return not_found("no such media session");
    }

    ws.on_upgrade(move |socket| async move {
        let call_id = leg.call_id;
        if let Err(e) = crate::voip::session::run_leg(
            &state,
            leg,
            crate::telephony::MediaCodec::L16,
            crate::voip::session::TextSocket(socket),
        )
        .await
        {
            tracing::warn!(%call_id, error = ?e, "phone media bridge ended with an error");
        }
    })
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}
