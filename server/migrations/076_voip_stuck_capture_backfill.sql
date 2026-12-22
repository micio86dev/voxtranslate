-- 076 — give calls stuck in a transient capture state a terminal one.
--
-- Before 073 a call whose transcript never completed stayed `live` forever, and its page said
-- "generating" for ever. Anything that ENDED more than an hour ago and is still `live` will
-- never finish: say so, with a reason the dashboard can name, instead of leaving a promise
-- nobody will keep. Only transient states are touched; `ready`, `none` and `failed` rows,
-- and any row that already carries a reason, are left alone.
--
-- Idempotent: after the first run no matching row remains, so a second run changes nothing.

DO $$
BEGIN
    IF to_regclass('public.voip_calls') IS NOT NULL THEN
        UPDATE voip_calls
           SET transcription_status = 'failed',
               transcription_reason = COALESCE(transcription_reason, 'irrecoverable_historic'),
               updated_at = now()
         WHERE transcription_status = 'live'
           AND ended_at IS NOT NULL
           AND ended_at < now() - interval '1 hour';
    END IF;
END $$;
