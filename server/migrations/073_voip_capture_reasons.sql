-- 073 — why a capture is off, and how an AI analysis went.
--
-- Additive and idempotent. Every new column is nullable: a call that predates the column
-- reads as "reason not recorded", never as a wrong reason.
--
-- *_reason  Written at dial time when a capture the product offers is NOT happening, so the
--           call detail can say why ("not requested", "turned off for your organisation",
--           "turned off on this deployment") instead of showing nothing. Before this, a
--           missing recording and a failed one looked identical: a hidden section.
-- ai_*      The analysis job's own bookkeeping. `ai_analysis_enqueued_at` was set before the
--           job was claimed, so a job that died there read as "queued" for ever; attempts and
--           an error make a failure visible and bound the retries.

DO $$
BEGIN
    IF to_regclass('public.voip_calls') IS NOT NULL THEN
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS recording_reason TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS transcription_reason TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS ai_analysis_reason TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS ai_analysis_attempts INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS ai_analysis_error TEXT;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS ai_analysis_last_attempt_at TIMESTAMPTZ;
        ALTER TABLE voip_calls ADD COLUMN IF NOT EXISTS recording_error TEXT;
    END IF;
END $$;

-- A recorded conversation with no end date is a liability that grows for ever, so a NEW
-- organisation's window now starts at 90 days. It is a column default, not a rule in the
-- sweep: the value is visible in the settings, an admin can change it, and an organisation
-- that already exists keeps exactly what it has (NULL = no window, so nothing is deleted on
-- a schedule its owner never saw). No backfill, on purpose.
DO $$
BEGIN
    IF to_regclass('public.voip_org_settings') IS NOT NULL THEN
        ALTER TABLE voip_org_settings ALTER COLUMN recording_retention_days SET DEFAULT 90;
    END IF;
END $$;
