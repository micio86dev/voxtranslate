//! Placing a translated telephone call (spec 0111, §4 sequence).
//!
//! The order of operations is the design, and it is chosen so that nothing irreversible
//! happens before everything reversible has been checked:
//!
//! 1. Normalise the destination — a typo must not reach a carrier.
//! 2. Load the world (policy, live counts, today's spend, the rate) in one place.
//! 3. Run [`policy::check`] — every refusal happens here, **before** the provider exists.
//! 4. Price it.
//! 5. Create the rows.
//! 6. **Reserve the credits**, atomically. This is the last point at which "no" is free.
//! 7. Only now, dial.
//!
//! Step 6 before step 7 is what makes concurrent dials safe. Reversing them would let two
//! calls start against one balance and discover the problem after the carrier had already
//! connected them.

use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use sqlx::FromRow;
use uuid::Uuid;

use crate::config::VoipConfig;
use crate::db::Pool;
use crate::engine::EngineMetadata;
use crate::telephony::{DialRequest, E164Error, TelephonyProvider, E164};
use crate::voip::consent::{self, CaptureIntent, ConsentPolicy, RefusedAction};
use crate::voip::policy::{self, DialContext, GlobalPolicy, OrgPolicy, RolloutStage};
use crate::voip::pricing::{self, MarginPolicy, ProviderCost, Quote, Rate};
use crate::voip::reservation::{self, ReserveOutcome};
use crate::voip::session;
use crate::voip::state::{CallState, FailureReason};

/// Why a request was refused, in a form a route handler can turn into a status code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoipError {
    /// The destination is not a usable telephone number.
    BadNumber(E164Error),
    /// A policy, credit or provider refusal. Carries the stable reason the dashboard
    /// localises.
    Refused(FailureReason),
    /// Misconfiguration that should stop the deployment being used, not just this call.
    Misconfigured(&'static str),
    /// Storage failed. Deliberately opaque — a database error must not become an API
    /// payload.
    Storage,
}

impl VoipError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadNumber(e) => e.code(),
            Self::Refused(r) => r.as_str(),
            Self::Misconfigured(_) => "voip_misconfigured",
            Self::Storage => "storage_error",
        }
    }
}

impl From<sqlx::Error> for VoipError {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}

/// What the dialer is told before the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteView {
    pub destination: String,
    pub destination_masked: String,
    pub country: String,
    /// USD per minute the customer will be charged.
    pub price_per_minute: Decimal,
    pub currency: String,
    /// Credits that will be held when the call starts.
    pub reserve_credits: i32,
    /// The org pool right now.
    pub balance_credits: i32,
    pub engine_id: String,
    pub recording: bool,
    pub transcription: bool,
    pub consent_policy: &'static str,
    /// Whether the announcement will be played, and in which language.
    pub disclosure_language: Option<String>,
}

/// A call that has been created and handed to the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallCreated {
    pub call_id: Uuid,
    pub session_id: Uuid,
    /// The room the telephone was joined into.
    ///
    /// Returned so the caller's browser can join it. Without this the call is a telephone
    /// talking to an empty room: the engine translates a speaker into "the room's other
    /// languages", and a room with only the phone in it has none — so nothing is
    /// translated, in either direction, and the call is silent for both parties.
    pub room: String,
    pub status: CallState,
    pub reserved_credits: i32,
    pub price_per_minute: Decimal,
}

/// What the caller asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialOptions {
    pub destination: String,
    pub source_language: String,
    pub target_language: String,
    pub engine_id: String,
    pub project_id: Option<Uuid>,
    pub caller_id: Option<String>,
    pub record: bool,
    pub transcribe: bool,
    pub ai_analysis: bool,
    /// The two halves of `ai_analysis`, chosen separately: a summary does not imply a
    /// sentiment read. Only the org's spend and the sweep tell them apart; the spoken
    /// disclosure still names one "AI analysis" (`consent::CaptureIntent`).
    pub ai_summary: bool,
    pub ai_sentiment: bool,
    /// Minutes to size the credit hold against. Clamped to the org's maximum duration —
    /// holding more than the call can possibly cost is just money the org cannot spend
    /// elsewhere.
    pub estimated_minutes: i32,
    /// One client-chosen key per click of "Call". The same key never dials twice: a repeat
    /// answers with the call that already exists. `None` (old clients, tests) = no dedupe.
    pub attempt_key: Option<String>,
}

/// The per-org settings row, as stored.
#[derive(Debug, Clone, FromRow)]
struct OrgSettingsRow {
    enabled: bool,
    allowed_countries: Vec<String>,
    blocked_countries: Vec<String>,
    allow_international: bool,
    home_country: Option<String>,
    consent_policy: String,
    consent_refused_action: String,
    recording_enabled: bool,
    transcription_enabled: bool,
    ai_analysis_enabled: bool,
    ai_summary_enabled: bool,
    ai_sentiment_enabled: bool,
    max_call_minutes: i32,
    max_concurrent_per_user: i32,
    max_concurrent_per_org: i32,
    monthly_spend_limit_credits: Option<i32>,
    default_engine_id: Option<String>,
    require_project: bool,
}

/// Resolved org configuration.
#[derive(Debug, Clone)]
pub struct OrgSettings {
    pub policy: OrgPolicy,
    /// ISO 3166-1 alpha-2, or `None` when the org has not set one.
    pub home_country: Option<String>,
    pub consent_policy: ConsentPolicy,
    pub consent_refused_action: RefusedAction,
    pub recording_enabled: bool,
    pub transcription_enabled: bool,
    /// Summary OR sentiment: the old single switch, kept as the OR so nothing that reads it
    /// has to change.
    pub ai_analysis_enabled: bool,
    pub ai_summary_enabled: bool,
    pub ai_sentiment_enabled: bool,
    pub max_call_minutes: i32,
    pub default_engine_id: Option<String>,
    pub require_project: bool,
}

impl OrgSettings {
    /// What an organization gets before anybody opens its VoIP settings: **able to dial,
    /// recording nothing**.
    ///
    /// This used to be off entirely, on the reasoning that enabling VoIP should be an
    /// explicit administrative act with an audit trail behind it. That reasoning belonged
    /// to a closed beta. In general availability it means every new customer meets
    /// `DestinationNotAllowed` until somebody remembers to write a row — a silent refusal
    /// that reads as a broken product, for a feature they are already paying for.
    ///
    /// The row was never what kept the spend honest anyway: `policy::entitlement` refuses
    /// any organization without a live Business/Enterprise subscription, in every rollout
    /// stage, whatever this says. That check is the one holding the money.
    ///
    /// Recording, transcription and AI analysis stay **off**, and the consent policy stays
    /// `PressKey`. Those are not convenience switches — they decide whether a person on
    /// the other end of a phone line is recorded. A default that captures someone nobody
    /// asked is a different kind of mistake from a default that refuses a call.
    fn default_for_new_org() -> Self {
        Self {
            policy: OrgPolicy {
                enabled: true,
                ..OrgPolicy::default()
            },
            home_country: None,
            consent_policy: ConsentPolicy::PressKey,
            consent_refused_action: RefusedAction::ContinueUnrecorded,
            recording_enabled: false,
            transcription_enabled: false,
            ai_analysis_enabled: false,
            ai_summary_enabled: false,
            ai_sentiment_enabled: false,
            max_call_minutes: 60,
            default_engine_id: None,
            require_project: false,
        }
    }
}

