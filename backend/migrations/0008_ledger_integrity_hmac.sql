-- ---------------------------------------------------------------------------
-- 0008: Tamper-evident ledger data signing (per-(account_id, currency)
-- transactional `chain_seq` + HMAC-SHA256 `row_mac` on `movements`).
-- ---------------------------------------------------------------------------

ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS last_seq BIGINT NOT NULL DEFAULT 0;

ALTER TABLE movements
    ADD COLUMN IF NOT EXISTS chain_seq BIGINT,
    ADD COLUMN IF NOT EXISTS row_mac BYTEA;

CREATE UNIQUE INDEX IF NOT EXISTS movements_account_currency_chain_seq_idx
    ON movements (account_id, currency, chain_seq)
    WHERE chain_seq IS NOT NULL;

-- Freeze `chain_seq` and `row_mac` at insertion in `reject_mutation()`.
CREATE OR REPLACE FUNCTION reject_mutation() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
    END IF;
    -- movements: UPDATE allowed only for status/reason transitions.
    IF TG_TABLE_NAME = 'movements' THEN
        IF NEW.id IS DISTINCT FROM OLD.id
          OR NEW.account_id IS DISTINCT FROM OLD.account_id
          OR NEW.currency IS DISTINCT FROM OLD.currency
          OR NEW.amount IS DISTINCT FROM OLD.amount
          OR NEW.direction IS DISTINCT FROM OLD.direction
          OR NEW.value_date IS DISTINCT FROM OLD.value_date
          OR NEW.booking_date IS DISTINCT FROM OLD.booking_date
          OR NEW.channel IS DISTINCT FROM OLD.channel
          OR NEW.counterparty IS DISTINCT FROM OLD.counterparty
          OR NEW.counterpart_movement_id IS DISTINCT FROM OLD.counterpart_movement_id
          OR NEW.reference IS DISTINCT FROM OLD.reference
          OR NEW.source_of_funds IS DISTINCT FROM OLD.source_of_funds
          OR NEW.ownership_class IS DISTINCT FROM OLD.ownership_class
          OR NEW.recorded_at IS DISTINCT FROM OLD.recorded_at
          OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by
          OR NEW.approved_by IS DISTINCT FROM OLD.approved_by
          OR NEW.chain_seq IS DISTINCT FROM OLD.chain_seq
          OR NEW.row_mac IS DISTINCT FROM OLD.row_mac
        THEN
            RAISE EXCEPTION '% is append-only: only status and reason may change',
                TG_TABLE_NAME;
        END IF;
        IF NEW.status = OLD.status THEN
            IF NEW.reason IS DISTINCT FROM OLD.reason THEN
                RETURN NEW;
            END IF;
            RAISE EXCEPTION 'movements update must change status or reason';
        END IF;
        IF NOT (
            (OLD.status = 'received' AND NEW.status IN ('cleared', 'held', 'failed', 'cancelled'))
            OR (OLD.status = 'held' AND NEW.status IN ('cleared', 'failed', 'cancelled'))
            OR (OLD.status = 'cleared' AND NEW.status = 'reversed')
        ) THEN
            RAISE EXCEPTION 'illegal movement status transition: % -> %',
                OLD.status, NEW.status;
        END IF;
        RETURN NEW;
    ELSIF TG_TABLE_NAME = 'event_outbox' OR TG_TABLE_NAME LIKE 'event_outbox_p%' THEN
        IF OLD.published_at IS NULL
          AND NEW.published_at IS NOT NULL
          AND NEW.seq = OLD.seq
          AND NEW.event_id = OLD.event_id
          AND NEW.tenant_key = OLD.tenant_key
          AND NEW.account_id = OLD.account_id
          AND NEW.currency IS NOT DISTINCT FROM OLD.currency
          AND NEW.event_type = OLD.event_type
          AND NEW.schema_version = OLD.schema_version
          AND NEW.payload = OLD.payload
          AND NEW.created_at = OLD.created_at
          AND NEW.movement_id IS NOT DISTINCT FROM OLD.movement_id
        THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'event_outbox is append-only: only unpublished -> published_at is permitted';
    END IF;
    RAISE EXCEPTION '% is append-only: % not permitted', TG_TABLE_NAME, TG_OP;
END;
$$ LANGUAGE plpgsql;
