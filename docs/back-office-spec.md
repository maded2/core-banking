# Core Banking Back Office — Web Application Specification

**Status:** Implemented (MVP + Extended UI)  
**Scope:** Web-based operational console (`backoffice/`) for `core-banking` covering **Account Management**, **Payment Operations**, **AML / Screening & Fraud Controls**, **Audit & Governance**, and **Migration Cut-Over**.  
**Target Backend:** `corebank-backend` (Rust / Axum `/v1/**`, PostgreSQL 16 with fail-closed RLS, Apache Pulsar command/event bus).  
**Related Docs:** [back-office-openapi.yaml](back-office-openapi.yaml) · [back-office-tasks.md](back-office-tasks.md) · [../backoffice/README.md](../backoffice/README.md)

---

## 1. Objectives & Principles (Security & Integrity First)

> **Design Theme — Security & Integrity First:** Every back office workflow is designed to
> **fail closed**, enforce **least-privilege 9-role RBAC** end-to-end (UI → BFF → Backend →
> PostgreSQL RLS), protect ledger integrity with **append-only history and hash-chained
> HMAC signatures**, and require **step-up MFA and segregation of duties** for high-risk
> actions. Convenience never bypasses cryptographic verification, tenant isolation, or auditability.

1. **Operational Control Without Direct DB Access:** All staff workflows execute through the authenticated `/v1/**` API via a Back Office Backend-for-Frontend (BFF) that handles SSO/OIDC, MFA, session management, and HMAC-SHA256 request signing (`AUTH_HMAC_SECRET`).
2. **Defense in Depth & Fail-Closed Isolation:** Every operator action is scoped to a `tenant_key` (enforced by RBAC, `verify_account_tenant`, and PostgreSQL fail-closed RLS across 28 tables).
3. **Maker-Checker & Segregation of Duties (SoD):** High-risk mutations (fraud hold releases, screening overrides, limit/fee policy changes, account closures with residuals, reimbursement decisions, and tenant change requests) require step-up MFA (`x-step-up: verified`) and/or dual control (`ops_agent` initiates, `ops_approver` approves; `initiator != approver`).
4. **Immutable & Tamper-Evident Auditability:** Every read of sensitive PII/AML data (where required) and every write/override produces an append-only `audit_log` entry carrying `actor`, `action`, `entity_type`, `entity_id`, `tenant_key`, `account_id`, `detail`, and `reason`.
5. **Async Command Awareness:** Endpoints may return either `200/201` (synchronous mode) or `202 Accepted` with `command_id` (when `ENABLE_COMMAND_BUS=true`). The UI must support optimistic pending states and completion polling / event updates.

---

## 2. System Architecture

```mermaid
flowchart LR
    U["Back Office User\n(Browser SPA)"] -->|"HTTPS + HttpOnly Cookie\nCSRF token"| BFF["Back Office BFF\n(OIDC/SSO + MFA + Session)\nHMAC-SHA256 Signer"]
    BFF -->|"Signed /v1/** requests\nx-principal, x-tenant-key,\nx-role, x-step-up,\nIdempotency-Key"| API["corebank-backend\n(Axum /v1/**)"]
    API --> PG["Sharded PostgreSQL 16\n(RLS + Append-only triggers\n+ HMAC chain)"]
    API --> PULSAR["Apache Pulsar\nledger-commands\nledger-events"]
    PULSAR -->|"Live status stream\n(optional SSE/WS bridge)"| BFF
```

### 2.1 Authentication & BFF Responsibilities
- **Browser Auth:** OIDC/SAML 2.0 enterprise SSO with mandatory hardware/TOTP MFA; short-lived `HttpOnly; Secure; SameSite=Strict` session cookies (no tokens in `localStorage`).
- **Step-Up Authentication:** Trigger fresh MFA challenge before attaching `x-step-up: verified` (valid for a short window, e.g., 5 minutes, scoped to the action).
- **Request Signing:** BFF never exposes `AUTH_HMAC_SECRET` to the browser. It signs every outbound call using length-prefixed HMAC-SHA256 over `(principal, tenant_key, role, step_up, timestamp, nonce, method, path_and_query, idempotency_key, sha256_hex(body))`.
- **Idempotency:** BFF generates a deterministic or UUIDv7 `Idempotency-Key` per user-initiated form submission so retries never double-post deposits, payments, or transfers.
- **Security Headers:** Strict CSP (`default-src 'self'`), `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`.