/// Load an org's VoIP settings. Absent ⇒ [`OrgSettings::default_for_new_org`].
pub async fn load_org_settings(pool: &Pool, org_id: Uuid) -> Result<OrgSettings, sqlx::Error> {
    let row: Option<OrgSettingsRow> = sqlx::query_as(
        "SELECT enabled, allowed_countries, blocked_countries, allow_international,
                home_country, consent_policy, consent_refused_action, recording_enabled,
                transcription_enabled, ai_analysis_enabled, ai_summary_enabled,
                ai_sentiment_enabled, max_call_minutes,
                max_concurrent_per_user, max_concurrent_per_org,
                monthly_spend_limit_credits, default_engine_id, require_project
         FROM voip_org_settings WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await?;

    Ok(match row {
        None => OrgSettings::default_for_new_org(),
        Some(r) => {
            // A row written before the split (or by anything that still sets only the old
            // switch) means both halves, exactly as it did then.
            let legacy_on =
                r.ai_analysis_enabled && !r.ai_summary_enabled && !r.ai_sentiment_enabled;
            OrgSettings {
                policy: OrgPolicy {
                    enabled: r.enabled,
                    allowed_countries: r.allowed_countries,
                    blocked_countries: r.blocked_countries,
                    allow_international: r.allow_international,
                    max_concurrent_per_user: r.max_concurrent_per_user,
                    max_concurrent_per_org: r.max_concurrent_per_org,
                    monthly_spend_limit_credits: r.monthly_spend_limit_credits,
                },
                home_country: r.home_country,
                consent_policy: ConsentPolicy::parse(&r.consent_policy),
                consent_refused_action: RefusedAction::parse(&r.consent_refused_action),
                recording_enabled: r.recording_enabled,
                transcription_enabled: r.transcription_enabled,
                ai_analysis_enabled: legacy_on || r.ai_summary_enabled || r.ai_sentiment_enabled,
                ai_summary_enabled: r.ai_summary_enabled || legacy_on,
                ai_sentiment_enabled: r.ai_sentiment_enabled || legacy_on,
                max_call_minutes: r.max_call_minutes,
                default_engine_id: r.default_engine_id,
                require_project: r.require_project,
            }
        }
    })
}

/// Build the deployment-wide half of the policy from configuration.
pub fn global_policy(cfg: &VoipConfig) -> GlobalPolicy {
    GlobalPolicy {
        rollout_stage: RolloutStage::parse(&cfg.rollout_stage),
        require_eu_processing: cfg.require_eu_processing,
        max_destination_rate: pricing::usd_from_config(cfg.max_destination_rate),
        daily_provider_spend_limit: pricing::usd_from_config(cfg.daily_provider_spend_limit),
        max_concurrent_global: cfg.max_concurrent_global,
        allow_international: cfg.allow_international,
        allowed_countries: cfg.allowed_countries.clone(),
        blocked_countries: cfg.blocked_countries.clone(),
        china_enabled: cfg.china_enabled,
        china_require_validated_route: cfg.china_require_validated_route,
    }
}

/// Advisory-lock key for call admission.
///
/// One constant key, so the count-then-insert that enforces the concurrency caps is
/// serialised across the whole deployment. That sounds heavy and is not: dials are a few
/// per second at most, and the lock is held for one COUNT and one INSERT. A per-org key
/// would be cheaper and would leave `max_concurrent_global` racy, which is exactly the
/// hole R6 says must not exist.
const ADMISSION_LOCK: i64 = 0x0111_0000_0001;

/// Live call counts: `(user, org, global)`.
///
/// One statement, so the three numbers describe the same instant. Three separate queries
/// could each be true and jointly wrong.
///
/// Reading them is still only a **snapshot**: it is what the dialer's quote is priced
/// against, and it is deliberately unlocked there because a quote makes no commitment.
/// The enforcement copy lives inside [`dial`]'s transaction, under [`ADMISSION_LOCK`].
pub async fn live_counts(
    pool: &Pool,
    org_id: Uuid,
    user_id: Uuid,
) -> Result<(i32, i32, i32), sqlx::Error> {
    let row: (i64, i64, i64) = sqlx::query_as(LIVE_COUNTS_SQL)
        .bind(org_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok((row.0 as i32, row.1 as i32, row.2 as i32))
}

const LIVE_COUNTS_SQL: &str = "SELECT
            count(*) FILTER (WHERE user_id = $2)::bigint,
            count(*) FILTER (WHERE org_id = $1)::bigint,
            count(*)::bigint
         FROM voip_calls
         WHERE status IN ('created','dialing','ringing','answered','bridged','ending')";

/// Provider cost incurred today, USD. Falls back to the estimate for calls the provider
/// has not rated yet, so an unreconciled backlog cannot hide a spend spike.
pub async fn daily_spend(pool: &Pool) -> Result<Decimal, sqlx::Error> {
    let total: Option<Decimal> = sqlx::query_scalar(
        "SELECT COALESCE(SUM(COALESCE(actual_provider_cost_usd, estimated_cost_usd, 0)), 0)
         FROM voip_calls WHERE started_at >= date_trunc('day', now())",
    )
    .fetch_one(pool)
    .await?;
    Ok(total.unwrap_or(Decimal::ZERO))
}

/// Why a destination could not be priced, for logs and admin diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub enum RateOutcome {
    Found,
    /// Priced from a row older than the fresh window, with the safety margin applied.
    Stale,
    /// No row matches the destination prefix at all.
    NoRow,
    /// A row exists but is older than even the stale window.
    Expired,
}

/// Result of one rate lookup, with enough detail to explain a refusal.
#[derive(Debug, Clone)]
pub struct RateLookup {
    pub rate: Option<Rate>,
    pub outcome: RateOutcome,
    /// Matched destination prefix and its age, set whenever a row matched.
    pub matched_prefix: Option<String>,
    pub age_secs: Option<i64>,
}

/// Every deck row sharing the longest prefix that matches `dest`.
async fn deck_candidates(
    pool: &Pool,
    provider: &str,
    dest: &E164,
) -> Result<Vec<Rate>, sqlx::Error> {
    let rows: Vec<(String, String, Decimal, String, chrono::DateTime<Utc>)> = sqlx::query_as(
        "WITH best AS (
             SELECT max(length(prefix)) AS len FROM voip_rates
             WHERE provider = $1 AND $2 LIKE prefix || '%'
         )
         SELECT r.prefix, r.origination, r.cost_per_minute, r.description, r.fetched_at
         FROM voip_rates r, best
         WHERE r.provider = $1 AND $2 LIKE r.prefix || '%' AND length(r.prefix) = best.len",
    )
    .bind(provider)
    .bind(dest.digits())
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(prefix, origination, cost_per_minute, description, fetched_at)| Rate {
                prefix,
                cost_per_minute,
                raw_cost_per_minute: cost_per_minute,
                description,
                fetched_at,
                origination,
                stale: false,
                observed: false,
            },
        )
        .collect())
}

/// The deck row a call to `dest` is priced from, whatever its
/// age: the row an observed price stands in for.
pub(crate) async fn deck_row(
    pool: &Pool,
    provider: &str,
    dest: &E164,
    origin_digits: Option<&str>,
) -> Result<Option<Rate>, sqlx::Error> {
    let any_age = pricing::RateFreshness {
        fresh_max: Duration::days(365_000),
        stale_max: Duration::days(365_000),
        margin: Decimal::ZERO,
    };
    let rows = deck_candidates(pool, provider, dest).await?;
    Ok(pricing::pick_rate(rows, origin_digits, Utc::now(), any_age).ok())
}

/// Replace a deck price with the one the carrier was seen to charge, when that is newer.
///
/// The deck is a file downloaded by hand, and its age is paid for by the customer: past a
/// month it carries a 25% safety margin. A call the carrier has already invoiced for the same
/// row is better evidence — whether it came out dearer or cheaper — for as long as it is
/// itself recent.
async fn apply_observed_rate(
    pool: &Pool,
    provider: &str,
    rows: &mut [Rate],
    fresh_max: Duration,
) -> Result<(), sqlx::Error> {
    let Some(prefix) = rows.first().map(|r| r.prefix.clone()) else {
        return Ok(());
    };
    let seen: Vec<(String, Decimal, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT origination, rate_per_minute, observed_at FROM voip_rate_observations
          WHERE provider = $1 AND prefix = $2 AND rate_per_minute > 0
            AND observed_at > now() - make_interval(secs => $3)",
    )
    .bind(provider)
    .bind(&prefix)
    .bind(fresh_max.num_seconds() as f64)
    .fetch_all(pool)
    .await?;
    for (origination, rate, at) in seen {
        for r in rows
            .iter_mut()
            .filter(|r| r.origination == origination && at > r.fetched_at)
        {
            r.cost_per_minute = rate;
            r.raw_cost_per_minute = rate;
            r.fetched_at = at;
            r.observed = true;
        }
    }
    Ok(())
}

/// Longest-prefix rate lookup with origination preference and a stale window.
/// `None` rate refuses the call (R5). Logs the quote key so a refusal is explainable.
pub async fn lookup_rate_detailed(
    pool: &Pool,
    provider: &str,
    dest: &E164,
    origin_digits: Option<&str>,
    cfg: &VoipConfig,
) -> Result<RateLookup, sqlx::Error> {
    let now = Utc::now();
    let mut candidates = deck_candidates(pool, provider, dest).await?;
    apply_observed_rate(
        pool,
        provider,
        &mut candidates,
        Duration::seconds(cfg.rate_max_age_secs.max(1)),
    )
    .await?;
    let newest = candidates.iter().map(|r| r.fetched_at).max();
    let matched_prefix = candidates.first().map(|r| r.prefix.clone());
    let age_secs = newest.map(|t| now.signed_duration_since(t).num_seconds());
    let had_rows = !candidates.is_empty();

    let freshness = pricing::RateFreshness {
        fresh_max: Duration::seconds(cfg.rate_max_age_secs.max(1)),
        stale_max: Duration::seconds(
            cfg.rate_stale_max_age_secs
                .max(cfg.rate_max_age_secs)
                .max(1),
        ),
        margin: pricing::usd_from_config(cfg.rate_stale_margin.max(0.0)),
    };
    let rate = pricing::pick_rate(candidates, origin_digits, now, freshness).ok();
    let outcome = match (&rate, had_rows) {
        (Some(r), _) if r.stale => RateOutcome::Stale,
        (Some(_), _) => RateOutcome::Found,
        (None, true) => RateOutcome::Expired,
        (None, false) => RateOutcome::NoRow,
    };
    tracing::info!(
        provider,
        destination_prefix = ?matched_prefix,
        origination = ?rate.as_ref().map(|r| r.origination.as_str()),
        origin_known = origin_digits.is_some(),
        age_secs = ?age_secs,
        outcome = ?outcome,
        "voip rate quote key"
    );
    Ok(RateLookup {
        rate,
        outcome,
        matched_prefix,
        age_secs,
    })
}

/// Convenience wrapper used where only the price matters.
pub async fn lookup_rate(
    pool: &Pool,
    provider: &str,
    dest: &E164,
    origin_digits: Option<&str>,
    cfg: &VoipConfig,
) -> Result<Option<Rate>, sqlx::Error> {
    Ok(
        lookup_rate_detailed(pool, provider, dest, origin_digits, cfg)
            .await?
            .rate,
    )
}

/// Whether a recorded, in-country, unexpired route validation covers this destination.
pub async fn route_validated(
    pool: &Pool,
    provider: &str,
    dest: &E164,
) -> Result<bool, sqlx::Error> {
    let found: Option<bool> = sqlx::query_scalar(
        "SELECT true FROM voip_route_validations
         WHERE provider = $1 AND country = $2 AND valid
           AND tested_from_country = country
           AND (expires_at IS NULL OR expires_at > now())
         LIMIT 1",
    )
    .bind(provider)
    .bind(dest.region())
    .fetch_optional(pool)
    .await?;
    Ok(found.unwrap_or(false))
}

