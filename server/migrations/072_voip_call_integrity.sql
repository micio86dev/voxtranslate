-- 072 — VoIP call record integrity.
--
-- Additive and idempotent: every statement is IF NOT EXISTS / guarded, nothing is dropped or
-- rewritten, and no existing row changes meaning. Old clients keep working: every new column
-- is nullable.
--
-- attempt_key  One client-chosen key per click of "Call". A repeated POST with the same key
--              (double click, retry, flaky network) answers with the call that already exists
--              instead of dialling again. The unique index is what makes that safe under
--              concurrency: two simultaneous requests cannot both insert.
-- quote_snapshot  What the customer was shown when they pressed Call (tier, matched prefix,
--              origination, rate age, stale flag, markup, per-minute price). The detail page
--              reads this, so "estimate == detail" holds by construction and a later change to
--              the rate deck cannot rewrite history.
-- hangup_cause / sip_code / billed_sec / consent_method / provider_cost_status / _reason
--              Facts the provider and the consent gate already produce and that were thrown
--              away. Filled by later changes; the columns exist now so those changes need no
--              second migration.

DO $$
BEGIN
    IF to_regclass('public.voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS attempt_key TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS quote_snapshot JSONB;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS hangup_cause TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS sip_code INTEGER;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS billed_sec INTEGER;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS consent_method TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS provider_cost_status TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS provider_cost_reason TEXT;
    END IF;
END $$;

-- The key is client-supplied, so it is bounded. NOT VALID: a row that drifted in earlier must
-- not be able to fail the ALTER and take the server's boot down with it (see CLAUDE.md).
DO $$
BEGIN
    IF to_regclass('public.voip_calls') IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'voip_calls_attempt_key_len') THEN
        ALTER TABLE voip_calls
            ADD CONSTRAINT voip_calls_attempt_key_len
            CHECK (attempt_key IS NULL OR char_length(attempt_key) BETWEEN 8 AND 100) NOT VALID;
    END IF;
END $$;

-- One call per (org, attempt key). Partial: calls without a key (old clients, inbound) are
-- unconstrained, exactly as before.
DO $$
BEGIN
    IF to_regclass('public.voip_calls') IS NOT NULL THEN
        CREATE UNIQUE INDEX IF NOT EXISTS voip_calls_org_attempt_key_uq
            ON voip_calls (org_id, attempt_key)
            WHERE attempt_key IS NOT NULL;
    END IF;
END $$;

-- Provider events that matched no call. Ids and types only (no payload, no numbers): enough
-- to prove an event was seen and to absorb its redelivery.
CREATE TABLE IF NOT EXISTS voip_unmatched_events (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    provider          TEXT NOT NULL,
    provider_event_id TEXT NOT NULL,
    leg_id            TEXT NOT NULL,
    event_type        TEXT NOT NULL,
    occurred_at       TIMESTAMPTZ NOT NULL,
    received_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (provider, provider_event_id)
);
