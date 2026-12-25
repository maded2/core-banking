-- ---------------------------------------------------------------------------
-- H-6 / M-1: Least-privilege PostgreSQL role separation for core-banking.
--
-- Run as a PostgreSQL superuser / RDS master during environment bootstrap.
-- In production, run all schema migrations exclusively as `corebank_migrator`
-- (and runtime API/workers exclusively as `corebank_app`) so that tables and
-- sequences are owned by `corebank_migrator` rather than `corebank_app`.
-- If migrating an existing database originally created by another role, run
-- `REASSIGN OWNED BY <old_owner> TO corebank_migrator;` (or `ALTER TABLE ...
-- OWNER TO corebank_migrator;`) as a superuser after verifying permissions.
-- ---------------------------------------------------------------------------

-- 1. Migration / DDL owner role (used only by dedicated migration jobs).
-- Passwords are set separately via ALTER ROLE ... PASSWORD :'var' in
-- bootstrap_db_security.sh (or from your secrets manager) to avoid shell/sed escaping bugs.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'corebank_migrator') THEN
        CREATE ROLE corebank_migrator NOLOGIN
            NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
    END IF;
END $$;

-- 2. Runtime application role (no DDL, no TRIGGER disable, no TRUNCATE).
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'corebank_app') THEN
        CREATE ROLE corebank_app NOLOGIN
            NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
    END IF;
END $$;

-- 3. Cross-tenant background worker role (for `outbox_relay` and `scheduler`).
-- Uses `BYPASSRLS` strictly for cross-tenant polling/advisory-lock jobs while
-- remaining NOSUPERUSER, NOCREATEDB, NOCREATEROLE, and without DELETE/TRUNCATE.
-- Keep public API pods strictly on `corebank_app` (fail-closed RLS).
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'corebank_worker') THEN
        CREATE ROLE corebank_worker NOLOGIN
            NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT BYPASSRLS;
    END IF;
END $$;

-- Database & schema privileges
GRANT USAGE ON SCHEMA public TO corebank_app;
GRANT USAGE ON SCHEMA public TO corebank_worker;
GRANT ALL PRIVILEGES ON SCHEMA public TO corebank_migrator;

-- Default privileges for future tables created by corebank_migrator
ALTER DEFAULT PRIVILEGES FOR ROLE corebank_migrator IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE ON TABLES TO corebank_app;
ALTER DEFAULT PRIVILEGES FOR ROLE corebank_migrator IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO corebank_app;
ALTER DEFAULT PRIVILEGES FOR ROLE corebank_migrator IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE ON TABLES TO corebank_worker;
ALTER DEFAULT PRIVILEGES FOR ROLE corebank_migrator IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO corebank_worker;

-- Existing tables: grant only SELECT, INSERT, UPDATE (never DELETE or TRUNCATE)
GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA public TO corebank_app;
REVOKE DELETE, TRUNCATE, REFERENCES, TRIGGER ON ALL TABLES IN SCHEMA public FROM corebank_app;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO corebank_app;

GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA public TO corebank_worker;
REVOKE DELETE, TRUNCATE, REFERENCES, TRIGGER ON ALL TABLES IN SCHEMA public FROM corebank_worker;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO corebank_worker;

-- Strictly append-only tables: revoke UPDATE as well where not needed
REVOKE UPDATE ON
    audit_log,
    interest_terms,
    customer_limits,
    screening_overrides,
    dispute_events,
    fee_policies,
    migration_history,
    migration_documents,
    migration_exceptions,
    tenant_disclosures,
    tenant_change_approvals,
    interest_accruals,
    interest_postings,
    interest_adjustments
FROM corebank_app, corebank_worker;