/// The full per-minute provider cost for one call.
///
/// Translation is counted **twice** (R13): both directions run for the whole call, the
/// same shape as Talk to Anyone and for the same reason — closing the idle direction would
/// lose the first clause of every turn.
///
/// Recording and its storage are only charged when recording is actually on, and they come
/// from configuration rather than from a literal. An earlier version wrote
/// `if recording { usd_from_config(0.0) } else { ZERO }` — both branches were zero, so a
/// recorded call was priced exactly like an unrecorded one and the margin floor was proven
/// against a cost that was too low. The floor is only as good as the cost fed to it.
pub fn provider_cost(
    cfg: &VoipConfig,
    rate: &Rate,
    engine: &EngineMetadata,
    recording: bool,
) -> ProviderCost {
    ProviderCost {
        telephony: rate.cost_per_minute,
        translation: pricing::usd_from_config(engine.cost_per_minute) * Decimal::TWO,
        media_streaming: pricing::usd_from_config(cfg.media_streaming_cost_per_minute),
        recording: if recording {
            pricing::usd_from_config(cfg.recording_cost_per_minute)
        } else {
            Decimal::ZERO
        },
        storage: if recording {
            pricing::usd_from_config(cfg.storage_cost_per_minute)
        } else {
            Decimal::ZERO
        },
        ancillary: Decimal::ZERO,
    }
}

/// What the rate lookup found, kept beside the price so a refusal can say WHY.
#[derive(Debug, Clone, PartialEq)]
pub struct RateDetail {
    pub outcome: RateOutcome,
    pub matched_prefix: Option<String>,
    pub age_secs: Option<i64>,
}

impl Default for RateDetail {
    fn default() -> Self {
        Self {
            outcome: RateOutcome::NoRow,
            matched_prefix: None,
            age_secs: None,
        }
    }
}

/// Everything the decision needs, loaded once.
pub struct DialWorld {
    pub org: OrgSettings,
    pub global: GlobalPolicy,
    pub rate: Option<Rate>,
    pub rate_detail: RateDetail,
    pub route_validated: bool,
    pub live_user: i32,
    pub live_org: i32,
    pub live_global: i32,
    pub daily_spend: Decimal,
}

/// Load the snapshot the policy check runs against.
pub async fn load_world(
    pool: &Pool,
    cfg: &VoipConfig,
    org_id: Uuid,
    user_id: Uuid,
    dest: &E164,
    origin_digits: Option<&str>,
) -> Result<DialWorld, sqlx::Error> {
    let (live_user, live_org, live_global) = live_counts(pool, org_id, user_id).await?;
    let org = load_org_settings(pool, org_id).await?;
    let looked = lookup_rate_detailed(pool, &cfg.provider, dest, origin_digits, cfg).await?;
    Ok(DialWorld {
        org,
        global: global_policy(cfg),
        rate_detail: RateDetail {
            outcome: looked.outcome,
            matched_prefix: looked.matched_prefix,
            age_secs: looked.age_secs,
        },
        rate: looked.rate,
        route_validated: route_validated(pool, &cfg.provider, dest).await?,
        live_user,
        live_org,
        live_global,
        daily_spend: daily_spend(pool).await?,
    })
}

/// Build the policy context from a loaded world. Split out so a caller can reuse one
/// `DialWorld` for both the quote and the dial without loading it twice.
#[allow(clippy::too_many_arguments)]
pub fn dial_context<'a>(
    dest: &'a E164,
    world: &'a DialWorld,
    subscription_active: bool,
    org_in_rollout_list: bool,
    tier_supports_eu_only: bool,
    provider_eu_telephony: bool,
) -> DialContext<'a> {
    DialContext {
        destination: dest,
        org: &world.org.policy,
        global: &world.global,
        subscription_active,
        org_in_rollout_list,
        tier_supports_eu_only,
        provider_eu_telephony,
        rate: world.rate.as_ref(),
        route_validated: world.route_validated,
        live_calls_user: world.live_user,
        live_calls_org: world.live_org,
        live_calls_global: world.live_global,
        daily_spend_usd: world.daily_spend,
        org_country: world.org.home_country.as_deref(),
    }
}

/// Resolve what will actually be captured, intersecting what the caller asked for with
/// what the org and the deployment permit.
///
/// Intersection, never union: a user cannot turn on recording an org has disabled, and an
/// org cannot turn on what the deployment has switched off.
pub fn capture_intent(cfg: &VoipConfig, org: &OrgSettings, opts: &DialOptions) -> CaptureIntent {
    CaptureIntent {
        recording: opts.record && org.recording_enabled && cfg.recording_enabled,
        transcription: opts.transcribe && org.transcription_enabled && cfg.transcription_enabled,
        ai_analysis: (opts.ai_summary && org.ai_summary_enabled)
            || (opts.ai_sentiment && org.ai_sentiment_enabled),
    }
    .normalised()
}

/// Why a capture the product offers is NOT happening on this call, one code per capture
/// (`None` = it is happening, or nothing was asked for and nothing is owed).
///
/// Stored on the call so the detail page can say "not requested" or "turned off for your
/// organisation" instead of hiding the section — a missing recording and a failed one used
/// to look identical. Codes are stable machine strings; the dashboard owns the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureReasons {
    pub recording: Option<&'static str>,
    pub transcription: Option<&'static str>,
    pub ai_analysis: Option<&'static str>,
}

pub fn capture_reasons(cfg: &VoipConfig, org: &OrgSettings, opts: &DialOptions) -> CaptureReasons {
    // The first thing standing in the way, in the order a customer can act on it: their own
    // click, then their organisation's setting, then the deployment's.
    let why = |asked: bool, org_on: bool, deployment_on: bool| -> Option<&'static str> {
        if !asked {
            Some("not_requested")
        } else if !org_on {
            Some("org_disabled")
        } else if !deployment_on {
            Some("deployment_disabled")
        } else {
            None
        }
    };
    let transcription = why(
        opts.transcribe,
        org.transcription_enabled,
        cfg.transcription_enabled,
    );
    // Asked for = either half asked for; permitted = the SAME half is also permitted by the
    // org. Mirrors `capture_intent`, so the reason can never say "happening" about an
    // analysis the intent just dropped (sentiment requested, only summary allowed).
    let asked = opts.ai_summary || opts.ai_sentiment;
    let permitted = (opts.ai_summary && org.ai_summary_enabled)
        || (opts.ai_sentiment && org.ai_sentiment_enabled);
    let ai_analysis = match why(asked, permitted || !asked, true) {
        // Asked for and allowed, but there is nothing to analyse without a transcript.
        None if transcription.is_some() => Some("needs_transcript"),
        other => other,
    };
    CaptureReasons {
        recording: why(opts.record, org.recording_enabled, cfg.recording_enabled),
        transcription,
        ai_analysis,
    }
}

/// The commercial floor every quote is built on.
///
/// The larger of the two floors: the same multiplier is applied to every line, so a price
/// that honours this one earns at least this much on the carrier leg BY ITSELF, for every
/// destination. A prefix that is expensive to reach can never be carried by the margin on the
/// translation. (A prefix whose price is unknown or too old is refused before this.)
pub fn margin_policy(cfg: &VoipConfig) -> Result<MarginPolicy, pricing::PricingError> {
    MarginPolicy::new(
        pricing::usd_from_config(cfg.min_gross_margin.max(cfg.min_destination_margin)),
        pricing::usd_from_config(cfg.cost_safety_buffer),
    )
}

/// The public part of a call's price, for `GET /api/engines` and the marketing site: every
/// line that does not depend on the destination. Customer prices from the policy a call is
/// quoted with, never costs. `None` if the margin configuration is unusable.
pub fn public_prices(
    cfg: &VoipConfig,
    engines: &crate::engine::EngineRegistry,
) -> Option<serde_json::Value> {
    use rust_decimal::prelude::ToPrimitive;
    let policy = margin_policy(cfg).ok()?;
    let price = |cost: Decimal| policy.price_per_minute(cost).ok()?.to_f64();
    let tiers: Vec<serde_json::Value> = engines
        .list()
        .map(|e| e.metadata())
        // Only what `for_phone` accepts: a tier that runs in the browser has no phone price.
        .filter(|m| !m.capabilities.client_direct)
        .filter_map(|m| {
            let both_ways = pricing::usd_from_config(m.cost_per_minute) * Decimal::TWO;
            Some(serde_json::json!({
                "id": m.id,
                "display_name": m.display_name,
                "translation_per_minute": price(both_ways)?,
            }))
        })
        .collect();
    Some(serde_json::json!({
        "tiers": tiers,
        "line_per_minute": price(pricing::usd_from_config(cfg.media_streaming_cost_per_minute))?,
        "recording_per_minute": price(
            pricing::usd_from_config(cfg.recording_cost_per_minute)
                + pricing::usd_from_config(cfg.storage_cost_per_minute),
        )?,
    }))
}

/// Price a call without placing it.
#[allow(clippy::too_many_arguments)]
pub fn build_quote(
    cfg: &VoipConfig,
    world: &DialWorld,
    engine: &EngineMetadata,
    intent: CaptureIntent,
    estimated_minutes: i32,
) -> Result<Quote, VoipError> {
    let rate = world
        .rate
        .as_ref()
        .ok_or(VoipError::Refused(FailureReason::RateUnavailable))?;
    let margin = margin_policy(cfg)
        .map_err(|_| VoipError::Misconfigured("VOIP_MIN_GROSS_MARGIN / VOIP_COST_SAFETY_BUFFER"))?;

    let cost = provider_cost(cfg, rate, engine, intent.recording);
    pricing::quote(&margin, cost, estimated_minutes)
        .map_err(|_| VoipError::Misconfigured("VOIP pricing configuration"))
}

/// What repricing a fallback-served call changed, for the caller's WARN log.
pub struct FallbackReprice {
    pub old_price_per_minute: Decimal,
    pub new_price_per_minute: Decimal,
    /// `false` when nothing was written: the call was already settled, a concurrent
    /// attempt already repriced it (the row's `engine_id` no longer matched what was
    /// requested), or `new_price_per_minute` would have been HIGHER than the price the
    /// customer already agreed to.
    pub applied: bool,
}

