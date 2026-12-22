//! What a translated phone call costs us, and what we may sell it for (spec 0111, R4–R13).
//!
//! Everything here is `rust_decimal::Decimal`. Not for taste — a per-minute rate like
//! $0.225 has no exact binary form, and `server/src/business/credits.rs` already carries
//! the scar tissue from thirty `f64` additions swallowing a whole credit. R8 is a hard
//! rule and this module is where it is kept.
//!
//! ## Margin, not markup
//!
//! The rest of VoxTranslate prices as `cost × (1 + markup)` (`engine/metadata.rs`). The
//! commercial requirement for VoIP is a **gross margin** floor. These are the same
//! statement seen from two sides:
//!
//! ```text
//! margin = markup / (1 + markup)          markup = margin / (1 - margin)
//! ```
//!
//! so the house default of 25% markup **is** a 20% gross margin. Nothing is being
//! reinvented — a guard is being put over the existing convention, expressed in the units
//! the business actually reasons in, and proven for all inputs rather than for an example.
//!
//! ## Why the tail is rounded UP here and given away elsewhere
//!
//! The meeting meter ([`CreditAccumulator`](crate::business::credits::CreditAccumulator))
//! floors to whole credits and deliberately gives away the sub-cent remainder. Copying
//! that here would breach the margin floor on exactly the calls where it matters most: a
//! five-cent call that forgives $0.0099 has given away a fifth of its revenue and lands
//! near zero margin. So VoIP settles its final tail **upwards**. It is at most one cent,
//! it is on the customer's side of a bill they agreed a per-minute rate for, and it is
//! the difference between the margin invariant holding and being approximately true.

use chrono::{DateTime, Duration, Utc};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;

use crate::telephony::E164;
use crate::voip::state::FailureReason;

/// USD. Named so a signature says what it means.
pub type Usd = Decimal;

/// One org credit is one US cent — the same unit `organizations.credits_balance` uses.
fn usd_per_credit() -> Decimal {
    Decimal::new(1, 2)
}

/// Working precision for money. Six decimal places is a hundredth of a cent: far below
/// anything billable, far above the per-second slices we accumulate.
const MONEY_DP: u32 = 6;

// ---------------------------------------------------------------------------
// Provider cost
// ---------------------------------------------------------------------------

/// Everything the call costs **us**, per minute, itemised.
///
/// Itemised rather than a single number because the reconcile step has to explain a
/// margin miss, and "the call cost more than we thought" is not an explanation. Each
/// field is a per-minute USD amount; one-off costs are amortised by the caller over the
/// expected duration, which is the only honest way to express them as a rate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderCost {
    /// Carrier termination for the destination, plus the provider's per-minute platform
    /// fee. From the rate deck (R5) — never a guess.
    pub telephony: Usd,
    /// STT + translation + TTS for **both** directions (R13), at the chosen tier.
    pub translation: Usd,
    /// Media streaming / forking, where the provider charges for it separately.
    pub media_streaming: Usd,
    /// Call recording, when enabled.
    pub recording: Usd,
    /// Object storage for the recording, amortised over its retention period.
    pub storage: Usd,
    /// AI analysis, taxes, surcharges, allocated number rental — anything else real.
    pub ancillary: Usd,
}

impl ProviderCost {
    /// Total per-minute provider cost.
    pub fn total(&self) -> Usd {
        (self.telephony
            + self.translation
            + self.media_streaming
            + self.recording
            + self.storage
            + self.ancillary)
            .round_dp(MONEY_DP)
    }
}

// ---------------------------------------------------------------------------
// Margin policy
// ---------------------------------------------------------------------------

/// Why a price could not be computed. Distinct from a *call* failure: this is a
/// configuration or input problem and it must stop the call, loudly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PricingError {
    /// `VOIP_MIN_GROSS_MARGIN` outside `[0, 1)`. A margin of 1 means infinite price;
    /// above 1 is nonsense; below 0 means selling at a loss on purpose.
    MarginOutOfRange,
    /// `VOIP_COST_SAFETY_BUFFER` negative — a buffer that reduces the price is not a
    /// safety buffer.
    BufferNegative,
    /// A negative cost. Someone's arithmetic is wrong upstream and pricing it would hide
    /// that.
    NegativeCost,
    /// `VOIP_NUMBER_MARKUP_PERCENT` negative — a markup that reduces the price is a
    /// discount, and if we ever want one it should be called that.
    MarkupNegative,
}

impl PricingError {
    pub fn code(self) -> &'static str {
        match self {
            Self::MarginOutOfRange => "margin_out_of_range",
            Self::BufferNegative => "buffer_negative",
            Self::NegativeCost => "negative_cost",
            Self::MarkupNegative => "markup_negative",
        }
    }
}

/// The commercial guard: never sell below `min_gross_margin`, having first inflated the
/// observed cost by `safety_buffer` to absorb the difference between the rate deck and
/// the invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarginPolicy {
    min_gross_margin: Decimal,
    safety_buffer: Decimal,
}

impl MarginPolicy {
    /// `min_gross_margin` and `safety_buffer` are FRACTIONS (`0.20` = 20%), matching the
    /// repo convention where `*_PERCENT` env vars are divided by 100 before they get here.
    pub fn new(min_gross_margin: Decimal, safety_buffer: Decimal) -> Result<Self, PricingError> {
        if min_gross_margin < Decimal::ZERO || min_gross_margin >= Decimal::ONE {
            return Err(PricingError::MarginOutOfRange);
        }
        if safety_buffer < Decimal::ZERO {
            return Err(PricingError::BufferNegative);
        }
        Ok(Self {
            min_gross_margin,
            safety_buffer,
        })
    }

    pub fn min_gross_margin(&self) -> Decimal {
        self.min_gross_margin
    }

    pub fn safety_buffer(&self) -> Decimal {
        self.safety_buffer
    }

    /// The equivalent markup, for talking to the rest of the codebase in its own units.
    pub fn equivalent_markup(&self) -> Decimal {
        self.min_gross_margin / (Decimal::ONE - self.min_gross_margin)
    }

    /// Customer price per minute for a given provider cost.
    ///
    /// `price = cost × (1 + buffer) / (1 - margin)`, rounded **up** at [`MONEY_DP`].
    /// Rounding up is not a rounding preference: rounding to nearest can land a hair
    /// under the floor, and the floor is the thing this function exists to guarantee.
    pub fn price_per_minute(&self, cost: Usd) -> Result<Usd, PricingError> {
        if cost < Decimal::ZERO {
            return Err(PricingError::NegativeCost);
        }
        let buffered = cost * (Decimal::ONE + self.safety_buffer);
        let price = buffered / (Decimal::ONE - self.min_gross_margin);
        Ok(round_up(price, MONEY_DP))
    }

