# Security Controls & Hardening

> **Security & Integrity First.** Security and ledger integrity are not add-ons in
> `core-banking` — they are enforced invariants across every layer: HTTP edge, Back Office
> BFF/UI, domain services, Pulsar messaging, and PostgreSQL storage. When a secret, policy,
> tenant context, authorization grant, or cryptographic check is missing or invalid, the
> system **fails closed**.

This document summarizes the security controls implemented in `core-banking`, organized by layer.

---

## 1. Authentication, Authorization & Replay Protection

- **Fail-closed startup secret guard (`AUTH_HMAC_SECRET`):** Refuses to start without an `AUTH_HMAC_SECRET` of at least **32 bytes**, unless `ALLOW_INSECURE_DEV_AUTH=true` is explicitly set on a loopback address ([auth.rs](../backend/src/api/auth.rs), [main.rs](../backend/src/main.rs)).
- **Centralized dev-mode flag:** `db::allow_insecure_dev_auth()` ([db.rs](../backend/src/db.rs)) is the single canonical parser shared by all startup guards.
- **Request-bound HMAC-SHA256 signing:** Every `/v1/**` request verifies a length-prefixed HMAC-SHA256 signature binding `principal`, `tenant_key`, `role`, `step_up`, `timestamp`, `nonce`, `method`, `path_and_query`, `Idempotency-Key`, and `SHA-256(body)`.
- **Clock skew & header hardening:** Enforces `±60s` clock skew on `x-auth-timestamp`, caps identity/nonce/`Idempotency-Key` headers at **256 bytes** (`MAX_AUTH_HEADER_LEN`), and rejects `|` delimiters and ASCII control characters.
- **Sharded, quota-bounded `ReplayCache`:**
  - Keys nonces as `(tenant_key, principal, nonce)` so tenants cannot collide or pre-exhaust each other's nonces.
  - Uses 16 lock-sharded buckets hashed by `tenant_key` with `O(1)` per-tenant counters (`MAX_REPLAY_ENTRIES_PER_TENANT = 10_000`) and opportunistic pruning at 80% capacity.
  - Exposes a pluggable `ReplayStore` trait for plugging in a shared Redis backend on multi-pod Kubernetes deployments.
- **Signed RBAC (`Role`):** Supports `customer` (default least privilege), `ops_agent`, `ops_approver`, `scheme_webhook`, `migration_admin`, `platform_admin`, `aml_analyst`, `fraud_analyst`, `reconciliation_analyst`, `compliance_officer`, and `auditor`. Enforced across privileged routes in `corebank-backend` and mirrored at the BFF layer (`backoffice/src/rbac.mjs`).
- **Back Office BFF boundary (`backoffice/`):** Terminates browser sessions with `HttpOnly; SameSite=Strict` cookies, CSRF protection, and a 5-minute step-up MFA grant (`x-step-up: verified`); `AUTH_HMAC_SECRET` never reaches the browser.
- **Customer object-level access (`verify_account_access`):** Verifies both tenant ownership and customer owner/active-mandate access on account reads/writes and `GET /v1/payments/{id}`, returning uniform **`404 Not Found`** on cross-tenant or unauthorized access to prevent resource enumeration.
- **Step-up authentication:** High-risk actions (e.g., fraud hold release) require signed `x-step-up: verified`.

---

## 2. HTTP Edge & Surface Hardening

- **Dedicated internal ops listener (`INTERNAL_LISTEN_ADDR`):** Serves `/healthz`, `/readyz`, and `/metrics` separately; when configured, `public_router_with_shards` omits those routes from the public `LISTEN_ADDR` listener ([routes.rs](../backend/src/api/routes.rs), [main.rs](../backend/src/main.rs)).
- **Security response headers:** Sets `Cache-Control: no-store`, `Pragma: no-cache`, and `X-Content-Type-Options: nosniff` on API responses.
- **Input & payload bounds:** `1 MiB` request body limit, `30s` request timeout, `MAX_BATCH_ITEMS = 100`, `366`-day statement range cap, and `check_max_len` bounds on free-text fields (`source_of_funds`, `counterparty`, `reason`, `reference`, `accrued_disclosure`).
- **Server-controlled dates:** Uses server clock for `value_date` on `execute_transfer` and `on_date` on customer `raise_dispute` / `file_reimbursement_claim`.
- **Idempotency headers:** Honors client-supplied `Idempotency-Key` headers on async command-bus operations (`register_tenant`, `open_account`, `release_hold`, `freeze_account`, `close_account`) and rejects empty headers with `400 Bad Request`.
- **Log/URL redaction:** `db::redact_url` masks credentials cleanly, and `cfg.ssl_mode` is applied unconditionally.

