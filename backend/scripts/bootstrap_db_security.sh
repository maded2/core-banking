#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# Automate DB role separation (H-6) and verify immutability + RLS controls.
#
# Usage:
#   # Local Docker container (auto-generates ephemeral passwords if unset):
#   ./backend/scripts/bootstrap_db_security.sh --docker cb-postgres --dev
#
#   # Direct psql against a target DATABASE_URL (requires explicit secrets):
#   DATABASE_URL="postgres://admin:pass@host:5432/corebank" \
#   MIGRATOR_PASSWORD="..." \
#   APP_PASSWORD="..." \
#     ./backend/scripts/bootstrap_db_security.sh
# ---------------------------------------------------------------------------
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BACKEND_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
ROLE_SQL="${SCRIPT_DIR}/setup_db_roles.sql"
SCHEMA_SQL="${BACKEND_DIR}/schema.sql"

DOCKER_CONTAINER=""
DEV_MODE=0
APPLY_SCHEMA=0
VERIFY_ONLY=0
TARGET_DB="${POSTGRES_DB:-corebank}"
ADMIN_USER="${POSTGRES_USER:-corebank}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --docker)
      DOCKER_CONTAINER="${2:-}"
      shift 2
      ;;
    --db)
      TARGET_DB="${2:-}"
      shift 2
      ;;
    --admin-user)
      ADMIN_USER="${2:-}"
      shift 2
      ;;
    --apply-schema)
      APPLY_SCHEMA=1
      shift
      ;;
    --dev)
      DEV_MODE=1
      shift
      ;;
    --verify-only)
      VERIFY_ONLY=1
      shift
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

run_psql() {
  local user="$1"
  local db="$2"
  shift 2
  if [[ -n "${DOCKER_CONTAINER}" ]]; then
    docker exec -i "${DOCKER_CONTAINER}" psql -v ON_ERROR_STOP=1 -U "${user}" -d "${db}" "$@"
  else
    psql -v ON_ERROR_STOP=1 -U "${user}" -d "${db}" "$@"
  fi
}

run_admin_sql() {
  if [[ -n "${DOCKER_CONTAINER}" ]]; then
    docker exec -i "${DOCKER_CONTAINER}" psql -v ON_ERROR_STOP=1 -U "${ADMIN_USER}" -d "${TARGET_DB}" "$@"
  else
    if [[ -z "${DATABASE_URL:-}" ]]; then
      echo "DATABASE_URL must be set when not using --docker" >&2
      exit 1
    fi
    psql -v ON_ERROR_STOP=1 "${DATABASE_URL}" "$@"
  fi
}

if [[ -n "${DOCKER_CONTAINER}" ]]; then
  # GATE-04: ensure target verification database exists on a fresh container.
  db_exists="$(
    docker exec -i "${DOCKER_CONTAINER}" psql -t -A -U "${ADMIN_USER}" -d postgres \
      -c "SELECT 1 FROM pg_database WHERE datname = '${TARGET_DB}'" | tr -d '[:space:]'
  )"
  if [[ "${db_exists}" != "1" ]]; then
    echo "==> Creating database ${TARGET_DB} in ${DOCKER_CONTAINER}"
    docker exec -i "${DOCKER_CONTAINER}" psql -v ON_ERROR_STOP=1 -U "${ADMIN_USER}" -d postgres \
      -c "CREATE DATABASE \"${TARGET_DB}\";" > /dev/null
  fi
fi

if [[ "${APPLY_SCHEMA}" -eq 1 ]]; then
  echo "==> Applying canonical schema.sql to ${TARGET_DB}"
  run_admin_sql < "${SCHEMA_SQL}" > /dev/null
fi

