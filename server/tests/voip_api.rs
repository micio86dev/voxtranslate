//! Integration tests for the VoIP HTTP surface (spec 0111, R1/R24/R28).
//!
//! What these pin, and why each one is a security property rather than a nicety:
//!
//! - The feature switch is a **route registration**, so "off" means 404 and not "a handler
//!   that has to remember to check a flag".
//! - Tenancy: a member of org A cannot read, hang up or reconfigure anything belonging to
//!   org B. Asserted per route, because tenancy leaks route by route.
//! - Role: reading settings is a member action, changing them is an admin one.
//! - The webhook endpoint is unauthenticated in the session sense and authenticated
//!   cryptographically — an unsigned body must change nothing.
//!
//! DB-gated; the database needs **pgvector**. Run:
//! `DATABASE_URL=postgres://…/voxtest cargo test --test voip_api`.

use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use reqwest::{Client, StatusCode};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;
use voxtranslate_server::auth::{issue_jwt, upsert_google_user, FakeVerifier, GoogleIdentity};
use voxtranslate_server::billing::{usd, BillingService};
use voxtranslate_server::config::{Config, VoipConfig};
use voxtranslate_server::telephony::mock::{MockCommand, MockTelephonyProvider, MockWebhookBody};
use voxtranslate_server::telephony::{LegId, MediaTrack, PlayRequest, ProviderError};
use voxtranslate_server::{app, db, AppState};

const SECRET: &str = "voip-api-secret";

struct Server {
    addr: SocketAddr,
    pool: db::Pool,
    /// The same state the server runs on, so a test can drive a sweep directly instead of
    /// waiting for the background ticker.
    state: AppState,
    /// The same provider the server is using, so a test can sign a webhook the way the
    /// carrier would and then ask the provider what it was actually told to do.
    provider: Option<Arc<MockTelephonyProvider>>,
}

/// Stand up the API with VoIP enabled and the **mock** provider — the whole flow, no telco.
async fn setup_with_voip(voip: Option<VoipConfig>) -> Option<Server> {
    let url = voxtranslate_server::db::test_database_url()?;
    let pool = db::connect(&url).await.ok()?;
    db::migrate(&pool).await.ok()?;

    // The global concurrency cap counts EVERY live call in the database, so rows left
    // behind by earlier runs would make unrelated tests fail with `concurrency_limit`.
    // Production has the stall reaper for this (webhook::fail_stalled_calls); a shared
    // test database needs the same tidy-up done up front.
    sqlx::query(
        "UPDATE voip_calls SET status = 'failed',
             failure_reason = COALESCE(failure_reason, 'provider_unavailable'),
             ended_at = COALESCE(ended_at, now())
         WHERE status IN ('created','dialing','ringing','answered','bridged','ending')
           AND started_at < now() - interval '1 minute'",
    )
    .execute(&pool)
    .await
    .ok();

    let mut config = Config::test_with_billing(&url, SECRET, 0.0);
    let min_join = usd(config.billing.as_ref().unwrap().pricing.min_balance_to_join);
    let enabled = voip.is_some();
    config.voip = voip;

    let mut state = AppState::new(config);
    state.billing = Some(BillingService::new(pool.clone(), min_join));
    state.pool = Some(pool.clone());
    state.verifier = Arc::new(FakeVerifier);
    // Wired like a real deployment (matches `ai_features.rs`'s setup) so this suite can
    // also exercise the session-scoped read endpoints (`/api/sessions/{id}/report` and
    // `/sentiment`) a phone call's org can reach — see the "org access to a phone call's
    // AI output" tests below.
    state.transcripts = Some(voxtranslate_server::transcripts::TranscriptService::new(
        pool.clone(),
    ));
    // `AppState::new` builds the provider from config; the test config path does not go
    // through `from_env`, so wire it here to match what a real deployment gets.
    let provider = enabled.then(|| Arc::new(MockTelephonyProvider::default()));
    if let Some(p) = provider.clone() {
        state.telephony = Some(p);
    }

    // Cloned before `app()` consumes it, so a test can reach the same room map and config
    // the running server uses.
    let state_for_tests = state.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app(state)).await;
    });
    Some(Server {
        addr,
        pool,
        state: state_for_tests,
        provider,
    })
}

async fn setup() -> Option<Server> {
    setup_with_voip(Some(VoipConfig::test_default())).await
}

/// Same as [`setup`], with the Enhanced (Cartesia) tier also registered — the only
/// **client-direct** engine (its provider runs in the caller's browser). Kept as its
/// own function rather than threading a config-mutation flag through `setup_with_voip`:
/// this is the only suite in this file that needs a second engine on the registry, to
/// prove a phone leg — which has no browser — can never be handed one.
async fn setup_with_cartesia() -> Option<Server> {
    let url = voxtranslate_server::db::test_database_url()?;
    let pool = db::connect(&url).await.ok()?;
    db::migrate(&pool).await.ok()?;

    sqlx::query(
        "UPDATE voip_calls SET status = 'failed',
             failure_reason = COALESCE(failure_reason, 'provider_unavailable'),
             ended_at = COALESCE(ended_at, now())
         WHERE status IN ('created','dialing','ringing','answered','bridged','ending')
           AND started_at < now() - interval '1 minute'",
    )
    .execute(&pool)
    .await
    .ok();

    let mut config = Config::test_with_billing(&url, SECRET, 0.0);
    let min_join = usd(config.billing.as_ref().unwrap().pricing.min_balance_to_join);
    config.voip = Some(VoipConfig::test_default());
    // Never actually dialled: `api_base` only matters for the two Enhanced-only HTTP
    // endpoints (`cartesia_enhanced_api.rs`), which this suite does not exercise.
    config.cartesia = Some(voxtranslate_server::config::CartesiaConfig {
        api_key: "sk_test_unused".into(),
        stt_model: "ink-whisper".into(),
        stt_model_by_lang: Default::default(),
        tts_model: "sonic-3.5".into(),
        cost_per_minute: 0.02,
        markup: 0.85,
        voice_cloning_enabled: false,
        default_voice_id: None,
        api_base: "http://127.0.0.1:1".into(),
        stt_endpoint: "wss://cartesia.test/stt".into(),
        tts_endpoint: "wss://cartesia.test/tts".into(),
        version: "2025-04-16".into(),
    });

    let mut state = AppState::new(config);
    state.billing = Some(BillingService::new(pool.clone(), min_join));
    state.pool = Some(pool.clone());
    state.verifier = Arc::new(FakeVerifier);
    let provider = Arc::new(MockTelephonyProvider::default());
    state.telephony = Some(provider.clone());

    let state_for_tests = state.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
    let addr = listener.local_addr().ok()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app(state)).await;
    });
    Some(Server {
        addr,
        pool,
        state: state_for_tests,
        provider: Some(provider),
    })
}

fn base(srv: &Server) -> String {
    format!("http://{}", srv.addr)
}

async fn user(srv: &Server) -> (Uuid, String) {
    let identity = GoogleIdentity {
        google_id: format!("g-{}", Uuid::new_v4()),
        email: format!("{}@x.com", Uuid::new_v4()),
        name: "Caller".into(),
        avatar_url: None,
    };
    let (u, _) = upsert_google_user(
        &srv.pool,
        &identity,
        rust_decimal::Decimal::ZERO,
        None,
        None,
    )
    .await
    .unwrap();
    let jwt = issue_jwt(SECRET, &u.id, &u.email, &u.name, 168).unwrap();
    (u.id, jwt)
}

async fn make_org(srv: &Server, owner: Uuid, role: &str) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (name, slug, owner_id, credits_balance,
                                    subscription_status, current_period_end)
         VALUES ('VoIP Co', $1, $2, 5000, 'active', now() + interval '30 days')
         RETURNING id",
    )
    .bind(format!("voip-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO organization_members (org_id, user_id, role) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(owner)
        .bind(role)
        .execute(&srv.pool)
        .await
        .unwrap();
    id
}

/// An organization whose subscription has lapsed. Everything else matches [`make_org`],
/// including a healthy credit balance — the refusal must come from the subscription, not
/// from an empty wallet, or the test would prove the wrong thing.
async fn make_org_without_subscription(srv: &Server, owner: Uuid) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO organizations (name, slug, owner_id, credits_balance,
                                    subscription_status, current_period_end)
         VALUES ('Lapsed Co', $1, $2, 5000, 'canceled', now() - interval '1 day')
         RETURNING id",
    )
    .bind(format!("voip-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO organization_members (org_id, user_id, role) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(owner)
        .bind("owner")
        .execute(&srv.pool)
        .await
        .unwrap();
    id
}

async fn add_member(srv: &Server, org: Uuid, user_id: Uuid, role: &str) {
    sqlx::query("INSERT INTO organization_members (org_id, user_id, role) VALUES ($1, $2, $3)")
        .bind(org)
        .bind(user_id)
        .bind(role)
        .execute(&srv.pool)
        .await
        .unwrap();
}

async fn make_call(srv: &Server, org: Uuid, owner: Uuid) -> Uuid {
    let session = Uuid::new_v4();
    sqlx::query("INSERT INTO call_sessions (id, room, org_id, kind) VALUES ($1, $2, $3, 'phone')")
        .bind(session)
        .bind(format!("ph-{}", Uuid::new_v4().simple()))
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "INSERT INTO voip_calls
            (session_id, org_id, user_id, provider, direction, recipient_e164,
             recipient_pseudonym, recipient_country, source_language, target_language,
             engine_id, status)
         VALUES ($1, $2, $3, 'mock', 'outbound', '+8613800138000', 'pseudo', 'CN', 'it',
                 'zh', 'standard', 'completed')
         RETURNING id",
    )
    .bind(session)
    .bind(org)
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap()
}

fn client() -> Client {
    Client::new()
}

macro_rules! srv {
    () => {
        match setup().await {
            Some(s) => s,
            None => {
                eprintln!("skipping — no DATABASE_URL");
                return;
            }
        }
    };
}

// ---- the feature switch ---------------------------------------------------

#[tokio::test]
async fn with_voip_disabled_the_routes_do_not_exist() {
    // Not "a handler that returns 503": the routes are absent. That is what makes
    // VOIP_ENABLED=false a real kill switch rather than a flag somebody can forget.
    let Some(srv) = setup_with_voip(None).await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    for (method, path) in [
        (
            "POST",
            format!("/api/business/organizations/{org}/voip/quote"),
        ),
        (
            "GET",
            format!("/api/business/organizations/{org}/voip/calls"),
        ),
        (
            "GET",
            format!("/api/business/organizations/{org}/voip/settings"),
        ),
        ("POST", "/api/voip/webhooks/mock".to_string()),
    ] {
        let url = format!("{}{}", base(&srv), path);
        let req = match method {
            "POST" => client().post(&url).json(&json!({})),
            _ => client().get(&url),
        };
        let res = req.bearer_auth(&jwt).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
}

// ---- tenancy (R28) --------------------------------------------------------

#[tokio::test]
async fn a_non_member_cannot_touch_an_orgs_voip_at_all() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    let (_outsider, outsider_jwt) = user(&srv).await;

    let b = base(&srv);
    let cases: Vec<(&str, String)> = vec![
        (
            "GET",
            format!("{b}/api/business/organizations/{org}/voip/calls"),
        ),
        (
            "GET",
            format!("{b}/api/business/organizations/{org}/voip/calls/{call}"),
        ),
        (
            "GET",
            format!("{b}/api/business/organizations/{org}/voip/settings"),
        ),
        (
            "POST",
            format!("{b}/api/business/organizations/{org}/voip/quote"),
        ),
        (
            "POST",
            format!("{b}/api/business/organizations/{org}/voip/calls/{call}/hangup"),
        ),
    ];
    for (method, url) in cases {
        let req = match method {
            "POST" => client()
                .post(&url)
                .json(&json!({"destination": "+393201234567"})),
            _ => client().get(&url),
        };
        let res = req.bearer_auth(&outsider_jwt).send().await.unwrap();
        assert!(
            res.status() == StatusCode::FORBIDDEN || res.status() == StatusCode::NOT_FOUND,
            "{method} {url} leaked to a non-member with {}",
            res.status()
        );
    }
}

#[tokio::test]
async fn a_call_belonging_to_another_org_is_not_found_not_forbidden() {
    // 404, not 403: a 403 would confirm the call id exists, which is itself a leak across
    // the tenancy boundary.
    let srv = srv!();
    let (owner_a, jwt_a) = user(&srv).await;
    let org_a = make_org(&srv, owner_a, "owner").await;

    let (owner_b, _) = user(&srv).await;
    let org_b = make_org(&srv, owner_b, "owner").await;
    let call_b = make_call(&srv, org_b, owner_b).await;

    // A's own org, B's call id.
    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org_a}/voip/calls/{call_b}",
            base(&srv)
        ))
        .bearer_auth(&jwt_a)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_plain_member_sees_only_the_calls_they_placed() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let owners_call = make_call(&srv, org, owner).await;

    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;
    let members_call = make_call(&srv, org, member).await;

    let res: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let ids: Vec<String> = res["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&members_call.to_string()));
    assert!(
        !ids.contains(&owners_call.to_string()),
        "a plain member must not see a colleague's calls"
    );

    // …and cannot open one by id either.
    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{owners_call}",
            base(&srv)
        ))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_history_list_never_carries_the_full_number() {
    // A call history is the most-exported view in the product. The full number lives on
    // the detail endpoint only.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    make_call(&srv, org, owner).await;

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let raw = body.to_string();
    assert!(
        !raw.contains("8613800138000"),
        "the list payload leaked the full number: {raw}"
    );
    assert!(raw.contains("••••"), "…and it should carry the masked form");
}

#[tokio::test]
async fn the_detail_endpoint_never_carries_our_cost_or_our_margin() {
    // Spec 0112 R6. `engine/metadata.rs` proves the same property for the engine
    // catalogue with `engine_info_never_leaks_cost_or_markup`; this is its mirror for
    // the call record. What the customer agreed to (`quoted_price_per_min`) and what they
    // paid (`credits_consumed`) are theirs. What the leg cost us, and the margin we made
    // on it, are not — and a member of any role could read both.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;

    // Rate the call, so the numbers are present in the row and their absence from the
    // response cannot be mistaken for "there was nothing to leak".
    sqlx::query(
        "UPDATE voip_calls
            SET actual_provider_cost_usd = 0.0340, gross_margin = 0.274,
                quoted_price_per_min = 0.0468, credits_consumed = 5
          WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let raw = body.to_string();
    assert!(
        !raw.contains("gross_margin"),
        "the detail payload leaked our margin: {raw}"
    );
    assert!(
        !raw.contains("actual_provider_cost"),
        "the detail payload leaked our provider cost: {raw}"
    );
    assert!(
        !raw.contains("0.274"),
        "the margin value leaked under another name: {raw}"
    );
    // What the customer is entitled to is still there.
    assert_eq!(body["credits_consumed"], serde_json::json!(5));
    assert!(raw.contains("quoted_price_per_min"));
    // A rated call reports its reconciliation as settled, without the number.
    assert_eq!(body["cost_status"], serde_json::json!("final"));
}

#[tokio::test]
async fn an_unrated_call_says_pending_rather_than_zero() {
    // Spec 0112 R6. Telnyx rates calls asynchronously (docs/voip-telnyx-setup.md §7), so
    // `actual_provider_cost_usd` is NULL for a while. Reporting that as 0 would read as
    // "this call was free", which is a very different claim from "we do not know yet".
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(body["cost_status"], serde_json::json!("pending"));
}

// ---- recording exposure (fixed 1.58.5) ------------------------------------
//
// Telnyx recordings were stored (webhook.rs's RecordingSaved handler) but never
// surfaced: the detail row didn't say a recording existed, and even if it had, the
// URL the webhook stashed is a presigned Telnyx link that expires in ~10 minutes
// (docs/voip-telnyx-setup.md §recording) — handing that stale URL back later would
// just 403 in the browser. `recording_available` tells the dashboard whether to show
// a "play recording" control at all; the dedicated `/recording` route mints a FRESH
// short-lived URL on demand, the moment someone actually asks to play it.

#[tokio::test]
async fn recording_available_reflects_a_saved_recording_with_a_provider_handle() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;

    let detail_url = format!(
        "{}/api/business/organizations/{org}/voip/calls/{call}",
        base(&srv)
    );
    let body: Value = client()
        .get(&detail_url)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body["recording_available"],
        serde_json::json!(false),
        "no recording was ever saved for this call"
    );

    sqlx::query(
        "UPDATE voip_calls SET recording_status = 'saved', provider_recording_id = 'rec_123'
         WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let body: Value = client()
        .get(&detail_url)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["recording_available"], serde_json::json!(true));
}

#[tokio::test]
async fn recording_available_is_false_once_retention_purges_the_handle() {
    // Mirrors what `sweep_voip_recordings_once` (business/retention.rs) does on
    // purge: `recording_status = 'deleted'`, `provider_recording_id = NULL`. This
    // must read as unavailable again — a dangling "yes" the dashboard can never
    // actually fetch would be worse than never having offered it.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET recording_status = 'deleted', provider_recording_id = NULL
         WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["recording_available"], serde_json::json!(false));
}

#[tokio::test]
async fn the_recording_route_hands_back_a_fresh_short_lived_url() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET recording_status = 'saved', provider_recording_id = 'rec_abc'
         WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}/recording",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();
    let url = body["url"].as_str().expect("url");
    assert!(
        url.contains("rec_abc"),
        "the mock's url should be keyed off the recording id: {url}"
    );
    let expires_at: DateTime<Utc> = body["expires_at"]
        .as_str()
        .expect("expires_at")
        .parse()
        .expect("expires_at must be RFC3339");
    assert!(
        expires_at > Utc::now(),
        "a short-lived url must not be already expired"
    );
}

#[tokio::test]
async fn an_admin_can_delete_a_recording_and_it_is_gone_at_the_provider_and_on_the_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET recording_status = 'saved', provider_recording_id = 'rec_del'
         WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let url = format!(
        "{}/api/business/organizations/{org}/voip/calls/{call}/recording",
        base(&srv)
    );
    let res = client()
        .delete(&url)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(srv.provider.clone().unwrap().recording_deleted("rec_del"));

    let (st, handle): (String, Option<String>) = sqlx::query_as(
        "SELECT recording_status, provider_recording_id FROM voip_calls WHERE id = $1",
    )
    .bind(call)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(st, "deleted");
    assert_eq!(handle, None);

    // Gone is gone: a second delete and a playback both say there is nothing.
    let again = client()
        .delete(&url)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
    let play = client().get(&url).bearer_auth(&jwt).send().await.unwrap();
    assert_eq!(play.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_a_recording_is_refused_across_orgs_and_for_plain_members() {
    let srv = srv!();
    let (owner, _jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET recording_status = 'saved', provider_recording_id = 'rec_keep'
         WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    // Another org's admin cannot reach it.
    let (other, other_jwt) = user(&srv).await;
    let other_org = make_org(&srv, other, "owner").await;
    let res = client()
        .delete(format!(
            "{}/api/business/organizations/{other_org}/voip/calls/{call}/recording",
            base(&srv)
        ))
        .bearer_auth(&other_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Someone with no role in the org gets nothing either.
    let res = client()
        .delete(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}/recording",
            base(&srv)
        ))
        .bearer_auth(&other_jwt)
        .send()
        .await
        .unwrap();
    assert!(res.status() == StatusCode::NOT_FOUND || res.status() == StatusCode::FORBIDDEN);

    assert!(!srv.provider.clone().unwrap().recording_deleted("rec_keep"));
    let st: String = sqlx::query_scalar("SELECT recording_status FROM voip_calls WHERE id = $1")
        .bind(call)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(st, "saved");
}

#[tokio::test]
async fn the_recording_route_refuses_with_a_stable_code_when_nothing_is_saved() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await; // recording_status defaults to 'none'

    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}/recording",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], serde_json::json!("recording_unavailable"));
}

#[tokio::test]
async fn the_recording_route_is_tenant_scoped_like_call_detail() {
    // Same convention the detail route pins (`a_call_belonging_to_another_org_is_not_found_not_forbidden`):
    // a call id from another org is 404, never 403 — a 403 would itself confirm the id exists.
    let srv = srv!();
    let (owner_a, jwt_a) = user(&srv).await;
    let org_a = make_org(&srv, owner_a, "owner").await;
    let (owner_b, _) = user(&srv).await;
    let org_b = make_org(&srv, owner_b, "owner").await;
    let call_b = make_call(&srv, org_b, owner_b).await;

    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org_a}/voip/calls/{call_b}/recording",
            base(&srv)
        ))
        .bearer_auth(&jwt_a)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    // Distinguished from "recording_unavailable": the caller can't see this call
    // exists at all, so the body is the detail route's plain "call not found", not
    // the recording-specific JSON refusal code.
    let text = res.text().await.unwrap();
    assert!(!text.contains("recording_unavailable"));
}

#[tokio::test]
async fn a_released_number_is_not_listed_unless_asked_for() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let live = format!("+34{}", rand_suffix());
    let gone = format!("+34{}", rand_suffix());
    for (e164, status) in [(live.as_str(), "active"), (gone.as_str(), "released")] {
        sqlx::query(
            "INSERT INTO voip_numbers (org_id, provider, e164, country, label, status)
             VALUES ($1, 'mock', $2, 'ES', 'n', $3)",
        )
        .bind(org)
        .bind(e164)
        .bind(status)
        .execute(&srv.pool)
        .await
        .unwrap();
    }
    let list = |extra: &'static str| {
        let url = format!(
            "{}/api/business/organizations/{org}/voip/numbers{extra}",
            base(&srv)
        );
        let jwt = jwt.clone();
        async move {
            let body: Value = client()
                .get(url)
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            body["numbers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n["e164"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    let default = list("").await;
    assert!(
        default.contains(&live) && !default.contains(&gone),
        "{default:?}"
    );
    let all = list("?include_released=true").await;
    assert!(all.contains(&live) && all.contains(&gone), "{all:?}");
}

#[tokio::test]
async fn the_call_detail_names_the_project_the_call_belongs_to() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    let project: Uuid = sqlx::query_scalar(
        "INSERT INTO projects (org_id, name, created_by) VALUES ($1, 'SiS', $2) RETURNING id",
    )
    .bind(org)
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE voip_calls SET project_id = $1 WHERE id = $2")
        .bind(project)
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["project_name"], json!("SiS"), "{body}");
}

#[tokio::test]
async fn analytics_count_the_calls_and_spend_is_net_of_the_hold_refund() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let _a = make_call(&srv, org, owner).await;
    let _b = make_call(&srv, org, owner).await;
    // A 100-credit hold, 60 of which went back when the call ended short.
    for (kind, amount) in [("voip_hold", -100i32), ("voip_hold_release", 60)] {
        sqlx::query(
            "INSERT INTO organization_credits_transactions (org_id, type, amount)
             VALUES ($1, $2, $3)",
        )
        .bind(org)
        .bind(kind)
        .bind(amount)
        .execute(&srv.pool)
        .await
        .unwrap();
    }
    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/analytics?days=30",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["totals"]["calls"], json!(2), "{body}");
    assert_eq!(body["totals"]["outbound"], json!(2), "{body}");
    assert_eq!(body["telephony_credits_spent"], json!(40), "{body}");
}