    /// Whether a realised (charge, cost) pair respects the floor. Used by the
    /// post-call reconcile to raise a margin alarm instead of absorbing a loss (R12).
    ///
    /// A zero charge on a zero cost is fine — a call that cost nothing and was billed
    /// nothing has not broken any promise. A zero charge on a positive cost has.
    pub fn is_respected(&self, charge: Usd, cost: Usd) -> bool {
        match realised_margin(charge, cost) {
            Some(m) => m >= self.min_gross_margin,
            // No charge at all: acceptable only if it also cost us nothing.
            None => cost <= Decimal::ZERO,
        }
    }
}

/// Realised gross margin `(charge - cost) / charge`. `None` when nothing was charged,
/// because a margin on zero revenue is not a number, and returning 0 or 1 there would
/// quietly pass or fail the guard for the wrong reason.
pub fn realised_margin(charge: Usd, cost: Usd) -> Option<Decimal> {
    if charge <= Decimal::ZERO {
        return None;
    }
    Some(((charge - cost) / charge).round_dp(MONEY_DP))
}

/// Pass-through pricing for things we BUY on a customer's behalf (spec 0115 R3).
///
/// A telephone number is not a call. There is no translation component, nothing is
/// metered, and nothing is estimated: a bill arrives from the carrier — once when the
/// number is bought, then monthly for as long as it is kept — and we pass it on. The
/// commercial rule for that is a **markup**: `cost × (1 + markup)`, 25% by default,
/// which is a 20% gross margin.
///
/// # Why this is not [`MarginPolicy`]
///
/// They are two policies because they answer two questions, and `docs/voip-billing.md` §1
/// exists because confusing them is expensive: a 20% markup is a 16.7% gross margin, and a
/// 20% gross margin is a 25% markup. A per-minute call price is guarded by a MARGIN floor,
/// because its cost is a forecast made of several moving parts and the floor is the thing
/// that has to survive the invoice. A number's cost is a known number on a known day.
///
/// One type, one function, one environment variable. The brief's instruction not to
/// scatter `* 1.20` through the codebase is the whole reason this exists as a type rather
/// than as an expression at three call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumberMarkupPolicy {
    markup: Decimal,
}

impl NumberMarkupPolicy {
    /// `markup` is a FRACTION (`0.20` = 20%), matching `MarginPolicy` and the repo's
    /// convention of dividing `*_PERCENT` env vars by 100 before they get here.
    pub fn new(markup: Decimal) -> Result<Self, PricingError> {
        if markup < Decimal::ZERO {
            return Err(PricingError::MarkupNegative);
        }
        Ok(Self { markup })
    }

    pub fn markup(&self) -> Decimal {
        self.markup
    }

    /// What the customer pays for something we bought for `provider_cost`.
    ///
    /// Rounded **up** at [`MONEY_DP`], like every other price in this module: the rounding
    /// direction is chosen so the guarantee holds rather than approximately holds.
    pub fn customer_price(&self, provider_cost: Usd) -> Result<Usd, PricingError> {
        if provider_cost < Decimal::ZERO {
            return Err(PricingError::NegativeCost);
        }
        Ok(round_up(
            provider_cost * (Decimal::ONE + self.markup),
            MONEY_DP,
        ))
    }

    /// The same statement from the other side, for anyone reading a margin report.
    ///
    /// `margin = markup / (1 + markup)` — so the default 25% markup is a 20% gross
    /// margin, the same floor calls are held to. A 20% markup would be 16.67%.
    pub fn equivalent_margin(&self) -> Decimal {
        self.markup / (Decimal::ONE + self.markup)
    }
}

/// Round away from zero at `dp` places. `Decimal::round_dp` rounds to nearest, which can
/// land a fraction of a cent under the margin floor.
fn round_up(v: Decimal, dp: u32) -> Decimal {
    let scaled = v * Decimal::from(10u64.pow(dp));
    let ceiled = scaled.ceil();
    (ceiled / Decimal::from(10u64.pow(dp))).round_dp(dp)
}

// ---------------------------------------------------------------------------
// Quote
// ---------------------------------------------------------------------------

/// What the dialer shows before the call and what the reservation is sized from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// Itemised provider cost per minute.
    pub cost: ProviderCost,
    /// Customer price per minute, honouring the margin floor.
    pub price_per_minute: Usd,
    /// Credits to hold for `estimated_minutes` (R9). Always at least 1 for a call that
    /// can connect: holding zero would let an empty pool start a call.
    pub reserve_credits: i32,
    /// What the hold was sized against.
    pub estimated_minutes: i32,
}

impl Quote {
    /// The part of `price_per_minute` charged for every minute *started*: the carrier's leg
    /// and the audio transport, which the carrier bills us by the whole minute. A 31-second
    /// call sold by the second lost money on that part. The rest is charged by the second.
    pub fn per_started_minute(&self) -> Usd {
        let total = self.cost.total();
        if total <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let network = self.cost.telephony + self.cost.media_streaming;
        round_up(network * self.price_per_minute / total, MONEY_DP).min(self.price_per_minute)
    }
}

/// Build a quote. `estimated_minutes` is the reservation horizon, not a promise about
/// duration — the meter settles against reality afterwards (R10).
pub fn quote(
    policy: &MarginPolicy,
    cost: ProviderCost,
    estimated_minutes: i32,
) -> Result<Quote, PricingError> {
    let minutes = estimated_minutes.max(1);
    let price_per_minute = policy.price_per_minute(cost.total())?;
    let hold_usd = price_per_minute * Decimal::from(minutes);
    let reserve_credits = credits_ceil(hold_usd).max(1);
    Ok(Quote {
        cost,
        price_per_minute,
        reserve_credits,
        estimated_minutes: minutes,
    })
}

/// The customer-facing split of a quote's per-minute price.
///
/// Every line is the customer price attributable to one cost component (its cost × the
/// same multiplier the whole price carries), so the lines **sum exactly to
/// `price_per_minute`**: the residual line absorbs rounding and the cost lines the dialer
/// does not itemise (media streaming, recording, storage, ancillary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteBreakdown {
    pub translation: Usd,
    /// The carrier's deck rate for the destination, before any stale margin.
    pub destination: Usd,
    /// The extra charged because the deck row is older than the fresh window; zero if fresh.
    pub stale_margin: Usd,
    /// Recording and its storage; zero when the call is not recorded.
    pub recording: Usd,
    /// Carrying the audio, anything else real, and the rounding of every line above.
    pub other: Usd,
    pub total: Usd,
    /// What the whole call costs us per minute, before markup.
    pub provider_cost: Usd,
    /// `total - provider_cost`.
    pub markup_amount: Usd,
    /// `markup_amount / provider_cost`, in percent, two places. Zero when the cost is zero.
    pub markup_percent: Decimal,
}

