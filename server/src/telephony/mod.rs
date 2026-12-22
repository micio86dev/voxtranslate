//! Telephony provider abstraction (spec 0111, D1).
//!
//! **Provider ids and payloads stop here.** Nothing downstream — orchestration, billing,
//! dashboard, analytics, i18n — may see a Telnyx string, a Telnyx status or a Telnyx URL.
//! The proof that the boundary holds is not a rule anyone has to remember: it is that
//! [`mock::MockTelephonyProvider`] is the provider every automated test runs against, so
//! a leak breaks the build rather than being noticed in review.
//!
//! The trait is deliberately one cohesive interface rather than six small ones. A
//! telephony API *is* one thing: legs, media, recording and rating are the same account
//! and the same session. Splitting it would produce six traits always implemented
//! together and always used together — abstraction with no seam behind it.

pub mod e164;
pub mod mock;
pub mod telnyx;

use std::fmt;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;
use rust_decimal::Decimal;

pub use e164::{E164Error, E164};

use crate::voip::pricing::Rate;
use crate::voip::state::FailureReason;

/// Opaque provider-side identifier for one call leg.
///
/// A newtype, not a `String`, so a leg id cannot be passed where a room code, a call id or
/// a recording id is expected. It is opaque on purpose: the value's *shape* is the
/// provider's business, and code outside `telephony::` may only store it and hand it back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegId(String);