/// Reprice a call whose phone leg fell back to `fallback_engine` at runtime
/// (`voip::session::open_engine_session`), so billing follows the engine that actually
/// served the call rather than the one it was quoted at.
///
/// Uses the SAME building blocks [`build_quote`] calls at dial time — [`provider_cost`]
/// then [`MarginPolicy::price_per_minute`] — deliberately NOT [`build_quote`]/
/// [`check_and_quote`] themselves: those need a whole [`DialWorld`] (policy, live counts,
/// today's spend) because dial time is an admission DECISION. A runtime fallback is not
/// one — the call was already admitted — so re-running `policy::check` here would be
/// re-litigating a question that closed when the call was dialled. Only a fresh
/// [`Rate`] and the fallback engine's own [`EngineMetadata`] are needed.
///
/// `recording_status` stands in for the dial-time `CaptureIntent.recording` this can't see
/// directly: at the point `voip::session::open_engine_session` calls this — right as the
/// media leg connects, before the press-key gate has run — it is still exactly what
/// `dial`'s own INSERT set it to (`'pending'` if recording was requested, `'none'`
/// otherwise; see `dial`'s bindings above), because nothing has had a chance to move it
/// yet.
///
/// Returns `None` when the call row, its destination, or the current rate deck cannot be
/// read. A fallback must never fail the CALL over a pricing lookup — the customer keeps
/// the price already quoted, and the caller (`voip::session::reprice_fallback`) logs this
/// as a WARN either way.
///
/// The write is guarded three ways, so it is safe to call speculatively and cannot make
/// things worse: `engine_id = $requested` keeps it idempotent (a second call, after the
/// first already changed the row's engine, is a no-op); `status NOT IN ('completed',
/// 'failed')` keeps it off a call `voip::webhook::settle` has already billed; and
/// `quoted_price_per_min >= $new_price`, checked both in Rust before the write and again
/// in the `WHERE` clause against whatever is actually in the row, means a fallback can
/// only ever move the price down or leave it alone.
pub async fn reprice_after_fallback(
    pool: &Pool,
    cfg: &VoipConfig,
    call_id: Uuid,
    requested_engine_id: &str,
    fallback_engine: &EngineMetadata,
) -> Option<FallbackReprice> {
    let row: (String, String, Option<Decimal>, Option<String>) = sqlx::query_as(
        "SELECT recipient_e164, recording_status, quoted_price_per_min, caller_e164
         FROM voip_calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    let (recipient_e164, recording_status, old_price, caller_e164) = row;
    let origin: Option<String> =
        caller_e164.map(|c| c.chars().filter(char::is_ascii_digit).collect());
    let old_price = old_price.unwrap_or(Decimal::ZERO);

    let dest = E164::parse(&recipient_e164).ok()?;
    let rate = lookup_rate(pool, &cfg.provider, &dest, origin.as_deref(), cfg)
        .await
        .ok()
        .flatten()?;
    let margin = margin_policy(cfg).ok()?;
    let recording = recording_status != "none";
    let cost = provider_cost(cfg, &rate, fallback_engine, recording);
    let new_quote = pricing::quote(&margin, cost.clone(), 1).ok()?;
    let new_price = new_quote.price_per_minute;

    if new_price > old_price {
        return Some(FallbackReprice {
            old_price_per_minute: old_price,
            new_price_per_minute: new_price,
            applied: false,
        });
    }

    let updated = sqlx::query(
        "UPDATE voip_calls
         SET engine_id = $2, quoted_price_per_min = $3, provider_cost_quote = $5,
             -- Never above what was agreed, and never introduced on a call quoted without it.
             quoted_per_started_minute = CASE WHEN quoted_per_started_minute IS NOT NULL
                 THEN LEAST(quoted_per_started_minute, $6) END,
             updated_at = now()
         WHERE id = $1
           AND engine_id = $4
           AND status NOT IN ('completed', 'failed')
           AND quoted_price_per_min >= $3",
    )
    .bind(call_id)
    .bind(&fallback_engine.id)
    .bind(new_price)
    .bind(requested_engine_id)
    .bind(crate::voip::cost::cost_quote(&cost))
    .bind(new_quote.per_started_minute())
    .execute(pool)
    .await
    .ok()?;

    Some(FallbackReprice {
        old_price_per_minute: old_price,
        new_price_per_minute: new_price,
        applied: updated.rows_affected() > 0,
    })
}

/// Create the call rows, hold the credits, and dial. See the module docs for why the
/// order is what it is.
#[allow(clippy::too_many_arguments)]
pub async fn dial(
    pool: &Pool,
    provider: &dyn TelephonyProvider,
    cfg: &VoipConfig,
    org_id: Uuid,
    user_id: Uuid,
    dest: &E164,
    caller_id: &E164,
    opts: &DialOptions,
    world: &DialWorld,
    quote: &Quote,
    intent: CaptureIntent,
    pseudonym: &str,
    rooms: &crate::rooms::RoomManager,
    live: &session::LiveCalls,
) -> Result<CallCreated, VoipError> {
    // Already dialled under this attempt key? Answer with that call. Checked before the room
    // exists, so a repeat costs nothing: no phone peer, no hold, no carrier request.
    if let Some(key) = opts.attempt_key.as_deref() {
        if let Some(existing) = existing_attempt(pool, org_id, key).await? {
            tracing::info!(
                call_id = %existing.call_id,
                org_id = %org_id,
                "voip dial repeated under the same attempt key — returning the existing call"
            );
            return Ok(existing);
        }
    }

    // The room exists BEFORE the call rows, and its session id becomes the call's. See
    // `session::PhonePeer::session_id` — the browser caller joins this same room by the
    // ordinary path and files its transcript under the room's id, so a call session with
    // an id of its own would split the conversation in half.
    let room = format!(
        "{}{}",
        crate::voip::session::PHONE_ROOM_PREFIX,
        Uuid::new_v4().simple()
    );
    let peer = session::create_phone_peer(rooms, &room, &opts.engine_id, &opts.target_language)
        // A brand-new room name cannot be full; `Err` here means the room map is exhausted,
        // which is a capacity condition and reads as one.
        .map_err(|_| VoipError::Refused(FailureReason::ConcurrencyLimit))?;
    let session_id = peer.session_id;
    // Armed until the call is actually dialing. Every failure below — including the ones
    // that leave through `?` — takes the telephone back out of the room.
    let guard = session::PeerGuard::new(rooms, &peer);

    // Admission and creation happen in ONE transaction, under an advisory lock.
    //
    // The counts in `world` were read without a lock — fine for pricing a quote, useless
    // for enforcing a cap. Two dials that both saw "one below the limit" would both pass
    // `policy::check` and both create a call. `reservation.rs` says it in its own words:
    // any check-then-act is racy no matter how carefully it is written. So the cap is
    // re-checked here, against counts read inside the lock, immediately before the INSERT
    // that would break it.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMISSION_LOCK)
        .execute(&mut *tx)
        .await?;

    let counts: (i64, i64, i64) = sqlx::query_as(LIVE_COUNTS_SQL)
        .bind(org_id)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    if counts.0 as i32 >= world.org.policy.max_concurrent_per_user
        || counts.1 as i32 >= world.org.policy.max_concurrent_per_org
        || counts.2 as i32 >= world.global.max_concurrent_global
    {
        return Err(VoipError::Refused(FailureReason::ConcurrencyLimit));
    }

    sqlx::query("INSERT INTO call_sessions (id, room, org_id, project_id, kind) VALUES ($1, $2, $3, $4, 'phone')")
        .bind(session_id)
        .bind(&room)
        .bind(org_id)
        .bind(opts.project_id)
        .execute(&mut *tx)
        .await?;

    let disclosure = consent::plan(
        world.org.consent_policy,
        intent,
        // AI disclosure follows the announcement rules: it is spoken when something is
        // captured anyway, and on its own only where required.
        true,
        &opts.target_language,
    );

    // Who we called, when the address book knows (spec 0114). Resolved here rather than
    // asked of the caller: the number is what was dialled, and the contact is a fact about
    // it. `ON DELETE SET NULL` means removing somebody later leaves this call intact.
    let contact_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT contact_id FROM voip_contact_numbers WHERE org_id = $1 AND e164 = $2",
    )
    .bind(org_id)
    .bind(dest.as_str())
    .fetch_optional(&mut *tx)
    .await?
    .flatten();

    let reasons = capture_reasons(cfg, &world.org, opts);
    let call_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO voip_calls
            (session_id, org_id, user_id, project_id, contact_id, provider, provider_region,
             direction, caller_e164, recipient_e164, recipient_pseudonym, recipient_country,
             source_language, target_language, engine_id, eu_processing_required,
             status, consent_policy, consent_status, estimated_cost_usd,
             quoted_price_per_min, recording_status, transcription_status,
             ai_analysis_requested, attempt_key, quote_snapshot,
             recording_reason, transcription_reason, ai_analysis_reason,
             ai_summary_requested, ai_sentiment_requested, provider_cost_quote,
             quoted_per_started_minute)
         VALUES ($1, $2, $3, $4, $22, $5, $6, 'outbound', $7, $8, $9, $10, $11, $12, $13, $14,
                 'created', $15, $16, $17, $18, $19, $20, $21, $23, $24, $25, $26, $27, $28, $29, $30,
                 $31)
         ON CONFLICT (org_id, attempt_key) WHERE attempt_key IS NOT NULL DO NOTHING
         RETURNING id",
    )
    .bind(session_id)
    .bind(org_id)
    .bind(user_id)
    .bind(opts.project_id)
    .bind(&cfg.provider)
    .bind(&cfg.default_region)
    .bind(caller_id.as_str())
    .bind(dest.as_str())
    .bind(pseudonym)
    .bind(dest.region())
    .bind(&opts.source_language)
    .bind(&opts.target_language)
    .bind(&opts.engine_id)
    .bind(cfg.require_eu_processing)
    .bind(world.org.consent_policy.as_str())
    .bind(disclosure.initial_status.as_str())
    .bind(quote.cost.total() * Decimal::from(quote.estimated_minutes))
    .bind(quote.price_per_minute)
    .bind(if intent.recording { "pending" } else { "none" })
    .bind(if intent.transcription { "live" } else { "none" })
    // Remembered, because the analysis can only happen once the call is over and the
    // transcript is finished — long after this request is gone.
    .bind(intent.ai_analysis)
    .bind(contact_id)
    .bind(opts.attempt_key.as_deref())
    .bind(quote_snapshot(opts, quote, world))
    .bind(reasons.recording)
    .bind(reasons.transcription)
    .bind(reasons.ai_analysis)
    // Which half of the analysis this call will run. Each needs its own opt-in AND the
    // org's, and neither exists without a transcript (`intent.ai_analysis` already says so).
    .bind(intent.ai_analysis && opts.ai_summary && world.org.ai_summary_enabled)
    .bind(intent.ai_analysis && opts.ai_sentiment && world.org.ai_sentiment_enabled)
    .bind(crate::voip::cost::cost_quote(&quote.cost))
    .bind(quote.per_started_minute())
    .fetch_optional(&mut *tx)
    .await?;
    // `None` = a concurrent request with the same attempt key inserted first and the unique
    // index refused this one. Leave through the existing call; `guard` takes the unused
    // phone peer back out of the room as this returns.
    let Some(call_id) = call_id else {
        drop(tx);
        let key = opts.attempt_key.as_deref().unwrap_or_default();
        return match existing_attempt(pool, org_id, key).await? {
            Some(existing) => Ok(existing),
            None => Err(VoipError::Refused(FailureReason::ConcurrencyLimit)),
        };
    };

    // Committing releases the admission lock. The row now exists and counts towards the
    // caps, so the next dial sees it — which is the whole point of doing it here.
    tx.commit().await?;

    // The last point at which "no" is free.
    match reservation::reserve(
        pool,
        org_id,
        call_id,
        session_id,
        Some(user_id),
        quote.reserve_credits,
    )
    .await?
    {
        ReserveOutcome::Held(_) => {
            // Written so the detail can show the hold, and so a repeat dial can return it.
            sqlx::query("UPDATE voip_calls SET reserved_credits = $2 WHERE id = $1")
                .bind(call_id)
                .bind(quote.reserve_credits)
                .execute(pool)
                .await?;
        }
        ReserveOutcome::Insufficient { .. } => {
            crate::metrics::record_voip_reservation_failure();
            fail(pool, call_id, FailureReason::InsufficientCredits).await?;
            return Err(VoipError::Refused(FailureReason::InsufficientCredits));
        }
    }

    // Parked before the dial, not after: on a fast answer the provider's `call.answered`
    // webhook can land while `dial` is still returning, and that webhook is what issues the
    // media ticket. A leg that is not yet parked would have nothing to issue it against.
    live.park_peer(
        peer,
        call_id,
        org_id,
        Some(user_id),
        &opts.engine_id,
        &opts.target_language,
        Some(&opts.source_language),
    );

    // `client_state` is the call id: our own correlation id, echoed back on every webhook,
    // and it survives a leg being replaced in a way the provider's leg id does not.
    let req = DialRequest {
        to: dest.clone(),
        from: caller_id.clone(),
        client_state: call_id.to_string(),
        timeout_secs: 45,
        region: cfg.default_region.clone(),
    };

    match provider.dial(req).await {
        Ok(leg) => {
            sqlx::query(
                "UPDATE voip_calls
                 SET status = 'dialing',
                     provider_leg_ids = array_append(provider_leg_ids, $2),
                     updated_at = now()
                 WHERE id = $1",
            )
            .bind(call_id)
            .bind(leg.id.as_str())
            .execute(pool)
            .await?;

            crate::metrics::record_voip_started();
            guard.disarm();
            Ok(CallCreated {
                call_id,
                session_id,
                room: room.clone(),
                status: CallState::Dialing,
                reserved_credits: quote.reserve_credits,
                price_per_minute: quote.price_per_minute,
            })
        }
        Err(e) => {
            // The provider refused. Give the credits back immediately rather than leaving
            // them held until a sweep runs — the customer can see their balance.
            crate::metrics::record_voip_provider_error();
            let reason = e.as_failure_reason();
            fail(pool, call_id, reason).await?;
            reservation::release(pool, call_id, session_id).await?;
            // The leg was parked a moment ago and no socket will ever claim it; the guard
            // takes the peer out of the room as this returns.
            live.discard(call_id);
            Err(VoipError::Refused(reason))
        }
    }
}

