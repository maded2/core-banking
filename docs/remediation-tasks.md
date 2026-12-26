# Core Banking — Assessment Remediation Task List (2026-12-26)

Generated from the 2026-12-26 codebase-vs-documentation assessment covering **Point 2 (P0 Security & Runtime Fixes)** and **Point 3 (Quality Gates, Domain/Contract Alignment & Documentation Sync)**.

Related docs:
- Architecture & security: [architecture.md](architecture.md), [security.md](security.md)
- API & schema: [api-and-pulsar-messaging.md](api-and-pulsar-messaging.md), [database-schema.md](database-schema.md)
- Back Office: [back-office-spec.md](back-office-spec.md), [back-office-openapi.yaml](back-office-openapi.yaml), [back-office-tasks.md](back-office-tasks.md)
- Prior assessment: [assessment-2026-12-23.md](assessment-2026-12-23.md)

---

## Track 1 — P0 Security, Authorization & Runtime Fixes (Point 2)

### 1.1 Fail-Closed RBAC Across Backend & BFF
- [x] **SEC-01:** Made `isRoleAllowedForRoute()` in `backoffice/src/rbac.mjs` **fail closed** (`if (!rule) return false;`) with explicit allowlist rules for every legitimate Back Office `/v1/**` route, and aligned `integrity_verify` (`ops_approver`, `compliance_officer`, `auditor`, `platform_admin`) across `ROLE_PERMISSIONS`, `ROUTE_RULES`, and `backend/src/api/backoffice.rs`.
- [x] **SEC-02:** Added explicit `auth.require_role(...)` guards (`MONEY_OPS_ROLES` / `ACCOUNT_AUDIT_ROLES`) to all mutating and sensitive handlers in `backend/src/api/routes.rs` (`POST /v1/transfers`, `/payments`, `/beneficiaries`, `/schedules`, `/batches`, unfunded `/accounts`, `/conversions/quote`, `/conversions/execute`, `/disputes`, `/reimbursement/claims`, and `GET /v1/accounts/{id}/audit-trail`), pinned by regression tests in `backend/tests/backoffice_phase2_3.rs`.
- [x] **SEC-03:** Added `x-step-up` enforcement on `POST /v1/accounts/{id}/close` when `residual_account` is specified (`routes.rs`) and aligned `POST /v1/payments/{id}/scheme-status` (`scheme_webhook` / `platform_admin`) in `docs/back-office-spec.md`.

### 1.2 Back Office BFF Security Boundaries (`TR-04`, `TR-12`, `BR-26`)
- [x] **SEC-04:** Gated local replay CSV PII lookup (`GET /api/customers/:partyId`) in `backoffice/src/server.mjs` behind `ALLOW_DEV_LOGIN=true` (`501` in production), stripped unmasked financial fields (`salary_amount`, `rent_amount`, `payday_1`, `payday_2`) to match OpenAPI `CustomerPii`, and replaced naive `.split(",")` with RFC-4180-safe CSV parsing. *(Production CRM/KYC backend API remains staged behind OIDC integration.)*
- [x] **SEC-05:** Fixed `POST /api/auth/step-up` in `backoffice/src/server.mjs` to fail closed (`501`) when `ALLOW_DEV_LOGIN=false` (removed the `/^\d{6}$/` bypass).
- [x] **SEC-06:** Enforced explicit tenant allowlists (`ALLOWED_TENANTS`, fail-closed when `!allowDevLogin`) on `POST /api/auth/tenant` in `backoffice/src/server.mjs` and cleared `state.view`, `state.history`, and selected IDs on tenant switch in `backoffice/public/app.js`.
- [x] **SEC-07:** Fixed remaining BFF edge security gaps in `backoffice/src/server.mjs`: CSRF check on `POST /api/auth/logout`, startup fail-closed guard when `AUTH_HMAC_SECRET < 32` bytes (`!allowDevLogin`), SSE session-expiry/logout cleanup on `/api/events`, static path prefix separator check, and configurable `LISTEN_HOST`.