---

## 3. Roles & Permissions (RBAC Matrix)

Aligned with all 9 Back Office roles implemented in `backend/src/api/auth.rs` and enforced by `backoffice/src/rbac.mjs` + Web UI (`backoffice/public/app.js`):

| Role | Function | Key Access |
|---|---|---|
| `ops_agent` | Operations Agent (Maker) | Accounts, Payments, Freeze, Batches, Schedules (no unfreeze, hold release, recall, AML override, audit, or approvals) |
| `ops_approver` | Operations Approver (Checker) | All `ops_agent` + Unfreeze, Release Hold, Payment Recall, AML Override, Fraud Settings, Change Approval, Dead-Letter Resolve, Integrity Verify, Audit Read |
| `aml_analyst` | AML & Sanctions Analyst | Accounts/Payments/Audit Read, Freeze/Unfreeze, Release Hold, AML Override (non-partner), Fraud Settings |
| `fraud_analyst` | Fraud Operations Analyst | Accounts/Payments/Audit Read, Freeze/Unfreeze, Release Hold, Fraud Settings (no AML override or recall) |
| `reconciliation_analyst` | Reconciliation & Treasury Analyst | Read-only: Accounts, Payments, Reconciliation Breaks, Funding Positions |
| `compliance_officer` | Compliance Officer / MLRO | Freeze, AML Override (non-partner), Fraud Settings, Change Approval, Audit Read + Export, Integrity Verify |
| `auditor` | Auditor (Read-Only) | Strictly read-only across all modules + Audit Export (SHA-256) & Integrity Verify |
| `migration_admin` | Migration Cut-Over Admin | Accounts Read + Migration Batch Dry-Run / Step-Up Commit |
| `platform_admin` | Platform Administrator | Full Back Office & tenant registration access (`x-tenant-key: platform`) |

---

## 4. Functional Modules

### 4.1 Global Shell & Tenant Context
- **Tenant Switcher:** Displays active `tenant_key` and environment badge (`PROD` / `STAGING` / `SANDBOX`). Multi-tenant access requires explicit role mapping in the BFF; switching clears client-side caches.
- **Global Search:** Search by `account_id`, account `identifier`, `payment_id`, `movement_id`, `beneficiary_id`, or `idempotency_key` (strictly tenant-scoped).
- **Command Status Drawer:** Tracks async `202 Accepted` operations (`command_id`, topic, shard, status, submitted timestamp).
- **Notifications / Alerts Banner:** Surfaces unread high-severity alerts (overdue pending payments, reconciliation breaks, expiring holds, pending dual-control approvals).

---

### 4.2 Account Management

#### Screens & Workflows
1. **Account Directory & Search**
   - Filterable, paginated table: Account Identifier, Account ID, Product Code, Status (`open`, `frozen`, `dormant`, `closed`), Dormancy Status, Legal Owner, Opened Date.
   - Quick status indicators for active freezes, active holds, pending closure, or open disputes.
2. **Account Opening**
   - Form: `product_code`, `legal_owner` (party UUID), `beneficial_owners[]`, `opened_on`, optional `initial_funding` (`amount`, `currency`).
   - Client-side validation mirroring server rules; idempotent submission.