/// What the customer was shown when they pressed Call, kept on the call.
fn quote_snapshot(opts: &DialOptions, quote: &Quote, world: &DialWorld) -> serde_json::Value {
    let rate = &world.rate_detail;
    serde_json::json!({
        // The lines the caller was shown, so the finished call can show the same ones.
        "breakdown": world
            .rate
            .as_ref()
            .map(|r| pricing::breakdown(quote, r.raw_cost_per_minute).lines()),
        "engine_id": opts.engine_id,
        "price_per_minute": quote.price_per_minute.to_string(),
        "per_started_minute": quote.per_started_minute().to_string(),
        "estimated_minutes": quote.estimated_minutes,
        "reserve_credits": quote.reserve_credits,
        "rate": {
            "outcome": format!("{:?}", rate.outcome).to_lowercase(),
            "stale": rate.outcome == RateOutcome::Stale,
            "matched_prefix": rate.matched_prefix,
            "age_secs": rate.age_secs,
        },
    })
}

/// The call already created under `(org, attempt_key)`, if any, in the shape `dial` returns.
async fn existing_attempt(
    pool: &Pool,
    org_id: Uuid,
    key: &str,
) -> Result<Option<CallCreated>, sqlx::Error> {
    let row: Option<(Uuid, Uuid, String, String, Decimal, Option<i32>)> = sqlx::query_as(
        "SELECT c.id, c.session_id, s.room, c.status, c.quoted_price_per_min, c.reserved_credits
           FROM voip_calls c JOIN call_sessions s ON s.id = c.session_id
          WHERE c.org_id = $1 AND c.attempt_key = $2",
    )
    .bind(org_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(call_id, session_id, room, status, price, reserved)| CallCreated {
            call_id,
            session_id,
            room,
            status: CallState::parse(&status).unwrap_or(CallState::Dialing),
            reserved_credits: reserved.unwrap_or(0),
            price_per_minute: price,
        },
    ))
}

async fn fail(pool: &Pool, call_id: Uuid, reason: FailureReason) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE voip_calls
         SET status = 'failed', failure_reason = COALESCE(failure_reason, $2),
             ended_at = COALESCE(ended_at, now()), updated_at = now()
         WHERE id = $1",
    )
    .bind(call_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// Run the whole pre-dial gate and produce the customer-facing quote.
#[allow(clippy::too_many_arguments)]
pub fn check_and_quote(
    cfg: &VoipConfig,
    world: &DialWorld,
    dest: &E164,
    engine: &EngineMetadata,
    intent: CaptureIntent,
    subscription_active: bool,
    org_in_rollout_list: bool,
    tier_supports_eu_only: bool,
    provider_eu_telephony: bool,
    estimated_minutes: i32,
) -> Result<Quote, VoipError> {
    let ctx = dial_context(
        dest,
        world,
        subscription_active,
        org_in_rollout_list,
        tier_supports_eu_only,
        provider_eu_telephony,
    );
    policy::check(&ctx).map_err(VoipError::Refused)?;
    build_quote(cfg, world, engine, intent, estimated_minutes)
}

/// The specific cause behind a refusal, when we can name one (admin diagnostics).
#[allow(clippy::too_many_arguments)]
pub fn refusal_detail(
    err: &VoipError,
    world: &DialWorld,
    dest: &E164,
    subscription_active: bool,
    org_in_rollout_list: bool,
    tier_supports_eu_only: bool,
    provider_eu_telephony: bool,
) -> Option<&'static str> {
    match err {
        VoipError::Refused(FailureReason::RateUnavailable) => {
            Some(match world.rate_detail.outcome {
                RateOutcome::Expired => "rate_expired",
                _ => "rate_missing",
            })
        }
        VoipError::Refused(FailureReason::DestinationNotAllowed) => {
            let ctx = dial_context(
                dest,
                world,
                subscription_active,
                org_in_rollout_list,
                tier_supports_eu_only,
                provider_eu_telephony,
            );
            policy::refusal_detail(&ctx)
        }
        _ => None,
    }
}

/// Clamp the reservation horizon to something the call can actually reach.
///
/// Holding for longer than the org's maximum duration is money the org cannot spend
/// elsewhere, for a call that will be terminated before it gets there.
pub fn hold_minutes(requested: i32, org: &OrgSettings, cfg: &VoipConfig) -> i32 {
    requested
        .max(1)
        .min(org.max_call_minutes.max(1))
        .min(cfg.max_call_minutes.max(1))
}

/// Boot check: is there a rate deck, and is it still fresh enough to price a call?
///
/// Returns the number of rows and the age of the newest one, or `None` when the deck is
/// empty. Split out from the logging so it can be tested without a tracing subscriber.
pub async fn rate_deck_health(
    pool: &Pool,
    provider: &str,
) -> Result<Option<(i64, chrono::Duration)>, sqlx::Error> {
    let row: Option<(i64, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT count(*), max(fetched_at) FROM voip_rates WHERE provider = $1 HAVING count(*) > 0",
    )
    .bind(provider)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(n, newest)| (n, Utc::now().signed_duration_since(newest))))
}

