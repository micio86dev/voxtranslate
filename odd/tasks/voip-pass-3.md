# VoIP pass 3

Objective: fix the failures found by the recorded Premium test of 22 Dec 2026 (31 s, es -> it, consent by keypad).
Delivery: one `feature/*` branch per unit, dashboard first, merged to `develop`; dashboard 0.24.0 / server 1.71.0 for T1-T9,
then 0.25.0 / 1.72.0 for T10-T12. Runner: `cargo test`, vitest, `astro check`, Playwright.

## Specs

- S1 "Transcript captures spoken date amount goodbye, detail and page agree."
- S2 "Summary sentiment terminal."
- S3 "Recording ON produces playable recording or flag blocked pre call with reason."
- S4 "Provider cost reconciles Telnyx CDR."
- S5 "Diagnostics dialer detail billing math identical." Minimum 20 percent gross destination margin per prefix.
- S6 "No Enhanced copy, no raw i18n, analytics agree."
- S7 "Operator mic preflight and live controls."
- S8 "DTMF stops disclosure immediately with logged latency."
- S9 "Numbers inbound autonomy green or exact blocker." Inbound without forward (user decision, 22 Dec).
- S10 "Profit report both tiers all costs."
- Constraint: no calls and no number purchases during development.

## Tasks

- [x] T1 (S1) transcript for a phone alone in the room; status decided from stored speech
- [x] T2 (S2) AI analysis always reaches a terminal state, per half (migration 078)
- [x] T3 (S3) recording availability before the call, recovery after it, transcript rebuilt from the recording
- [x] T4 (S4) provider cost from Telnyx detail records, learned rates, destination margin alert (migration 079)
- [x] T5 (S5) one price breakdown everywhere, margin guardrail per destination
- [x] T6 (S6) remove Enhanced from phone surfaces
- [x] T7 (S7) operator audio in the dashboard; phone rooms are members-only and the call pays
- [x] T8 (S8) consent evidence: keypress time, delay, stop latency (migration 080)
- [x] T9 (S6) analytics: one activity set, localized labels, test calls (migration 081)
- [x] T10 (S9) numbers: limits and documents before buying, type kept, release by number, no dead `ordering` (migration 082)
- [x] T11 (S9) inbound without forward (migration 084); the deployment flag stays off
- [x] T12 (S10) profit report (pinned by a test), version stamp

All units run inline: they share `voip/webhook.rs`, `voip/routes.rs` and the dashboard locale files.

## Log

- L1 User request, 22 Dec 2026: "Analyze and fix remaining VoxTranslate VoIP production failures in one pass", 12 failures and
  the acceptance list quoted in Specs. Plan approved the same day.
- T1 root cause: engines open one session per language of the other peers; with no operator browser `targets=[]` and the audio
  was dropped. Pinned by `a_lone_phone_is_transcribed_for_the_operator_who_has_not_joined`: 0 rows without the fix, 1 with it.
- T2 also found that NO automatic phone summary had ever been stored since `05e24d47`: the sweep asked for format `md`, the
  table accepts only `structured`/`freeform`, so each one was generated, charged and lost. Pinned by
  `a_finished_phone_call_ends_with_a_stored_summary_and_sentiment_charged_once` (red with `md`, green now).
- Open question for the user: phone AI analysis is charged to the CALLER's personal balance, not to the organisation. Existing
  behaviour, left unchanged.
- T3: a dial with `record: true` is refused with `recording_unavailable_organization` / `_deployment`. Audio stays at Telnyx;
  a lost delivery notice is recovered by listing recordings and matching `call_control_id`. Not provable without a real call.
- T4: `fetch_cdr` is written against the shape production logged on 22 Dec 2026 (`sip-trunking` records). Voice API, streaming and
  recording live under other record types: probed by name only, priced from configuration until their shape is seen.
- T5: the 22 Dec figures were consistent; the words were not. "Destination" is what the customer pays (0.0211 x 1.375 = 0.0290), the
  37.5% markup covers the whole call. Pinned by `the_production_quote_reconciles_line_by_line`.
- T7 closed two holes found on the way: anyone holding a phone room's name could join the call, and the operator was metered on
  their personal balance on top of the organisation's per-minute price. Both pinned by
  `only_the_calling_organisation_enters_a_phone_room_and_the_call_is_what_pays`.
- Age and terms consent is still required to speak in a room; the dialer now asks for it in place instead of failing.
- T8: `consent_stop_ms` is our request to stop the prompt until Telnyx acknowledged it. The audible stop at the far end can only be
  confirmed by the person listening.
- T10: porting is NOT built; the page says so. Release now looks the line up by its number, because an order's id is not the line's id.
  Not proven against Telnyx: no purchase or release was made.
- Independent check (22 Dec) before release found, and this batch fixed (migration 083): an inbound call could reprice outbound calls;
  a phone room outlived its call with nobody paying; an old server could undo 079; a lost summary could be charged twice; slow
  carrier lookups could hold up the sweep. A learned rate must now explain its own bill and stay within 3x of the deck.
- Known gap: with `VOIP_VIDEO_ENABLED` on, `/ws` does not check the signed video ticket. Fix before enabling video. The flag is off.
- Second independent check (inbound): claim that stuck after an error, a caller stranded by a sweep error, false consent from a key
  pressed during voicemail, and a failed read that would silence an answered outbound call. All fixed with tests.
- Open for the user: languages with no Telnyx voice hear the consent notice in English. Before, the right words were read by an
  American voice. Recorded as a fallback on the call either way.
- 22 Dec, user: "Ne devo guadagnare sempre almeno un 20% anche sulle chiamate Voip e suoi servizi come per il resto". Calls already hold a
  20% margin floor; numbers were cost + 20% (16.7% margin). Default now 25% (20% margin), production variable set with the user's yes.
- The site derived phone prices from meeting rates (0.0090 shown, 0.0099 charged). `GET /api/engines` now publishes `phone`, and the site copies it.
- 22 Dec, user: "si" to charging the network and the audio transport per started minute, and to releasing server, dashboard and then the
  site. Migration 085 keeps the agreed part on the call; calls quoted before it stay by the second. Recording stays by the second.