3. **Account Detail Workspace (Tabbed)**
   - **Overview & Balances:** Per-currency cards showing `booked`, `available`, `held`, and pending amounts; ownership & beneficial owners list; operating instructions (`mandates`).
   - **Movements & Statements:** Date-range statement generator (capped at **366 days** per backend rule) showing opening/closing booked balances, fees, tax withheld, and downloadable CSV/PDF export.
   - **Holds & Freezes:** Active and historical `hold_details` (kind, reason, amount, currency, `expires_at`, authorising party, status) and `account_freezes` (scope `'full'`, reason, duration, expiry). Includes **Freeze Account**, **Unfreeze Account** (with mandatory reason), and **Release Hold** (`x-step-up` required).
   - **Mandates & Approvals:** View `account_mandates` and pending joint/dual-control `approval_requests`.
   - **Interest & Fees:** Trigger manual **Daily Interest Accrual**, **Interest Capitalisation**, view applied `fee_policies`, and inspect `interest_adjustments`.
   - **Lifecycle (Dormancy & Closure):** View dormancy notices (`dormancy_notices`) and run **Close Account** workflow (optional `residual_account`, `on_date`, pre-flight checklist verifying zero active holds/pending payments/open disputes).
   - **Disputes & Reimbursement:** View/raise transaction disputes and view/decide reimbursement claims (enforcing SoD: `decided_by != raised_by`).
   - **Audit Trail:** Scoped link to the Account Audit Explorer (Section 4.5).
4. **Deposits & Internal Transfers**
   - Manual **Record Inbound Deposit** form (`amount`, `currency`, `channel`, `counterparty`, `value_date`, `booking_date`, `source_of_funds`).
   - **Same-Tenant Internal Transfer** form (`from_account`, `to_account`, `amount`, `currency`, `reference`; backend derives `value_date` from server clock).
5. **FX Conversions**
   - Quote builder (`from_ccy`, `to_ccy`, `amount`) displaying rate, spread, policy bounds, and `expires_at` countdown; **Execute Quote** action before expiry.

#### Existing Backend Endpoints Used
- `POST /v1/accounts`
- `GET /v1/accounts/{id}/balances/{currency}`
- `GET /v1/accounts/{id}/statements?currency=&from=&to=`
- `POST /v1/accounts/{id}/close`
- `POST /v1/accounts/{id}/deposits`
- `POST /v1/transfers`
- `POST /v1/accounts/{id}/conversions/quote`
- `POST /v1/conversions/execute`
- `POST /v1/accounts/{id}/freeze`
- `POST /v1/accounts/{id}/holds/{hold_id}/release`
- `POST /v1/accounts/{id}/interest/accrue`
- `POST /v1/accounts/{id}/interest/capitalise`
- `POST /v1/disputes`
- `POST /v1/reimbursement/claims`
- `POST /v1/reimbursement/claims/{id}/decide`

---

### 4.3 Payment Operations

#### Screens & Workflows
1. **Payments Operations Queue**
   - Filterable list by `status` (`pending`, `completed`, `failed`), `currency`, date range, `instant_requested`, overdue (`expected_by < now()`), and held-for-review.
   - Summary KPI cards: Pending count/value, Aged/Overdue Pending, Held Payments, Failed Today, Returned Today.
2. **Payment Detail & Lifecycle Timeline**
   - Header: Payment ID, source account, beneficiary, amount, currency, fee breakdown, FX details (if any), reservation movement ID, `expected_by`, current status.
   - Timeline assembled from `payment_events`, linked `hold_details`, `screening_decisions`, and ledger `movements`.
   - Operator actions (role-gated):
     - **Submit Outbound Payment** (for ops-assisted payments, `accept_post_funding` flag, idempotency key).
     - **Record Scheme Status** (manual recovery/backfill when webhook delayed; gated to `scheme_webhook`/`platform_admin`).
     - **Record Inbound Return** (with return reason and reference).
     - **Request Payment Recall** (calls `payments::request_recall`; requires reason and approval).
3. **Beneficiaries Management**
   - Per-account beneficiary directory; create beneficiary (`x-step-up` required). Displays screening status of beneficiary.