impl LegId {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LegId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a provider can do. Read by the orchestrator instead of `if provider == "telnyx"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    /// Audio can be streamed to us AND written back on the same leg. Without this there
    /// is no translated call at all, only a recorded one.
    pub bidirectional_media: bool,
    /// How many concurrent media streams one leg accepts.
    ///
    /// Telnyx allows exactly **one**, which is why the two legs of a translated call are
    /// never bridged (D2). Carried as a number rather than assumed, so a provider that
    /// allows more is not artificially constrained and one that allows fewer is caught at
    /// startup instead of at 3 a.m.
    pub max_streams_per_leg: u8,
    pub recording: bool,
    /// The provider can speak a sentence in a given language on a leg.
    ///
    /// This is what the consent announcement is played with. It is a capability rather
    /// than an assumption because the disclosure is a legal obligation: a provider that
    /// cannot speak means capture must not start, and that decision has to be made from a
    /// fact rather than from an API call that quietly fails.
    pub speech_synthesis: bool,
    pub dtmf_gather: bool,
    pub inbound: bool,
    /// The provider exposes a machine-readable rate deck (R5 depends on one existing).
    pub rate_deck: bool,
}

/// Static description of a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMetadata {
    /// Stable id, persisted in `voip_calls.provider` and in `voip_provider_events`. Must
    /// never change once shipped.
    pub id: &'static str,
    pub display_name: &'static str,
    /// Where this provider is configured to anchor signalling, media and storage, e.g.
    /// `"eu-fra"`. Free-form because it is the provider's vocabulary — but it is recorded
    /// on every call so a data-flow claim can be audited after the fact.
    pub region: String,
    /// Whether THIS configuration keeps telephony and media inside the EU.
    ///
    /// Only ever about the telephony leg. It says nothing about where translation
    /// happens, and the EU gate (R22) must therefore check the tier as well — see
    /// `docs/voip-data-flow.md`. Conflating the two is exactly the mistake the GDPR
    /// readiness review found already being made about the product as a whole.
    pub eu_telephony: bool,
    /// The number this account presents when the organization has none of its own.
    ///
    /// Lives here rather than being read from a provider-specific env var deeper in the
    /// stack: `TELNYX_DEFAULT_CALLER_ID` is a Telnyx name, and provider names stop at this
    /// boundary. `None` means the deployment configured none, and a call without an
    /// org-owned verified number is then refused rather than placed anonymously.
    pub default_caller_id: Option<String>,
    pub capabilities: ProviderCapabilities,
}

/// Where a leg's audio is sent, and in what shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaStreamConfig {
    /// Our WebSocket endpoint. Built from `VOIP_MEDIA_WS_BASE` plus a single-use token,
    /// never from anything a client supplied — an attacker-chosen `stream_url` would be
    /// an SSRF with the provider as the confused deputy.
    pub url: String,
    /// Wire codec. `L16` avoids µ-law quantisation on our side of the call.
    pub codec: MediaCodec,
    /// Which direction(s) of the leg to send us.
    pub track: MediaTrack,
    /// Send audio back on the same socket. Required for a translated call.
    pub bidirectional: bool,
}

/// Codecs a provider may stream in. Named after the wire formats rather than after any
/// one provider's spelling of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCodec {
    /// G.711 µ-law, 8 kHz. The universal PSTN fallback.
    Pcmu,
    /// G.711 A-law, 8 kHz.
    Pcma,
    /// G.722 wideband, 8 kHz frame clock.
    G722,
    /// Opus, 8 or 16 kHz.
    Opus,
    /// Linear PCM 16-bit, 16 kHz. Preferred: our engines want linear PCM anyway, so this
    /// is the only option with no quantisation step on the way in.
    L16,
}

impl MediaCodec {
    /// Sample rate of the wire format, in Hz.
    pub fn sample_rate(self) -> u32 {
        match self {
            Self::Pcmu | Self::Pcma | Self::G722 => 8_000,
            Self::Opus | Self::L16 => 16_000,
        }
    }

    /// Whether samples arrive as linear PCM, i.e. need no companding step.
    pub fn is_linear(self) -> bool {
        matches!(self, Self::L16)
    }

    /// Stable persisted name, recorded per call for quality diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pcmu => "PCMU",
            Self::Pcma => "PCMA",
            Self::G722 => "G722",
            Self::Opus => "OPUS",
            Self::L16 => "L16",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTrack {
    /// What the far party says.
    Inbound,
    /// What we play to them.
    Outbound,
    Both,
}

/// A request to place an outbound call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialRequest {
    pub to: E164,
    /// Presented caller id. Must be a number the account owns or has verified — the
    /// provider enforces this and so do we, because arbitrary caller-id spoofing is
    /// illegal in most of our markets.
    pub from: E164,
    /// Correlation id carried by every webhook for this leg, so an event can be matched
    /// to a call without trusting the provider's own id mapping.
    pub client_state: String,
    /// Seconds to ring before giving up.
    pub timeout_secs: u32,
    /// Provider-side region hint (anchorsite). Recorded on the call.
    pub region: String,
}

/// A leg the provider has accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallLeg {
    pub id: LegId,
    /// The provider's own session/correlation id, when it has one distinct from the leg.
    pub session_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Audio to play into a leg — announcements, consent prompts, tones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayRequest {
    /// Pre-rendered audio we already hold, base64-encoded in the provider's expected
    /// container. Used for the consent announcement, which we synthesise ourselves so it
    /// is in the recipient's language and says exactly what is true.
    Audio { payload_b64: String },
    /// A provider-hosted or publicly reachable media URL.
    Url { url: String },
    /// Have the provider speak this sentence.
    ///
    /// Used for the consent announcement. The provider's own synthesis is preferred over
    /// rendering audio ourselves because it needs no second vendor, no audio format
    /// negotiation and no cache to go stale — and the announcement is a fixed sentence,
    /// not a conversation, so the quality bar is "intelligible in the right language".
    Speak {
        text: String,
        /// The RECIPIENT's language, not the caller's.
        language: String,
        /// Provider voice id. `None` lets the provider pick for the language.
        voice: Option<String>,
    },
}

/// Collect DTMF from the far party — the consent gate (R20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatherConfig {
    /// Digits that count as an answer.
    pub valid_digits: String,
    pub max_digits: u8,
    pub timeout_secs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingConfig {
    /// Record both directions as separate channels where supported, so a transcript can
    /// attribute a line to a speaker without diarisation.
    pub dual_channel: bool,
    /// Play the provider's recording beep as an ADDITIONAL signal. Never a substitute for
    /// the spoken announcement (D7).
    pub beep: bool,
}

/// The structure of a provider's usage report, with every value stripped.
///
/// `fields` are `(path, json type)` pairs such as `("data[].cost", "string")`; `options`
/// are the filter/field names the provider says it supports. Nothing here can carry a
/// phone number, an amount or an identifier — that is the point of the type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageShape {
    pub options: Vec<String>,
    pub fields: Vec<(String, &'static str)>,
}

/// Authoritative post-call billing record from the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cdr {
    pub leg_id: LegId,
    /// Billable seconds as the PROVIDER counted them, which is what we are actually
    /// invoiced for and need not match our own clock.
    pub billed_seconds: u64,
    /// What this leg cost us, total, in USD.
    pub cost: Decimal,
    /// The per-minute price the carrier applied, when it says.
    pub rate_per_minute: Option<Decimal>,
    /// Negotiated codec, for the quality record.
    pub codec: Option<MediaCodec>,
    /// Carrier hangup cause, already mapped.
    pub hangup_cause: Option<FailureReason>,
}

/// A freshly-minted, short-lived link to download a saved call recording (spec 0111 R21,
/// gap fixed 1.58.5).
///
/// Never persisted: `voip_calls.provider_recording_url` stores whatever the webhook
/// happened to receive at RecordingSaved time, and on Telnyx that is itself a presigned
/// link good for only a few minutes (docs/voip-telnyx-setup.md). Handing that stored URL
/// to the dashboard later just hands back an expired link. This type only ever comes back
/// from [`TelephonyProvider::recording_download_url`], asked for at the moment someone
/// actually wants to play or download the recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingDownloadUrl {
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

/// A provider webhook, normalised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEvent {
    pub provider: &'static str,
    /// The provider's unique id for THIS delivery. The idempotency key (R25): stored
    /// under a UNIQUE constraint so a redelivery is rejected by the database rather than
    /// by application logic that can be raced.
    pub event_id: String,
    pub leg_id: LegId,
    /// Our correlation id, echoed back.
    pub client_state: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub kind: ProviderEventKind,
    /// Facts the provider reports alongside the event that are not lifecycle: kept so the
    /// call detail can say WHY a call ended, instead of only that it did.
    pub detail: EventDetail,
}

/// Provider-reported facts about an event. Everything optional: a provider that does not
/// send a field leaves it `None`, and `None` is rendered as "not reported", never as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventDetail {
    /// The provider's own hangup cause, verbatim (`normal_clearing`, `user_busy`, …).
    pub hangup_cause: Option<String>,
    /// SIP response code at hangup (200, 486, 603, …).
    pub sip_code: Option<i32>,
    /// Who ended the call, as the provider names it (`caller`, `callee`, `unknown`).
    pub hangup_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEventKind {
    Initiated,
    /// Somebody is calling US (spec 0116).
    ///
    /// Deliberately NOT `Initiated`. That one means "the dial we asked for has started",
    /// and overloading one kind for both directions would make every branch downstream ask
    /// "but which way round?" — which is exactly the question a type should answer.
    Incoming {
        /// The caller, as the carrier reports it.
        from: String,
        /// The number of ours that was rung.
        to: String,
    },
    Ringing,
    Answered,
    Hangup {
        cause: FailureReason,
    },
    MediaStarted,
    MediaStopped,
    RecordingStarted,
    /// The provider could not record (or could not finish writing the file). The call goes
    /// on; only the recording is lost, and the customer must be told so.
    RecordingFailed,
    RecordingSaved {
        /// Where the carrier put it. Operational and reconciliation value only — never
        /// served to a client, because on some carriers this URL is publicly fetchable.
        url: String,
        /// The carrier's **durable** handle on the bytes.
        ///
        /// This is what deletion uses. A URL is not a handle: it expires on some
        /// providers and is guessable on others, and neither property belongs in an
        /// erasure path. `None` when the provider does not give us one, which is a fact
        /// worth carrying rather than papering over — an un-deletable recording must be
        /// visible as such.
        recording_id: Option<String>,
        duration_secs: u64,
    },
    Dtmf {
        digit: char,
    },
    /// We asked for a key and the carrier stopped waiting without getting one.
    GatherTimedOut,
    /// An event type we do not model. Recorded (so the ledger is complete and the
    /// redelivery is absorbed) but it moves nothing. Kept as a variant rather than
    /// dropped, because silently discarding an unknown event is how you find out later
    /// that the provider renamed the one that mattered.
    Unhandled {
        raw_type: String,
    },
    /// A number order finished at the provider (spec 0119 "Webhook Fast-Path", design
    /// D5). Deliberately NOT a call-lifecycle event: it describes an ORDER, not a leg, and
    /// carries no `call_control_id` at all. This is a NUDGE only — [`crate::voip::regulatory`]
    /// is the one place that reads it, and it does nothing but move an affected number's
    /// next reconcile check to now; the sweep is what actually reads the provider's live
    /// status and applies it.
    NumberOrderCompleted {
        order_id: String,
        /// One sub-order per number on the parent order.
        sub_order_ids: Vec<String>,
    },
}

/// Why a provider call failed. Separate from [`FailureReason`], which describes the
/// *call*; this describes the *API interaction*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// Credentials rejected.
    Unauthorized,
    /// The provider account has no balance / is suspended.
    AccountBlocked,
    /// The provider rate-limited us.
    RateLimited,
    /// The destination was refused by the provider (not permitted on this account, or an
    /// invalid number the provider caught before we did).
    DestinationRefused,
    /// Network, timeout, 5xx.
    Unavailable { detail: String },
    /// The provider replied with something we cannot parse. Distinguished from
    /// `Unavailable` so a contract drift shows up as a contract problem.
    Malformed { detail: String },
    /// The requested operation is not supported by this provider's capabilities.
    Unsupported { operation: &'static str },
}

impl ProviderError {
    /// How the call should be recorded when the provider fails this way.
    pub fn as_failure_reason(&self) -> FailureReason {
        match self {
            Self::DestinationRefused => FailureReason::DestinationNotAllowed,
            _ => FailureReason::ProviderUnavailable,
        }
    }

    /// Whether retrying the same request could plausibly succeed. A dial is NOT retried
    /// automatically even when this is true — an automatic retry on a paid call is how a
    /// transient blip becomes two calls and two invoices.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::RateLimited | Self::Unavailable { .. })
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("provider rejected our credentials"),
            Self::AccountBlocked => f.write_str("provider account blocked or out of balance"),
            Self::RateLimited => f.write_str("provider rate limited"),
            Self::DestinationRefused => f.write_str("provider refused the destination"),
            Self::Unavailable { detail } => write!(f, "provider unavailable: {detail}"),
            Self::Malformed { detail } => {
                write!(f, "provider sent something unparseable: {detail}")
            }
            Self::Unsupported { operation } => write!(f, "provider cannot {operation}"),
        }
    }
}

/// Why a webhook was not applied.
///
/// The first four mean the webhook was **refused** and no state changed (R24). [`Internal`]
/// is different in kind and the distinction is load-bearing: it means we could not process
/// a webhook that may well be valid, so the provider must be told to **retry**. Collapsing
/// it into a refusal tells the provider "this will never verify", and a transient database
/// blip during a hangup webhook then loses that event permanently — leaving a call stuck
/// non-terminal with the customer's credits held.
///
/// [`Internal`]: WebhookError::Internal
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookError {
    /// No signature header at all.
    MissingSignature,
    /// Signature present but not valid for this body and key.
    BadSignature,
    /// Timestamp outside the tolerance window — a replay, or a clock so far out that we
    /// cannot tell the difference.
    StaleTimestamp,
    /// Body is not the shape we expect.
    Malformed { detail: String },
    /// We failed to process it — storage, not signature. **Retryable.**
    Internal { detail: String },
}

impl WebhookError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingSignature => "missing_signature",
            Self::BadSignature => "bad_signature",
            Self::StaleTimestamp => "stale_timestamp",
            Self::Malformed { .. } => "malformed",
            Self::Internal { .. } => "internal_error",
        }
    }

    /// Whether the provider should try again.
    ///
    /// Only an internal failure is retryable. A bad signature never becomes a good one,
    /// and telling the provider to retry it burns their queue and our rate limit for hours.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Internal { .. })
    }
}

/// The headers a webhook verification needs, lifted out of any HTTP framework so the
/// verification is a pure function that can be tested without a server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookHeaders {
    pub signature: Option<String>,
    pub timestamp: Option<String>,
}

// ---- number management (spec 0115) ----------------------------------------

/// The provider's own id for a number we own. Opaque here on purpose: releasing or
/// inspecting a number must not need a second lookup, and the shape of the id is the
/// provider's business.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderNumberId(pub String);

impl ProviderNumberId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What kind of number, in the terms a customer thinks in rather than a carrier's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberKind {
    Local,
    National,
    TollFree,
    Mobile,
}

impl NumberKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::National => "national",
            Self::TollFree => "toll_free",
            Self::Mobile => "mobile",
        }
    }

    /// Unknown input becomes `Local`, the commonest and least surprising kind — the same
    /// fail-to-the-narrow-case habit `RolloutStage::parse` follows.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "national" => Self::National,
            "toll_free" | "tollfree" | "toll-free" => Self::TollFree,
            "mobile" => Self::Mobile,
            _ => Self::Local,
        }
    }
}

/// A search, in human terms: a country, optionally a place, optionally a kind.
#[derive(Debug, Clone)]
pub struct NumberSearch {
    /// ISO 3166-1 alpha-2.
    pub country: String,
    /// Area or city code, where the country has them and the provider supports filtering.
    pub area_code: Option<String>,
    pub kind: Option<NumberKind>,
    pub limit: u8,
}

/// One number the provider is offering, with what IT costs us — never what we charge.
///
/// The customer price is computed by `voip::pricing::NumberMarkupPolicy` at the edge, so
/// the markup lives in one place and a provider adapter cannot accidentally apply it.
#[derive(Debug, Clone)]
pub struct NumberOffer {
    pub e164: String,
    pub country: String,
    pub kind: NumberKind,
    pub monthly_cost: Decimal,
    pub setup_cost: Decimal,
    pub currency: String,
    /// What a regulator wants before this number can carry traffic, in the provider's
    /// words. `None` means nothing is required — not "we did not ask".
    pub regulatory_requirement: Option<String>,
    /// What the line can do, in the provider's words (`voice`, `sms`, `emergency`…). Empty
    /// when the provider did not say, which is not the same as "nothing".
    pub features: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PurchaseRequest {
    pub e164: String,
    /// Ours, not the provider's: the same key must buy the same number once, however many
    /// times a flaky network makes the client retry.
    pub idempotency_key: String,
}

/// Where a number is in its life. Mirrors what a customer needs to know, not a carrier's
/// internal state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberStatus {
    Ordering,
    /// A regulator is the blocker. Saying "active" here would be a lie with a fine
    /// attached.
    PendingRegulatory,
    /// Requirements were submitted and attached to the sub-order; awaiting the
    /// provider's decision (spec 0119 R5).
    RegulatoryReview,
    /// The provider's own `requirement-info-exception` state, projected onto our
    /// vocabulary. Resubmittable — never terminal — the reason lives in `status_reason`
    /// (spec 0119 R5).
    RegulatoryRejected,
    Active,
    Suspended,
    Releasing,
    Released,
    Failed,
}

impl NumberStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ordering => "ordering",
            Self::PendingRegulatory => "pending_regulatory",
            Self::RegulatoryReview => "regulatory_review",
            Self::RegulatoryRejected => "regulatory_rejected",
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Releasing => "releasing",
            Self::Released => "released",
            Self::Failed => "failed",
        }
    }

    /// Unknown provider state becomes `Ordering`, never `Active`: a number we cannot read
    /// the status of must not be presented as caller id.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending_regulatory" | "pending-regulatory" | "pending" => Self::PendingRegulatory,
            "regulatory_review" | "regulatory-review" => Self::RegulatoryReview,
            "regulatory_rejected" | "regulatory-rejected" => Self::RegulatoryRejected,
            // `success` is an ORDER's word for a number that is now live.
            "active" | "success" => Self::Active,
            "suspended" => Self::Suspended,
            "releasing" => Self::Releasing,
            "released" | "deleted" => Self::Released,
            "failed" | "failure" | "cancelled" | "canceled" => Self::Failed,
            _ => Self::Ordering,
        }
    }
}

/// The provider's own handle on the sub-order for one purchased number, needed to poll
/// status, submit requirements and attach a requirement group (spec 0119). Opaque, like
/// [`ProviderNumberId`]: its shape is the provider's business.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubOrderId(pub String);

impl SubOrderId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Both halves of a purchase's identity at the provider: the parent order and this
/// number's own sub-order within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRef {
    pub order_id: String,
    pub sub_order_id: SubOrderId,
}

#[derive(Debug, Clone)]
pub struct PurchasedNumber {
    pub provider_number_id: ProviderNumberId,
    pub e164: String,
    pub status: NumberStatus,
    pub monthly_cost: Decimal,
    pub setup_cost: Decimal,
    pub currency: String,
    pub regulatory_requirement: Option<String>,
    /// `None` only where a provider genuinely has no order/sub-order concept for a
    /// purchase; every real Telnyx purchase has one regardless of regulatory status.
    pub order: Option<OrderRef>,
}

// ---- regulatory requirements (spec 0119) -----------------------------------

/// What the requirement list is FOR. A single variant today because only ordering-time
/// requirements are in scope (spec 0119 §Out of Scope); kept as an enum rather than a
/// bare marker so a later action (e.g. porting) extends this type instead of replacing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementAction {
    Ordering,
}

impl RequirementAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ordering => "ordering",
        }
    }
}

/// A country + phone-number-type + action triple, which is exactly how a provider scopes
/// both a requirement list and a requirement group (design D7).
#[derive(Debug, Clone)]
pub struct RequirementQuery {
    /// ISO 3166-1 alpha-2.
    pub country: String,
    pub kind: NumberKind,
    pub action: RequirementAction,
}

/// The shape of the value one requirement field expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementKind {
    Textual,
    Address,
    Document,
}

impl RequirementKind {
    /// Telnyx's own `field_type` vocabulary is `textual`, `datetime`, `address`, `document`
    /// (verified against the published OpenAPI spec, `RegulatoryRequirements`/
    /// `SubNumberOrderRegulatoryRequirement` schemas, 2026-09-16). This crate has no
    /// separate date type, so `datetime` folds into `Textual` — a free-text field is a
    /// strictly safe superset of a date field. Anything else unrecognised also falls to
    /// `Textual` rather than `Document`, because rendering an unknown kind as a plain text
    /// box is recoverable; rendering it as a file uploader for a field that is not one is
    /// not.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "address" => Self::Address,
            "document" => Self::Document,
            _ => Self::Textual,
        }
    }

    /// The wire word this crate emits for a kind, in the dashboard-facing requirements
    /// view — the same three words [`Self::parse`] recognises for `address`/`document`,
    /// with `textual` as the catch-all it also falls back to.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Textual => "textual",
            Self::Address => "address",
            Self::Document => "document",
        }
    }
}

/// One field the regulator wants, described in the provider's own words so the dashboard
/// can render a form without this crate knowing what "KYC" means in any given country.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementSpec {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub example: Option<String>,
    pub kind: RequirementKind,
}

/// Opaque provider handle for a requirement group, reused across purchases in the same
/// org + country + phone-number-type + action combination (design D7).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequirementGroupId(pub String);

/// Where a requirement group is in the provider's own approval pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupStatus {
    Unapproved,
    PendingApproval,
    Approved,
    Declined,
    Expired,
    NoLongerEligible,
    /// A provider word this crate does not recognise yet. Never treated as `Approved` —
    /// an unrecognised group state must not be reused for a later purchase.
    Unknown,
}

impl GroupStatus {
    /// Telnyx's own `RequirementGroup.status` enum (verified against the published OpenAPI
    /// spec 2026-09-16) is hyphenated: `approved`, `unapproved`, `pending-approval`,
    /// `declined`, `expired`. `no-longer-eligible` is not in that enum but is accepted here
    /// too (both hyphen and underscore forms) because it is this crate's own documented
    /// vocabulary for a group that outlived its approval — better to recognise it if the
    /// provider ever sends it than to fail closed into `Unknown` for a word we already have
    /// a home for. Anything else unrecognised is `Unknown`, never `Approved` (see above).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "approved" => Self::Approved,
            "unapproved" => Self::Unapproved,
            "pending-approval" => Self::PendingApproval,
            "declined" => Self::Declined,
            "expired" => Self::Expired,
            "no-longer-eligible" => Self::NoLongerEligible,
            _ => Self::Unknown,
        }
    }

    /// The underscore vocabulary `voip_requirement_groups.status` stores (migration 064's
    /// CHECK constraint), which is OUR OWN column and therefore not obliged to match
    /// Telnyx's hyphenated wire form. [`Self::parse`] already accepts both forms, so this
    /// and [`Self::parse`] round-trip for every variant.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unapproved => "unapproved",
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Declined => "declined",
            Self::Expired => "expired",
            Self::NoLongerEligible => "no_longer_eligible",
            Self::Unknown => "unknown",
        }
    }
}

/// A physical mailing address, as the provider's address-verification endpoint wants it.
///
/// **Design D13, resolved against Telnyx's published OpenAPI spec** (`AddressCreate`
/// schema, `POST /v2/addresses`, verified 2026-09-16): the required fields are
/// `first_name`, `last_name`, `business_name`, `street_address`, `locality` and
/// `country_code` — `postal_code` is accepted but not required by that schema, and is
/// kept here anyway because the caller collecting this value already has it. The three
/// name fields were missing from this type through PR3 (it was written against Telnyx's
/// address OBJECT docs, which describe what an address looks like once it exists, not
/// what creating one requires); PR4 adds them. A regulatory address has no natural
/// "customer name" of its own, so the caller populating this struct is expected to
/// source `first_name`/`last_name`/`business_name` from the org's own profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressValue {
    pub first_name: String,
    pub last_name: String,
    pub business_name: String,
    pub street_address: String,
    pub extended_address: Option<String>,
    pub locality: String,
    pub administrative_area: Option<String>,
    pub postal_code: String,
    /// ISO 3166-1 alpha-2.
    pub country_code: String,
}

/// One submitted requirement value. An enum, not a `String`, so a document id can never be
/// typo'd into the textual-field slot and forwarded to the provider as free text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Text(String),
    Address(AddressValue),
    /// A document id already returned by [`TelephonyProvider::upload_document`].
    Document(String),
}

/// A requirement group and the values submitted against it so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementGroup {
    pub id: RequirementGroupId,
    pub status: GroupStatus,
    pub requirements: Vec<(RequirementSpec, Option<FieldValue>)>,
}

/// A document to stream through to the provider. `body` is a `'static` stream so it can
/// outlive the (non-`'static`) multipart field it was read from — the whole point of D9:
/// no buffer big enough to hold the file, no temp file that could hold PII.
pub struct DocumentUpload {
    pub content_type: &'static str,
    pub body: BoxStream<'static, Result<Bytes, std::io::Error>>,
}

impl fmt::Debug for DocumentUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The stream has no useful Debug shape, and printing it must never be tempting as
        // a way to "peek" at document bytes.
        f.debug_struct("DocumentUpload")
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

/// What the provider handed back after accepting a document. No bytes, no filename — see
/// design D12.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedDocument {
    pub id: String,
    pub av_scan_status: String,
}