#[tokio::test]
async fn the_numbers_list_is_scoped_to_the_org_and_carries_its_verification_state() {
    // Spec 0112 R3. The dialer's caller-id select shipped with a single hardcoded
    // "default" option because nothing served the org's own numbers. This lists the
    // inventory — every row, with the state that decides whether it may be presented —
    // and leaves the "which of these are usable" filter to the client, where it is a pure
    // function with a test. `resolve_caller_id` remains the authority.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let (other_owner, _) = user(&srv).await;
    let other_org = make_org(&srv, other_owner, "owner").await;

    // `voip_numbers.e164` is UNIQUE across the install and nothing sweeps this table, so
    // hardcoded fixtures pass once and then fail for ever on a shared test database.
    // Same reason `enable_dialing` uses a suffix; the country prefix still carries meaning.
    let milan = format!("+39{}", rand_suffix());
    let spain = format!("+34{}", rand_suffix());
    let fax = format!("+39{}", rand_suffix());
    let theirs = format!("+49{}", rand_suffix());

    for (e164, label, verified, outbound, target) in [
        (milan.as_str(), "Milan Office", "verified", true, org),
        (spain.as_str(), "Sales Spain", "pending", true, org),
        (fax.as_str(), "Fax", "verified", false, org),
        (theirs.as_str(), "Someone Else", "verified", true, other_org),
    ] {
        sqlx::query(
            "INSERT INTO voip_numbers (org_id, provider, e164, country, label,
                                       outbound_enabled, verification_status)
             VALUES ($1, 'mock', $2, 'IT', $3, $4, $5)",
        )
        .bind(target)
        .bind(e164)
        .bind(label)
        .bind(outbound)
        .bind(verified)
        .execute(&srv.pool)
        .await
        .unwrap();
    }

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let numbers = body["numbers"].as_array().unwrap();
    assert_eq!(
        numbers.len(),
        3,
        "expected this org's three numbers: {body}"
    );

    let raw = body.to_string();
    assert!(
        !raw.contains(theirs.trim_start_matches('+')),
        "another org's number crossed the tenancy boundary: {raw}"
    );

    let row = numbers
        .iter()
        .find(|n| n["e164"] == milan.as_str())
        .expect("Milan Office missing");
    assert_eq!(row["label"], "Milan Office");
    assert_eq!(row["verification_status"], "verified");
    assert_eq!(row["outbound_enabled"], serde_json::json!(true));

    // The unusable ones are present with the state that says so, rather than hidden —
    // an admin has to be able to see that "Sales Spain" is still pending.
    let row = numbers
        .iter()
        .find(|n| n["e164"] == spain.as_str())
        .expect("Sales Spain missing");
    assert_eq!(row["verification_status"], "pending");
    // And the one that is verified but not outbound-enabled is listed too; deciding which
    // may be PRESENTED is `resolve_caller_id`'s job, not this endpoint's.
    assert!(numbers.iter().any(|n| n["e164"] == fax.as_str()));
}

#[tokio::test]
async fn a_non_member_cannot_list_an_orgs_numbers() {
    // A company's phone numbers are its own. Tenancy is asserted per route because it
    // leaks per route.
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (_outsider, outsider_jwt) = user(&srv).await;

    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&outsider_jwt)
        .send()
        .await
        .unwrap();

    assert!(
        res.status() == StatusCode::FORBIDDEN || res.status() == StatusCode::NOT_FOUND,
        "an outsider got {} from the numbers list",
        res.status()
    );
}

// ---- roles ----------------------------------------------------------------

#[tokio::test]
async fn reading_settings_is_a_member_action_and_changing_them_is_an_admin_one() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;

    let url = format!(
        "{}/api/business/organizations/{org}/voip/settings",
        base(&srv)
    );

    let res = client()
        .get(&url)
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = client()
        .put(&url)
        .bearer_auth(&member_jwt)
        .json(&json!({ "enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn calls_stuck_in_an_unresolved_state_are_counted_and_healthy_ones_are_not() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let before = voxtranslate_server::voip::webhook::report_stuck_states_in(&srv.pool, Some(org))
        .await
        .unwrap();

    let stuck = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET status = 'completed', transcription_status = 'live',
                ended_at = now() - interval '4 hours', provider_cost_status = NULL
          WHERE id = $1",
    )
    .bind(stuck)
    .execute(&srv.pool)
    .await
    .unwrap();
    let fine = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET status = 'completed', transcription_status = 'ready',
                ended_at = now() - interval '2 hours', provider_cost_status = 'matched'
          WHERE id = $1",
    )
    .bind(fine)
    .execute(&srv.pool)
    .await
    .unwrap();

    let after = voxtranslate_server::voip::webhook::report_stuck_states_in(&srv.pool, Some(org))
        .await
        .unwrap();
    assert_eq!(after.transcript, before.transcript + 1);
    assert_eq!(
        after.provider_cost_missing,
        before.provider_cost_missing + 1
    );
}

#[tokio::test]
async fn summary_and_sentiment_are_two_choices_and_the_old_switch_still_means_both() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let url = format!(
        "{}/api/business/organizations/{org}/voip/settings",
        base(&srv)
    );
    let put = |body: Value| {
        let (url, jwt) = (url.clone(), jwt.clone());
        async move {
            let res = client()
                .put(&url)
                .bearer_auth(&jwt)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let got: Value = client()
                .get(&url)
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            got
        }
    };

    // Summary alone: sentiment stays off, and the combined flag follows the OR.
    let got = put(json!({"enabled": true, "transcription_enabled": true,
                         "ai_summary_enabled": true, "ai_sentiment_enabled": false}))
    .await;
    assert_eq!(got["ai_summary_enabled"], json!(true), "{got}");
    assert_eq!(got["ai_sentiment_enabled"], json!(false), "{got}");
    assert_eq!(got["ai_analysis_enabled"], json!(true), "{got}");

    // A client that only knows the old switch still gets both halves.
    let got = put(json!({"enabled": true, "transcription_enabled": true,
                         "ai_analysis_enabled": true}))
    .await;
    assert_eq!(got["ai_summary_enabled"], json!(true), "{got}");
    assert_eq!(got["ai_sentiment_enabled"], json!(true), "{got}");

    // Both off is off.
    let got = put(json!({"enabled": true, "ai_summary_enabled": false,
                         "ai_sentiment_enabled": false}))
    .await;
    assert_eq!(got["ai_analysis_enabled"], json!(false), "{got}");
}

#[tokio::test]
async fn an_org_with_no_settings_row_reads_as_ready_to_dial() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // A customer who is already paying should not have to find a settings row before the
    // feature answers. What guards the spend is the subscription check, not this flag.
    assert_eq!(body["enabled"], json!(true));
    // Capture, however, is still off, and consent still conservative: a default may refuse
    // a call, but it must never mean "record whoever picks up".
    assert_eq!(body["recording_enabled"], json!(false));
    assert_eq!(body["transcription_enabled"], json!(false));
    assert_eq!(body["consent_policy"], json!("press_key"));
}

#[tokio::test]
async fn consent_cannot_be_disabled_while_capture_is_enabled() {
    // Refused at the boundary rather than silently corrected on every call. An admin who
    // saved this combination should be told, not overridden.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let res = client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "enabled": true,
            "consent_policy": "disabled",
            "recording_enabled": true,
            "transcription_enabled": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn settings_round_trip_and_normalise_country_codes() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let url = format!(
        "{}/api/business/organizations/{org}/voip/settings",
        base(&srv)
    );

    let body: Value = client()
        .put(&url)
        .bearer_auth(&jwt)
        .json(&json!({
            "enabled": true,
            "home_country": "it",
            "allowed_countries": ["de", "FR"],
            "blocked_countries": ["ru"],
            "consent_policy": "notice_only",
            "transcription_enabled": true,
            "max_call_minutes": 15,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(body["enabled"], json!(true));
    assert_eq!(body["home_country"], json!("IT"));
    assert_eq!(body["allowed_countries"], json!(["DE", "FR"]));
    assert_eq!(body["blocked_countries"], json!(["RU"]));
    assert_eq!(body["consent_policy"], json!("notice_only"));
    assert_eq!(body["max_call_minutes"], json!(15));

    // A country code that is not ISO alpha-2 is refused rather than stored and later
    // silently never matching anything.
    let res = client()
        .put(&url)
        .bearer_auth(&jwt)
        .json(&json!({ "enabled": true, "allowed_countries": ["Germany"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

// ---- dialing gate ---------------------------------------------------------

#[tokio::test]
async fn a_subscribed_org_can_quote_without_anyone_writing_a_settings_row() {
    // The whole point of the default: a paying customer's first call is not gated behind
    // an administrative act nobody told them about.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/quote",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "destination": "+393201234567" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_org_without_a_live_subscription_still_cannot_dial() {
    // This is now the ONLY thing standing between an arbitrary organization and real
    // Telnyx spend. It used to have `enabled = false` in front of it as a second belt;
    // that belt is gone on purpose, so this gate has to be proven rather than assumed.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org_without_subscription(&srv, owner).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/quote",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "destination": "+393201234567" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::PAYMENT_REQUIRED,
        "a lapsed subscription must refuse the call, with credits in the wallet or not"
    );
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("destination_not_allowed"));
    // The wire code is unchanged for the dialers, but an admin can now tell this was the
    // subscription and not the destination.
    assert_eq!(body["reason_detail"], json!("subscription_inactive"));
    assert!(
        body["balance_credits"].is_i64(),
        "a refusal must still carry the balance: {body}"
    );
}

#[tokio::test]
async fn a_number_that_is_not_e164_is_refused_before_anything_else() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    for (raw, code) in [
        ("not a number", "number_non_numeric"),
        ("+39320", "number_too_short"),
        ("", "number_empty"),
        ("+9991234567890", "number_unknown_country"),
    ] {
        let res = client()
            .post(format!(
                "{}/api/business/organizations/{org}/voip/quote",
                base(&srv)
            ))
            .bearer_auth(&jwt)
            .json(&json!({ "destination": raw }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{raw}");
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], json!(code), "{raw}");
    }
}

#[tokio::test]
async fn a_destination_with_no_rate_is_refused_rather_than_priced() {
    // R5, end to end. The destination is deliberately one no other test seeds a rate for —
    // the suite shares a database, and `enable_dialing` seeds prefix 39, so asking about
    // Italy here would pass for a reason that has nothing to do with this assertion.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "enabled": true, "home_country": "IT" }))
        .send()
        .await
        .unwrap();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/quote",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "destination": "+263771234567" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYMENT_REQUIRED);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("rate_unavailable"));
    assert_eq!(body["reason_detail"], json!("rate_missing"));
    assert!(
        body["balance_credits"].is_i64(),
        "credits must show even when the price is unavailable: {body}"
    );
}

#[tokio::test]
async fn diagnostics_explain_a_missing_price_and_never_place_a_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "enabled": true, "home_country": "IT" }))
        .send()
        .await
        .unwrap();

    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/diagnostics",
            base(&srv)
        ))
        .query(&[("to", "+263771234567")])
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["country"], json!("ZW"));
    assert_eq!(body["rate"]["outcome"], json!("NoRow"));
    assert!(body["balance_credits"].is_i64(), "{body}");
    assert!(
        body["permission"]["subscription_active"].is_boolean(),
        "{body}"
    );
    // The number itself is masked, as in `quote`.
    assert!(!body["destination"].as_str().unwrap().contains("771234567"));
}

#[tokio::test]
async fn diagnostics_show_the_price_the_dialer_would_quote_for_a_tier() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let url = format!(
        "{}/diagnostics",
        dial_url(&srv, org).trim_end_matches("/calls")
    );

    let d: Value = client()
        .get(&url)
        .query(&[("to", "+393201234567"), ("engine_id", "standard")])
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["engine"]["id"], "standard");
    assert_eq!(d["quote"]["ok"], true, "{d}");
    assert!(
        d["quote"]["price_per_minute"].is_string() || d["quote"]["price_per_minute"].is_number()
    );
    assert!(d["quote"]["reserve_credits"].as_i64().unwrap() > 0);
    assert_eq!(d["caller_id"]["ok"], true, "{d}");
    assert!(d["provider"]["id"].is_string());

    // …and it is the same price the dialer's quote endpoint gives.
    let quote_url = format!("{}/quote", dial_url(&srv, org).trim_end_matches("/calls"));
    let qt: Value = client()
        .post(&quote_url)
        .bearer_auth(&jwt)
        .json(&json!({"destination": "+393201234567", "engine_id": "standard"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        d["quote"]["price_per_minute"].to_string(),
        qt["price_per_minute"].to_string(),
        "diagnostics and the dialer must quote the same number"
    );

    // A `+` that lost its percent-encoding arrives as a space and still works.
    let d2: Value = client()
        .get(&url)
        .query(&[("to", " 393201234567")])
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d2["country"], "IT");

    // A tier that is not an engine is reported, not silently defaulted.
    let d3: Value = client()
        .get(&url)
        .query(&[("to", "+393201234567"), ("engine_id", "no-such-tier")])
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d3["engine"]["error"], "engine_not_available");
    assert!(d3["quote"].is_null());
}

#[tokio::test]
async fn diagnostics_are_hidden_from_non_members_and_plain_members() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let url = format!(
        "{}/diagnostics",
        dial_url(&srv, org).trim_end_matches("/calls")
    );

    let (_, stranger) = user(&srv).await;
    let res = client()
        .get(&url)
        .query(&[("to", "+393201234567")])
        .bearer_auth(&stranger)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;
    let res = client()
        .get(&url)
        .query(&[("to", "+393201234567")])
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert!(
        res.status() == StatusCode::FORBIDDEN || res.status() == StatusCode::NOT_FOUND,
        "a plain member must not read admin diagnostics, got {}",
        res.status()
    );
}

// ---- concurrency caps (R6) ------------------------------------------------

/// Turn the feature on for an org and give it a working rate deck, so a dial can actually
/// get past the policy gate.
async fn enable_dialing(srv: &Server, org: Uuid, jwt: &str, max_per_user: i64) {
    client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&json!({
            "enabled": true,
            "home_country": "IT",
            "max_concurrent_per_user": max_per_user,
            "max_concurrent_per_org": max_per_user,
            "transcription_enabled": false,
        }))
        .send()
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO voip_rates (provider, prefix, description, cost_per_minute, fetched_at)
         VALUES ('mock', '39', 'Italy', 0.010, now())
         ON CONFLICT (provider, prefix, origination) DO UPDATE SET fetched_at = now()",
    )
    .execute(&srv.pool)
    .await
    .unwrap();

    // A verified outbound number, so caller-id resolution succeeds. Without one the dial
    // is refused before the cap is ever consulted.
    sqlx::query(
        "INSERT INTO voip_numbers (org_id, provider, e164, country, outbound_enabled,
                                   is_default, verification_status)
         VALUES ($1, 'mock', $2, 'IT', TRUE, TRUE, 'verified')",
    )
    .bind(org)
    .bind(format!("+39021{:07}", rand_suffix()))
    .execute(&srv.pool)
    .await
    .unwrap();
}

fn rand_suffix() -> u32 {
    // Numbers are UNIQUE across the install; the suffix keeps parallel tests apart.
    (Uuid::new_v4().as_u128() % 9_000_000) as u32 + 1_000_000
}

#[tokio::test]
async fn concurrent_dials_cannot_exceed_the_cap() {
    // R6 says the caps are "enforced atomically". They were not: the count was read in one
    // unlocked statement and the row inserted in another, so two requests that both saw
    // one-below-the-limit both got through. Same shape as the credit race the reservation
    // module closes with FOR UPDATE, and it needed the same treatment.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 1).await;

    let body = json!({
        "destination": "+393201234567",
        "source_language": "en",
        "target_language": "it",
    });
    let url = format!("{}/api/business/organizations/{org}/voip/calls", base(&srv));

    // Fired together, deliberately: the race only exists in the window between the count
    // and the insert.
    let (a, b) = tokio::join!(
        client().post(&url).bearer_auth(&jwt).json(&body).send(),
        client().post(&url).bearer_auth(&jwt).json(&body).send(),
    );
    let statuses = [a.unwrap().status(), b.unwrap().status()];

    let created = statuses
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    assert_eq!(
        created, 1,
        "exactly one dial may pass a cap of 1, got {statuses:?}"
    );
    assert!(
        statuses.contains(&StatusCode::PAYMENT_REQUIRED),
        "the loser must be refused, got {statuses:?}"
    );

    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE org_id = $1
         AND status IN ('created','dialing','ringing','answered','bridged','ending')",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(
        live, 1,
        "the cap must hold in the database, not just in the reply"
    );
}

// ---------------------------------------------------------------------------
// One click, one call (attempt key)
// ---------------------------------------------------------------------------

fn dial_url(srv: &Server, org: Uuid) -> String {
    format!("{}/api/business/organizations/{org}/voip/calls", base(srv))
}

fn dial_body(key: &str) -> Value {
    json!({
        "destination": "+393201234567",
        "source_language": "en",
        "target_language": "it",
        "attempt_key": key,
    })
}

fn dials_made(srv: &Server) -> usize {
    srv.provider
        .as_ref()
        .expect("the mock provider")
        .commands()
        .iter()
        .filter(|c| matches!(c, MockCommand::Dial(_)))
        .count()
}

#[tokio::test]
async fn the_same_attempt_key_dials_once_holds_once_and_returns_the_same_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let key = format!("click-{}", Uuid::new_v4());
    let before_dials = dials_made(&srv);
    let before: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let first = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&dial_body(&key))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    let first: Value = first.json().await.unwrap();

    // The double click, the retry, the flaky network.
    let again = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&dial_body(&key))
        .send()
        .await
        .unwrap();
    assert!(again.status().is_success(), "a repeat must not be an error");
    let again: Value = again.json().await.unwrap();

    assert_eq!(
        again["call_id"], first["call_id"],
        "the same call, not a second one"
    );
    assert_eq!(again["room"], first["room"]);
    assert_eq!(again["reserved_credits"], first["reserved_credits"]);
    assert_eq!(
        dials_made(&srv) - before_dials,
        1,
        "the carrier is asked once"
    );

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE org_id = $1 AND attempt_key = $2",
    )
    .bind(org)
    .bind(&key)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);

    let after: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    let held = first["reserved_credits"].as_i64().unwrap() as i32;
    assert_eq!(after, before - held, "one hold, however many clicks");

    // …and the stored hold is the one the reply names, so the detail can show it.
    let stored: Option<i32> =
        sqlx::query_scalar("SELECT reserved_credits FROM voip_calls WHERE id = $1::uuid")
            .bind(first["call_id"].as_str().unwrap())
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(held));
}

#[tokio::test]
async fn two_simultaneous_requests_with_one_attempt_key_make_one_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let key = format!("click-{}", Uuid::new_v4());
    let url = dial_url(&srv, org);
    let body = dial_body(&key);
    let before_dials = dials_made(&srv);

    let (a, b) = tokio::join!(
        client().post(&url).bearer_auth(&jwt).json(&body).send(),
        client().post(&url).bearer_auth(&jwt).json(&body).send(),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(
        a.status().is_success() && b.status().is_success(),
        "{} {}",
        a.status(),
        b.status()
    );
    let (a, b): (Value, Value) = (a.json().await.unwrap(), b.json().await.unwrap());
    assert_eq!(a["call_id"], b["call_id"]);

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE org_id = $1 AND attempt_key = $2",
    )
    .bind(org)
    .bind(&key)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "the unique index, not luck, is what holds this");
    assert_eq!(dials_made(&srv) - before_dials, 1);
    let holds: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_credit_reservations WHERE call_id = $1::uuid",
    )
    .bind(a["call_id"].as_str().unwrap())
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(holds, 1);
}

#[tokio::test]
async fn the_call_detail_carries_what_was_quoted_held_and_presented() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let created: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&dial_body(&format!("click-{}", Uuid::new_v4())))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["call_id"].as_str().unwrap();

    let d: Value = client()
        .get(format!("{}/{id}", dial_url(&srv, org)))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["reserved_credits"], created["reserved_credits"]);
    assert_eq!(d["quote_snapshot"]["engine_id"], d["engine_id"]);
    assert!(d["quote_snapshot"]["price_per_minute"].is_string());
    assert!(d["quote_snapshot"]["rate"]["outcome"].is_string());
    assert!(
        d["caller_e164"].is_string(),
        "the presented number is shown"
    );
    assert!(d["provider_leg_ids"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));
    assert!(d["provider"].is_string(), "which carrier ran the call");
    // Fields that have no value yet are present and null, never absent.
    for k in [
        "hangup_cause",
        "sip_code",
        "answered_at",
        "provider_region",
        "billed_sec",
        "provider_cost_reason",
        "consent_method",
        "recording_reason",
        "transcription_reason",
        "ai_analysis_reason",
        "ai_analysis_error",
        "recording_error",
    ] {
        assert!(d.get(k).is_some(), "{k} must be in the payload");
    }
    // The dial body ticked nothing, so each capture explains itself instead of vanishing.
    assert_eq!(d["recording_reason"], "not_requested");
    assert_eq!(d["transcription_reason"], "not_requested");
    assert_eq!(d["ai_analysis_reason"], "not_requested");
    // And the internal money still never leaks.
    for k in [
        "actual_provider_cost_usd",
        "gross_margin",
        "estimated_cost_usd",
    ] {
        assert!(d.get(k).is_none(), "{k} must stay server-side");
    }
}

#[tokio::test]
async fn analytics_report_how_calls_ended_how_consent_went_and_what_is_awaiting_cost() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET status = 'completed', duration_seconds = 60,
             hangup_cause = 'normal_clearing', consent_status = 'granted',
             consent_method = 'dtmf' WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();

    let a: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/analytics",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(a["by_outcome"][0]["label"], "normal_clearing");
    assert_eq!(a["by_consent"][0]["label"], "granted / dtmf");
    assert_eq!(a["calls_awaiting_carrier_match"], 1);
    // The carrier's cost itself never leaves the server.
    assert!(a.get("provider_cost").is_none() && a.get("margin").is_none());
}

async fn post_dtmf(
    srv: &Server,
    jwt: &str,
    org: Uuid,
    call: Uuid,
    digits: &str,
) -> reqwest::Response {
    client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}/dtmf",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&json!({ "digits": digits }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn the_operator_keypad_sends_digits_only_on_a_connected_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query("UPDATE voip_calls SET status = 'bridged', provider_leg_ids = ARRAY['leg-dtmf'] WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();

    let ok = post_dtmf(&srv, &jwt, org, call, "1w2#").await;
    assert_eq!(ok.status(), StatusCode::OK);
    assert!(srv
        .provider
        .clone()
        .unwrap()
        .commands()
        .iter()
        .any(|c| matches!(
            c,
            MockCommand::SendDtmf(l, d) if l.as_str() == "leg-dtmf" && d == "1w2#"
        )));

    // A keypad has no letters beyond A-D, and a pause is `w`: nothing else reaches the carrier.
    for bad in ["", "12x", "1 2", &"1".repeat(33)] {
        assert_eq!(
            post_dtmf(&srv, &jwt, org, call, bad).await.status(),
            StatusCode::BAD_REQUEST,
            "{bad:?}"
        );
    }

    // Not connected: nobody to press keys at.
    sqlx::query("UPDATE voip_calls SET status = 'ringing' WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    assert_eq!(
        post_dtmf(&srv, &jwt, org, call, "1").await.status(),
        StatusCode::CONFLICT
    );
}

async fn audit_actions(srv: &Server, org: Uuid) -> Vec<(String, serde_json::Value)> {
    // The audit write is fire-and-forget; give it a moment instead of racing it.
    for _ in 0..20 {
        let rows: Vec<(String, serde_json::Value)> =
            sqlx::query_as("SELECT action, metadata FROM audit_logs WHERE org_id = $1")
                .bind(org)
                .fetch_all(&srv.pool)
                .await
                .unwrap();
        if !rows.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            return sqlx::query_as("SELECT action, metadata FROM audit_logs WHERE org_id = $1")
                .bind(org)
                .fetch_all(&srv.pool)
                .await
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Vec::new()
}

#[tokio::test]
async fn keys_pressed_and_hangups_are_audited_without_recording_the_digits() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query("UPDATE voip_calls SET status = 'bridged', provider_leg_ids = ARRAY['leg-aud'] WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    post_dtmf(&srv, &jwt, org, call, "4821#").await;
    client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call}/hangup",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();

    let rows = audit_actions(&srv, org).await;
    let dtmf = rows.iter().find(|(a, _)| a == "voip.call.dtmf_sent");
    assert!(dtmf.is_some(), "no audit for the keypad: {rows:?}");
    assert!(
        !serde_json::to_string(&rows).unwrap().contains("4821"),
        "the digits were written to the audit trail"
    );
    assert!(rows.iter().any(|(a, _)| a == "voip.call.hangup_requested"));
}