4. **Bulk Payment Batches**
   - Upload CSV / JSON (enforced `MAX_BATCH_ITEMS = 100` per batch); preview & validate items before submission.
   - Batch detail view showing item-level status, total amount, failed items, and resume action for interrupted batches.
5. **Recurring Payment Schedules**
   - View schedules (`frequency`, `next_run_date`, `status`), run history (`schedule_runs`), and actions to **Create**, **Amend**, **Skip Next Occurrence**, or **Cancel** a schedule.
6. **Operational Reconciliation Dashboard**
   - Powered by `service::reconciliation::reconcile(pool, as_of)` (read-only break detection):
     - `reservation_not_captured`: Completed on scheme side, reservation still held on ledger.
     - `reservation_not_released`: Failed on scheme side, reservation still held.
     - `overdue_pending`: Pending past `expected_by`.
   - Displays break ID, payment ID, kind, currency, amount, plain-language context, age, and links to investigate/resolve.
7. **Funding & Currency Configuration**
   - Read-only / controlled view of `funding_positions` (per-tenant, per-currency confirmed liquidity) and `payment_configs` (rail cut-offs, settlement windows, instant eligibility).

#### Existing Backend Endpoints Used
- `POST /v1/accounts/{id}/beneficiaries`
- `GET /v1/accounts/{id}/beneficiaries`
- `POST /v1/accounts/{id}/payments`
- `GET /v1/payments/{id}`
- `POST /v1/payments/{id}/scheme-status`
- `POST /v1/payments/{id}/return`
- `POST /v1/accounts/{id}/batches`
- `POST /v1/accounts/{id}/schedules`

---

### 4.4 AML, Sanctions Screening & Fraud Controls

Builds directly on existing `screening_decisions`, `screening_overrides`, `hold_details`, `fraud_control_settings`, and `account_freezes` tables (`service::fraud`).

#### Screens & Workflows
1. **Screening Alerts & Case Queue**
   - Unified queue of `screening_decisions` (`decision`: `block` / `allow`) grouped by `origin`:
     - **`ours` / `scheme` blocks:** Clearable by authorized staff (`aml_analyst`, `ops_approver`, `compliance_officer`, `platform_admin`) with mandatory documented `reason` (appends immutable `screening_overrides` + `audit_log`).
     - **`funding_partner` blocks:** **Hard stop** — UI clearly marks as *Non-Overridable* and disables override controls (enforced server-side per FR-418 / DR-17).
   - Case detail shows: matched entity/beneficiary/account, origin, decision timestamp, linked payment(s), prior decisions, and override history.
2. **Fraud Holds Queue**
   - Filterable list of `hold_details` by `kind` (`first_time_beneficiary`, `velocity`, `unusual_amount`, `deposit_hold`, `migration_hold`), `status` (`active`, `released`, `expired`), currency, and time-to-expiry (`expires_at`).
   - Countdown badge highlighting holds nearing the disclosed cap (default **72h**).
   - Action: **Release Hold** (requires `x-step-up: verified`, reason, and dual-control approval if above tenant threshold). Expired holds display as *Lapsed* with release disabled.
3. **Account Freezes & Restrictions**
   - Active freeze register showing account, scope (`full`), reason, `requested_by`, `expires_at`, and elapsed duration.
   - Actions: **Freeze Account** (mandatory reason, positive duration hours) and **Unfreeze Account** (mandatory reason).
4. **AML / Fraud Rules & Thresholds Configuration**
   - View and propose updates to `fraud_control_settings` (per tenant):
     - `first_time_beneficiary_hold` (boolean)
     - `velocity_max_payments_per_day` (integer)
     - `unusual_amount_thresholds` (per-currency decimal map)
     - `hold_expiry_hours` (disclosed cap, default `72`)
   - Note: UI clearly warns when no rule rows exist (*"Controls are inert until configured"*).
   - Changes should route through maker-checker (`tenant_change_requests`) rather than applying unreviewed.