/// Split `quote` into customer-facing lines. `raw_telephony` is the carrier rate before
/// the stale margin (`Rate::raw_cost_per_minute`).
pub fn breakdown(quote: &Quote, raw_telephony: Usd) -> QuoteBreakdown {
    let total = quote.price_per_minute;
    let provider_cost = quote.cost.total();
    let share = |c: Usd| -> Usd {
        if provider_cost <= Decimal::ZERO {
            Decimal::ZERO
        } else {
            (c * total / provider_cost).round_dp(MONEY_DP)
        }
    };
    let raw = raw_telephony.min(quote.cost.telephony).max(Decimal::ZERO);
    let translation = share(quote.cost.translation);
    let destination = share(raw);
    let stale_margin = share(quote.cost.telephony - raw);
    let recording = share(quote.cost.recording + quote.cost.storage);
    let other = total - translation - destination - stale_margin - recording;
    let markup_amount = total - provider_cost;
    let markup_percent = if provider_cost > Decimal::ZERO {
        (markup_amount / provider_cost * Decimal::from(100)).round_dp(2)
    } else {
        Decimal::ZERO
    };
    QuoteBreakdown {
        translation,
        destination,
        stale_margin,
        recording,
        other,
        total,
        provider_cost,
        markup_amount,
        markup_percent,
    }
}

impl QuoteBreakdown {
    /// The lines as every screen shows them: the dialer, the admin check and the finished
    /// call read this one shape, so they cannot tell three stories about one price.
    ///
    /// Customer prices only. What a line costs us is not here, and this is stored on the call
    /// where the customer can read it.
    pub fn lines(&self) -> serde_json::Value {
        serde_json::json!({
            "translation": self.translation,
            "destination": self.destination,
            "stale_margin": self.stale_margin,
            "recording": self.recording,
            "other": self.other,
            "total": self.total,
        })
    }
}

/// USD → whole credits, rounded **up**. Used for holds and for the settlement tail; see
/// the module docs for why VoIP rounds up where the meeting meter rounds down.
pub fn credits_ceil(usd: Usd) -> i32 {
    if usd <= Decimal::ZERO {
        return 0;
    }
    (usd / usd_per_credit()).ceil().to_i32().unwrap_or(i32::MAX)
}

/// Whole credits → USD.
pub fn credits_to_usd(credits: i32) -> Usd {
    Decimal::from(credits) * usd_per_credit()
}

/// What a connected call of `seconds` owes at `price_per_minute`, before rounding to
/// credits.
///
/// Multiplies by the elapsed seconds *before* dividing by 60 — the same rule
/// `MinuteRateMeter` documents. Deriving a per-second price first and summing it is the
/// bug that billed a $0.26 minute as 25 credits.
pub fn owed_usd(price_per_minute: Usd, seconds: u64) -> Usd {
    (price_per_minute * Decimal::from(seconds) / Decimal::from(60u64)).round_dp(MONEY_DP)
}

/// Credits due for a completed call of `seconds`. Rounded up, so the realised charge is
/// never below the quoted price (which is what keeps R7 true end to end).
pub fn settle_credits(price_per_minute: Usd, seconds: u64) -> i32 {
    credits_ceil(owed_usd(price_per_minute, seconds))
}

/// Minutes started by a call of `seconds`: what a carrier that bills whole minutes counts.
pub fn started_minutes(seconds: u64) -> u64 {
    seconds.div_ceil(60)
}

/// What a call owes when `per_started_minute` of its price is charged by the started minute
/// and the rest by the second. A whole number of minutes costs exactly the quoted price.
pub fn owed_with_started_minutes(
    price_per_minute: Usd,
    per_started_minute: Usd,
    seconds: u64,
) -> Usd {
    let network = per_started_minute.clamp(Decimal::ZERO, price_per_minute.max(Decimal::ZERO));
    network * Decimal::from(started_minutes(seconds))
        + owed_usd(price_per_minute - network, seconds)
}

/// Seconds a call is charged for. With a network part sold by the started minute, a fraction
/// of a second is a second begun: a call that runs just past a minute counts the minute the
/// carrier counts. A call quoted before that rule keeps whole seconds, as it was quoted.
pub fn billable_seconds(elapsed: Duration, by_started_minute: bool) -> i32 {
    let ms = elapsed.num_milliseconds().max(0);
    let begun = if by_started_minute { 999 } else { 0 };
    i32::try_from(ms.saturating_add(begun) / 1000).unwrap_or(i32::MAX)
}

// ---------------------------------------------------------------------------
// Rate deck
// ---------------------------------------------------------------------------

/// One destination rate, as synced from the provider's public pricing (R5, D11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rate {
    /// E.164 digits without `+`. Longest match wins.
    pub prefix: String,
    /// What the provider charges us per minute for this destination.
    pub cost_per_minute: Usd,
    /// What the carrier's deck says, BEFORE any stale safety margin. Equal to
    /// `cost_per_minute` for a fresh row; kept so a quote can show the margin as its own line.
    pub raw_cost_per_minute: Usd,
    /// Human label, for the dialer and for support ("China Mobile").
    pub description: String,
    /// When this row was synced. Freshness is a correctness property, not metadata.
    pub fetched_at: DateTime<Utc>,
    /// Comma-separated digit prefixes of the CALLER number this price applies to; empty = any.
    pub origination: String,
    /// Older than the fresh window but inside the stale one: `cost_per_minute` already
    /// carries the safety margin, and admins are warned the deck needs re-importing.
    pub stale: bool,
    /// The price comes from a call the carrier has already invoiced, not from the deck.
    pub observed: bool,
}

/// How old a deck row may be before it stops pricing a call.
#[derive(Debug, Clone, Copy)]
pub struct RateFreshness {
    /// Up to this age a row is used as-is.
    pub fresh_max: Duration,
    /// Up to this age a row is used with `margin` added. Past it, the call is refused.
    pub stale_max: Duration,
    /// Fraction added to the cost of a stale row (0.25 = +25%).
    pub margin: Decimal,
}