#[tokio::test]
async fn recording_retention_is_configurable_validated_and_not_clobbered_by_an_omitted_field() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let url = format!(
        "{}/api/business/organizations/{org}/voip/settings",
        base(&srv)
    );
    let put = |body: Value| {
        let (url, jwt) = (url.clone(), jwt.clone());
        async move {
            client()
                .put(url)
                .bearer_auth(jwt)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };

    let ok = put(json!({ "enabled": true, "recording_retention_days": 30 })).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body: Value = ok.json().await.unwrap();
    assert_eq!(body["recording_retention_days"], json!(30), "{body}");

    // A save that does not mention retention must not reset it.
    let again: Value = put(json!({ "enabled": true })).await.json().await.unwrap();
    assert_eq!(again["recording_retention_days"], json!(30), "{again}");

    // Nonsense is refused rather than stored.
    for bad in [-1, 3651] {
        let r = put(json!({ "enabled": true, "recording_retention_days": bad })).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn another_orgs_member_cannot_press_keys_on_a_call() {
    let srv = srv!();
    let (owner, _jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET status = 'bridged', provider_leg_ids = ARRAY['leg-x'] WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();
    let (other, other_jwt) = user(&srv).await;
    let other_org = make_org(&srv, other, "owner").await;
    let res = post_dtmf(&srv, &other_jwt, other_org, call, "1").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert!(!srv
        .provider
        .clone()
        .unwrap()
        .commands()
        .iter()
        .any(|c| matches!(c, MockCommand::SendDtmf(..))));
}

#[tokio::test]
async fn the_quote_shows_the_caller_id_the_recipient_will_see() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let q: Value = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/quote",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&dial_body("quote-key-0001"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        q.get("caller_id_presented").is_some(),
        "the field is always present: {q}"
    );
}

/// Parse a JSON number-or-string into a Decimal for exact comparison.
fn dec(v: &Value) -> rust_decimal::Decimal {
    v.as_str()
        .map(str::to_string)
        .unwrap_or_else(|| v.to_string())
        .parse()
        .unwrap_or_else(|_| panic!("not a decimal: {v}"))
}

#[tokio::test]
async fn the_quote_breakdown_adds_up_to_the_per_minute_price() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let q: Value = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/quote",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&dial_body("quote-key-0002"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b = &q["breakdown"];
    assert!(b.is_object(), "the quote carries a breakdown: {q}");
    let sum = dec(&b["translation"])
        + dec(&b["destination"])
        + dec(&b["stale_margin"])
        + dec(&b["recording"])
        + dec(&b["other"]);
    assert_eq!(
        sum,
        dec(&q["price_per_minute"]),
        "lines must sum to the price: {b}"
    );
    assert_eq!(dec(&b["total"]), dec(&q["price_per_minute"]));
    assert!(dec(&b["translation"]) > rust_decimal::Decimal::ZERO);
    assert!(dec(&b["destination"]) > rust_decimal::Decimal::ZERO);
    assert!(q["caller_id_options"].is_array(), "{q}");
    // The network part is charged per started minute, and the dialer says how much that is.
    let network = dec(&q["per_started_minute"]);
    assert!(
        network >= dec(&b["destination"]) + dec(&b["stale_margin"]),
        "{q}"
    );
    assert!(network < dec(&q["price_per_minute"]), "{q}");
}

#[tokio::test]
async fn diagnostics_show_the_raw_rate_the_markup_and_the_exact_caller_id() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let url = format!(
        "{}/diagnostics",
        dial_url(&srv, org).trim_end_matches("/calls")
    );
    let d: Value = client()
        .get(&url)
        .query(&[("to", "+393201234567"), ("engine_id", "standard")])
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["normalized_destination"], "+393201234567", "{d}");
    assert!(
        d["engine"]["display_name"].is_string(),
        "a human tier name: {d}"
    );
    assert!(
        d["rate"]["raw_cost_per_minute"].is_string()
            || d["rate"]["raw_cost_per_minute"].is_number(),
        "{d}"
    );
    assert!(d["rate"]["fetched_at"].is_string(), "{d}");
    assert!(d["rate"]["fresh_until"].is_string(), "{d}");
    assert!(
        d["quote"]["markup_percent"].is_string() || d["quote"]["markup_percent"].is_number(),
        "{d}"
    );
    let resolved = d["caller_id"]["resolved"].as_str().unwrap_or("");
    assert!(
        !resolved.contains('•'),
        "an admin sees the exact number, got {resolved}"
    );
    let b = &d["quote"]["breakdown"];
    let sum = dec(&b["translation"])
        + dec(&b["destination"])
        + dec(&b["stale_margin"])
        + dec(&b["recording"])
        + dec(&b["other"]);
    assert_eq!(sum, dec(&d["quote"]["price_per_minute"]));
}

#[tokio::test]
async fn the_dialer_the_check_and_the_finished_call_tell_one_story_about_the_price() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let voip = dial_url(&srv, org).trim_end_matches("/calls").to_string();
    let to = "+393201234567";
    let get = |url: String| {
        let jwt = jwt.clone();
        async move {
            let v: Value = client()
                .get(url)
                .query(&[("to", to), ("engine_id", "standard")])
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            v
        }
    };
    let body = json!({"destination": to, "engine_id": "standard",
                      "source_language": "es", "target_language": "it"});
    let post = |url: String| {
        let (jwt, body) = (jwt.clone(), body.clone());
        async move {
            let v: Value = client()
                .post(url)
                .bearer_auth(&jwt)
                .json(&body)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            v
        }
    };
    let quoted = post(format!("{voip}/quote")).await;
    let checked = get(format!("{voip}/diagnostics")).await;
    let placed = post(format!("{voip}/calls")).await;
    let detail = get(format!(
        "{voip}/calls/{}",
        placed["call_id"].as_str().unwrap()
    ))
    .await;
    assert!(quoted["breakdown"].is_object(), "{quoted}");
    assert_eq!(quoted["breakdown"], checked["quote"]["breakdown"]);
    assert_eq!(quoted["breakdown"], detail["quote_snapshot"]["breakdown"]);
    assert_eq!(
        dec(&quoted["price_per_minute"]),
        dec(&detail["quoted_price_per_min"])
    );
    let network = dec(&quoted["per_started_minute"]);
    assert_eq!(network, dec(&checked["quote"]["per_started_minute"]));
    assert_eq!(network, dec(&detail["quoted_per_started_minute"]));
    assert_eq!(
        quoted["reserve_credits"],
        checked["quote"]["reserve_credits"]
    );
    assert_eq!(quoted["reserve_credits"], detail["reserved_credits"]);
}

