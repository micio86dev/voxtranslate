-- 080 — when the recipient pressed the key, and how fast we stopped talking over them.
--
-- `consent_received_at` is our own clock, read after the prompt had already been stopped. The
-- keypress itself has a time of its own, stamped by the carrier, and that is the one an audit
-- asks about.
DO $$
BEGIN
    IF to_regclass('voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls
            ADD COLUMN IF NOT EXISTS consent_key_pressed_at  TIMESTAMPTZ,
            -- Our request to stop the announcement until the carrier acknowledged it. Not the
            -- moment the sound stopped at the far end, which nobody but the listener knows.
            ADD COLUMN IF NOT EXISTS consent_stop_ms         INTEGER,
            -- From the keypress to our hearing about it.
            ADD COLUMN IF NOT EXISTS consent_key_delay_ms    INTEGER;
    END IF;
END $$;
