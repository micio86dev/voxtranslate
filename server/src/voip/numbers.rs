//! Buying, verifying and keeping telephone numbers (spec 0115).
//!
//! The first thing in this product that costs money **before** a call: a one-off purchase,
//! then a monthly charge that recurs whether or not anybody dials. That is a different
//! billing shape from a metered call, and it is where the brief's *provider cost + 20%
//! markup* applies — via [`NumberMarkupPolicy`], which lives in `pricing.rs` and is the
//! only place that multiplication happens.

// Every handler returns `Result<Response, Response>` — the Business API convention.
#![allow(clippy::result_large_err)]

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::business::audit::log_audit_event;
use crate::business::credits::{deduct_org_credits_tx, OrgCharge};
use crate::business::{db_err, not_found, require_pool, require_role, ADMIN, MEMBER};
use crate::middleware::AuthUser;
use crate::telephony::{
    NumberKind, NumberOffer, NumberSearch, NumberStatus, OrderRef, ProviderError, ProviderNumberId,
    PurchaseRequest, E164,
};
use crate::voip::pricing::{credits_ceil, NumberMarkupPolicy};
use crate::voip::routes::refuse;
use crate::AppState;

/// Ledger kinds. Distinct from the call kinds so a monthly number charge is never mistaken
/// for a call somebody made.
pub const KIND_PURCHASE: &str = "voip_number_purchase";
pub const KIND_RENEWAL: &str = "voip_number_renewal";

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    country: String,
    #[serde(default)]
    area_code: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<u8>,
}

#[derive(Debug, Deserialize)]
pub struct BuyBody {
    e164: String,
    country: String,
    #[serde(default)]
    area_code: Option<String>,
    /// The type searched for. Without it a toll-free offer was looked up among local numbers
    /// and refused as no longer available.
    #[serde(default)]
    kind: Option<String>,
    /// The caller's key. The same key must buy the same number once, however many times a
    /// flaky network makes the client retry.
    purchase_key: String,
}

/// The markup policy from configuration, built once per request.
fn markup(state: &AppState) -> Result<NumberMarkupPolicy, Response> {
    let cfg = state
        .config
        .voip
        .as_ref()
        .ok_or_else(|| not_found("voip is not enabled"))?;
    let rate = Decimal::try_from(cfg.number_markup)
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured"))?;
    NumberMarkupPolicy::new(rate)
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured"))
}

fn provider(state: &AppState) -> Result<&dyn crate::telephony::TelephonyProvider, Response> {
    state
        .telephony
        .as_deref()
        .ok_or_else(|| not_found("voip is not enabled"))
}

/// Map a provider failure onto something a customer can act on.
///
/// `Unsupported` is its own code rather than a 500: an account that cannot search or buy
/// numbers is a configuration fact, and telling the user "try again" would be wrong.
fn provider_err(e: ProviderError) -> Response {
    match e {
        ProviderError::Unsupported { .. } => {
            refuse(StatusCode::NOT_IMPLEMENTED, "numbers_unsupported")
        }
        ProviderError::Unauthorized | ProviderError::AccountBlocked => {
            refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured")
        }
        _ => refuse(StatusCode::BAD_GATEWAY, "provider_unavailable"),
    }
}

/// `GET …/voip/numbers/search` — what is available, at what the CUSTOMER would pay.
pub async fn search(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<SearchQuery>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    // Looking is a member action; spending the organisation's money is not (R7).
    require_role(pool, org_id, user.user_id, MEMBER).await?;
    let policy = markup(&state)?;

    let offers = provider(&state)?
        .search_numbers(NumberSearch {
            country: q.country.clone(),
            area_code: q.area_code.clone(),
            kind: q.kind.as_deref().map(NumberKind::parse),
            limit: q.limit.unwrap_or(10),
        })
        .await
        .map_err(provider_err)?;

    // What a regulator will ask for, BEFORE anything is paid. The offer itself rarely says, so
    // the carrier's own list for this country and type is read. `null` = it could not be read,
    // which the page says; an empty list means nothing is asked.
    let documents: Option<Vec<String>> = provider(&state)?
        .list_requirements(&crate::telephony::RequirementQuery {
            country: q.country.clone(),
            kind: q
                .kind
                .as_deref()
                .map_or(NumberKind::Local, NumberKind::parse),
            action: crate::telephony::RequirementAction::Ordering,
        })
        .await
        .map(|specs| specs.into_iter().map(|s| s.name).collect())
        .map_err(|e| tracing::warn!(error = %e, "could not read a number's requirements"))
        .ok();

    // Only customer prices cross the boundary. What the carrier charges us is ours, the
    // same rule `CallDetailRow` follows for a call's provider cost.
    let priced: Vec<_> = offers
        .iter()
        .map(|o| {
            let misconfigured = |_| refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured");
            let monthly = policy
                .customer_price(o.monthly_cost)
                .map_err(misconfigured)?;
            let setup = policy.customer_price(o.setup_cost).map_err(misconfigured)?;
            Ok(json!({
                "e164": o.e164,
                "country": o.country,
                "kind": o.kind.as_str(),
                "monthly": monthly.to_string(),
                "setup": setup.to_string(),
                // What is charged the moment the number is bought: the first month plus the
                // set-up fee. Added HERE, in decimal, so the figure on the confirm step is the
                // figure on the invoice — a sum done on a float in the browser is how they
                // come apart by a cent.
                "total_due_now": (monthly + setup).to_string(),
                "currency": o.currency,
                "regulatory_requirement": o.regulatory_requirement,
                // null = the carrier did not say. Never rendered as "no".
                "sms": (!o.features.is_empty()).then(|| o.features.iter().any(|f| f == "sms")),
                "emergency": (!o.features.is_empty())
                    .then(|| o.features.iter().any(|f| f == "emergency")),
            }))
        })
        .collect::<Result<_, Response>>()?;

    Ok(Json(json!({ "offers": priced, "required_documents": documents })).into_response())
}

