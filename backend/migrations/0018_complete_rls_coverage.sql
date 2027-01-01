-- ---------------------------------------------------------------------------
-- 0018: Complete fail-closed Row-Level Security coverage across remaining
--       tenant- and account-scoped domain tables (58/59 tables; only global
--       dictionary `scheme_status_mappings` is non-tenant).
-- ---------------------------------------------------------------------------

DO $$
DECLARE
    tbl TEXT;
    direct_tenant_tables TEXT[] := ARRAY[
        'tenants',
        'interest_terms',
        'migration_tolerance_settings'
    ];
    direct_account_tables TEXT[] := ARRAY[
        'suspense',
        'payment_schedules',
        'payment_batches',
        'approval_requests',
        'account_freezes',
        'dormancy_notices',
        'interest_accruals',
        'interest_postings',
        'interest_adjustments'
    ];
    migration_batch_tables TEXT[] := ARRAY[
        'migration_openings',
        'migration_open_items',
        'migration_shadows',
        'migration_history',
        'migration_documents',
        'migration_control_totals',
        'migration_exceptions'
    ];
    dispute_child_tables TEXT[] := ARRAY[
        'dispute_deadlines',
        'dispute_events'
    ];
BEGIN
    -- 1. Direct `tenant_key` tables
    FOREACH tbl IN ARRAY direct_tenant_tables LOOP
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

    -- 2. `migration_batches` (`tenant` column)
    ALTER TABLE migration_batches ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS migration_batches_tenant_isolation ON migration_batches;
    CREATE POLICY migration_batches_tenant_isolation ON migration_batches
        USING (
            tenant = NULLIF(current_setting('app.tenant_key', true), '')
        )
        WITH CHECK (
            tenant = NULLIF(current_setting('app.tenant_key', true), '')
        );

    -- 3. Direct `account_id` tables
    FOREACH tbl IN ARRAY direct_account_tables LOOP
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

    -- 4. `fx_quotes` (`account_id` + optional `credit_account`)
    ALTER TABLE fx_quotes ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS fx_quotes_tenant_isolation ON fx_quotes;
    CREATE POLICY fx_quotes_tenant_isolation ON fx_quotes
        USING (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = fx_quotes.account_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND (
                fx_quotes.credit_account IS NULL
                OR EXISTS (
                    SELECT 1
                    FROM accounts ca
                    JOIN products cp ON cp.id = ca.product_id
                    WHERE ca.id = fx_quotes.credit_account
                      AND cp.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = fx_quotes.account_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND (
                fx_quotes.credit_account IS NULL
                OR EXISTS (
                    SELECT 1
                    FROM accounts ca
                    JOIN products cp ON cp.id = ca.product_id
                    WHERE ca.id = fx_quotes.credit_account
                      AND cp.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    -- 5. Migration batch child tables (`batch_id -> migration_batches.tenant`)
    FOREACH tbl IN ARRAY migration_batch_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM migration_batches mb
                    WHERE mb.id = %I.batch_id
                      AND mb.tenant = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM migration_batches mb
                    WHERE mb.id = %I.batch_id
                      AND mb.tenant = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;

    -- 6. Dispute child tables (`dispute_id -> disputes -> accounts -> products`)
    FOREACH tbl IN ARRAY dispute_child_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (
                EXISTS (
                    SELECT 1
                    FROM disputes d
                    JOIN accounts a ON a.id = d.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE d.id = %I.dispute_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            ) WITH CHECK (
                EXISTS (
                    SELECT 1
                    FROM disputes d
                    JOIN accounts a ON a.id = d.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE d.id = %I.dispute_id
                      AND p.tenant_key = NULLIF(current_setting(''app.tenant_key'', true), '''')
                )
            )',
            tbl || '_tenant_isolation',
            tbl,
            tbl,
            tbl
        );
    END LOOP;

    -- 7. `tenant_change_approvals` (`request_id -> tenant_change_requests.tenant_key`)
    ALTER TABLE tenant_change_approvals ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS tenant_change_approvals_tenant_isolation ON tenant_change_approvals;
    CREATE POLICY tenant_change_approvals_tenant_isolation ON tenant_change_approvals
        USING (
            EXISTS (
                SELECT 1
                FROM tenant_change_requests r
                WHERE r.id = tenant_change_approvals.request_id
                  AND r.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM tenant_change_requests r
                WHERE r.id = tenant_change_approvals.request_id
                  AND r.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    -- 8. `ownership_relationships` (`from_account` and `to_account`)
    ALTER TABLE ownership_relationships ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS ownership_relationships_tenant_isolation ON ownership_relationships;
    CREATE POLICY ownership_relationships_tenant_isolation ON ownership_relationships
        USING (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = ownership_relationships.from_account
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND EXISTS (
                SELECT 1
                FROM accounts a2
                JOIN products p2 ON p2.id = a2.product_id
                WHERE a2.id = ownership_relationships.to_account
                  AND p2.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM accounts a
                JOIN products p ON p.id = a.product_id
                WHERE a.id = ownership_relationships.from_account
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
            AND EXISTS (
                SELECT 1
                FROM accounts a2
                JOIN products p2 ON p2.id = a2.product_id
                WHERE a2.id = ownership_relationships.to_account
                  AND p2.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    -- 9. `payment_events` (`payment_id` or `schedule_id`)
    ALTER TABLE payment_events ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS payment_events_tenant_isolation ON payment_events;
    CREATE POLICY payment_events_tenant_isolation ON payment_events
        USING (
            (
                payment_events.payment_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payments pay
                    WHERE pay.id = payment_events.payment_id
                      AND pay.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                payment_events.schedule_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payment_schedules ps
                    JOIN accounts a ON a.id = ps.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE ps.id = payment_events.schedule_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            (
                payment_events.payment_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payments pay
                    WHERE pay.id = payment_events.payment_id
                      AND pay.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                payment_events.schedule_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM payment_schedules ps
                    JOIN accounts a ON a.id = ps.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE ps.id = payment_events.schedule_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    -- 10. `schedule_runs` (`schedule_id -> payment_schedules -> accounts -> products`)
    ALTER TABLE schedule_runs ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS schedule_runs_tenant_isolation ON schedule_runs;
    CREATE POLICY schedule_runs_tenant_isolation ON schedule_runs
        USING (
            EXISTS (
                SELECT 1
                FROM payment_schedules ps
                JOIN accounts a ON a.id = ps.account_id
                JOIN products p ON p.id = a.product_id
                WHERE ps.id = schedule_runs.schedule_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM payment_schedules ps
                JOIN accounts a ON a.id = ps.account_id
                JOIN products p ON p.id = a.product_id
                WHERE ps.id = schedule_runs.schedule_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    -- 11. `payment_batch_items` (`batch_id -> payment_batches -> accounts -> products`)
    ALTER TABLE payment_batch_items ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS payment_batch_items_tenant_isolation ON payment_batch_items;
    CREATE POLICY payment_batch_items_tenant_isolation ON payment_batch_items
        USING (
            EXISTS (
                SELECT 1
                FROM payment_batches pb
                JOIN accounts a ON a.id = pb.account_id
                JOIN products p ON p.id = a.product_id
                WHERE pb.id = payment_batch_items.batch_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM payment_batches pb
                JOIN accounts a ON a.id = pb.account_id
                JOIN products p ON p.id = a.product_id
                WHERE pb.id = payment_batch_items.batch_id
                  AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );

    -- 12. `screening_decisions` (`account_id` or `beneficiary_id`)
    ALTER TABLE screening_decisions ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS screening_decisions_tenant_isolation ON screening_decisions;
    CREATE POLICY screening_decisions_tenant_isolation ON screening_decisions
        USING (
            (
                screening_decisions.account_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = screening_decisions.account_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                screening_decisions.beneficiary_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM beneficiaries b
                    JOIN accounts a ON a.id = b.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE b.id = screening_decisions.beneficiary_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        )
        WITH CHECK (
            (
                screening_decisions.account_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM accounts a
                    JOIN products p ON p.id = a.product_id
                    WHERE a.id = screening_decisions.account_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
            OR (
                screening_decisions.beneficiary_id IS NOT NULL
                AND EXISTS (
                    SELECT 1
                    FROM beneficiaries b
                    JOIN accounts a ON a.id = b.account_id
                    JOIN products p ON p.id = a.product_id
                    WHERE b.id = screening_decisions.beneficiary_id
                      AND p.tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
                )
            )
        );

    -- 13. `screening_overrides` (`decision_id -> screening_decisions`)
    ALTER TABLE screening_overrides ENABLE ROW LEVEL SECURITY;
    DROP POLICY IF EXISTS screening_overrides_tenant_isolation ON screening_overrides;
    CREATE POLICY screening_overrides_tenant_isolation ON screening_overrides
        USING (
            EXISTS (
                SELECT 1
                FROM screening_decisions sd
                LEFT JOIN accounts a ON a.id = sd.account_id
                LEFT JOIN products p ON p.id = a.product_id
                LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id
                LEFT JOIN accounts ab ON ab.id = b.account_id
                LEFT JOIN products pb ON pb.id = ab.product_id
                WHERE sd.id = screening_overrides.decision_id
                  AND COALESCE(p.tenant_key, pb.tenant_key) = NULLIF(current_setting('app.tenant_key', true), '')
            )
        )
        WITH CHECK (
            EXISTS (
                SELECT 1
                FROM screening_decisions sd
                LEFT JOIN accounts a ON a.id = sd.account_id
                LEFT JOIN products p ON p.id = a.product_id
                LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id
                LEFT JOIN accounts ab ON ab.id = b.account_id
                LEFT JOIN products pb ON pb.id = ab.product_id
                WHERE sd.id = screening_overrides.decision_id
                  AND COALESCE(p.tenant_key, pb.tenant_key) = NULLIF(current_setting('app.tenant_key', true), '')
            )
        );
END $$;
