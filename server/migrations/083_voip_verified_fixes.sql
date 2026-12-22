-- 083 — corrections to 078 and 079 found by an independent check before release.
DO $$
BEGIN
    -- Automatic summaries were generated, CHARGED, and lost at the insert. 078 called them
    -- `interrupted`, which offers a retry — and the retry would charge for them again.
    IF to_regclass('voip_ai_tasks') IS NOT NULL THEN
        UPDATE voip_ai_tasks t
           SET error = 'result_not_saved', updated_at = now()
          FROM voip_calls c
         WHERE c.id = t.call_id AND t.status = 'failed' AND t.error <> 'result_not_saved'
           AND EXISTS (SELECT 1 FROM credit_transactions ct
                        WHERE ct.session_id = c.session_id
                          AND ct.feature = 'ai_' || t.feature);
    END IF;
END $$;

-- Every browser that joins a phone room is checked against its call.
CREATE INDEX IF NOT EXISTS idx_call_sessions_phone_room
    ON call_sessions (room) WHERE kind = 'phone';