/// The parent order's own lifecycle, distinct from the requirements pipeline riding on top
/// of it — an order can succeed or fail independently of whether requirements were ever
/// needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderStatus {
    Pending,
    Success,
    Failure,
    Cancelled,
    Deleted,
    Unknown,
}

impl OrderStatus {
    /// Telnyx's own `numbers_SubNumberOrder.status` enum (verified against the published
    /// OpenAPI spec 2026-09-16) is only `pending`, `success`, `failure`. `cancelled` and
    /// `deleted` are accepted too — `POST /v2/sub_number_orders/:id/cancel` exists as a
    /// real operation and [`crate::voip::regulatory::transition`] already models a
    /// cancelled/deleted order as its own outcome (spec 0119 R5's deadline-miss
    /// cancellation) — recognising the word the spec's own cancel endpoint implies costs
    /// nothing, even though no confirmed response has shown it yet. Anything else
    /// unrecognised is `Unknown`, never guessed as `Success`.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Self::Pending,
            "success" => Self::Success,
            "failure" => Self::Failure,
            "cancelled" | "canceled" => Self::Cancelled,
            "deleted" => Self::Deleted,
            _ => Self::Unknown,
        }
    }
}

/// Where the REQUIREMENTS side of a sub-order sits, independent of the order's own status.
/// Named after Telnyx's own states except `Exception`, which is Telnyx's
/// `requirement-info-exception` carrying the rejection reason (spec 0119 R5) — projected
/// here rather than exposed as a Telnyx string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequirementsStatus {
    InfoPending,
    UnderReview,
    Exception { reason: Option<String> },
    Approved,
    Unknown,
}