if [[ "${VERIFY_ONLY}" -eq 0 ]]; then
  if [[ "${DEV_MODE}" -eq 1 ]]; then
    MIGRATOR_PASSWORD="${MIGRATOR_PASSWORD:-$(openssl rand -hex 24)}"
    APP_PASSWORD="${APP_PASSWORD:-$(openssl rand -hex 24)}"
    WORKER_PASSWORD="${WORKER_PASSWORD:-$(openssl rand -hex 24)}"
  else
    if [[ -z "${MIGRATOR_PASSWORD:-}" || -z "${APP_PASSWORD:-}" || -z "${WORKER_PASSWORD:-}" ]]; then
      echo "MIGRATOR_PASSWORD, APP_PASSWORD, and WORKER_PASSWORD must be set (or pass --dev for ephemeral passwords)" >&2
      exit 1
    fi
  fi

  echo "==> Bootstrapping corebank_migrator, corebank_app, and corebank_worker roles on ${TARGET_DB}"
  run_admin_sql < "${ROLE_SQL}" > /dev/null
  # L-1 / SEC-10: escape SQL single quotes and stream ALTER ROLE over stdin so passwords
  # never appear in process command-line arguments (ps / /proc).
  sql_quote() {
    local s="$1"
    printf "'%s'" "${s//\'/\'\'}"
  }
  {
    printf "ALTER ROLE corebank_migrator WITH LOGIN PASSWORD %s;\n" "$(sql_quote "${MIGRATOR_PASSWORD}")"
    printf "ALTER ROLE corebank_app WITH LOGIN PASSWORD %s;\n" "$(sql_quote "${APP_PASSWORD}")"
    printf "ALTER ROLE corebank_worker WITH LOGIN PASSWORD %s;\n" "$(sql_quote "${WORKER_PASSWORD}")"
  } | run_admin_sql > /dev/null
fi

echo "==> Running automated least-privilege & RLS verification checks"

expect_denied() {
  local label="$1"
  local sql="$2"
  local out=""
  if out="$(printf "%s\n" "${sql}" | run_admin_sql 2>&1)"; then
    echo "FAIL: ${label} (unexpectedly succeeded)" >&2
    exit 1
  fi
  echo "PASS: ${label}"
}

# Run negative privilege checks as corebank_app inside a rolled-back tx.
expect_denied "corebank_app cannot DELETE from movements" \
  "BEGIN; SET LOCAL ROLE corebank_app; DELETE FROM movements WHERE false; ROLLBACK;"

expect_denied "corebank_app cannot TRUNCATE movements" \
  "BEGIN; SET LOCAL ROLE corebank_app; TRUNCATE movements; ROLLBACK;"

expect_denied "corebank_app cannot DISABLE TRIGGER on movements" \
  "BEGIN; SET LOCAL ROLE corebank_app; ALTER TABLE movements DISABLE TRIGGER movements_no_update; ROLLBACK;"

expect_denied "corebank_app cannot UPDATE audit_log" \
  "BEGIN; SET LOCAL ROLE corebank_app; UPDATE audit_log SET reason = 'tampered' WHERE false; ROLLBACK;"

expect_denied "corebank_worker cannot DELETE from movements" \
  "BEGIN; SET LOCAL ROLE corebank_worker; DELETE FROM movements WHERE false; ROLLBACK;"

expect_denied "corebank_worker cannot UPDATE audit_log" \
  "BEGIN; SET LOCAL ROLE corebank_worker; UPDATE audit_log SET reason = 'tampered' WHERE false; ROLLBACK;"

# Verify append-only TRUNCATE trigger fires even for table owner.
expect_denied "movements TRUNCATE blocked by trigger even for owner" \
  "BEGIN; TRUNCATE movements; ROLLBACK;"

# Verify RLS tenant isolation for corebank_app.
rls_count="$(
  run_admin_sql -t -A <<'SQL'
BEGIN;
INSERT INTO tenants (tenant_key, name, actor) VALUES
  ('rls-verify-a', 'RLS A', 'verify'),
  ('rls-verify-b', 'RLS B', 'verify')