/// Find the offer for one specific number, so the price comes from the carrier rather than
/// from the client.
///
/// The purchase response does not carry a price, so this re-runs the search the user just
/// ran and matches the number. A number no longer on offer is refused rather than bought at
/// a guessed price — the same fail-closed rule `RateDeck::lookup` applies to a call.
async fn offer_for(state: &AppState, body: &BuyBody) -> Result<NumberOffer, Response> {
    let offers = provider(state)?
        .search_numbers(NumberSearch {
            country: body.country.clone(),
            area_code: body.area_code.clone(),
            kind: body.kind.as_deref().map(NumberKind::parse),
            limit: 10,
        })
        .await
        .map_err(provider_err)?;
    offers
        .into_iter()
        .find(|o| o.e164 == body.e164)
        .ok_or_else(|| refuse(StatusCode::CONFLICT, "number_unavailable"))
}

/// How soon after a REGULATED purchase the sweep looks at it for the first time (spec
/// 0119, design D8). Short enough that an organisation which never opens the requirements
/// panel still profits quickly from an already-approved reusable group in the same
/// combination — `reconcile_due` (`voip::regulatory`) is what actually reads this, and
/// before this constant existed nothing ever set the column at all, so a freshly bought
/// number sat unswept until an admin visited the panel: a Telnyx deadline cancellation
/// never failed it, and D8's own reuse never ran.
const INITIAL_REGULATORY_CHECK_SECS: i64 = 2 * 60;

/// The sweep's first scheduled check for a freshly purchased number, or `None` if there is
/// nothing for it to poll.
///
/// `None` unless the purchase left the number `pending_regulatory` WITH a sub-order id —
/// a provider bug, or a legacy code path, that reports regulatory status without an order
/// must leave the row unscheduled forever rather than jam `reconcile_due` on an id it does
/// not have. `reconcile_due` already requires `provider_sub_order_id IS NOT NULL`; this is
/// what keeps `regulatory_next_check_at` honestly `NULL` to match, exactly the way a
/// legacy pre-feature row (`regulatory_unlinked`) is read today.
fn initial_regulatory_check_at(
    status: NumberStatus,
    order: Option<&OrderRef>,
) -> Option<chrono::DateTime<Utc>> {
    (status == NumberStatus::PendingRegulatory && order.is_some())
        .then(|| Utc::now() + Duration::seconds(INITIAL_REGULATORY_CHECK_SECS))
}

