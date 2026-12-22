# VoIP — Telnyx account setup and live verification

Everything in this document costs money or changes a production account, so **none of it
is done automatically**. It is the human half of shipping spec 0111.

The code is complete and testable without any of it: `VOIP_PROVIDER=mock` runs the entire
flow — dial, answer, media, consent, recording, billing, settlement — against the
in-process provider, with no telco and no charges. Staging can run that way indefinitely.

---

## 1. Account prerequisites

| Step | Why | Cost |
|---|---|---|
| Telnyx account, **EU billing entity** | The EU endpoint and Frankfurt anchoring are the whole residency story | free |
| Level 2 verification | Required before outbound international is enabled | free |
| Execute a **DPA** | Telnyx becomes a processor for call audio and phone numbers | free, needs legal |
| Add balance | Every dial spends it | **paid** |
| Create a **Voice App** (*Voice → Voice API/Programmable Voice → Create Voice App*) | Gives `TELNYX_CONNECTION_ID` | free |
| Create an **Outbound Voice Profile** | Where provider-side channel and spend limits live | free |
| Buy at least one number | Caller ID; unverified numbers may not be presented | **paid, recurring** |

## 2. Voice App settings

> **Naming.** Telnyx renamed *Call Control application* to **Voice App**. The API is
> unchanged — the id still goes in `TELNYX_CONNECTION_ID` and the adapter still posts to
> `/v2/calls/{id}/actions/*` — but the portal button says "Create Voice App", so looking
> for the old name wastes a quarter of an hour.

| Setting | Value | Why |
|---|---|---|
| Webhook URL | `https://<api-host>/api/voip/webhooks/telnyx` | |
| Webhook API version | v2 | The adapter parses the v2 envelope (`data.event_type`, `data.payload`) |
| Webhook failover URL | the **direct Railway origin**, same path | Telnyx retries here after two consecutive failures to the primary. The primary goes through Cloudflare, whose bot management challenges exactly this shape of traffic; the failover deliberately bypasses it. `/api/voip/webhooks/*` is exempt from the origin lock for this reason — see below. |
| **Anchorsite** | **Frankfurt, Germany** | This is what actually decides where media is handled — and where webhooks are sent *from*, so it is also what an IP allow-list has to match |
| Media encryption | SRTP | |
| DTMF type | RFC 2833 | The consent gate depends on DTMF arriving |

### Why the failover bypasses Cloudflare, and why that is safe

A carrier's webhook is a server-to-server POST from a fleet we do not control — the traffic
shape Cloudflare's bot management is built to challenge. It has already happened in this
project once, with MediaMTX, and the exemption in `origin_lock` still says so.

So the failover URL points at the direct Railway origin, and `/api/voip/webhooks/*` is
exempt from the origin lock. A failover that returns 403 is **worse than none**: Telnyx
records a failed delivery, the lifecycle event is lost, and the call rings, bills and never
settles — with nothing anywhere reporting an error.

Skipping the lock costs nothing here because the endpoint never trusted the network. It is
authenticated by an Ed25519 signature over `{timestamp}|{body}` with a 5-minute tolerance,
checked before the payload is read, and it fails closed when no public key is configured.
An unsigned request from anywhere gets exactly one outcome: 401.

Then copy the account's **public key** — Mission Control → *Account Settings* → **Keys &
Credentials** → **Public Key** tab — into `TELNYX_PUBLIC_KEY`. Without it every webhook is rejected — the adapter fails closed on
purpose, because a deployment that forgot the key would otherwise take call-control
instructions from anyone who can reach the endpoint.

## 3. Environment