/// Everything [`regulatory::transition`] needs to decide the next [`NumberStatus`].
///
/// [`regulatory::transition`]: crate::voip::regulatory::transition
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubOrderState {
    pub order: OrderStatus,
    pub requirements: RequirementsStatus,
    pub group: Option<RequirementGroupId>,
}

/// How the provider proves the caller owns a number they already have elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationMethod {
    /// We call the number and read a code.
    Call,
    Sms,
}

#[derive(Debug, Clone)]
pub struct VerificationStart {
    pub id: String,
    pub method: VerificationMethod,
    /// The code the person will hear or read, when the provider tells us what it is.
    /// `None` when the provider keeps it to itself and only reports the outcome.
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationState {
    Pending,
    Verified,
    Rejected,
}

impl VerificationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Verified => "verified",
            Self::Rejected => "rejected",
        }
    }

    /// Anything unrecognised is `Pending`, never `Verified`. Presenting a number we have
    /// not proved the customer owns is illegal in most of our markets, so the failure
    /// direction here is not a style choice.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "verified" | "success" | "succeeded" => Self::Verified,
            "rejected" | "failed" | "expired" => Self::Rejected,
            _ => Self::Pending,
        }
    }
}

// ---- SIP, declared but not implemented (spec 0118) ------------------------