/// Re-running migration 075 rewrites EVERY organisation's stored Enhanced default, so it must
/// not overlap a test that has just written one on purpose.
static ENGINE_DEFAULT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn an_enhanced_default_is_migrated_to_standard_and_cannot_come_back() {
    let _serial = ENGINE_DEFAULT_LOCK.lock().await;
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let settings = format!(
        "{}/api/business/organizations/{org}/voip/settings",
        base(&srv)
    );

    // An org that stored Enhanced before it was taken off the phone.
    sqlx::query("UPDATE voip_org_settings SET default_engine_id = 'cartesia' WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    // The migration is idempotent, so running it again is exactly what a deploy does.
    for _ in 0..2 {
        sqlx::raw_sql(include_str!(
            "../migrations/075_voip_default_engine_migration.sql"
        ))
        .execute(&srv.pool)
        .await
        .unwrap();
    }

    let s: Value = client()
        .get(&settings)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        s["default_engine_id"], "standard",
        "never a pricier tier: {s}"
    );
    assert!(
        s.get("default_engine_notice").is_none(),
        "the tier is not a thing a phone customer is told about: {s}"
    );

    // And Enhanced can no longer be chosen again.
    let put = client()
        .put(&settings)
        .bearer_auth(&jwt)
        .json(&json!({"enabled": true, "home_country": "IT", "default_engine_id": "cartesia"}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 400, "Enhanced is meetings-only");
}

#[tokio::test]
async fn the_ledger_pages_without_gaps_links_calls_and_exports_a_safe_csv() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    let session: Uuid = sqlx::query_scalar("SELECT session_id FROM voip_calls WHERE id = $1")
        .bind(call)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    // Five rows, three of them sharing ONE timestamp: a cursor on created_at alone would
    // skip or repeat across the page boundary.
    for (i, (kind, amount, desc)) in [
        ("purchase", 100, "top-up"),
        ("voip_hold", -10, "hold"),
        ("voip_hold_release", 4, "release"),
        ("voip_overage", -1, "=HYPERLINK(\"http://x\")"),
        ("voip_call", -6, "call"),
    ]
    .into_iter()
    .enumerate()
    {
        let at = if i < 2 {
            format!("now() - interval '{} minute'", 10 - i)
        } else {
            "now()".to_string()
        };
        sqlx::query(&format!(
            "INSERT INTO organization_credits_transactions
                 (org_id, amount, type, description, session_id, created_at)
             VALUES ($1, $2, $3, $4, $5, {at})"
        ))
        .bind(org)
        .bind(amount)
        .bind(kind)
        .bind(desc)
        .bind(if kind.starts_with("voip_") {
            Some(session)
        } else {
            None
        })
        .execute(&srv.pool)
        .await
        .unwrap();
    }
    let url = format!("{}/api/business/organizations/{org}/credits", base(&srv));
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut req = client()
            .get(&url)
            .bearer_auth(&jwt)
            .query(&[("limit", "2")]);
        if let Some(c) = &cursor {
            req = req.query(&[("before", c.as_str())]);
        }
        let page: Value = req.send().await.unwrap().json().await.unwrap();
        for t in page["transactions"].as_array().unwrap() {
            seen.push(t.clone());
        }
        cursor = page["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let ids: std::collections::HashSet<_> = seen.iter().map(|t| t["id"].to_string()).collect();
    assert_eq!(seen.len(), 5, "every row exactly once");
    assert_eq!(ids.len(), 5, "no row repeated across pages");
    let hold = seen.iter().find(|t| t["type"] == "voip_hold").unwrap();
    assert_eq!(
        hold["call_id"],
        call.to_string(),
        "a hold links to its call"
    );
    let purchase = seen.iter().find(|t| t["type"] == "purchase").unwrap();
    assert!(purchase["call_id"].is_null());

    let csv = client()
        .get(format!("{url}/export"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(csv.status(), 200);
    let body = csv.text().await.unwrap();
    assert!(body.starts_with("created_at,type,amount,call_id,description\n"));
    assert_eq!(body.lines().count(), 6);
    assert!(
        body.contains("\"'=HYPERLINK"),
        "a description that is a formula must not stay one: {body}"
    );

    // A plain member sees neither.
    let (member, member_jwt) = user(&srv).await;
    sqlx::query(
        "INSERT INTO organization_members (org_id, user_id, role) VALUES ($1, $2, 'member')",
    )
    .bind(org)
    .bind(member)
    .execute(&srv.pool)
    .await
    .unwrap();
    for u in [url.clone(), format!("{url}/export")] {
        let r = client()
            .get(&u)
            .bearer_auth(&member_jwt)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{u}");
    }
}

#[tokio::test]
async fn analytics_agree_with_each_other_and_with_the_ledger() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    for secs in [90, 30] {
        let call = make_call(&srv, org, owner).await;
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', duration_seconds = $2 WHERE id = $1",
        )
        .bind(call)
        .bind(secs)
        .execute(&srv.pool)
        .await
        .unwrap();
    }
    for (kind, amount) in [
        ("voip_hold", -10),
        ("voip_hold_release", 4),
        ("voip_number_purchase", -20),
    ] {
        sqlx::query(
            "INSERT INTO organization_credits_transactions (org_id, amount, type, description)
             VALUES ($1, $2, $3, 't')",
        )
        .bind(org)
        .bind(amount)
        .bind(kind)
        .execute(&srv.pool)
        .await
        .unwrap();
    }

    let phone: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/analytics?days=365",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let day_seconds: i64 = phone["calls_by_day"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["seconds"].as_i64().unwrap())
        .sum();
    assert_eq!(day_seconds, 120, "the chart carries real seconds, not zero");
    assert_eq!(day_seconds, phone["totals"]["seconds"].as_i64().unwrap());
    assert_eq!(phone["calls_credits_spent"], 6, "10 held, 4 handed back");
    assert_eq!(phone["numbers_credits_spent"], 20);
    assert_eq!(phone["telephony_credits_spent"], 26, "the two parts add up");

    // The overview counts the same calls, in every one of its figures — not a phone number
    // beside an empty chart.
    let project: Uuid = sqlx::query_scalar(
        "INSERT INTO projects (org_id, name, created_by) VALUES ($1, 'SiS', $2) RETURNING id",
    )
    .bind(org)
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE voip_calls SET project_id = $2, transcription_status = 'ready',
                recording_status = 'saved', provider_recording_id = 'r-' || id WHERE org_id = $1",
    )
    .bind(org)
    .bind(project)
    .execute(&srv.pool)
    .await
    .unwrap();
    // And a meeting, which adds to the same totals.
    sqlx::query(
        "INSERT INTO call_sessions (id, room, org_id, kind, started_at, ended_at)
         VALUES ($1, 'm', $2, 'call', now() - interval '10 minutes', now())",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    let overview = || async {
        let v: Value = client()
            .get(format!(
                "{}/api/business/organizations/{org}/analytics?days=365",
                base(&srv)
            ))
            .bearer_auth(&jwt)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v
    };
    let a = overview().await;
    let n = |v: &Value| v.as_i64().unwrap_or_else(|| panic!("{v} in {a}"));
    assert_eq!(n(&a["phone"]["calls"]), 2);
    assert_eq!(a["phone"]["seconds"], phone["totals"]["seconds"]);
    assert_eq!(
        n(&a["kpis"]["calls"]),
        n(&a["phone"]["calls"]) + n(&a["meetings"]["calls"])
    );
    assert_eq!(
        n(&a["kpis"]["minutes"]),
        12,
        "2 on the phone, 10 in the meeting"
    );
    assert_eq!(n(&a["kpis"]["transcripts"]), 2);
    assert_eq!(n(&a["kpis"]["recordings"]), 2);
    let days: i64 = a["calls_by_day"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| n(&d["calls"]))
        .sum();
    assert_eq!(days, 3, "the chart adds up to the total");
    assert_eq!(a["top_projects"][0]["name"], "SiS");
    assert_eq!(n(&a["top_projects"][0]["calls"]), 2);
    let hold = a["credits_by_type"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["type"] == "voip_hold")
        .expect("hold row");
    assert_eq!(hold["spent"], 6);

    // A test call leaves both pages, says so on both, and stays on the bill.
    let call: Uuid = sqlx::query_scalar("SELECT id FROM voip_calls WHERE org_id = $1 LIMIT 1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    let mark = client()
        .put(format!("{}/{call}/test", dial_url(&srv, org)))
        .bearer_auth(&jwt)
        .json(&json!({"is_test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(mark.status(), StatusCode::OK);
    let b = overview().await;
    assert_eq!(b["phone"]["calls"], 1);
    assert_eq!(b["test_calls_excluded"], 1);
    assert_eq!(b["kpis"]["credits_spent"], a["kpis"]["credits_spent"]);
    let p: Value = client()
        .get(format!(
            "{}/analytics?days=365",
            dial_url(&srv, org).trim_end_matches("/calls")
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["totals"]["calls"], 1);
    assert_eq!(p["test_calls_excluded"], 1);
    // Not a colleague's to decide.
    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;
    let refused = client()
        .put(format!("{}/{call}/test", dial_url(&srv, org)))
        .bearer_auth(&member_jwt)
        .json(&json!({"is_test": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_members_phone_spend_is_what_was_used_not_what_was_reserved() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    sqlx::query("UPDATE voip_calls SET duration_seconds = 31 WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    // The 2026-12-22 call: 139 held by the caller, 131 handed back by the system.
    for (kind, amount, actor) in [
        ("voip_hold", -139, Some(owner)),
        ("voip_hold_release", 131, None),
    ] {
        sqlx::query(
            "INSERT INTO organization_credits_transactions
                (org_id, amount, type, description, session_id, actor_id)
             SELECT $1, $2, $3, 't', session_id, $4 FROM voip_calls WHERE id = $5",
        )
        .bind(org)
        .bind(amount)
        .bind(kind)
        .bind(actor)
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    }
    let m: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/members/{owner}/analytics",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(m["credits_spent"], 8, "{m}");
    assert_eq!(m["phone"]["calls"], 1);
    assert_eq!(m["calls"], 1);
}

#[tokio::test]
async fn a_different_attempt_key_is_a_different_call() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let a: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&dial_body(&format!("click-{}", Uuid::new_v4())))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&dial_body(&format!("click-{}", Uuid::new_v4())))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(a["call_id"], b["call_id"]);
}

#[tokio::test]
async fn an_unusable_attempt_key_is_refused_before_anything_happens() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let before_dials = dials_made(&srv);

    for bad in [
        "short",
        &"x".repeat(101),
        "has space in it",
        "tab\tinside-key",
    ] {
        let res = client()
            .post(dial_url(&srv, org))
            .bearer_auth(&jwt)
            .json(&dial_body(bad))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "key {bad:?}");
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "bad_attempt_key");
    }
    assert_eq!(dials_made(&srv), before_dials);
}

#[tokio::test]
async fn a_dial_without_a_key_behaves_exactly_as_before() {
    // Old clients send no key. Two such dials are two calls, subject to the usual caps.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let body =
        json!({"destination": "+393201234567", "source_language": "en", "target_language": "it"});
    let a: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(a["call_id"], b["call_id"]);
}

#[tokio::test]
async fn a_dial_that_gets_through_the_gate_holds_credits_and_appears_in_history() {
    // The happy path, end to end over HTTP against the mock provider: no telco, no
    // charges, but the real policy gate, the real ledger and the real history query.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let before: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "en",
            "target_language": "it",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created: Value = res.json().await.unwrap();
    assert_eq!(created["status"], json!("dialing"));
    let reserved = created["reserved_credits"].as_i64().unwrap();
    assert!(
        reserved > 0,
        "a hold must be taken before the provider is called"
    );

    let after: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(
        after,
        before - reserved as i32,
        "the hold is a real deduction, which is what makes concurrent dials safe"
    );

    // …and it is visible in history, masked.
    let history: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let calls = history["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], created["call_id"]);
    assert!(!history.to_string().contains("3201234567"));
}

// ---- client-direct engines can never serve a phone leg ---------------------
//
// Production (2026-09-16, two outbound calls, f68d88cb-… and 6b1a885d-…): the recipient
// pressed 1 on the consent gate and the call hung up in the same millisecond the media
// socket connected. No engine's `start_session` info line preceded the error — Standard,
// Pro and Premium all log one before any `AtCapacity` return — which meant the leg's
// engine was Cartesia (Enhanced): the ONLY client-direct engine, whose provider runs in
// a BROWSER a phone call does not have, and whose `start_session` always answers
// `Failed` (`engine::cartesia`'s module docs say so explicitly). Nothing at dial time
// refused it, so it was stored as the call's engine and quoted as if it would serve the
// call. These two tests pin that a client-direct engine can never reach either place.

#[tokio::test]
async fn naming_a_client_direct_engine_is_refused_and_nothing_is_dialled_or_held() {
    let Some(srv) = setup_with_cartesia().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let before_dials = dials_made(&srv);
    let before: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let res = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "en",
            "target_language": "it",
            "engine_id": "cartesia",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], "engine_not_available_on_phone");

    // No silent substitution: no call row, no carrier request, no hold.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM voip_calls WHERE org_id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(dials_made(&srv), before_dials);
    let after: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(after, before);

    // An id that is not an engine at all is refused too, rather than quietly defaulted.
    let res = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "en",
            "target_language": "it",
            "engine_id": "no-such-tier",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        res.json::<Value>().await.unwrap()["error"],
        "engine_not_available"
    );
}

#[tokio::test]
async fn quoting_a_client_direct_engine_is_refused_like_dialling_it() {
    // `quote` and `dial` share `for_phone`, so the price shown and the engine billed can
    // never disagree — and neither can ever quietly be a different tier from the one named.
    let Some(srv) = setup_with_cartesia().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let url = format!("{}/quote", dial_url(&srv, org).trim_end_matches("/calls"));

    let res = client()
        .post(&url)
        .bearer_auth(&jwt)
        .json(&json!({"destination": "+393201234567", "engine_id": "cartesia"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        res.json::<Value>().await.unwrap()["error"],
        "engine_not_available_on_phone"
    );

    // Named Standard: used as named. Nothing named: the default, and nothing is "ignored".
    for body in [
        json!({"destination": "+393201234567", "engine_id": "standard"}),
        json!({"destination": "+393201234567"}),
    ] {
        let q: Value = client()
            .post(&url)
            .bearer_auth(&jwt)
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(q["engine_id"], "standard");
        assert_eq!(q["ignored_default_engine"], Value::Null);
        assert!(q["rate_stale"].is_boolean());
    }
}

#[tokio::test]
async fn an_org_default_tier_a_phone_cannot_run_is_set_aside_and_reported() {
    let _serial = ENGINE_DEFAULT_LOCK.lock().await;
    let Some(srv) = setup_with_cartesia().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    // A row written before the settings check existed.
    sqlx::query("UPDATE voip_org_settings SET default_engine_id = 'cartesia' WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let url = format!("{}/quote", dial_url(&srv, org).trim_end_matches("/calls"));
    let q: Value = client()
        .post(&url)
        .bearer_auth(&jwt)
        .json(&json!({"destination": "+393201234567"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q["engine_id"], "standard");
    assert_eq!(q["ignored_default_engine"], "cartesia");

    // Resending the stored value unchanged on an unrelated save is NOT refused: an org that
    // already holds such a default must not be locked out of every other setting.
    let body = json!({
        "enabled": true,
        "home_country": "IT",
        "max_concurrent_per_user": 5,
        "max_concurrent_per_org": 5,
        "transcription_enabled": false,
        "default_engine_id": "cartesia",
    });
    let settings_url = format!(
        "{}/settings",
        dial_url(&srv, org).trim_end_matches("/calls")
    );
    let kept = client()
        .put(&settings_url)
        .bearer_auth(&jwt)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        kept.status(),
        StatusCode::OK,
        "an unchanged default is kept"
    );

    // Moving to another phone-incapable tier from a different stored value is refused.
    sqlx::query("UPDATE voip_org_settings SET default_engine_id = NULL WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let res = client()
        .put(format!(
            "{}/settings",
            dial_url(&srv, org).trim_end_matches("/calls")
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "enabled": true,
            "home_country": "IT",
            "max_concurrent_per_user": 5,
            "max_concurrent_per_org": 5,
            "transcription_enabled": false,
            "default_engine_id": "cartesia",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        res.json::<Value>().await.unwrap()["error"],
        "engine_not_available_on_phone"
    );
}

// ---- webhook (R24) --------------------------------------------------------

#[tokio::test]
async fn an_unsigned_webhook_is_rejected() {
    let srv = srv!();
    let res = client()
        .post(format!("{}/api/voip/webhooks/mock", base(&srv)))
        .json(&json!({ "anything": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("missing_signature"));
}

#[tokio::test]
async fn a_webhook_for_another_provider_is_not_found() {
    let srv = srv!();
    let res = client()
        .post(format!("{}/api/voip/webhooks/telnyx", base(&srv)))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_badly_signed_webhook_is_rejected_and_never_five_hundreds() {
    // A 5xx would make the provider retry for hours something that will never verify.
    let srv = srv!();
    let res = client()
        .post(format!("{}/api/voip/webhooks/mock", base(&srv)))
        .header("x-signature", "deadbeef")
        .header("x-timestamp", chrono::Utc::now().timestamp().to_string())
        .json(&json!({ "event_id": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_webhook_endpoint_needs_no_session() {
    // The signature is the authentication. Requiring a bearer token as well would mean
    // handing the provider a credential, which is strictly worse.
    let srv = srv!();
    let res = client()
        .post(format!("{}/api/voip/webhooks/mock", base(&srv)))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let body: Value = res.json().await.unwrap();
    // Rejected on the SIGNATURE, not by the auth middleware — the distinction is the
    // whole point: no bearer token was sent and none was wanted.
    assert_eq!(body["error"], json!("missing_signature"));
}

#[tokio::test]
async fn answering_a_call_starts_a_media_stream_on_a_ticketed_url() {
    // The gap this closes. Everything else about a call already worked without it — the
    // dial, the credit hold, the state machine, the settlement, the history row — and it
    // all worked in silence, because nothing ever asked the carrier to send us audio.
    //
    // R14/R16: on answer, and only on answer, the provider is told to open a bidirectional
    // media stream against a URL we built, carrying a single-use ticket.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "zh",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();

    let legs: Vec<String> =
        sqlx::query_scalar("SELECT unnest(provider_leg_ids) FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_all(&srv.pool)
            .await
            .unwrap();
    let leg = LegId::new(legs.first().expect("the dial recorded a leg").clone());

    let provider = srv.provider.clone().expect("voip is enabled");
    assert!(
        !provider.is_streaming(&leg),
        "nothing may stream while the phone is still ringing — that would carry ringback \
         and start the provider's streaming charge early"
    );

    // Exactly the webhook a carrier sends when the far end picks up.
    let event = MockWebhookBody {
        client_state: Some(call_id.to_string()),
        ..MockWebhookBody::new(
            &format!("ev-{}", Uuid::new_v4()),
            &leg,
            "answered",
            chrono::Utc::now(),
        )
    };
    let raw = serde_json::to_vec(&event).unwrap();
    let h = provider.sign(&raw, chrono::Utc::now());

    let res = client()
        .post(format!("{}/api/voip/webhooks/mock", base(&srv)))
        .header("x-signature", h.signature.unwrap())
        .header("x-timestamp", h.timestamp.unwrap())
        .header("content-type", "application/json")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert!(
        provider.is_streaming(&leg),
        "the answered call has no audio path: the provider was never told to stream"
    );

    let cfg = provider
        .commands()
        .into_iter()
        .find_map(|c| match c {
            MockCommand::StartMedia(l, cfg) if l == leg => Some(*cfg),
            _ => None,
        })
        .expect("a StartMedia command for this leg");

    assert!(
        cfg.bidirectional,
        "a translated call must be able to send audio back; inbound-only is a monitor, \
         not a conversation"
    );
    assert_eq!(
        cfg.track,
        MediaTrack::Inbound,
        "streaming both tracks would send us the translated audio we just played, and the \
         engine would translate its own output"
    );

    let expected_prefix = format!("{}/voip/media/", VoipConfig::test_default().media_ws_base);
    assert!(
        cfg.url.starts_with(&expected_prefix),
        "the stream URL must be built from VOIP_MEDIA_WS_BASE and nothing else — an \
         attacker-chosen host here makes the carrier a confused deputy. Got: {}",
        cfg.url
    );

    let ticket = cfg.url.strip_prefix(&expected_prefix).unwrap();
    assert!(
        !ticket.is_empty() && ticket.contains('.'),
        "the URL must carry a signed ticket, got {ticket:?}"
    );
    assert!(
        !ticket.contains(&call_id.to_string()),
        "the ticket must not put the call id in the URL in the clear — it is signed, not \
         guessable"
    );
}

/// Dial with transcription on, so the consent gate actually applies.
///
/// `enable_dialing` deliberately turns capture off — most tests are about money and
/// tenancy and would otherwise pay for an announcement they do not assert on. These ones
/// are about the announcement.
async fn enable_dialing_with_capture(srv: &Server, org: Uuid, jwt: &str) {
    enable_dialing(srv, org, jwt, 5).await;
    sqlx::query(
        "UPDATE voip_org_settings
         SET transcription_enabled = TRUE, ai_analysis_enabled = TRUE,
             consent_policy = 'press_key', consent_refused_action = 'continue_unrecorded'
         WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
}

/// Place a call and answer it, returning `(call_id, leg)`.
async fn dial_and_answer(
    srv: &Server,
    org: Uuid,
    jwt: &str,
    target_language: &str,
) -> (Uuid, LegId) {
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": target_language,
            "transcribe": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();

    let legs: Vec<String> =
        sqlx::query_scalar("SELECT unnest(provider_leg_ids) FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_all(&srv.pool)
            .await
            .unwrap();
    let leg = LegId::new(legs.first().expect("a leg").clone());
    post_event(srv, call_id, &leg, "answered", None).await;
    (call_id, leg)
}

/// Post one signed provider webhook, exactly as the carrier would.
async fn post_event(srv: &Server, call_id: Uuid, leg: &LegId, kind: &str, digit: Option<char>) {
    let provider = srv.provider.clone().expect("voip is enabled");
    let event = MockWebhookBody {
        client_state: Some(call_id.to_string()),
        digit,
        ..MockWebhookBody::new(
            &format!("ev-{}", Uuid::new_v4()),
            leg,
            kind,
            chrono::Utc::now(),
        )
    };
    let raw = serde_json::to_vec(&event).unwrap();
    let h = provider.sign(&raw, chrono::Utc::now());
    let res = client()
        .post(format!("{}/api/voip/webhooks/mock", base(srv)))
        .header("x-signature", h.signature.unwrap())
        .header("x-timestamp", h.timestamp.unwrap())
        .header("content-type", "application/json")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "webhook {kind} was not accepted"
    );
}

#[tokio::test]
async fn the_recipient_is_told_before_anything_is_captured() {
    // R19/R20. The person on the telephone has no screen to consent on, so the disclosure
    // is the whole of their protection. It must be spoken in THEIR language, before a
    // single word is kept, and the gate must actually be open.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;

    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "zh").await;
    let provider = srv.provider.clone().unwrap();

    let spoken = provider
        .commands()
        .into_iter()
        .find_map(|c| match c {
            MockCommand::Play(l, PlayRequest::Speak { text, language, .. }) if l == leg => {
                Some((text, language))
            }
            _ => None,
        })
        .expect("the disclosure must be spoken on answer");
    assert_eq!(
        spoken.1, "zh",
        "the announcement goes in the RECIPIENT's language, not the caller's — they are \
         the one being asked"
    );
    assert!(
        !spoken.0.trim().is_empty(),
        "an empty announcement is not a disclosure"
    );

    assert!(
        provider
            .commands()
            .iter()
            .any(|c| matches!(c, MockCommand::Gather(l, _) if *l == leg)),
        "press-key policy without a gather is a notice pretending to be consent"
    );

    let row = sqlx::query(
        "SELECT consent_status, disclosure_language, disclosure_played_at,
                transcription_started_at
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(
        row.get::<String, _>("consent_status"),
        "pending",
        "the gate is open; nobody has answered yet"
    );
    assert_eq!(
        row.get::<Option<String>, _>("disclosure_language"),
        Some("zh".into())
    );
    assert!(
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("disclosure_played_at")
            .is_some(),
        "the stamp is the audit evidence; without it there is no proof anyone was told"
    );
    assert!(
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("transcription_started_at")
            .is_none(),
        "NOTHING may be captured while consent is still pending"
    );

    // And the engine session must not exist yet either. The transcript service is handed
    // to the engine at socket-open time and cannot be attached later, so a session opened
    // while the gate is still open would be a session that can never transcribe — which
    // would turn a GRANTED consent into no transcript at all.
    assert!(
        !provider.is_streaming(&leg),
        "the audio path must not be armed while the recipient is still being asked"
    );
}

#[tokio::test]
async fn the_audio_path_opens_once_the_gate_is_answered() {
    // The other half of the ordering: a gated call is silent for a few seconds and then
    // works. If this regressed, every press-key call would stay silent forever.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    let provider = srv.provider.clone().unwrap();

    assert!(!provider.is_streaming(&leg));
    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;
    assert!(
        provider.is_streaming(&leg),
        "consent was granted and the call still has no audio path"
    );
}

#[tokio::test]
async fn the_answer_to_the_consent_question_is_kept_with_its_time_and_our_speed() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    type Evidence = (
        String,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<i32>,
        Option<i32>,
    );
    let evidence = |call: Uuid| {
        let pool = srv.pool.clone();
        async move {
            let e: Evidence = sqlx::query_as(
                "SELECT consent_status, consent_method, consent_key_pressed_at,
                        consent_stop_ms, consent_key_delay_ms FROM voip_calls WHERE id = $1",
            )
            .bind(call)
            .fetch_one(&pool)
            .await
            .unwrap();
            e
        }
    };

    // The accepted key, then the same person pressing more keys: the first answer stands.
    let (call, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    post_event(&srv, call, &leg, "dtmf", Some('1')).await;
    let first = evidence(call).await;
    assert_eq!(
        (first.0.as_str(), first.1.as_deref()),
        ("granted", Some("dtmf"))
    );
    assert!(first.2.is_some(), "the carrier's own time for the keypress");
    assert!(
        first.3.is_some_and(|ms| (0..250).contains(&ms)),
        "{first:?}"
    );
    assert!(first.4.is_some_and(|ms| ms >= 0));
    post_event(&srv, call, &leg, "dtmf", Some('2')).await;
    post_event(&srv, call, &leg, "gather_timed_out", None).await;
    assert_eq!(evidence(call).await, first, "settled once");
    end_quietly(&srv, call).await;

    // Any other key is a no, and it is a no with the same evidence.
    let (call, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    post_event(&srv, call, &leg, "dtmf", Some('7')).await;
    let other = evidence(call).await;
    assert_eq!(
        (other.0.as_str(), other.1.as_deref()),
        ("denied", Some("dtmf"))
    );
    assert!(other.2.is_some());
    end_quietly(&srv, call).await;

    // Nobody pressed anything: settled the moment the carrier says so, not a minute later by
    // our own sweep — and the conversation goes on, uncaptured but translated.
    let (call, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    post_event(&srv, call, &leg, "gather_timed_out", None).await;
    let none = evidence(call).await;
    assert_eq!(
        (none.0.as_str(), none.1.as_deref()),
        ("timeout", Some("timeout"))
    );
    assert!(none.2.is_none(), "no key, so no time for one");
    assert_eq!(
        call_field(&srv, call, "transcription_reason")
            .await
            .as_deref(),
        Some("consent_timeout")
    );
    assert!(
        srv.provider
            .as_ref()
            .unwrap()
            .commands()
            .iter()
            .any(|c| matches!(c, MockCommand::StartMedia(l, _) if *l == leg)),
        "they are still on the line and still paying for the translation"
    );
}

/// Free the caller's concurrency slot without exercising anything.
async fn end_quietly(srv: &Server, call: Uuid) {
    sqlx::query("UPDATE voip_calls SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn pressing_a_key_stops_the_announcement_before_anything_else_happens() {
    // 2026-12-21 retest: "I pressed 1 and the message kept going". The recipient's answer
    // must cut the prompt short, and it must be on the record how consent was given.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    let provider = srv.provider.clone().unwrap();

    let before = provider.commands().len();
    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;
    let after = provider.commands();

    let stop_at = after[before..]
        .iter()
        .position(|c| matches!(c, MockCommand::StopPlayback(l) if *l == leg))
        .expect("the announcement must be stopped when a key arrives");
    let stream_at = after[before..]
        .iter()
        .position(|c| matches!(c, MockCommand::StartMedia(l, _) if *l == leg));
    if let Some(stream_at) = stream_at {
        assert!(
            stop_at < stream_at,
            "the prompt is stopped BEFORE the audio path opens, not after"
        );
    }

    let (status, method): (String, Option<String>) =
        sqlx::query_as("SELECT consent_status, consent_method FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(status, "granted");
    assert_eq!(method.as_deref(), Some("dtmf"));
}

#[tokio::test]
async fn a_key_that_is_not_consent_also_stops_the_prompt_and_is_recorded_as_a_refusal() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    let provider = srv.provider.clone().unwrap();

    post_event(&srv, call_id, &leg, "dtmf", Some('9')).await;
    assert!(provider
        .commands()
        .iter()
        .any(|c| matches!(c, MockCommand::StopPlayback(l) if *l == leg)));
    let (status, method): (String, Option<String>) =
        sqlx::query_as("SELECT consent_status, consent_method FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(status, "denied");
    assert_eq!(method.as_deref(), Some("dtmf"));
}

#[tokio::test]
async fn hanging_up_while_the_question_is_open_settles_consent_and_captures_nothing() {
    // Before this, the status stayed `pending` for ever: the timeout sweep only looks at
    // calls that are still live.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    post_event(&srv, call_id, &leg, "hangup", None).await;

    let (status, method, rec, tr): (String, Option<String>, String, String) = sqlx::query_as(
        "SELECT consent_status, consent_method, recording_status, transcription_status
           FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(status, "timeout", "nobody agreed, and it is terminal");
    assert_eq!(method.as_deref(), Some("hangup"));
    assert_eq!(rec, "none");
    assert_eq!(tr, "none");
}

#[tokio::test]
async fn a_refused_gate_still_opens_the_audio_path() {
    // Refusing a transcript is not refusing the call. The two people are still on the
    // telephone and are still being charged for a translation they must actually get.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    let provider = srv.provider.clone().unwrap();

    post_event(&srv, call_id, &leg, "dtmf", Some('9')).await;
    assert!(
        provider.is_streaming(&leg),
        "a denied transcript must not cost the customer the translation they paid for"
    );
}

#[tokio::test]
async fn a_transcript_is_never_kept_without_a_stamp_that_says_it_may_be() {
    // The single gate between a telephone conversation and `transcript_events`. The engine
    // persists a segment whenever it holds a transcript service and checks nothing else,
    // so this predicate is the only thing standing between an un-consenting recipient and
    // a stored record of their words.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "zh").await;

    let mut state = AppState::new(Config::test_with_billing(
        &voxtranslate_server::db::test_database_url().expect("DATABASE_URL"),
        SECRET,
        0.0,
    ));
    state.pool = Some(srv.pool.clone());

    assert!(
        !voxtranslate_server::voip::session::transcription_permitted(&state, call_id).await,
        "a call whose gate is still open must not be transcribed"
    );

    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;
    assert!(
        voxtranslate_server::voip::session::transcription_permitted(&state, call_id).await,
        "a granted call must be transcribed, or granting consent achieves nothing"
    );

    // An id nobody has ever heard of, and a deployment with no database: both fail closed.
    assert!(
        !voxtranslate_server::voip::session::transcription_permitted(&state, Uuid::new_v4()).await
    );
    state.pool = None;
    assert!(!voxtranslate_server::voip::session::transcription_permitted(&state, call_id).await);
}

#[tokio::test]
async fn a_segment_spoken_before_consent_is_dropped_and_one_after_it_is_kept() {
    // The consent stamp lands AFTER the engine session opens (a press-key gate is answered
    // seconds into the call). The gate was read once at session start, so such a call
    // transcribed nothing, ever — production, 2026-12-21. It is now asked per segment.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "zh").await;
    let session_id: Uuid = sqlx::query_scalar("SELECT session_id FROM voip_calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let svc = voxtranslate_server::transcripts::TranscriptService::new(srv.pool.clone())
        .for_call(call_id);
    let say = |text: &str| voxtranslate_server::transcripts::TranscriptEvent {
        session_id,
        kind: voxtranslate_server::transcripts::EventKind::Speech,
        speaker_peer_id: "phone".into(),
        speaker_user_id: None,
        speaker_name: "Phone".into(),
        original_text: text.into(),
        original_lang: "zh".into(),
        translations: Default::default(),
        ts: chrono::Utc::now(),
    };
    let rows = |text: &'static str| {
        let pool = srv.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM transcript_events WHERE session_id = $1 AND original_text = $2",
            )
            .bind(session_id)
            .bind(text)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    svc.record(say("before"));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    svc.flush().await;
    assert_eq!(
        rows("before").await,
        0,
        "words before consent are never kept"
    );

    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;
    svc.record(say("after"));
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        svc.flush().await;
        if rows("after").await == 1 {
            break;
        }
    }
    assert_eq!(rows("after").await, 1, "words after consent must be kept");

    // A sentence SPOKEN before consent whose translation only returns after it (the Groq
    // round-trip) is still pre-consent speech: judged by when it was said, not recorded.
    let mut late = say("said-before-recorded-after");
    late.ts = chrono::Utc::now() - chrono::Duration::minutes(5);
    svc.record(late);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    svc.flush().await;
    assert_eq!(
        rows("said-before-recorded-after").await,
        0,
        "late-emitted pre-consent speech is never kept"
    );
}

#[tokio::test]
async fn a_call_that_will_never_be_transcribed_stops_costing_a_query_per_segment() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    // `enable_dialing` asks for no transcription, so the call never leaves `none`.
    enable_dialing(&srv, org, &jwt, 5).await;
    let (call_id, _leg) = dial_and_answer(&srv, org, &jwt, "zh").await;
    let session_id: Uuid = sqlx::query_scalar("SELECT session_id FROM voip_calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    let svc = voxtranslate_server::transcripts::TranscriptService::new(srv.pool.clone())
        .for_call(call_id);
    let say = || voxtranslate_server::transcripts::TranscriptEvent {
        session_id,
        kind: voxtranslate_server::transcripts::EventKind::Speech,
        speaker_peer_id: "phone".into(),
        speaker_user_id: None,
        speaker_name: "Phone".into(),
        original_text: "never".into(),
        original_lang: "zh".into(),
        translations: Default::default(),
        ts: chrono::Utc::now(),
    };
    svc.record(say());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // The call is now known never to be transcribed. Even if it were stamped from here on,
    // the gate has stopped asking — proof that it is no longer querying per event.
    sqlx::query("UPDATE voip_calls SET transcription_started_at = now() WHERE id = $1")
        .bind(call_id)
        .execute(&srv.pool)
        .await
        .unwrap();
    svc.record(say());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    svc.flush().await;
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM transcript_events WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(kept, 0, "a closed gate asks nothing and keeps nothing");
}

#[tokio::test]
async fn a_recipient_who_could_not_be_told_is_never_captured() {
    // The compliance branch. If the announcement cannot be delivered — the carrier refuses
    // the `speak`, or cannot speak at all — the call carries on and capture does NOT start.
    // Recording someone who was never told is the incident this whole module exists to
    // prevent, so this path has to fail towards silence on our side, not theirs.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;

    let provider = srv.provider.clone().unwrap();
    provider.fail_plays(ProviderError::Unavailable {
        detail: "carrier refused the announcement".into(),
    });

    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    let row = sqlx::query(
        "SELECT consent_status, transcription_status, disclosure_played_at,
                transcription_started_at
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert!(
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("disclosure_played_at")
            .is_none(),
        "nothing was spoken, so nothing may be stamped as spoken"
    );
    assert_eq!(
        row.get::<String, _>("transcription_status"),
        "none",
        "capture must be switched OFF, not left wanting"
    );
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("transcription_started_at")
        .is_none());
    assert_eq!(
        row.get::<String, _>("consent_status"),
        "not_required",
        "and the gate must settle: `pending` here is unreachable by the timeout sweep, \
         which only looks at rows that have a disclosure stamp"
    );

    // The two people are still on the telephone and still paying for a translation.
    assert!(
        provider.is_streaming(&leg),
        "a failed announcement must not also cost them the call"
    );
}

#[tokio::test]
async fn a_gate_nobody_answers_times_out_and_keeps_nothing() {
    // The carrier's own gather timeout fires on some routes and not others, and the task
    // that opened the gate may be gone. So the deadline is enforced from the row — and a
    // timeout is NOT consent.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;
    let provider = srv.provider.clone().unwrap();

    assert!(!provider.is_streaming(&leg), "the gate is open");

    // Age the disclosure past the grace window rather than waiting for it.
    sqlx::query(
        "UPDATE voip_calls SET disclosure_played_at = now() - interval '5 minutes',
                               status = 'answered'
         WHERE id = $1",
    )
    .bind(call_id)
    .execute(&srv.pool)
    .await
    .unwrap();

    let mut state = AppState::new(Config::test_with_billing(
        &voxtranslate_server::db::test_database_url().expect("DATABASE_URL"),
        SECRET,
        0.0,
    ));
    state.pool = Some(srv.pool.clone());
    state.telephony = Some(provider.clone());

    voxtranslate_server::voip::disclosure::time_out_pending_consent(
        &state,
        &srv.pool,
        provider.as_ref(),
        20,
        100,
    )
    .await
    .unwrap();

    let row = sqlx::query(
        "SELECT consent_status, transcription_status, transcription_started_at, status
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(
        row.get::<String, _>("consent_status"),
        "timeout",
        "silence is recorded as silence, never as agreement"
    );
    assert_eq!(row.get::<String, _>("transcription_status"), "none");
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("transcription_started_at")
        .is_none());
    assert_eq!(
        row.get::<String, _>("status"),
        "answered",
        "the org's policy here is continue_unrecorded: the call goes on"
    );
}

#[tokio::test]
async fn two_digits_arriving_together_cannot_both_decide() {
    // Sent concurrently, not in sequence: the compare-and-swap in `on_dtmf` exists for the
    // window between reading `pending` and writing the answer, and a sequential test never
    // opens that window. Same shape as `concurrent_dials_cannot_exceed_the_cap`.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    tokio::join!(
        post_event(&srv, call_id, &leg, "dtmf", Some('1')),
        post_event(&srv, call_id, &leg, "dtmf", Some('4')),
    );

    let (status, received): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT consent_status, consent_received_at FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();

    // Either digit may win — that is a race between two keypresses and not ours to
    // arbitrate. What must not happen is both winning, or neither.
    assert!(
        status == "granted" || status == "denied",
        "the gate must settle on exactly one answer, got {status}"
    );
    assert!(received.is_some(), "and it must record when it settled");
}

#[tokio::test]
async fn an_analysis_the_caller_asked_for_is_queued_once_and_only_once() {
    // R23. The tick at dial time is the consent to charge, so the analysis must actually
    // happen — and must happen exactly once, because every enqueue spends credits and the
    // sweep runs every minute for ever.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
            "transcribe": true,
            "ai_analysis": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();
    let session_id = Uuid::parse_str(body["session_id"].as_str().unwrap()).unwrap();

    let requested: bool =
        sqlx::query_scalar("SELECT ai_analysis_requested FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert!(
        requested,
        "the request was collected from the dialer and then dropped — nothing could act \
         on it once the call ended, which is the only moment it can happen"
    );
    let detail: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["ai_analysis_requested"], serde_json::json!(true));

    let mut state = AppState::new(Config::test_with_billing(
        &voxtranslate_server::db::test_database_url().expect("DATABASE_URL"),
        SECRET,
        0.0,
    ));
    state.pool = Some(srv.pool.clone());
    // The sweep reads the finished transcript, so it needs the service that owns it.
    state.transcripts = Some(voxtranslate_server::transcripts::TranscriptService::new(
        srv.pool.clone(),
    ));

    // Not finished, and no transcript: nothing may be queued yet.
    voxtranslate_server::voip::analysis::enqueue_ai_analysis(&state, 50)
        .await
        .unwrap();
    let stamp: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT ai_analysis_enqueued_at FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert!(
        stamp.is_none(),
        "a call that is still running has no finished transcript to summarise"
    );

    // Now end it, close the session, and give it something to say.
    sqlx::query("UPDATE voip_calls SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(call_id)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE call_sessions SET ended_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO transcript_events (session_id, event_type, speaker_peer_id, speaker_name,
                                        original_text, original_lang, translations, ts)
         VALUES ($1, 'speech', 'p1', 'Caller', 'ciao', 'it', '{}'::jsonb, now())",
    )
    .bind(session_id)
    .execute(&srv.pool)
    .await
    .unwrap();

    voxtranslate_server::voip::analysis::enqueue_ai_analysis(&state, 50)
        .await
        .unwrap();

    let stamp: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT ai_analysis_enqueued_at FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    let first = stamp.expect("a finished call with a transcript must be queued");

    // The sweep runs every minute for ever. A second pass must find nothing to do.
    voxtranslate_server::voip::analysis::enqueue_ai_analysis(&state, 50)
        .await
        .unwrap();
    let stamp: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT ai_analysis_enqueued_at FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(
        stamp,
        Some(first),
        "the call was reconsidered — every extra pass is another charge to the customer"
    );
}

#[tokio::test]
async fn a_call_nobody_asked_to_analyse_is_left_alone() {
    // The default. Charging for a report the caller did not tick is the failure this
    // column exists to make impossible.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, _leg) = dial_and_answer(&srv, org, &jwt, "en").await;

    let requested: bool =
        sqlx::query_scalar("SELECT ai_analysis_requested FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert!(!requested);

    // The detail JSON must say the same thing: without this the dashboard cannot tell
    // "nobody asked" apart from "asked, still generating" — both otherwise look like an
    // empty AI section (fixed 1.58.5, alongside the sweep gap this file's other new tests
    // pin).
    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ai_analysis_requested"], serde_json::json!(false));
}

// ---- the operator's side of the call --------------------------------------

/// Join a room as a browser does and return the first thing the server says, with the socket.
async fn join_ws(
    srv: &Server,
    room: &str,
    jwt: Option<&str>,
) -> (
    Value,
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) {
    use futures::StreamExt;
    let token = jwt.map(|t| format!("&token={t}")).unwrap_or_default();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{}/ws?room={room}&lang=es&id=op-1&engine=standard{token}",
        srv.addr
    ))
    .await
    .expect("connect");
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) => {
                return (serde_json::from_str(t.as_str()).unwrap(), ws)
            }
            Ok(Some(Ok(_))) => continue,
            other => panic!("no frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn only_the_calling_organisation_enters_a_phone_room_and_the_call_is_what_pays() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await; // personal balance: zero
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let placed: Value = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(
            &json!({"destination": "+393201234567", "source_language": "es",
                      "target_language": "it"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let room = placed["room"].as_str().unwrap().to_string();
    let call = Uuid::parse_str(placed["call_id"].as_str().unwrap()).unwrap();

    // Knowing the room's name is not enough, signed in or not.
    let (stranger, stranger_jwt) = user(&srv).await;
    make_org(&srv, stranger, "owner").await;
    for who in [None, Some(stranger_jwt.as_str())] {
        let (first, _ws) = join_ws(&srv, &room, who).await;
        assert_eq!(first["code"], "not_a_member", "{first}");
    }

    // The operator gets in with an empty personal wallet: the organisation is paying.
    let (first, ws) = join_ws(&srv, &room, Some(&jwt)).await;
    assert_eq!(first["type"], "room_joined", "{first}");
    assert_eq!(
        first["peers"].as_array().unwrap().len(),
        1,
        "the telephone: {first}"
    );
    let personal: i64 =
        sqlx::query_scalar("SELECT count(*) FROM usage_sessions WHERE user_id = $1")
            .bind(owner)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(personal, 0, "no personal meter is opened for a phone call");
    // Over is over, for whoever is still inside and for whoever still has the name.
    let mut ws = ws;
    sqlx::query("UPDATE voip_calls SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    let (first, _ws) = join_ws(&srv, &room, Some(&jwt)).await;
    assert_eq!(first["code"], "call_ended", "{first}");
    {
        use futures::StreamExt;
        let mut told = false;
        let closed = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while let Some(Ok(m)) = ws.next().await {
                told |= m.to_text().is_ok_and(|t| t.contains("phone_call_ended"));
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "the room outlived the call that paid for it"
        );
        assert!(told, "and said why");
    }

    // A room that merely looks like one is an ordinary room.
    let (first, _ws) = join_ws(&srv, &format!("ph-{}", Uuid::new_v4().simple()), None).await;
    assert_eq!(first["type"], "room_joined", "{first}");
}

// ---- the carrier's own price ----------------------------------------------

#[tokio::test]
async fn a_reconciled_call_teaches_the_next_quote_its_price_and_drops_the_stale_margin() {
    // Production's windows: fresh for 30 days, used with a margin up to 180.
    let mut voip = VoipConfig::test_default();
    voip.rate_max_age_secs = 30 * 86_400;
    voip.rate_stale_max_age_secs = 180 * 86_400;
    let Some(srv) = setup_with_voip(Some(voip)).await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    // A prefix of its own, on a deck row 99 days old: used, with the 25% safety margin.
    let sub = format!("{:04}", rand_suffix() % 10_000);
    let prefix = format!("39345{sub}");
    let to = format!("+{prefix}123");
    sqlx::query(
        "INSERT INTO voip_rates (provider, prefix, description, cost_per_minute, fetched_at)
         VALUES ('mock', $1, 'IT test', 0.0211, now() - interval '99 days')
         ON CONFLICT (provider, prefix, origination) DO UPDATE
            SET cost_per_minute = 0.0211, fetched_at = now() - interval '99 days'",
    )
    .bind(&prefix)
    .execute(&srv.pool)
    .await
    .unwrap();
    let quote = || async {
        let r: Value = client()
            .post(format!(
                "{}/api/business/organizations/{org}/voip/quote",
                base(&srv)
            ))
            .bearer_auth(&jwt)
            .json(&json!({"destination": to}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        r
    };
    let before = quote().await;
    assert_eq!(before["rate_stale"], true, "{before}");

    let res = client()
        .post(dial_url(&srv, org))
        .bearer_auth(&jwt)
        .json(&json!({"destination": to, "source_language": "es", "target_language": "it"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let call = Uuid::parse_str(
        res.json::<Value>().await.unwrap()["call_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let leg: String = sqlx::query_scalar(
        "UPDATE voip_calls SET status = 'completed', ended_at = now(), duration_seconds = 31,
                customer_charge_usd = 0.08 WHERE id = $1 RETURNING provider_leg_ids[1]",
    )
    .bind(call)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    let leg = LegId::new(leg);
    let provider = srv.provider.clone().unwrap();
    let d = |s: &str| Decimal::from_str_exact(s).unwrap();
    provider.set_cdr(
        &leg,
        voxtranslate_server::telephony::Cdr {
            leg_id: leg.clone(),
            billed_seconds: 31,
            cost: d("0.0103"),
            rate_per_minute: Some(d("0.02")),
            codec: None,
            hangup_cause: None,
        },
    );
    voxtranslate_server::voip::cost::reconcile_costs(
        &srv.pool,
        provider.as_ref(),
        &srv.state.config,
        200,
    )
    .await
    .unwrap();

    let (status, carrier, total, billed): (String, Decimal, Decimal, i32) = sqlx::query_as(
        "SELECT provider_cost_status, actual_provider_cost_usd, provider_cost_total_usd, billed_sec
           FROM voip_calls WHERE id = $1",
    )
    .bind(call)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), carrier, billed),
        ("reconciled", d("0.0103"), 31)
    );
    assert!(total > carrier, "translation is part of what the call cost");

    // The next quote stands on what the carrier charged this morning, not on September.
    let after = quote().await;
    assert_eq!(after["rate_stale"], false, "{after}");
    let price = |q: &Value| d(q["price_per_minute"].as_str().unwrap());
    assert!(price(&after) < price(&before), "{before} -> {after}");
    // And none of it is shown to the customer.
    let detail: Value = client()
        .get(format!("{}/{call}", dial_url(&srv, org)))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["cost_status"], "final");
    for k in [
        "provider_cost_quote",
        "provider_cost_total_usd",
        "destination_margin",
        "provider_rate_per_min",
    ] {
        assert!(detail.get(k).is_none(), "{k} must stay server-side");
    }
}

#[tokio::test]
async fn being_called_never_sets_the_price_of_calling_and_an_old_verdict_is_revisited() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let provider = srv.provider.clone().unwrap();
    let d = |s: &str| Decimal::from_str_exact(s).unwrap();
    let prefix = format!("39346{:04}", rand_suffix() % 10_000);
    sqlx::query(
        "INSERT INTO voip_rates (provider, prefix, description, cost_per_minute, fetched_at)
         VALUES ('mock', $1, 'IT test', 0.004, now() - interval '2 days')
         ON CONFLICT (provider, prefix, origination) DO NOTHING",
    )
    .bind(&prefix)
    .execute(&srv.pool)
    .await
    .unwrap();
    for direction in ["inbound", "outbound"] {
        let call = make_call(&srv, org, owner).await;
        let leg = LegId::new(format!("leg-{call}"));
        // As an older server left it, after the migration had already cleared it.
        sqlx::query(
            "UPDATE voip_calls SET direction = $2, recipient_e164 = $3, ended_at = now(),
                    duration_seconds = 60, customer_charge_usd = 1, provider_leg_ids = ARRAY[$4],
                    provider_cost_status = 'unavailable',
                    provider_cost_reason = 'provider_cost_not_exposed'
              WHERE id = $1",
        )
        .bind(call)
        .bind(direction)
        .bind(format!("+{prefix}123"))
        .bind(leg.as_str())
        .execute(&srv.pool)
        .await
        .unwrap();
        provider.set_cdr(
            &leg,
            voxtranslate_server::telephony::Cdr {
                leg_id: leg.clone(),
                billed_seconds: 60,
                cost: d("0.0035"),
                rate_per_minute: Some(d("0.0035")),
                codec: None,
                hangup_cause: None,
            },
        );
        voxtranslate_server::voip::cost::reconcile_costs(
            &srv.pool,
            provider.as_ref(),
            &srv.state.config,
            20,
        )
        .await
        .unwrap();
        assert_eq!(
            call_field(&srv, call, "provider_cost_status")
                .await
                .as_deref(),
            Some("reconciled"),
            "{direction}"
        );
        let learned: i64 =
            sqlx::query_scalar("SELECT count(*) FROM voip_rate_observations WHERE prefix = $1")
                .bind(&prefix)
                .fetch_one(&srv.pool)
                .await
                .unwrap();
        assert_eq!(learned, i64::from(direction == "outbound"), "{direction}");
    }
}

// ---- recording: honest before the call, complete after it -----------------

async fn dial_recorded(srv: &Server, org: Uuid, jwt: &str) -> (StatusCode, Value) {
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&json!({
            "destination": "+393201234567", "source_language": "es", "target_language": "it",
            "record": true, "transcribe": true,
        }))
        .send()
        .await
        .unwrap();
    let status = res.status();
    (status, res.json().await.unwrap_or_default())
}

async fn call_field(srv: &Server, call: Uuid, column: &str) -> Option<String> {
    sqlx::query_scalar(&format!("SELECT {column} FROM voip_calls WHERE id = $1"))
        .bind(call)
        .fetch_one(&srv.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_recording_that_cannot_be_made_is_refused_before_the_phone_rings() {
    // The 2026-12-22 call: Record ticked, consent given, and "not available" afterwards.
    let srv = srv!(); // this deployment has recording switched off
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let settings: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        settings["capture_available"],
        json!({"recording": false, "transcription": true})
    );

    let (status, body) = dial_recorded(&srv, org, &jwt).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "recording_unavailable_organization");
    allow_recording(&srv, org).await;
    let (status, body) = dial_recorded(&srv, org, &jwt).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "recording_unavailable_deployment");
    let calls: i64 = sqlx::query_scalar("SELECT count(*) FROM voip_calls WHERE org_id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(calls, 0, "nothing was dialled and nothing was held");
}

#[tokio::test]
async fn a_recording_whose_notice_was_lost_is_found_and_one_that_never_existed_says_so() {
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    allow_recording(&srv, org).await;
    let provider = srv.provider.clone().unwrap();

    let mut calls = Vec::new();
    for _ in 0..2 {
        let (status, body) = dial_recorded(&srv, org, &jwt).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let call = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();
        let leg = LegId::new(
            sqlx::query_scalar::<_, String>(
                "SELECT provider_leg_ids[1] FROM voip_calls WHERE id = $1",
            )
            .bind(call)
            .fetch_one(&srv.pool)
            .await
            .unwrap(),
        );
        post_event(&srv, call, &leg, "answered", None).await;
        post_event(&srv, call, &leg, "dtmf", Some('1')).await;
        assert_eq!(
            call_field(&srv, call, "recording_status").await.as_deref(),
            Some("recording")
        );
        sqlx::query(
            "UPDATE voip_calls SET status = 'completed', ended_at = now() - interval '11 minutes'
              WHERE id = $1",
        )
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
        calls.push((call, leg));
    }
    let settle = || async {
        voxtranslate_server::voip::capture::settle_recordings(&srv.pool, provider.as_ref(), 100)
            .await
            .unwrap()
    };

    // A provider that cannot answer is not a provider that said no.
    provider.hold_recording(calls[0].1.as_str(), "rec-lost");
    provider.fail_recording_lookups(voxtranslate_server::telephony::ProviderError::Unavailable {
        detail: "down".into(),
    });
    settle().await;
    assert_eq!(
        call_field(&srv, calls[0].0, "recording_status")
            .await
            .as_deref(),
        Some("recording")
    );

    provider.recover_recording_lookups();
    settle().await;
    assert_eq!(
        call_field(&srv, calls[0].0, "recording_status")
            .await
            .as_deref(),
        Some("saved")
    );
    assert_eq!(
        call_field(&srv, calls[1].0, "recording_status")
            .await
            .as_deref(),
        Some("failed")
    );
    assert_eq!(
        call_field(&srv, calls[1].0, "recording_error")
            .await
            .as_deref(),
        Some("not_delivered")
    );

    // And the found one plays: a link, for the person who made the call.
    let r = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{}/recording",
            base(&srv),
            calls[0].0
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let link: Value = r.json().await.unwrap();
    assert!(link["url"].as_str().unwrap().contains("rec-lost"), "{link}");
}

#[tokio::test]
async fn a_capture_the_recipient_refused_says_that_and_not_that_no_reason_was_recorded() {
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    allow_recording(&srv, org).await;
    let (_, body) = dial_recorded(&srv, org, &jwt).await;
    let call = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();
    let leg = LegId::new(
        sqlx::query_scalar::<_, String>("SELECT provider_leg_ids[1] FROM voip_calls WHERE id = $1")
            .bind(call)
            .fetch_one(&srv.pool)
            .await
            .unwrap(),
    );
    post_event(&srv, call, &leg, "answered", None).await;
    post_event(&srv, call, &leg, "dtmf", Some('2')).await;
    for (status, reason) in [
        ("recording_status", "recording_reason"),
        ("transcription_status", "transcription_reason"),
    ] {
        assert_eq!(
            call_field(&srv, call, status).await.as_deref(),
            Some("none")
        );
        assert_eq!(
            call_field(&srv, call, reason).await.as_deref(),
            Some("consent_declined")
        );
    }
}

#[tokio::test]
async fn a_failed_transcript_is_rebuilt_from_the_recording_but_only_with_consent() {
    use voxtranslate_server::voip::capture;
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let call = make_call(&srv, org, owner).await;
    let set = |sql: &'static str| {
        let pool = srv.pool.clone();
        async move {
            sqlx::query(sql).bind(call).execute(&pool).await.unwrap();
        }
    };
    set(
        "UPDATE voip_calls SET ended_at = now(), transcription_status = 'failed',
                transcription_reason = 'no_speech_captured', recording_status = 'saved',
                provider_recording_id = 'rec-9' WHERE id = $1",
    )
    .await;
    // The recipient's yes covered a recording, not a transcript.
    assert_eq!(
        capture::begin_retranscription(&srv.pool, call)
            .await
            .unwrap(),
        Err(capture::RetryRefusal::NotConsented)
    );
    set("UPDATE voip_calls SET transcription_started_at = now() WHERE id = $1").await;
    assert_eq!(
        capture::begin_retranscription(&srv.pool, call)
            .await
            .unwrap(),
        Ok("rec-9".to_string())
    );
    // Taken: a second press finds nothing to do.
    assert_eq!(
        capture::begin_retranscription(&srv.pool, call)
            .await
            .unwrap(),
        Err(capture::RetryRefusal::NothingToRetry)
    );

    let mut state = srv.state.clone();
    state.transcripts = Some(voxtranslate_server::transcripts::TranscriptService::new(
        srv.pool.clone(),
    ));
    let heard = voxtranslate_server::deepgram::DiarizedTranscript {
        utterances: vec![voxtranslate_server::deepgram::DiarizedUtterance {
            speaker: 0,
            text: "arrivederci".into(),
            start_ms: 4_000,
            end_ms: 5_000,
        }],
        language: Some("it".into()),
        duration_seconds: Some(6.0),
    };
    capture::store_utterances(&state, call, &heard)
        .await
        .unwrap();
    assert_eq!(
        call_field(&srv, call, "transcription_status")
            .await
            .as_deref(),
        Some("ready")
    );
    let said: String = sqlx::query_scalar(
        "SELECT te.original_text FROM transcript_events te
           JOIN voip_calls c ON c.session_id = te.session_id WHERE c.id = $1",
    )
    .bind(call)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(said, "arrivederci");
}

// ---- every analysis ends, and each half on its own (078) ------------------

/// A finished call that asked for both halves, with something said in it.
async fn analysed_call(srv: &Server, org: Uuid, owner: Uuid, minutes_ago: i32) -> (Uuid, Uuid) {
    let call = make_call(srv, org, owner).await;
    let session: Uuid = sqlx::query_scalar(
        "UPDATE voip_calls SET status = 'completed', ai_analysis_requested = TRUE,
                ai_summary_requested = TRUE, ai_sentiment_requested = TRUE,
                transcription_status = 'ready', ended_at = now() - make_interval(mins => $2)
          WHERE id = $1 RETURNING session_id",
    )
    .bind(call)
    .bind(minutes_ago)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transcript_events (session_id, event_type, speaker_peer_id, speaker_name,
                                        original_text, original_lang, translations, ts)
         VALUES ($1, 'speech', 'p1', 'Phone', 'ciao', 'it', '{}'::jsonb, now())",
    )
    .bind(session)
    .execute(&srv.pool)
    .await
    .unwrap();
    (call, session)
}

async fn ai_task(srv: &Server, call: Uuid, feature: &str) -> (String, Option<String>, i32) {
    sqlx::query_as(
        "SELECT status, error, attempts FROM voip_ai_tasks WHERE call_id = $1 AND feature = $2",
    )
    .bind(call)
    .bind(feature)
    .fetch_one(&srv.pool)
    .await
    .unwrap()
}

/// Put a half in `running` with the job it would have, as the sweep leaves it.
async fn running(
    srv: &Server,
    call: Uuid,
    feature: &str,
    attempts: i32,
    job: Option<(&str, &str)>,
) {
    sqlx::query(
        "INSERT INTO voip_ai_tasks (call_id, feature, status, attempts, started_at)
         VALUES ($1, $2, 'running', $3, now() - interval '10 minutes')
         ON CONFLICT (call_id, feature) DO UPDATE
            SET status = 'running', attempts = $3, started_at = now() - interval '10 minutes'",
    )
    .bind(call)
    .bind(feature)
    .bind(attempts)
    .execute(&srv.pool)
    .await
    .unwrap();
    if let Some((status, error)) = job {
        sqlx::query(
            "INSERT INTO ai_jobs (session_id, user_id, feature, params_key, status, error, updated_at)
             SELECT session_id, user_id, $2, 'k', $3, NULLIF($4, ''), now() - interval '5 minutes'
               FROM voip_calls WHERE id = $1
             ON CONFLICT (session_id, feature, params_key) DO UPDATE
                SET status = $3, error = NULLIF($4, ''), updated_at = now() - interval '5 minutes'",
        )
        .bind(call)
        .bind(feature)
        .bind(status)
        .bind(error)
        .execute(&srv.pool)
        .await
        .unwrap();
    }
}

async fn settle_ai(srv: &Server) {
    voxtranslate_server::voip::analysis::settle_ai_tasks(&srv.pool, 500)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_analysis_whose_process_died_is_retried_then_reported_never_left_running() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (call, _) = analysed_call(&srv, org, owner, 5).await;

    // A deploy killed the job mid-run: still `pending`, heartbeat long gone.
    running(&srv, call, "report", 1, Some(("pending", ""))).await;
    // And one that was marked running but never got a job at all.
    running(&srv, call, "sentiment", 1, None).await;
    settle_ai(&srv).await;
    for f in ["report", "sentiment"] {
        let (status, error, _) = ai_task(&srv, call, f).await;
        assert_eq!(
            (status.as_str(), error.as_deref()),
            ("waiting", Some("interrupted")),
            "{f}"
        );
    }
    // Charged, then killed before the result was stored: running it again would charge again.
    sqlx::query(
        "INSERT INTO credit_transactions (user_id, amount, kind, balance_after, feature, session_id)
         SELECT user_id, -0.05, 'ai_sentiment', 0, 'ai_sentiment', session_id
           FROM voip_calls WHERE id = $1",
    )
    .bind(call)
    .execute(&srv.pool)
    .await
    .unwrap();
    running(&srv, call, "sentiment", 1, None).await;
    settle_ai(&srv).await;
    let (status, error, _) = ai_task(&srv, call, "sentiment").await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("failed", Some("result_not_saved"))
    );
    // Out of attempts: it ends, with its reason.
    running(&srv, call, "report", 3, Some(("pending", ""))).await;
    settle_ai(&srv).await;
    let (status, error, _) = ai_task(&srv, call, "report").await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("failed", Some("interrupted"))
    );
}

#[tokio::test]
async fn a_failed_half_never_reruns_the_half_that_already_exists() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (call, session) = analysed_call(&srv, org, owner, 5).await;
    sqlx::query(
        "INSERT INTO session_reports (session_id, user_id, format, lang, markdown, model, cost)
         VALUES ($1, $2, 'structured', 'it', '# ok', 'm', 0)",
    )
    .bind(session)
    .bind(owner)
    .execute(&srv.pool)
    .await
    .unwrap();
    running(&srv, call, "report", 1, Some(("done", ""))).await;
    running(&srv, call, "sentiment", 1, Some(("failed", "groq"))).await;
    settle_ai(&srv).await;
    assert_eq!(ai_task(&srv, call, "report").await.0, "ready");
    assert_eq!(ai_task(&srv, call, "sentiment").await.0, "waiting");

    // Not worth retrying: reported at once.
    running(
        &srv,
        call,
        "sentiment",
        1,
        Some(("failed", "insufficient_credits")),
    )
    .await;
    settle_ai(&srv).await;
    let (status, error, _) = ai_task(&srv, call, "sentiment").await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("failed", Some("insufficient_credits"))
    );

    // The page can say exactly that, and the caller can ask again — for the failed half only.
    let url = format!(
        "{}/api/business/organizations/{org}/voip/calls/{call}",
        base(&srv)
    );
    let d: Value = client()
        .get(&url)
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["ai_tasks"]["report"]["status"], "ready", "{d}");
    assert_eq!(d["ai_tasks"]["sentiment"]["error"], "insufficient_credits");
    let r = client()
        .post(format!("{url}/ai/retry"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(ai_task(&srv, call, "sentiment").await.0, "waiting");
    assert_eq!(
        ai_task(&srv, call, "report").await.0,
        "ready",
        "never charged again"
    );
    let r = client()
        .post(format!("{url}/ai/retry"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT, "nothing left to retry");

    // An administrator cannot spend the caller's balance.
    let (admin, admin_jwt) = user(&srv).await;
    add_member(&srv, org, admin, "admin").await;
    let r = client()
        .post(format!("{url}/ai/retry"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_analysis_with_nothing_to_analyse_ends_as_soon_as_the_transcript_does() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (call, _) = analysed_call(&srv, org, owner, 3).await;
    sqlx::query("UPDATE voip_calls SET transcription_status = 'failed' WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    settle_ai(&srv).await;
    let (status, error, _) = ai_task(&srv, call, "report").await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("failed", Some("no_transcript"))
    );
    // The words turn up after all.
    sqlx::query("UPDATE voip_calls SET transcription_status = 'ready' WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    settle_ai(&srv).await;
    assert_eq!(ai_task(&srv, call, "report").await.0, "waiting");
}

// ---- sentiment enqueued alongside the report (fixed 1.58.5) ---------------

#[tokio::test]
async fn the_sweep_also_queues_the_text_only_sentiment_analysis_the_caller_asked_for() {
    // Owner decision (1.58.5): the "AI summary + sentiment" checkbox must produce BOTH.
    // Before this fix, `enqueue_ai_analysis` only ever claimed the "report" job — the
    // sentiment half of the same tick was silently dropped, so the checkbox lied about
    // half of what it promised. This reuses the exact billing function the manual
    // `POST /api/sessions/{id}/sentiment` endpoint uses (`ai::sentiment::sentiment_cost`
    // + its background body) rather than a second pricing path, and it is TEXT-only —
    // `enqueue_ai_analysis` exports the transcript's text (`TranscriptExport`), the same
    // export the report job reads; neither ever touches audio (AI Act constraint).
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
            "transcribe": true,
            "ai_analysis": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();
    let session_id = Uuid::parse_str(body["session_id"].as_str().unwrap()).unwrap();

    // Finish the call and give it something to say, same as the report-only test above.
    sqlx::query("UPDATE voip_calls SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(call_id)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE call_sessions SET ended_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO transcript_events (session_id, event_type, speaker_peer_id, speaker_name,
                                        original_text, original_lang, translations, ts)
         VALUES ($1, 'speech', 'p1', 'Caller', 'ciao', 'it', '{}'::jsonb, now())",
    )
    .bind(session_id)
    .execute(&srv.pool)
    .await
    .unwrap();

    let mut state = AppState::new(Config::test_with_billing(
        &voxtranslate_server::db::test_database_url().expect("DATABASE_URL"),
        SECRET,
        0.0,
    ));
    state.pool = Some(srv.pool.clone());
    state.transcripts = Some(voxtranslate_server::transcripts::TranscriptService::new(
        srv.pool.clone(),
    ));

    voxtranslate_server::voip::analysis::enqueue_ai_analysis(&state, 50)
        .await
        .unwrap();

    // `claim()` inserts its `ai_jobs` row synchronously (before the background task even
    // starts), so this proves both jobs were actually requested — independent of whether
    // the background Groq call itself later succeeds (this `state` has no Groq/billing
    // wired, exactly like the report-only test above; that failure is async and unrelated
    // to what this test is pinning: that the sweep asked for both).
    let features: Vec<String> =
        sqlx::query_scalar("SELECT feature FROM ai_jobs WHERE session_id = $1 ORDER BY feature")
            .bind(session_id)
            .fetch_all(&srv.pool)
            .await
            .unwrap();
    assert_eq!(
        features,
        vec!["report".to_string(), "sentiment".to_string()],
        "the sweep must enqueue both jobs from the same ai_analysis tick"
    );

    // Idempotent: a second sweep tick (the sweep runs every minute forever) must not
    // enqueue a second sentiment job either — same one-time gate the report job relies on.
    voxtranslate_server::voip::analysis::enqueue_ai_analysis(&state, 50)
        .await
        .unwrap();
    let sentiment_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ai_jobs WHERE session_id = $1 AND feature = 'sentiment'",
    )
    .bind(session_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(
        sentiment_jobs, 1,
        "a re-run of the sweep must not double-charge"
    );
}

// ---- org access to a phone call's report/sentiment (fixed 1.58.5) --------
//
// Phone calls never populate `session_participants` — there is no WebSocket join to
// record; the ASR/TTS bridge runs on the carrier leg (spec 0111). `session_gate`
// (api.rs) is the sole guard on `/api/sessions/{id}/report` and `/sentiment`, and it
// used to be "was this user a participant" ONLY — so for a `kind = 'phone'` session
// that refused literally everyone, including the org member who placed the call and
// paid for the analysis. `TranscriptService::access` now also admits any member of the
// call's own org for a phone session specifically (never for a meeting/webinar room).

#[tokio::test]
async fn a_phone_calls_report_and_sentiment_follow_the_same_scope_as_the_call_itself() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    // A plain member places the call; neither they nor anyone else is a
    // `session_participants` row, since nothing ever inserts one for a phone call.
    let (dialler, dialler_jwt) = user(&srv).await;
    add_member(&srv, org, dialler, "member").await;
    let call = make_call(&srv, org, dialler).await;
    let session_id: Uuid = sqlx::query_scalar("SELECT session_id FROM voip_calls WHERE id = $1")
        .bind(call)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let (admin, admin_jwt) = user(&srv).await;
    add_member(&srv, org, admin, "admin").await;
    let (colleague, colleague_jwt) = user(&srv).await;
    add_member(&srv, org, colleague, "member").await;

    // Same rule as `GET …/voip/calls/{id}` and its recording: admins/owners see every
    // call of the org, a plain member only the calls they placed themselves.
    for (who, tok, expected) in [
        ("owner", &jwt, StatusCode::OK),
        ("admin", &admin_jwt, StatusCode::OK),
        ("dialler", &dialler_jwt, StatusCode::OK),
        ("colleague", &colleague_jwt, StatusCode::FORBIDDEN),
    ] {
        for endpoint in ["report", "sentiment"] {
            let res = client()
                .get(format!(
                    "{}/api/sessions/{session_id}/{endpoint}",
                    base(&srv)
                ))
                .bearer_auth(tok)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), expected, "{who}/{endpoint}");
            if expected == StatusCode::OK {
                let body: Value = res.json().await.unwrap();
                // Nothing was ever generated in this test — still the documented
                // "200 + null" shape.
                assert!(body.is_null(), "{who}/{endpoint}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn a_member_of_another_org_still_cannot_read_a_phone_calls_report_or_sentiment() {
    let srv = srv!();
    let (owner_a, _) = user(&srv).await;
    let org_a = make_org(&srv, owner_a, "owner").await;
    let call = make_call(&srv, org_a, owner_a).await;
    let session_id: Uuid = sqlx::query_scalar("SELECT session_id FROM voip_calls WHERE id = $1")
        .bind(call)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    // A real user with a real org of their own — just not THIS call's org.
    let (owner_b, _) = user(&srv).await;
    let org_b = make_org(&srv, owner_b, "owner").await;
    let (stranger, stranger_jwt) = user(&srv).await;
    add_member(&srv, org_b, stranger, "member").await;

    for endpoint in ["report", "sentiment"] {
        let res = client()
            .get(format!(
                "{}/api/sessions/{session_id}/{endpoint}",
                base(&srv)
            ))
            .bearer_auth(&stranger_jwt)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{endpoint}");
    }
}

/// Count audit rows for an action, WAITING for them rather than assuming they landed.
///
/// `log_audit_event` is `tokio::spawn`-ed and documents itself as "asynchronously and
/// best-effort" — a caller is deliberately never made to wait on an audit write. So the
/// handler's response can, and does, arrive before the row is committed. Reading once
/// straight after the response tests the scheduler, not the contract: it passed on a
/// developer machine for two days and failed the first time it ran on a loaded CI runner
/// under coverage instrumentation.
///
/// The contract is "the invitation IS audited", not "it is audited before the response
/// byte". This waits for the former and still fails, in bounded time, if the row never
/// comes.
async fn audited(srv: &Server, org: Uuid, action: &str) -> i64 {
    for _ in 0..50 {
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE org_id = $1 AND action = $2")
                .bind(org)
                .bind(action)
                .fetch_one(&srv.pool)
                .await
                .unwrap();
        if n > 0 {
            return n;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    0
}

/// A server with video switched on. The default is off, so most tests never see it.
async fn setup_with_video() -> Option<Server> {
    let mut voip = VoipConfig::test_default();
    voip.video_enabled = true;
    setup_with_voip(Some(voip)).await
}

#[tokio::test]
async fn a_video_invite_never_carries_the_room_in_the_clear() {
    // D9. The recipient is on a telephone, so the upgrade is a link into the room the call
    // is already happening in. The link must be a signed, short-lived ticket rather than
    // the room code, because an invitation gets forwarded and a room code has no expiry.
    let Some(srv) = setup_with_video().await else {
        eprintln!("skipping: no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = body["call_id"].as_str().unwrap().to_string();
    let room = body["room"].as_str().unwrap().to_string();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}/video-invite",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let invite: Value = res.json().await.unwrap();
    let url = invite["url"].as_str().expect("an invitation url");

    assert!(
        !url.contains(&room),
        "the room leaked into a link meant to be forwarded: {url}"
    );
    assert!(url.contains("/api/voip/video/"));
    assert!(
        invite["expires_at"].is_string(),
        "an invitation with no stated expiry is one nobody can reason about"
    );

    // Redeeming it sends the recipient to the room — and only then. Redirects are not
    // followed here: the point of the assertion is WHERE it sends them, and a client that
    // follows the hop reports only that the app answered.
    let ticket = url.rsplit('/').next().unwrap();
    let res = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("{}/api/voip/video/{ticket}", base(&srv)))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        location.ends_with(&format!("/?room={room}")),
        "expected the ordinary room deep link, got {location}"
    );

    // Audited: someone was invited into a conversation.
    assert!(
        audited(&srv, org, "voip.video_invite").await >= 1,
        "no audit row for an invitation that was issued"
    );
}

#[tokio::test]
async fn a_forged_or_finished_invite_yields_nothing() {
    let Some(srv) = setup_with_video().await else {
        eprintln!("skipping: no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    // Garbage: refused, and with a 404 rather than anything that confirms a call exists.
    for ticket in ["nonsense", "a.b", "..."] {
        let res = client()
            .get(format!("{}/api/voip/video/{ticket}", base(&srv)))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "accepted {ticket:?}");
    }

    // A genuine invitation for a call that has since ended.
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
        }))
        .send()
        .await
        .unwrap();
    let body: Value = res.json().await.unwrap();
    let call_id = body["call_id"].as_str().unwrap().to_string();

    let invite: Value = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}/video-invite",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = invite["url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();

    sqlx::query("UPDATE voip_calls SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(Uuid::parse_str(&call_id).unwrap())
        .execute(&srv.pool)
        .await
        .unwrap();

    // The signature is still perfectly good. What has changed is that there is nothing
    // worth joining — an invitation into a finished call puts someone alone in a room.
    let res = client()
        .get(format!("{}/api/voip/video/{ticket}", base(&srv)))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn video_stays_off_unless_it_is_switched_on() {
    // `VOIP_VIDEO_ENABLED` defaults to false, and off must mean 404 rather than a refusal
    // that confirms which calls exist.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let (call_id, _leg) = dial_and_answer(&srv, org, &jwt, "en").await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}/video-invite",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn another_orgs_call_cannot_be_invited_into() {
    // Tenancy, asserted on this route like every other: it leaks route by route.
    let Some(srv) = setup_with_video().await else {
        eprintln!("skipping: no DATABASE_URL");
        return;
    };
    let (owner_a, jwt_a) = user(&srv).await;
    let org_a = make_org(&srv, owner_a, "owner").await;
    enable_dialing(&srv, org_a, &jwt_a, 5).await;
    let body: Value = client()
        .post(format!(
            "{}/api/business/organizations/{org_a}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt_a)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let call_id = body["call_id"].as_str().unwrap().to_string();

    let (owner_b, jwt_b) = user(&srv).await;
    let org_b = make_org(&srv, owner_b, "owner").await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org_b}/voip/calls/{call_id}/video-invite",
            base(&srv)
        ))
        .bearer_auth(&jwt_b)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "a call from another org must be invisible, not merely forbidden"
    );
}

#[tokio::test]
async fn a_call_that_never_answers_gives_its_room_and_leg_back() {
    // The provider accepts the dial and then says nothing — the exact case the stall
    // reaper exists for. Marking the row failed is only half of it: the phone peer holds
    // the room's channel open, so a leg left parked costs a leg, a peer AND a room for the
    // life of the process.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": "+393201234567",
            "source_language": "it",
            "target_language": "en",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: Value = res.json().await.unwrap();
    let call_id = Uuid::parse_str(body["call_id"].as_str().unwrap()).unwrap();
    let room = body["room"]
        .as_str()
        .expect("the dial must name the room to join");

    // Without this the caller's browser has nowhere to go, and the engine translates the
    // telephone into a room with no other languages in it — silence, both directions.
    assert!(room.starts_with("ph-"), "unexpected room name {room}");

    // Age the row past the stall window, then run the reaper the way the sweep does.
    sqlx::query("UPDATE voip_calls SET started_at = now() - interval '20 minutes' WHERE id = $1")
        .bind(call_id)
        .execute(&srv.pool)
        .await
        .unwrap();

    // Run it until this call is reached. The reaper is deployment-wide and takes a bounded
    // batch, so on a shared test database another test's stalled rows can fill one pass —
    // which is the reaper working as designed, not a failure.
    for _ in 0..5 {
        let failed = voxtranslate_server::voip::webhook::fail_stalled_calls(&srv.pool, 100)
            .await
            .unwrap();
        if failed.contains(&call_id) {
            break;
        }
        if failed.is_empty() {
            break;
        }
    }

    let status: String = sqlx::query_scalar("SELECT status FROM voip_calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(status, "failed");
}

#[tokio::test]
async fn pressing_one_grants_and_only_then_does_capture_start() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;

    let row = sqlx::query(
        "SELECT consent_status, consent_received_at, disclosure_played_at,
                transcription_started_at
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(row.get::<String, _>("consent_status"), "granted");
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("consent_received_at")
        .is_some());

    let played: chrono::DateTime<chrono::Utc> = row.get("disclosure_played_at");
    let started: chrono::DateTime<chrono::Utc> = row
        .get::<Option<_>, _>("transcription_started_at")
        .expect("capture must start once consent is granted");
    assert!(
        started >= played,
        "capture started BEFORE the disclosure was played — this is the one ordering that \
         cannot be wrong, because it is what an auditor reads off the row"
    );
}

#[tokio::test]
async fn any_other_key_denies_and_the_call_continues_unrecorded() {
    // A wrong key is not an ambiguous signal to be resolved in our favour. And denial ends
    // the CAPTURE, not the call — the two people were talking, and cutting them off
    // because they did not want a transcript would be its own kind of rude.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    post_event(&srv, call_id, &leg, "dtmf", Some('7')).await;

    let row = sqlx::query(
        "SELECT consent_status, transcription_status, transcription_started_at, status
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(row.get::<String, _>("consent_status"), "denied");
    assert_eq!(
        row.get::<String, _>("transcription_status"),
        "none",
        "a denied gate must leave nothing marked as wanted, or the sweep reconsiders it"
    );
    assert!(row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("transcription_started_at")
        .is_none());
    assert_eq!(
        row.get::<String, _>("status"),
        "answered",
        "the CALL continues; only the recorder stopped"
    );

    let provider = srv.provider.clone().unwrap();
    assert!(
        !provider
            .commands()
            .iter()
            .any(|c| matches!(c, MockCommand::Hangup(l) if *l == leg)),
        "continue_unrecorded must not hang up on the recipient"
    );
}

#[tokio::test]
async fn a_second_digit_cannot_overturn_a_decision() {
    // Webhooks are redelivered, and a keypad keeps working after the gate closes. Neither
    // may turn a denial into a grant.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let (call_id, leg) = dial_and_answer(&srv, org, &jwt, "it").await;

    post_event(&srv, call_id, &leg, "dtmf", Some('7')).await;
    post_event(&srv, call_id, &leg, "dtmf", Some('1')).await;

    let status: String = sqlx::query_scalar("SELECT consent_status FROM voip_calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(
        status, "denied",
        "the first answer stands; a later key must not grant what was refused"
    );
}

// ---- the 0111 findings, closed ---------------------------------------------

#[tokio::test]
async fn a_partial_settings_write_cannot_switch_capture_on() {
    // An admin who sends `{"enabled": true}` has said nothing about transcription. The
    // canonical default is written into `OrgSettings::default_for_new_org` in the team's
    // own words: recording, transcription and AI analysis stay OFF, because "a default
    // that captures someone nobody asked is a different kind of mistake from a default
    // that refuses a call".
    //
    // Three places disagreed about it. The read path returned `false` (and
    // `an_org_with_no_settings_row_reads_as_ready_to_dial` asserts it), while
    // `#[serde(default = "yes")]` and the column default both said `TRUE`. The passing
    // test made the property look held when the write path contradicted it.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let res = client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();

    assert_eq!(body["transcription_enabled"], json!(false), "{body}");
    assert_eq!(body["recording_enabled"], json!(false), "{body}");
    assert_eq!(body["ai_analysis_enabled"], json!(false), "{body}");

    // The column default must not contradict the API either. A row created by any other
    // path — a support script, a backfill — must not arrive with capture switched on.
    let (other, _) = user(&srv).await;
    let other_org = make_org(&srv, other, "owner").await;
    sqlx::query("INSERT INTO voip_org_settings (org_id) VALUES ($1)")
        .bind(other_org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let stored: bool =
        sqlx::query_scalar("SELECT transcription_enabled FROM voip_org_settings WHERE org_id = $1")
            .bind(other_org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert!(!stored, "the column default still switches capture on");
}

#[tokio::test]
async fn a_caller_id_the_org_cannot_prove_it_owns_is_refused() {
    // The highest-stakes branch in this file, and it had no test. `resolve_caller_id`
    // says why in the code: presenting a number you cannot prove you own is illegal in
    // most of our markets. Tenancy is asserted per route because it leaks per route —
    // this is the same argument with a regulator behind it.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let (other_owner, other_jwt) = user(&srv).await;
    let other_org = make_org(&srv, other_owner, "owner").await;
    enable_dialing(&srv, other_org, &other_jwt, 5).await;

    // A number that belongs to the OTHER organisation, verified and outbound-enabled
    // there. Owning it somewhere is not owning it here.
    let theirs: String =
        sqlx::query_scalar("SELECT e164 FROM voip_numbers WHERE org_id = $1 LIMIT 1")
            .bind(other_org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();

    // One of ours, but still awaiting verification.
    let pending = format!("+39022{:07}", rand_suffix());
    sqlx::query(
        "INSERT INTO voip_numbers (org_id, provider, e164, country, outbound_enabled,
                                   verification_status)
         VALUES ($1, 'mock', $2, 'IT', TRUE, 'pending')",
    )
    .bind(org)
    .bind(&pending)
    .execute(&srv.pool)
    .await
    .unwrap();

    for (caller_id, why) in [
        (theirs.as_str(), "another org's verified number"),
        (pending.as_str(), "our own number, still pending"),
    ] {
        let res = client()
            .post(format!(
                "{}/api/business/organizations/{org}/voip/calls",
                base(&srv)
            ))
            .bearer_auth(&jwt)
            .json(&json!({
                "destination": "+390212345678",
                "source_language": "it",
                "target_language": "en",
                "caller_id": caller_id,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::FORBIDDEN,
            "presenting {why} should be refused"
        );
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], json!("caller_id_unverified"), "{body}");
    }
}

#[tokio::test]
async fn a_quote_refuses_what_a_dial_would_refuse() {
    // `quote`'s doc comment promises "the same gate as dial, so the dialer cannot show a
    // price for a call that would then be refused". Two of dial's checks were missing
    // here, so the exact failure the comment rules out was reachable on two paths: an org
    // with `require_project`, and an org with no verified number to present.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let quote = |body: Value| {
        let jwt = jwt.clone();
        let url = format!("{}/api/business/organizations/{org}/voip/quote", base(&srv));
        async move {
            client()
                .post(url)
                .bearer_auth(&jwt)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };

    // Baseline: with a project not required and a verified number seeded, it prices.
    let res = quote(json!({ "destination": "+390212345678" })).await;
    assert_eq!(res.status(), StatusCode::OK, "baseline quote should price");

    // (1) The org now requires a project, and none was named.
    sqlx::query("UPDATE voip_org_settings SET require_project = TRUE WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let res = quote(json!({ "destination": "+390212345678" })).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("project_required"), "{body}");

    sqlx::query("UPDATE voip_org_settings SET require_project = FALSE WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();

    // (2) A caller id the org cannot prove it owns — refused at quote time, not after the
    // customer has read a price and pressed Call.
    let res = quote(json!({
        "destination": "+390212345678",
        "caller_id": "+390299999999",
    }))
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("caller_id_unverified"), "{body}");
}

#[tokio::test]
async fn a_policy_refusal_carries_a_code_the_client_can_translate() {
    // `err_response` already states the rule: only the stable machine-readable code
    // crosses the boundary, because a refusal's prose would be untranslatable. These
    // paths shipped raw English as a `text/plain` body instead — which the dashboard
    // cannot even parse, so every one of them surfaced as the generic message.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let res = client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "enabled": true, "allowed_countries": ["ITALY"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], json!("invalid_country_code"), "{body}");

    let res = client()
        .put(format!(
            "{}/api/business/organizations/{org}/voip/settings",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "enabled": true,
            "consent_policy": "disabled",
            "transcription_enabled": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(
        body["error"],
        json!("consent_required_for_capture"),
        "{body}"
    );
}

// ---- contacts (spec 0114) --------------------------------------------------

/// Create a contact through the API and return its id.
async fn make_contact(srv: &Server, org: Uuid, jwt: &str, body: Value) -> (StatusCode, Value) {
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/contacts",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_contact_carries_its_numbers_and_each_number_its_own_language() {
    // The language lives on the NUMBER. A colleague who takes work calls in English on the
    // office line and Catalan on their mobile is one person, not two.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let office = format!("+3493{:07}", rand_suffix());
    let mobile = format!("+3462{:07}", rand_suffix());
    let (status, body) = make_contact(
        &srv,
        org,
        &jwt,
        json!({
            "name": "Marta Roig",
            "company": "Roig Import",
            "tags": ["supplier"],
            "numbers": [
                { "e164": office, "label": "Office", "language": "en", "is_primary": true },
                { "e164": mobile, "label": "Mobile", "language": "ca" },
            ],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let id = body["id"].as_str().expect("id").to_string();
    let detail: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/contacts/{id}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let numbers = detail["numbers"].as_array().unwrap();
    assert_eq!(numbers.len(), 2, "{detail}");
    let by_label = |l: &str| {
        numbers
            .iter()
            .find(|n| n["label"] == l)
            .unwrap_or_else(|| panic!("{l} missing: {detail}"))
    };
    assert_eq!(by_label("Office")["language"], json!("en"));
    assert_eq!(by_label("Mobile")["language"], json!("ca"));
    assert_eq!(by_label("Office")["is_primary"], json!(true));
    assert_eq!(by_label("Mobile")["is_primary"], json!(false));
}

#[tokio::test]
async fn one_number_belongs_to_one_person_per_organisation() {
    // Inbound must never have to CHOOSE whose call this is (spec 0116), so the constraint
    // lives in the database rather than in a handler that could forget.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let shared = format!("+3902{:07}", rand_suffix());

    let (first, _) = make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "First", "numbers": [{ "e164": shared }] }),
    )
    .await;
    assert_eq!(first, StatusCode::CREATED);

    let (second, body) = make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Second", "numbers": [{ "e164": shared }] }),
    )
    .await;
    assert_eq!(second, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], json!("number_already_known"), "{body}");

    // Another organisation may legitimately know the same supplier.
    let (other_owner, other_jwt) = user(&srv).await;
    let other_org = make_org(&srv, other_owner, "owner").await;
    let (elsewhere, body) = make_contact(
        &srv,
        other_org,
        &other_jwt,
        json!({ "name": "Same supplier", "numbers": [{ "e164": shared }] }),
    )
    .await;
    assert_eq!(elsewhere, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_contact_reaches_many_projects_and_appears_once_in_each() {
    // The first many-to-many involving `projects` in this schema.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let mut projects = Vec::new();
    for name in ["Alpha", "Beta"] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO projects (org_id, name, created_by) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(org)
        .bind(name)
        .bind(owner)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
        projects.push(id);
    }

    let (status, body) = make_contact(
        &srv,
        org,
        &jwt,
        json!({
            "name": "Shared",
            "numbers": [{ "e164": format!("+3902{:07}", rand_suffix()) }],
            // Linked twice on purpose: linking is idempotent (R3).
            "project_ids": [projects[0], projects[1], projects[0]],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();

    for project in &projects {
        let list: Value = client()
            .get(format!(
                "{}/api/business/organizations/{org}/voip/contacts?project_id={project}",
                base(&srv)
            ))
            .bearer_auth(&jwt)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = list["contacts"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "one row per project, not one per link: {list}"
        );
        assert_eq!(rows[0]["id"], json!(id));
    }

    // Deleting a project leaves the person, with one link fewer.
    sqlx::query("DELETE FROM projects WHERE id = $1")
        .bind(projects[0])
        .execute(&srv.pool)
        .await
        .unwrap();
    let detail: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/contacts/{id}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["projects"].as_array().unwrap().len(), 1, "{detail}");
}

#[tokio::test]
async fn contacts_are_searchable_by_the_things_people_remember() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let number = format!("+8613{:07}", rand_suffix());

    make_contact(
        &srv,
        org,
        &jwt,
        json!({
            "name": "Wei Zhang",
            "company": "Shenzhen Optics",
            "tags": ["supplier", "hardware"],
            "numbers": [{ "e164": number, "language": "zh" }],
        }),
    )
    .await;
    make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Someone Else", "numbers": [{ "e164": format!("+3902{:07}", rand_suffix()) }] }),
    )
    .await;

    let find = |query: String| {
        let jwt = jwt.clone();
        let url = format!(
            "{}/api/business/organizations/{org}/voip/contacts?{query}",
            base(&srv)
        );
        async move {
            let body: Value = client()
                .get(url)
                .bearer_auth(&jwt)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            body["contacts"].as_array().unwrap().len()
        }
    };

    assert_eq!(
        find("q=zhang".into()).await,
        1,
        "by name, case-insensitively"
    );
    assert_eq!(find("q=shenzhen".into()).await, 1, "by company");
    assert_eq!(
        find(format!("q={}", &number[4..10])).await,
        1,
        "by part of a number"
    );
    assert_eq!(find("tag=supplier".into()).await, 1, "by tag");
    assert_eq!(
        find("language=zh".into()).await,
        1,
        "by the language they speak"
    );
    assert_eq!(
        find("q=nobody".into()).await,
        0,
        "and nothing when nothing matches"
    );
}

#[tokio::test]
async fn a_number_can_be_looked_up_by_whoever_is_calling() {
    // The reverse index, made addressable. Spec 0116 answers "who is ringing?" with it,
    // and the dashboard uses it to decide whether to offer to save a number.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let known = format!("+3902{:07}", rand_suffix());
    make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Known", "numbers": [{ "e164": known, "language": "it" }] }),
    )
    .await;

    let lookup = |e164: String| {
        let jwt = jwt.clone();
        let url = format!(
            "{}/api/business/organizations/{org}/voip/contacts/lookup?e164={e164}",
            base(&srv)
        );
        async move { client().get(url).bearer_auth(&jwt).send().await.unwrap() }
    };

    let res = lookup(known.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["name"], json!("Known"));
    assert_eq!(
        body["language"],
        json!("it"),
        "the language of THAT number: {body}"
    );

    let res = lookup(format!("+3902{:07}", rand_suffix())).await;
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "an unknown number is not an error"
    );
}

#[tokio::test]
async fn deleting_a_contact_leaves_the_calls_that_were_made_to_them() {
    // A call that happened cannot un-happen, and the financial record must outlive the
    // convenience data that described it — the rule the credits ledger already follows.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (_, body) = make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Gone", "numbers": [{ "e164": format!("+3902{:07}", rand_suffix()) }] }),
    )
    .await;
    let contact = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();

    let call = make_call(&srv, org, owner).await;
    sqlx::query("UPDATE voip_calls SET contact_id = $1 WHERE id = $2")
        .bind(contact)
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();

    let res = client()
        .delete(format!(
            "{}/api/business/organizations/{org}/voip/contacts/{contact}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let still_there: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT contact_id FROM voip_calls WHERE id = $1")
            .bind(call)
            .fetch_optional(&srv.pool)
            .await
            .unwrap();
    let contact_id = still_there.expect("the call was deleted along with the contact");
    assert!(
        contact_id.is_none(),
        "the call still names a contact that is gone"
    );
}

#[tokio::test]
async fn a_non_member_cannot_read_or_write_an_orgs_address_book() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Private", "numbers": [{ "e164": format!("+3902{:07}", rand_suffix()) }] }),
    )
    .await;

    let (_outsider, outsider_jwt) = user(&srv).await;
    for path in [
        "/voip/contacts",
        "/voip/contacts/lookup?e164=%2B390212345678",
    ] {
        let res = client()
            .get(format!(
                "{}/api/business/organizations/{org}{path}",
                base(&srv)
            ))
            .bearer_auth(&outsider_jwt)
            .send()
            .await
            .unwrap();
        assert!(
            res.status() == StatusCode::FORBIDDEN || res.status() == StatusCode::NOT_FOUND,
            "an outsider got {} from {path}",
            res.status()
        );
    }
}

#[tokio::test]
async fn dialling_a_known_number_files_the_call_against_the_person() {
    // Resolved from the destination rather than asked of the caller: the number is what
    // was dialled, and who it belongs to is a fact about it.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let number = format!("+3902{:07}", rand_suffix());
    let (_, contact) = make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Known Supplier", "numbers": [{ "e164": number, "language": "it" }] }),
    )
    .await;
    let contact_id = contact["id"].as_str().unwrap().to_string();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "destination": number,
            "source_language": "en",
            "target_language": "it",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created: Value = res.json().await.unwrap();
    let call_id = created["call_id"].as_str().unwrap();

    let detail: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["contact_id"], json!(contact_id), "{detail}");
    assert_eq!(detail["contact_name"], json!("Known Supplier"), "{detail}");
}

// ---- numbers (spec 0115) ---------------------------------------------------

/// Search, then buy the first offer. The realistic flow, and the one that keeps each run's
/// numbers distinct: `voip_numbers.e164` is UNIQUE across the install, so a test that
/// hardcodes a number passes once and collides for ever after.
async fn first_offer(srv: &Server, org: Uuid, jwt: &str) -> Value {
    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/numbers/search?country=IT&area_code=02&limit=3",
            base(srv)
        ))
        .bearer_auth(jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["offers"][0].clone()
}

#[tokio::test]
async fn searching_for_a_number_shows_what_the_customer_would_pay() {
    // Never the provider's cost. The markup is applied once, at the edge, by
    // `NumberMarkupPolicy` — a provider adapter that applied it would be a second place
    // for the policy to live.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/numbers/search?country=IT&area_code=02&limit=3",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let offers = body["offers"].as_array().expect("offers");
    assert_eq!(offers.len(), 3, "{body}");

    // The mock sells at 1.35/month and 1.00 setup; the default markup is 25%, a 20% margin.
    // 1.35 and 1.00 at the mock, plus 25%: the value, not a particular way of
    // spelling it.
    let money = |v: &Value| Decimal::from_str_exact(v.as_str().unwrap()).unwrap();
    assert_eq!(
        money(&offers[0]["monthly"]),
        Decimal::from_str_exact("1.6875").unwrap(),
        "{body}"
    );
    assert_eq!(
        money(&offers[0]["setup"]),
        Decimal::from_str_exact("1.25").unwrap(),
        "{body}"
    );

    // What is charged at purchase is shown as one figure, summed in decimal on the server.
    assert_eq!(
        money(&offers[0]["total_due_now"]),
        Decimal::from_str_exact("2.9375").unwrap(),
        "first month plus set-up: {body}"
    );

    let raw = body.to_string();
    assert!(
        !raw.contains("1.35") && !raw.contains("provider_cost"),
        "the provider's own cost reached the client: {raw}"
    );

    // One of the offers needs paperwork, and says so rather than being quietly omitted.
    assert!(
        offers
            .iter()
            .any(|o| !o["regulatory_requirement"].is_null()),
        "no offer reported a regulatory requirement: {body}"
    );
}

#[tokio::test]
async fn the_same_purchase_key_buys_one_number_and_charges_once() {
    // The retry this protects against is not hypothetical: a timeout after the order was
    // accepted, retried by a client, buys a number the customer then pays for monthly.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let key = format!("key-{}", Uuid::new_v4());
    let e164 = first_offer(&srv, org, &jwt).await["e164"]
        .as_str()
        .unwrap()
        .to_string();

    let buy = |key: String| {
        let e164 = e164.clone();
        let jwt = jwt.clone();
        let url = format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        );
        async move {
            client()
                .post(url)
                .bearer_auth(&jwt)
                .json(&json!({
                    "e164": e164,
                    "country": "IT",
                    "area_code": "02",
                    "purchase_key": key,
                }))
                .send()
                .await
                .unwrap()
        }
    };

    let first = buy(key.clone()).await;
    let status = first.status();
    let created: Value = first.json().await.unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["status"], json!("active"), "{created}");

    let second = buy(key.clone()).await;
    assert_eq!(
        second.status(),
        StatusCode::OK,
        "a repeat of the same key should return the number, not buy another"
    );

    let (rows, charges): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM voip_numbers WHERE org_id = $1),
                (SELECT count(*) FROM organization_credits_transactions
                  WHERE org_id = $1 AND type = 'voip_number_purchase')",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "two numbers were bought");
    assert_eq!(charges, 1, "the customer was charged twice");
}

#[tokio::test]
async fn a_purchase_that_fails_at_the_carrier_charges_nothing() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let before: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    srv.provider
        .as_ref()
        .expect("mock")
        .fail_next_purchase(ProviderError::Unavailable {
            detail: "carrier said no".into(),
        });

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "e164": first_offer(&srv, org, &jwt).await["e164"],
            "country": "IT",
            "area_code": "02",
            "purchase_key": format!("key-{}", Uuid::new_v4()),
        }))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_server_error() || res.status().is_client_error());

    let after: i32 = sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "credits moved for a number that was never bought"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM voip_numbers WHERE org_id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a row survived a failed purchase");
}

#[tokio::test]
async fn a_bought_number_remembers_what_it_cost_and_what_we_charged() {
    // Spec 0111 R27, and a number renews for years: an invoice from eighteen months ago
    // must never be recomputed at today's markup.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "e164": first_offer(&srv, org, &jwt).await["e164"],
            "country": "IT",
            "area_code": "02",
            "purchase_key": format!("key-{}", Uuid::new_v4()),
        }))
        .send()
        .await
        .unwrap();

    let row: (
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT provider_monthly_usd, markup_rate, customer_monthly_usd, next_renewal_at
             FROM voip_numbers WHERE org_id = $1",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(row.0, Some(Decimal::from_str_exact("1.350000").unwrap()));
    assert_eq!(row.1, Some(Decimal::from_str_exact("0.2500").unwrap()));
    assert_eq!(row.2, Some(Decimal::from_str_exact("1.687500").unwrap()));
    assert!(
        row.3.is_some(),
        "a number with no renewal date never renews"
    );
}

#[tokio::test]
async fn buying_verifying_and_releasing_are_admin_actions() {
    // R7. A plain member may look; spending the organisation's money is not looking.
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;

    let search = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/numbers/search?country=IT",
            base(&srv)
        ))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(search.status(), StatusCode::OK, "a member may look");

    let buy = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&member_jwt)
        .json(&json!({
            "e164": first_offer(&srv, org, &member_jwt).await["e164"],
            "country": "IT",
            "purchase_key": format!("key-{}", Uuid::new_v4()),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        buy.status(),
        StatusCode::FORBIDDEN,
        "a member bought a number"
    );
}

#[tokio::test]
async fn a_verification_starts_pending_and_no_number_is_presentable_until_it_passes() {
    // The rule with a regulator behind it: presenting a number you cannot prove you own is
    // illegal in most of our markets.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let e164 = format!("+3902{:07}", rand_suffix());
    sqlx::query(
        "INSERT INTO voip_numbers (org_id, provider, e164, country, outbound_enabled,
                                   verification_status, status)
         VALUES ($1, 'mock', $2, 'IT', TRUE, 'pending', 'active')",
    )
    .bind(org)
    .bind(&e164)
    .execute(&srv.pool)
    .await
    .unwrap();

    let id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&e164)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers/{id}/verify",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["verification_status"], json!("pending"), "{body}");

    // Still unverified, so still not presentable — the gate 0112 tests already pin.
    let status: String =
        sqlx::query_scalar("SELECT verification_status FROM voip_numbers WHERE id = $1")
            .bind(id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(status, "pending");
}

async fn buy_first_offer(srv: &Server, org: Uuid, jwt: &str) -> (String, Uuid) {
    let e164 = first_offer(srv, org, jwt).await["e164"]
        .as_str()
        .unwrap()
        .to_string();
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(srv)
        ))
        .bearer_auth(jwt)
        .json(&json!({
            "e164": e164,
            "country": "IT",
            "area_code": "02",
            "purchase_key": format!("key-{}", Uuid::new_v4()),
        }))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{:?}", res.status());
    let id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&e164)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    (e164, id)
}

