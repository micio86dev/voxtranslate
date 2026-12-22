//! What a finished call really cost, against what it was sold for (spec 0111 R12).
//!
//! Pricing proves the *quote* respects the margin floor. The quote is built from a rate deck
//! somebody downloaded; the invoice is built from what the carrier did. This is where the two
//! meet, and where three things are done about it: the call is marked reconciled with its
//! real margin, a price sold too low is raised with the destination it happened on, and the
//! carrier's actual rate is remembered so the next quote is built on it.

use rust_decimal::Decimal;
use uuid::Uuid;

use crate::db::Pool;
use crate::telephony::{LegId, ProviderError, TelephonyProvider, E164};
use crate::voip::pricing::{self, ProviderCost};

/// How long the carrier is given to produce a record before the call says there is none.
const GIVE_UP_DAYS: i32 = 7;

/// Calls asked about per pass.
const MAX_PER_PASS: i64 = 20;

/// The cost breakdown a call was priced on, kept so its invoice can be compared part by part.
/// Stored apart from `quote_snapshot`, which the customer can read.
pub fn cost_quote(cost: &ProviderCost) -> serde_json::Value {
    serde_json::json!({
        "telephony": cost.telephony.to_string(),
        "translation": cost.translation.to_string(),
        "media_streaming": cost.media_streaming.to_string(),
        "recording": cost.recording.to_string(),
        "storage": cost.storage.to_string(),
        "ancillary": cost.ancillary.to_string(),
    })
}

/// `(carrier leg, audio transport, everything else)` as priced, per minute.
fn split_quote(v: Option<&serde_json::Value>) -> Option<(Decimal, Decimal, Decimal)> {
    let part = |k: &str| -> Option<Decimal> { v?.get(k)?.as_str()?.parse().ok() };
    let others = ["translation", "recording", "storage", "ancillary"]
        .iter()
        .map(|k| part(k))
        .sum::<Option<Decimal>>()?;
    Some((part("telephony")?, part("media_streaming")?, others))
}

/// What one reconciled call says about its price.
#[derive(Debug, Clone, PartialEq)]
pub struct Realised {
    /// Carrier leg as invoiced plus everything else as modelled.
    pub total_cost: Decimal,
    /// Over the whole charge. `None` when nothing was charged.
    pub margin: Option<Decimal>,
    /// Over the share of the charge that paid for the carrier leg. `None` when the call was
    /// placed before its breakdown was kept.
    pub destination_margin: Option<Decimal>,
}

/// Pure: `charge` and `carrier` are totals for the call, `quote` is per minute.
/// `by_started_minute` is how the network part was sold; the audio transport is always
/// *costed* by the started minute, which is how the carrier bills calls.
pub fn realise(
    charge: Decimal,
    carrier: Decimal,
    seconds: i32,
    quote: Option<&serde_json::Value>,
    by_started_minute: bool,
) -> Realised {
    let minutes = Decimal::from(seconds.max(0)) / Decimal::from(60);
    let started = Decimal::from(pricing::started_minutes(seconds.max(0) as u64));
    let split = split_quote(quote);
    let others = split.map_or(Decimal::ZERO, |(_, media, o)| media * started + o * minutes);
    let total_cost = (carrier + others).round_dp(6);
    let network = if by_started_minute { started } else { minutes };
    let destination_margin = split.and_then(|(leg, media, others)| {
        let leg = leg * network;
        let sum = leg + media * network + others * minutes;
        if sum <= Decimal::ZERO {
            return None;
        }
        pricing::realised_margin(charge * leg / sum, carrier)
    });
    Realised {
        total_cost,
        margin: pricing::realised_margin(charge, total_cost),
        destination_margin,
    }
}

type Row = (
    Uuid,
    Vec<String>,
    Option<Decimal>,
    Option<i32>,
    Option<serde_json::Value>,
    String,
    Option<String>,
    chrono::DateTime<chrono::Utc>,
    bool,
    bool,
);

