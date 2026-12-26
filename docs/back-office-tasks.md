# Core Banking Back Office — Detailed Implementation Task List

Related docs:
- Specification: [back-office-spec.md](back-office-spec.md)
- OpenAPI contract: [back-office-openapi.yaml](back-office-openapi.yaml)
- Architecture & security: [architecture.md](architecture.md), [security.md](security.md)

---

## Phase 1 — Foundation, Auth & Core Ops (MVP)

### 1.1 Backend RBAC & Shared Pagination Helpers (`corebank-backend`)
- [x] **BE-101:** Add `Role::AmlAnalyst` and `Role::Auditor` variants to `Role::parse` in `backend/src/api/auth.rs`, with unit tests verifying round-trip parsing and rejection of unknown roles.
- [x] **BE-102:** Introduce a reusable cursor-pagination helper (base64url `(timestamp/id)` cursor, clamped `limit` 1..=200, deterministic `ORDER BY`) returning `{ items, next_cursor }`.
- [x] **BE-103:** Add DB migration (`0015_backoffice_indexes.sql`) for hot-path back office filters: `(status, opened_on, id DESC)` on `accounts`, `(tenant_key, status, submitted_at, id DESC)` on `payments`, `(decision, origin, created_at, id DESC)` on `screening_decisions`, `(status, expires_at, id DESC)` on `hold_details`, and `(tenant_key, id DESC)` on `audit_log`. Kept `backend/schema.sql` in lockstep (`schema_source_of_truth.rs` passed).

### 1.2 Backend Read & Core Ops Endpoints (Phase 1)
- [x] **BE-104:** `GET /v1/accounts` — tenant-scoped list/search over `accounts` with `status`, `product_code`, `identifier`, `legal_owner` filters + active hold/freeze counts.
- [x] **BE-105:** `GET /v1/accounts/{id}` — account detail returning owners (`account_owners`) and mandates (`account_mandates`). Verify tenant ownership (uniform `404` on mismatch).
- [x] **BE-106:** `GET /v1/accounts/{id}/movements` — cursor-paginated ledger movements (`currency`, `status`, `from`, `to` filters) returning `chain_seq` and exact decimal strings.
- [x] **BE-107:** `GET /v1/accounts/{id}/holds` — list active/released/expired `hold_details` for an account.
- [x] **BE-108:** `GET /v1/accounts/{id}/freezes` — list active/ended `account_freezes` for an account.
- [x] **BE-109:** `POST /v1/accounts/{id}/unfreeze` — expose existing `fraud::unfreeze_account` with `x-step-up` check and mandatory `reason`.
- [x] **BE-110:** `GET /v1/payments` — paginated ops queue (`status`, `currency`, `account_id`, `overdue_only`, `held_only`, `from`, `to`).
- [x] **BE-111:** `GET /v1/reconciliation/breaks` — expose `service::reconciliation::reconcile(pool, as_of)` scoped to `auth.tenant_key` with optional `kind` filter.
- [x] **BE-112:** `GET /v1/funding/positions` — tenant-scoped read of `funding_positions`.
- [x] **BE-113:** `GET /v1/audit-trail` — tenant-scoped cursor-paginated search over `audit_log` (`account_id`, `actor`, `action`, `entity_type`, `entity_id`, `from`, `to`), enforcing `(tenant_key = $1)`.
- [x] **BE-114:** Write integration tests in `backend/tests/` verifying tenant isolation (cross-tenant `404` / empty lists), RBAC enforcement, pagination stability, and RFC 9457 error formatting for all Phase 1 endpoints.

### 1.3 Back Office BFF (Auth, Signing & Security)
- [x] **BFF-101:** Scaffold BFF service (TypeScript/Node or Rust/Axum) with OIDC/SSO login, mandatory MFA check, and `HttpOnly; Secure; SameSite=Strict` session cookies (15m idle / 8h absolute timeout). *(dev-login stub; wire to OIDC/SAML in prod)*
- [x] **BFF-102:** Implement length-prefixed HMAC-SHA256 request signer attaching `x-principal`, `x-tenant-key`, `x-role`, `x-auth-timestamp`, `x-auth-nonce`, `x-auth-signature`, and `Idempotency-Key` (never expose `AUTH_HMAC_SECRET` to browser).
- [x] **BFF-103:** Implement step-up MFA challenge endpoint issuing a short-lived (5 min) server-side grant before forwarding `x-step-up: verified`.
- [x] **BFF-104:** Configure CSRF protection, strict security headers (CSP `default-src 'self'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`), and `x-request-id` propagation.
- [x] **BFF-105:** Wire typed/standardized BFF fetch helper (`apiFetch` in `backoffice/public/app.js`, matching `docs/back-office-openapi.yaml`; unused standalone `api-client.js` removed in `DOM-11`).

### 1.4 Web SPA — Phase 1 Screens
- [x] **FE-101:** Global shell: navigation sidebar, tenant switcher (clears client cache on switch), environment badge (`PROD`/`STAGING`/`SANDBOX`). *(global ID search & async `202` drawer deferred)*
- [x] **FE-102:** RFC 9457 `application/problem+json` error banner displaying `title`, `detail`, and `request_id`; exact decimal string rendering (no `Number`/`parseFloat` for money). *(UTC/local toggle deferred)*
- [x] **FE-103:** Account Directory page with status/freeze/hold badges. *(Account Opening form deferred)*
- [x] **FE-104:** Account Detail panel: overview, movements, holds & freezes (with Freeze / step-up Unfreeze actions). *(Statements/Deposit/Transfer/FX tabs deferred)*
- [x] **FE-105:** Payments Operations Queue (overdue/held badges + Recall button).
- [x] **FE-106:** Reconciliation Breaks dashboard (plain-language context by break kind).
- [x] **FE-107:** Tenant-wide Audit Trail Explorer.

