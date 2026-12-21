-- A destination prefix can carry several prices depending on where the call is placed
-- FROM (Telnyx publishes e.g. +346 mobile at 0.0233 global, 0.0211 from the EEA and
-- 0.024 from local origination). The old key `(provider, prefix)` collapsed them and the
-- importer kept whichever row came last in the file.
--
-- `origination` is a comma-separated list of digit prefixes of the CALLER number
-- ('' = applies to any origin). Telnyx publishes origin groups as lists, so one row per
-- group keeps a ~260k-row deck from multiplying.

ALTER TABLE voip_rates ADD COLUMN IF NOT EXISTS origination TEXT NOT NULL DEFAULT '';

DO $$
BEGIN
    IF to_regclass('voip_rates') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM pg_constraint
           WHERE conrelid = 'voip_rates'::regclass AND conname = 'voip_rates_origination_digits'
       ) THEN
        ALTER TABLE voip_rates
            ADD CONSTRAINT voip_rates_origination_digits
            CHECK (origination ~ '^[0-9,]*$') NOT VALID;
    END IF;
END $$;

-- Swap the primary key only if it is still the two-column one.
DO $$
DECLARE
    pk_cols INT;
BEGIN
    IF to_regclass('voip_rates') IS NULL THEN
        RETURN;
    END IF;
    SELECT array_length(conkey, 1) INTO pk_cols
    FROM pg_constraint
    WHERE conrelid = 'voip_rates'::regclass AND contype = 'p';
    IF pk_cols = 2 THEN
        ALTER TABLE voip_rates DROP CONSTRAINT voip_rates_pkey;
        ALTER TABLE voip_rates ADD PRIMARY KEY (provider, prefix, origination);
    END IF;
END $$;