/// An Enterprise customer's own telephone system, as we would need to describe it.
///
/// Declared so the shape is agreed before somebody needs it, and so a later
/// implementation is filling in a boundary rather than inventing one. Both adapters answer
/// `Unsupported` — see the trait methods for why that is the honest answer rather than a
/// stub that returns success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipConnection {
    pub id: String,
    pub name: String,
    /// Where the customer's PBX is reachable, once somebody has recorded it.
    pub fqdn: Option<String>,
    pub authenticated_by_ip: bool,
}

/// One telephony provider.
#[async_trait]
pub trait TelephonyProvider: Send + Sync {
    fn metadata(&self) -> &ProviderMetadata;

    /// Place an outbound call. Returns as soon as the provider accepts it — `answered`
    /// arrives later, as a webhook.
    async fn dial(&self, req: DialRequest) -> Result<CallLeg, ProviderError>;

    /// Answer an inbound leg (Mode 2).
    async fn answer(&self, leg: &LegId) -> Result<(), ProviderError>;

    /// End a leg. Idempotent by contract: hanging up an already-dead leg is `Ok`, because
    /// teardown races the far party hanging up and losing that race must not surface as an
    /// error the operator has to interpret.
    async fn hangup(&self, leg: &LegId) -> Result<(), ProviderError>;

