//! In-process telephony provider for tests (spec 0111, "PROVIDER MOCKING").
//!
//! Every automated test in the suite runs against this. That is the design: a mock that is
//! only reached by a handful of tests documents nothing, while a mock that *is* the test
//! provider turns "no provider detail leaks out of `telephony::`" from a review comment
//! into a compile error.
//!
//! It is a faithful mock, not a stub. In particular it enforces the constraint the whole
//! architecture rests on — **one media stream per leg** (D2) — so orchestration code that
//! tries to bridge-and-fork fails here rather than in production at 3 a.m. It also verifies
//! webhook signatures with the same *shape* Telnyx uses (`{timestamp}|{body}`, a tolerance
//! window) so the webhook handler's tests exercise real branches; only the primitive
//! differs, HMAC-SHA256 instead of Ed25519, because a test should not need a keypair.
//!
//! No paid call can originate here. There is no network code in this file at all.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, KeyInit, Mac};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::E164;
use super::{
    CallLeg, Cdr, DialRequest, DocumentUpload, FieldValue, GatherConfig, GroupStatus, LegId,
    MediaStreamConfig, NumberKind, NumberOffer, NumberSearch, NumberStatus, OrderRef, OrderStatus,
    PlayRequest, ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventKind,
    ProviderMetadata, ProviderNumberId, PurchaseRequest, PurchasedNumber, RecordingConfig,
    RecordingDownloadUrl, RequirementGroup, RequirementGroupId, RequirementKind, RequirementQuery,
    RequirementSpec, RequirementsStatus, SipConnection, SubOrderId, SubOrderState,
    TelephonyProvider, UploadedDocument, VerificationMethod, VerificationStart, VerificationState,
    WebhookError, WebhookHeaders,
};
use crate::voip::pricing::Rate;
use crate::voip::state::FailureReason;

/// Stable id, persisted like any other provider so a test fixture is distinguishable from
/// real traffic in the same table.
pub const MOCK_ID: &str = "mock";

/// Everything the orchestrator asked the provider to do, in order.
///
/// Ordered rather than counted: "did we start recording *before* the consent gate closed"
/// is the kind of question a privacy test has to be able to ask, and a set of counters
/// cannot answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockCommand {
    Dial(Box<DialRequest>),
    Answer(LegId),
    Hangup(LegId),
    StartMedia(LegId, Box<MediaStreamConfig>),
    StopMedia(LegId),
    Play(LegId, PlayRequest),
    Gather(LegId, GatherConfig),
    /// A prompt that was cut short because the recipient answered.
    StopPlayback(LegId),
    /// Keypad digits the operator sent to the far party.
    SendDtmf(LegId, String),
    StartRecording(LegId, RecordingConfig),
    StopRecording(LegId),
    DeleteRecording(String),
}

#[derive(Debug, Default)]
struct MockState {
    commands: Vec<MockCommand>,
    live_legs: Vec<LegId>,
    streaming_legs: Vec<LegId>,
    recording_legs: Vec<LegId>,
    /// Queued outcomes for the next N dials. Popped from the front, so a test can script
    /// "first call fails, second succeeds" without a callback.
    dial_outcomes: Vec<Result<(), ProviderError>>,
    cdrs: HashMap<String, Cdr>,
    rate_deck: Vec<Rate>,
    rate_deck_error: Option<ProviderError>,
    play_error: Option<ProviderError>,
    deleted_recordings: Vec<String>,
    delete_recording_error: Option<ProviderError>,
    /// Recordings the provider holds, by leg — for a delivery notice that was lost.
    held_recordings: std::collections::HashMap<String, String>,
    find_recording_error: Option<ProviderError>,
    recording_download_error: Option<ProviderError>,
    /// Numbers this fake carrier has sold, keyed by the idempotency key the caller used.
    /// Keyed by OUR key rather than by the number, because that is the property under
    /// test: the same key must buy once (spec 0115 R2).
    sold: HashMap<String, PurchasedNumber>,
    /// Every `purchase_number` call that reached the carrier, repeats and refusals
    /// included — the number of times we asked, not the number of numbers that exist.
    purchase_attempts: usize,
    purchase_error: Option<ProviderError>,
    verifications: HashMap<String, VerificationState>,
    seq: u64,
    /// Requirement groups this fake carrier has created, keyed by [`RequirementGroupId`].
    requirement_groups: HashMap<String, RequirementGroup>,
    /// One-shot failures for the regulatory-requirements methods, keyed by operation name
    /// so a test can fail exactly one call without guessing call order.
    regulatory_fail_next: HashMap<&'static str, ProviderError>,
    /// Scripted sub-order reads, keyed by [`SubOrderId`] — what [`Self::sub_order_status`]
    /// and [`Self::attach_requirement_group`] report until a test overrides it.
    sub_order_states: HashMap<String, SubOrderState>,
    /// What was streamed to `upload_document`, content type and size ONLY — never the
    /// bytes, the same "no PII survives the boundary" rule design D12 states for logging.
    uploaded_documents: Vec<(&'static str, u64)>,
    /// One-shot override for the NEXT `upload_document`'s `av_scan_status`, in Telnyx's
    /// own wire vocabulary (`scanned`/`infected`/`pending_scan`/`not_scanned`) — never a
    /// crate-owned word, so a test scripting "infected" proves the write-time
    /// normalisation (task 6.8), not a mock that already speaks our vocabulary.
    next_scan_status: Option<String>,
}

pub struct MockTelephonyProvider {
    metadata: ProviderMetadata,
    secret: Vec<u8>,
    tolerance: Duration,
    /// Makes this instance's offered numbers distinct from every other instance's.
    ///
    /// `voip_numbers.e164` is UNIQUE across the whole install — deliberately, so inbound
    /// routing is never ambiguous about whose number was called. A mock that offered the
    /// same numbers every time would therefore pass once against a shared test database
    /// and collide for ever after, and collide with tests running beside it. Stable within
    /// one provider, different between providers: the prices stay assertable and the rows
    /// stay insertable.
    number_seed: u32,
    /// The same purpose as `number_seed`, one paragraph up, for
    /// `voip_requirement_groups`'s `(provider, provider_group_id)` UNIQUE index (migration
    /// 064): distinct per instance, stable within one, so two fresh providers' first
    /// created groups never collide in a shared test database.
    group_seed: u32,
    state: Mutex<MockState>,
}

impl Default for MockTelephonyProvider {
    fn default() -> Self {
        Self::new(b"mock-webhook-secret", Duration::minutes(5))
    }
}

impl MockTelephonyProvider {
    /// Make the next purchase fail at the carrier, so a test can prove nothing is charged
    /// for a number that was never bought.
    /// How many times a purchase reached the carrier. A test that says "the carrier was
    /// never touched" needs a count it can read, not an absence it has to infer.
    pub fn purchases(&self) -> usize {
        self.lock().purchase_attempts
    }

    /// How many numbers the carrier currently holds as sold to us (a release removes one).
    pub fn numbers_held(&self) -> usize {
        self.lock().sold.len()
    }

    pub fn fail_next_purchase(&self, error: ProviderError) {
        self.lock().purchase_error = Some(error);
    }

    /// Move a started verification to its outcome, the way a real one would after somebody
    /// answered the phone and typed the code.
    pub fn settle_verification(&self, id: &str, state: VerificationState) {
        self.lock().verifications.insert(id.to_string(), state);
    }