```sh
# Feature
VOIP_ENABLED=true
VOIP_PROVIDER=telnyx                 # or `mock` — a legitimate staging value
VOIP_ROLLOUT_STAGE=internal          # disabled | internal | beta | business | ga
VOIP_MEDIA_WS_BASE=wss://api.voxtranslate.app   # where the carrier opens the media socket

# Residency
VOIP_REQUIRE_EU_PROCESSING=false     # see docs/voip-data-flow.md before changing
VOIP_DEFAULT_REGION="Frankfurt, Germany"

# Commercials
VOIP_MIN_GROSS_MARGIN_PERCENT=20
VOIP_MIN_DESTINATION_MARGIN_PERCENT=20      # the carrier leg alone, per destination
VOIP_MEDIA_STREAMING_COST_PER_MINUTE=0.0055 # Telnyx Voice API 0.002 + streaming 0.0035
VOIP_RECORDING_COST_PER_MINUTE=0.002        # added only to recorded calls
VOIP_COST_SAFETY_BUFFER_PERCENT=10
VOIP_MAX_DESTINATION_RATE=1.00
VOIP_DAILY_PROVIDER_SPEND_LIMIT=50
VOIP_MAX_CALL_DURATION_MINUTES=60
VOIP_MAX_CONCURRENT_CALLS_GLOBAL=50
VOIP_MAX_CONCURRENT_CALLS_PER_ORG=10
VOIP_MAX_CONCURRENT_CALLS_PER_USER=2
VOIP_RATE_MAX_AGE_SECS=2592000   # 30 days — see "The window is 30 days" below

# Destinations
VOIP_ALLOW_INTERNATIONAL=true
VOIP_ALLOWED_COUNTRIES=              # empty = no allow-list
VOIP_BLOCKED_COUNTRIES=
VOIP_CHINA_ENABLED=false             # docs/voip-china-validation.md
VOIP_CHINA_REQUIRE_VALIDATED_ROUTE=true

# Features
VOIP_RECORDING_ENABLED=false
VOIP_TRANSCRIPTION_ENABLED=true
VOIP_VIDEO_ENABLED=false

# Privacy
VOIP_PSEUDONYM_KEY=<32+ random bytes>     # falls back to JWT_SECRET if unset
VOIP_MEDIA_TICKET_KEY=<32+ random bytes>  # signs media-socket tickets; see below
VOIP_VIDEO_INVITE_KEY=<32+ random bytes>  # signs video-upgrade invitations
VOIP_WEBHOOK_TOLERANCE_SECS=300

# Provider
TELNYX_API_KEY=<secret>
TELNYX_API_BASE=https://api.telnyx.eu    # the DEFAULT; the .com base leaves the EU
TELNYX_CONNECTION_ID=<the Voice App's "Application ID">
TELNYX_OUTBOUND_VOICE_PROFILE_ID=<ovp id>
TELNYX_PUBLIC_KEY=<base64 ed25519 public key>
TELNYX_DEFAULT_CALLER_ID=+39...
TELNYX_MEDIA_ANCHOR="Frankfurt, Germany"
```

### The three keys are deliberately not one

`VOIP_PSEUDONYM_KEY`, `VOIP_MEDIA_TICKET_KEY` and `VOIP_VIDEO_INVITE_KEY` do very different
jobs with very different exposure. A pseudonym is written into logs and rows by the
thousand and must stay stable for the life of the data. A media ticket is signed once and
lives sixty seconds, machine to machine. A video invitation is handed to a *person* and may
sit in a chat log for fifteen minutes. Reusing one key across them would make a weakness in
any one of them a weakness in all three.

None is required. When a specific key is unset it is **derived** from the shared fallback
secret through a domain separator rather than being the same bytes — so the separation
holds even in a deployment that configures none of them. Set dedicated ones in production
anyway: rotating either ticket key is harmless (in-flight tickets expire in minutes), while
rotating the pseudonym key changes every pseudonym you have already written.

### The `speak` command

The consent announcement is spoken by Telnyx, not synthesised by us: `PlayRequest::Speak`
maps to the Call Control `speak` command with a BCP-47 locale. This needs no second vendor
and no audio cache, and the announcement is a fixed sentence rather than a conversation.