5. **Customer Outflow Limits & Monitoring**
   - View and configure effective-dated `customer_limits` (`POST /v1/limits`, requires `x-step-up`).
6. **Suspicious Activity / Case Investigation (Phase 2 Extension)**
   - Case notes (append-only), evidence attachments (stored in encrypted object storage with SHA-256 digest in DB), SAR/STR filing reference tracking, and escalation workflow to MLRO.

#### Existing Backend Endpoints Used
- `POST /v1/accounts/{id}/freeze`
- `POST /v1/accounts/{id}/holds/{hold_id}/release`
- `POST /v1/limits`
- `POST /v1/change-authority/requests`
- `POST /v1/change-authority/requests/{id}/approve`

---

### 4.5 Audit, Integrity & Governance

#### Screens & Workflows
1. **Audit Trail Explorer**
   - Query by `account_id`, `tenant_key`, `actor`, `action`, `entity_type`, `entity_id`, and `from`/`to` recording dates (UTC).
   - Displays immutable rows: Timestamp (`occurred_at`), Actor, Action, Entity Type/ID, Reason, structured JSON Detail diff viewer.
   - Pagination / cursor support (noting current `GET /v1/accounts/{id}/audit-trail` returns up to 1,000 rows sorted chronologically).
   - **Export:** Signed CSV/JSON export with SHA-256 checksum manifest (export event itself is written to `audit_log`).
2. **Ledger Hash-Chain Integrity Verifier**
   - Allows `auditor` / `platform_admin` to run on-demand verification using `integrity::verify_account_chain_with_keyring()` for a given `(account_id, currency)` (checking `chain_seq` contiguity, `prev_mac`/`tip_mac` links, `key_id` version, and constant-time HMAC verification).
   - Displays verification badge: *Verified* (with tip sequence, `key_id`, verified-at timestamp) or *Integrity Failure* (identifying the broken `movement_id` and `chain_seq`).
3. **Change Authority (Maker-Checker) Queue**
   - Pending, approved, and rejected `tenant_change_requests` across fees, limits, fraud controls, and tenant config.
   - Side-by-side payload diff showing current value vs. proposed value, requester, timestamp, and **Approve / Reject** actions (`x-step-up`, enforces `approver != requester`).
4. **Disclosures & Policy Version History**
   - Read-only timeline of append-only `tenant_disclosures`, `fee_policies`, `interest_terms`, and `customer_limits` with effective dates.
5. **Migration Cut-Over Console** (`migration_admin` only)
   - Manage `migration_batches`: stage openings, stage control totals, declare exceptions, run parity **Dry-Run**, review variance, and **Commit** (`x-step-up` required).

#### Existing Backend Endpoints Used
- `GET /v1/accounts/{id}/audit-trail?from=&to=`
- `POST /v1/fees/policies`
- `POST /v1/change-authority/requests`
- `POST /v1/change-authority/requests/{id}/approve`
- `POST /v1/migration/batches` (+ `/openings`, `/control-totals`, `/exceptions`, `/dry-run`, `/commit`)

---

## 5. Back Office Backend API Surface (Implemented)

All read/queue, AML override, governance, audit export, integrity verification, and ops endpoints below are implemented in `backend/src/api/backoffice.rs` and wired into `backend/src/api/routes.rs` (contract in [back-office-openapi.yaml](back-office-openapi.yaml)):