/// Say at boot what a VoIP deployment cannot discover any other way: that it will refuse
/// every call it is asked to place.
///
/// This exists because it happened. Production ran with `VOIP_ENABLED=true` and an EMPTY
/// `voip_rates`, so `lookup_rate` returned `None` for every destination and every call was
/// refused with `rate_unavailable` — and nothing anywhere said a word. The server booted
/// clean, the logs were quiet, and the first report came from a person trying to make a
/// call. A deployment that cannot place a call should not have to be told so by a customer.
///
/// Same shape as the `recording_cost_per_minute` warning in `Config::from_env`: a
/// configuration that is individually valid but jointly useless, said out loud once, where
/// somebody reading a boot log will see it.
pub async fn warn_on_rate_deck(pool: &Pool, provider: &str, max_age_secs: i64) {
    let max_age = chrono::Duration::seconds(max_age_secs.max(1));
    match rate_deck_health(pool, provider).await {
        Ok(None) => tracing::error!(
            %provider,
            "VoIP is enabled but `voip_rates` is EMPTY for this provider — EVERY call will \
             be refused with `rate_unavailable`. Import a rate deck: \
             `DATABASE_URL=… cargo run --bin voip-rates -- rates.csv` (docs/voip-telnyx-setup.md)."
        ),
        Ok(Some((rows, age))) if age > max_age => tracing::error!(
            code = "voip_rate_deck_stale",
            %provider,
            rows,
            age_hours = age.num_hours(),
            fresh_hours = max_age.num_hours(),
            "VoIP rate deck is stale — calls are priced with a safety margin on top, and are \
             refused once it passes VOIP_RATE_STALE_MAX_AGE_SECS. Re-import it. A destination \
             the carrier has recently invoiced uses that price instead."
        ),
        // Loud before it bites, not after: a deck in its last fifth of life is one nobody
        // has to be surprised by. The whole point of this warning is that expiry stops
        // being something a customer discovers.
        Ok(Some((rows, age))) if age * 5 > max_age * 4 => tracing::warn!(
            %provider,
            rows,
            age_hours = age.num_hours(),
            expires_in_hours = (max_age - age).num_hours(),
            "VoIP rate deck goes stale soon — re-import it before a safety margin is added to every price."
        ),
        Ok(Some((rows, age))) => tracing::info!(
            %provider,
            rows,
            age_hours = age.num_hours(),
            "VoIP rate deck loaded"
        ),
        Err(e) => tracing::error!(%provider, "could not check the VoIP rate deck: {e}"),
    }
}