/// `POST …/voip/numbers` — buy one.
pub async fn buy(
    State(state): State<AppState>,
    user: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<BuyBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    let policy = markup(&state)?;

    let dest =
        E164::parse(&body.e164).map_err(|_| refuse(StatusCode::BAD_REQUEST, "number_not_e164"))?;

    // Already bought under this key? Answer with the number rather than buying another.
    // Checked before the carrier is touched, so a retry costs nothing at all.
    let existing: Option<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, e164, status FROM voip_numbers WHERE org_id = $1 AND purchase_key = $2",
    )
    .bind(org_id)
    .bind(&body.purchase_key)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    if let Some((id, e164, status)) = existing {
        return Ok(Json(json!({ "id": id, "e164": e164, "status": status })).into_response());
    }

    let offer = offer_for(&state, &body).await?;
    let customer_monthly = policy
        .customer_price(offer.monthly_cost)
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured"))?;
    let customer_setup = policy
        .customer_price(offer.setup_cost)
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "voip_misconfigured"))?;

    // Can they pay for it at all? Asked BEFORE the carrier, because the carrier's setup
    // fee is ours to eat once it has sold a number: an organisation with no credits could
    // otherwise buy-and-release in a loop and cost us a setup fee every time. The charge
    // below stays authoritative (a race between this read and it still ends in a release);
    // this read only keeps the common case away from the carrier.
    // The first month is paid up front, with the setup fee: the carrier bills us the monthly
    // fee the day we buy, so a customer who bought and then waited thirty days for the first
    // renewal had a month of the line for nothing. Renewals then charge at +30 days as before.
    let setup_charge = credits_ceil(customer_setup).saturating_add(credits_ceil(customer_monthly));
    if setup_charge > 0 {
        let balance: i32 =
            sqlx::query_scalar("SELECT credits_balance FROM organizations WHERE id = $1")
                .bind(org_id)
                .fetch_one(pool)
                .await
                .map_err(db_err)?;
        if i64::from(balance) < i64::from(setup_charge) {
            return Err(refuse(StatusCode::PAYMENT_REQUIRED, "insufficient_credits"));
        }
    }

    // The carrier FIRST, the charge second. A number that was never bought must never be
    // charged for, and the reverse ordering — charge, then discover the carrier refused —
    // leaves a customer paying for nothing and us writing an apology.
    let bought = provider(&state)?
        .purchase_number(PurchaseRequest {
            e164: dest.as_str().to_string(),
            idempotency_key: body.purchase_key.clone(),
        })
        .await
        .map_err(provider_err)?;

    // The carrier took the order and refused it in the same breath: nothing was bought.
    if bought.status == NumberStatus::Failed {
        return Err(refuse(StatusCode::CONFLICT, "number_unavailable"));
    }

    let mut tx = pool.begin().await.map_err(db_err)?;
    // Setup fee plus the first month, charged once. The next monthly charge is the renewal
    // thirty days out, so no month is billed twice.
    let charge = setup_charge;
    if charge > 0 {
        match deduct_org_credits_tx(
            &mut tx,
            org_id,
            charge,
            KIND_PURCHASE,
            None,
            Some(user.user_id),
            // The number, and nothing else. `KIND_PURCHASE` is the machine-readable
            // half and it is what a client translates from; an English sentence stored
            // here could never be right for every future reader of the row, because a
            // ledger entry outlives the session that wrote it and is read by whoever
            // opens the books. Data in the row, copy in the client.
            &dest.masked(),
        )
        .await
        .map_err(db_err)?
        {
            OrgCharge::Charged { .. } => {}
            OrgCharge::Insufficient { .. } => {
                // The number is already bought at this point. Releasing it immediately is
                // the honest repair: we do not keep something the customer cannot pay for,
                // and we do not bill them for it either.
                if let Err(e) = provider(&state)?
                    .release_number(&bought.provider_number_id, dest.as_str())
                    .await
                {
                    tracing::error!(
                        error = %e,
                        provider_number_id = %bought.provider_number_id.0,
                        "ORPHANED NUMBER: bought at the carrier, not paid for, and the release failed"
                    );
                }
                return Err(refuse(StatusCode::PAYMENT_REQUIRED, "insufficient_credits"));
            }
        }
    }

    // An order still in progress goes to the same sweep as one waiting on paperwork: both are
    // settled by asking the carrier. `ordering` on its own is a state nothing ever revisits.
    let waiting = bought.status == NumberStatus::Ordering && bought.order.is_some();
    let status = if bought.regulatory_requirement.is_some() || waiting {
        NumberStatus::PendingRegulatory
    } else {
        bought.status
    };
    // Only `active` may ever be presented as caller id (D4, spec 0119 R5's amendment to
    // 0115 R4). Before this, every purchase was inserted `outbound_enabled = TRUE`, which
    // meant `resolve_caller_id` would present a `pending_regulatory` number the regulator
    // had not cleared — a latent bug this change closes rather than perpetuates.
    let outbound_enabled = status == NumberStatus::Active;
    // design D8: without this, `reconcile_due` (which only ever picks rows with
    // `regulatory_next_check_at IS NOT NULL`) never discovers a freshly bought regulated
    // number until an admin opens the requirements panel — a Telnyx deadline cancellation
    // would never fail it, and an already-approved reusable group would never auto-attach.
    let regulatory_next_check_at = initial_regulatory_check_at(status, bought.order.as_ref());

    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO voip_numbers
            (org_id, provider, provider_number_id, e164, country, outbound_enabled,
             verification_status, status, status_reason, regulatory_requirement,
             provider_monthly_usd, provider_setup_usd, markup_rate,
             customer_monthly_usd, customer_setup_usd, currency,
             purchase_key, next_renewal_at,
             provider_order_id, provider_sub_order_id, number_kind,
             regulatory_next_check_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'verified', $7, $8, $8, $9, $10, $11, $12, $13, $14,
                 $15, $16, $17, $18, $19, $20)
         RETURNING id",
    )
    .bind(org_id)
    .bind(provider(&state)?.metadata().id)
    .bind(bought.provider_number_id.as_str())
    .bind(dest.as_str())
    .bind(dest.region())
    .bind(outbound_enabled)
    .bind(status.as_str())
    .bind(bought.regulatory_requirement.as_deref())
    .bind(offer.monthly_cost)
    .bind(offer.setup_cost)
    .bind(policy.markup())
    .bind(customer_monthly)
    .bind(customer_setup)
    .bind(&offer.currency)
    .bind(&body.purchase_key)
    .bind(Utc::now() + Duration::days(30))
    .bind(bought.order.as_ref().map(|o| o.order_id.as_str()))
    .bind(bought.order.as_ref().map(|o| o.sub_order_id.as_str()))
    .bind(offer.kind.as_str())
    .bind(regulatory_next_check_at)
    .fetch_one(&mut *tx)
    .await;
    let committed = match inserted {
        Ok(id) => tx.commit().await.map(|()| id),
        Err(e) => Err(e),
    };
    let id = match committed {
        Ok(id) => id,
        Err(e) => {
            // The carrier has sold us the number and we could not record it. The charge went
            // down with the transaction, so the customer pays nothing — and neither may we
            // be left holding a line nobody owns. Give it back at once. If THAT fails too the
            // number is orphaned at the carrier, which only a human can reconcile, so it is
            // logged at error level with the carrier's own id.
            tracing::error!(error = %e, "number bought but not recorded; releasing it");
            if let Err(re) = provider(&state)?
                .release_number(&bought.provider_number_id, dest.as_str())
                .await
            {
                tracing::error!(
                    error = %re,
                    provider_number_id = %bought.provider_number_id.0,
                    "ORPHANED NUMBER: bought at the carrier, not recorded, and the release failed"
                );
            }
            return Err(db_err(e));
        }
    };

    log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.number.purchased",
        "voip_number",
        id,
        json!({ "e164": dest.masked(), "charged_credits": charge }),
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "e164": dest.as_str(),
            "status": status.as_str(),
            "monthly": customer_monthly.to_string(),
            "setup": customer_setup.to_string(),
            "regulatory_requirement": bought.regulatory_requirement,
        })),
    )
        .into_response())
}

