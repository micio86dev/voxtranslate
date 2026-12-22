-- 078 — each half of a phone call's AI analysis gets its own state, and an end.
--
-- One stamp on the call (`ai_analysis_enqueued_at`) covered both the summary and the
-- sentiment, and it could not say "running", "died half way" or "this half is done". So a
-- job killed by a deploy stayed "being generated" for ever, and retrying one failed half ran
-- (and charged for) the other half again.
--
-- waiting → running → ready | failed. `failed` keeps its reason; attempts are bounded by the
-- sweep (`voip::analysis`).

CREATE TABLE IF NOT EXISTS voip_ai_tasks (
    call_id         UUID NOT NULL REFERENCES voip_calls(id) ON DELETE CASCADE,
    feature         TEXT NOT NULL CHECK (feature IN ('report', 'sentiment')),
    status          TEXT NOT NULL DEFAULT 'waiting'
                    CHECK (status IN ('waiting', 'running', 'ready', 'failed')),
    error           TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at      TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (call_id, feature)
);
CREATE INDEX IF NOT EXISTS idx_voip_ai_tasks_open
    ON voip_ai_tasks (next_attempt_at) WHERE status IN ('waiting', 'running');
ALTER TABLE voip_ai_tasks ENABLE ROW LEVEL SECURITY;

-- History. A half whose result exists is ready; anything else on a finished call is failed
-- with the best reason we have. Deliberately never `waiting`: this migration must not start
-- charging anybody for calls they have forgotten about. They can press Retry.
INSERT INTO voip_ai_tasks (call_id, feature, status, error)
SELECT c.id, f.feature,
       CASE WHEN f.done THEN 'ready' ELSE 'failed' END,
       CASE WHEN f.done THEN NULL
            WHEN c.ai_analysis_error IS NOT NULL THEN c.ai_analysis_error
            WHEN NOT EXISTS (SELECT 1 FROM transcript_events te
                              WHERE te.session_id = c.session_id AND te.event_type = 'speech')
                 THEN 'no_transcript'
            ELSE 'interrupted' END
  FROM voip_calls c
 CROSS JOIN LATERAL (VALUES
    ('report', c.ai_summary_requested,
     EXISTS (SELECT 1 FROM session_reports r WHERE r.session_id = c.session_id)),
    ('sentiment', c.ai_sentiment_requested,
     EXISTS (SELECT 1 FROM session_sentiments s WHERE s.session_id = c.session_id))
 ) AS f(feature, wanted, done)
 WHERE c.ai_analysis_requested AND f.wanted
   AND c.status IN ('completed', 'failed')
ON CONFLICT (call_id, feature) DO NOTHING;