---

## Phase 2 — AML, Fraud Controls & Dual Control

### 2.1 Backend Compliance & Governance Endpoints
- [x] **BE-201:** `GET /v1/aml/screening-decisions` — paginated queue over `screening_decisions` including computed `overridable` (`origin != 'funding_partner'`).
- [x] **BE-202:** `POST /v1/aml/screening-decisions/{id}/override` — expose `fraud::clear_screening_block` (`x-step-up` required; `aml_analyst` proposes or `ops_approver` approves; `funding_partner` returns `409 Conflict`). Verify tenant ownership before override.
- [x] **BE-203:** `GET /v1/fraud/holds` — cross-account paginated hold queue (`status`, `kind` filters, ordered by `expires_at ASC` option).
- [x] **BE-204:** `GET /v1/fraud/freezes` — cross-account freeze register (`active_only` filter).
- [x] **BE-205:** `GET /v1/fraud/settings` and `PUT /v1/fraud/settings/{setting}` — read/update `fraud_control_settings` (validate allowed keys and JSON schemas; write `audit_log`; `x-step-up` required).
- [x] **BE-206:** `GET /v1/change-authority/requests` — paginated list of `tenant_change_requests` with status filter.
- [x] **BE-207:** Add integration tests covering `funding_partner` hard-stop refusal, `aml_analyst` / `auditor` RBAC boundaries, and SoD checks (`approver != requester`).

### 2.2 Web SPA — Phase 2 Screens
- [x] **FE-201:** Screening Alerts & Case Queue with clear visual distinction between overridable (`internal`/`scheme`) and hard-stop (`funding_partner`, override disabled) blocks.
- [x] **FE-202:** Cross-Account Fraud Holds Queue view. *(expiry countdown & release modal deferred)*
- [x] **FE-203:** Account Freezes Register view & unfreeze on account detail.
- [x] **FE-204:** Fraud Control Settings screen showing explicit warning when controls are unconfigured (*inert*) and step-up JSON save form.
- [x] **FE-205:** Change Authority (Maker-Checker) Queue with step-up Approve action. *(side-by-side diff viewer deferred)*

---

## Phase 3 — Advanced Ops, Integrity, Audit Export & Migration

### 3.1 Backend Endpoints
- [x] **BE-301:** `POST /v1/payments/{id}/recall` — expose `payments::request_recall` with `x-step-up` and mandatory `reason`.
- [x] **BE-302:** `GET /v1/accounts/{id}/batches` and `GET /v1/batches/{id}` — batch list, detail, and item statuses.
- [x] **BE-303:** `GET /v1/accounts/{id}/schedules` and `PATCH /v1/schedules/{id}` — list, amend, skip next occurrence, and cancel recurring schedules.
- [x] **BE-304:** `GET /v1/audit-trail/export` — streaming CSV/JSON export with `X-Content-SHA256` header; record an `audit_log_exported` entry capturing actor, filters, date range, and row count.
- [x] **BE-305:** `POST /v1/accounts/{id}/integrity/verify` — expose `integrity::verify_account_chain_with_keyring` returning `{ verified, checked_movements, tip_seq, key_id, broken_movement_id, broken_chain_seq, failure_reason }`.
- [x] **BE-306:** `GET /v1/disputes` and `GET /v1/reimbursement/claims` — paginated queues for support/ops staff.
- [x] **BE-307:** Optional BFF SSE endpoint (`/api/events`) with heartbeat and Pulsar bridge hook. *(wire live Pulsar consumer when `PULSAR_OUTBOX_TOPIC` is enabled)*

### 3.2 Web SPA — Phase 3 Screens
- [x] **FE-301:** Bulk Payment Batch JSON uploader (enforces `1..=100` items client-side).
- [x] **FE-302:** Recurring Payment Schedules lookup with `Skip` and `Cancel` actions.
- [x] **FE-303:** Payment Recall dialog with reason and confirmation.
- [x] **FE-304:** Audit Export dialog (format selector, date range, display `X-Content-SHA256` manifest).
- [x] **FE-305:** Ledger Hash-Chain Integrity Verifier panel on Account Detail (shows Verified badge or failure reason).
- [x] **FE-306:** Disputes & Reimbursement Claims queues on Audit & Governance tab. *(SoD decision modal deferred)*
- [x] **FE-307:** Migration Cut-Over Console tab (`migration_admin` only): Dry-Run parity gate and step-up Commit.

---

## Cross-Cutting Verification & Release Gates

- [ ] **QA-01:** End-to-end tests covering all 4 domains (Account Management, Payment Ops, AML/Fraud, Audit) including `202 Accepted` async command mode.
- [ ] **QA-02:** Security verification: run `make db-security-verify` (11/11 RLS & least-privilege checks), verify BFF never leaks `AUTH_HMAC_SECRET`, verify cross-tenant access returns uniform `404` or empty tenant-scoped results.
- [ ] **QA-03:** Accessibility audit (WCAG 2.1 AA: keyboard navigation, focus traps in modals, non-color-only status badges, contrast).
- [ ] **QA-04:** Performance check: verify paginated list endpoints meet P95 < 300ms and account detail load < 500ms against seeded dataset.
- [ ] **QA-05:** Operational readiness: structured JSON logs with `x-request-id`, Prometheus alerts for reconciliation breaks / outbox lag / failed integrity checks, and runbook links for `funding_partner` blocks and broken MAC chains.