ON CONFLICT (tenant_key) DO NOTHING;
INSERT INTO products (id, tenant_key, code, name, eligible_currencies) VALUES
  ('00000000-0000-0000-0000-0000000000a1', 'rls-verify-a', 'RLS_CHK', 'A', ARRAY['USD']),
  ('00000000-0000-0000-0000-0000000000b1', 'rls-verify-b', 'RLS_CHK', 'B', ARRAY['USD'])
ON CONFLICT (tenant_key, code) DO NOTHING;
SET LOCAL ROLE corebank_app;
SET LOCAL app.tenant_key = 'rls-verify-a';
SELECT count(*) FROM products WHERE code = 'RLS_CHK';
ROLLBACK;
SQL
)"
rls_line="$(printf "%s\n" "${rls_count}" | grep -E '^[0-9]+$' | tail -n 1 || true)"
if [[ "${rls_line}" != "1" ]]; then
  echo "FAIL: RLS isolation expected 1 visible row for rls-verify-a, got '${rls_line}'" >&2
  echo "${rls_count}" >&2
  exit 1
fi
echo "PASS: RLS isolates corebank_app reads to app.tenant_key"

# H-2: Verify RLS fails closed when app.tenant_key is unset.
rls_unset="$(
  run_admin_sql -t -A <<'SQL'
BEGIN;
INSERT INTO tenants (tenant_key, name, actor) VALUES
  ('rls-verify-a', 'RLS A', 'verify')
ON CONFLICT (tenant_key) DO NOTHING;
INSERT INTO products (id, tenant_key, code, name, eligible_currencies) VALUES
  ('00000000-0000-0000-0000-0000000000a1', 'rls-verify-a', 'RLS_CHK', 'A', ARRAY['USD'])
ON CONFLICT (tenant_key, code) DO NOTHING;
SET LOCAL ROLE corebank_app;
RESET app.tenant_key;
SELECT count(*) FROM products WHERE code = 'RLS_CHK';
ROLLBACK;
SQL
)"
rls_unset_line="$(printf "%s\n" "${rls_unset}" | grep -E '^[0-9]+$' | tail -n 1 || true)"
if [[ "${rls_unset_line}" != "0" ]]; then
  echo "FAIL: RLS fail-closed expected 0 visible rows when app.tenant_key unset, got '${rls_unset_line}'" >&2
  echo "${rls_unset}" >&2
  exit 1
fi
echo "PASS: RLS fails closed for corebank_app when app.tenant_key is unset"

# H-2: Verify RLS isolates core ledger tables (accounts, balances, movements).
rls_core="$(
  run_admin_sql -t -A <<'SQL'
BEGIN;
INSERT INTO tenants (tenant_key, name, actor) VALUES
  ('rls-verify-a', 'RLS A', 'verify'),
  ('rls-verify-b', 'RLS B', 'verify')
ON CONFLICT (tenant_key) DO NOTHING;
INSERT INTO products (id, tenant_key, code, name, eligible_currencies) VALUES
  ('00000000-0000-0000-0000-0000000000a1', 'rls-verify-a', 'RLS_CHK', 'A', ARRAY['USD']),
  ('00000000-0000-0000-0000-0000000000b1', 'rls-verify-b', 'RLS_CHK', 'B', ARRAY['USD'])
ON CONFLICT (tenant_key, code) DO NOTHING;
INSERT INTO accounts (id, identifier, product_id, opened_on) VALUES
  ('00000000-0000-0000-0000-0000000000a2', 'RLS-ACC-A', '00000000-0000-0000-0000-0000000000a1', CURRENT_DATE),
  ('00000000-0000-0000-0000-0000000000b2', 'RLS-ACC-B', '00000000-0000-0000-0000-0000000000b1', CURRENT_DATE)
