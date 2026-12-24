-- ---------------------------------------------------------------------------
-- 0010: Ledger hash-chain tip MAC (H-1) & tenant Row-Level Security (H-6).
-- ---------------------------------------------------------------------------

-- H-1: track per-(account_id, currency) `tip_mac` on `balances` so each new
-- movement's `row_mac` cryptographically chains from the previous movement's
-- `row_mac` (`prev_mac`), detecting forged reordering or truncation.
ALTER TABLE balances
    ADD COLUMN IF NOT EXISTS tip_mac BYTEA;

-- H-6: defense-in-depth PostgreSQL Row-Level Security (RLS) on key
-- tenant-scoped tables. When `app.tenant_key` is set via
-- `SET LOCAL app.tenant_key = '...'`, queries are restricted to that tenant.
-- When unset/empty (e.g. migration jobs or admin tasks), owner/unscoped access
-- continues to work; production runtime should use `corebank_app` (see
-- `backend/scripts/setup_db_roles.sql`) and always set `app.tenant_key`.
DO $$
DECLARE
    tbl TEXT;
    tenant_tables TEXT[] := ARRAY[
        'products',
        'tenant_disclosures',
        'tenant_change_authority',
        'tenant_change_requests',
        'fx_rates',
        'fx_pricing_policies',
        'payment_configs',
        'funding_positions',
        'customer_limits',
        'fraud_control_settings',
        'dispute_clock_settings',
        'reimbursement_markets',
        'reimbursement_claims',
        'dormancy_settings',
        'fee_policies',
        'operations',
        'event_outbox'
    ];
BEGIN
    FOREACH tbl IN ARRAY tenant_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                NULLIF(current_setting(''app.tenant_key'', true), '''') IS NULL
                OR tenant_key = current_setting(''app.tenant_key'', true)
            ) WITH CHECK (
                NULLIF(current_setting(''app.tenant_key'', true), '''') IS NULL
                OR tenant_key = current_setting(''app.tenant_key'', true)
            )',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;
END $$;