The trade is Telnyx's language list, which is narrower than our 84. `telephony::telnyx::
speak_language` maps what it covers and falls back to `en-US` for the rest — and
`voip::consent::announcement` has already fallen back to English *text* in the same cases,
so the voice and the words stay in the same language. A call whose recipient language is
outside the list is disclosed in English and the row records that
(`disclosure_language = 'en'`).

If the Call Control application has speech synthesis disabled, set `speech_synthesis:
false` on the provider's capabilities. Capture will then not start at all rather than
starting without a disclosure.

### The video upgrade needs no carrier feature

`VOIP_VIDEO_ENABLED=true` is the only switch. The upgrade is an invitation into the
VoxTranslate room the call is already happening in — nothing is asked of Telnyx, and
nothing in that path can disturb the telephone call.

The link is `{api}/api/voip/video/{ticket}`, built from `VOIP_MEDIA_WS_BASE` (which already
names this API's host, so there is no second origin to keep in step). Redemption verifies
the signature and the 15-minute expiry, checks the call is still live, and only then
redirects to the room. **The room code never appears in the link the caller shares**, so a
forwarded invitation that has expired yields nothing.

There is deliberately no channel from here to the recipient's telephone. The caller is
already talking to them and passes the link on; an SMS integration would be a second
provider surface and a per-message charge, and nothing depends on one.

`TELNYX_API_BASE` and `TELNYX_MEDIA_ANCHOR` both default to the EU values, and
`TelnyxConfig::is_eu()` requires **both**. Changing either one silently moves telephony out
of the EU with no other visible symptom, which is why there is a test for it.

## 4. Provider-side limits to record before load testing

Application-side concurrency and Telnyx-side capacity are separate concerns, and the
second one is not ours to raise. Record, don't assume:

- Current account concurrent-call limit
- Outbound Voice Profile channel limit
- API rate limits
- Daily spend limit configured provider-side
- Verification level and what it gates

A load test that proves our control plane handles 1,000 calls proves nothing about whether
the account may place them.

## 5. Live smoke tests

Gated, never in CI, never automatic:

```sh
VOIP_LIVE_TESTS=true cargo test --test telnyx_live -- --ignored --nocapture
```

| Check | Spends money |
|---|---|
| Credentials accepted by the EU endpoint | no |
| Call Control application resolves | no |
| Rate deck is (still) not available over the API — see §6 | no |
| Webhook signature round-trip against the real public key | no |
| **One controlled call to a number you own** | **yes** |
| Recording start/stop and retrieval | **yes** |
| Cost appears in the provider's usage report | no |

Set `TELNYX_LIVE_TEST_TO` to a number **you own**. Never a customer's, never a real
person's who has not agreed, never one in a fixture.

## 6. The rate deck is imported, not fetched

**Verified against a live EU account**, not assumed:

| Endpoint | Result |
|---|---|
| `api.telnyx.eu/v2/public/pricing?primitive=voice` | **404** |
| `api.telnyx.com/v2/public/pricing?primitive=voice` | **404** |
| `api.telnyx.com/v2/pricing/products` | 200, but a product catalogue — no prefixes, no per-minute prices |
| `api.telnyx.eu/v2/pricing` (authenticated) | **200**, and it returns a CSV — but of *number* pricing and **inbound** trunking, not outbound destination rates |
| `api.telnyx.eu/v2/outbound_voice_profiles/{id}` | 200, and the profile says `usage_payment_method: rate-deck` — but carries no link to the deck |
| `…/outbound_voice_profiles/{id}/rate_deck`, `/v2/rate_decks`, `/v2/voice/rate_decks` | 404 |

There is no documented public REST endpoint for per-destination voice rates. What Telnyx
offers is a rate deck you **download** from the Outbound Voice Profile. So `fetch_rate_deck`
reports `Unsupported` — the same treatment as `fetch_cdr` — rather than staying pointed at
an endpoint that does not exist, which would refuse every call with `rate_unavailable` for
a reason no log explains.

Import the downloaded file:

```sh
# Look before you write: parses, reports, touches nothing.
cargo run --bin voip-rates -- --dry-run rates.csv

