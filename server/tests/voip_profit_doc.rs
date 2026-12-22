//! `docs/voip-profit-analysis.md` quotes prices and margins. These are computed here by the
//! code that charges customers; if either changes without the other, this fails and prints the
//! rows to paste.

use rust_decimal::Decimal;
use voxtranslate_server::voip::pricing::{
    credits_ceil, owed_with_started_minutes, quote, started_minutes, MarginPolicy, ProviderCost,
};

const DOC: &str = include_str!("../../docs/voip-profit-analysis.md");

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

const VOICE_AND_STREAM: &str = "0.0055";
/// Text translation of the transcript + hosting, per minute. Assumed, see the document.
const OVERHEAD: &str = "0.002";
/// Card fee on a 49 USD top-up (1.5% + 0.27) and support at 3% of revenue. Assumed.
const PAYMENT_AND_SUPPORT: &str = "0.0505";

fn cost(ai: &str, carrier: &str, recorded: bool) -> ProviderCost {
    ProviderCost {
        telephony: d(carrier),
        translation: d(ai),
        media_streaming: d(VOICE_AND_STREAM),
        recording: if recorded { d("0.002") } else { Decimal::ZERO },
        ..Default::default()
    }
}

fn pct(x: Decimal) -> String {
    format!("{}%", (x * d("100")).round_dp(1).normalize())
}

fn row(label: &str, ai: &str, carrier: &str, recorded: bool) -> String {
    let policy = MarginPolicy::new(d("0.20"), d("0.10")).unwrap();
    let c = cost(ai, carrier, recorded);
    let total = c.total();
    let q = quote(&policy, c, 10).unwrap();
    let price = q.price_per_minute;
    let credits = credits_ceil(owed_with_started_minutes(
        price,
        q.per_started_minute(),
        600,
    ));
    let gross = (price - total) / price;
    let net = (price - total - d(OVERHEAD) - price * d(PAYMENT_AND_SUPPORT)) / price;
    format!(
        "| {label} | {:.4} | {:.4} | {} | {:.2} | {} | {} |",
        total,
        price,
        pct(gross),
        Decimal::from(credits) / d("100"),
        credits,
        pct(net)
    )
}

fn short_row(label: &str, ai: &str, seconds: u64) -> String {
    let policy = MarginPolicy::new(d("0.20"), d("0.10")).unwrap();
    let c = cost(ai, "0.0240", false);
    let ours = (c.telephony + c.media_streaming) * Decimal::from(started_minutes(seconds))
        + c.translation * Decimal::from(seconds) / d("60");
    let q = quote(&policy, c, 10).unwrap();
    let owed = owed_with_started_minutes(q.price_per_minute, q.per_started_minute(), seconds);
    let charged = Decimal::from(credits_ceil(owed)) / d("100");
    let margin = (charged - ours) / charged;
    assert!(margin >= d("0.20"), "{label} {seconds}s earns {margin}");
    format!(
        "| {label} | {seconds} | {ours:.4} | {charged:.2} | {} |",
        pct(margin)
    )
}

#[test]
fn the_profit_document_quotes_what_the_code_charges() {
    let mut rows = Vec::new();
    for (tier, ai) in [("Standard", "0.0072"), ("Premium", "0.074")] {
        rows.push(row(tier, ai, "0.0211", false));
        rows.push(row(&format!("{tier}, recorded"), ai, "0.0211", true));
        for carrier in ["0.0040", "0.0500", "0.1500", "0.3500"] {
            rows.push(row(
                &format!("{tier}, carrier {carrier}"),
                ai,
                carrier,
                false,
            ));
        }
    }
    for (tier, ai) in [("Standard", "0.0072"), ("Premium", "0.074")] {
        for seconds in [5, 31, 61, 130] {
            rows.push(short_row(tier, ai, seconds));
        }
    }
    let missing: Vec<_> = rows.iter().filter(|r| !DOC.contains(r.as_str())).collect();
    assert!(missing.is_empty(), "rows missing:\n{}", rows.join("\n"));
}
