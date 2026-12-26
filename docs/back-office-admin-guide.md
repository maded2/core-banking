# Core Banking Back Office — Administrator & Operations Guide

> **Security & Integrity First:** Operate this system under a **zero-trust, fail-closed**
> posture. Never bypass HMAC signing, RBAC guards, step-up MFA, `funding_partner` hard stops,
> PostgreSQL Row-Level Security, or append-only triggers to resolve an operational issue.
> When integrity checks fail, **freeze first, preserve evidence, and investigate**.

This guide is for platform engineers, SREs, and security administrators deploying, configuring, hardening, and operating the **Core Banking Back Office** (`backoffice/` BFF + Web SPA and `corebank-backend` Back Office API).

Related documentation: [back-office-spec.md](back-office-spec.md) · [back-office-openapi.yaml](back-office-openapi.yaml) · [security.md](security.md) · [architecture.md](architecture.md)

---

## 1. Architecture & Trust Boundaries

```text
Browser SPA  ──(HTTPS + HttpOnly Cookie + X-CSRF-Token)──►  Back Office BFF (backoffice/src/server.mjs)
                                                                 │
                                           Length-prefixed HMAC-SHA256 (AUTH_HMAC_SECRET)
                                           x-principal, x-tenant-key, x-role, x-step-up,
                                           x-auth-timestamp, x-auth-nonce, x-request-id
                                                                 ▼
                                                      corebank-backend (/v1/**)
                                                                 │
                                                     PostgreSQL 16 (Fail-closed RLS)
                                                     + Append-only triggers + MAC chain
```

- **Zero browser secrets:** `AUTH_HMAC_SECRET` lives strictly in the BFF environment and is never sent to the browser.
- **Session isolation:** BFF stores sessions server-side (`HttpOnly; SameSite=Strict; Secure` cookies, 15m idle / 8h absolute TTL). For multi-replica BFF deployments, replace the in-memory `Map` in `backoffice/src/server.mjs` with Redis.
- **Step-up elevation:** `/api/auth/step-up` grants a 5-minute server-side elevation that resets automatically on tenant switch.

---

## 2. Configuration Reference

### 2.1 Back Office BFF (`backoffice/src/server.mjs`)

| Variable | Default | Production Requirement |
|---|---|---|
| `COREBANK_API_URL` | `http://127.0.0.1:3000` | Internal TLS URL to `corebank-backend` |
| `AUTH_HMAC_SECRET` | *(empty)* | **Required.** Exact same `>= 32`-byte secret configured on `corebank-backend` |
| `LISTEN_PORT` | `4000` | Bind behind reverse proxy / Ingress terminating TLS |
| `BACKOFFICE_ENV` | `LOCAL` | Set to `PROD`, `STAGING`, or `SANDBOX` (displayed in top bar badge) |
| `ALLOW_DEV_LOGIN` | `false` | **Must be `false` in production.** Wire `/api/auth/login` & `/api/auth/step-up` to enterprise OIDC/SAML + MFA |
| `COOKIE_SECURE` | `false` | **Must be `true` in production** (requires HTTPS) |
| `CUSTOMERS_CSV_PATH` | `backend/replay/fixtures/customers.csv` | Optional path to local customer PII CSV served by authenticated `GET /api/customers/{partyId}` (dev/replay only; wire to CRM/KYC store in production) |
| `PULSAR_OUTBOX_TOPIC` | *(unset)* | Optional topic name reported on `/api/events` SSE hook |

### 2.2 Backend Requirements (`corebank-backend`)
Ensure `corebank-backend` is running with:
- Migrations `0001` through `0015` applied (migration `0015_backoffice_indexes.sql` adds hot-path indexes for Back Office queues).
- `AUTH_HMAC_SECRET` matching the BFF secret (`>= 32` bytes).
- `LEDGER_HMAC_SECRET` set (`>= 32` bytes) for `POST /v1/accounts/{id}/integrity/verify`.
- `INTERNAL_LISTEN_ADDR` separated from public traffic for `/healthz`, `/readyz`, and `/metrics`.

---

## 3. Running, Testing & Verification

