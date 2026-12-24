-- ---------------------------------------------------------------------------
-- 0011: Fail-closed tenant RLS & core account/ledger table coverage (H-2).
-- ---------------------------------------------------------------------------
-- Tightens the 17 direct `tenant_key` RLS policies from migration 0010 so that
-- non-owner roles (e.g. `corebank_app`) fail closed when `app.tenant_key` is
-- unset or empty. Table owners (`corebank_migrator`) continue to bypass RLS
-- because `FORCE ROW LEVEL SECURITY` is intentionally not enabled.
--
-- Also extends RLS coverage to core account and ledger tables lacking a direct
-- `tenant_key` column by joining through `accounts` -> `products.tenant_key`.
-- (`audit_log` does not carry `account_id` or `tenant_key` yet and is deferred
-- until a tenant column is added.)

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
    account_scoped_tables TEXT[] := ARRAY[
        'account_owners',
        'balances',
        'movements',
        'beneficiaries',
        'payments',
        'account_mandates',
        'hold_details',
        'disputes'
    ];
BEGIN
    FOREACH tbl IN ARRAY tenant_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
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

    ALTER TABLE accounts ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS accounts_tenant_isolation ON accounts;
    CREATE POLICY accounts_tenant_isolation ON accounts
        USING (
            EXISTS (
                SELECT 1 FROM products p
                WHERE p.id = accounts.product_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1 FROM products p
                WHERE p.id = accounts.product_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    FOREACH tbl IN ARRAY account_scoped_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = %I.account_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;
END $$;
