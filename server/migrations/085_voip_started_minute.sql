-- 085 — the part of a call's price that is charged per started minute.
-- The carrier bills whole minutes, so the network share of the price is charged the same way
-- and the rest by the second. NULL is a call quoted before the rule existed: it is charged as
-- it was quoted, entirely by the second.
DO $$
BEGIN
    IF to_regclass('voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls
            ADD COLUMN IF NOT EXISTS quoted_per_started_minute NUMERIC(12, 6);
    END IF;
END $$;