/// Ask the carrier what finished calls cost. Returns how many were reconciled.
pub async fn reconcile_costs(
    pool: &Pool,
    provider: &dyn TelephonyProvider,
    config: &crate::config::Config,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    let Some(voip) = config.voip.as_ref() else {
        return Ok(0);
    };
    let Ok(policy) = pricing::MarginPolicy::new(
        pricing::usd_from_config(voip.min_gross_margin),
        pricing::usd_from_config(voip.cost_safety_buffer),
    ) else {
        return Ok(0);
    };
    let leg_floor = pricing::usd_from_config(voip.min_destination_margin);

    // Often at first — a call is rated within minutes — then once an hour, then once a day.
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, provider_leg_ids, customer_charge_usd, duration_seconds, provider_cost_quote,
                recipient_e164, caller_e164, ended_at, direction = 'outbound',
                quoted_per_started_minute IS NOT NULL
           FROM voip_calls
          WHERE status = 'completed' AND actual_provider_cost_usd IS NULL
            -- The second arm is a verdict older servers wrote for want of a way to ask. A
            -- deploy overlaps the server it replaces, which can write it again AFTER the
            -- migration that cleared it.
            AND (provider_cost_status IS NULL
                 OR (provider_cost_status = 'unavailable'
                     AND provider_cost_reason = 'provider_cost_not_exposed'))
            AND ended_at IS NOT NULL AND ended_at > now() - interval '30 days'
            AND (provider_cost_checked_at IS NULL OR provider_cost_checked_at < now() - CASE
                   WHEN ended_at > now() - interval '1 hour' THEN interval '2 minutes'
                   WHEN ended_at > now() - interval '1 day' THEN interval '1 hour'
                   ELSE interval '1 day' END)
          ORDER BY ended_at DESC
          LIMIT $1",
    )
    // Few at a time: these are calls over the network inside the sweep that also hangs up
    // overrunning calls.
    .bind(limit.clamp(1, MAX_PER_PASS))
    .fetch_all(pool)
    .await?;

    let mut done = 0;
    for (call_id, legs, charged, seconds, quote, to, from, ended_at, outbound, by_minute) in rows {
        let (mut carrier, mut found, mut rate, mut billed) = (Decimal::ZERO, 0usize, None, 0u64);
        for leg in &legs {
            match provider.fetch_cdr(&LegId::new(leg.clone())).await {
                Ok(Some(cdr)) => {
                    carrier += cdr.cost;
                    billed += cdr.billed_seconds;
                    rate = rate.or(cdr.rate_per_minute);
                    found += 1;
                }
                // Not rated yet is the normal state for a minute or two after hangup.
                Ok(None) => {}
                Err(ProviderError::Unsupported { .. }) => {
                    // Never a zero, which would read as "this call was free".
                    mark_unavailable(pool, "provider_cost_not_exposed", 1).await?;
                    return Ok(done);
                }
                Err(e) if e.is_transient() || matches!(e, ProviderError::Unauthorized) => {
                    // Down, or slowing us down: the calls after this one would fail the same
                    // way. Nothing is concluded about any of them.
                    // Stamped even so, or one call that always fails is asked about first
                    // every minute and no older call is ever reached.
                    checked(pool, call_id).await?;
                    tracing::warn!(error = %e, "could not ask the carrier what calls cost");
                    return Ok(done);
                }
                Err(e) => tracing::error!(
                    code = "voip_provider_cost_unreadable",
                    %call_id,
                    error = %e,
                    "the carrier's record of a call could not be read"
                ),
            }
        }
        checked(pool, call_id).await?;
        // Every leg or none: half a cost is a wrong cost that looks like a right one.
        if found == 0 || found < legs.len() {
            continue;
        }

        let charge = charged.unwrap_or(Decimal::ZERO);
        let r = realise(
            charge,
            carrier,
            seconds.unwrap_or(0),
            quote.as_ref(),
            by_minute,
        );
        sqlx::query(
            "UPDATE voip_calls
                SET actual_provider_cost_usd = $2, provider_cost_total_usd = $3,
                    gross_margin = $4, destination_margin = $5, provider_rate_per_min = $6,
                    billed_sec = $7, provider_cost_status = 'reconciled',
                    provider_cost_reason = NULL, updated_at = now()
              WHERE id = $1",
        )
        .bind(call_id)
        .bind(carrier)
        .bind(r.total_cost)
        .bind(clamp_margin(r.margin))
        .bind(clamp_margin(r.destination_margin))
        .bind(rate)
        .bind(i32::try_from(billed).unwrap_or(i32::MAX))
        .execute(pool)
        .await?;

        // Outbound only: on an inbound call `to` is the stranger who rang us, and what it
        // cost to be called BY them says nothing about what it costs to call them.
        let prefix = match rate.filter(|_| outbound) {
            Some(rate) => {
                let seen = Seen {
                    rate,
                    billed,
                    cost: carrier,
                    at: ended_at,
                };
                remember_rate(pool, voip, &to, from.as_deref(), seen).await?
            }
            None => None,
        };
        // Never absorbed quietly: a call sold below the floor is a pricing fact somebody has
        // to see, by destination, because the destination is what has to be repriced. The
        // call id and prefix are safe to log; the number is not, and is not here.
        if !policy.is_respected(charge, r.total_cost) {
            crate::metrics::record_voip_margin_breach();
            tracing::error!(
                code = "voip_margin_below_floor",
                %call_id, ?prefix, charged = %charge, cost = %r.total_cost,
                realised = ?r.margin, floor = %policy.min_gross_margin(),
                "translated call settled BELOW the configured gross-margin floor"
            );
        } else if r.destination_margin.is_some_and(|m| m < leg_floor) {
            crate::metrics::record_voip_margin_breach();
            tracing::error!(
                code = "voip_destination_margin_low",
                %call_id, ?prefix, carrier_cost = %carrier, billed_seconds = billed,
                realised = ?r.destination_margin, floor = %leg_floor,
                "the carrier leg of a call was sold below its margin floor"
            );
        }
        done += 1;
    }
    mark_unavailable(pool, "no_carrier_record", GIVE_UP_DAYS * 24).await?;
    Ok(done)
}

