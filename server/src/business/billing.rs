//! Org billing (spec 0106): auto-renewing Stripe subscriptions, the Billing
//! Customer Portal, one-off credit top-ups, and the webhook that keeps the
//! subscription state + credit pool in sync.
//!
//! UX: subscriptions are started via Stripe Checkout (`mode=subscription`) and
//! managed via the Stripe-hosted Customer Portal (cancel auto-renew, switch plan,
//! update card) — no custom billing UI, and renewals are automatic. This webhook
//! is a SEPARATE endpoint from the consumer `/api/billing/webhook` and never
//! touches it; idempotency rides on the shared `stripe_events` table.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::business::{bad_request, db_err, not_found, require_pool, require_role, ADMIN, OWNER};
use crate::config::{BillingConfig, OrgBillingConfig};
use crate::db::Pool;
use crate::middleware::AuthUser;
use crate::{stripe_handler, AppState};

#[derive(Deserialize)]
pub struct SubscribeReq {
    plan: String,
    interval: String,
}

#[derive(Deserialize)]
pub struct PurchaseReq {
    credits_amount: i32,
}

#[derive(FromRow, Serialize)]
struct LedgerRow {
    id: Uuid,
    amount: i32,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    kind: String,
    description: Option<String>,
    /// The phone call this row belongs to, when it belongs to one — lets the ledger link a
    /// hold, its release and the final charge back to the call they were for.
    call_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

/// One page of the ledger plus the cursor for the next, newest first.
///
/// The cursor is `(created_at, id)` — `created_at` alone repeats (a hold and its release can
/// share a millisecond), and a repeated key makes a page boundary skip or duplicate rows.
async fn ledger_page(
    pool: &crate::db::Pool,
    org_id: Uuid,
    limit: i64,
    before: Option<(DateTime<Utc>, Uuid)>,
) -> Result<(Vec<LedgerRow>, Option<String>), sqlx::Error> {
    let (before_at, before_id) = before.unzip();
    let mut rows: Vec<LedgerRow> = sqlx::query_as(
        "SELECT t.id, t.amount, t.type, t.description, c.id AS call_id, t.created_at
           FROM organization_credits_transactions t
           LEFT JOIN voip_calls c ON c.session_id = t.session_id AND c.org_id = t.org_id
          WHERE t.org_id = $1
            AND ($2::timestamptz IS NULL OR (t.created_at, t.id) < ($2, $3))
          ORDER BY t.created_at DESC, t.id DESC
          LIMIT $4",
    )
    .bind(org_id)
    .bind(before_at)
    .bind(before_id)
    .bind(limit + 1)
    .fetch_all(pool)
    .await?;
    let next = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last()
            .map(|r| format!("{}|{}", r.created_at.to_rfc3339(), r.id))
    } else {
        None
    };
    Ok((rows, next))
}

fn parse_cursor(raw: &str) -> Option<(DateTime<Utc>, Uuid)> {
    let (at, id) = raw.split_once('|')?;
    Some((
        DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc),
        Uuid::parse_str(id).ok()?,
    ))
}

#[derive(serde::Deserialize)]
pub struct LedgerQuery {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    before: Option<String>,
}

fn svc_unavailable(msg: &str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, msg.to_string()).into_response()
}

fn bad_gateway() -> Response {
    (StatusCode::BAD_GATEWAY, "payment provider error").into_response()
}

/// Billing + org-billing config, or 503 when either isn't configured.
fn billing_and_org(state: &AppState) -> Result<(&BillingConfig, &OrgBillingConfig), Response> {
    let billing = state
        .config
        .billing
        .as_ref()
        .ok_or_else(|| svc_unavailable("billing not configured"))?;
    if billing.stripe_secret_key.is_empty() {
        return Err(svc_unavailable("payments not configured"));
    }
    let org = billing
        .org_billing
        .as_ref()
        .ok_or_else(|| svc_unavailable("org billing not configured"))?;
    Ok((billing, org))
}