### Start Locally
```bash
cd backoffice
COREBANK_API_URL=http://127.0.0.1:3000 \
AUTH_HMAC_SECRET="dev-secret-at-least-32-bytes-long-0000" \
LISTEN_PORT=4000 \
ALLOW_DEV_LOGIN=true \
npm start
```

> **Port conflict check:** Confirm nothing else occupies port `3000` (`lsof -iTCP:3000 -sTCP:LISTEN -P -n`). If `corebank-backend` runs on another port (e.g., `3001`), set `COREBANK_API_URL=http://127.0.0.1:3001`.

### Automated Tests
```bash
# Back Office BFF unit & HMAC contract tests
npm --prefix backoffice test

# Backend Back Office API integration tests + schema parity
cargo test --manifest-path backend/Cargo.toml \
  --test schema_source_of_truth \
  --test backoffice_phase1 \
  --test backoffice_phase2_3

# Database role separation & fail-closed RLS checks (11/11)
make db-security-verify
```

### Synthetic 100-Account Replay & Verification Harness
Generate deterministic fixtures (100 accounts across UK/US/FR locales, 30 MCC-coded merchants, and ~1,556 chronological transactions covering salaries, rent, subscriptions, daily spend, transfers, FX incl. JPY, holds/releases, reversals, and failed payments):
```bash
python3 backend/replay/generate_dataset.py --accounts 100 --seed 42 --days 30
```
Replay into an **isolated schema** (auto-dropped on exit; pass `--keep-schema` to retain) to verify Functionality, Audit/Integrity, End of Day, Statements, and Performance:
```bash
cargo run --manifest-path backend/Cargo.toml --example replay_100
```
Or replay persistently into the live `public` schema using the **same `LEDGER_HMAC_SECRET`** as `corebank-backend` so integrity verification in the Back Office UI matches:
```bash
DATABASE_URL="postgres://corebank:corebank_dev@localhost:5432/corebank" \
LEDGER_HMAC_SECRET="corebank-local-dev-ledger-hmac-key-32b!!" \
cargo run --manifest-path backend/Cargo.toml --example replay_100 -- --target-schema public
```
Latest structured metrics are saved to `backend/replay/last_report.json`. See [replay-test-report.md](replay-test-report.md) for the full test report and benchmark results.

> **Pulsar admin port note:** Before enabling `ENABLE_OUTBOX_RELAY=true` or `ENABLE_COMMAND_BUS=true` locally, verify `cb-pulsar` owns `127.0.0.1:8080` (`lsof -iTCP:8080 -sTCP:LISTEN -P -n`). If another local process shadows loopback port `8080`, keep both flags `false` or free the port first.

---

## 4. Production Hardening Checklist

- [ ] Set `ALLOW_DEV_LOGIN=false` and integrate `/api/auth/login` + `/api/auth/step-up` with OIDC/SAML SSO + phishing-resistant MFA.
- [ ] Set `COOKIE_SECURE=true` and `BACKOFFICE_ENV=PROD` behind TLS-terminating Ingress/reverse proxy.
- [ ] Inject `AUTH_HMAC_SECRET` from Vault / KMS; restrict network egress from BFF to `corebank-backend` only.
- [ ] Replace the in-memory BFF session store with Redis if running `>= 2` BFF replicas.
- [ ] Restrict network access to the Back Office URL to corporate VPN / zero-trust identity-aware proxy.
- [ ] Verify DB least-privilege separation (`corebank_migrator` vs. `corebank_app` vs. `corebank_worker`) via `make db-security-verify`.
- [ ] Ensure `backoffice` and `corebank-backend` system clocks are NTP-synced (HMAC requests reject skew outside `±60s`).

---

## 5. RBAC Administration

`corebank-backend` enforces signed `x-role` values on every route:

