-- 084 — what a call to one of our numbers belongs to, and what is kept of it.
-- Off by default: a caller did not choose to be recorded, and neither has the owner yet.
DO $$
BEGIN
    IF to_regclass('voip_number_routing') IS NOT NULL THEN
        ALTER TABLE voip_number_routing
            ADD COLUMN IF NOT EXISTS project_id     UUID,
            ADD COLUMN IF NOT EXISTS record         BOOLEAN NOT NULL DEFAULT FALSE,
            ADD COLUMN IF NOT EXISTS transcribe     BOOLEAN NOT NULL DEFAULT FALSE,
            ADD COLUMN IF NOT EXISTS consent_policy TEXT NOT NULL DEFAULT 'press_key';
        IF to_regclass('projects') IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM pg_constraint WHERE conname = 'voip_number_routing_project_fkey') THEN
            ALTER TABLE voip_number_routing ADD CONSTRAINT voip_number_routing_project_fkey
                FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE SET NULL NOT VALID;
        END IF;
        IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'voip_number_routing_consent_check') THEN
            ALTER TABLE voip_number_routing ADD CONSTRAINT voip_number_routing_consent_check
                CHECK (consent_policy IN ('notice_only', 'press_key')) NOT VALID;
        END IF;
    END IF;
END $$;