/// Pick the price for one destination out of every row sharing its longest matching prefix.
///
/// Origination preference: the longest row prefix that matches the caller number wins; a
/// row with no origination is the global price. When the caller is unknown or no row
/// matches it, the DEAREST row is used — pricing a call below what Telnyx may charge is
/// the failure this module refuses everywhere else.
pub fn pick_rate(
    candidates: Vec<Rate>,
    origin_digits: Option<&str>,
    now: DateTime<Utc>,
    freshness: RateFreshness,
) -> Result<Rate, FailureReason> {
    let origin = origin_digits.unwrap_or("");
    let best_len = candidates.iter().map(|r| r.prefix.len()).max();
    let at_best = candidates
        .into_iter()
        .filter(|r| Some(r.prefix.len()) == best_len);
    let rows: Vec<Rate> = at_best.collect();

    // Specificity of a row = the longest caller prefix in its list that the caller matches;
    // `None` means the row does not apply to this caller, `Some(0)` is the global row.
    let specificity = |r: &Rate| -> Option<usize> {
        if r.origination.is_empty() {
            return Some(0);
        }
        r.origination
            .split(',')
            .filter(|o| !o.is_empty() && origin.starts_with(o))
            .map(str::len)
            .max()
    };
    let matched = rows
        .iter()
        .filter_map(|r| specificity(r).map(|s| (s, r)))
        .max_by_key(|(s, _)| *s)
        .map(|(_, r)| r.clone());
    let mut rate = match matched {
        Some(r) => r,
        None => rows
            .into_iter()
            .max_by_key(|r| r.cost_per_minute)
            .ok_or(FailureReason::RateUnavailable)?,
    };

    let age = now.signed_duration_since(rate.fetched_at);
    if age > freshness.stale_max.max(freshness.fresh_max) {
        return Err(FailureReason::RateUnavailable);
    }
    if age > freshness.fresh_max {
        rate.stale = true;
        rate.cost_per_minute =
            (rate.cost_per_minute * (Decimal::ONE + freshness.margin)).round_dp(MONEY_DP);
    }
    Ok(rate)
}

/// The synced rate deck.
///
/// Deliberately fails closed: an unknown or stale destination refuses the call rather
/// than dialing it on a guessed price (R5). That is a real availability cost, taken on
/// purpose — the alternative is discovering the price on the invoice.
#[derive(Debug, Clone, Default)]
pub struct RateDeck {
    rates: Vec<Rate>,
}

impl RateDeck {
    pub fn new(mut rates: Vec<Rate>) -> Self {
        // Longest prefix first, so `lookup` is a linear scan that stops at the best match
        // instead of scoring every row.
        rates.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then_with(|| a.prefix.cmp(&b.prefix))
        });
        Self { rates }
    }

    pub fn is_empty(&self) -> bool {
        self.rates.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rates.len()
    }

    /// Longest-prefix lookup, with a freshness check.
    ///
    /// `max_age` of `None` disables the staleness rule — for tests and for a deployment
    /// that pins a rate deck deliberately. It is not the default anywhere.
    pub fn lookup(
        &self,
        number: &E164,
        now: DateTime<Utc>,
        max_age: Option<Duration>,
    ) -> Result<&Rate, FailureReason> {
        let digits = number.digits();
        let rate = self
            .rates
            .iter()
            .find(|r| digits.starts_with(&r.prefix))
            .ok_or(FailureReason::RateUnavailable)?;
        if let Some(max_age) = max_age {
            if now.signed_duration_since(rate.fetched_at) > max_age {
                return Err(FailureReason::RateUnavailable);
            }
        }
        Ok(rate)
    }
}

/// Convert a per-minute `f64` from config (every existing `*_COST_PER_MINUTE` is one) into
/// `Decimal` without going through a lossy float path in the money math itself.
pub fn usd_from_config(v: f64) -> Usd {
    Decimal::from_f64(v)
        .unwrap_or(Decimal::ZERO)
        .round_dp(MONEY_DP)
}