ON CONFLICT (id) DO NOTHING;
INSERT INTO balances (account_id, currency, created_on) VALUES
  ('00000000-0000-0000-0000-0000000000a2', 'USD', CURRENT_DATE),
  ('00000000-0000-0000-0000-0000000000b2', 'USD', CURRENT_DATE)
ON CONFLICT (account_id, currency) DO NOTHING;
SET LOCAL ROLE corebank_app;
SET LOCAL app.tenant_key = 'rls-verify-a';
SELECT (SELECT count(*) FROM accounts WHERE identifier LIKE 'RLS-ACC-%')
     + (SELECT count(*) FROM balances WHERE account_id IN ('00000000-0000-0000-0000-0000000000a2', '00000000-0000-0000-0000-0000000000b2'));
ROLLBACK;
SQL
)"
rls_core_line="$(printf "%s\n" "${rls_core}" | grep -E '^[0-9]+$' | tail -n 1 || true)"
if [[ "${rls_core_line}" != "2" ]]; then
  echo "FAIL: core ledger RLS expected 2 visible rows (1 account + 1 balance), got '${rls_core_line}'" >&2
  echo "${rls_core}" >&2
  exit 1
fi
echo "PASS: RLS isolates corebank_app on core accounts and balances tables"

# H-2 (Round 3): Verify RLS isolates corebank_app on audit_log.
rls_audit="$(
  run_admin_sql -t -A <<'SQL'
BEGIN;
INSERT INTO tenants (tenant_key, name, actor) VALUES
  ('rls-verify-a', 'RLS A', 'verify'),
  ('rls-verify-b', 'RLS B', 'verify')
ON CONFLICT (tenant_key) DO NOTHING;
INSERT INTO audit_log (actor, action, entity_type, entity_id, tenant_key, detail) VALUES
  ('verify', 'rls_audit_chk', 'tenant', 'rls-verify-a', 'rls-verify-a', '{}'),
  ('verify', 'rls_audit_chk', 'tenant', 'rls-verify-b', 'rls-verify-b', '{}');
SET LOCAL ROLE corebank_app;
SET LOCAL app.tenant_key = 'rls-verify-a';
SELECT count(*) FROM audit_log WHERE action = 'rls_audit_chk';
ROLLBACK;
SQL
)"
rls_audit_line="$(printf "%s\n" "${rls_audit}" | grep -E '^[0-9]+$' | tail -n 1 || true)"
if [[ "${rls_audit_line}" != "1" ]]; then
  echo "FAIL: audit_log RLS expected 1 visible row for rls-verify-a, got '${rls_audit_line}'" >&2
  echo "${rls_audit}" >&2
  exit 1
fi
echo "PASS: RLS isolates corebank_app on audit_log"

# SEC-10: Verify corebank_worker has LOGIN + BYPASSRLS while corebank_app does not bypass RLS.
worker_flags="$(
  run_admin_sql -t -A -c "SELECT rolcanlogin::text || ',' || rolbypassrls::text FROM pg_roles WHERE rolname = 'corebank_worker'" | tr -d '[:space:]'
)"
if [[ "${worker_flags}" != "true,true" ]]; then
  echo "FAIL: corebank_worker expected rolcanlogin=true,rolbypassrls=true, got '${worker_flags}'" >&2
  exit 1
fi
echo "PASS: corebank_worker has LOGIN and BYPASSRLS enabled"

# Verify full-schema RLS coverage (58/59 tables; only scheme_status_mappings is global).
rls_table_count="$(
  run_admin_sql -t -A -c "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relkind = 'r' AND c.relname <> '_sqlx_migrations' AND c.relrowsecurity = true" | tr -d '[:space:]'
)"
if [[ "${rls_table_count}" != "58" ]]; then
  echo "FAIL: expected 58 RLS-enabled tables in public schema, got '${rls_table_count}'" >&2
  exit 1
fi
echo "PASS: 58/59 public tables enforce Row-Level Security (scheme_status_mappings global)"

echo "==> All database security checks passed."