    pub fn new(secret: &[u8], tolerance: Duration) -> Self {
        Self {
            metadata: ProviderMetadata {
                id: MOCK_ID,
                display_name: "Mock",
                region: "test".into(),
                // A mock keeps nothing anywhere, so claiming EU telephony would let an
                // EU-gate test pass for the wrong reason.
                eu_telephony: false,
                // A mock owns no number. A call with no org-owned verified number is then
                // refused rather than placed anonymously, which is the behaviour the
                // tenancy tests want to see.
                default_caller_id: None,
                capabilities: ProviderCapabilities {
                    bidirectional_media: true,
                    // The constraint the architecture depends on, reproduced faithfully.
                    max_streams_per_leg: 1,
                    recording: true,
                    speech_synthesis: true,
                    dtmf_gather: true,
                    inbound: true,
                    rate_deck: true,
                },
            },
            secret: secret.to_vec(),
            tolerance,
            number_seed: (uuid::Uuid::new_v4().as_u128() % 900_000) as u32 + 100_000,
            group_seed: (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as u32,
            state: Mutex::new(MockState::default()),
        }
    }

    /// Build a provider whose telephony leg claims to be in the EU, for gate tests that
    /// need the *tier* to be the thing that refuses.
    pub fn eu() -> Self {
        let mut p = Self::default();
        p.metadata.eu_telephony = true;
        p.metadata.region = "eu-fra".into();
        p
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        // Recovered, not panicked on. `config.rs` allows `VOIP_PROVIDER=mock` in a
        // deployed environment, so this is a production path even though the type is a
        // test double — and poisoning here means some other thread panicked while holding
        // the lock, not that this state is unusable. It is a command log and a few
        // vectors; reading it after someone else's panic is exactly what an operator
        // debugging that panic needs. Turning one thread's failure into every subsequent
        // caller's failure would be the more destructive choice.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- scripting ---------------------------------------------------------

    /// Make the next dial fail. Queued, so several can be lined up in order.
    pub fn fail_next_dial(&self, err: ProviderError) {
        self.lock().dial_outcomes.push(Err(err));
    }

    /// Make every `play` fail, so the branch where the recipient is never told — and
    /// capture is therefore switched off — can be driven from a test.
    pub fn fail_plays(&self, err: ProviderError) {
        self.lock().play_error = Some(err);
    }

    pub fn set_cdr(&self, leg: &LegId, cdr: Cdr) {
        self.lock().cdrs.insert(leg.as_str().to_string(), cdr);
    }

    pub fn set_rate_deck(&self, rates: Vec<Rate>) {
        self.lock().rate_deck = rates;
    }

    pub fn fail_rate_deck(&self, err: ProviderError) {
        self.lock().rate_deck_error = Some(err);
    }

    // ---- regulatory requirements scripting (spec 0119) ---------------------

    /// Fail the NEXT call to the named regulatory operation, one shot. `op` is the trait
    /// method's own name (`"list_requirements"`, `"create_requirement_group"`,
    /// `"get_requirement_group"`, `"submit_requirement_values"`, `"upload_document"`,
    /// `"sub_order_status"`, `"attach_requirement_group"`) — keyed by name rather than by
    /// call count, so a test fails exactly the call it names instead of guessing position
    /// in a sequence it does not otherwise control.
    pub fn fail_next(&self, op: &'static str, err: ProviderError) {
        self.lock().regulatory_fail_next.insert(op, err);
    }

    /// Move an already-created group straight to a given [`GroupStatus`], so group-reuse
    /// tests (design D7/D8) can start from "already approved" without walking the whole
    /// submit → review pipeline first.
    pub fn set_group_status(&self, id: &RequirementGroupId, status: GroupStatus) {
        if let Some(g) = self.lock().requirement_groups.get_mut(&id.0) {
            g.status = status;
        }
    }

    /// Script what [`TelephonyProvider::sub_order_status`] and
    /// [`TelephonyProvider::attach_requirement_group`] report for this sub-order, the way
    /// the reconcile sweep would read a real provider's answer.
    pub fn set_sub_order_state(&self, id: &SubOrderId, state: SubOrderState) {
        self.lock()
            .sub_order_states
            .insert(id.as_str().to_string(), state);
    }

    /// What has been streamed through `upload_document` so far — content type and byte
    /// count only. Proves the mock never inspected the bytes themselves.
    pub fn uploaded_documents(&self) -> Vec<(&'static str, u64)> {
        self.lock().uploaded_documents.clone()
    }

    /// Script the NEXT `upload_document`'s `av_scan_status` in Telnyx's own vocabulary
    /// (`scanned`/`infected`/`pending_scan`/`not_scanned`) — one shot, then the mock
    /// reverts to its default `scanned`. Lets a test prove the route's write-time
    /// normalisation (task 6.8) never turns `infected` into a success.
    pub fn set_next_document_scan_status(&self, status: &str) {
        self.lock().next_scan_status = Some(status.to_string());
    }

    // ---- inspection --------------------------------------------------------

    /// Everything asked of the provider, in order.
    pub fn commands(&self) -> Vec<MockCommand> {
        self.lock().commands.clone()
    }

    pub fn is_live(&self, leg: &LegId) -> bool {
        self.lock().live_legs.contains(leg)
    }

    /// Whether a recording has been permanently deleted at the provider.
    pub fn recording_deleted(&self, recording_id: &str) -> bool {
        self.lock()
            .deleted_recordings
            .iter()
            .any(|r| r == recording_id)
    }

    /// Make the next delete fail, so erasure's abort-and-stay-retryable path is testable.
    pub fn fail_recording_deletes(&self, err: ProviderError) {
        self.lock().delete_recording_error = Some(err);
    }

    /// Give the provider a file for `leg` that it never announced.
    pub fn hold_recording(&self, leg: &str, recording_id: &str) {
        self.lock()
            .held_recordings
            .insert(leg.to_string(), recording_id.to_string());
    }

    /// Make every recording lookup fail.
    pub fn fail_recording_lookups(&self, err: ProviderError) {
        self.lock().find_recording_error = Some(err);
    }

    /// Let recording lookups answer again.
    pub fn recover_recording_lookups(&self) {
        self.lock().find_recording_error = None;
    }

    /// Make the next `recording_download_url` call fail, so the route's error handling is
    /// testable without a live Telnyx account (spec 0111 R21, fixed 1.58.5).
    pub fn fail_recording_downloads(&self, err: ProviderError) {
        self.lock().recording_download_error = Some(err);
    }

    pub fn is_streaming(&self, leg: &LegId) -> bool {
        self.lock().streaming_legs.contains(leg)
    }

    pub fn is_recording(&self, leg: &LegId) -> bool {
        self.lock().recording_legs.contains(leg)
    }

    // ---- webhook construction ---------------------------------------------

    /// Serialise an event the way this provider's webhooks look on the wire.
    pub fn body_for(&self, event: &MockWebhookBody) -> Vec<u8> {
        serde_json::to_vec(event).expect("mock webhook body serialises")
    }

    /// Sign a body the way the provider would, so a test can build a *valid* webhook and
    /// the invalid cases are then real deviations from it rather than made-up strings.
    pub fn sign(&self, body: &[u8], at: DateTime<Utc>) -> WebhookHeaders {
        let ts = at.timestamp().to_string();
        WebhookHeaders {
            signature: Some(self.signature_for(&ts, body)),
            timestamp: Some(ts),
        }
    }

    fn signature_for(&self, timestamp: &str, body: &[u8]) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(timestamp.as_bytes());
        mac.update(b"|");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }
}

/// The wire shape of a mock webhook. Mirrors the *structure* of a real one — an id for
/// idempotency, a leg, our echoed correlation id, a timestamp and a type — without
/// borrowing any provider's field names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MockWebhookBody {
    pub event_id: String,
    pub leg_id: String,
    #[serde(default)]
    pub client_state: Option<String>,
    pub occurred_at: DateTime<Utc>,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub cause: Option<String>,
    #[serde(default)]
    pub digit: Option<char>,
    #[serde(default)]
    pub recording_url: Option<String>,
    #[serde(default)]
    pub recording_id: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    /// Who is calling and which of our numbers they rang (spec 0116). Present only on an
    /// `incoming` event; a dial we started has neither.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

impl MockWebhookBody {
    /// A minimal well-formed event.
    pub fn new(event_id: &str, leg: &LegId, event_type: &str, at: DateTime<Utc>) -> Self {
        Self {
            event_id: event_id.into(),
            leg_id: leg.as_str().into(),
            client_state: None,
            occurred_at: at,
            event_type: event_type.into(),
            from: None,
            to: None,
            cause: None,
            digit: None,
            recording_url: None,
            recording_id: None,
            duration_secs: None,
        }
    }