### 1.3 Tenant Isolation & Fail-Closed RLS (`corebank_app` / `corebank_worker`)
- [x] **SEC-08:** Fixed cross-tenant leak & override bypass in `backend/src/api/backoffice.rs` (`list_screening_decisions` and `override_screening_block`) by joining `beneficiaries -> accounts -> products` via `COALESCE(p.tenant_key, pb.tenant_key)` and failing closed with `404` on unbound/other-tenant decisions.
- [x] **SEC-09:** Plumbed `db::begin_tenant_tx` / `db::set_tenant_context` across `auth.rs` (`verify_account_tenant`, `verify_account_access`), all 25 handlers in `backend/src/api/backoffice.rs`, `audit::trail_in_tenant`, `reconciliation::reconcile_in_tenant`, `integrity::verify_account_chain_with_keyring_conn`, `fraud.rs`, and `payments::request_recall_with_reason`.
- [x] **SEC-10:** Added `WORKER_DATABASE_URL`, `ENABLE_SCHEDULER`, and `RUN_MIGRATIONS_ONLY` in `backend/src/main.rs`; enabled `LOGIN` + `WORKER_PASSWORD` + check #12 for `corebank_worker` in `backend/scripts/bootstrap_db_security.sh` (plus fixed bash dual-heredoc bug); updated `deploy/k8s-example.yaml` to separate API (`corebank_app`) and worker (`corebank_worker`) Deployments with hardened `securityContext`.
- [x] **SEC-11:** Populated `audit_log.tenant_key` (and `account_id` where bound) in `backend/src/service/fraud.rs` (`fraud_setting_set`, `screening_block_overridden`) and added `set_reconciliation_tolerance_in_tenant` in `backend/src/service/migration/parity.rs`.

### 1.4 Observability & Ledger Integrity Hardening
- [x] **OPS-01:** Shared a single `Arc<ApiMetrics>` across public and internal routers via `api::split_routers_with_shards` in `backend/src/main.rs` and `routes.rs` (plus `TimeoutLayer` + security headers on `internal_router`), pinned by regression test in `backend/tests/backoffice_phase2_3.rs`.
- [x] **OPS-02:** Wired `MacKeyRing` key rotation end-to-end (`LEDGER_HMAC_KEY_ID`, `LEDGER_HMAC_RETIRED_KEYS`, `keyring_from_env()`, `init_signing_keyring()`, `active_keyring()`, `balances.key_id` update in `allocate_and_sign()`, and `key_id` / `broken_movement_id` / `broken_chain_seq` in `POST /v1/accounts/{id}/integrity/verify`).
- [x] **OPS-03:** Added migration `0016_freeze_movement_security_cols.sql` (synced to `backend/schema.sql`) freezing `movements.key_id` and `movements.tenant_key` in `reject_mutation()` + `movements_sync_key_id` `BEFORE INSERT` trigger, verified in `backend/tests/ledger_integrity.rs` and `schema_source_of_truth.rs`.

---

## Track 2 — Green Quality Gates & Local Dev Fixes (Point 3a)

- [x] **GATE-01:** Formatted all Rust files (`cargo fmt --all -- --check` exits `0`).
- [x] **GATE-02:** Fixed `clippy::type_complexity` in `backend/examples/replay_100.rs:491` (`cargo clippy --all-targets -- -D warnings` exits `0`).
- [x] **GATE-03:** Synced headline counts (`444` tests / `87` suites / `59` tables) in `README.md`, `SALES.md`, and `CHECKPOINT.md` (`./dev/check-doc-counts.sh` exits `0`).
- [x] **GATE-04:** Fixed `make db-security-verify` (`backend/scripts/bootstrap_db_security.sh`) to auto-create `corebank_sec_verify` on `--docker` (`12/12` checks pass on fresh `cb-postgres`).
- [x] **GATE-05:** Fixed local dev drift across `dev/.env.example` (port `5432`, removed unused `PULSAR_SERVICE_URL`), `dev/docker-compose.yml`, `dev/README.md`, and `Makefile`.
- [x] **GATE-06:** Updated `deploy/k8s-example.yaml` migration Job to run `corebank-backend` with `RUN_MIGRATIONS_ONLY=true` (`sqlx::migrate!` across shards) instead of `psql -f /app/schema.sql`.
- [x] **GATE-07:** Added `make test-backoffice` target in `Makefile`.

---

## Track 3 — Core Domain, OpenAPI & Back Office Contract Alignment (Point 3b)

