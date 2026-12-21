# VoIP Telnyx pricing, diagnostics and call data
Branch: feature/voip-telnyx-pricing (off develop). Delivery: ask-on-risk. Runner: cargo test (rust 1.98.1, DATABASE_URL local `voxtest`), dashboard `npm run test:unit`.
Plan: ~/.claude/plans/pasted-content-id-2fc9-fix-vo-pure-rose-of-7fffc7cd-0d48-4d73-aef3-3e2ce5b90182.md

## Specs
S1 "add regression test +346 mobile" — price lookup handles origination prefixes and longest destination prefix.
S2 "refresh rate deck, log quote key" — stale window (30d fresh, 30–180d +25% margin, >180d refuse), quote key logged.
S3 "add clear admin diagnostics for missing Telnyx price or permission by country and number type".
S4 "never show dashes when credits exist".
S5 "blocked destination error" distinct from subscription inactive.
S6 "credit hold settlement", "transcript summary persistence", "released number filtering", "analytics counts" tests.
S7 "Do not place a real call or buy a number during fix."

## Tasks
- [x] T1 rate lookup + importer + migration 071 (S1,S2) — inline — commit: see git log
- [x] T2 reasons + diagnostics + quote balance + dialer dashes (S3,S4,S5) — server 90615324, dashboard cfac22c
- [x] T3 transcription_status closes at hangup, project_name on detail (S6) — partial: summary/sentiment still only via history detail link; org capture settings default unchanged
- [x] T4 released numbers hidden by default, spend net of hold refund, dashboard window selector (S6) — dashboard 039fd7c
- [ ] Deploy + report Telnyx settings / safe retest

## Log
L1 (2026-12-21) user: "Fix VoxTranslate VoIP Telnyx destination pricing and permissions…" (full text in the session).
L2 decision: stale rows priced with +25% margin up to 180 days, refused after (user chose "Usarlo con margine").
L3 T1 evidence: pricing/service/importer tests green; voip_api, rate_deck_guard, numbers_api green on local DB. Risk: item 1 (voip_rates PK change, idempotent migration).
L4 verification: fresh local DB, `cargo test` 82 binaries ok, clippy clean, fmt applied; dashboard vitest 772 ok, astro check 0 errors, prettier ok. Earlier regulatory flake = leftover rows in a reused test DB, not this change.
L5 pending: push/deploy (staging via develop, production via release/main) and rate deck CSV import — needs user go-ahead.
