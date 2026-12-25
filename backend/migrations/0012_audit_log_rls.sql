-- ---------------------------------------------------------------------------
-- 0012: Fail-closed tenant RLS on `audit_log` (H-2 Round 3).
-- ---------------------------------------------------------------------------
-- `audit_log` already carries first-class `tenant_key` and `account_id`
-- columns (see canonical schema.sql). Enable fail-closed RLS for non-owner
-- runtime roles (`corebank_app`) while leaving table owners
-- (`corebank_migrator`) unrestricted because `FORCE ROW LEVEL SECURITY` is
-- intentionally not enabled.

ALTER TABLE audit_log ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS audit_log_tenant_isolation ON audit_log;
CREATE POLICY audit_log_tenant_isolation ON audit_log
    USING (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    )
    WITH CHECK (
        tenant_key = NULLIF(current_setting('app.tenant_key', true), '')
    );
