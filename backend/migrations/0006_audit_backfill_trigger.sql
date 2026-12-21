-- T1: backfill audit_log.account_id / audit_log.tenant_key on INSERT.
--
-- Many services still write audit rows with a raw INSERT that sets only
-- actor / action / entity_type / entity_id / detail. This trigger derives
-- account_id from the referenced entity and tenant_key from the account's
-- product, so the per-account trail is readable from the indexed columns
-- (audit_log_account_time_idx / audit_log_tenant_time_idx) instead of a
-- JSONB scan. Rows that already set the columns (written through
-- `audit::record`) are left untouched.
--
-- The derivation is best-effort and NEVER raises: a malformed entity_id
-- leaves the column NULL (the pre-trigger behaviour) rather than aborting
-- the enclosing money transaction. The uuid cast is funnelled through
-- `corebank_try_uuid`, which returns NULL instead of raising.

CREATE OR REPLACE FUNCTION corebank_try_uuid(t text) RETURNS uuid AS $$
BEGIN
    RETURN t::uuid;
EXCEPTION
    WHEN OTHERS THEN
        RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION corebank_backfill_audit_columns() RETURNS trigger AS $$
BEGIN
    -- Derive account_id from the referenced entity, when not already set.
    IF NEW.account_id IS NULL THEN
        CASE NEW.entity_type
            WHEN 'account' THEN
                NEW.account_id := corebank_try_uuid(NEW.entity_id);
            WHEN 'movement' THEN
                SELECT account_id INTO NEW.account_id
                FROM movements WHERE id = corebank_try_uuid(NEW.entity_id);
            WHEN 'payment' THEN
                SELECT account_id INTO NEW.account_id
                FROM payments WHERE id = corebank_try_uuid(NEW.entity_id);
            WHEN 'dispute' THEN
                SELECT account_id INTO NEW.account_id
                FROM disputes WHERE id = corebank_try_uuid(NEW.entity_id);
            ELSE
                NULL;
        END CASE;
    END IF;

    -- Derive tenant_key from the account's product tenant, when not set.
    IF NEW.tenant_key IS NULL AND NEW.account_id IS NOT NULL THEN
        SELECT p.tenant_key INTO NEW.tenant_key
        FROM accounts a
        JOIN products p ON p.id = a.product_id
        WHERE a.id = NEW.account_id;
    END IF;

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS audit_log_backfill_columns ON audit_log;
CREATE TRIGGER audit_log_backfill_columns
    BEFORE INSERT ON audit_log
    FOR EACH ROW EXECUTE FUNCTION corebank_backfill_audit_columns();