/// How long a fetched plan catalogue is served before Stripe is asked again.
///
/// This endpoint is public and unauthenticated, so without a cache anyone could turn
/// page views into Stripe API calls. Prices change roughly never; an hour of staleness
/// on a marketing page costs nothing, and a Stripe outage degrades to a slightly old
/// answer rather than a broken pricing page.
const PLANS_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Cached `GET /api/business/plans` payload. `OnceLock` over the mutex rather than a
/// field on `AppState`: this is a leaf concern of one handler, and threading it through
/// the shared state would put a Stripe-shaped detail in front of every other module.
static PLANS_CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();

fn plans_cache() -> &'static Mutex<Option<(Instant, Value)>> {
    PLANS_CACHE.get_or_init(|| Mutex::new(None))
}

/// The four org plans, in the order a pricing page shows them.
const ORG_PLANS: [(&str, &str); 4] = [
    ("business", "month"),
    ("business", "year"),
    ("enterprise", "month"),
    ("enterprise", "year"),
];

/// `GET /api/business/plans` — the org plan catalogue, priced by Stripe.
///
/// PUBLIC and unauthenticated on purpose: this is the price list, and the marketing
/// site has to be able to read it without credentials. It exposes nothing that is not
/// already on the pricing page — amount, currency, interval — and never the price ids,
/// which are configuration rather than public facts.
///
/// It exists because the alternative was retyping the figures. `voxtranslate.app`
/// carried `$49` and `$199` in five `i18n/*.json` files while these Price objects were
/// denominated in EUR, and nothing could detect the divergence because nothing compared
/// them. Five hand-maintained copies of a number whose truth lives in Stripe is not a
/// content problem, it is a missing endpoint — this is the endpoint.
pub async fn plans(State(state): State<AppState>) -> Result<Response, Response> {
    if let Some((at, cached)) = plans_cache().lock().ok().and_then(|g| g.clone()) {
        if at.elapsed() < PLANS_CACHE_TTL {
            return Ok(Json(cached).into_response());
        }
    }

    let (billing, org) = billing_and_org(&state)?;

    let mut out = Vec::with_capacity(ORG_PLANS.len());
    for (plan, interval) in ORG_PLANS {
        let Some(price_id) = org.price_id(plan, interval) else {
            continue;
        };
        if price_id.is_empty() {
            continue;
        }
        match stripe_handler::get_price(&state.http, billing, price_id).await {
            Ok(price) => out.push(json!({
                "plan": plan,
                "interval": interval,
                "unit_amount": price["unit_amount"],
                "currency": price["currency"],
                "active": price["active"],
                // The credit allowance each paid invoice grants, straight from
                // `ORG_CREDITS_*`. Published here so the dashboard and the
                // marketing site can show what a plan includes without either of
                // them keeping its own copy of the number — the price list is
                // already the one place both of them read.
                "credits": org.grant_credits(plan, interval),
            })),
            // One unreachable price must not blank the whole catalogue: a partial list
            // is still true, and the caller can see what is missing.
            Err(e) => tracing::warn!("stripe get_price({plan}/{interval}) failed: {e}"),
        }
    }

    if out.is_empty() {
        return Err(svc_unavailable("no org prices resolvable"));
    }

    let body = json!({ "plans": out });
    if let Ok(mut guard) = plans_cache().lock() {
        *guard = Some((Instant::now(), body.clone()));
    }
    Ok(Json(body).into_response())
}