#[cfg(test)]
mod tests {
    /// Spanish mobile at the invoiced rate, the call of 22 Dec 2026.
    fn spain(translation: &str) -> ProviderCost {
        ProviderCost {
            telephony: "0.0240".parse().unwrap(),
            translation: translation.parse().unwrap(),
            media_streaming: "0.0055".parse().unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn a_short_call_keeps_the_floor_when_the_carrier_bills_whole_minutes() {
        let policy = MarginPolicy::new("0.20".parse().unwrap(), "0.10".parse().unwrap()).unwrap();
        for (translation, at_31_seconds) in [("0.0072", 5), ("0.074", 10)] {
            let cost = spain(translation);
            let q = quote(&policy, cost.clone(), 10).unwrap();
            let network = q.per_started_minute();
            assert_eq!(network, "0.040563".parse().unwrap());
            for seconds in 1..=600u64 {
                let owed = owed_with_started_minutes(q.price_per_minute, network, seconds);
                let charged = credits_to_usd(credits_ceil(owed));
                let incurred = (cost.telephony + cost.media_streaming)
                    * Decimal::from(started_minutes(seconds))
                    + owed_usd(cost.translation, seconds);
                assert!(
                    policy.is_respected(charged, incurred),
                    "{translation} {seconds}s"
                );
            }
            let owed = owed_with_started_minutes(q.price_per_minute, network, 31);
            assert_eq!(credits_ceil(owed), at_31_seconds);
        }
    }

    #[test]
    fn whole_minutes_cost_the_quoted_price_and_no_rule_is_by_the_second() {
        let (price, network): (Usd, Usd) =
            ("0.050463".parse().unwrap(), "0.040563".parse().unwrap());
        assert_eq!(
            owed_with_started_minutes(price, network, 180),
            price * Decimal::from(3)
        );
        assert_eq!(
            owed_with_started_minutes(price, Decimal::ZERO, 31),
            owed_usd(price, 31)
        );
        assert_eq!(owed_with_started_minutes(price, network, 0), Decimal::ZERO);
    }

    #[test]
    fn a_begun_second_is_a_second() {
        assert_eq!(billable_seconds(Duration::milliseconds(60_000), true), 60);
        assert_eq!(billable_seconds(Duration::milliseconds(60_001), true), 61);
        assert_eq!(billable_seconds(Duration::milliseconds(60_999), false), 60);
        assert_eq!(billable_seconds(Duration::milliseconds(-5), true), 0);
    }

    #[test]
    fn breakdown_lines_sum_exactly_to_the_price() {
        let policy = MarginPolicy::new(d("0.30"), d("0.05")).unwrap();
        let cost = ProviderCost {
            telephony: d("0.0170"), // 0.0136 raw + 25% stale margin
            translation: d("0.0090"),
            media_streaming: d("0.0007"),
            ..Default::default()
        };
        let q = quote(&policy, cost, 5).unwrap();
        let b = breakdown(&q, d("0.0136"));
        assert_eq!(
            b.translation + b.destination + b.stale_margin + b.recording + b.other,
            q.price_per_minute
        );
        assert_eq!(b.total, q.price_per_minute);
        assert!(b.stale_margin > Decimal::ZERO);
        assert!(b.other >= Decimal::ZERO);
        assert_eq!(b.markup_amount, b.total - b.provider_cost);
        assert!(b.markup_percent > Decimal::ZERO);
    }

    /// The figures of the 2026-12-22 Premium call, which looked inconsistent and were not:
    /// each line is a customer PRICE, so "destination" is the carrier's 0.0211 times 1.375.
    #[test]
    fn the_production_quote_reconciles_line_by_line() {
        let policy = MarginPolicy::new(d("0.20"), d("0.10")).unwrap();
        let cost = ProviderCost {
            telephony: d("0.026375"), // 0.0211 + 25% for its age
            translation: d("0.074"),  // two directions
            ..Default::default()
        };
        let b = breakdown(&quote(&policy, cost, 10).unwrap(), d("0.0211"));
        assert_eq!(b.total, d("0.138016"));
        assert_eq!(b.translation.round_dp(4), d("0.1018"));
        assert_eq!(b.destination.round_dp(4), d("0.0290"));
        assert_eq!(b.stale_margin.round_dp(4), d("0.0073"));
        assert_eq!(b.markup_percent, d("37.50"));
        assert_eq!(settle_credits(b.total, 31), 8);

        // With what the carrier also charges for, and a rate that needs no padding, the same
        // call is priced within a tenth of a cent of what it was.
        let whole = ProviderCost {
            telephony: d("0.0211"),
            translation: d("0.074"),
            media_streaming: d("0.0055"),
            recording: d("0.002"),
            ..Default::default()
        };
        let b = breakdown(&quote(&policy, whole, 10).unwrap(), d("0.0211"));
        assert_eq!(b.recording.round_dp(4), d("0.0028"));
        assert_eq!((b.total - b.recording).round_dp(4), d("0.1383"));
    }

    #[test]
    fn breakdown_of_a_fresh_rate_has_no_stale_line() {
        let policy = MarginPolicy::new(d("0.30"), d("0.05")).unwrap();
        let cost = ProviderCost {
            telephony: d("0.0136"),
            translation: d("0.0090"),
            ..Default::default()
        };
        let q = quote(&policy, cost, 5).unwrap();
        let b = breakdown(&q, d("0.0136"));
        assert_eq!(b.stale_margin, Decimal::ZERO);
        assert_eq!(
            b.translation + b.destination + b.stale_margin + b.recording + b.other,
            b.total
        );
    }
    use super::*;
    use proptest::prelude::*;

    fn d(s: &str) -> Decimal {
        s.parse().expect("decimal literal")
    }

    fn policy(margin: &str, buffer: &str) -> MarginPolicy {
        MarginPolicy::new(d(margin), d(buffer)).expect("valid policy")
    }

    fn cost_of(total: &str) -> ProviderCost {
        ProviderCost {
            telephony: d(total),
            ..Default::default()
        }
    }

    // ---- the margin identity --------------------------------------------------

    #[test]
    fn twenty_percent_margin_is_the_house_twenty_five_percent_markup() {
        // The whole reason this module is a guard and not a new pricing scheme. If this
        // ever fails, VoIP and the meeting tiers have silently diverged on price.
        let p = policy("0.20", "0");
        assert_eq!(p.equivalent_markup(), d("0.25"));
        // …and the two formulas agree on an actual number.
        let cost = d("0.008");
        assert_eq!(p.price_per_minute(cost).unwrap(), d("0.01"));
        assert_eq!((cost * d("1.25")).round_dp(6), d("0.01"));
    }

    #[test]
    fn a_markup_is_not_a_margin_and_the_difference_is_the_point() {
        // Selling at cost × 1.20 yields a 16.67% margin, not 20%. This is the arithmetic
        // error the requirement calls out by name.
        let cost = d("1.00");
        let naive = cost * d("1.20");
        assert_eq!(
            realised_margin(naive, cost).unwrap().round_dp(4),
            d("0.1667")
        );
        // The correct price for a 20% margin is 1.25, not 1.20.
        assert_eq!(
            policy("0.20", "0").price_per_minute(cost).unwrap(),
            d("1.25")
        );
    }

    // ---- the invariant, as a property (R7) ------------------------------------

    proptest! {
        /// The invariant the business is sold on: for ANY cost, margin and buffer, the
        /// quoted price yields at least the configured gross margin. Examples cannot
        /// establish this; the whole point is that no input escapes it.
        #[test]
        fn quoted_price_never_breaches_the_margin_floor(
            cost_micros in 0i64..50_000_000i64,      // $0 .. $50/min
            margin_bp in 0i64..9_500i64,             // 0% .. 95%
            buffer_bp in 0i64..5_000i64,             // 0% .. 50%
        ) {
            let cost = Decimal::new(cost_micros, 6);
            let policy = MarginPolicy::new(
                Decimal::new(margin_bp, 4),
                Decimal::new(buffer_bp, 4),
            ).unwrap();

            let price = policy.price_per_minute(cost).unwrap();
            prop_assert!(policy.is_respected(price, cost),
                "cost {cost} margin {} buffer {} -> price {price} gives {:?}",
                policy.min_gross_margin(), policy.safety_buffer(),
                realised_margin(price, cost));
        }

        /// The floor must survive the trip through whole credits too. Charging in cents
        /// is where a correct price quietly becomes an incorrect invoice.
        #[test]
        fn settled_credits_never_breach_the_margin_floor(
            cost_micros in 1i64..5_000_000i64,       // $0.000001 .. $5/min
            margin_bp in 0i64..8_000i64,             // 0% .. 80%
            seconds in 1u64..7_200u64,               // 1s .. 2h
        ) {
            let cost_per_minute = Decimal::new(cost_micros, 6);
            let policy = MarginPolicy::new(Decimal::new(margin_bp, 4), Decimal::ZERO).unwrap();
            let price = policy.price_per_minute(cost_per_minute).unwrap();

            let charged = credits_to_usd(settle_credits(price, seconds));
            let incurred = owed_usd(cost_per_minute, seconds);

            prop_assert!(policy.is_respected(charged, incurred),
                "{seconds}s at cost {cost_per_minute}/min, margin {}: charged {charged} \
                 against cost {incurred} -> {:?}",
                policy.min_gross_margin(), realised_margin(charged, incurred));
        }

        /// Rounding up is never *wildly* generous to us either: the settled charge stays
        /// within one credit of what was actually owed. Without this, "round up" could
        /// hide an order-of-magnitude bug and still pass the margin property.
        #[test]
        fn settlement_overcharges_by_less_than_one_credit(
            price_micros in 1i64..10_000_000i64,
            seconds in 1u64..7_200u64,
        ) {
            let price = Decimal::new(price_micros, 6);
            let owed = owed_usd(price, seconds);
            let charged = credits_to_usd(settle_credits(price, seconds));
            prop_assert!(charged >= owed, "charged {charged} < owed {owed}");
            prop_assert!(charged - owed < usd_per_credit(),
                "charged {charged} owed {owed}: overcharge is a whole credit or more");
        }
    }

    // ---- worked examples the property cannot express --------------------------

    #[test]
    fn a_cheap_call_still_clears_the_floor_after_rounding() {
        // The case that killed the "give away the tail" approach: a five-cent call that
        // forgives $0.0099 has given away a fifth of its revenue.
        let p = policy("0.20", "0");
        let cost_per_minute = d("0.04");
        let price = p.price_per_minute(cost_per_minute).unwrap();
        assert_eq!(price, d("0.05"));

        let charged = credits_to_usd(settle_credits(price, 60));
        assert!(p.is_respected(charged, owed_usd(cost_per_minute, 60)));

        // Explicitly: flooring instead would have breached it.
        let floored = credits_to_usd(
            (owed_usd(price, 60) / usd_per_credit())
                .floor()
                .to_i32()
                .unwrap(),
        );
        let _ = floored; // 0.05 lands exactly on a credit here…
                         // …so take a rate that does not: $0.0333/min cost.
        let cost2 = d("0.0333");
        let price2 = p.price_per_minute(cost2).unwrap();
        let owed2 = owed_usd(price2, 37);
        let floored2 = credits_to_usd((owed2 / usd_per_credit()).floor().to_i32().unwrap());
        let ceiled2 = credits_to_usd(settle_credits(price2, 37));
        let incurred2 = owed_usd(cost2, 37);
        assert!(
            !p.is_respected(floored2, incurred2),
            "the floored charge {floored2} was supposed to breach the floor against {incurred2}"
        );
        assert!(p.is_respected(ceiled2, incurred2));
    }

    #[test]
    fn an_expensive_destination_is_priced_the_same_way_as_a_cheap_one() {
        // Satellite-grade rate: no special case, no magic ceiling, same formula.
        let p = policy("0.20", "0.10");
        let price = p.price_per_minute(d("4.00")).unwrap();
        // 4.00 × 1.10 / 0.80 = 5.50
        assert_eq!(price, d("5.5"));
        assert!(p.is_respected(price, d("4.00")));
    }

    #[test]
    fn the_safety_buffer_widens_the_margin_it_does_not_narrow_it() {
        let cost = d("1.00");
        let no_buffer = policy("0.20", "0").price_per_minute(cost).unwrap();
        let buffered = policy("0.20", "0.10").price_per_minute(cost).unwrap();
        assert!(buffered > no_buffer);
        // Against the OBSERVED cost the realised margin is now better than the floor…
        assert!(realised_margin(buffered, cost).unwrap() > d("0.20"));
        // …which is the point: it absorbs the cost being higher than the rate deck said.
        let actual_cost = cost * d("1.10");
        assert!(policy("0.20", "0.10").is_respected(buffered, actual_cost));
    }

    #[test]
    fn zero_cost_is_priced_at_zero_and_that_is_not_a_breach() {
        let p = policy("0.20", "0.10");
        assert_eq!(p.price_per_minute(Decimal::ZERO).unwrap(), Decimal::ZERO);
        assert!(p.is_respected(Decimal::ZERO, Decimal::ZERO));
        // But free on a real cost IS a breach, and must be reported as one.
        assert!(!p.is_respected(Decimal::ZERO, d("0.01")));
    }

    #[test]
    fn both_conversational_directions_are_in_the_cost() {
        // R13. One direction's translation would look profitable and bill half the truth.
        let one_way = d("0.0045");
        let cost = ProviderCost {
            telephony: d("0.012"),
            translation: one_way * Decimal::TWO,
            ..Default::default()
        };
        assert_eq!(cost.total(), d("0.021"));
        let p = policy("0.20", "0");
        let priced_both = p.price_per_minute(cost.total()).unwrap();
        let priced_one = p.price_per_minute(d("0.012") + one_way).unwrap();
        assert!(
            priced_both > priced_one,
            "pricing one direction undercharges every call"
        );
    }

    #[test]
    fn the_itemised_cost_sums_every_component() {
        let cost = ProviderCost {
            telephony: d("0.010"),
            translation: d("0.009"),
            media_streaming: d("0.001"),
            recording: d("0.002"),
            storage: d("0.0005"),
            ancillary: d("0.0015"),
        };
        assert_eq!(cost.total(), d("0.024"));
    }

    // ---- configuration guards -------------------------------------------------

    #[test]
    fn a_nonsensical_policy_is_refused_rather_than_clamped() {
        // Clamping would let a typo in an env var ship a price nobody chose.
        assert_eq!(
            MarginPolicy::new(Decimal::ONE, Decimal::ZERO).unwrap_err(),
            PricingError::MarginOutOfRange
        );
        assert_eq!(
            MarginPolicy::new(d("1.5"), Decimal::ZERO).unwrap_err(),
            PricingError::MarginOutOfRange
        );
        assert_eq!(
            MarginPolicy::new(d("-0.1"), Decimal::ZERO).unwrap_err(),
            PricingError::MarginOutOfRange
        );
        assert_eq!(
            MarginPolicy::new(d("0.2"), d("-0.01")).unwrap_err(),
            PricingError::BufferNegative
        );
        // A zero margin is legal — an internal or promotional deployment may want it —
        // and is therefore a decision, not an accident.
        assert!(MarginPolicy::new(Decimal::ZERO, Decimal::ZERO).is_ok());
    }

    #[test]
    fn a_negative_cost_is_refused() {
        assert_eq!(
            policy("0.2", "0").price_per_minute(d("-0.01")).unwrap_err(),
            PricingError::NegativeCost
        );
    }

    // ---- per-tick math --------------------------------------------------------

    #[test]
    fn a_whole_minute_is_exact_and_ticks_self_correct() {
        // The `MinuteRateMeter` lesson: $0.26/6 has no exact decimal form, so summing
        // six per-tick amounts loses a cent. Multiplying elapsed seconds first does not.
        let price = d("0.26");
        assert_eq!(owed_usd(price, 60), d("0.26"));
        let naive_tick = (price / Decimal::from(6u64)).round_dp(6);
        let summed = naive_tick * Decimal::from(6u64);
        assert!(
            summed < d("0.26"),
            "the naive derivation really does lose money"
        );
        // Intermediate ticks are monotonic and land exactly on the minute.
        let mut last = Decimal::ZERO;
        for s in 1..=60u64 {
            let now = owed_usd(price, s);
            assert!(now >= last, "the meter went backwards at {s}s");
            last = now;
        }
        assert_eq!(last, d("0.26"));
    }

    // ---- quotes and reservations ---------------------------------------------

    #[test]
    fn a_quote_reserves_enough_and_never_zero() {
        let p = policy("0.20", "0.10");
        let q = quote(&p, cost_of("0.04"), 10).unwrap();
        // 0.04 × 1.10 / 0.80 = 0.055/min → 10 min = $0.55 → 55 credits.
        assert_eq!(q.price_per_minute, d("0.055"));
        assert_eq!(q.reserve_credits, 55);
        assert_eq!(q.estimated_minutes, 10);

        // A free destination still holds one credit: a zero hold would let an empty pool
        // start a call, and the pool is what stops runaway spend.
        let free = quote(&p, ProviderCost::default(), 10).unwrap();
        assert_eq!(free.reserve_credits, 1);

        // A nonsense horizon is clamped to one minute rather than reserving nothing.
        assert_eq!(quote(&p, cost_of("0.04"), 0).unwrap().estimated_minutes, 1);
        assert_eq!(quote(&p, cost_of("0.04"), -5).unwrap().estimated_minutes, 1);
    }

    #[test]
    fn credits_conversion_rounds_up_and_round_trips() {
        assert_eq!(credits_ceil(d("0.01")), 1);
        assert_eq!(credits_ceil(d("0.0101")), 2, "any part of a cent is a cent");
        assert_eq!(credits_ceil(d("0.10")), 10);
        assert_eq!(credits_ceil(Decimal::ZERO), 0);
        assert_eq!(credits_ceil(d("-1")), 0);
        assert_eq!(credits_to_usd(55), d("0.55"));
    }

    // ---- rate deck ------------------------------------------------------------

    fn rate(prefix: &str, cost: &str, age_hours: i64) -> Rate {
        Rate {
            prefix: prefix.into(),
            cost_per_minute: d(cost),
            raw_cost_per_minute: d(cost),
            description: prefix.into(),
            fetched_at: Utc::now() - Duration::hours(age_hours),
            origination: String::new(),
            stale: false,
            observed: false,
        }
    }

    fn n(raw: &str) -> E164 {
        E164::parse(raw).expect("test number")
    }

    fn orig_rate(prefix: &str, origination: &str, cost: &str, age_days: i64) -> Rate {
        Rate {
            origination: origination.into(),
            fetched_at: Utc::now() - Duration::days(age_days),
            ..rate(prefix, cost, 0)
        }
    }

    fn fresh_30_stale_180() -> RateFreshness {
        RateFreshness {
            fresh_max: Duration::days(30),
            stale_max: Duration::days(180),
            margin: d("0.25"),
        }
    }

    #[test]
    fn spain_mobile_346_prices_by_origination_and_beats_the_shorter_34_row() {
        let rows = vec![
            orig_rate("34", "", "0.0100", 1),
            orig_rate("346", "", "0.0233", 1),
            orig_rate("346", "34", "0.0240", 1),
            orig_rate("346", "39", "0.0211", 1),
        ];
        let pick = |origin: Option<&str>| {
            pick_rate(rows.clone(), origin, Utc::now(), fresh_30_stale_180())
                .unwrap()
                .cost_per_minute
        };
        // Spanish caller (+34 828…) → the local-origination row, not an arbitrary last row.
        assert_eq!(pick(Some("34828123456")), d("0.0240"));
        // Italian caller → the EEA-style row.
        assert_eq!(pick(Some("390212345678")), d("0.0211"));
        // Unknown caller → the global row, never the cheaper shorter 34 prefix.
        assert_eq!(pick(None), d("0.0233"));
    }

    #[test]
    fn with_only_origination_rows_an_unmatched_caller_pays_the_dearest() {
        let rows = vec![
            orig_rate("346", "34", "0.0240", 1),
            orig_rate("346", "39", "0.0211", 1),
        ];
        let r = pick_rate(rows, Some("1415555"), Utc::now(), fresh_30_stale_180()).unwrap();
        assert_eq!(r.cost_per_minute, d("0.0240"));
    }

    #[test]
    fn a_rate_between_30_and_180_days_is_priced_with_the_safety_margin() {
        let r = pick_rate(
            vec![orig_rate("346", "", "0.0200", 90)],
            None,
            Utc::now(),
            fresh_30_stale_180(),
        )
        .unwrap();
        assert!(r.stale);
        assert_eq!(r.cost_per_minute, d("0.0250"));
    }

    #[test]
    fn a_fresh_rate_is_not_marked_stale_or_padded() {
        let r = pick_rate(
            vec![orig_rate("346", "", "0.0200", 5)],
            None,
            Utc::now(),
            fresh_30_stale_180(),
        )
        .unwrap();
        assert!(!r.stale);
        assert_eq!(r.cost_per_minute, d("0.0200"));
    }

    #[test]
    fn a_rate_older_than_180_days_refuses_the_call() {
        let r = pick_rate(
            vec![orig_rate("346", "", "0.0200", 181)],
            None,
            Utc::now(),
            fresh_30_stale_180(),
        );
        assert_eq!(r.unwrap_err(), FailureReason::RateUnavailable);
    }

    #[test]
    fn no_candidates_means_no_rate() {
        let r = pick_rate(vec![], None, Utc::now(), fresh_30_stale_180());
        assert_eq!(r.unwrap_err(), FailureReason::RateUnavailable);
    }

    #[test]
    fn the_longest_matching_prefix_wins() {
        // The case that matters commercially: mobile ranges cost more than the country
        // baseline, and a shortest-match deck would sell every Chinese mobile at the
        // landline rate.
        let deck = RateDeck::new(vec![
            rate("86", "0.020", 1),
            rate("8613", "0.045", 1),
            rate("861380", "0.060", 1),
        ]);
        let now = Utc::now();
        assert_eq!(
            deck.lookup(&n("+8613800138000"), now, None)
                .unwrap()
                .cost_per_minute,
            d("0.060")
        );
        assert_eq!(
            deck.lookup(&n("+8613911112222"), now, None)
                .unwrap()
                .cost_per_minute,
            d("0.045")
        );
        assert_eq!(
            deck.lookup(&n("+862112345678"), now, None)
                .unwrap()
                .cost_per_minute,
            d("0.020")
        );
    }

    #[test]
    fn an_unknown_destination_refuses_the_call_it_does_not_guess() {
        let deck = RateDeck::new(vec![rate("39", "0.010", 1)]);
        assert_eq!(
            deck.lookup(&n("+8613800138000"), Utc::now(), None)
                .unwrap_err(),
            FailureReason::RateUnavailable
        );
    }

    #[test]
    fn an_empty_deck_refuses_everything() {
        // A deployment whose sync has never run must not dial at all. Failing open here
        // means discovering the price on the invoice.
        let deck = RateDeck::default();
        assert!(deck.is_empty());
        assert_eq!(
            deck.lookup(&n("+393201234567"), Utc::now(), None)
                .unwrap_err(),
            FailureReason::RateUnavailable
        );
    }

    #[test]
    fn a_stale_rate_is_treated_as_no_rate() {
        let deck = RateDeck::new(vec![rate("39", "0.010", 48)]);
        let now = Utc::now();
        assert_eq!(
            deck.lookup(&n("+393201234567"), now, Some(Duration::hours(24)))
                .unwrap_err(),
            FailureReason::RateUnavailable
        );
        // Inside the window it is fine, and with the check disabled it is always fine.
        assert!(deck
            .lookup(&n("+393201234567"), now, Some(Duration::hours(72)))
            .is_ok());
        assert!(deck.lookup(&n("+393201234567"), now, None).is_ok());
    }

    #[test]
    fn ties_between_equal_length_prefixes_are_deterministic() {
        // Two rows of the same length must not resolve by insertion order, or the same
        // number prices differently after a re-sync.
        let a = RateDeck::new(vec![rate("391", "0.010", 1), rate("392", "0.020", 1)]);
        let b = RateDeck::new(vec![rate("392", "0.020", 1), rate("391", "0.010", 1)]);
        let now = Utc::now();
        let num = n("+393201234567");
        assert_eq!(
            a.lookup(&num, now, None).map(|r| r.prefix.clone()),
            b.lookup(&num, now, None).map(|r| r.prefix.clone())
        );
    }

    #[test]
    fn config_floats_become_decimals_without_dragging_binary_error_in() {
        // 0.0036 is not representable in binary; going through Decimal at the boundary is
        // what keeps the rest of this module exact.
        assert_eq!(usd_from_config(0.0036), d("0.0036"));
        assert_eq!(usd_from_config(0.008), d("0.008"));
        assert_eq!(usd_from_config(0.0), Decimal::ZERO);
    }
}

#[cfg(test)]
mod number_markup_tests {
    use super::*;

    fn policy(markup: &str) -> NumberMarkupPolicy {
        NumberMarkupPolicy::new(Decimal::from_str_exact(markup).unwrap()).unwrap()
    }

    #[test]
    fn a_twenty_percent_markup_is_cost_plus_twenty_percent() {
        let p = policy("0.20");
        assert_eq!(
            p.customer_price(Decimal::from_str_exact("1.00").unwrap())
                .unwrap(),
            Decimal::from_str_exact("1.200000").unwrap()
        );
        // A typical European local number, month after month.
        assert_eq!(
            p.customer_price(Decimal::from_str_exact("1.35").unwrap())
                .unwrap(),
            Decimal::from_str_exact("1.620000").unwrap()
        );
    }

    #[test]
    fn a_markup_is_not_a_margin_and_the_type_says_which_it_is() {
        // The distinction docs/voip-billing.md §1 exists to protect: 20% markup is a
        // 16.67% gross margin. Reading one as the other is how a price ends up wrong in
        // the direction nobody notices.
        let p = policy("0.20");
        let margin = p.equivalent_margin();
        assert!(
            margin > Decimal::from_str_exact("0.166").unwrap()
                && margin < Decimal::from_str_exact("0.167").unwrap(),
            "20% markup should be ~16.67% margin, got {margin}"
        );
        // And the call-minute floor is the other statement: 25% markup IS 20% margin.
        let quarter = policy("0.25");
        assert_eq!(
            quarter.equivalent_margin().round_dp(4),
            Decimal::from_str_exact("0.2000").unwrap()
        );
    }

    #[test]
    fn rounding_is_up_so_the_markup_is_never_shaved_off() {
        // 0.015 x 1.2 = 0.018 exactly, but rates arrive with more places than that.
        let p = policy("0.20");
        let priced = p
            .customer_price(Decimal::from_str_exact("0.0123456789").unwrap())
            .unwrap();
        let exact = Decimal::from_str_exact("0.0123456789").unwrap()
            * Decimal::from_str_exact("1.20").unwrap();
        assert!(priced >= exact, "{priced} rounded below the exact {exact}");
        assert_eq!(priced.scale(), MONEY_DP);
    }

    #[test]
    fn a_free_number_stays_free() {
        // Some toll-free ranges and some promotional numbers cost nothing. Twenty percent
        // of nothing is nothing, and inventing a floor here would bill for a gift.
        let p = policy("0.20");
        assert_eq!(p.customer_price(Decimal::ZERO).unwrap(), Decimal::ZERO);
    }

    #[test]
    fn a_negative_cost_is_refused_rather_than_priced() {
        let p = policy("0.20");
        assert_eq!(
            p.customer_price(Decimal::from_str_exact("-1").unwrap()),
            Err(PricingError::NegativeCost)
        );
    }

    #[test]
    fn a_discount_has_to_be_asked_for_by_name() {
        assert_eq!(
            NumberMarkupPolicy::new(Decimal::from_str_exact("-0.1").unwrap()),
            Err(PricingError::MarkupNegative)
        );
        // Zero is legitimate: pass a carrier's price straight through.
        assert!(NumberMarkupPolicy::new(Decimal::ZERO).is_ok());
    }

    #[test]
    fn a_year_of_a_number_is_twelve_priced_months_not_a_priced_year() {
        // Each renewal is its own charge with its own snapshot, so the customer's yearly
        // total is the sum of what they were actually billed — not a figure recomputed
        // from today's rate (spec 0111 R27, and the reason the row stores the price).
        let p = policy("0.20");
        let monthly = p
            .customer_price(Decimal::from_str_exact("1.35").unwrap())
            .unwrap();
        assert_eq!(
            monthly * Decimal::from(12),
            Decimal::from_str_exact("19.440000").unwrap()
        );
    }
}