    async fn start_media_stream(
        &self,
        leg: &LegId,
        cfg: MediaStreamConfig,
    ) -> Result<(), ProviderError>;

    async fn stop_media_stream(&self, leg: &LegId) -> Result<(), ProviderError>;

    /// Play audio into a leg (the consent announcement).
    async fn play(&self, leg: &LegId, req: PlayRequest) -> Result<(), ProviderError>;

    /// Ask for DTMF. Digits arrive as [`ProviderEventKind::Dtmf`] webhooks.
    async fn gather(&self, leg: &LegId, cfg: GatherConfig) -> Result<(), ProviderError>;

    /// Speak a prompt AND listen for a key in one command, so the speech ends the instant
    /// a valid key is pressed.
    ///
    /// The default is the two-command sequence (`play` then `gather`), which is correct
    /// everywhere but lets the announcement talk over the answer on a carrier whose `gather`
    /// does not interrupt a playback already running — the 2026-12-21 retest: "I pressed 1
    /// and the message kept going". A provider with a combined command overrides this.
    async fn speak_and_gather(
        &self,
        leg: &LegId,
        speak: PlayRequest,
        cfg: GatherConfig,
    ) -> Result<(), ProviderError> {
        self.play(leg, speak).await?;
        self.gather(leg, cfg).await
    }