/// `POST …/voip/numbers/{id}/verify` — prove the organisation owns a number it holds
/// elsewhere, so it may be presented as caller id.
pub async fn verify(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let e164: Option<String> =
        sqlx::query_scalar("SELECT e164 FROM voip_numbers WHERE id = $1 AND org_id = $2")
            .bind(number_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    let Some(e164) = e164 else {
        return Err(not_found("number not found"));
    };
    let parsed =
        E164::parse(&e164).map_err(|_| refuse(StatusCode::BAD_REQUEST, "number_not_e164"))?;

    let started = provider(&state)?
        .start_caller_id_verification(&parsed)
        .await
        .map_err(provider_err)?;

    // Recorded as PENDING, never as verified. The status that lets a number be presented
    // is only ever written when the provider says the check passed.
    sqlx::query(
        "UPDATE voip_numbers SET verification_id = $3, verification_status = 'pending',
                                 updated_at = now()
          WHERE id = $1 AND org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .bind(&started.id)
    .execute(pool)
    .await
    .map_err(db_err)?;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "verification_status": "pending",
            "method": match started.method {
                crate::telephony::VerificationMethod::Call => "call",
                crate::telephony::VerificationMethod::Sms => "sms",
            },
            "code": started.code,
        })),
    )
        .into_response())
}