/// The columns are NUMERIC(6,4)/(8,4); a pathological ratio must not abort the sweep.
fn clamp_margin(m: Option<Decimal>) -> Option<Decimal> {
    m.map(|m| m.clamp(Decimal::from(-99), Decimal::ONE).round_dp(4))
}

async fn mark_unavailable(
    pool: &Pool,
    reason: &'static str,
    after_hours: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE voip_calls
            SET provider_cost_status = 'unavailable', provider_cost_reason = $1
          WHERE status = 'completed' AND actual_provider_cost_usd IS NULL
            AND provider_cost_status IS NULL
            AND ended_at < now() - make_interval(hours => $2)",
    )
    .bind(reason)
    .bind(after_hours)
    .execute(pool)
    .await?;
    Ok(())
}

async fn checked(pool: &Pool, call_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE voip_calls SET provider_cost_checked_at = now() WHERE id = $1")
        .bind(call_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// What the carrier's record of one call says its rate was.
struct Seen {
    rate: Decimal,
    billed: u64,
    cost: Decimal,
    at: chrono::DateTime<chrono::Utc>,
}

/// Whether an observed rate may set prices. Two independent checks, because it decides what
/// every later call to that destination is sold for:
///
/// - it explains the bill: rate × billed minutes is what was charged. This is also what proves
///   the field is per MINUTE, which its name does not say;
/// - it is in the same world as the deck: within a factor of three either way.
fn believable(rate: Decimal, billed: u64, cost: Decimal, deck: Decimal) -> bool {
    let explained = rate * Decimal::from(billed) / Decimal::from(60);
    let slack = (cost * Decimal::new(10, 2)).max(Decimal::new(2, 4));
    let three = Decimal::from(3);
    billed > 0
        && cost > Decimal::ZERO
        && (explained - cost).abs() <= slack
        && rate * three >= deck
        && rate <= deck * three
}

/// Keep the price the carrier actually applied, against the deck row it stands in for.
/// Returns the prefix, for the alert.
async fn remember_rate(
    pool: &Pool,
    cfg: &crate::config::VoipConfig,
    to: &str,
    from: Option<&str>,
    seen: Seen,
) -> Result<Option<String>, sqlx::Error> {
    let Ok(dest) = E164::parse(to) else {
        return Ok(None);
    };
    let origin: Option<String> = from.map(|c| c.chars().filter(char::is_ascii_digit).collect());
    let Some(row) = super::service::deck_row(pool, &cfg.provider, &dest, origin.as_deref()).await?
    else {
        return Ok(None);
    };
    if !believable(seen.rate, seen.billed, seen.cost, row.raw_cost_per_minute) {
        tracing::error!(
            code = "voip_rate_not_believed",
            prefix = %row.prefix, rate = %seen.rate, cost = %seen.cost,
            billed_seconds = seen.billed, deck = %row.raw_cost_per_minute,
            "the carrier's rate does not fit its own bill or our deck; not used for pricing"
        );
        return Ok(Some(row.prefix));
    }
    sqlx::query(
        "INSERT INTO voip_rate_observations
            (provider, prefix, origination, rate_per_minute, billed_seconds, observed_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (provider, prefix, origination) DO UPDATE
            SET rate_per_minute = EXCLUDED.rate_per_minute,
                billed_seconds = EXCLUDED.billed_seconds,
                observed_at = EXCLUDED.observed_at, updated_at = now()
          WHERE voip_rate_observations.observed_at <= EXCLUDED.observed_at",
    )
    .bind(&cfg.provider)
    .bind(&row.prefix)
    .bind(&row.origination)
    .bind(seen.rate)
    .bind(i32::try_from(seen.billed).unwrap_or(i32::MAX))
    .bind(seen.at)
    .execute(pool)
    .await?;
    Ok(Some(row.prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn a_rate_sets_prices_only_when_it_explains_the_bill_and_resembles_the_deck() {
        let deck = d("0.0211");
        assert!(believable(d("0.0211"), 60, d("0.0211"), deck));
        assert!(believable(d("0.02"), 31, d("0.0103"), deck));
        // Per second, or for the whole call: the arithmetic does not close.
        assert!(!believable(d("0.00035"), 60, d("0.0211"), deck));
        assert!(!believable(d("0.0211"), 300, d("0.0211"), deck));
        // Closes, but is another destination's (or direction's) price.
        assert!(!believable(d("0.0035"), 60, d("0.0035"), d("0.30")));
        assert!(!believable(d("0.0211"), 0, d("0"), deck));
    }

    #[test]
    fn the_real_margin_counts_the_translation_and_judges_the_carrier_leg_by_itself() {
        // The 2026-12-22 call: 31 s, 8 credits, Premium, priced on a rate padded for age.
        let quote = serde_json::json!({
            "telephony": "0.026375", "translation": "0.074", "media_streaming": "0",
            "recording": "0", "storage": "0", "ancillary": "0",
        });
        // Billed per second by the carrier.
        let r = realise(d("0.08"), d("0.0109"), 31, Some(&quote), false);
        assert_eq!(r.total_cost, d("0.049133"), "carrier + 31 s of translation");
        assert_eq!(r.margin.unwrap().round_dp(3), d("0.386"));
        assert_eq!(r.destination_margin.unwrap().round_dp(2), d("0.48"));
        // Billed by the whole minute, the same call loses money on its carrier leg.
        let r = realise(d("0.08"), d("0.0211"), 31, Some(&quote), false);
        assert!(r.destination_margin.unwrap() < d("0.20"));
        // Sold by the started minute (0.0363 for the minute plus 31 s of 0.1018: 9 credits), it earns
        // its floor.
        let r = realise(d("0.09"), d("0.0211"), 31, Some(&quote), true);
        assert!(r.margin.unwrap() > d("0.20"));
        assert!(r.destination_margin.unwrap() > d("0.20"));

        // Placed before the breakdown was kept: the whole margin is known, the leg's is not.
        let r = realise(d("0.10"), d("0.09"), 60, None, false);
        assert_eq!(r.margin, Some(d("0.1")));
        assert_eq!(r.destination_margin, None);
        // Nothing charged is not a margin of anything.
        assert_eq!(
            realise(Decimal::ZERO, d("0.01"), 5, Some(&quote), false).margin,
            None
        );
    }
}
