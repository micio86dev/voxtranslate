-- 075 — Enhanced (voice cloning, client-direct) is meetings-only; it cannot carry a phone leg.
--
-- An organisation that stored it as its phone default had that choice SET ASIDE at dial time
-- (`for_phone` → `ignored_default`), so its calls were quietly priced and run on the
-- deployment default. This makes that explicit instead: the stored default becomes Standard,
-- the old value is kept in `default_engine_migrated_from`, and the settings page and the
-- dialer show a notice until an admin dismisses it (`default_engine_notice_seen_at`).
--
-- Standard, never Premium: the migration must not raise anybody's per-minute price. Calls
-- already made keep their own `engine_id`; nothing in `voip_calls` is touched.
--
-- Additive and idempotent. Re-running changes nothing: after the first run no row still
-- carries `cartesia`, and the columns already exist.

DO $$
BEGIN
    IF to_regclass('public.voip_org_settings') IS NOT NULL THEN
        ALTER TABLE voip_org_settings
            ADD COLUMN IF NOT EXISTS default_engine_migrated_from TEXT,
            ADD COLUMN IF NOT EXISTS default_engine_notice_seen_at TIMESTAMPTZ;

        UPDATE voip_org_settings
           SET default_engine_migrated_from = default_engine_id,
               default_engine_id = 'standard',
               default_engine_notice_seen_at = NULL
         WHERE default_engine_id = 'cartesia';
    END IF;
END $$;