| Area | Proposed Endpoint | Purpose / Backing Service or Table |
|---|---|---|
| **Accounts** | `GET /v1/accounts` | Paginated search/filter over `accounts` (status, product, owner, identifier, dormancy) |
| **Accounts** | `GET /v1/accounts/{id}` | Account metadata, owners, mandates, dormancy status |
| **Accounts** | `GET /v1/accounts/{id}/movements` | Cursor-paginated ledger movements (`chain_seq`, status, value/booking dates) |
| **Accounts** | `GET /v1/accounts/{id}/holds` | Active & historical `hold_details` for an account |
| **Accounts** | `GET /v1/accounts/{id}/freezes` | Active & historical `account_freezes` for an account |
| **Accounts** | `POST /v1/accounts/{id}/unfreeze` | Expose existing `fraud::unfreeze_account` |
| **Payments** | `GET /v1/payments` | Paginated ops queue (status, currency, overdue, held, date range) |
| **Payments** | `POST /v1/payments/{id}/recall` | Expose existing `payments::request_recall` |
| **Payments** | `GET /v1/accounts/{id}/batches` & `GET /v1/batches/{id}` | Batch list, detail, and item statuses |
| **Payments** | `GET /v1/accounts/{id}/schedules` & `PATCH /v1/schedules/{id}` | List, amend, skip, cancel recurring schedules |
| **Reconciliation** | `GET /v1/reconciliation/breaks` | Expose existing `reconciliation::reconcile` |
| **Reconciliation** | `GET /v1/funding/positions` | Read `funding_positions` and `payment_configs` |
| **AML / Fraud** | `GET /v1/aml/screening-decisions` | Queue of `screening_decisions` (origin, decision, linked entity) |
| **AML / Fraud** | `POST /v1/aml/screening-decisions/{id}/override` | Expose existing `fraud::clear_screening_block` (`x-step-up`) |
| **AML / Fraud** | `GET /v1/fraud/holds` | Cross-account hold queue with expiry filters |
| **AML / Fraud** | `GET /v1/fraud/freezes` | Active/expired freezes register |
| **AML / Fraud** | `GET /v1/fraud/settings` & `PUT /v1/fraud/settings/{setting}` | Read/configure `fraud_control_settings` (or route via change requests) |
| **Audit** | `GET /v1/audit-trail` | Tenant-wide cursor-paginated `audit_log` search (actor, action, entity, date range) |
| **Audit** | `GET /v1/audit-trail/export` | Streaming CSV/JSON export with SHA-256 manifest + audit-log of export |
| **Audit** | `POST /v1/accounts/{id}/integrity/verify` | Expose `integrity::verify_account_chain_with_keyring` |
| **Governance** | `GET /v1/change-authority/requests` | List pending/decided maker-checker requests |
| **Operations (DLQ)** | `GET /v1/ops/dead-letters` & `POST /v1/ops/dead-letters/{id}/resolve` | Inspect tenant-scoped dead-lettered commands (`age_seconds`, retries, owner) and acknowledge/resolve (`x-step-up`, `TR-24`) |
| **Disputes** | `GET /v1/disputes` & `GET /v1/reimbursement/claims` | Queue views for support/ops staff |

---

## 6. Non-Functional Requirements

| Category | Requirement |
|---|---|
| **Performance** | Paginated list queries P95 < 300ms (use indexed columns; never unbounded `SELECT *`). Account detail load P95 < 500ms. |
| **Pagination** | Cursor-based pagination (`cursor`, `limit <= 200`) for `movements`, `payments`, `audit_log`, and `screening_decisions`. |
| **Data Masking & PII** | Mask sensitive beneficiary account numbers/IBANs in list views; reveal only in detail view with role check and optional access-audit log. |
| **Accessibility** | WCAG 2.1 AA compliance (keyboard navigation, ARIA labels, contrast ratios, non-color-only status indicators). |
| **Observability** | Propagate `x-request-id` from browser → BFF → `corebank-backend`; surface request ID in error toasts for rapid troubleshooting. |
| **Error Handling** | Parse RFC 9457 `application/problem+json` responses and display `title` + `detail` + `request_id` clearly; never swallow `403`/`404`/`409` or `funding_partner` hard-stop refusals. |
| **Internationalisation & Time** | Store and filter canonical timestamps in UTC; allow operators to toggle display timezone with explicit UTC offset shown on all audit/value-date fields. Format monetary values using exact decimal strings (never IEEE-754 floats). |
| **Session & Timeout** | Idle timeout 15 minutes; absolute session lifetime 8 hours; automatic logout revokes BFF session and clears cached PII. |