/// `POST /api/business/organizations/{org_id}/subscription` — start an
/// auto-renewing subscription via Stripe Checkout (owner).
pub async fn subscribe(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<SubscribeReq>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, OWNER).await?;
    let (billing, org_cfg) = billing_and_org(&state)?;

    // One live subscription at a time. A second checkout creates a second Stripe
    // subscription whose paid period overlaps the first, so the customer is
    // billed twice for the same days and the org gets two credit grants a month.
    // Switching or cancelling a plan is the Billing Portal's job, and anyone with
    // a subscription has a customer to open it with.
    //
    // The client hides the buttons too, but this is where it has to be true: the
    // endpoint is reachable regardless of what the page decided to render.
    if crate::business::credits::org_subscription_active(pool, org_id)
        .await
        .map_err(db_err)?
    {
        return Err((
            StatusCode::CONFLICT,
            "this organization already has an active subscription —              manage or change it from the billing portal",
        )
            .into_response());
    }

    let plan = match body.plan.as_str() {
        p @ ("business" | "enterprise") => p,
        _ => return Err(bad_request("plan must be business or enterprise")),
    };
    let interval = match body.interval.as_str() {
        i @ ("month" | "year") => i,
        _ => return Err(bad_request("interval must be month or year")),
    };
    let price = org_cfg
        .price_id(plan, interval)
        .ok_or_else(|| svc_unavailable("that plan/interval is not available"))?;

    let url = stripe_handler::create_org_subscription_checkout(
        &state.http,
        billing,
        org_cfg,
        &org_id,
        price,
        plan,
        interval,
    )
    .await
    .map_err(|e| {
        tracing::error!("org subscribe checkout failed: {e}");
        bad_gateway()
    })?;
    Ok(Json(json!({ "url": url })).into_response())
}

