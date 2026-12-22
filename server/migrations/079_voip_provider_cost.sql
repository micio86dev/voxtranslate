-- 079 — what a finished call really cost, and what that says about the next one.
--
-- The carrier's own record now reaches us (`GET /v2/detail_records`). Three things follow:
--
-- * `provider_cost_quote` keeps the cost breakdown the call was PRICED on, so the invoice can
--   be compared part by part. Its own column and not `quote_snapshot`, because that one is
--   returned to the customer and our costs never are.
-- * `provider_cost_checked_at` spaces the lookups out: asking about a call from last week
--   every minute, for ever, is how a rate limit is earned.
-- * `voip_rate_observations` remembers the price the carrier actually charged for a prefix.
--   The rate deck is a file somebody downloads by hand; a call placed this morning is better
--   evidence than a file from September.

DO $$
BEGIN
    IF to_regclass('voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls
            ADD COLUMN IF NOT EXISTS provider_cost_quote      JSONB,
            ADD COLUMN IF NOT EXISTS provider_cost_checked_at TIMESTAMPTZ,
            ADD COLUMN IF NOT EXISTS provider_rate_per_min    NUMERIC(12, 6),
            ADD COLUMN IF NOT EXISTS provider_cost_total_usd  NUMERIC(12, 6),
            ADD COLUMN IF NOT EXISTS destination_margin       NUMERIC(8, 4);

        -- Calls written off as "the provider does not expose this" were written off by us,
        -- not by the provider. Give the recent ones back to the reconciler.
        UPDATE voip_calls
           SET provider_cost_status = NULL, provider_cost_reason = NULL
         WHERE provider_cost_status = 'unavailable'
           AND provider_cost_reason = 'provider_cost_not_exposed'
           AND actual_provider_cost_usd IS NULL
           AND ended_at > now() - interval '30 days';
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS voip_rate_observations (
    provider        TEXT NOT NULL,
    -- The deck row this call was priced from: the observation speaks for that row.
    prefix          TEXT NOT NULL,
    origination     TEXT NOT NULL DEFAULT '',
    rate_per_minute NUMERIC(12, 6) NOT NULL CHECK (rate_per_minute >= 0),
    billed_seconds  INTEGER NOT NULL DEFAULT 0,
    observed_at     TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, prefix, origination)
);
ALTER TABLE voip_rate_observations ENABLE ROW LEVEL SECURITY;