#[tokio::test]
async fn buying_a_number_charges_the_setup_fee_and_the_first_month() {
    // The carrier bills us the monthly fee the day we buy; the customer's first renewal is
    // thirty days away. Charging only setup gave every new number a free month.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    sqlx::query("UPDATE organizations SET credits_balance = 100000 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let (_e164, id) = buy_first_offer(&srv, org, &jwt).await;

    let (monthly, setup): (Option<rust_decimal::Decimal>, Option<rust_decimal::Decimal>) =
        sqlx::query_as(
            "SELECT customer_monthly_usd, customer_setup_usd FROM voip_numbers WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    let credits = |d: Option<rust_decimal::Decimal>| -> i64 {
        d.map(|v| i64::from(voxtranslate_server::voip::pricing::credits_ceil(v)))
            .unwrap_or(0)
    };
    let charged: i64 = sqlx::query_scalar(
        "SELECT COALESCE(-sum(amount), 0)::bigint FROM organization_credits_transactions
          WHERE org_id = $1 AND type = 'voip_number_purchase'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert!(
        charged == credits(setup) + credits(monthly) && credits(monthly) > 0,
        "the first month was not charged: charged {charged} for monthly {monthly:?} setup {setup:?}"
    );
}

#[tokio::test]
async fn a_number_set_to_stop_renewing_is_released_when_its_paid_period_ends_without_a_charge() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    sqlx::query("UPDATE organizations SET credits_balance = 100000 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let (_e164, id) = buy_first_offer(&srv, org, &jwt).await;
    let provider = srv.provider.clone().unwrap();
    let held_before = provider.numbers_held();

    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers/{id}/renewal",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({ "cancel": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Nothing is released while the paid month is still running.
    voxtranslate_server::voip::numbers::renew_due(&srv.pool, Some(provider.as_ref()), 7, 50)
        .await
        .unwrap();
    let st: String = sqlx::query_scalar("SELECT status FROM voip_numbers WHERE id = $1")
        .bind(id)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(st, "active");

    // The period ends: released, and no renewal charge.
    let balance_before: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE voip_numbers SET next_renewal_at = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(&srv.pool)
    .await
    .unwrap();
    voxtranslate_server::voip::numbers::renew_due(&srv.pool, Some(provider.as_ref()), 7, 50)
        .await
        .unwrap();
    let (st, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, status_reason FROM voip_numbers WHERE id = $1")
            .bind(id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(st, "released");
    assert_eq!(reason.as_deref(), Some("cancelled_by_customer"));
    assert!(
        provider.numbers_held() < held_before,
        "the carrier still holds it"
    );
    let balance_after: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(
        balance_before, balance_after,
        "a cancelled line was charged"
    );
}

#[tokio::test]
async fn a_renewal_the_wallet_cannot_cover_suspends_the_number_it_does_not_release_it() {
    // The only irreversible act in a number's life is release, and the sweep may not
    // perform it. A business losing its telephone number over a card that expired is a
    // failure nobody recovers from by writing an apology.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    let e164 = first_offer(&srv, org, &jwt).await["e164"]
        .as_str()
        .unwrap()
        .to_string();
    client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/numbers",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .json(&json!({
            "e164": e164,
            "country": "IT",
            "area_code": "02",
            "purchase_key": format!("key-{}", Uuid::new_v4()),
        }))
        .send()
        .await
        .unwrap();

    // Due now, and a wallet that cannot pay.
    sqlx::query(
        "UPDATE voip_numbers SET next_renewal_at = now() - interval '1 hour' WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE organizations SET credits_balance = 0 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();

    let (renewed, suspended) =
        voxtranslate_server::voip::numbers::renew_due(&srv.pool, None, 7, 50)
            .await
            .unwrap();
    assert_eq!(renewed, 0);
    assert!(suspended >= 1, "nothing was suspended");

    let (status, outbound): (String, bool) =
        sqlx::query_as("SELECT status, outbound_enabled FROM voip_numbers WHERE org_id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(status, "suspended", "the number was not kept");
    assert!(
        !outbound,
        "an unpaid number may still be presented as caller id"
    );

    // Money arrives; the next sweep renews it at the price on the row, not today's.
    sqlx::query("UPDATE organizations SET credits_balance = 5000 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE voip_numbers SET next_renewal_at = now() - interval '1 hour' WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    let (renewed, _) = voxtranslate_server::voip::numbers::renew_due(&srv.pool, None, 7, 50)
        .await
        .unwrap();
    assert_eq!(renewed, 1);

    let (status, outbound): (String, bool) =
        sqlx::query_as("SELECT status, outbound_enabled FROM voip_numbers WHERE org_id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(status, "active", "a paid number stayed suspended");
    assert!(outbound, "a paid number is still not presentable");

    let charges: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization_credits_transactions
          WHERE org_id = $1 AND type = 'voip_number_renewal'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(charges, 1, "the suspended month was charged for as well");
}

// ---- inbound (spec 0116) ---------------------------------------------------

/// Give an org a number that takes calls, and return it.
async fn inbound_number(srv: &Server, org: Uuid) -> String {
    let e164 = format!("+3906{:07}", rand_suffix());
    sqlx::query(
        "INSERT INTO voip_numbers (org_id, provider, e164, country, inbound_enabled,
                                   outbound_enabled, verification_status, status)
         VALUES ($1, 'mock', $2, 'IT', TRUE, TRUE, 'verified', 'active')",
    )
    .bind(org)
    .bind(&e164)
    .execute(&srv.pool)
    .await
    .unwrap();
    e164
}

/// Post a signed "somebody is calling" webhook, the way a carrier would.
async fn ring_us(srv: &Server, leg: &str, from: &str, to: &str) -> StatusCode {
    let provider = srv.provider.as_ref().expect("mock");
    let mut body = MockWebhookBody::new(
        &format!("ev-{}", Uuid::new_v4()),
        &LegId::new(leg.to_string()),
        "incoming",
        chrono::Utc::now(),
    );
    body.from = Some(from.to_string());
    body.to = Some(to.to_string());
    let raw = serde_json::to_vec(&body).unwrap();
    // Signed the way the provider would, so an invalid case elsewhere is a real deviation
    // from this rather than a made-up string.
    let headers = provider.sign(&raw, chrono::Utc::now());

    client()
        .post(format!("{}/api/voip/webhooks/mock", base(srv)))
        .header("x-signature", headers.signature.unwrap())
        .header("x-timestamp", headers.timestamp.unwrap())
        .body(raw)
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_call_to_a_number_we_do_not_own_creates_nothing() {
    // A stranger dialling a wrong number is owed a normal busy tone, not a row in
    // somebody's history — and not an explanation of our schema either.
    let srv = srv!();

    // Scoped to THIS leg, not a global count of inbound calls. The suite runs in
    // parallel against one database, so a before/after delta over every inbound row in
    // it measures the other tests as much as this one: any test that legitimately rings
    // a number it DOES own lands between the two reads and this assertion blames itself
    // for it. The leg id is unique per call and is recorded on the row, so it asks the
    // question the test actually means — was a call created for this ring?
    let leg = format!("leg-{}", Uuid::new_v4());
    let status = ring_us(
        &srv,
        &leg,
        "+393201234567",
        &format!("+3906{:07}", rand_suffix()),
    )
    .await;
    assert!(
        status.is_success(),
        "the carrier should not be made to retry"
    );

    let created: i64 =
        sqlx::query_scalar("SELECT count(*) FROM voip_calls WHERE $1 = ANY(provider_leg_ids)")
            .bind(&leg)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(created, 0, "a call was created for a number we do not own");
}

#[tokio::test]
async fn a_call_to_a_number_with_inbound_off_is_refused() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;

    let e164 = format!("+3906{:07}", rand_suffix());
    sqlx::query(
        "INSERT INTO voip_numbers (org_id, provider, e164, country, inbound_enabled,
                                   verification_status, status)
         VALUES ($1, 'mock', $2, 'IT', FALSE, 'verified', 'active')",
    )
    .bind(org)
    .bind(&e164)
    .execute(&srv.pool)
    .await
    .unwrap();

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        "+393201234567",
        &e164,
    )
    .await;

    let created: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(created, 0, "a number with inbound off took a call");
}

#[tokio::test]
async fn a_known_caller_is_named_and_answered_in_their_own_language() {
    // Spec 0116 R2. The address book's answer wins: a contact's number carries its own
    // language, which is a fact about the person rather than a guess about their country.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    let caller = format!("+8613{:07}", rand_suffix());
    let (_, contact) = make_contact(
        &srv,
        org,
        &jwt,
        json!({ "name": "Wei Zhang", "numbers": [{ "e164": caller, "language": "zh" }] }),
    )
    .await;
    let contact_id = contact["id"].as_str().unwrap().to_string();

    ring_us(&srv, &format!("leg-{}", Uuid::new_v4()), &caller, &ours).await;

    let row: (Option<Uuid>, String, String, Vec<Uuid>) = sqlx::query_as(
        "SELECT contact_id, target_language, status, rang_user_ids
           FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();

    assert_eq!(
        row.0.map(|c| c.to_string()),
        Some(contact_id),
        "the caller was not identified"
    );
    assert_eq!(row.1, "zh", "answered in the wrong language");
    assert_eq!(row.2, "ringing");
    // No routing configured, so the owners are rung: a call nobody is told about is worse
    // than a call the wrong person takes.
    assert!(
        row.3.contains(&owner),
        "the owner was not rung: {:?}",
        row.3
    );
}

#[tokio::test]
async fn an_unknown_caller_gets_the_organisations_default_language() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO voip_number_routing (number_id, org_id, stranger_language)
         VALUES ($1, $2, 'es')",
    )
    .bind(number_id)
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        &format!("+3491{:07}", rand_suffix()),
        &ours,
    )
    .await;

    let (contact, language): (Option<Uuid>, String) = sqlx::query_as(
        "SELECT contact_id, target_language FROM voip_calls
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert!(contact.is_none(), "a stranger was matched to somebody");
    assert_eq!(language, "es");
}