---

## 7. Phased Delivery Plan

1. **Phase 1 — Foundation & Core Ops (MVP):**
   - BFF with OIDC/SSO, MFA, HMAC signing, tenant context, `x-step-up` flow, RFC 9457 error handling.
   - New read endpoints for Accounts, Balances, Movements, Holds, Freezes, Payments, Reconciliation Breaks, and Tenant Audit Trail.
   - Account Directory & Detail, Manual Deposit/Transfer, Payment Queue & Detail, Basic Audit Explorer.
2. **Phase 2 — AML, Fraud & Dual Control:**
   - Add `aml_analyst` and `auditor` roles.
   - Screening Decisions Queue & non-partner override workflow (`funding_partner` hard-stop UI).
   - Cross-account Fraud Holds Queue, Freeze Register, Fraud Settings via Change Authority.
   - Maker-Checker (`tenant_change_requests`) queue and diff viewer.
3. **Phase 3 — Advanced Ops, Integrity & Migration:**
   - Bulk Batch CSV uploader/tracker, Recurring Schedule management, Payment Recall workflow.
   - Ledger Hash-Chain Integrity Verifier UI & signed Audit Export manifests.
   - Disputes/Reimbursement queues & Migration Cut-Over Console.
   - Real-time command completion / alert updates via Pulsar → BFF SSE bridge.

---

## 8. Implemented UX & Local Verification Addendum

- **Dedicated Detail Pages & Browser History:** All entity detail views (`Account`, `Movement / Deposit`, `Payment`, `Hold`, `Audit Event`, and `Account & Settings`) render as standalone SPA pages with a top **← Back** button, clickable breadcrumb path bar, URL-hash deep-linking (`#<tab>/<type>/<id>`), and full browser Back/Forward support (`history.pushState` / `popstate`).
- **Cross-Linking:** Account IDs, Identifiers, Transaction/Movement IDs, Payment IDs, and Audit `entity_type:entity_id` references are clickable hyperlinks across all queues and detail pages.
- **Formatting Standards:** Dates and times render in **UTC** via `Intl.DateTimeFormat("en-GB", { timeZone: "UTC" })` with raw ISO strings preserved on hover (`title`). Monetary amounts render via exact decimal string formatting (never `Number`/`parseFloat`), right-aligned (`2` dp, `0` dp for `JPY`) with **Currency** in a dedicated column.
- **Operational Queues & Controls (`DOM-11`):** Filter bars + cursor-paginated **Load More** controls on Accounts (`status`, `identifier`), Payments (`status`, `overdue_only`, `held_only` + **Overdue** badge), and Audit Trail (`action`, `actor`); step-up **Release Hold** buttons across Account Detail, Hold Detail, and AML Holds Queue; full **Active Freezes Register** table with step-up Unfreeze; and **Dead-Letter Command Queue (`TR-24`)** in Audit & Governance with step-up Acknowledge/Resolve controls.
- **Account Detail Enrichment:** Includes an authenticated BFF Customer PII lookup (`GET /api/customers/{partyId}`, backed by `backend/replay/fixtures/customers.csv` in dev/replay environments or `CUSTOMERS_CSV_PATH` override) and an account-scoped **Account Audit Trail** (`GET /v1/audit-trail?account_id=<id>`).
- **Operator Controls:** Top bar exposes the signed-in account (`<principal> (<role>)`), **Settings** page (operator summary, tenant switch, step-up MFA, role permissions table), and **Log Out**.
- **Synthetic Replay Harness:** `backend/replay/generate_dataset.py` produces deterministic 100-account CSV fixtures (`customers.csv`, `accounts.csv`, `merchants.csv`, `transactions.csv`, `manifest.json`), and `backend/examples/replay_100.rs` replays and verifies Functionality, Audit/Integrity, End of Day, Statements, and Performance against real PostgreSQL (`--target-schema public` supported for live inspection). Full results are documented in [replay-test-report.md](replay-test-report.md).
