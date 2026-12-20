-- WS 3.1: remaining referential integrity constraints and hot-path indexes.
-- Added NOT VALID so existing deployments retain history while all new rows
-- are enforced by the database.

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'movements_counterpart_fk' AND conrelid = 'movements'::regclass) THEN
        ALTER TABLE movements ADD CONSTRAINT movements_counterpart_fk
            FOREIGN KEY (counterpart_movement_id) REFERENCES movements (id) DEFERRABLE INITIALLY DEFERRED NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'operations_tenant_fk' AND conrelid = 'operations'::regclass) THEN
        ALTER TABLE operations ADD CONSTRAINT operations_tenant_fk
            FOREIGN KEY (tenant_key) REFERENCES tenants (tenant_key) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'event_outbox_tenant_fk' AND conrelid = 'event_outbox'::regclass) THEN
        ALTER TABLE event_outbox ADD CONSTRAINT event_outbox_tenant_fk
            FOREIGN KEY (tenant_key) REFERENCES tenants (tenant_key) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'payments_reservation_fk' AND conrelid = 'payments'::regclass) THEN
        ALTER TABLE payments ADD CONSTRAINT payments_reservation_fk
            FOREIGN KEY (reservation_movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'payment_events_schedule_fk' AND conrelid = 'payment_events'::regclass) THEN
        ALTER TABLE payment_events ADD CONSTRAINT payment_events_schedule_fk
            FOREIGN KEY (schedule_id) REFERENCES payment_schedules (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'dispute_events_movement_fk' AND conrelid = 'dispute_events'::regclass) THEN
        ALTER TABLE dispute_events ADD CONSTRAINT dispute_events_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'reimbursement_claims_paid_fk' AND conrelid = 'reimbursement_claims'::regclass) THEN
        ALTER TABLE reimbursement_claims ADD CONSTRAINT reimbursement_claims_paid_fk
            FOREIGN KEY (paid_movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'interest_postings_movement_fk' AND conrelid = 'interest_postings'::regclass) THEN
        ALTER TABLE interest_postings ADD CONSTRAINT interest_postings_movement_fk
            FOREIGN KEY (movement_id) REFERENCES movements (id) NOT VALID;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS movements_reference_idx
    ON movements (reference) WHERE reference IS NOT NULL;
CREATE INDEX IF NOT EXISTS payments_beneficiary_status_idx
    ON payments (beneficiary_id, status);
CREATE INDEX IF NOT EXISTS payments_pending_expected_idx
    ON payments (status, expected_by) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS payment_schedules_due_idx
    ON payment_schedules (status, next_run_date) WHERE status = 'active';
CREATE INDEX IF NOT EXISTS screening_decisions_beneficiary_idx
    ON screening_decisions (beneficiary_id);
CREATE INDEX IF NOT EXISTS screening_decisions_account_idx
    ON screening_decisions (account_id);
CREATE INDEX IF NOT EXISTS fee_policies_lookup_idx
    ON fee_policies (tenant_key, product_code, effective_from DESC, id DESC);
CREATE INDEX IF NOT EXISTS customer_limits_lookup_idx
    ON customer_limits (tenant_key, customer_id, scope, effective_from DESC, id DESC);
