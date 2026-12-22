-- 081 — a call an admin placed to check that calling works is not business activity.
-- It stays in the history and on the bill; it is only left out of the analytics.
DO $$
BEGIN
    IF to_regclass('voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS is_test BOOLEAN NOT NULL DEFAULT FALSE;
    END IF;
END $$;