---

## 3. Domain, Service & Concurrency Hardening

- **Tenant-scoped lookups & isolation:** Replaced hardcoded `'platform'` lookups in `deposits.rs`, `payments/submission.rs`, and `migration/parity.rs` with tenant-scoped lookups; cross-tenant customer errors in `limits.rs` return `Error::NotFound`.
- **Segregation of Duties (SoD):** Enforced in both service code (`reimbursement.rs`) and database check constraint (`reimbursement_claims_sod_chk`).
- **Idempotency payload binding:** Binds `account_id` and deterministic `request_hash` (including `counterparty` and `source_of_funds` for deposits) on replay for deposits, transfers, conversions, payments, and batches.
- **Account & quote locking:** Uses `FOR SHARE` / `FOR UPDATE` locks across `transfer_inner`, `execute_conversion`, `resume_batch`, `grant_mandate`, and `decide_approval`, plus `AND expires_at >= now()` on atomic FX quote claims.
- **FX pricing bounds:** Applies tenant `fx_pricing_policies` on both quote paths and enforces a safe default ceiling (`MAX_DEFAULT_FX_QUOTE_TTL_SECS = 3600`) when no tenant policy row exists.
- **Fee deduplication & scoped hold release:** Partial unique index `movements_fee_unique_idx` scopes fee dedupe to `(account_id, reference)` where `channel = 'fee'`; `release_hold_for_account` binds `WHERE id = $1 AND account_id = $2`.
- **Schedule & beneficiary validation:** Enforces `require_account_open`, `Money::new`, `require_initiate`, `Currency::parse`, and `require_active_account_tenant`.
- **Bounded account cache:** `ShardRouter.account_cache` is capped at `50_000` entries.

---

## 4. Tamper-Evident Ledger Signing & Key Rotation

- **Fail-closed signing secret (`LEDGER_HMAC_SECRET`):** Startup guard enforces `>= 32` bytes outside dev mode; validated key is cached once via `OnceLock` (`integrity::init_signing_key`, [integrity.rs](../backend/src/service/integrity.rs)) instead of reading env per movement.
- **Per-account hash chaining:** Each movement allocates a contiguous `chain_seq` from `balances.last_seq` inside the same ACID transaction, chains its **length-prefixed** `HMAC-SHA256` `row_mac` from the previous movement's `balances.tip_mac` (`0010`), and updates `tip_mac`.
- **Constant-time verification:** Uses `verify_slice` to detect field tampering, middle deletions, reordering, and tail deletions.
- **Key versioning (`0014_ledger_mac_key_id.sql`):** Adds `key_id SMALLINT NOT NULL DEFAULT 1` to `movements` and `balances`, plus `MacKeyRing` and `verify_account_chain_with_keyring()` for zero-downtime secret rotation.

---

## 5. Messaging & Command Bus Security (Apache Pulsar)

- **Transport security:** Enforces `https://` / `wss://` Pulsar URLs outside dev (`require_secure_pulsar_url_or_dev`).
- **Startup-validated JWT auth:** `validate_pulsar_jwt_token` validates `PULSAR_JWT_TOKEN` once at startup in `main.rs` and threads it explicitly into `PulsarEventPublisher`, `PulsarCommandPublisher`, and `run_command_consumer` ([outbox_relay.rs](../backend/src/workers/outbox_relay.rs), [command_bus.rs](../backend/src/workers/command_bus.rs)).
- **Command envelope HMAC & startup guard:** `require_command_bus_secret_or_dev()` enforces `COMMAND_BUS_HMAC_SECRET >= 32` bytes when `ENABLE_COMMAND_BUS=true`; secret is passed explicitly (no per-message env reads).
- **Per-command tenant re-check:** `execute_command` re-verifies tenant ownership on every account-scoped command.
- **ACK-verified, signed DLQ:** Permanent domain errors are forwarded to `{topic}-dlq` using a cached WebSocket producer with HMAC signature metadata; the source command frame is ACKed **only after** the DLQ broker ACK succeeds (`negativeAcknowledge` on DLQ failure).