    pub fn with_client_state(mut self, s: &str) -> Self {
        self.client_state = Some(s.into());
        self
    }

    pub fn with_cause(mut self, c: &str) -> Self {
        self.cause = Some(c.into());
        self
    }

    pub fn with_digit(mut self, d: char) -> Self {
        self.digit = Some(d);
        self
    }
}

/// The fixed set of fields this fake regulator wants, shaped like a real requirement list
/// (one textual field, one address, one document) so code written against it exercises all
/// three [`RequirementKind`] branches without needing a live Telnyx account.
fn fixture_requirements() -> Vec<RequirementSpec> {
    vec![
        RequirementSpec {
            id: "business_name".into(),
            name: "Business name".into(),
            description: Some("Legal name of the registered business.".into()),
            example: Some("Acme SRL".into()),
            kind: RequirementKind::Textual,
        },
        RequirementSpec {
            id: "registered_address".into(),
            name: "Registered address".into(),
            description: Some("Address on file with the local regulator.".into()),
            example: None,
            kind: RequirementKind::Address,
        },
        RequirementSpec {
            id: "proof_of_address".into(),
            name: "Proof of address".into(),
            description: Some("A utility bill or bank statement no older than 3 months.".into()),
            example: None,
            kind: RequirementKind::Document,
        },
    ]
}

/// Map a mock cause string onto a domain reason. Deliberately the same shape as the real
/// adapter's mapping, including the "anything unrecognised is `Unmapped`, not
/// `ProviderUnavailable`" rule — an unmapped cause is work to do, and bucketing it into a
/// reason that already means something hides it.
fn cause_to_reason(cause: Option<&str>) -> FailureReason {
    match cause {
        None => FailureReason::Unmapped,
        Some("busy") => FailureReason::Busy,
        Some("rejected") => FailureReason::Rejected,
        Some("no_answer") => FailureReason::NoAnswer,
        Some("unallocated") => FailureReason::Unallocated,
        Some("normal") => FailureReason::Unmapped,
        Some(_) => FailureReason::Unmapped,
    }
}

#[async_trait]
impl TelephonyProvider for MockTelephonyProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    async fn dial(&self, req: DialRequest) -> Result<CallLeg, ProviderError> {
        let mut st = self.lock();
        st.commands.push(MockCommand::Dial(Box::new(req)));
        if !st.dial_outcomes.is_empty() {
            let outcome = st.dial_outcomes.remove(0);
            outcome?;
        }
        st.seq += 1;
        let leg = LegId::new(format!("mock-leg-{}", st.seq));
        st.live_legs.push(leg.clone());
        Ok(CallLeg {
            id: leg,
            session_id: Some(format!("mock-session-{}", st.seq)),
            created_at: Utc::now(),
        })
    }

    async fn answer(&self, leg: &LegId) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands.push(MockCommand::Answer(leg.clone()));
        if !st.live_legs.contains(leg) {
            st.live_legs.push(leg.clone());
        }
        Ok(())
    }