| Role | Scope |
|---|---|
| `ops_agent` | Account/payment operations (maker): deposits, freezes, batch/schedule ops. **No** unfreeze, hold release, recall, AML override, audit trail, or approvals. |
| `ops_approver` | All `ops_agent` rights plus unfreeze, hold release, payment recall, AML override, fraud settings, change-authority approval, integrity verify, audit read. |
| `aml_analyst` | AML screening queue/override (non-partner), fraud holds/freezes, freeze/unfreeze, release hold, fraud settings, audit read. |
| `fraud_analyst` | Fraud holds/freezes, freeze/unfreeze, release hold, fraud settings, audit read. **No** AML override or recall. |
| `reconciliation_analyst` | Read-only: accounts, payments, reconciliation breaks, funding positions. |
| `compliance_officer` | Freeze, AML override (non-partner), fraud settings, change-authority approval, audit read + export, integrity verify. |
| `auditor` | Strictly read-only across accounts, payments, AML, reconciliation, governance, audit trails, CSV/JSON export, integrity verify. |
| `migration_admin` | Accounts read + migration batch staging, dry-run parity gate, and step-up commit. |
| `platform_admin` | Platform-level tenant registration (requires `x-tenant-key: platform`) and full administrative access. |

Single source of truth for BFF/UI enforcement: `backoffice/src/rbac.mjs`. Backend enforcement: `backend/src/api/auth.rs`, `backend/src/api/backoffice.rs`, and `backend/src/api/routes.rs`.

Map your IdP groups to these exact role strings in the BFF OIDC callback; never allow end users to choose their own role in production.

---

## 6. Key Rotation & Maintenance

### Rotating `AUTH_HMAC_SECRET`
1. Provision a new `>= 32`-byte secret in Vault/KMS.
2. Perform a coordinated rollout of `corebank-backend` and `backoffice` BFF (or temporarily accept both keys in `auth.rs` during cut-over).
3. Verify `GET /api/v1/accounts` returns `200` with no `401` signature errors.

### Rotating `LEDGER_HMAC_SECRET`
1. Refer to `key_id` support in `0014_ledger_mac_key_id.sql` and `MacKeyRing` (`backend/src/service/integrity.rs`).
2. Keep retired keys in `MacKeyRing` so `POST /v1/accounts/{id}/integrity/verify` continues verifying historical movements without re-signing.

### Verifying Exported Audit Logs
Every download from `GET /api/v1/audit-trail/export` returns an `X-Content-SHA256` header and records an `audit_log_exported` row with the same SHA-256 hash. To verify an archived file:
```bash
shasum -a 256 audit-2026-01-01-2026-12-31.csv
```
Compare the digest against the `detail.sha256` value in `audit_log`.

---

## 7. Incident Runbooks

### 7.1 `funding_partner` Hard-Stop Block (`409 Conflict`)
- **Cause:** A screening decision with `origin = 'funding_partner'` blocked a transaction or beneficiary.
- **Policy (FR-418 / DR-17):** Cannot be overridden by any role, including `platform_admin`.
- **Action:**
  1. Do not attempt DB edits or manual overrides (blocked by service logic).
  2. Gather the `decision_id`, `account_id`, `beneficiary_id`, and `x-request-id`.
  3. Escalate directly to the Compliance / MLRO team and the funding partner contact.

### 7.2 Broken Ledger Hash-Chain Integrity (`verified: false`)
- **Cause:** `verify_account_chain_with_keyring` detected a `TailMismatch`, `MissingChainSeq`, `UnsignedMovement`, or `InvalidMac`.
- **Action:**
  1. Immediately freeze the affected account (`POST /v1/accounts/{id}/freeze`, `scope: full`).
  2. Capture the full JSON verification report (`account_id`, `currency`, `violation_count`, `failure_reason`, `verified_at`).
  3. Check whether `LEDGER_HMAC_SECRET` was rotated without updating `MacKeyRing`.
  4. If no key rotation occurred, treat as a **Severity-1 tampering/integrity incident**: preserve DB snapshots, restrict `corebank_migrator` access, and engage Security & Engineering immediately.

### 7.3 Clock Skew / `401 Unauthorized` Errors from BFF
- **Cause:** BFF and `corebank-backend` clocks drifted beyond `±60s`, or `AUTH_HMAC_SECRET` mismatches.
- **Action:** Check NTP sync on both hosts and confirm both services load the same `AUTH_HMAC_SECRET`.