---

## 6. Database Security, RLS & Least-Privilege Roles

- **Append-only triggers (`0009_security_hardening.sql`):** `BEFORE TRUNCATE` triggers on **16** append-only/ledger tables block truncation even for the table owner; `reject_mutation()` prevents invalid movement status transitions and edits to money/attribution columns.
- **Fail-closed Row-Level Security (`0010`–`0013`):**
  - Covers **27 tables** (**17** direct tenant-scoped tables, **9** core account/ledger tables, and `audit_log`).
  - Fails closed for non-owner runtime roles when `app.tenant_key` is unset (`NULLIF(current_setting('app.tenant_key', true), '')`).
  - `0013_denormalize_tenant_key_rls.sql` denormalizes indexed `tenant_key` onto `balances`, `movements`, and `payments` with a `BEFORE INSERT` trigger (`set_tenant_key_from_account()`) that auto-populates `NEW.tenant_key` and rejects spoofed cross-tenant values.
  - Runtime helper `db::begin_tenant_tx` / `db::set_tenant_context` uses parameterized `set_config('app.tenant_key', $1, true)` (wired into deposits, transfers, conversions, payment submission, accounts, batches, tenancy, change authority, credits, fees, reimbursement, migration commit, account closure, and dispute clocks).
  - `audit::trail` scopes reads with `(tenant_key IS NULL OR tenant_key = $2)`.
- **Three-role least-privilege model ([setup_db_roles.sql](../backend/scripts/setup_db_roles.sql)):**
  - `corebank_migrator`: DDL / schema owner (created `NOLOGIN` until password is set securely).
  - `corebank_app`: Runtime API role — `SELECT`/`INSERT`/`UPDATE` only (no `DELETE`, `TRUNCATE`, `TRIGGER`, or `REFERENCES`; `UPDATE` revoked on append-only tables); subject to fail-closed RLS.
  - `corebank_worker`: Cross-tenant background worker role (`outbox_relay`, `scheduler`) — `BYPASSRLS` with `NOSUPERUSER` and no `DELETE`/`TRUNCATE`/`TRIGGER` (append-only `UPDATE` revoked).
- **Safe password bootstrap & automated verification ([bootstrap_db_security.sh](../backend/scripts/bootstrap_db_security.sh)):**
  - Escapes SQL single quotes and streams `ALTER ROLE ... PASSWORD` over stdin (never `sed` or `psql -v` argv).
  - Runs **11 automated checks** (`make db-security-verify` and CI) covering negative privilege checks on `corebank_app` and `corebank_worker`, owner `TRUNCATE` trigger protection, fail-closed RLS when unset, core account/balance isolation, and `audit_log` isolation.

---

## 7. Production Deployment & Remaining Recommendations

- **API Gateway / Ingress:** Terminate TLS, enforce per-tenant rate limiting, and sign gateway-to-backend requests with `AUTH_HMAC_SECRET`.
- **Multi-pod replay store:** Back `ReplayStore` with Redis (`SET ... NX EX 120`) when running 2+ API replicas.
- **Connection pooling:** Deploy PgBouncer (transaction pooling) per PostgreSQL shard for larger pod fleets.
- **Secrets management:** Store all HMAC keys, JWT tokens, and DB passwords in a secrets manager / KMS and rotate `LEDGER_HMAC_SECRET` using `key_id` + `MacKeyRing`.
- **Future hardening:** Complete `tenant_key` parameter plumbing into movement/payment-ID-only service paths before switching public API pods from owner to `corebank_app`, add external checkpoint anchoring for `tip_mac` / `audit_log` hash-chaining, and optionally sign `movements.status` transitions in a separate append-only table.

---

## Related Documentation

- [System Architecture & Infrastructure](architecture.md)
- [API & Pulsar Messaging](api-and-pulsar-messaging.md)
- [Database Schema](database-schema.md)
- [Repository README](../README.md)