    async fn hangup(&self, leg: &LegId) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands.push(MockCommand::Hangup(leg.clone()));
        // Idempotent by contract: hanging up a leg the far party already dropped is not
        // an error, because teardown always races the far side.
        st.live_legs.retain(|l| l != leg);
        st.streaming_legs.retain(|l| l != leg);
        st.recording_legs.retain(|l| l != leg);
        Ok(())
    }

    async fn start_media_stream(
        &self,
        leg: &LegId,
        cfg: MediaStreamConfig,
    ) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands
            .push(MockCommand::StartMedia(leg.clone(), Box::new(cfg)));
        // D2, enforced: one stream per leg. Code that tries to fork a second stream — the
        // bridge-and-fork design this architecture rejected — fails here.
        let already = st.streaming_legs.iter().filter(|l| *l == leg).count();
        if already >= self.metadata.capabilities.max_streams_per_leg as usize {
            return Err(ProviderError::Unsupported {
                operation: "open a second media stream on one leg",
            });
        }
        st.streaming_legs.push(leg.clone());
        Ok(())
    }

    async fn stop_media_stream(&self, leg: &LegId) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands.push(MockCommand::StopMedia(leg.clone()));
        st.streaming_legs.retain(|l| l != leg);
        Ok(())
    }

    async fn play(&self, leg: &LegId, req: PlayRequest) -> Result<(), ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.play_error.clone() {
            return Err(err);
        }
        st.commands.push(MockCommand::Play(leg.clone(), req));
        Ok(())
    }

    async fn gather(&self, leg: &LegId, cfg: GatherConfig) -> Result<(), ProviderError> {
        self.lock()
            .commands
            .push(MockCommand::Gather(leg.clone(), cfg));
        Ok(())
    }

    async fn send_dtmf(&self, leg: &LegId, digits: &str) -> Result<(), ProviderError> {
        self.lock()
            .commands
            .push(MockCommand::SendDtmf(leg.clone(), digits.to_string()));
        Ok(())
    }

    async fn stop_playback(&self, leg: &LegId) -> Result<(), ProviderError> {
        self.lock()
            .commands
            .push(MockCommand::StopPlayback(leg.clone()));
        Ok(())
    }

    async fn start_recording(
        &self,
        leg: &LegId,
        cfg: RecordingConfig,
    ) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands
            .push(MockCommand::StartRecording(leg.clone(), cfg));
        st.recording_legs.push(leg.clone());
        Ok(())
    }

    async fn delete_recording(&self, recording_id: &str) -> Result<(), ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.delete_recording_error.clone() {
            return Err(err);
        }
        st.commands
            .push(MockCommand::DeleteRecording(recording_id.to_string()));
        st.deleted_recordings.push(recording_id.to_string());
        Ok(())
    }

    async fn stop_recording(&self, leg: &LegId) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.commands.push(MockCommand::StopRecording(leg.clone()));
        st.recording_legs.retain(|l| l != leg);
        Ok(())
    }

    async fn find_recording(&self, leg: &LegId) -> Result<Option<String>, ProviderError> {
        let st = self.lock();
        if let Some(err) = st.find_recording_error.clone() {
            return Err(err);
        }
        Ok(st.held_recordings.get(leg.as_str()).cloned())
    }

    async fn recording_download_url(
        &self,
        recording_id: &str,
    ) -> Result<Option<RecordingDownloadUrl>, ProviderError> {
        let st = self.lock();
        if let Some(err) = st.recording_download_error.clone() {
            return Err(err);
        }
        // A deleted recording (retention already purged it — see `delete_recording`
        // above) has nothing to hand out, the same "not there" outcome a real 404 gives.
        if st.deleted_recordings.iter().any(|r| r == recording_id) {
            return Ok(None);
        }
        Ok(Some(RecordingDownloadUrl {
            url: format!("https://mock-telnyx.test/recordings/{recording_id}.mp3"),
            expires_at: Utc::now() + Duration::minutes(10),
        }))
    }

    async fn fetch_cdr(&self, leg: &LegId) -> Result<Option<Cdr>, ProviderError> {
        Ok(self.lock().cdrs.get(leg.as_str()).cloned())
    }

    async fn fetch_rate_deck(&self) -> Result<Vec<Rate>, ProviderError> {
        let st = self.lock();
        if let Some(e) = &st.rate_deck_error {
            return Err(e.clone());
        }
        Ok(st.rate_deck.clone())
    }

    // ---- number management (spec 0115) ------------------------------------

    async fn search_numbers(&self, q: NumberSearch) -> Result<Vec<NumberOffer>, ProviderError> {
        // Deterministic, derived from the query: a test asserting on prices must not have
        // to know a fixture by heart, and a random offer would make one flaky.
        let country = q.country.to_ascii_uppercase();
        let area = q.area_code.clone().unwrap_or_else(|| "02".into());
        let kind = q.kind.unwrap_or(NumberKind::Local);
        let count = q.limit.clamp(1, 10) as usize;
        Ok((0..count)
            .map(|i| NumberOffer {
                e164: format!("+39{area}{}{:02}", self.number_seed, i),
                country: country.clone(),
                kind,
                monthly_cost: Decimal::new(135, 2),
                setup_cost: Decimal::new(100, 2),
                currency: "USD".into(),
                // One offer in the set needs paperwork, so the state that blocks a number
                // is exercised rather than only described.
                regulatory_requirement: (i == 1)
                    .then(|| "A local address in this country is required.".to_string()),
                features: vec!["voice".into(), "emergency".into()],
            })
            .collect())
    }

    async fn purchase_number(
        &self,
        req: PurchaseRequest,
    ) -> Result<PurchasedNumber, ProviderError> {
        let mut st = self.lock();
        st.purchase_attempts += 1;
        if let Some(e) = st.purchase_error.take() {
            return Err(e);
        }
        // The same key buys the same number once. A real carrier honours its own
        // idempotency header; this one honours ours, which is what the caller relies on.
        if let Some(existing) = st.sold.get(&req.idempotency_key) {
            return Ok(existing.clone());
        }
        st.seq += 1;
        // The same "offer index 1 needs paperwork" rule `search_numbers` scripts, read
        // back off the e164 it generated (`…{seed}{i:02}`), so a caller that bought the
        // regulated offer sees exactly the regulated purchase it searched for.
        let is_regulated = req.e164.ends_with("01");
        let bought = PurchasedNumber {
            provider_number_id: ProviderNumberId(format!("mock-num-{}", st.seq)),
            e164: req.e164.clone(),
            status: if is_regulated {
                NumberStatus::PendingRegulatory
            } else {
                NumberStatus::Active
            },
            monthly_cost: Decimal::new(135, 2),
            setup_cost: Decimal::new(100, 2),
            currency: "USD".into(),
            regulatory_requirement: is_regulated
                .then(|| "A local address in this country is required.".to_string()),
            // Every real Telnyx purchase creates an order and a sub-order, regardless of
            // regulatory status — the mock stays faithful to that rather than only
            // scripting the regulated case.
            order: Some(OrderRef {
                order_id: format!("mock-order-{}", st.seq),
                sub_order_id: SubOrderId(format!("mock-suborder-{}", st.seq)),
            }),
        };
        st.sold.insert(req.idempotency_key, bought.clone());
        Ok(bought)
    }

    async fn release_number(
        &self,
        id: &ProviderNumberId,
        _e164: &str,
    ) -> Result<(), ProviderError> {
        let mut st = self.lock();
        st.sold
            .retain(|_, n| n.provider_number_id.as_str() != id.as_str());
        Ok(())
    }

    async fn number_status(&self, id: &ProviderNumberId) -> Result<NumberStatus, ProviderError> {
        let st = self.lock();
        Ok(st
            .sold
            .values()
            .find(|n| n.provider_number_id.as_str() == id.as_str())
            .map(|n| n.status)
            // A number this carrier has no record of is released, not active. The
            // reconcile sweep must be able to notice a number that went away.
            .unwrap_or(NumberStatus::Released))
    }

    async fn start_caller_id_verification(
        &self,
        e164: &E164,
    ) -> Result<VerificationStart, ProviderError> {
        let mut st = self.lock();
        st.seq += 1;
        let id = format!("mock-verify-{}", st.seq);
        // Starts pending, always. A mock that verified instantly would let a test pass
        // without the state that matters ever existing.
        st.verifications
            .insert(id.clone(), VerificationState::Pending);
        let _ = e164;
        Ok(VerificationStart {
            id,
            method: VerificationMethod::Call,
            code: Some("123456".into()),
        })
    }

    async fn check_caller_id_verification(
        &self,
        id: &str,
    ) -> Result<VerificationState, ProviderError> {
        Ok(self
            .lock()
            .verifications
            .get(id)
            .copied()
            .unwrap_or(VerificationState::Pending))
    }

    // ---- regulatory requirements (spec 0119) -------------------------------
    //
    // A faithful fake carrier, not a stub: every automated test in the suite that touches
    // this feature runs against exactly this behaviour (same rationale as the file's own
    // header comment for the rest of the provider surface).

    async fn list_requirements(
        &self,
        query: &RequirementQuery,
    ) -> Result<Vec<RequirementSpec>, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("list_requirements") {
            return Err(err);
        }
        // The fixture is the same shape for every combination — a mock does not need a
        // per-country catalogue to prove the dashboard renders what the provider sends.
        let _ = query;
        Ok(fixture_requirements())
    }

    async fn create_requirement_group(
        &self,
        query: &RequirementQuery,
        customer_ref: &str,
    ) -> Result<RequirementGroup, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("create_requirement_group") {
            return Err(err);
        }
        let _ = (query, customer_ref);
        st.seq += 1;
        let group = RequirementGroup {
            id: RequirementGroupId(format!("mock-group-{}-{}", self.group_seed, st.seq)),
            status: GroupStatus::Unapproved,
            requirements: fixture_requirements()
                .into_iter()
                .map(|r| (r, None))
                .collect(),
        };
        st.requirement_groups
            .insert(group.id.0.clone(), group.clone());
        Ok(group)
    }

    async fn get_requirement_group(
        &self,
        id: &RequirementGroupId,
    ) -> Result<Option<RequirementGroup>, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("get_requirement_group") {
            return Err(err);
        }
        Ok(st.requirement_groups.get(&id.0).cloned())
    }

    async fn submit_requirement_values(
        &self,
        id: &RequirementGroupId,
        values: &[(String, FieldValue)],
    ) -> Result<RequirementGroup, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("submit_requirement_values") {
            return Err(err);
        }
        let group =
            st.requirement_groups
                .get_mut(&id.0)
                .ok_or_else(|| ProviderError::Malformed {
                    detail: format!("unknown requirement group {}", id.0),
                })?;
        for (req_id, value) in values {
            if let Some(slot) = group
                .requirements
                .iter_mut()
                .find(|(spec, _)| &spec.id == req_id)
            {
                slot.1 = Some(value.clone());
            }
        }
        // A fully-valued group moves on to the provider's own review, the way a real
        // submission would — a test asserting on the returned status therefore proves the
        // values actually landed rather than the group merely echoing back.
        if group.requirements.iter().all(|(_, v)| v.is_some()) {
            group.status = GroupStatus::PendingApproval;
        }
        Ok(group.clone())
    }

    async fn upload_document(
        &self,
        upload: DocumentUpload,
    ) -> Result<UploadedDocument, ProviderError> {
        // Checked and released BEFORE the stream is awaited: holding a `std::sync::Mutex`
        // guard across an `.await` would make this future `!Send`, which `async_trait`
        // cannot box.
        let scripted = {
            let mut st = self.lock();
            st.regulatory_fail_next.remove("upload_document")
        };
        if let Some(err) = scripted {
            return Err(err);
        }

        use futures::StreamExt;
        let content_type = upload.content_type;
        let mut body = upload.body;
        let mut size: u64 = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| ProviderError::Malformed {
                detail: e.to_string(),
            })?;
            // The whole point of the boundary this proves: count bytes, never read them.
            size += chunk.len() as u64;
        }

        let mut st = self.lock();
        st.seq += 1;
        st.uploaded_documents.push((content_type, size));
        // Real Telnyx vocabulary (verified PR4 against the published OpenAPI spec):
        // `scanned`/`infected`/`pending_scan`/`not_scanned` — never a crate-owned word.
        // `scanned` (success) is the default so most tests never need to script it.
        let av_scan_status = st
            .next_scan_status
            .take()
            .unwrap_or_else(|| "scanned".into());
        Ok(UploadedDocument {
            id: format!("mock-doc-{}", st.seq),
            av_scan_status,
        })
    }

    async fn sub_order_status(
        &self,
        id: &SubOrderId,
    ) -> Result<Option<SubOrderState>, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("sub_order_status") {
            return Err(err);
        }
        Ok(st.sub_order_states.get(id.as_str()).cloned())
    }

    async fn attach_requirement_group(
        &self,
        sub_order: &SubOrderId,
        group: &RequirementGroupId,
    ) -> Result<SubOrderState, ProviderError> {
        let mut st = self.lock();
        if let Some(err) = st.regulatory_fail_next.remove("attach_requirement_group") {
            return Err(err);
        }
        let mut state = st
            .sub_order_states
            .get(sub_order.as_str())
            .cloned()
            .unwrap_or(SubOrderState {
                order: OrderStatus::Pending,
                requirements: RequirementsStatus::InfoPending,
                group: None,
            });
        state.group = Some(group.clone());
        // Attaching a group is what starts the provider's own review — mirrored here so a
        // caller can observe the effect of attaching without a second scripted call.
        state.requirements = RequirementsStatus::UnderReview;
        st.sub_order_states
            .insert(sub_order.as_str().to_string(), state.clone());
        Ok(state)
    }

    // ---- SIP / PBX (spec 0118) ---------------------------------------------

    async fn create_sip_connection(&self, _name: &str) -> Result<SipConnection, ProviderError> {
        Err(ProviderError::Unsupported {
            operation: "create a SIP connection — a mock has no carrier to hold one",
        })
    }

    async fn list_sip_connections(&self) -> Result<Vec<SipConnection>, ProviderError> {
        Err(ProviderError::Unsupported {
            operation: "list SIP connections",
        })
    }

    fn verify_webhook(
        &self,
        headers: &WebhookHeaders,
        body: &[u8],
        now: DateTime<Utc>,
    ) -> Result<ProviderEvent, WebhookError> {
        let (Some(sig), Some(ts)) = (headers.signature.as_deref(), headers.timestamp.as_deref())
        else {
            return Err(WebhookError::MissingSignature);
        };

        // Timestamp first: a replay of a genuinely-signed old body has a VALID signature,
        // so checking the signature alone would accept it.
        let secs: i64 = ts.parse().map_err(|_| WebhookError::BadSignature)?;
        let sent = DateTime::from_timestamp(secs, 0).ok_or(WebhookError::BadSignature)?;
        if (now - sent).abs() > self.tolerance {
            return Err(WebhookError::StaleTimestamp);
        }

        // Constant-time: a timing oracle on a signature comparison is a real forgery path,
        // and `==` on a String is not constant time.
        let expected = self.signature_for(ts, body);
        if expected.as_bytes().ct_eq(sig.as_bytes()).unwrap_u8() != 1 {
            return Err(WebhookError::BadSignature);
        }

        let parsed: MockWebhookBody =
            serde_json::from_slice(body).map_err(|e| WebhookError::Malformed {
                detail: e.to_string(),
            })?;

        let kind = match parsed.event_type.as_str() {
            // An incoming call carries the two numbers; our own dial starting does not.
            // Distinguished by the fields rather than by a second event name, so a body
            // that forgot them cannot be read as somebody ringing us.
            "incoming" => ProviderEventKind::Incoming {
                from: parsed.from.clone().unwrap_or_default(),
                to: parsed.to.clone().unwrap_or_default(),
            },
            "initiated" => ProviderEventKind::Initiated,
            "ringing" => ProviderEventKind::Ringing,
            "answered" => ProviderEventKind::Answered,
            "hangup" => ProviderEventKind::Hangup {
                cause: cause_to_reason(parsed.cause.as_deref()),
            },
            "media_started" => ProviderEventKind::MediaStarted,
            "media_stopped" => ProviderEventKind::MediaStopped,
            "recording_started" => ProviderEventKind::RecordingStarted,
            "recording_failed" => ProviderEventKind::RecordingFailed,
            "recording_saved" => ProviderEventKind::RecordingSaved {
                url: parsed.recording_url.clone().unwrap_or_default(),
                recording_id: parsed.recording_id.clone().filter(|id| !id.is_empty()),
                duration_secs: parsed.duration_secs.unwrap_or_default(),
            },
            "gather_timed_out" => ProviderEventKind::GatherTimedOut,
            "dtmf" => match parsed.digit {
                Some(d) => ProviderEventKind::Dtmf { digit: d },
                None => {
                    return Err(WebhookError::Malformed {
                        detail: "dtmf event without a digit".into(),
                    })
                }
            },
            other => ProviderEventKind::Unhandled {
                raw_type: other.to_string(),
            },
        };

        Ok(ProviderEvent {
            provider: MOCK_ID,
            detail: Default::default(),
            event_id: parsed.event_id,
            leg_id: LegId::new(parsed.leg_id),
            client_state: parsed.client_state,
            occurred_at: parsed.occurred_at,
            kind,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telephony::{AddressValue, MediaCodec, MediaTrack, RequirementAction, E164};
    use bytes::Bytes;

    fn n(raw: &str) -> E164 {
        E164::parse(raw).expect("test number")
    }

    fn dial_req() -> DialRequest {
        DialRequest {
            to: n("+8613800138000"),
            from: n("+390212345678"),
            client_state: "call-1".into(),
            timeout_secs: 30,
            region: "eu-fra".into(),
        }
    }

    fn stream_cfg() -> MediaStreamConfig {
        MediaStreamConfig {
            url: "wss://media.example/voip/media/tok".into(),
            codec: MediaCodec::L16,
            track: MediaTrack::Inbound,
            bidirectional: true,
        }
    }

    // ---- call control ---------------------------------------------------------

    #[tokio::test]
    async fn dialing_creates_a_live_leg_and_records_the_request() {
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap();
        assert!(p.is_live(&leg.id));
        assert!(
            matches!(p.commands().as_slice(), [MockCommand::Dial(r)] if r.to == n("+8613800138000"))
        );
    }

    #[tokio::test]
    async fn a_scripted_dial_failure_creates_no_leg() {
        let p = MockTelephonyProvider::default();
        p.fail_next_dial(ProviderError::AccountBlocked);
        assert_eq!(
            p.dial(dial_req()).await.unwrap_err(),
            ProviderError::AccountBlocked
        );
        // …and the next dial succeeds, so "first fails, second works" is expressible.
        assert!(p.dial(dial_req()).await.is_ok());
    }

    #[tokio::test]
    async fn hanging_up_twice_is_not_an_error() {
        // Teardown always races the far party dropping the call. Surfacing that race as an
        // error would make every clean hangup look like a fault in the logs.
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap().id;
        assert!(p.hangup(&leg).await.is_ok());
        assert!(p.hangup(&leg).await.is_ok());
        assert!(!p.is_live(&leg));
    }

    // ---- the constraint the architecture rests on (D2) -------------------------

    #[tokio::test]
    async fn a_leg_accepts_exactly_one_media_stream() {
        // This is the provider limit that rules out bridge-and-fork. Reproducing it here
        // means an orchestrator that forgets fails in the test suite, not in production.
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap().id;
        assert!(p.start_media_stream(&leg, stream_cfg()).await.is_ok());
        assert!(p.is_streaming(&leg));
        assert_eq!(
            p.start_media_stream(&leg, stream_cfg()).await.unwrap_err(),
            ProviderError::Unsupported {
                operation: "open a second media stream on one leg"
            }
        );
        // Stopping frees the budget, so a reconnect is fine.
        p.stop_media_stream(&leg).await.unwrap();
        assert!(!p.is_streaming(&leg));
        assert!(p.start_media_stream(&leg, stream_cfg()).await.is_ok());
    }

    #[tokio::test]
    async fn two_legs_each_get_their_own_stream() {
        // Which is exactly how a translated call is built: two legs, two streams, never
        // bridged.
        let p = MockTelephonyProvider::default();
        let a = p.dial(dial_req()).await.unwrap().id;
        let b = p.dial(dial_req()).await.unwrap().id;
        assert_ne!(a, b);
        assert!(p.start_media_stream(&a, stream_cfg()).await.is_ok());
        assert!(p.start_media_stream(&b, stream_cfg()).await.is_ok());
    }

    #[tokio::test]
    async fn hanging_up_releases_media_and_recording() {
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap().id;
        p.start_media_stream(&leg, stream_cfg()).await.unwrap();
        p.start_recording(
            &leg,
            RecordingConfig {
                dual_channel: true,
                beep: true,
            },
        )
        .await
        .unwrap();
        assert!(p.is_recording(&leg));
        p.hangup(&leg).await.unwrap();
        assert!(!p.is_streaming(&leg));
        assert!(!p.is_recording(&leg));
    }

    #[tokio::test]
    async fn the_command_log_preserves_order_so_privacy_tests_can_read_it() {
        // "Was the announcement played before recording started?" is only answerable from
        // an ordered log.
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap().id;
        p.play(
            &leg,
            PlayRequest::Audio {
                payload_b64: "AAA".into(),
            },
        )
        .await
        .unwrap();
        p.gather(
            &leg,
            GatherConfig {
                valid_digits: "1".into(),
                max_digits: 1,
                timeout_secs: 10,
            },
        )
        .await
        .unwrap();
        p.start_recording(
            &leg,
            RecordingConfig {
                dual_channel: false,
                beep: true,
            },
        )
        .await
        .unwrap();

        let cmds = p.commands();
        let play_at = cmds.iter().position(|c| matches!(c, MockCommand::Play(..)));
        let rec_at = cmds
            .iter()
            .position(|c| matches!(c, MockCommand::StartRecording(..)));
        assert!(play_at < rec_at, "announcement must precede recording");
    }

    // ---- webhook verification (R24) -------------------------------------------

    fn signed(
        p: &MockTelephonyProvider,
        body: &MockWebhookBody,
        at: DateTime<Utc>,
    ) -> (WebhookHeaders, Vec<u8>) {
        let raw = p.body_for(body);
        (p.sign(&raw, at), raw)
    }

    #[test]
    fn a_correctly_signed_webhook_is_accepted_and_normalised() {
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let body = MockWebhookBody::new("evt-1", &LegId::new("leg-1"), "answered", now)
            .with_client_state("call-42");
        let (h, raw) = signed(&p, &body, now);

        let ev = p.verify_webhook(&h, &raw, now).unwrap();
        assert_eq!(ev.provider, MOCK_ID);
        assert_eq!(ev.event_id, "evt-1");
        assert_eq!(ev.leg_id, LegId::new("leg-1"));
        assert_eq!(ev.client_state.as_deref(), Some("call-42"));
        assert_eq!(ev.kind, ProviderEventKind::Answered);
    }

    #[test]
    fn an_unsigned_webhook_is_refused() {
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let raw = p.body_for(&MockWebhookBody::new("e", &LegId::new("l"), "ringing", now));
        assert_eq!(
            p.verify_webhook(&WebhookHeaders::default(), &raw, now)
                .unwrap_err(),
            WebhookError::MissingSignature
        );
        // A timestamp without a signature is still unsigned.
        let half = WebhookHeaders {
            signature: None,
            timestamp: Some(now.timestamp().to_string()),
        };
        assert_eq!(
            p.verify_webhook(&half, &raw, now).unwrap_err(),
            WebhookError::MissingSignature
        );
    }

    #[test]
    fn a_tampered_body_invalidates_the_signature() {
        // The attack this stops: a valid webhook replayed with the leg id swapped, to
        // drive somebody else's call.
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let body = MockWebhookBody::new("evt-1", &LegId::new("leg-1"), "answered", now);
        let (h, raw) = signed(&p, &body, now);

        let mut tampered: MockWebhookBody = serde_json::from_slice(&raw).unwrap();
        tampered.leg_id = "leg-victim".into();
        let tampered_raw = p.body_for(&tampered);

        assert_eq!(
            p.verify_webhook(&h, &tampered_raw, now).unwrap_err(),
            WebhookError::BadSignature
        );
    }

    #[test]
    fn a_signature_from_a_different_key_is_refused() {
        let mine = MockTelephonyProvider::default();
        let theirs = MockTelephonyProvider::new(b"someone-elses-secret", Duration::minutes(5));
        let now = Utc::now();
        let body = MockWebhookBody::new("evt-1", &LegId::new("leg-1"), "answered", now);
        let (their_headers, raw) = signed(&theirs, &body, now);
        assert_eq!(
            mine.verify_webhook(&their_headers, &raw, now).unwrap_err(),
            WebhookError::BadSignature
        );
    }

    #[test]
    fn a_replayed_webhook_is_refused_even_though_its_signature_is_genuine() {
        // The whole point of the timestamp: this body IS correctly signed. Only its age
        // gives it away, which is why the timestamp is checked before the signature.
        let p = MockTelephonyProvider::default();
        let then = Utc::now() - Duration::minutes(30);
        let body = MockWebhookBody::new("evt-1", &LegId::new("leg-1"), "answered", then);
        let (h, raw) = signed(&p, &body, then);

        assert_eq!(
            p.verify_webhook(&h, &raw, Utc::now()).unwrap_err(),
            WebhookError::StaleTimestamp
        );
        // At the time it was sent it was fine.
        assert!(p.verify_webhook(&h, &raw, then).is_ok());
    }

    #[test]
    fn a_webhook_from_the_future_is_refused_too() {
        // A clock skew large enough to matter is indistinguishable from an attack, and
        // accepting it would widen the replay window in the one direction nobody checks.
        let p = MockTelephonyProvider::default();
        let future = Utc::now() + Duration::minutes(30);
        let body = MockWebhookBody::new("evt-1", &LegId::new("leg-1"), "answered", future);
        let (h, raw) = signed(&p, &body, future);
        assert_eq!(
            p.verify_webhook(&h, &raw, Utc::now()).unwrap_err(),
            WebhookError::StaleTimestamp
        );
    }

    #[test]
    fn a_body_that_is_not_the_expected_shape_is_malformed_not_accepted() {
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let raw = b"{\"nope\":true}".to_vec();
        let h = p.sign(&raw, now);
        assert!(matches!(
            p.verify_webhook(&h, &raw, now).unwrap_err(),
            WebhookError::Malformed { .. }
        ));
    }

    #[test]
    fn hangup_causes_map_onto_domain_reasons_and_unknown_ones_stay_visible() {
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        for (cause, expected) in [
            ("busy", FailureReason::Busy),
            ("rejected", FailureReason::Rejected),
            ("no_answer", FailureReason::NoAnswer),
            ("unallocated", FailureReason::Unallocated),
            // An unrecognised carrier cause must NOT be laundered into
            // `ProviderUnavailable`: that reason already means something, and hiding an
            // unmapped cause inside it makes the gap invisible in analytics.
            ("something-new-from-the-carrier", FailureReason::Unmapped),
        ] {
            let body = MockWebhookBody::new("e", &LegId::new("l"), "hangup", now).with_cause(cause);
            let (h, raw) = signed(&p, &body, now);
            assert_eq!(
                p.verify_webhook(&h, &raw, now).unwrap().kind,
                ProviderEventKind::Hangup { cause: expected },
                "cause {cause}"
            );
        }
    }

    #[test]
    fn an_unmodelled_event_type_is_recorded_rather_than_dropped() {
        // Recorded so the redelivery is still absorbed by the idempotency ledger, and so a
        // renamed provider event shows up as data instead of as silence.
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let body = MockWebhookBody::new("e", &LegId::new("l"), "call.machine.detected", now);
        let (h, raw) = signed(&p, &body, now);
        assert_eq!(
            p.verify_webhook(&h, &raw, now).unwrap().kind,
            ProviderEventKind::Unhandled {
                raw_type: "call.machine.detected".into()
            }
        );
    }

    #[test]
    fn a_dtmf_event_without_a_digit_is_malformed() {
        let p = MockTelephonyProvider::default();
        let now = Utc::now();
        let body = MockWebhookBody::new("e", &LegId::new("l"), "dtmf", now);
        let (h, raw) = signed(&p, &body, now);
        assert!(matches!(
            p.verify_webhook(&h, &raw, now).unwrap_err(),
            WebhookError::Malformed { .. }
        ));

        let ok = MockWebhookBody::new("e", &LegId::new("l"), "dtmf", now).with_digit('1');
        let (h, raw) = signed(&p, &ok, now);
        assert_eq!(
            p.verify_webhook(&h, &raw, now).unwrap().kind,
            ProviderEventKind::Dtmf { digit: '1' }
        );
    }

    // ---- capabilities ---------------------------------------------------------

    #[test]
    fn the_mock_does_not_pretend_to_be_in_the_eu() {
        // A gate test that passed because the MOCK claimed EU residency would prove
        // nothing about the real gate.
        assert!(!MockTelephonyProvider::default().metadata().eu_telephony);
        assert!(MockTelephonyProvider::eu().metadata().eu_telephony);
        assert_eq!(MockTelephonyProvider::eu().metadata().region, "eu-fra");
    }

    #[tokio::test]
    async fn cdr_and_rate_deck_are_scriptable_including_their_absence() {
        let p = MockTelephonyProvider::default();
        let leg = p.dial(dial_req()).await.unwrap().id;
        // Not rated yet is the normal state right after hangup, and must not be an error.
        assert_eq!(p.fetch_cdr(&leg).await.unwrap(), None);

        p.set_cdr(
            &leg,
            Cdr {
                leg_id: leg.clone(),
                billed_seconds: 42,
                cost: rust_decimal::Decimal::new(123, 4),
                rate_per_minute: None,
                codec: Some(MediaCodec::L16),
                hangup_cause: Some(FailureReason::Unmapped),
            },
        );
        assert_eq!(p.fetch_cdr(&leg).await.unwrap().unwrap().billed_seconds, 42);

        assert!(p.fetch_rate_deck().await.unwrap().is_empty());
        p.fail_rate_deck(ProviderError::RateLimited);
        assert_eq!(
            p.fetch_rate_deck().await.unwrap_err(),
            ProviderError::RateLimited
        );
    }

    // ---- regulatory requirements (spec 0119) -----------------------------------

    fn requirement_query() -> RequirementQuery {
        RequirementQuery {
            country: "FR".into(),
            kind: NumberKind::Mobile,
            action: RequirementAction::Ordering,
        }
    }

    #[tokio::test]
    async fn listing_requirements_is_shaped_like_a_real_provider_response() {
        // Textual, Address and Document all need to be exercised by SOMETHING that is not
        // a live Telnyx account, or the parsing code downstream only ever sees one branch.
        let p = MockTelephonyProvider::default();
        let specs = p.list_requirements(&requirement_query()).await.unwrap();
        assert_eq!(specs.len(), 3);
        assert!(specs.iter().any(|r| r.kind == RequirementKind::Textual));
        assert!(specs.iter().any(|r| r.kind == RequirementKind::Address));
        assert!(specs.iter().any(|r| r.kind == RequirementKind::Document));
        let ids: std::collections::HashSet<&str> = specs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids.len(), specs.len(), "requirement ids must be unique");
    }

    #[tokio::test]
    async fn list_requirements_can_be_scripted_to_fail_exactly_once() {
        let p = MockTelephonyProvider::default();
        p.fail_next("list_requirements", ProviderError::RateLimited);
        assert_eq!(
            p.list_requirements(&requirement_query()).await.unwrap_err(),
            ProviderError::RateLimited
        );
        // One-shot: the very next call succeeds, unaffected.
        assert!(p.list_requirements(&requirement_query()).await.is_ok());
    }

    #[tokio::test]
    async fn creating_a_group_starts_unapproved_with_every_field_unset() {
        let p = MockTelephonyProvider::default();
        let group = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();
        assert_eq!(group.status, GroupStatus::Unapproved);
        assert_eq!(group.requirements.len(), 3);
        assert!(group.requirements.iter().all(|(_, v)| v.is_none()));
    }

    #[tokio::test]
    async fn each_created_group_gets_its_own_id_and_can_be_read_back() {
        // Triangulation: a hardcoded id would make the second assertion fail here, and
        // `get_requirement_group` proves the FIRST call's group is exactly what was
        // returned, not a fresh one built on read.
        let p = MockTelephonyProvider::default();
        let a = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();
        let b = p
            .create_requirement_group(&requirement_query(), "org-2")
            .await
            .unwrap();
        assert_ne!(a.id, b.id);

        let read_back = p.get_requirement_group(&a.id).await.unwrap();
        assert_eq!(read_back, Some(a));
    }

    #[tokio::test]
    async fn two_provider_instances_never_mint_the_same_group_id() {
        // The same reason `number_seed` exists for `search_numbers` (see this struct's own
        // field doc): `voip_requirement_groups` carries a UNIQUE `(provider,
        // provider_group_id)` index across the whole install (migration 064), and a real
        // caller creates a fresh `MockTelephonyProvider` per test/session. Before this, the
        // FIRST group from every fresh instance was always `"mock-group-1"` — harmless
        // in-process, but a real collision the moment two instances' first groups both
        // land in the same shared Postgres test database.
        let a = MockTelephonyProvider::default()
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();
        let b = MockTelephonyProvider::default()
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();
        assert_ne!(
            a.id, b.id,
            "two fresh provider instances must never mint the same first group id"
        );
    }

    #[tokio::test]
    async fn an_unknown_group_id_reads_back_as_none_not_an_error() {
        let p = MockTelephonyProvider::default();
        let missing = p
            .get_requirement_group(&RequirementGroupId("nope".into()))
            .await
            .unwrap();
        assert_eq!(missing, None);
    }

    #[tokio::test]
    async fn submitting_values_fills_the_matching_slots_and_moves_to_pending_approval_once_complete(
    ) {
        let p = MockTelephonyProvider::default();
        let group = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();

        // Partial submission: still unapproved, values land in the right slots.
        let partial = p
            .submit_requirement_values(
                &group.id,
                &[(
                    "business_name".to_string(),
                    FieldValue::Text("Acme SRL".into()),
                )],
            )
            .await
            .unwrap();
        assert_eq!(partial.status, GroupStatus::Unapproved);
        let business_name_slot = partial
            .requirements
            .iter()
            .find(|(spec, _)| spec.id == "business_name")
            .unwrap();
        assert_eq!(
            business_name_slot.1,
            Some(FieldValue::Text("Acme SRL".into()))
        );

        // Completing every field is what a real submission would need before Telnyx even
        // looks at it — proven here by the status actually moving.
        let complete = p
            .submit_requirement_values(
                &group.id,
                &[
                    (
                        "registered_address".to_string(),
                        FieldValue::Address(AddressValue {
                            first_name: "Jane".into(),
                            last_name: "Doe".into(),
                            business_name: "Acme SRL".into(),
                            street_address: "1 Rue de la Paix".into(),
                            extended_address: None,
                            locality: "Paris".into(),
                            administrative_area: None,
                            postal_code: "75002".into(),
                            country_code: "FR".into(),
                        }),
                    ),
                    (
                        "proof_of_address".to_string(),
                        FieldValue::Document("mock-doc-1".into()),
                    ),
                ],
            )
            .await
            .unwrap();
        assert_eq!(complete.status, GroupStatus::PendingApproval);
    }

    #[tokio::test]
    async fn submitting_against_an_unknown_group_is_refused() {
        let p = MockTelephonyProvider::default();
        let err = p
            .submit_requirement_values(&RequirementGroupId("ghost".into()), &[])
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Malformed { .. }));
    }

    #[tokio::test]
    async fn an_approved_group_can_be_scripted_directly_for_reuse_tests() {
        // Design D7/D8: group reuse tests need to start from "already approved" without
        // walking submit -> review first.
        let p = MockTelephonyProvider::default();
        let group = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();
        p.set_group_status(&group.id, GroupStatus::Approved);
        let read_back = p.get_requirement_group(&group.id).await.unwrap().unwrap();
        assert_eq!(read_back.status, GroupStatus::Approved);
    }

    #[tokio::test]
    async fn an_unscripted_sub_order_has_no_recorded_status() {
        let p = MockTelephonyProvider::default();
        assert_eq!(
            p.sub_order_status(&SubOrderId("so-1".into()))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_scripted_sub_order_state_is_read_back_verbatim() {
        let p = MockTelephonyProvider::default();
        let id = SubOrderId("so-1".into());
        let scripted = SubOrderState {
            order: OrderStatus::Success,
            requirements: RequirementsStatus::Approved,
            group: None,
        };
        p.set_sub_order_state(&id, scripted.clone());
        assert_eq!(p.sub_order_status(&id).await.unwrap(), Some(scripted));
    }

    #[tokio::test]
    async fn attaching_a_group_to_a_fresh_sub_order_defaults_to_info_pending_under_review() {
        // No purchase or prior scripting happened for this sub-order: attaching a group is
        // the FIRST thing that puts it on the requirements pipeline at all.
        let p = MockTelephonyProvider::default();
        let sub_order = SubOrderId("so-2".into());
        let group = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();

        let state = p
            .attach_requirement_group(&sub_order, &group.id)
            .await
            .unwrap();
        assert_eq!(state.order, OrderStatus::Pending);
        assert_eq!(state.requirements, RequirementsStatus::UnderReview);
        assert_eq!(state.group, Some(group.id));
    }

    #[tokio::test]
    async fn attaching_preserves_the_orders_own_status() {
        // The order's lifecycle and the requirements pipeline are independent axes
        // (design Interfaces: `SubOrderState { order, requirements, group }`) — attaching
        // a group must not clobber an order status it has no authority over.
        let p = MockTelephonyProvider::default();
        let sub_order = SubOrderId("so-3".into());
        p.set_sub_order_state(
            &sub_order,
            SubOrderState {
                order: OrderStatus::Success,
                requirements: RequirementsStatus::InfoPending,
                group: None,
            },
        );
        let group = p
            .create_requirement_group(&requirement_query(), "org-1")
            .await
            .unwrap();

        let state = p
            .attach_requirement_group(&sub_order, &group.id)
            .await
            .unwrap();
        assert_eq!(state.order, OrderStatus::Success);
        assert_eq!(state.requirements, RequirementsStatus::UnderReview);
    }

    #[tokio::test]
    async fn attach_requirement_group_can_be_scripted_to_fail_by_name_only() {
        // Keyed by op name, not call order: scripting `attach_requirement_group` must not
        // touch an unrelated call to `sub_order_status`.
        let p = MockTelephonyProvider::default();
        p.fail_next(
            "attach_requirement_group",
            ProviderError::Unavailable {
                detail: "504".into(),
            },
        );
        assert!(p.sub_order_status(&SubOrderId("so-4".into())).await.is_ok());
        assert_eq!(
            p.attach_requirement_group(
                &SubOrderId("so-4".into()),
                &RequirementGroupId("g-1".into())
            )
            .await
            .unwrap_err(),
            ProviderError::Unavailable {
                detail: "504".into()
            }
        );
    }

    #[tokio::test]
    async fn uploading_a_document_streams_it_through_without_storing_the_bytes() {
        use futures::stream;

        let p = MockTelephonyProvider::default();
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from_static(b"%PDF-1.4 ")),
            Ok(Bytes::from_static(b"rest of a fake pdf")),
        ];
        let expected_size: u64 = chunks
            .iter()
            .map(|c| c.as_ref().unwrap().len() as u64)
            .sum();
        let upload = DocumentUpload {
            content_type: "application/pdf",
            body: Box::pin(stream::iter(chunks)),
        };

        let uploaded = p.upload_document(upload).await.unwrap();
        assert!(!uploaded.id.is_empty());
        // Real Telnyx vocabulary (verified PR4), not a crate-owned word — task 6.8's
        // normalisation is what turns this into `passed` at the route/DB boundary.
        assert_eq!(uploaded.av_scan_status, "scanned");
        assert_eq!(
            p.uploaded_documents(),
            vec![("application/pdf", expected_size)]
        );
    }

    #[tokio::test]
    async fn upload_document_can_be_scripted_to_fail_without_reading_the_stream() {
        use futures::stream;

        let p = MockTelephonyProvider::default();
        p.fail_next("upload_document", ProviderError::AccountBlocked);
        let upload = DocumentUpload {
            content_type: "application/pdf",
            body: Box::pin(stream::iter(vec![Ok::<Bytes, std::io::Error>(
                Bytes::from_static(b"whatever"),
            )])),
        };
        assert_eq!(
            p.upload_document(upload).await.unwrap_err(),
            ProviderError::AccountBlocked
        );
        // Nothing was recorded — the scripted failure short-circuited before the stream
        // was ever touched.
        assert!(p.uploaded_documents().is_empty());
    }
}