### 3.1 Core Domain Spec Divergences
- [x] **DOM-01 (`FR-422` / `DR-18`):** Added `tenants.require_funding_route` (`0017_domain_spec_completeness.sql`, default `false` preserving `us206_funding::currency_without_funding_record_is_ungated`) with `tenancy::set_require_funding_route` / `require_funding_route` and fail-closed refusal in `payments::submission.rs` when enabled without a `funding_positions` row (unless `accept_post_funding=true`).
- [x] **DOM-02 (`TR-22` / `DR-21`):** Added pre-acceptance balance and customer-limit checks in `routes.rs` (`submit_payment`, `execute_transfer`, `execute_conversion`) before publishing to Pulsar in `ENABLE_COMMAND_BUS=true` mode, and routed `POST /v1/conversions/execute` through `LedgerCommand::ExecuteConversion`.
- [x] **DOM-03 (`TR-24`):** Added `command_dead_letters` table with fail-closed tenant RLS (`0017`), `COMMAND_BUS_MAX_RETRIES` (default `5`), `command_bus::record_dead_letter`, and Back Office operator endpoints `GET /v1/ops/dead-letters` and step-up `POST /v1/ops/dead-letters/{id}/resolve` (with BFF RBAC and UI panel).
- [x] **DOM-04 (`DR-13` / `DR-16` / `FR-601`):** Excluded same-day `interest-capitalisation` credits from `interest::accrue_day` (`DR-13` Rule 4, preserving `us402_capitalisation.rs:180`), added explicit `interest_postings.rounding_residue` + `rounding_attributed_to = 'bank_interest_rounding_account'` (`0017`, `DR-16` Rule 4 / `BR-05`, also emitted to outbox), and added daily accrual + month-end capitalisation advisory-locked jobs (`corebank-job-interest-accrual`, `corebank-job-interest-capitalisation`) in `scheduler.rs`.
- [x] **DOM-05 (`DR-14`):** Added per-currency `balances.debit_policy` (`'transient_only'`), `negative_cause`, and `negative_since` (`0017`), `balance::sync_negative_balance_tracking` wired in `deposits.rs` (`reverse_deposit` + recovery on `clear_deposit`/`release_hold`), and exposed all fields on `GET /v1/accounts/{id}/balances/{currency}`.
- [x] **DOM-06 (`ReplayCache` cap):** Raised `MAX_REPLAY_CACHE_ENTRIES` from `100,000` (`6,250`/shard) to `256,000` (`16,000`/shard) in `backend/src/api/auth.rs` so `MAX_REPLAY_ENTRIES_PER_TENANT = 10,000` is reachable.
- [x] **DOM-07 (`POST /v1/payments/{id}/recall` & `/holds/{hold_id}/release`):** Added `payments::request_recall_with_reason` persisting `reason` in `payment_events.detail` and `audit_log`; renamed `/v1/accounts/{id}/holds/{movement_id}/release` to `{hold_id}` across `routes.rs` and docs.

### 3.2 Back Office OpenAPI & UI Contract Fixes
- [x] **DOM-08 (Audit export integrity):** Fixed JSON audit export in `backoffice/public/app.js` (`{ raw: true }`) to preserve raw bytes and display `X-Content-SHA256` without re-serialization.
- [x] **DOM-09 (Exact decimal money & UTC timestamps):** Replaced IEEE-754 `Number(value)` in `backoffice/public/app.js` (`fmtAmount`) with exact decimal string formatting (0 dp for `JPY`, 2+ dp for others) and set `timeZone: "UTC"` on `DATETIME_FMT` / `DATE_FMT`.
- [x] **DOM-10 (Back Office OpenAPI alignment):** Reconciled all 15 mismatched endpoints/schemas in `docs/back-office-openapi.yaml`, added `422 UnprocessableEntity`, added `/v1/ops/dead-letters` & `DeadLetterView`, and removed stale `(NEW)` markers.
- [x] **DOM-11 (Back Office UI parity & cleanup):** Implemented 3-segment deep-link hashes, tenant-switch cache & filter reset, step-up Release Hold buttons (Account Detail, Hold Detail, AML Holds Queue), Active Freezes Register table with step-up Unfreeze, Overdue payment badge, exact decimal formatting on Funding Positions and Schedules, filter + cursor-paginated "Load More" controls on Accounts/Payments/Audit, Dead-Letter Command Queue (`TR-24`) panel with Acknowledge/Resolve actions, and removed dead `backoffice/public/api-client.js`.

---

## Track 4 — Documentation Reconciliation & Verification (Point 3c)

