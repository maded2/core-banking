-- ---------------------------------------------------------------------------
-- 0013: Denormalize `tenant_key` for direct RLS on core hot-path tables
--       (`balances`, `movements`, `payments`) & index `audit_log` JSONB
--       account lookup (P2-3, P1-2).
-- ---------------------------------------------------------------------------
-- Replaces join-based `EXISTS (SELECT 1 FROM accounts a JOIN products p ...)`
-- RLS policies on the highest-volume tables with a direct indexed column check:
--   `tenant_key = NULLIF(current_setting('app.tenant_key', true), '')`.
--
-- A `BEFORE INSERT` trigger auto-populates `NEW.tenant_key` from
-- `accounts -> products.tenant_key` whenever omitted so existing writers
-- remain compatible and cross-tenant spoofing on insert is prevented.

ALTER TABLE balances ADD COLUMN IF NOT EXISTS tenant_key TEXT;
ALTER TABLE movements ADD COLUMN IF NOT EXISTS tenant_key TEXT;
ALTER TABLE payments ADD COLUMN IF NOT EXISTS tenant_key TEXT;

UPDATE balances b
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = b.account_id AND b.tenant_key IS NULL;

UPDATE movements m
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = m.account_id AND m.tenant_key IS NULL;

UPDATE payments pay
SET tenant_key = p.tenant_key
FROM accounts a
JOIN products p ON p.id = a.product_id
WHERE a.id = pay.account_id AND pay.tenant_key IS NULL;

CREATE OR REPLACE FUNCTION set_tenant_key_from_account()
RETURNS TRIGGER AS $$
DECLARE
    acct_tenant TEXT;
BEGIN
    SELECT p.tenant_key INTO acct_tenant
    FROM accounts a
    JOIN products p ON p.id = a.product_id
    WHERE a.id = NEW.account_id;

    IF acct_tenant IS NULL THEN
        RAISE EXCEPTION 'cannot resolve tenant_key for account %', NEW.account_id;
    END IF;

    IF NEW.tenant_key IS NOT NULL AND NEW.tenant_key <> acct_tenant THEN
        RAISE EXCEPTION 'tenant_key % does not match account % tenant %',
            NEW.tenant_key, NEW.account_id, acct_tenant;
    END IF;

    NEW.tenant_key := acct_tenant;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS balances_set_tenant_key ON balances;
CREATE TRIGGER balances_set_tenant_key
    BEFORE INSERT ON balances
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

DROP TRIGGER IF EXISTS movements_set_tenant_key ON movements;
CREATE TRIGGER movements_set_tenant_key
    BEFORE INSERT ON movements
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

DROP TRIGGER IF EXISTS payments_set_tenant_key ON payments;
CREATE TRIGGER payments_set_tenant_key
    BEFORE INSERT ON payments
    FOR EACH ROW EXECUTE FUNCTION set_tenant_key_from_account();

CREATE INDEX IF NOT EXISTS balances_tenant_account_idx
    ON balances (tenant_key, account_id);
CREATE INDEX IF NOT EXISTS movements_tenant_account_idx
    ON movements (tenant_key, account_id);
CREATE INDEX IF NOT EXISTS payments_tenant_account_idx
    ON payments (tenant_key, account_id);

-- Replace join-based RLS policies with direct indexed `tenant_key` checks.
DO $$
DECLARE
    tbl TEXT;
    fast_rls_tables TEXT[] := ARRAY['balances', 'movements', 'payments'];
BEGIN
    FOREACH tbl IN ARRAY fast_rls_tables LOOP
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            ) WITH CHECK (
                tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
            )',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;
END $$;

-- P1-2: partial expression index for legacy JSONB fallback in `audit::trail`.
CREATE INDEX IF NOT EXISTS audit_log_detail_account_idx
    ON audit_log ((detail->>'account_id'))
    WHERE detail->>'account_id' IS NOT NULL;