#[tokio::test]
async fn the_first_person_to_answer_gets_the_call_and_the_rest_are_told_so() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    let (second, second_jwt) = user(&srv).await;
    add_member(&srv, org, second, "admin").await;

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        &format!("+3932{:07}", rand_suffix()),
        &ours,
    )
    .await;

    let call_id: Uuid =
        sqlx::query_scalar("SELECT id FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();

    let answer = |jwt: String| {
        let url = format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}/answer",
            base(&srv)
        );
        async move { client().post(url).bearer_auth(&jwt).send().await.unwrap() }
    };

    let first = answer(jwt.clone()).await;
    assert_eq!(first.status(), StatusCode::OK);
    let body: Value = first.json().await.unwrap();
    assert!(body["room"].as_str().is_some(), "no room to join: {body}");

    // Two colleagues reaching for the same ringing call is the normal case, not a fault.
    let late = answer(second_jwt).await;
    assert_eq!(late.status(), StatusCode::CONFLICT);
    let body: Value = late.json().await.unwrap();
    assert_eq!(body["error"], json!("already_answered"));

    let answered_by: Option<Uuid> =
        sqlx::query_scalar("SELECT answered_by FROM voip_calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(answered_by, Some(owner));
}

#[tokio::test]
async fn a_call_nobody_answers_becomes_a_missed_call_rather_than_ringing_for_ever() {
    let _serial = SWEEP_LOCK.lock().await;
    // Only a clock can notice an absence — the same reasoning `fail_stalled_calls` is
    // built on.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        &format!("+3932{:07}", rand_suffix()),
        &ours,
    )
    .await;

    sqlx::query(
        "UPDATE voip_calls SET ring_deadline_at = now() - interval '1 minute'
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    let closed = voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().expect("mock").as_ref(),
        10_000,
    )
    .await
    .unwrap();
    assert!(closed >= 1);

    let (missed, status, reason, answered_by): (bool, String, Option<String>, Option<Uuid>) =
        sqlx::query_as(
            "SELECT missed, status, failure_reason, answered_by FROM voip_calls
              WHERE org_id = $1 AND direction = 'inbound'",
        )
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert!(missed, "the call was not recorded as missed");
    assert_eq!(status, "completed");
    assert_eq!(reason.as_deref(), Some("no_answer"));
    assert!(answered_by.is_none(), "a missed call has an answerer");
}