DATABASE_URL=… cargo run --bin voip-rates -- rates.csv
```

**Pass `DATABASE_URL` explicitly, and read the `target:` line before you let it run.** The
importer loads `server/.env` like every other binary here, so an omitted `DATABASE_URL` is
filled in silently — and on a developer machine that file points at a *deployed* database.
The write opens with `DELETE FROM voip_rates WHERE provider = …`, so the wrong URL does not
fail, it replaces the live deck. The importer therefore prints where it is about to write,
host and database only:

```
target: aws-1-eu-central-1.pooler.supabase.com:5432/postgres
```

It reads comma, semicolon and tab exports, strips `+` and currency symbols, tolerates
blank and totals rows, and **refuses to guess**: an unrecognised column stops the import
and prints the headers it actually saw. A deck read with the wrong mapping does not fail —
it prices every call wrongly, and the first anyone hears of it is the invoice. If your
export uses a header the importer does not know, add it to the `*_KEYS` lists in
`src/bin/voip-rates.rs`.

**Put it on a schedule.** `voip_rates.fetched_at` is what `VOIP_RATE_MAX_AGE_SECS` measures,
and a deck past that age refuses calls rather than pricing them from stale numbers. A rate
deck imported once is a rate deck that expires.

### The window is 30 days, and the default of 24 h was a trap

This section used to say the window was 24 h and that widening it was forbidden. Half of
that still stands, so read the distinction carefully.

**What is still forbidden:** widening the window *on its own*, to make the refusals stop.
That trades a loud failure for a silent mispricing, which is strictly worse — a refused
call is visible, an invoice priced from numbers nobody confirmed is not.

**What was wrong:** 24 h is not a safety property when the only way to refresh is a human
downloading a CSV from the portal. There is no API (§6 above), so nobody can honour a
daily deadline, and the deck expires on day two — every day, for ever. A window shorter
than the refresh mechanism can sustain does not protect anything; it just guarantees an
outage and calls it safety.

So the window is now **30 days**, set explicitly (`VOIP_RATE_MAX_AGE_SECS=2592000`) rather
than left to a default, and it is widened *together with* the warnings that make expiry
something an operator sees coming:

- **At boot**, and every six hours after, the server says whether it can price a call at
  all: `voip::service::warn_on_rate_deck`. An empty deck is an `error`, an expired one is
  an `error`, and a deck in the last fifth of its life (the last ~6 days) is a `warn` that
  names the hours remaining.
- The refusal itself is unchanged. It is still the backstop, it has just stopped being the
  *first* thing anyone hears.

Re-import monthly. You get six days of warning before it starts refusing.

### Why this is in the docs at all

Production ran with `VOIP_ENABLED=true` and an **empty** `voip_rates`. Every call was
refused with `rate_unavailable`, the server booted clean, the logs were quiet, and the
first report came from a person trying to place a call. Nothing in the system was broken —
the data had simply never been loaded, and nothing was watching for that. The boot check
exists so that a deployment which cannot place a call says so itself.

The import replaces the whole deck for the provider in one transaction: a prefix Telnyx
*removed* must disappear, and an upsert would keep pricing it from the last deck that
mentioned it for ever.

## 7. Known gap: per-leg cost reconciliation

Telnyx rates calls asynchronously and exposes the result through batched usage reports,
not on the hangup webhook. The adapter therefore reports `fetch_cdr` as **unsupported**
rather than returning a fabricated zero, and affected calls show as **unreconciled**:
`voip_calls.actual_provider_cost_usd IS NULL`.

That is a visible gap by design — a made-up zero would show every call at 100% margin,
which is worse than admitting the number is not in yet. Closing it requires a live account
to confirm the usage-report endpoint's shape, and is the main credential-dependent item
outstanding.

## 7b. Diagnostics endpoint (no call, no cost)

Before a real test call, ask the server what it would do:

```
GET /api/business/organizations/{org}/voip/diagnostics?to=%2B34XXXXXXXXX&engine_id=<tier>
Authorization: Bearer <admin or owner token>
```

- `to` MUST be percent-encoded: `+` is `%2B`. A bare `+` arrives as a space (the server
  restores it, but do not rely on that).
- Admin or owner of the organisation only; a non-member gets 404.
- It reports the normalised destination, the matched prefix, the origination used, the
  stored carrier rate and its age, the customer price per minute for the chosen tier, the
  caller id it would present, and the credit hold it would take. Viewing it is audited
  (`voip.diagnostics.viewed`, destination masked).
- Phone calls use Standard or Premium. A tier whose audio runs in the participant's browser cannot carry a
  phone leg: it is not offered, and naming or saving it is refused (`engine_not_available_on_phone`). Past
  calls keep the tier they were placed on and stay readable.
- Pricing detail in the response: `rate.raw_cost_per_minute` (the carrier's deck rate before any
  stale margin), `rate.fetched_at` / `fresh_until` / `expires_at`, `rate.stale_margin_percent`,
  `quote.markup_amount` / `markup_percent`, and `quote.breakdown` (translation, destination,
  stale margin, other — the lines sum exactly to `price_per_minute`). The same `breakdown` and a
  `caller_id_options` list come back from the dialer's `POST …/voip/quote`.
- `GET /version` reports the server version, commit and `started_at` (when this deploy began
  serving); phone settings shows it next to the dashboard build and the signed-in account.

## 8. Rollback

1. **Immediate, and does not touch live calls:** set `enabled = false` on the
   organisation's `voip_org_settings` row, or disable the **Outbound Voice Profile** in
   the Telnyx portal. Both take effect on the next dial with no restart.
2. `VOIP_ROLLOUT_STAGE=disabled` — refuses every new dial deployment-wide, **after a
   restart**. `VoipConfig` is read once at boot, and the restart that applies the change
   drops every media socket in flight. So this stops new calls only in the sense that it
   cuts off the current ones first.
3. `VOIP_ENABLED=false` — the routes are not registered at all. Same restart caveat.
4. None of them touches data. Reservations already open settle normally on their hangup
   webhooks; if the process is gone, the recovery sweep closes them and refunds.

Nothing here needs a migration to be reverted. `056_voip.sql` only adds tables and one
partial index; leaving it applied with the feature off is inert.

## 7c. Carrier details on the call page

`GET …/voip/calls/{id}` also returns what the carrier reported, so a ticket with the carrier can be
matched to a call: `provider`, `provider_region`, `provider_leg_ids`, `answered_at`, `hangup_cause`,
`sip_code`, `billed_sec` and `provider_cost_reason`. These are facts about the call, shown to every
member. Our own cost and margin are NOT in the payload (spec 0112 R6): the page says only whether
the carrier's rating is final, or why it is not yet (`provider_cost_not_exposed`).

## Taking calls on a number

1. In Telnyx, route the number's inbound calls to the same Voice API application.
2. Set `VOIP_INBOUND_COST_PER_MINUTE` to what Telnyx charges for an incoming minute on that number.
   The rate deck prices outgoing calls only; until this is set no number can be switched on.
3. Set `VOIP_INBOUND_ENABLED=true`.
4. In the dashboard, Phone > Numbers: tick "Takes calls", then choose who rings, hours, language,
   project, and what is kept.

A caller hears ringing until somebody answers in the dialer. The call is priced like an outgoing one,
with credits held before the line is connected; no credits means it is not connected. A message left
on voicemail is held for two minutes of line and recording, and is taken only on a number whose consent
is set to notice only: the message path speaks a notice but cannot ask for the key. Forwarding is not available: the carrier
adapter has no way to bridge two legs, and no hold covers the second one.

## Compliance and go-live checklist

Contractual and account-side items that code cannot do for you:

- [ ] Telnyx **DPA** signed for the account that carries production traffic.
- [ ] Data residency confirmed: Telnyx region used for media and recordings (EU/Frankfurt), and where call detail records are stored.
- [ ] `VOIP_RECORDING_ENABLED` set deliberately in production (default is off; recording stays off per call until the org opts in and the recipient consents). Set to `true` on 22 Dec 2026. With it on, also set `VOIP_RECORDING_COST_PER_MINUTE`, or recorded calls are priced as if recording were free.
- [ ] Caller ID: the default line shown on the Numbers page matches the number verified at Telnyx.
- [ ] Balance alert configured at Telnyx (a dry balance fails calls at the carrier, not in our UI).
- [ ] After the first real call, read the usage probe log lines to learn the per-call cost shape before enabling the cost reconciler.

Known gaps, stated rather than hidden: forwarding on no-answer is configurable but not executed (the caller is released and the call is listed as missed); stuck states are logged each sweep with stable codes (`voip_stuck_transcript`, `voip_stuck_analysis`, `voip_provider_cost_missing`) for an alert rule to match, but nothing pages by itself.
