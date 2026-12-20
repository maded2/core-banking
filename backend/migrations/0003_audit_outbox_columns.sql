-- WS 3.1 follow-up: first-class tenant_key / account_id on audit_log
-- and indexed movement_id on event_outbox.

ALTER TABLE audit_log
    ADD COLUMN IF NOT EXISTS tenant_key TEXT,
    ADD COLUMN IF NOT EXISTS account_id UUID;

CREATE INDEX IF NOT EXISTS audit_log_account_time_idx
    ON audit_log (account_id, occurred_at, id) WHERE account_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS audit_log_tenant_time_idx
    ON audit_log (tenant_key, occurred_at, id) WHERE tenant_key IS NOT NULL;

ALTER TABLE event_outbox
    ADD COLUMN IF NOT EXISTS movement_id UUID;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'event_outbox_movement_fk'
          AND conrelid = 'event_outbox'::regclass
    ) THEN
        ALTER TABLE event_outbox
            ADD CONSTRAINT event_outbox_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS event_outbox_movement_idx
    ON event_outbox (movement_id) WHERE movement_id IS NOT NULL;
