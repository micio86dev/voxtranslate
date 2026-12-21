-- 074 — stop renewing a number without losing the month already paid.
--
-- `cancel_at_period_end` is the customer's decision "do not renew this line". The number
-- stays theirs until the date they have paid up to (`next_renewal_at`); the renewal sweep
-- then gives it back to the carrier instead of charging for another month. Additive and
-- idempotent; every existing number reads FALSE, so nothing changes for them.

DO $$
BEGIN
    IF to_regclass('public.voip_numbers') IS NOT NULL THEN
        ALTER TABLE voip_numbers
            ADD COLUMN IF NOT EXISTS cancel_at_period_end BOOLEAN NOT NULL DEFAULT FALSE;
    END IF;
END $$;