/// Log, once, the SHAPE of the provider's usage-report API (field names and types only).
///
/// A cost parser written against a shape nobody has seen reads as a verified capability and
/// is not one. This puts the real shape in the deployment's own log, read-only and with no
/// value in it, so the parser that follows is written against evidence.
pub async fn log_usage_shape(provider: std::sync::Arc<dyn crate::telephony::TelephonyProvider>) {
    // Re-asked on a timer until a RECORD has been seen. An account with no traffic answers
    // with pagination metadata only, which says nothing about a call's cost fields; the shape
    // that matters appears after the first real call, so a boot-time-only probe would never
    // see it. Bounded: a day of half-hourly attempts, then it stops asking.
    for attempt in 0..48u32 {
        match provider.probe_usage_reports().await {
            Ok(shape) => {
                let has_record = shape
                    .fields
                    .iter()
                    .any(|(name, _)| !name.starts_with("meta."));
                tracing::info!(
                    options = ?shape.options,
                    fields = ?shape.fields,
                    has_record,
                    attempt,
                    "voip usage-report shape (names and types only)"
                );
                if has_record {
                    return;
                }
            }
            Err(e) => tracing::warn!("voip usage-report probe did not answer: {e}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(30 * 60)).await;
    }
}

/// Re-check the rate deck on a timer, not only at boot.
///
/// A boot-time warning is only seen by a deployment that restarts. This one has to survive
/// a server that has been up for a fortnight: the deck ages while the process does not
/// change, and the moment it crosses the line every call starts being refused. Six hours
/// is frequent enough that the "expires soon" warning lands days before the deck bites,
/// and rare enough that a healthy deployment logs it four times a day.
pub async fn run_rate_deck_watch(
    pool: Pool,
    provider: String,
    max_age_secs: i64,
    interval: std::time::Duration,
) {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        warn_on_rate_deck(&pool, &provider, max_age_secs).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{EngineCapabilities, EngineMetadata};

    fn engine(cost: f64) -> EngineMetadata {
        EngineMetadata {
            id: "standard".into(),
            display_name: "Standard".into(),
            tier: "standard".into(),
            description: String::new(),
            cost_per_minute: cost,
            markup: 0.25,
            input_languages: vec![],
            output_languages: vec![],
            capabilities: EngineCapabilities {
                translated_audio: true,
                cost_scales_per_language: true,
                client_direct: false,
                max_room_size: 4,
            },
        }
    }

    fn rate(cost: &str) -> Rate {
        Rate {
            prefix: "86".into(),
            cost_per_minute: cost.parse().unwrap(),
            raw_cost_per_minute: cost.parse().unwrap(),
            description: "China".into(),
            fetched_at: Utc::now(),
            origination: String::new(),
            stale: false,
            observed: false,
        }
    }

    fn cfg() -> VoipConfig {
        VoipConfig::test_default()
    }

    // ---- `reprice_after_fallback` — bill the engine that actually served the call -----
    //
    // Owner decision, follow-up to the 2026-09-16 hang-up fix: a runtime fallback
    // (`voip::session::open_engine_session`) must not leave a customer billed for an
    // engine that never ran a single second of their call. DB-gated: skipped without
    // `DATABASE_URL`, same as every other DB test in this crate.

    /// A minimal org + `voip_calls` row, priced at `price` on `engine_id` — everything
    /// `reprice_after_fallback` reads or writes, nothing `build_quote`'s own tests need.
    async fn fresh_call(pool: &Pool, engine_id: &str, price: &str, status: &str) -> Uuid {
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO users (google_id, email, name, balance)
             VALUES ($1, $2, 'Owner', 0) RETURNING id",
        )
        .bind(format!("g-{}", Uuid::new_v4()))
        .bind(format!("{}@example.test", Uuid::new_v4()))
        .fetch_one(pool)
        .await
        .unwrap();
        let org: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations (name, slug, owner_id, credits_balance)
             VALUES ('Reprice Co', $1, $2, 5000) RETURNING id",
        )
        .bind(format!("voip-{}", Uuid::new_v4().simple()))
        .bind(owner)
        .fetch_one(pool)
        .await
        .unwrap();
        let session: Uuid = sqlx::query_scalar(
            "INSERT INTO call_sessions (id, room, org_id, kind)
             VALUES (gen_random_uuid(), $1, $2, 'phone') RETURNING id",
        )
        .bind(format!("ph-{}", Uuid::new_v4().simple()))
        .bind(org)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query_scalar(
            "INSERT INTO voip_calls
                (session_id, org_id, user_id, provider, direction, recipient_e164,
                 recipient_pseudonym, recipient_country, source_language, target_language,
                 engine_id, status, quoted_price_per_min, recording_status)
             VALUES ($1, $2, $3, 'mock', 'outbound', '+8613800138000', 'abc', 'CN', 'it',
                     'zh', $4, $5, $6, 'none')
             RETURNING id",
        )
        .bind(session)
        .bind(org)
        .bind(owner)
        .bind(engine_id)
        .bind(status)
        .bind(price.parse::<Decimal>().unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn rate_row(pool: &Pool) {
        sqlx::query(
            "INSERT INTO voip_rates (provider, prefix, description, cost_per_minute, fetched_at)
             VALUES ('mock', '86', 'China', 0.0100, now())
             ON CONFLICT (provider, prefix, origination) DO UPDATE
                 SET description = EXCLUDED.description,
                     cost_per_minute = EXCLUDED.cost_per_minute,
                     fetched_at = now()",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// `cfg()` with the provider `rate_row` inserts under — `VoipConfig::test_default`'s
    /// own provider ("mock") already matches, kept explicit so the two cannot drift apart.
    fn reprice_cfg() -> VoipConfig {
        let mut c = cfg();
        c.provider = "mock".into();
        c
    }

    #[tokio::test]
    async fn a_fallback_reprices_the_call_and_settlement_charges_the_new_price() {
        let Some(url) = crate::db::test_database_url() else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        rate_row(&pool).await;
        // Quoted high, as "premium" would have been — deliberately above what "standard"
        // (the fallback below) will recompute to, so a real downward reprice is exercised.
        let call = fresh_call(&pool, "premium", "0.1000", "answered").await;
        // Agreed at less than the fallback would work out to: it must not go up.
        sqlx::query("UPDATE voip_calls SET quoted_per_started_minute = 0.005 WHERE id = $1")
            .bind(call)
            .execute(&pool)
            .await
            .unwrap();

        let fallback = engine(0.0018); // "standard"'s shape from `engine()`, its own cost
        let c = reprice_cfg();

        // The exact building blocks `build_quote` calls at dial time — reused here, not
        // reimplemented, so the test and the code under test cannot silently drift apart.
        let expected_cost = provider_cost(&c, &rate("0.0100"), &fallback, false);
        let margin = MarginPolicy::new(
            pricing::usd_from_config(c.min_gross_margin),
            pricing::usd_from_config(c.cost_safety_buffer),
        )
        .unwrap();
        let expected_price = margin.price_per_minute(expected_cost.total()).unwrap();

        let outcome = reprice_after_fallback(&pool, &c, call, "premium", &fallback)
            .await
            .expect("a fresh rate and an unsettled call must reprice");

        assert!(outcome.applied, "the row must actually be rewritten");
        assert_eq!(outcome.old_price_per_minute, "0.1000".parse().unwrap());
        assert_eq!(outcome.new_price_per_minute, expected_price);
        assert!(
            outcome.new_price_per_minute < outcome.old_price_per_minute,
            "the fallback engine must be cheaper here, or this test proves nothing"
        );

        let (stored_engine, stored_price): (String, Decimal) =
            sqlx::query_as("SELECT engine_id, quoted_price_per_min FROM voip_calls WHERE id = $1")
                .bind(call)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            stored_engine, "standard",
            "billing must follow the engine that actually served the call"
        );
        assert_eq!(stored_price, expected_price);
        let network: Option<Decimal> =
            sqlx::query_scalar("SELECT quoted_per_started_minute FROM voip_calls WHERE id = $1")
                .bind(call)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(network, Some("0.005".parse().unwrap()));

        // `voip::webhook::settle` prices the call from this row and its duration alone — so proving the stored price is now the
        // fallback's price IS proving settlement charges it.
        let old_price: Decimal = "0.1000".parse().unwrap();
        let settled_at_new_price = pricing::settle_credits(stored_price, 480);
        let would_have_settled_at_old_price = pricing::settle_credits(old_price, 480);
        assert!(
            settled_at_new_price < would_have_settled_at_old_price,
            "an 8-minute call must settle at the cheaper, post-fallback rate"
        );
    }

    #[tokio::test]
    async fn repricing_a_settled_call_is_a_no_op() {
        let Some(url) = crate::db::test_database_url() else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        rate_row(&pool).await;
        let call = fresh_call(&pool, "premium", "0.1000", "completed").await;

        let outcome =
            reprice_after_fallback(&pool, &reprice_cfg(), call, "premium", &engine(0.0018))
                .await
                .expect("pricing itself still succeeds even though the write must be refused");

        assert!(
            !outcome.applied,
            "a settled call's engine/price must never be rewritten after the fact"
        );
        let (stored_engine, stored_price): (String, Decimal) =
            sqlx::query_as("SELECT engine_id, quoted_price_per_min FROM voip_calls WHERE id = $1")
                .bind(call)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_engine, "premium", "a settled row must be untouched");
        assert_eq!(stored_price, "0.1000".parse().unwrap());
    }

    #[tokio::test]
    async fn reprice_never_raises_the_quoted_price() {
        let Some(url) = crate::db::test_database_url() else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        rate_row(&pool).await;
        // Quoted absurdly cheap on purpose — cheaper than recomputing the SAME "standard"
        // engine against the current rate deck would ever come out to.
        let call = fresh_call(&pool, "premium", "0.0001", "answered").await;

        let outcome =
            reprice_after_fallback(&pool, &reprice_cfg(), call, "premium", &engine(0.0018))
                .await
                .expect("pricing itself still succeeds even though the write must be refused");

        assert!(
            outcome.new_price_per_minute > outcome.old_price_per_minute,
            "the scenario must actually exercise the upward case, or this test proves nothing"
        );
        assert!(
            !outcome.applied,
            "a fallback must never raise the price the customer already agreed to"
        );
        let (stored_engine, stored_price): (String, Decimal) =
            sqlx::query_as("SELECT engine_id, quoted_price_per_min FROM voip_calls WHERE id = $1")
                .bind(call)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_engine, "premium");
        assert_eq!(stored_price, "0.0001".parse().unwrap());
    }

    #[test]
    fn translation_is_costed_in_both_directions() {
        // R13. One direction would look profitable and bill half the truth.
        let c = provider_cost(&cfg(), &rate("0.025"), &engine(0.0036), false);
        assert_eq!(c.telephony, "0.025".parse::<Decimal>().unwrap());
        assert_eq!(c.translation, "0.0072".parse::<Decimal>().unwrap());
        assert_eq!(c.total(), "0.0322".parse::<Decimal>().unwrap());
    }

    #[test]
    fn the_engine_raw_cost_is_used_not_its_marked_up_rate() {
        // Using the customer-facing rate as our cost would compound the markup and price
        // the call far above what the margin floor actually requires.
        let e = engine(0.0036);
        let c = provider_cost(&cfg(), &rate("0"), &e, false);
        assert_eq!(c.translation, "0.0072".parse::<Decimal>().unwrap());
        assert_ne!(
            c.translation,
            pricing::usd_from_config(e.user_rate_per_minute()) * Decimal::TWO
        );
    }

    #[test]
    fn a_recorded_call_costs_more_than_an_unrecorded_one() {
        // The regression two independent reviews found: the recording branch used a literal
        // 0.0, so both arms were zero and a recorded call was priced as if recording were
        // free — the margin floor then held against a cost that was not the real one.
        let mut c = cfg();
        c.recording_cost_per_minute = 0.0025;
        c.storage_cost_per_minute = 0.0005;
        c.media_streaming_cost_per_minute = 0.001;

        let off = provider_cost(&c, &rate("0.020"), &engine(0.0036), false);
        let on = provider_cost(&c, &rate("0.020"), &engine(0.0036), true);

        assert!(
            on.total() > off.total(),
            "{} vs {}",
            on.total(),
            off.total()
        );
        assert_eq!(on.recording, "0.0025".parse::<Decimal>().unwrap());
        assert_eq!(on.storage, "0.0005".parse::<Decimal>().unwrap());
        // Media streaming is charged whether or not the call is recorded.
        assert_eq!(off.media_streaming, "0.001".parse::<Decimal>().unwrap());
        assert_eq!(off.recording, Decimal::ZERO);
        assert_eq!(off.storage, Decimal::ZERO);

        // …and the difference reaches the customer's price, which is the whole point.
        let margin = MarginPolicy::new(
            pricing::usd_from_config(c.min_gross_margin),
            pricing::usd_from_config(c.cost_safety_buffer),
        )
        .unwrap();
        assert!(
            margin.price_per_minute(on.total()).unwrap()
                > margin.price_per_minute(off.total()).unwrap()
        );
    }

    #[test]
    fn a_zero_recording_cost_still_prices_recording_as_free_and_that_is_configuration() {
        // Left at the default, a recorded call is priced identically. That is a
        // COMMERCIAL statement, not a bug — and `Config::from_env` warns loudly at boot
        // when recording is enabled with the cost still at zero.
        let c = cfg();
        assert_eq!(c.recording_cost_per_minute, 0.0);
        let off = provider_cost(&c, &rate("0.020"), &engine(0.0036), false);
        let on = provider_cost(&c, &rate("0.020"), &engine(0.0036), true);
        assert_eq!(on.total(), off.total());
    }

    #[test]
    fn an_org_with_no_settings_row_can_dial_but_captures_nothing() {
        // A paying customer must not have to discover that a row exists somewhere before
        // the feature they bought will answer. Dialling is on.
        let s = OrgSettings::default_for_new_org();
        assert!(s.policy.enabled, "a new org can place a call");

        // Everything that captures a human being stays off, and stays off for a different
        // reason than caution: consent. `policy::entitlement` still refuses an org with no
        // live subscription, so this default cannot spend money on its own — but nothing
        // downstream would stop it from recording a stranger, so nothing here turns that on.
        assert!(!s.recording_enabled, "nobody is recorded by default");
        assert!(!s.transcription_enabled);
        assert!(!s.ai_analysis_enabled);
        assert_eq!(
            s.consent_policy,
            ConsentPolicy::PressKey,
            "a default must never mean capture silently"
        );
    }

    #[test]
    fn a_capture_that_is_off_says_why_in_the_order_a_customer_can_act_on_it() {
        let mut c = cfg();
        let mut org = OrgSettings::default_for_new_org();
        let mut opts = DialOptions {
            destination: "+393201234567".into(),
            source_language: "it".into(),
            target_language: "en".into(),
            engine_id: "standard".into(),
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

        // Nothing ticked: the customer's own click is the first reason.
        let r = capture_reasons(&c, &org, &opts);
        assert_eq!(r.recording, Some("not_requested"));
        assert_eq!(r.transcription, Some("not_requested"));
        assert_eq!(r.ai_analysis, Some("not_requested"));

        // Ticked, but the organisation has it off: that is the next thing in the way.
        opts.record = true;
        opts.transcribe = true;
        opts.ai_analysis = true;
        opts.ai_summary = true;
        opts.ai_sentiment = true;
        org.recording_enabled = false;
        org.transcription_enabled = false;
        org.ai_analysis_enabled = false;
        let r = capture_reasons(&c, &org, &opts);
        assert_eq!(r.recording, Some("org_disabled"));
        assert_eq!(r.transcription, Some("org_disabled"));
        assert_eq!(r.ai_analysis, Some("org_disabled"));

        // Organisation on, deployment off.
        org.recording_enabled = true;
        org.transcription_enabled = true;
        org.ai_analysis_enabled = true;
        org.ai_summary_enabled = true;
        org.ai_sentiment_enabled = true;
        c.recording_enabled = false;
        c.transcription_enabled = false;
        let r = capture_reasons(&c, &org, &opts);
        assert_eq!(r.recording, Some("deployment_disabled"));
        assert_eq!(r.transcription, Some("deployment_disabled"));
        // AI is allowed, but with no transcript there is nothing to analyse.
        assert_eq!(r.ai_analysis, Some("needs_transcript"));

        // Everything on: no reason at all.
        c.recording_enabled = true;
        c.transcription_enabled = true;
        assert_eq!(capture_reasons(&c, &org, &opts), CaptureReasons::default());
    }

    #[test]
    fn a_half_the_org_does_not_allow_is_reported_off_not_happening() {
        let c = cfg();
        let mut org = OrgSettings::default_for_new_org();
        org.transcription_enabled = true;
        org.ai_analysis_enabled = true;
        org.ai_summary_enabled = true; // sentiment stays off
        let opts = DialOptions {
            destination: "+393201234567".into(),
            source_language: "it".into(),
            target_language: "en".into(),
            engine_id: "standard".into(),
            project_id: None,
            caller_id: None,
            record: false,
            transcribe: true,
            ai_analysis: true,
            ai_summary: false,
            ai_sentiment: true, // asked for the half the org has not allowed
            estimated_minutes: 10,
            attempt_key: None,
        };
        assert!(!capture_intent(&c, &org, &opts).ai_analysis);
        assert_eq!(
            capture_reasons(&c, &org, &opts).ai_analysis,
            Some("org_disabled"),
            "the reason must agree with the intent"
        );
    }

    #[test]
    fn every_destination_earns_its_floor_on_the_carrier_leg_alone() {
        let mut c = cfg();
        c.min_gross_margin = 0.10;
        c.min_destination_margin = 0.20;
        for raw in ["0.0040", "0.0211", "0.3500", "0.9900"] {
            let cost = provider_cost(&c, &rate(raw), &engine(0.0036), false);
            let q = pricing::quote(&margin_policy(&c).unwrap(), cost.clone(), 10).unwrap();
            let sold = pricing::breakdown(&q, cost.telephony).destination;
            let margin = pricing::realised_margin(sold, cost.telephony).unwrap();
            assert!(
                margin >= Decimal::new(20, 2),
                "prefix at {raw}: carrier leg earns only {margin}"
            );
        }
    }

    #[test]
    fn capture_intent_is_an_intersection_never_a_union() {
        let mut c = cfg();
        let mut org = OrgSettings::default_for_new_org();
        let opts = DialOptions {
            destination: "+8613800138000".into(),
            source_language: "it".into(),
            target_language: "zh".into(),
            engine_id: "standard".into(),
            project_id: None,
            caller_id: None,
            record: true,
            transcribe: true,
            ai_analysis: true,
            ai_summary: true,
            ai_sentiment: true,
            estimated_minutes: 10,
            attempt_key: None,
        };

        // The org has everything off: asking for it changes nothing.
        let i = capture_intent(&c, &org, &opts);
        assert!(!i.recording && !i.transcription && !i.ai_analysis);

        // The org turns it on, the deployment has recording off: still no recording.
        org.recording_enabled = true;
        org.transcription_enabled = true;
        org.ai_analysis_enabled = true;
        org.ai_summary_enabled = true;
        org.ai_sentiment_enabled = true;
        c.recording_enabled = false;
        let i = capture_intent(&c, &org, &opts);
        assert!(!i.recording, "the deployment switch wins");
        assert!(i.transcription);
        assert!(i.ai_analysis);

        // Everything on, and the user asked: now it happens.
        c.recording_enabled = true;
        let i = capture_intent(&c, &org, &opts);
        assert!(i.recording && i.transcription && i.ai_analysis);

        // The user declining beats everything permitting.
        let quiet = DialOptions {
            record: false,
            transcribe: false,
            ai_analysis: false,
            ai_summary: false,
            ai_sentiment: false,
            ..opts.clone()
        };
        let i = capture_intent(&c, &org, &quiet);
        assert!(i.captures_nothing());
    }

    #[test]
    fn ai_analysis_cannot_survive_without_a_transcript() {
        let c = {
            let mut c = cfg();
            c.recording_enabled = true;
            c
        };
        let org = OrgSettings {
            recording_enabled: true,
            transcription_enabled: false,
            ai_analysis_enabled: true,
            ai_summary_enabled: true,
            ai_sentiment_enabled: true,
            ..OrgSettings::default_for_new_org()
        };
        let opts = DialOptions {
            destination: "+8613800138000".into(),
            source_language: "it".into(),
            target_language: "zh".into(),
            engine_id: "standard".into(),
            project_id: None,
            caller_id: None,
            record: true,
            transcribe: true,
            ai_analysis: true,
            ai_summary: true,
            ai_sentiment: true,
            estimated_minutes: 10,
            attempt_key: None,
        };
        let i = capture_intent(&c, &org, &opts);
        assert!(i.recording);
        assert!(!i.transcription);
        assert!(!i.ai_analysis, "nothing to analyse");
    }

    #[test]
    fn the_hold_horizon_is_clamped_to_what_the_call_can_reach() {
        let mut c = cfg();
        c.max_call_minutes = 30;
        let org = OrgSettings {
            max_call_minutes: 20,
            ..OrgSettings::default_for_new_org()
        };
        // Asking for an hour on a 20-minute cap holds 20 minutes, not 60.
        assert_eq!(hold_minutes(60, &org, &c), 20);
        assert_eq!(hold_minutes(5, &org, &c), 5);
        // Nonsense horizons still hold something.
        assert_eq!(hold_minutes(0, &org, &c), 1);
        assert_eq!(hold_minutes(-4, &org, &c), 1);
    }

    #[test]
    fn a_broken_margin_configuration_is_a_misconfiguration_not_a_refused_call() {
        // The difference matters operationally: one call being refused looks like a
        // destination problem; every call being refused is a deployment problem, and it
        // should read as one.
        let mut c = cfg();
        c.min_gross_margin = 1.5;
        let world = DialWorld {
            org: OrgSettings::default_for_new_org(),
            global: global_policy(&c),
            rate: Some(rate("0.02")),
            rate_detail: RateDetail::default(),
            route_validated: false,
            live_user: 0,
            live_org: 0,
            live_global: 0,
            daily_spend: Decimal::ZERO,
        };
        assert_eq!(
            build_quote(&c, &world, &engine(0.0036), CaptureIntent::default(), 10),
            Err(VoipError::Misconfigured(
                "VOIP_MIN_GROSS_MARGIN / VOIP_COST_SAFETY_BUFFER"
            ))
        );
    }

    fn e164(raw: &str) -> E164 {
        E164::parse(raw).expect("test number")
    }

    /// Seed Spain's deck for one provider: `34` (cheap, shorter) plus three `346` rows.
    async fn seed_spain(pool: &Pool, provider: &str, age_days: i64) {
        sqlx::query("DELETE FROM voip_rates WHERE provider = $1")
            .bind(provider)
            .execute(pool)
            .await
            .unwrap();
        for (prefix, origination, cost) in [
            ("34", "", "0.0100"),
            ("346", "", "0.0233"),
            ("346", "31,32,39", "0.0211"),
            ("346", "34", "0.0240"),
        ] {
            sqlx::query(
                "INSERT INTO voip_rates
                    (provider, prefix, origination, description, cost_per_minute, fetched_at)
                 VALUES ($1, $2, $3, 'Spain', $4::numeric, now() - make_interval(days => $5))",
            )
            .bind(provider)
            .bind(prefix)
            .bind(origination)
            .bind(cost)
            .bind(age_days as i32)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn spain_mobile_outbound_is_priced_from_the_346_row_for_the_callers_origin() {
        let Some(url) = crate::db::test_database_url() else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        seed_spain(&pool, "mock-es-fresh", 1).await;
        let mut c = cfg();
        c.provider = "mock-es-fresh".into();
        c.rate_max_age_secs = 30 * 86_400;
        c.rate_stale_max_age_secs = 180 * 86_400;
        let dest = e164("+34612345678");

        // Spanish caller (+34 828…): local-origination row.
        let local = lookup_rate_detailed(&pool, &c.provider, &dest, Some("34828123456"), &c)
            .await
            .unwrap();
        assert_eq!(local.outcome, RateOutcome::Found);
        assert_eq!(local.matched_prefix.as_deref(), Some("346"));
        assert_eq!(
            local.rate.unwrap().cost_per_minute,
            "0.0240".parse().unwrap()
        );

        // Italian caller → the EEA group; unknown caller → global; never the 34 row.
        let it = lookup_rate(&pool, &c.provider, &dest, Some("390212345678"), &c)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(it.cost_per_minute, "0.0211".parse().unwrap());
        let unknown = lookup_rate(&pool, &c.provider, &dest, None, &c)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unknown.cost_per_minute, "0.0233".parse().unwrap());
    }

    #[tokio::test]
    async fn an_old_deck_prices_with_the_margin_until_the_stale_window_closes() {
        let Some(url) = crate::db::test_database_url() else {
            eprintln!("skipping — no DATABASE_URL");
            return;
        };
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let mut c = cfg();
        c.provider = "mock-es-old".into();
        c.rate_max_age_secs = 30 * 86_400;
        c.rate_stale_max_age_secs = 180 * 86_400;
        c.rate_stale_margin = 0.25;
        let dest = e164("+34612345678");

        // 90 days old, as the production deck was on 21 Dec: priced +25%, flagged stale.
        seed_spain(&pool, &c.provider, 90).await;
        let stale = lookup_rate_detailed(&pool, &c.provider, &dest, None, &c)
            .await
            .unwrap();
        assert_eq!(stale.outcome, RateOutcome::Stale);
        assert_eq!(
            stale.rate.unwrap().cost_per_minute,
            "0.029125".parse().unwrap()
        );

        // Past the stale window the call is refused, and says why.
        seed_spain(&pool, &c.provider, 200).await;
        let expired = lookup_rate_detailed(&pool, &c.provider, &dest, None, &c)
            .await
            .unwrap();
        assert_eq!(expired.outcome, RateOutcome::Expired);
        assert!(expired.rate.is_none());

        // And a destination with no row at all is distinguishable from an expired one.
        let none = lookup_rate_detailed(&pool, &c.provider, &e164("+81312345678"), None, &c)
            .await
            .unwrap();
        assert_eq!(none.outcome, RateOutcome::NoRow);
    }

    #[test]
    fn no_rate_refuses_the_quote_rather_than_pricing_at_zero() {
        let c = cfg();
        let world = DialWorld {
            org: OrgSettings::default_for_new_org(),
            global: global_policy(&c),
            rate: None,
            rate_detail: RateDetail::default(),
            route_validated: false,
            live_user: 0,
            live_org: 0,
            live_global: 0,
            daily_spend: Decimal::ZERO,
        };
        assert_eq!(
            build_quote(&c, &world, &engine(0.0036), CaptureIntent::default(), 10),
            Err(VoipError::Refused(FailureReason::RateUnavailable))
        );
    }

    #[test]
    fn error_codes_are_stable_and_machine_readable() {
        assert_eq!(
            VoipError::Refused(FailureReason::InsufficientCredits).code(),
            "insufficient_credits"
        );
        assert_eq!(
            VoipError::BadNumber(E164Error::TooShort).code(),
            "number_too_short"
        );
        assert_eq!(VoipError::Misconfigured("x").code(), "voip_misconfigured");
        // A database error must never become an API payload.
        assert_eq!(VoipError::Storage.code(), "storage_error");
        assert_eq!(
            VoipError::from(sqlx::Error::RowNotFound),
            VoipError::Storage
        );
    }
}
