-- ---------------------------------------------------------------------------
-- 0015: Hot-path indexes for Back Office queues and cursor pagination
--       (`BE-103`, `docs/back-office-openapi.yaml`).
-- ---------------------------------------------------------------------------

CREATE INDEX IF NOT EXISTS accounts_status_opened_id_idx
    ON accounts (status, opened_on, id DESC);

CREATE INDEX IF NOT EXISTS payments_tenant_status_submitted_id_idx
    ON payments (tenant_key, status, submitted_at, id DESC);

CREATE INDEX IF NOT EXISTS screening_decisions_queue_idx
    ON screening_decisions (decision, origin, created_at, id DESC);

CREATE INDEX IF NOT EXISTS hold_details_status_expires_idx
    ON hold_details (status, expires_at, id DESC);

CREATE INDEX IF NOT EXISTS audit_log_tenant_id_desc_idx
    ON audit_log (tenant_key, id DESC);