    /// Send DTMF tones on a connected leg — the operator's keypad, for the menus and
    /// extensions a person reached by telephone still asks for ("press 2 for…").
    /// `Unsupported` for a provider that cannot, so the route can say so instead of
    /// pretending the digits went out.
    async fn send_dtmf(&self, _leg: &LegId, _digits: &str) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported {
            operation: "send DTMF tones",
        })
    }

    /// Stop whatever is being played into the leg. Idempotent: nothing playing is `Ok`.
    ///
    /// Called the moment a consent key arrives, as a belt to the combined command's braces.
    /// The default is a no-op for a provider that cannot, or need not, stop playback.
    async fn stop_playback(&self, _leg: &LegId) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn start_recording(&self, leg: &LegId, cfg: RecordingConfig)
        -> Result<(), ProviderError>;

    async fn stop_recording(&self, leg: &LegId) -> Result<(), ProviderError>;

    /// Delete a recording from the provider's storage, permanently.
    ///
    /// Called by GDPR erasure, which is why it takes the recording id rather than the leg:
    /// by the time erasure runs the call is long over, and the leg id names a call, not a
    /// file. A provider that cannot delete must return an error rather than `Ok(())` —
    /// erasure aborts on failure and stays retryable, and a silent success would leave the
    /// bytes in place while telling the person they were erased.
    async fn delete_recording(&self, recording_id: &str) -> Result<(), ProviderError>;

    /// The id of the recording made on `leg`, when the provider has one.
    ///
    /// For the call whose "recording saved" notice never arrived. `Ok(None)` is an answer —
    /// there is no such file — and the caller will tell the customer so; anything uncertain
    /// must be an `Err`. The default is `Err`, because a provider that cannot look must not
    /// be read as one that looked and found nothing.
    async fn find_recording(&self, _leg: &LegId) -> Result<Option<String>, ProviderError> {
        Err(ProviderError::Unsupported {
            operation: "look up a recording by leg",
        })
    }

    /// A fresh, short-lived URL to download a saved recording (spec 0111 R21, gap fixed
    /// 1.58.5). `Ok(None)` means "nothing to hand out" — the provider has no such
    /// recording (already purged by retention, or never existed) or has not produced a
    /// download link for it yet. Distinguished from `Err` the same way [`Self::fetch_cdr`]
    /// distinguishes "no data" from "the call failed": callers treat both `None` and a 404
    /// identically, so a provider is free to report either.
    async fn recording_download_url(
        &self,
        recording_id: &str,
    ) -> Result<Option<RecordingDownloadUrl>, ProviderError>;

    /// Authoritative cost for a finished leg (R12). `None` while the provider has not
    /// rated it yet — which is normal for a minute or two after hangup.
    async fn fetch_cdr(&self, leg: &LegId) -> Result<Option<Cdr>, ProviderError>;

    /// Pull the current rate deck (D11).
    async fn fetch_rate_deck(&self) -> Result<Vec<Rate>, ProviderError>;

    /// Read-only probe of the provider's usage-report API: what fields does it actually
    /// return? Field NAMES and TYPES only, never a value — a CDR row carries phone numbers.
    ///
    /// This exists so a cost parser is written against a shape somebody has seen, not one
    /// somebody hoped for (see `TelnyxProvider::fetch_rate_deck`). Providers without such
    /// an API keep the default.
    async fn probe_usage_reports(&self) -> Result<UsageShape, ProviderError> {
        Err(ProviderError::Unsupported {
            operation: "probe the provider's usage reports",
        })
    }

    // ---- number management (spec 0115) ------------------------------------
    //
    // Every one of these may answer `ProviderError::Unsupported`, the way `fetch_cdr` and
    // `fetch_rate_deck` already do. An account that cannot buy numbers, or an API that
    // does not expose the operation, is a fact to report — not something to paper over
    // with a fabricated success.

    /// Numbers available to buy, in the terms a customer searched in.
    async fn search_numbers(&self, q: NumberSearch) -> Result<Vec<NumberOffer>, ProviderError>;

    /// Buy one. `req.idempotency_key` is OURS: the same key must buy the same number once,
    /// however many times a flaky network makes the client retry.
    async fn purchase_number(&self, req: PurchaseRequest)
        -> Result<PurchasedNumber, ProviderError>;

    /// Give one back. Irreversible from the customer's point of view — somebody else may
    /// hold that number an hour later — so the product asks twice before calling this.
    ///
    /// Takes the number as well as the id: the id an ORDER returns is not always the id the
    /// line is held under, and deleting the wrong one reads as "already gone".
    async fn release_number(&self, id: &ProviderNumberId, e164: &str) -> Result<(), ProviderError>;

    /// Where the provider thinks a number is, for the reconcile sweep to compare against
    /// what we think.
    async fn number_status(&self, id: &ProviderNumberId) -> Result<NumberStatus, ProviderError>;

    /// Begin proving that the customer owns a number they hold somewhere else, so it can
    /// be presented as caller id.
    async fn start_caller_id_verification(
        &self,
        e164: &E164,
    ) -> Result<VerificationStart, ProviderError>;

    /// Has it succeeded yet?
    async fn check_caller_id_verification(
        &self,
        id: &str,
    ) -> Result<VerificationState, ProviderError>;

    // ---- regulatory requirements (spec 0119) -------------------------------
    //
    // Seven explicit methods, implemented in BOTH adapters (design D1) — the same
    // "explicit beats a default that fails silently" rule the rest of this trait
    // already follows. PR2 gives Telnyx `Unsupported` stubs; PR3 fills them in.

    /// The fields Telnyx wants for this country/kind/action, sourced live from the
    /// provider so a regulator's changing paperwork never drifts from what this dashboard
    /// shows.
    async fn list_requirements(
        &self,
        query: &RequirementQuery,
    ) -> Result<Vec<RequirementSpec>, ProviderError>;

    /// Start a fresh requirement group for this combination. Reuse of an already-approved
    /// group is the CALLER's decision (design D7/D8) — this method always creates.
    async fn create_requirement_group(
        &self,
        query: &RequirementQuery,
        customer_ref: &str,
    ) -> Result<RequirementGroup, ProviderError>;

    /// Current state of a group, including whatever values have been submitted so far.
    /// `Ok(None)` means the provider has no record of this id.
    async fn get_requirement_group(
        &self,
        id: &RequirementGroupId,
    ) -> Result<Option<RequirementGroup>, ProviderError>;

    /// Forward field values against an already-created group.
    async fn submit_requirement_values(
        &self,
        id: &RequirementGroupId,
        values: &[(String, FieldValue)],
    ) -> Result<RequirementGroup, ProviderError>;

    /// Stream one document straight to the provider. No caller of this method may buffer
    /// `upload.body` first — that would defeat the entire point of D9.
    async fn upload_document(
        &self,
        upload: DocumentUpload,
    ) -> Result<UploadedDocument, ProviderError>;

    /// Where a purchased number's sub-order stands right now, for the reconcile sweep.
    /// `Ok(None)` means the provider has no record of this sub-order (e.g. a 404).
    async fn sub_order_status(
        &self,
        id: &SubOrderId,
    ) -> Result<Option<SubOrderState>, ProviderError>;

    /// Attach an (already created or reused) requirement group to a sub-order.
    async fn attach_requirement_group(
        &self,
        sub_order: &SubOrderId,
        group: &RequirementGroupId,
    ) -> Result<SubOrderState, ProviderError>;

    // ---- SIP / PBX (spec 0118) ---------------------------------------------
    //
    // Declared, and `Unsupported` in both adapters. A SIP connection cannot be created,
    // credentialled or tested without a live carrier account — and an adapter written
    // against documentation and never run is an adapter that does not work. The alternative
    // is worse than the gap: a method that returned a fabricated success would tell an
    // Enterprise customer their PBX was connected when nothing had been configured at all.
    //
    // `docs/voip-telnyx-setup.md` and spec 0118 §7 list exactly what is needed to finish it.

    /// Create a SIP connection for an organisation's own telephone system.
    async fn create_sip_connection(&self, name: &str) -> Result<SipConnection, ProviderError>;

    /// The SIP connections this account holds.
    async fn list_sip_connections(&self) -> Result<Vec<SipConnection>, ProviderError>;

    /// Verify and normalise a webhook. **Pure** — no I/O, no clock of its own — so R24 is
    /// testable exhaustively without a network or a running server.
    fn verify_webhook(
        &self,
        headers: &WebhookHeaders,
        body: &[u8],
        now: DateTime<Utc>,
    ) -> Result<ProviderEvent, WebhookError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_sample_rates_and_linearity_are_stated_not_assumed() {
        assert_eq!(MediaCodec::L16.sample_rate(), 16_000);
        assert_eq!(MediaCodec::Pcmu.sample_rate(), 8_000);
        assert_eq!(MediaCodec::Opus.sample_rate(), 16_000);
        assert!(MediaCodec::L16.is_linear());
        // Everything else needs a companding or decode step before it reaches an engine.
        for c in [
            MediaCodec::Pcmu,
            MediaCodec::Pcma,
            MediaCodec::G722,
            MediaCodec::Opus,
        ] {
            assert!(!c.is_linear(), "{c:?}");
        }
    }

    #[test]
    fn codec_names_are_unique_and_stable() {
        let all = [
            MediaCodec::Pcmu,
            MediaCodec::Pcma,
            MediaCodec::G722,
            MediaCodec::Opus,
            MediaCodec::L16,
        ];
        let names: std::collections::HashSet<&str> = all.iter().map(|c| c.as_str()).collect();
        assert_eq!(names.len(), all.len());
    }

    #[test]
    fn a_leg_id_is_opaque_and_cannot_be_confused_with_another_identifier() {
        let leg = LegId::new("v3:abc");
        assert_eq!(leg.as_str(), "v3:abc");
        assert_eq!(leg.to_string(), "v3:abc");
        assert_eq!(leg, LegId::new("v3:abc"));
        assert_ne!(leg, LegId::new("v3:abd"));
    }

    #[test]
    fn provider_errors_map_onto_call_outcomes_conservatively() {
        // Anything we are unsure about is the provider's fault, not the destination's:
        // blaming the destination would poison an org's allow-list decisions.
        assert_eq!(
            ProviderError::DestinationRefused.as_failure_reason(),
            FailureReason::DestinationNotAllowed
        );
        for e in [
            ProviderError::Unauthorized,
            ProviderError::AccountBlocked,
            ProviderError::RateLimited,
            ProviderError::Unavailable {
                detail: "504".into(),
            },
            ProviderError::Malformed {
                detail: "html".into(),
            },
            ProviderError::Unsupported { operation: "video" },
        ] {
            assert_eq!(e.as_failure_reason(), FailureReason::ProviderUnavailable);
        }
    }

    #[test]
    fn only_network_shaped_failures_are_transient() {
        assert!(ProviderError::RateLimited.is_transient());
        assert!(ProviderError::Unavailable {
            detail: String::new()
        }
        .is_transient());
        // Credentials, balance and a refused destination will not fix themselves, and
        // retrying them burns rate limit for nothing.
        assert!(!ProviderError::Unauthorized.is_transient());
        assert!(!ProviderError::AccountBlocked.is_transient());
        assert!(!ProviderError::DestinationRefused.is_transient());
        assert!(!ProviderError::Malformed {
            detail: String::new()
        }
        .is_transient());
    }

    #[test]
    fn webhook_rejection_codes_are_unique() {
        let all = [
            WebhookError::MissingSignature,
            WebhookError::BadSignature,
            WebhookError::StaleTimestamp,
            WebhookError::Malformed {
                detail: String::new(),
            },
        ];
        let codes: std::collections::HashSet<&str> = all.iter().map(|e| e.code()).collect();
        assert_eq!(codes.len(), all.len());
    }

    #[test]
    fn number_status_parse_recognises_the_resubmittable_regulatory_states() {
        // spec 0119 R5/R6: a carrier that reports these words must land on the new
        // resubmittable states, not fall back to `Ordering` and hide the rejection.
        assert_eq!(
            NumberStatus::parse("regulatory_review"),
            NumberStatus::RegulatoryReview
        );
        assert_eq!(
            NumberStatus::parse("regulatory_rejected"),
            NumberStatus::RegulatoryRejected
        );
        assert_eq!(NumberStatus::RegulatoryReview.as_str(), "regulatory_review");
        assert_eq!(
            NumberStatus::RegulatoryRejected.as_str(),
            "regulatory_rejected"
        );
    }

    #[test]
    fn number_status_parse_still_fails_closed_on_an_unknown_word() {
        // Never `Active`, and never one of the two new states either: an unrecognised
        // provider word must not be presented as caller id nor as "fix this rejection".
        assert_eq!(
            NumberStatus::parse("something-new-telnyx-invented"),
            NumberStatus::Ordering
        );
        assert_eq!(NumberStatus::parse(""), NumberStatus::Ordering);
    }

    #[test]
    fn group_status_as_str_round_trips_through_parse_for_every_variant() {
        // `as_str` writes the underscore vocabulary migration 064's CHECK constraint
        // accepts; `parse` must read every one of those words back to the same variant
        // (spec 0119, design D7/D8 group persistence).
        for status in [
            GroupStatus::Unapproved,
            GroupStatus::PendingApproval,
            GroupStatus::Approved,
            GroupStatus::Declined,
            GroupStatus::Expired,
            GroupStatus::NoLongerEligible,
            GroupStatus::Unknown,
        ] {
            assert_eq!(GroupStatus::parse(status.as_str()), status, "{status:?}");
        }
        assert_eq!(GroupStatus::Approved.as_str(), "approved");
        assert_eq!(GroupStatus::PendingApproval.as_str(), "pending_approval");
        assert_eq!(GroupStatus::NoLongerEligible.as_str(), "no_longer_eligible");
    }

    #[test]
    fn requirement_kind_as_str_round_trips_through_parse_for_every_variant() {
        for kind in [
            RequirementKind::Textual,
            RequirementKind::Address,
            RequirementKind::Document,
        ] {
            assert_eq!(RequirementKind::parse(kind.as_str()), kind, "{kind:?}");
        }
        assert_eq!(RequirementKind::Address.as_str(), "address");
        assert_eq!(RequirementKind::Document.as_str(), "document");
    }
}