/// `POST …/voip/numbers/{id}/verify/check` — has it passed yet?
pub async fn verify_check(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT verification_id FROM voip_numbers WHERE id = $1 AND org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some(Some(verification_id)) = row else {
        return Err(not_found("no verification is in flight for that number"));
    };

    let state_now = provider(&state)?
        .check_caller_id_verification(&verification_id)
        .await
        .map_err(provider_err)?;

    sqlx::query(
        "UPDATE voip_numbers SET verification_status = $3, updated_at = now()
          WHERE id = $1 AND org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .bind(state_now.as_str())
    .execute(pool)
    .await
    .map_err(db_err)?;

    Ok(Json(json!({ "verification_status": state_now.as_str() })).into_response())
}

/// `DELETE …/voip/numbers/{id}` — give a number back.
///
/// Irreversible from the customer's point of view: somebody else may hold that number an
/// hour later. The product asks twice before it gets here.
pub async fn release(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT e164, provider_number_id FROM voip_numbers WHERE id = $1 AND org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some((e164, provider_number_id)) = row else {
        return Err(not_found("number not found"));
    };

    if let Some(id) = provider_number_id {
        provider(&state)?
            .release_number(&ProviderNumberId(id), &e164)
            .await
            .map_err(provider_err)?;
    }

    // Kept as a row in `released`, not deleted: calls made from this number still refer to
    // it, and an organisation asking "what happened to our Milan line" deserves an answer.
    sqlx::query(
        "UPDATE voip_numbers
            SET status = 'released', outbound_enabled = FALSE, inbound_enabled = FALSE,
                is_default = FALSE, next_renewal_at = NULL, updated_at = now()
          WHERE id = $1 AND org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(db_err)?;

    let parsed_for_audit = E164::parse(&e164).ok();
    // A number that was purchased and released within the same minute is exactly the
    // pattern worth being able to trace later — this write is the only record of who
    // pulled the trigger (the release() itself never touches `status_reason`).
    log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.number.released",
        "voip_number",
        number_id,
        // Masked: the trail records WHICH line, not a full number a reader of the log could
        // dial. (The number itself stays on the row, which is access-controlled.)
        json!({ "e164": parsed_for_audit.map(|n| n.masked()).unwrap_or_default() }),
    );

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Release a number at the carrier. `true` when it is gone (or there is no provider to
/// ask), `false` when the carrier refused and the attempt must be repeated.
async fn provider_release(
    provider: Option<&dyn crate::telephony::TelephonyProvider>,
    provider_number_id: &str,
    e164: &str,
) -> bool {
    let Some(p) = provider else {
        return false;
    };
    p.release_number(&ProviderNumberId(provider_number_id.to_string()), e164)
        .await
        .is_ok()
}

/// Charge the numbers whose month is up (spec 0115 R6).
///
/// The only irreversible act in a number's life is release, and this sweep may not perform
/// it. A renewal the wallet cannot cover **suspends** — the number stays ours, the
/// organisation is told, and a human decides before anything is lost. A business losing its
/// telephone number over a card that expired is a failure nobody recovers from by writing
/// an apology; the grace period costs us the carrier's monthly fee, which is a bounded,
/// deliberate loss.
///
/// A number whose owner chose to stop renewing is released at the carrier when its paid
/// period ends (`cancel_at_period_end`), without a charge.
///
/// Returns how many numbers were renewed, for the caller to log.
pub async fn renew_due(
    pool: &crate::db::Pool,
    provider: Option<&dyn crate::telephony::TelephonyProvider>,
    grace_days: i64,
    batch: i64,
) -> Result<(u64, u64), sqlx::Error> {
    /// `(id, org, e164, monthly price, cancel at period end, carrier number id)`.
    type DueRow = (Uuid, Uuid, String, Option<Decimal>, bool, Option<String>);
    let due: Vec<DueRow> = sqlx::query_as(
        "SELECT id, org_id, e164, customer_monthly_usd, cancel_at_period_end,
                provider_number_id
           FROM voip_numbers
          WHERE status IN ('active', 'suspended')
            AND next_renewal_at IS NOT NULL
            AND next_renewal_at <= now()
          ORDER BY next_renewal_at
          LIMIT $1",
    )
    .bind(batch)
    .fetch_all(pool)
    .await?;

    let mut renewed = 0u64;
    let mut suspended = 0u64;

    for (id, org_id, e164, monthly, cancel_at_period_end, provider_number_id) in due {
        // The customer asked not to renew and the period they paid for is over: give the
        // number back instead of charging for another month. Only ever on their own explicit
        // request, never as a consequence of an unpaid renewal (that suspends, see below).
        if cancel_at_period_end {
            let released = match provider_number_id {
                Some(pid) => provider_release(provider, &pid, &e164).await,
                None => true,
            };
            if released {
                // A failed write must not abort the rest of the due batch: every other
                // number's renewal waits behind this loop. The carrier release is
                // idempotent (a number it no longer holds is success), so the next sweep
                // repeats both steps harmlessly and the row catches up.
                match sqlx::query(
                    "UPDATE voip_numbers
                        SET status = 'released', outbound_enabled = FALSE,
                            inbound_enabled = FALSE, is_default = FALSE,
                            next_renewal_at = NULL, status_reason = 'cancelled_by_customer',
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(id)
                .execute(pool)
                .await
                {
                    Ok(_) => tracing::info!(
                        number = %id,
                        org = %org_id,
                        "number released at the end of its paid period"
                    ),
                    Err(e) => tracing::error!(
                        number = %id,
                        org = %org_id,
                        "number released at the carrier but the record was not updated; will retry: {e}"
                    ),
                }
            } else {
                // Left due: the next sweep retries. Never charged in the meantime.
                tracing::error!(number = %id, org = %org_id, "could not release a cancelled number at the carrier; will retry");
            }
            continue;
        }
        // The price recorded on the row, not today's. An eighteen-month-old number renews
        // at what the customer agreed to, which is the whole point of the snapshot.
        let charge = monthly.map(credits_ceil).unwrap_or(0);
        let mut tx = pool.begin().await?;

        let outcome = if charge > 0 {
            deduct_org_credits_tx(
                &mut tx,
                org_id,
                charge,
                KIND_RENEWAL,
                None,
                None,
                // Data, not copy — see the purchase charge above. `KIND_RENEWAL` says
                // what this is, in whatever language the reader asked for.
                &e164,
            )
            .await?
        } else {
            OrgCharge::Charged { balance_after: 0 }
        };

        match outcome {
            OrgCharge::Charged { .. } => {
                sqlx::query(
                    "UPDATE voip_numbers
                        SET next_renewal_at = next_renewal_at + interval '30 days',
                            status = 'active', suspended_at = NULL, status_reason = NULL,
                            outbound_enabled = TRUE, updated_at = now()
                      WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                renewed += 1;
            }
            OrgCharge::Insufficient { .. } => {
                // Suspended, never released. `outbound_enabled = FALSE` stops the number
                // being presented while it is unpaid; `resolve_caller_id` already refuses
                // anything that is not outbound-enabled, so nothing else has to remember.
                sqlx::query(
                    "UPDATE voip_numbers
                        SET status = 'suspended',
                            suspended_at = COALESCE(suspended_at, now()),
                            status_reason = 'insufficient_credits',
                            outbound_enabled = FALSE,
                            next_renewal_at = next_renewal_at + interval '1 day',
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                suspended += 1;
                tracing::warn!(
                    number = %id,
                    org = %org_id,
                    grace_days,
                    "voip number suspended: the organisation could not cover its renewal"
                );
            }
        }
        tx.commit().await?;
    }

    Ok((renewed, suspended))
}

#[derive(Debug, Deserialize)]
pub struct RenewalBody {
    /// `true` = do not renew; the number is released when the paid period ends.
    /// `false` = keep it (undo).
    cancel: bool,
}

/// `POST …/voip/numbers/{id}/renewal` (admin) — stop (or resume) renewing a number.
///
/// Nothing is released now: the customer has paid for the month, so the line stays theirs
/// until `next_renewal_at`. Reversible until then, which is why it is a flag and not a
/// release.
pub async fn set_renewal(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<RenewalBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    let updated: Option<Option<chrono::DateTime<Utc>>> = sqlx::query_scalar(
        "UPDATE voip_numbers SET cancel_at_period_end = $3, updated_at = now()
          WHERE id = $1 AND org_id = $2 AND status IN ('active', 'suspended')
          RETURNING next_renewal_at",
    )
    .bind(number_id)
    .bind(org_id)
    .bind(body.cancel)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    let Some(ends_at) = updated else {
        return Err(not_found("number not found"));
    };

    log_audit_event(
        pool,
        org_id,
        user.user_id,
        if body.cancel {
            "voip.number.renewal_cancelled"
        } else {
            "voip.number.renewal_resumed"
        },
        "voip_number",
        number_id,
        json!({}),
    );
    Ok(Json(json!({ "cancel_at_period_end": body.cancel, "ends_at": ends_at })).into_response())
}

/// Forwarding is not executed, so it may no longer be CHOSEN. A number that already says so
/// keeps it, and can still be saved, until somebody changes it.
///
/// What is missing: the carrier adapter has no way to bridge two legs, and the second leg
/// would cost money that no hold covers.
async fn refuse_new_forward(
    pool: &crate::db::Pool,
    current: &'static str,
    number_id: Uuid,
) -> Result<(), Response> {
    let now: Option<String> = sqlx::query_scalar(current)
        .bind(number_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    if now.as_deref() == Some("forward") {
        return Ok(());
    }
    Err(refuse(StatusCode::CONFLICT, "forward_not_supported"))
}

/// Why no number here can take calls yet, or `None` when they can.
pub fn inbound_blocker(state: &AppState) -> Option<&'static str> {
    match state.config.voip.as_ref() {
        Some(c) if !c.inbound_enabled => Some("inbound_unavailable"),
        Some(c) if c.inbound_cost_per_minute <= 0.0 => Some("inbound_price_missing"),
        Some(_) => None,
        None => Some("inbound_unavailable"),
    }
}

#[derive(Debug, Deserialize)]
pub struct InboundBody {
    enabled: bool,
}

/// `PUT …/voip/numbers/{id}/inbound` (admin+) — take calls on this number, or stop.
pub async fn set_inbound(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<InboundBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;
    if body.enabled {
        if let Some(why) = inbound_blocker(&state) {
            return Err(refuse(StatusCode::CONFLICT, why));
        }
    }
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM voip_numbers WHERE id = $1 AND org_id = $2")
            .bind(number_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    match status.as_deref() {
        None => return Err(not_found("number not found")),
        Some("active") => {}
        Some(_) if body.enabled => return Err(refuse(StatusCode::CONFLICT, "number_not_active")),
        Some(_) => {}
    }
    sqlx::query("UPDATE voip_numbers SET inbound_enabled = $2, updated_at = now() WHERE id = $1")
        .bind(number_id)
        .bind(body.enabled)
        .execute(pool)
        .await
        .map_err(db_err)?;
    log_audit_event(
        pool,
        org_id,
        user.user_id,
        "voip.number.inbound_changed",
        "voip_number",
        number_id,
        json!({ "enabled": body.enabled }),
    );
    Ok(Json(json!({ "inbound_enabled": body.enabled })).into_response())
}

#[derive(Debug, Deserialize)]
pub struct RoutingBody {
    /// `owners` | `users` | `team`.
    ring_mode: String,
    #[serde(default)]
    ring_user_ids: Vec<Uuid>,
    #[serde(default)]
    ring_team_id: Option<Uuid>,
    #[serde(default)]
    ring_seconds: Option<i32>,
    /// `voicemail` | `forward` | `refuse`.
    no_answer_action: String,
    #[serde(default)]
    forward_to: Option<String>,
    #[serde(default)]
    stranger_language: Option<String>,
    #[serde(default)]
    project_id: Option<Uuid>,
    #[serde(default)]
    record: bool,
    #[serde(default)]
    transcribe: bool,
    #[serde(default)]
    consent_policy: Option<String>,
}

/// `GET …/voip/numbers/{id}/routing` — what happens when somebody calls this number.
pub async fn get_routing(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;

    let owns: Option<bool> =
        sqlx::query_scalar("SELECT true FROM voip_numbers WHERE id = $1 AND org_id = $2")
            .bind(number_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    if owns.is_none() {
        return Err(not_found("number not found"));
    }

    let row: Option<crate::voip::inbound::RoutingRow> = sqlx::query_as(&format!(
        "SELECT {} FROM voip_number_routing WHERE number_id = $1",
        crate::voip::inbound::ROUTING_COLUMNS
    ))
    .bind(number_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    // An unconfigured number is not an error: it rings the owners, which is exactly what
    // the defaults say. Returning them rather than a 404 means the form opens filled in
    // with what will actually happen, instead of blank.
    let row = row.unwrap_or_else(|| {
        crate::voip::inbound::RoutingRow::default_for(
            state
                .config
                .voip
                .as_ref()
                .map(|c| c.ring_seconds_default)
                .unwrap_or(25),
        )
    });

    Ok(Json(row).into_response())
}

/// `PUT …/voip/numbers/{id}/routing`
pub async fn put_routing(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<RoutingBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    // Changing where a company's calls go is an administrative act.
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    if !matches!(body.ring_mode.as_str(), "owners" | "users" | "team") {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_ring_mode"));
    }
    if !matches!(
        body.no_answer_action.as_str(),
        "voicemail" | "forward" | "refuse"
    ) {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_no_answer_action"));
    }

    // A forward with nowhere to forward to is a call that dies silently at the moment it
    // matters most, so it is refused at configuration time rather than at 3am.
    let forward_to = match (body.no_answer_action.as_str(), body.forward_to.as_deref()) {
        ("forward", Some(raw)) => Some(
            E164::parse(raw)
                .map_err(|_| refuse(StatusCode::BAD_REQUEST, "number_not_e164"))?
                .as_str()
                .to_string(),
        ),
        ("forward", None) => return Err(refuse(StatusCode::BAD_REQUEST, "forward_to_required")),
        _ => None,
    };

    let owns: Option<bool> =
        sqlx::query_scalar("SELECT true FROM voip_numbers WHERE id = $1 AND org_id = $2")
            .bind(number_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    if owns.is_none() {
        return Err(not_found("number not found"));
    }
    if body.no_answer_action == "forward" {
        refuse_new_forward(
            pool,
            "SELECT no_answer_action FROM voip_number_routing WHERE number_id = $1",
            number_id,
        )
        .await?;
    }
    // Only our own people and teams can be rung: the notification names who is calling.
    let ours: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (
                    SELECT 1 FROM unnest($2::uuid[]) AS u(id)
                     WHERE NOT EXISTS (SELECT 1 FROM organization_members m
                                        WHERE m.org_id = $1 AND m.user_id = u.id))
            AND ($3::uuid IS NULL
                 OR EXISTS (SELECT 1 FROM teams t WHERE t.id = $3 AND t.org_id = $1))",
    )
    .bind(org_id)
    .bind(&body.ring_user_ids)
    .bind(body.ring_team_id)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;
    if !ours {
        return Err(refuse(StatusCode::BAD_REQUEST, "ring_target_not_in_org"));
    }
    let consent = body.consent_policy.as_deref().unwrap_or("press_key");
    if !matches!(consent, "notice_only" | "press_key") {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_consent_policy"));
    }
    if let Some(project) = body.project_id {
        let ours: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1 AND org_id = $2)",
        )
        .bind(project)
        .bind(org_id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        if !ours {
            return Err(refuse(StatusCode::BAD_REQUEST, "project_not_in_org"));
        }
    }

    sqlx::query(
        "INSERT INTO voip_number_routing
            (number_id, org_id, ring_mode, ring_user_ids, ring_team_id, ring_seconds,
             no_answer_action, forward_to, stranger_language, project_id, record, transcribe,
             consent_policy)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (number_id) DO UPDATE SET
            ring_mode = EXCLUDED.ring_mode,
            ring_user_ids = EXCLUDED.ring_user_ids,
            ring_team_id = EXCLUDED.ring_team_id,
            ring_seconds = EXCLUDED.ring_seconds,
            no_answer_action = EXCLUDED.no_answer_action,
            forward_to = EXCLUDED.forward_to,
            stranger_language = EXCLUDED.stranger_language,
            project_id = EXCLUDED.project_id,
            record = EXCLUDED.record,
            transcribe = EXCLUDED.transcribe,
            consent_policy = EXCLUDED.consent_policy,
            updated_at = now()",
    )
    .bind(number_id)
    .bind(org_id)
    .bind(&body.ring_mode)
    .bind(&body.ring_user_ids)
    .bind(body.ring_team_id)
    .bind(body.ring_seconds.unwrap_or(25).clamp(5, 120))
    .bind(&body.no_answer_action)
    .bind(forward_to.as_deref())
    .bind(body.stranger_language.as_deref())
    .bind(body.project_id)
    .bind(body.record)
    .bind(body.transcribe)
    .bind(consent)
    .execute(pool)
    .await
    .map_err(db_err)?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A week of opening times as the database holds them.
#[derive(Debug, sqlx::FromRow, Serialize)]
struct HoursRow {
    timezone: String,
    opens_at: Vec<i32>,
    closes_at: Vec<i32>,
    closed_action: String,
    closed_forward_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct HoursBody {
    /// IANA, e.g. `Europe/Rome`.
    timezone: String,
    /// Seven entries, Monday first, minutes from midnight. `-1` (or a short array) means
    /// closed that day.
    opens_at: Vec<i32>,
    closes_at: Vec<i32>,
    /// `voicemail` | `forward` | `refuse`.
    closed_action: String,
    #[serde(default)]
    closed_forward_to: Option<String>,
}

/// `GET …/voip/numbers/{id}/hours`
pub async fn get_hours(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, MEMBER).await?;

    let row: Option<HoursRow> = sqlx::query_as(
        "SELECT h.timezone, h.opens_at, h.closes_at, h.closed_action, h.closed_forward_to
           FROM voip_business_hours h
           JOIN voip_numbers n ON n.id = h.number_id AND n.org_id = $2
          WHERE h.number_id = $1",
    )
    .bind(number_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;

    // `configured: false` rather than a 404, because "no hours" is a real and meaningful
    // state — the number is always open — and the screen has to be able to say so.
    Ok(match row {
        Some(row) => {
            let mut out = serde_json::to_value(&row).unwrap_or_else(|_| json!({}));
            out["configured"] = json!(true);
            Json(out)
        }
        None => Json(json!({ "configured": false })),
    }
    .into_response())
}

/// `PUT …/voip/numbers/{id}/hours`
pub async fn put_hours(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<HoursBody>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    // Parsed here so a typo is refused while somebody is looking at it, rather than
    // discovered at 3am by `is_open` falling back to UTC.
    if body.timezone.parse::<chrono_tz::Tz>().is_err() {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_timezone"));
    }
    if !matches!(
        body.closed_action.as_str(),
        "voicemail" | "forward" | "refuse"
    ) {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_no_answer_action"));
    }
    let forward = match (
        body.closed_action.as_str(),
        body.closed_forward_to.as_deref(),
    ) {
        ("forward", Some(raw)) => Some(
            E164::parse(raw)
                .map_err(|_| refuse(StatusCode::BAD_REQUEST, "number_not_e164"))?
                .as_str()
                .to_string(),
        ),
        ("forward", None) => return Err(refuse(StatusCode::BAD_REQUEST, "forward_to_required")),
        _ => None,
    };

    let owns: Option<bool> =
        sqlx::query_scalar("SELECT true FROM voip_numbers WHERE id = $1 AND org_id = $2")
            .bind(number_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    if owns.is_none() {
        return Err(not_found("number not found"));
    }
    if body.closed_action == "forward" {
        refuse_new_forward(
            pool,
            "SELECT closed_action FROM voip_business_hours WHERE number_id = $1",
            number_id,
        )
        .await?;
    }

    // Padded to seven days with "closed". A short week is stored as what it means rather
    // than left for the reader to interpret.
    let pad = |v: &[i32]| -> Vec<i32> {
        (0..7)
            .map(|i| {
                v.get(i)
                    .copied()
                    .filter(|m| (0..1440).contains(m))
                    .unwrap_or(-1)
            })
            .collect()
    };

    sqlx::query(
        "INSERT INTO voip_business_hours
            (number_id, org_id, timezone, opens_at, closes_at, closed_action,
             closed_forward_to)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (number_id) DO UPDATE SET
            timezone = EXCLUDED.timezone,
            opens_at = EXCLUDED.opens_at,
            closes_at = EXCLUDED.closes_at,
            closed_action = EXCLUDED.closed_action,
            closed_forward_to = EXCLUDED.closed_forward_to,
            updated_at = now()",
    )
    .bind(number_id)
    .bind(org_id)
    .bind(&body.timezone)
    .bind(pad(&body.opens_at))
    .bind(pad(&body.closes_at))
    .bind(&body.closed_action)
    .bind(forward.as_deref())
    .execute(pool)
    .await
    .map_err(db_err)?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE …/voip/numbers/{id}/hours` — back to always open.
pub async fn clear_hours(
    State(state): State<AppState>,
    user: AuthUser,
    Path((org_id, number_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Response> {
    let pool = require_pool(&state)?;
    require_role(pool, org_id, user.user_id, ADMIN).await?;

    sqlx::query(
        "DELETE FROM voip_business_hours h
          USING voip_numbers n
          WHERE h.number_id = $1 AND n.id = h.number_id AND n.org_id = $2",
    )
    .bind(number_id)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(db_err)?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telephony::{OrderRef, SubOrderId};

    #[test]
    fn a_regulated_purchase_with_a_sub_order_id_is_scheduled_a_few_minutes_out() {
        // Closes the gap a legacy `pending_regulatory` row without an order id already
        // exposed: `reconcile_due` only ever picks rows with `regulatory_next_check_at
        // IS NOT NULL`, and nothing set it at purchase time, so a freshly bought number
        // sat unswept until an admin opened the panel — a Telnyx deadline cancellation
        // never failed it, and design D8's automatic reuse of an already-approved group
        // never ran.
        let order = OrderRef {
            order_id: "mock-order-1".into(),
            sub_order_id: SubOrderId("mock-suborder-1".into()),
        };
        let scheduled = initial_regulatory_check_at(NumberStatus::PendingRegulatory, Some(&order))
            .expect("a regulated purchase with a sub-order id must be scheduled");
        let delta = (scheduled - Utc::now()).num_seconds();
        assert!(
            (INITIAL_REGULATORY_CHECK_SECS - 10..=INITIAL_REGULATORY_CHECK_SECS).contains(&delta),
            "expected ~{INITIAL_REGULATORY_CHECK_SECS}s, got {delta}s"
        );
    }

    #[test]
    fn an_unregulated_purchase_is_never_scheduled() {
        assert!(initial_regulatory_check_at(NumberStatus::Active, None).is_none());
    }

    #[test]
    fn a_regulated_status_without_a_sub_order_id_is_never_scheduled() {
        // The defensive gap itself: a provider (or a legacy code path) reporting
        // regulatory status with no order to poll must leave the row unscheduled
        // forever rather than jam the sweep on an id it does not have — the sweep's own
        // `reconcile_due` already requires `provider_sub_order_id IS NOT NULL`, and this
        // is what keeps `regulatory_next_check_at` honestly NULL to match.
        assert!(initial_regulatory_check_at(NumberStatus::PendingRegulatory, None).is_none());
    }
}
