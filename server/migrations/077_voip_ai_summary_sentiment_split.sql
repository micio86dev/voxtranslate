-- 077 — summary and sentiment become two choices instead of one.
--
-- `ai_analysis_enabled` stays: it is now the OR of the two, so anything that reads it keeps
-- working. The per-call columns record which half THIS call was promised, because the
-- sweep that runs the analysis fires long after the request that chose it is gone.
--
-- Idempotent on purpose (see CLAUDE.md): a column that already exists is left alone, and
-- every ALTER is guarded by `to_regclass` so a drifted schema cannot take boot down.

DO $$
BEGIN
    IF to_regclass('voip_org_settings') IS NOT NULL THEN
        ALTER TABLE voip_org_settings
            ADD COLUMN IF NOT EXISTS ai_summary_enabled   BOOLEAN NOT NULL DEFAULT FALSE,
            ADD COLUMN IF NOT EXISTS ai_sentiment_enabled BOOLEAN NOT NULL DEFAULT FALSE;

        -- An org that had switched analysis on had both halves; keep it that way. Runs
        -- only while both new flags are still at their default, so a re-run never undoes a
        -- later choice.
        UPDATE voip_org_settings
           SET ai_summary_enabled = TRUE, ai_sentiment_enabled = TRUE
         WHERE ai_analysis_enabled AND NOT ai_summary_enabled AND NOT ai_sentiment_enabled;
    END IF;

    IF to_regclass('voip_calls') IS NOT NULL THEN
        -- Existing calls keep both halves: that is what they were promised and what the
        -- sweep did.
        ALTER TABLE voip_calls
            ADD COLUMN IF NOT EXISTS ai_summary_requested   BOOLEAN NOT NULL DEFAULT TRUE,
            ADD COLUMN IF NOT EXISTS ai_sentiment_requested BOOLEAN NOT NULL DEFAULT TRUE;
    END IF;
END $$;