fn answered(srv: &Server, leg: &str) -> bool {
    srv.provider
        .as_ref()
        .expect("mock")
        .commands()
        .iter()
        .any(|c| matches!(c, voxtranslate_server::telephony::mock::MockCommand::Answer(l) if l.as_str() == leg))
}

/// `sweep_unanswered` takes EVERY due inbound call in the database, not just this test's,
/// so two sweep tests running side by side steal each other's calls (the hangup lands on the
/// other test's mock provider). They take turns instead.
static SWEEP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn hung_up(srv: &Server, leg: &str) -> bool {
    srv.provider
        .as_ref()
        .expect("mock")
        .commands()
        .iter()
        .any(|c| matches!(c, voxtranslate_server::telephony::mock::MockCommand::Hangup(l) if l.as_str() == leg))
}

#[tokio::test]
async fn an_incoming_call_is_not_answered_until_a_person_picks_up() {
    // An answered line stops ringing and starts the carrier's clock. A business nobody
    // picks up must not pay for a connected call nobody was on.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());

    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    assert!(
        !answered(&srv, &leg),
        "the line was answered before anybody picked up"
    );

    let call_id: Uuid =
        sqlx::query_scalar("SELECT id FROM voip_calls WHERE $1 = ANY(provider_leg_ids)")
            .bind(&leg)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    let res = client()
        .post(format!(
            "{}/api/business/organizations/{org}/voip/calls/{call_id}/answer",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(answered(&srv, &leg), "picking up did not connect the line");
}

#[tokio::test]
async fn a_call_that_comes_in_is_switched_on_answered_translated_and_paid_for() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing_with_capture(&srv, org, &jwt).await;
    let ours = inbound_number(&srv, org).await;
    let number: Uuid = sqlx::query_scalar(
        "UPDATE voip_numbers SET inbound_enabled = FALSE WHERE e164 = $1 RETURNING id",
    )
    .bind(&ours)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    let voip = dial_url(&srv, org).trim_end_matches("/calls").to_string();
    let put = |path: String, body: Value| {
        let (url, jwt) = (format!("{voip}/numbers/{number}/{path}"), jwt.clone());
        async move {
            client()
                .put(url)
                .bearer_auth(&jwt)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(
        put("inbound".into(), json!({"enabled": true})).await,
        StatusCode::OK
    );
    let project: Uuid = sqlx::query_scalar(
        "INSERT INTO projects (org_id, name, created_by) VALUES ($1, 'Desk', $2) RETURNING id",
    )
    .bind(org)
    .bind(owner)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(
        put(
            "routing".into(),
            json!({"ring_mode": "owners", "no_answer_action": "voicemail",
                   "stranger_language": "it", "project_id": project, "transcribe": true,
                   "consent_policy": "press_key"})
        )
        .await,
        StatusCode::NO_CONTENT
    );

    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    let ringing: Value = client()
        .get(format!("{voip}/incoming"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let call = Uuid::parse_str(ringing["calls"][0]["id"].as_str().unwrap()).unwrap();
    assert!(
        ringing["calls"][0]["from"].as_str().unwrap().contains('•'),
        "{ringing}"
    );

    let balance = || async {
        sqlx::query_scalar::<_, i32>("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap()
    };
    let before = balance().await;
    let answer = client()
        .post(format!("{voip}/calls/{call}/answer"))
        .bearer_auth(&jwt)
        .json(&json!({"language": "es"}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let held = before - balance().await;
    assert!(held > 0, "nothing was held for a call that costs money");

    // One announcement, from the carrier's own event, and nothing kept until they agree.
    let leg = LegId::new(leg);
    post_event(&srv, call, &leg, "answered", None).await;
    let asked = srv
        .provider
        .as_ref()
        .unwrap()
        .commands()
        .iter()
        .filter(|c| matches!(c, MockCommand::Gather(l, _) if *l == leg))
        .count();
    assert_eq!(asked, 1);
    assert_eq!(
        call_field(&srv, call, "consent_status").await.as_deref(),
        Some("pending")
    );
    post_event(&srv, call, &leg, "dtmf", Some('1')).await;
    let (source, target, filed, stamped): (String, String, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT source_language, target_language, project_id,
                transcription_started_at IS NOT NULL FROM voip_calls WHERE id = $1",
    )
    .bind(call)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!((source.as_str(), target.as_str()), ("es", "it"));
    assert_eq!(filed, Some(project));
    assert!(stamped);

    // A minute later it is over: billed for the minute, and the rest handed back.
    sqlx::query("UPDATE voip_calls SET answered_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(call)
        .execute(&srv.pool)
        .await
        .unwrap();
    post_event(&srv, call, &leg, "hangup", None).await;
    let paid = before - balance().await;
    assert!(paid > 0 && paid < held, "held {held}, paid {paid}");
}

#[tokio::test]
async fn a_call_the_organisation_cannot_pay_for_is_not_connected() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    sqlx::query("UPDATE organizations SET credits_balance = 0 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let call: Uuid =
        sqlx::query_scalar("SELECT id FROM voip_calls WHERE $1 = ANY(provider_leg_ids)")
            .bind(&leg)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    let r = client()
        .post(format!("{}/{call}/answer", dial_url(&srv, org)))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYMENT_REQUIRED);
    assert!(!answered(&srv, &leg));
    // The claim went back with it: once there is credit, the same call can still be taken.
    sqlx::query("UPDATE organizations SET credits_balance = 5000 WHERE id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
    let r = client()
        .post(format!("{}/{call}/answer", dial_url(&srv, org)))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_carrier_retry_of_the_same_incoming_call_does_not_create_or_ring_twice() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    let from = format!("+3932{:07}", rand_suffix());

    // Same leg, a fresh event id each time — exactly what a carrier retry looks like.
    ring_us(&srv, &leg, &from, &ours).await;
    ring_us(&srv, &leg, &from, &ours).await;

    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE $1 = ANY(provider_leg_ids) AND direction = 'inbound'",
    )
    .bind(&leg)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "a retried webhook created a second call");
}

#[tokio::test]
async fn the_sweep_does_not_close_a_call_somebody_has_just_answered() {
    let _serial = SWEEP_LOCK.lock().await;
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;

    // Past its deadline AND claimed: the state the race leaves behind.
    sqlx::query(
        "UPDATE voip_calls SET answered_by = $2, user_id = $2,
                ring_deadline_at = now() - interval '1 second'
          WHERE $1 = ANY(provider_leg_ids)",
    )
    .bind(&leg)
    .bind(owner)
    .execute(&srv.pool)
    .await
    .unwrap();
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().expect("mock").as_ref(),
        10_000,
    )
    .await
    .unwrap();
    assert!(!hung_up(&srv, &leg), "a live, answered call was hung up");
}

#[tokio::test]
async fn a_call_nobody_picks_up_and_that_is_not_taken_as_a_message_is_never_answered() {
    let _serial = SWEEP_LOCK.lock().await;
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    // Routing says refuse; nobody answered; the deadline passed.
    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO voip_number_routing (number_id, org_id, ring_mode, no_answer_action)
         VALUES ($1, $2, 'owners', 'refuse')
         ON CONFLICT (number_id) DO UPDATE SET no_answer_action = 'refuse'",
    )
    .bind(number_id)
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE voip_calls SET ring_deadline_at = now() - interval '1 second' WHERE $1 = ANY(provider_leg_ids)")
        .bind(&leg)
        .execute(&srv.pool)
        .await
        .unwrap();
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().expect("mock").as_ref(),
        10_000,
    )
    .await
    .unwrap();
    assert!(hung_up(&srv, &leg), "the caller was not released");
    assert!(!answered(&srv, &leg), "a refused call was connected first");
}

#[tokio::test]
async fn after_hours_the_closed_action_decides_not_the_no_answer_routing() {
    let _serial = SWEEP_LOCK.lock().await;
    // The routing says voicemail (the default); the hours say refuse. A caller ringing at
    // 3am must get what the OFFICE configured for being closed, and nothing else.
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let open_at = ((now
        .time()
        .signed_duration_since(chrono::NaiveTime::MIN)
        .num_minutes()
        + 60)
        % 1440) as i32;
    sqlx::query(
        "INSERT INTO voip_business_hours (number_id, org_id, timezone, opens_at, closes_at,
                                          closed_action)
         VALUES ($1, $2, 'UTC',
                 ARRAY[$3,$3,$3,$3,$3,$3,$3]::int[], ARRAY[$4,$4,$4,$4,$4,$4,$4]::int[],
                 'refuse')",
    )
    .bind(number_id)
    .bind(org)
    .bind(open_at)
    .bind((open_at + 1) % 1440)
    .execute(&srv.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO voip_number_routing (number_id, org_id, ring_mode, no_answer_action)
         VALUES ($1, $2, 'owners', 'voicemail')
         ON CONFLICT (number_id) DO UPDATE SET no_answer_action = 'voicemail'",
    )
    .bind(number_id)
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    // Recording ON at both levels, so voicemail WOULD be taken if the routing decided.
    allow_recording(&srv, org).await;

    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().expect("mock").as_ref(),
        10_000,
    )
    .await
    .unwrap();

    assert!(hung_up(&srv, &leg), "the closed caller was not released");
    assert!(!answered(&srv, &leg), "a closed office answered anyway");
    let recording: String = sqlx::query_scalar(
        "SELECT recording_status FROM voip_calls WHERE $1 = ANY(provider_leg_ids)",
    )
    .bind(&leg)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_ne!(
        recording, "pending",
        "a message was taken despite closed_action=refuse"
    );
}

// ---- analytics (spec 0117) -------------------------------------------------

#[tokio::test]
async fn telephony_analytics_answers_the_question_a_finance_person_asks_first() {
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;

    // Two calls: one answered, one missed.
    let answered = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET duration_seconds = 120, credits_consumed = 60,
                               recipient_country = 'CN', source_language = 'it',
                               target_language = 'zh'
          WHERE id = $1",
    )
    .bind(answered)
    .execute(&srv.pool)
    .await
    .unwrap();

    let missed = make_call(&srv, org, owner).await;
    sqlx::query(
        "UPDATE voip_calls SET direction = 'inbound', missed = TRUE, duration_seconds = 0,
                               recipient_country = 'ES'
          WHERE id = $1",
    )
    .bind(missed)
    .execute(&srv.pool)
    .await
    .unwrap();

    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/analytics?days=30",
            base(&srv)
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(body["totals"]["calls"], json!(2), "{body}");
    assert_eq!(body["totals"]["inbound"], json!(1), "{body}");
    assert_eq!(body["totals"]["outbound"], json!(1), "{body}");
    // A call that connected and lasted no time is not the same event as one nobody
    // answered, and the two counts must not overlap.
    assert_eq!(body["totals"]["answered"], json!(1), "{body}");
    assert_eq!(body["totals"]["missed"], json!(1), "{body}");
    assert_eq!(body["totals"]["seconds"], json!(120), "{body}");

    let countries: Vec<String> = body["by_country"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["label"].as_str().unwrap().to_string())
        .collect();
    assert!(countries.contains(&"CN".to_string()), "{body}");
    assert!(countries.contains(&"ES".to_string()), "{body}");

    assert!(
        body["by_language"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["label"].as_str() == Some("it → zh")),
        "{body}"
    );

    // Spec 0112 R6 is not only about the call record.
    let raw = body.to_string();
    assert!(!raw.contains("gross_margin"), "{raw}");
    assert!(!raw.contains("provider_cost"), "{raw}");
}

#[tokio::test]
async fn telephony_analytics_is_an_admin_view_and_stops_at_the_org_boundary() {
    let srv = srv!();
    let (owner, _) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    make_call(&srv, org, owner).await;

    let (member, member_jwt) = user(&srv).await;
    add_member(&srv, org, member, "member").await;
    let res = client()
        .get(format!(
            "{}/api/business/organizations/{org}/voip/analytics",
            base(&srv)
        ))
        .bearer_auth(&member_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "spend is financial data, and a member read it"
    );

    // Another organisation's calls never appear in ours.
    let (other_owner, other_jwt) = user(&srv).await;
    let other_org = make_org(&srv, other_owner, "owner").await;
    let body: Value = client()
        .get(format!(
            "{}/api/business/organizations/{other_org}/voip/analytics",
            base(&srv)
        ))
        .bearer_auth(&other_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["totals"]["calls"], json!(0), "{body}");
}

#[tokio::test]
async fn voicemail_obeys_the_orgs_recording_policy() {
    let _serial = SWEEP_LOCK.lock().await;
    // `capture_intent` calls itself "intersection, never union" and gates every outbound
    // recording on it. The voicemail path walked straight past it: an org with recording
    // switched OFF still had its callers recorded, because `no_answer_action = 'voicemail'`
    // was the only thing consulted. A voicemail IS a recording; routing is not consent.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    // Routing asks for voicemail; the org has never turned recording on.
    sqlx::query(
        "INSERT INTO voip_number_routing (number_id, org_id, no_answer_action)
         VALUES ($1, $2, 'voicemail')",
    )
    .bind(number_id)
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    sqlx::query(
        "UPDATE voip_calls SET ring_deadline_at = now() - interval '1 minute'
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().expect("mock").as_ref(),
        10_000,
    )
    .await
    .unwrap();

    // Scoped to THIS leg. `sweep_unanswered` sweeps the whole database, every org, so a
    // concurrent test whose own org DOES allow recording would have its voicemail
    // started through this server's mock — and an unscoped negative assertion would read
    // that as this org being recorded.
    let provider = srv.provider.as_ref().expect("mock");
    let commands = provider.commands();
    let mine = |l: &LegId| l.as_str() == leg;
    assert!(
        !commands
            .iter()
            .any(|c| matches!(c, MockCommand::StartRecording(l, _) if mine(l))),
        "an org with recording disabled had its caller recorded anyway: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, MockCommand::Hangup(l) if mine(l))),
        "the caller was neither recorded nor hung up on: {commands:?}"
    );

    // And the call is CLOSED, not left hanging on a message nobody is taking.
    let (status, missed, recording): (String, bool, String) = sqlx::query_as(
        "SELECT status, missed, recording_status FROM voip_calls
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(
        status, "completed",
        "the line was left open with no recorder"
    );
    assert!(missed);
    assert_eq!(recording, "none");
}

/// A server that is allowed to record. The default is off, because recording somebody is
/// not a default.
async fn setup_recording() -> Option<Server> {
    let mut voip = VoipConfig::test_default();
    voip.recording_enabled = true;
    setup_with_voip(Some(voip)).await
}

/// Turn on the org half of `capture_intent`'s intersection. The deployment half is
/// `setup_recording`; voicemail needs both, exactly like an outbound recording does.
async fn allow_recording(srv: &Server, org: Uuid) {
    sqlx::query("UPDATE voip_org_settings SET recording_enabled = TRUE WHERE org_id = $1")
        .bind(org)
        .execute(&srv.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_missed_call_nobody_finished_is_found_again_and_hung_up() {
    let _serial = SWEEP_LOCK.lock().await;
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    // As a pass that died between giving up on the call and doing something about it left it.
    sqlx::query(
        "UPDATE voip_calls SET missed = TRUE, ring_deadline_at = NULL,
                updated_at = now() - interval '4 minutes' WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        srv.provider.as_ref().unwrap().as_ref(),
        10_000,
    )
    .await
    .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM voip_calls WHERE org_id = $1")
        .bind(org)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    assert_eq!(status, "completed");
    assert!(srv
        .provider
        .as_ref()
        .unwrap()
        .commands()
        .iter()
        .any(|c| matches!(c, MockCommand::Hangup(l) if l.as_str() == leg)));
}

#[tokio::test]
async fn a_caller_who_could_not_be_told_is_never_recorded_and_costs_nothing() {
    let _serial = SWEEP_LOCK.lock().await;
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    allow_recording(&srv, org).await;
    let ours = inbound_number(&srv, org).await;
    let balance = || async {
        sqlx::query_scalar::<_, i32>("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap()
    };
    let before = balance().await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    sqlx::query(
        "UPDATE voip_calls SET consent_policy = 'notice_only', ring_deadline_at = now() - interval '1 minute' WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    let provider = srv.provider.as_ref().expect("mock");
    provider.fail_plays(voxtranslate_server::telephony::ProviderError::Unavailable {
        detail: "no voice".into(),
    });
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        provider.as_ref(),
        10_000,
    )
    .await
    .unwrap();
    assert!(
        !provider.is_recording(&LegId::new(leg)),
        "recorded without a word"
    );
    let (status, recording): (String, String) =
        sqlx::query_as("SELECT status, recording_status FROM voip_calls WHERE org_id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), recording.as_str()),
        ("completed", "failed")
    );
    assert_eq!(balance().await, before, "the hold was not handed back");
}

#[tokio::test]
async fn a_number_that_asks_for_a_key_never_records_a_message_without_it() {
    let _serial = SWEEP_LOCK.lock().await;
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    allow_recording(&srv, org).await;
    // No routing row: the documented defaults are voicemail and `press_key`.
    let ours = inbound_number(&srv, org).await;
    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    sqlx::query(
        "UPDATE voip_calls SET ring_deadline_at = now() - interval '1 minute' WHERE org_id = $1",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    let provider = srv.provider.as_ref().expect("mock");
    voxtranslate_server::voip::inbound::sweep_unanswered(
        &srv.state,
        &srv.pool,
        provider.as_ref(),
        10_000,
    )
    .await
    .unwrap();
    let row: (String, String, Option<String>) = sqlx::query_as(
        "SELECT status, recording_status, failure_reason FROM voip_calls WHERE org_id = $1",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "completed");
    assert_eq!(row.1, "none");
    assert_eq!(row.2.as_deref(), Some("voicemail_needs_notice_only"));
    let commands = provider.commands();
    assert!(!commands
        .iter()
        .any(|c| matches!(c, MockCommand::StartRecording(l, _) if l.as_str() == leg)));
    assert!(commands
        .iter()
        .any(|c| matches!(c, MockCommand::Hangup(l) if l.as_str() == leg)));
}

#[tokio::test]
async fn an_unanswered_call_takes_a_message_and_then_closes_it() {
    let _serial = SWEEP_LOCK.lock().await;
    // Spec 0116 R4 promised voicemail, and the first cut of the sweep only marked the call
    // missed. This is the sweep's two passes: take the message, then close it — and the
    // second pass must not replay the prompt, which is what `missed` guards.
    let Some(srv) = setup_recording().await else {
        eprintln!("skipping — no DATABASE_URL");
        return;
    };
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    allow_recording(&srv, org).await;
    let ours = inbound_number(&srv, org).await;

    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO voip_number_routing (number_id, org_id, no_answer_action, record,
                                          transcribe, consent_policy)
         VALUES ($1, $2, 'voicemail', TRUE, TRUE, 'notice_only')",
    )
    .bind(number_id)
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    let leg = format!("leg-{}", Uuid::new_v4());
    ring_us(&srv, &leg, &format!("+3932{:07}", rand_suffix()), &ours).await;
    sqlx::query(
        "UPDATE voip_calls SET ring_deadline_at = now() - interval '1 minute'
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();

    let sweep = || async {
        voxtranslate_server::voip::inbound::sweep_unanswered(
            &srv.state,
            &srv.pool,
            srv.provider.as_ref().expect("mock").as_ref(),
            10_000,
        )
        .await
        .unwrap()
    };

    // First pass: the caller is told, then recorded. The line stays OPEN — they are
    // speaking.
    assert!(sweep().await >= 1);
    let (status, missed, recording): (String, bool, String) = sqlx::query_as(
        "SELECT status, missed, recording_status FROM voip_calls
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(status, "answered", "the line was hung up mid-message");
    assert!(
        missed,
        "a call that went to voicemail is still a missed call"
    );
    assert_eq!(recording, "recording");
    // A key pressed while leaving a message answers no question, because none was put.
    let (call, leg): (Uuid, String) =
        sqlx::query_as("SELECT id, provider_leg_ids[1] FROM voip_calls WHERE org_id = $1")
            .bind(org)
            .fetch_one(&srv.pool)
            .await
            .unwrap();
    let leg = LegId::new(leg);
    for key in ['1', '5'] {
        post_event(&srv, call, &leg, "dtmf", Some(key)).await;
    }
    assert_eq!(
        call_field(&srv, call, "consent_status").await.as_deref(),
        Some("not_required")
    );
    assert_eq!(
        call_field(&srv, call, "recording_status").await.as_deref(),
        Some("recording")
    );
    assert!(!srv
        .provider
        .as_ref()
        .unwrap()
        .commands()
        .iter()
        .any(|c| matches!(c, MockCommand::StartMedia(l, _) if *l == leg)));

    let provider = srv.provider.as_ref().expect("mock");
    assert!(
        provider
            .commands()
            .iter()
            .any(|c| matches!(c, MockCommand::Play { .. })),
        "the caller was recorded without being told first"
    );

    // Second pass, once their two minutes are up.
    sqlx::query(
        "UPDATE voip_calls SET ring_deadline_at = now() - interval '1 second'
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .execute(&srv.pool)
    .await
    .unwrap();
    assert!(sweep().await >= 1);

    let (status, ended): (String, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT status, ended_at FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(status, "completed");
    assert!(ended.is_some());

    // And a third sweep finds nothing left to do, rather than replaying the prompt.
    assert_eq!(sweep().await, 0, "the sweep picked the same call up again");
}

#[tokio::test]
async fn a_call_outside_office_hours_rings_nobody() {
    // Spec 0118 R1 and R4. Checked before anybody is rung, because a menu that offers
    // departments nobody is in is worse than a closed sign.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;
    let number_id: Uuid = sqlx::query_scalar("SELECT id FROM voip_numbers WHERE e164 = $1")
        .bind(&ours)
        .fetch_one(&srv.pool)
        .await
        .unwrap();

    // A one-minute window an hour from now, every day. Computed rather than hardcoded so
    // the test is closed whatever time it runs at — a fixed window would pass all day and
    // fail once, which is the worst kind of test.
    //
    // Deliberately NOT an all-empty week: an empty week is a row that has said nothing,
    // and `is_open` reads that as always open on purpose.
    let now = chrono::Utc::now();
    let open_at = ((now
        .time()
        .signed_duration_since(chrono::NaiveTime::MIN)
        .num_minutes()
        + 60)
        % 1440) as i32;
    let close_at = (open_at + 1) % 1440;
    sqlx::query(
        "INSERT INTO voip_business_hours (number_id, org_id, timezone, opens_at, closes_at,
                                          closed_action)
         VALUES ($1, $2, 'UTC',
                 ARRAY[$3,$3,$3,$3,$3,$3,$3]::int[], ARRAY[$4,$4,$4,$4,$4,$4,$4]::int[],
                 'refuse')",
    )
    .bind(number_id)
    .bind(org)
    .bind(open_at)
    .bind(close_at)
    .execute(&srv.pool)
    .await
    .unwrap();

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        &format!("+3932{:07}", rand_suffix()),
        &ours,
    )
    .await;

    let (rang, reason): (Vec<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT rang_user_ids, failure_reason FROM voip_calls
          WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert!(rang.is_empty(), "somebody was rung after hours: {rang:?}");
    assert_eq!(reason.as_deref(), Some("outside_business_hours"));

    // And the call is still RECORDED. A customer who rang at 3am should appear in the
    // morning's missed calls rather than having never existed.
    let calls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn a_number_with_no_hours_configured_is_always_open() {
    // The failure direction that matters: a number that silently stopped answering
    // because nobody filled in a form is the worst possible default.
    let srv = srv!();
    let (owner, jwt) = user(&srv).await;
    let org = make_org(&srv, owner, "owner").await;
    enable_dialing(&srv, org, &jwt, 5).await;
    let ours = inbound_number(&srv, org).await;

    ring_us(
        &srv,
        &format!("leg-{}", Uuid::new_v4()),
        &format!("+3932{:07}", rand_suffix()),
        &ours,
    )
    .await;

    let rang: Vec<Uuid> = sqlx::query_scalar(
        "SELECT rang_user_ids FROM voip_calls WHERE org_id = $1 AND direction = 'inbound'",
    )
    .bind(org)
    .fetch_one(&srv.pool)
    .await
    .unwrap();
    assert!(rang.contains(&owner), "nobody was rung: {rang:?}");
}

#[tokio::test]
async fn the_public_phone_prices_are_the_ones_a_call_is_quoted_at() {
    // The marketing site copies these. Whatever they say, plus the destination, has to be
    // what the dialer charges, or the site advertises a price nobody pays.
    let srv = srv!();
    let body: Value = client()
        .get(format!("{}/api/engines", base(&srv)))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let phone = &body["phone"];
    let cfg = srv.state.config.voip.as_ref().unwrap();
    let engine = srv.state.engines.default();
    let rate = voxtranslate_server::voip::pricing::usd_from_config;
    let policy = voxtranslate_server::voip::service::margin_policy(cfg).unwrap();
    let whole = policy
        .price_per_minute(
            rate(engine.metadata().cost_per_minute) * Decimal::TWO
                + rate(cfg.media_streaming_cost_per_minute),
        )
        .unwrap();
    let n = |v: &Value| v.as_f64().expect("a number");
    let tier = phone["tiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == engine.metadata().id.as_str())
        .expect("the default tier works on the phone");
    let sum = n(&tier["translation_per_minute"]) + n(&phone["line_per_minute"]);
    let whole: f64 = whole.to_string().parse().unwrap();
    assert!(
        (sum - whole).abs() < 0.00001,
        "{sum} is not {whole}: {phone}"
    );
    assert!(phone["recording_per_minute"].is_number());
    // A tier that runs in the browser cannot serve a telephone, so it has no phone price.
    assert!(!phone.to_string().contains("cartesia"));
    assert!(!phone.to_string().contains("cost"));
}