- [x] **DOC-01 (`README.md`):** Reconciled counts (`444`/`87`/`59`), RLS (`28` tables), 3 DB roles, `24` service modules, `5`-variant `Error`, `DR-01..DR-25`, `outbox::detect_divergence`, `RUN_MIGRATIONS`, Back Office API surface (incl. `/v1/ops/dead-letters`), opt-in `:9090`, and 11 API / 9 BFF roles.
- [x] **DOC-02 (`CHECKPOINT.md` & `SALES.md`):** Reconciled decisions (`DR-01..DR-25`, `DR-20` Decided), migrations (`0001..0017`), counts (`444`/`87`/`59`), commits (`100+`), measured coverage (`80.45%` Rust workspace / `90.73%` domain `service/` / `78.82%` Back Office BFF), `16` append-only tables, and removed contradicted future-work claims.
- [x] **DOC-03 (`docs/architecture.md` & `docs/security.md`):** Fixed `TENANT_SHARDS` FNV-1a fallback, 6 per-job scheduler locks (incl. daily interest accrual & month-end capitalisation), `0001..0017` migrations, added `backoffice/` BFF/SPA, `corebank_worker`, and `command_dead_letters`, documented `ReplayCache` (`256,000` / 16 shards), `COOKIE_SECURE=true`, `28` RLS / `31` non-RLS tables, and updated `scheduler.rs` doc comment.
- [x] **DOC-04 (`docs/database-schema.md`):** Fixed all 16 inaccurate column names and 2 wrong PKs (`account_owners`, `scheme_status_mappings`), added `AND reference IS NOT NULL` / `NOT VALID` / `0013` / `0014` / `0016` / `0017` (`command_dead_letters`, `require_funding_route`, `debit_policy`/`negative_cause`/`negative_since`, `rounding_residue`/`rounding_attributed_to`) details and `12/12` checks.
- [x] **DOC-05 (`docs/api-and-pulsar-messaging.md`):** Fixed `COMMAND_BUS_HMAC_SECRET`, `COMMAND_BUS_MAX_RETRIES`, `{topic}-dlq` + `command_dead_letters` behaviour, removed `ProblemDetails.instance`, updated `BalanceResponse` (`DR-14` fields), `ExecuteConversion` async command, fixed `201` status codes, documented all 14 step-up endpoints, `{hold_id}`, `/v1/ops/dead-letters`, missing env vars, and `TransferPayload.value_date`.
- [x] **DOC-06 (`decisions.md`, `decisions-to-make.md`, `technical-requirements.md`, `open-questions-options.md`, `user-stories.md`):** Updated `DR-23`–`DR-25`, marked `DR-05`/`DR-10` Superseded, removed stale Open Round-1 table, fixed `decisions-to-make.md` (`26` open, added `Q-41`, updated decided table), fixed `technical-requirements.md` preamble, `TQ-12`, & §6, fixed `open-questions-options.md` `Q-14`/`Q-15` summary, and fixed `user-stories.md:156` (`US-103`).
- [x] **DOC-07 (`implementation-plan.md`, `docs/replay-test-report.md`, `docs/back-office-spec.md`, `docs/back-office-user-manual.md`, `docs/back-office-admin-guide.md`, `docs/back-office-tasks.md`, `backoffice/README.md`):** Marked Part 2 `[x] Completed` & fixed 3 broken `migration.rs` links; fixed `replay_100.rs` closure probe & decoupled `audit_wall_ms` + annotated `replay-test-report.md`; updated Back Office spec, user manual, admin guide, tasks, and README for `0017` & `DOM-11`.

---

## Final Verification Gate (Run After Completing Tracks 1–4)

- [x] **VER-01:** `cargo fmt --manifest-path backend/Cargo.toml --all -- --check` — **PASS** (`0` diffs).
- [x] **VER-02:** `cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings` — **PASS** (`0` warnings).
- [x] **VER-03:** `./dev/check-doc-counts.sh` — **PASS** (`444` tests / `87` suites / `59` tables / `16` trigger tables).
- [x] **VER-04:** `make test` — **PASS** (`444/444` Rust tests across `87` integration suites + `16` unit tests, 0 failures).
- [x] **VER-05:** `make db-security-verify` — **PASS** (`12/12` checks on fresh `cb-postgres`, including `corebank_worker` `LOGIN` + `BYPASSRLS`).
- [x] **VER-06:** `make test-backoffice` — **PASS** (`4/4` Back Office BFF tests; `78.82%` line coverage: `rbac.mjs` `100.00%`, `hmac.mjs` `97.92%`, `server.mjs` `64.93%`).
- [x] **VER-07:** `cargo llvm-cov --manifest-path backend/Cargo.toml --workspace --all-targets --no-fail-fast --fail-under-lines 80` — **PASS** (`80.45%` lines `14,828 / 18,432`, `75.04%` regions, `72.45%` functions; domain `service/` `90.73%`, `api/` `66.12%`, `workers/` `44.14%`).