/// `POST /api/business/organizations/{org_id}/subscription/portal` — open the
/// Stripe Billing Customer Portal (owner/admin).
pub async fn portal(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let (billing, org_cfg) = billing_and_org(&state)?;

    let customer: Option<String> =
        sqlx::query_scalar("SELECT stripe_customer_id FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    let customer =
        customer.ok_or_else(|| (StatusCode::CONFLICT, "no active subscription").into_response())?;

    let url = stripe_handler::create_portal_session(&state.http, billing, org_cfg, &customer)
        .await
        .map_err(|e| {
            tracing::error!("org portal session failed: {e}");
            bad_gateway()
        })?;
    Ok(Json(json!({ "url": url })).into_response())
}

/// Row shape for the subscription query, factored out to satisfy clippy's
/// `type_complexity` lint: (plan, status, interval, period_end, cancel_flag, stripe_sub_id).
type SubscriptionRow = (
    String,
    String,
    Option<String>,
    Option<DateTime<Utc>>,
    bool,
    Option<String>,
);

/// `GET /api/business/organizations/{org_id}/subscription` — subscription detail
/// for the dashboard's billing box (owner/admin). Always returns the DB-known
/// fields (status, plan, interval, period end, cancel flag); when a live Stripe
/// subscription exists it overlays richer data (start date, amount, card). The
/// overlay is best-effort — a Stripe hiccup degrades to the DB view, not an error.
pub async fn subscription(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let row: Option<SubscriptionRow> = sqlx::query_as(
        "SELECT plan, subscription_status, subscription_interval,
                current_period_end, cancel_at_period_end, stripe_subscription_id
         FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let (plan, status, interval, period_end, cancel_at_period_end, sub_id) =
        row.ok_or_else(|| not_found("organization not found"))?;

    let mut out = json!({
        "status": status,
        "plan": plan,
        "interval": interval,
        "current_period_end": period_end,
        "cancel_at_period_end": cancel_at_period_end,
    });

    // Overlay live Stripe detail when we have a subscription and billing is set up.
    if let Some(sid) = sub_id.as_deref() {
        if let Ok((billing, _)) = billing_and_org(&state) {
            match stripe_handler::get_subscription(&state.http, billing, sid).await {
                Ok(detail) => {
                    if let (Value::Object(base), Value::Object(extra)) = (&mut out, detail) {
                        for (k, v) in extra {
                            if !v.is_null() {
                                base.insert(k, v);
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!("stripe get_subscription({sid}) failed: {e}"),
            }
        }
    }
    Ok(Json(out).into_response())
}

/// `POST /api/business/organizations/{org_id}/credits/purchase` — one-off top-up
/// via Stripe Checkout (owner/admin).
pub async fn purchase(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<PurchaseReq>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let (billing, org_cfg) = billing_and_org(&state)?;
    if body.credits_amount <= 0 || body.credits_amount > 1_000_000 {
        return Err(bad_request(
            "credits_amount must be between 1 and 1,000,000",
        ));
    }

    // Bill the top-up to the org's existing Stripe customer when there is one, so
    // subscription invoices and top-up invoices accumulate under one customer
    // instead of a trail of guests.
    let customer: Option<String> =
        sqlx::query_scalar("SELECT stripe_customer_id FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;

    let url = stripe_handler::create_org_purchase_checkout(
        &state.http,
        billing,
        org_cfg,
        &org_id,
        body.credits_amount,
        customer.as_deref(),
    )
    .await
    .map_err(|e| {
        tracing::error!("org purchase checkout failed: {e}");
        bad_gateway()
    })?;
    Ok(Json(json!({ "url": url })).into_response())
}

/// `GET /api/business/organizations/{org_id}/credits` — balance + last 50 ledger
/// rows (owner/admin).
pub async fn credits(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<LedgerQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let balance: i32 =
        sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    let before = match q.before.as_deref() {
        None => None,
        Some(raw) => Some(parse_cursor(raw).ok_or_else(|| {
            (StatusCode::BAD_REQUEST, "invalid cursor".to_string()).into_response()
        })?),
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let (txns, next_cursor) = ledger_page(pool, org_id, limit, before)
        .await
        .map_err(db_err)?;

    Ok(Json(json!({
        "balance": balance,
        "transactions": txns,
        "next_cursor": next_cursor,
    }))
    .into_response())
}

/// `GET /api/business/organizations/{org_id}/credits/export` — the whole ledger as CSV
/// (owner/admin), so a finance team can reconcile it against an invoice without paging.
///
/// Capped at 50 000 rows; a spreadsheet that long is not a useful reconciliation tool and
/// an unbounded export is an easy way to hold a connection open.
pub async fn credits_export(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let (rows, _) = ledger_page(pool, org_id, 50_000, None)
        .await
        .map_err(db_err)?;
    // A cell that starts with = + - @ is a formula to a spreadsheet; the description can
    // carry text a customer typed, so neutralise it.
    let cell = |v: &str| {
        let safe = if v.starts_with(['=', '+', '-', '@']) {
            format!("'{v}")
        } else {
            v.to_string()
        };
        format!("\"{}\"", safe.replace('"', "\"\""))
    };
    let mut out = String::from("created_at,type,amount,call_id,description\n");
    for r in rows {
        out.push_str(&format!(
            "{},{},{},{},{}\n",
            r.created_at.to_rfc3339(),
            cell(&r.kind),
            r.amount,
            r.call_id.map(|c| c.to_string()).unwrap_or_default(),
            cell(r.description.as_deref().unwrap_or("")),
        ));
    }
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"credits-ledger.csv\"",
            ),
        ],
        out,
    )
        .into_response())
}

/// `GET /api/business/organizations/{org_id}/invoices` — the org's invoices,
/// grouped by calendar month, newest first (owner/admin — spec 0109 R3).
///
/// Subscription renewals and credit top-ups land in the same list: from the
/// buyer's side they are all just documents for a month.
pub async fn invoices(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let rows = crate::invoices::list(pool, crate::invoices::Owner::Org(org_id))
        .await
        .map_err(db_err)?;
    Ok(Json(json!({ "months": crate::invoices::group_by_month(rows) })).into_response())
}

/// `GET /api/business/organizations/{org_id}/invoices/{invoice_id}/pdf` —
/// resolve the invoice's current download URL (owner/admin). The role check
/// happens before the ownership check, so a member of another org cannot even
/// probe ids.
pub async fn invoice_pdf(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, invoice_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    Ok(crate::api::invoice_pdf_url(&state, crate::invoices::Owner::Org(org_id), invoice_id).await)
}

/// `POST /api/business/stripe/webhook` — Stripe events for org billing. Verified
/// with the org webhook secret; grants are idempotent via `stripe_events`.
pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(org_cfg) = state
        .config
        .billing
        .as_ref()
        .and_then(|b| b.org_billing.as_ref())
    else {
        return svc_unavailable("org billing not configured");
    };
    let Some(pool) = state.pool.as_ref() else {
        return svc_unavailable("database not configured");
    };

    let sig = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !stripe_handler::verify_stripe_signature(&org_cfg.webhook_secret, &body, sig) {
        return (StatusCode::BAD_REQUEST, "invalid signature").into_response();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid json").into_response();
    };
    let event_id = event["id"].as_str().unwrap_or("");
    let event_type = event["type"].as_str().unwrap_or("");
    if event_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing event id").into_response();
    }

    match handle_event(
        pool,
        org_cfg,
        event_id,
        event_type,
        &event["data"]["object"],
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            // 500 so Stripe retries a transient DB failure.
            tracing::error!("org webhook {event_type} failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "webhook error").into_response()
        }
    }
}

async fn handle_event(
    pool: &Pool,
    org_cfg: &OrgBillingConfig,
    event_id: &str,
    event_type: &str,
    obj: &Value,
) -> Result<(), sqlx::Error> {
    match event_type {
        // `async_payment_succeeded` covers delayed methods (bank transfer, etc.) whose
        // `completed` arrives unpaid and settles later (M5).
        "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
            match obj["mode"].as_str() {
                Some("subscription") => {
                    if let Some(org_id) = obj_org_id(obj) {
                        sqlx::query(
                            "UPDATE organizations SET
                            stripe_customer_id = $2,
                            stripe_subscription_id = $3,
                            plan = COALESCE($4, plan),
                            subscription_interval = $5,
                            subscription_status = 'active',
                            updated_at = now()
                         WHERE id = $1",
                        )
                        .bind(org_id)
                        .bind(obj["customer"].as_str())
                        .bind(obj["subscription"].as_str())
                        .bind(obj["metadata"]["plan"].as_str())
                        .bind(obj["metadata"]["interval"].as_str())
                        .execute(pool)
                        .await?;
                    }
                }
                Some("payment") => {
                    // M5: only grant credits once the payment has actually settled.
                    if obj["payment_status"].as_str() != Some("paid") {
                        return Ok(());
                    }
                    let credits = obj["metadata"]["credits"]
                        .as_str()
                        .and_then(|s| s.parse::<i32>().ok())
                        .unwrap_or(0);
                    if let Some(org_id) = obj_org_id(obj) {
                        // An org that tops up before ever subscribing has no
                        // customer yet. Claim the one Checkout just created, so
                        // the invoice this session produced can be resolved back
                        // to the org and the next top-up reuses it.
                        if let Some(customer) = obj["customer"].as_str() {
                            sqlx::query(
                                "UPDATE organizations SET stripe_customer_id = $2, updated_at = now()
                                 WHERE id = $1 AND stripe_customer_id IS NULL",
                            )
                            .bind(org_id)
                            .bind(customer)
                            .execute(pool)
                            .await?;
                        }
                        if credits > 0 {
                            grant(
                                pool, event_id, event_type, org_id, credits, "purchase", None, None,
                            )
                            .await?;
                        }
                    }
                }
                _ => {}
            }
        }
        "invoice.payment_succeeded" | "invoice.finalized" => {
            if let Some(customer) = obj["customer"].as_str() {
                let org: Option<(Uuid, String)> = sqlx::query_as(
                    "SELECT id, plan FROM organizations WHERE stripe_customer_id = $1",
                )
                .bind(customer)
                .fetch_optional(pool)
                .await?;
                if let Some((org_id, org_plan)) = org {
                    // Record the document first — it is worth keeping whether or
                    // not this invoice carries a credit grant (spec 0109 R3).
                    record_org_invoice(pool, org_id, obj).await;

                    if event_type != "invoice.payment_succeeded" {
                        return Ok(());
                    }

                    // Only a recognised PLAN price grants the monthly credit
                    // allowance. This used to fall back to "assume the org's
                    // current plan, monthly" for any unrecognised price — which
                    // was harmless while top-ups produced no invoice at all, but
                    // spec 0109 turned on `invoice_creation`, so a top-up now
                    // also lands here. Its inline `price_data` carries no price
                    // id, so the fallback would have handed out a full month of
                    // subscription credits on top of the credits just bought.
                    //
                    // Matching on the configured price ids — rather than on
                    // Stripe's `subscription` link, whose location has moved
                    // between API versions — keeps this decision on data we own.
                    let price_id = invoice_line_price_id(obj);
                    let Some((plan, interval)) =
                        price_id.and_then(|p| org_cfg.plan_interval_for_price(p))
                    else {
                        if is_subscription_invoice(obj) {
                            // A real renewal we cannot price: the org is owed
                            // credits and will not get them. Loud on purpose —
                            // it means the configured price ids drifted.
                            tracing::error!(
                                %org_id, %event_id, ?price_id, org_plan = %org_plan,
                                "subscription invoice has no configured price — no credits granted"
                            );
                        }
                        return Ok(());
                    };
                    let credits = org_cfg.grant_credits(plan, interval);
                    let period_end = obj
                        .pointer("/lines/data/0/period/end")
                        .or_else(|| obj.get("period_end"))
                        .and_then(|v| v.as_i64());
                    grant(
                        pool,
                        event_id,
                        event_type,
                        org_id,
                        credits,
                        "subscription_grant",
                        period_end,
                        Some((plan, interval)),
                    )
                    .await?;
                }
            }
        }
        "customer.subscription.updated" => {
            if let Some(sub_id) = obj["id"].as_str() {
                let status = map_status(obj["status"].as_str());
                let period_end = obj["current_period_end"]
                    .as_i64()
                    .and_then(|s| DateTime::from_timestamp(s, 0));
                sqlx::query(
                    "UPDATE organizations SET
                        subscription_status = $2,
                        cancel_at_period_end = COALESCE($3, cancel_at_period_end),
                        current_period_end = COALESCE($4, current_period_end),
                        updated_at = now()
                     WHERE stripe_subscription_id = $1",
                )
                .bind(sub_id)
                .bind(status)
                .bind(obj["cancel_at_period_end"].as_bool())
                .bind(period_end)
                .execute(pool)
                .await?;
            }
        }
        "customer.subscription.deleted" => {
            if let Some(sub_id) = obj["id"].as_str() {
                sqlx::query(
                    "UPDATE organizations SET subscription_status = 'canceled', updated_at = now()
                     WHERE stripe_subscription_id = $1",
                )
                .bind(sub_id)
                .execute(pool)
                .await?;
            }
        }
        "invoice.payment_failed" => {
            if let Some(customer) = obj["customer"].as_str() {
                sqlx::query(
                    "UPDATE organizations SET subscription_status = 'past_due', updated_at = now()
                     WHERE stripe_customer_id = $1",
                )
                .bind(customer)
                .execute(pool)
                .await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Atomic, idempotent credit grant: dedupe the event via `stripe_events`, then
/// (only on first sight) add credits + write the ledger row and optionally bump
/// the subscription status/period/plan — all in one transaction.
#[allow(clippy::too_many_arguments)]
async fn grant(
    pool: &Pool,
    event_id: &str,
    event_type: &str,
    org_id: Uuid,
    credits: i32,
    kind: &str,
    period_end_unix: Option<i64>,
    plan_interval: Option<(&str, &str)>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO stripe_events (id, type) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
    )
    .bind(event_id)
    .bind(event_type)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        tx.rollback().await?; // already processed
                              // Not an error — a Stripe retry or a manual resend of an event we have
                              // already honoured. Logged so a replay that grants nothing is
                              // distinguishable from one that was never processed at all.
        tracing::info!(%org_id, %event_id, %event_type, "stripe event already granted — skipped");
        return Ok(());
    }
    if credits > 0 {
        sqlx::query(
            "UPDATE organizations SET credits_balance = credits_balance + $2, updated_at = now()
             WHERE id = $1",
        )
        .bind(org_id)
        .bind(credits)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO organization_credits_transactions (org_id, amount, type, description)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(org_id)
        .bind(credits)
        .bind(kind)
        .bind("stripe grant")
        .execute(&mut *tx)
        .await?;
    }
    if let Some((plan, interval)) = plan_interval {
        let period_end = period_end_unix.and_then(|s| DateTime::from_timestamp(s, 0));
        sqlx::query(
            "UPDATE organizations SET
                subscription_status = 'active',
                current_period_end = COALESCE($2, current_period_end),
                plan = $3,
                subscription_interval = $4,
                updated_at = now()
             WHERE id = $1",
        )
        .bind(org_id)
        .bind(period_end)
        .bind(plan)
        .bind(interval)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    // Say so, out loud.
    //
    // Only the FAILURE to price an invoice was ever logged, so a grant that never
    // happened looked exactly like one that happened quietly — which is how a
    // broken price lookup went unnoticed until a customer paid for Enterprise and
    // received nothing. A successful grant is the event worth seeing: it says the
    // money arrived AND the credits followed.
    tracing::info!(
        %org_id,
        %event_id,
        %event_type,
        kind,
        credits,
        plan = plan_interval.map(|(p, _)| p).unwrap_or("-"),
        interval = plan_interval.map(|(_, i)| i).unwrap_or("-"),
        "org credits granted"
    );
    Ok(())
}

/// The price id on an invoice's first line, wherever Stripe is putting it today.
///
/// Stripe has moved this field across API versions exactly as it moved the
/// subscription link (see [`is_subscription_invoice`], which already checks
/// every known location). The lesson was not applied here, and the cost was
/// total: reading only the legacy `price.id` yielded `None` on a current API
/// version, the grant was skipped, and **no subscription ever handed out its
/// credits**. A customer paid for Enterprise and received nothing.
///
/// Newest first, so a current payload costs one lookup.
fn invoice_line_price_id(obj: &Value) -> Option<&str> {
    const PATHS: [&str; 3] = [
        // 2025+ API versions.
        "/lines/data/0/pricing/price_details/price",
        // The shape this code was written against.
        "/lines/data/0/price/id",
        // Pre-Prices API, still emitted for very old subscriptions.
        "/lines/data/0/plan/id",
    ];
    PATHS
        .iter()
        .find_map(|path| obj.pointer(path).and_then(|v| v.as_str()))
        .filter(|id| !id.is_empty())
}

/// Does this invoice belong to a subscription?
///
/// Stripe moved the link from the top-level `subscription` field to
/// `parent.subscription_details.subscription`, and the line item carries it too.
/// All three are checked so the answer does not depend on the pinned API version
/// — getting this wrong means either a missed monthly grant or a double one.
fn is_subscription_invoice(obj: &Value) -> bool {
    obj.get("subscription").is_some_and(|v| !v.is_null())
        || obj
            .pointer("/parent/subscription_details/subscription")
            .is_some_and(|v| !v.is_null())
        || obj
            .pointer("/lines/data/0/subscription")
            .is_some_and(|v| !v.is_null())
        || obj
            .pointer("/lines/data/0/parent/subscription_item_details/subscription")
            .is_some_and(|v| !v.is_null())
}

/// Best-effort invoice persistence. A failure here must never fail the webhook:
/// Stripe would retry an event whose credit grant already committed, and the
/// document can always be re-recorded from a later event.
async fn record_org_invoice(pool: &Pool, org_id: Uuid, obj: &Value) {
    let Some(inv) = crate::invoices::parse_stripe_invoice(obj) else {
        return;
    };
    if let Err(e) = crate::invoices::upsert(pool, crate::invoices::Owner::Org(org_id), &inv).await {
        tracing::error!(%org_id, "org invoice upsert failed: {e}");
    }
}

/// `org_id` from a Checkout Session object: metadata first, then client_reference_id.
fn obj_org_id(obj: &Value) -> Option<Uuid> {
    obj["metadata"]["org_id"]
        .as_str()
        .or_else(|| obj["client_reference_id"].as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// Map a Stripe subscription status to our coarse status.
fn map_status(status: Option<&str>) -> &'static str {
    match status {
        Some("active") | Some("trialing") => "active",
        Some("past_due") | Some("unpaid") => "past_due",
        Some("canceled") | Some("incomplete_expired") => "canceled",
        _ => "active",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The payload that cost a customer their credits: a current-API invoice,
    /// where the price lives under `pricing.price_details` and the legacy
    /// `price.id` this code used to read simply is not there.
    #[test]
    fn reads_the_price_from_a_current_api_invoice() {
        let inv = json!({
            "lines": { "data": [ {
                "pricing": { "price_details": { "price": "price_ent_monthly" } }
            } ] }
        });
        assert_eq!(invoice_line_price_id(&inv), Some("price_ent_monthly"));
    }

    #[test]
    fn still_reads_the_legacy_and_pre_prices_shapes() {
        let legacy = json!({ "lines": { "data": [ { "price": { "id": "price_biz" } } ] } });
        assert_eq!(invoice_line_price_id(&legacy), Some("price_biz"));

        let ancient = json!({ "lines": { "data": [ { "plan": { "id": "plan_old" } } ] } });
        assert_eq!(invoice_line_price_id(&ancient), Some("plan_old"));
    }

    /// A top-up invoice carries inline `price_data` and no price id at all. It
    /// must stay unpriced: matching it to a plan would hand out a month of
    /// subscription credits on top of the credits just bought.
    #[test]
    fn a_top_up_invoice_has_no_plan_price() {
        let topup = json!({
            "lines": { "data": [ { "price_data": { "unit_amount": 100 } } ] }
        });
        assert_eq!(invoice_line_price_id(&topup), None);
        assert_eq!(invoice_line_price_id(&json!({})), None);
        assert_eq!(
            invoice_line_price_id(&json!({ "lines": { "data": [ { "price": { "id": "" } } ] } })),
            None,
            "an empty id is not an id"
        );
    }

    /// The credit allowance published with each plan comes from `ORG_CREDITS_*`,
    /// so the dashboard and the marketing site never keep their own copy of a
    /// number that lives in config. An annual invoice grants twelve months at
    /// once.
    #[test]
    fn published_plan_credits_come_from_config() {
        let cfg = crate::config::OrgBillingConfig {
            webhook_secret: String::new(),
            success_url: String::new(),
            cancel_url: String::new(),
            portal_return_url: String::new(),
            credit_unit_amount_cents: 100,
            business_monthly_price_id: "p_bm".into(),
            business_annual_price_id: "p_ba".into(),
            enterprise_monthly_price_id: "p_em".into(),
            enterprise_annual_price_id: "p_ea".into(),
            business_monthly_credits: 1000,
            enterprise_monthly_credits: 5000,
        };
        assert_eq!(cfg.grant_credits("business", "month"), 1000);
        assert_eq!(cfg.grant_credits("enterprise", "month"), 5000);
        assert_eq!(cfg.grant_credits("business", "year"), 12_000);
        assert_eq!(cfg.grant_credits("enterprise", "year"), 60_000);
        // An unknown plan falls back to the cheaper allowance rather than the
        // richer one — a misconfiguration must not give credits away.
        assert_eq!(cfg.grant_credits("platinum", "month"), 1000);
    }

    /// The current shape wins when several are present, so an API version that
    /// emits both cannot resolve to a stale price.
    #[test]
    fn the_newest_shape_wins() {
        let both = json!({
            "lines": { "data": [ {
                "pricing": { "price_details": { "price": "price_new" } },
                "price": { "id": "price_old" }
            } ] }
        });
        assert_eq!(invoice_line_price_id(&both), Some("price_new"));
    }
}
