# Core Banking Back Office — User Manual

> **Security & Integrity First:** This console protects real financial records with
> strict **fail-closed** controls. If a button is disabled, an action asks for **Step-Up MFA**,
> or a `funding_partner` block refuses override, that is the system protecting customer funds
> and audit integrity by design. Every sensitive action you take is permanently recorded with
> your operator ID, timestamp (UTC), and reason.

This manual is for bank operations staff, AML/compliance analysts, fraud analysts, reconciliation analysts, compliance officers, auditors, and migration administrators using the **Core Banking Back Office** web console (`backoffice/`).

Related documentation: [back-office-spec.md](back-office-spec.md) · [back-office-admin-guide.md](back-office-admin-guide.md)

---

## 1. Signing In & Session Basics

1. Open the Back Office URL provided by your administrator (local default: `http://127.0.0.1:4000`).
2. Enter your **Operator Principal** (your staff ID), **Tenant Key** (e.g., `platform`), and assigned **Role**:
   - `ops_agent` — Operations Agent (maker): accounts, payments, freezes, batches, schedules
   - `ops_approver` — Operations Approver (checker): dual-control approvals, unfreeze, hold release, recalls, overrides, audit read
   - `aml_analyst` — AML & Sanctions Analyst: screening review/override (non-partner), fraud holds/freezes, fraud rules
   - `fraud_analyst` — Fraud Operations Analyst: fraud holds/freezes, unfreeze, fraud rules (no AML override or recall)
   - `reconciliation_analyst` — Reconciliation & Treasury Analyst: read-only accounts, payments, recon breaks, funding positions
   - `compliance_officer` — Compliance Officer / MLRO: AML override, fraud rules, change approval, audit read/export, integrity verify
   - `auditor` — Auditor (read-only): full read access, audit export (SHA-256), and integrity verification
   - `platform_admin` — Platform Administrator: full administrative access
   - `migration_admin` — Migration Cut-Over Admin: migration dry-run and step-up commit
3. Click **Sign In**.

> **Session security:** Sessions expire automatically after **15 minutes of inactivity** or **8 hours total**. When your session expires, you will be prompted to sign in again.

---

## 2. Global Navigation & Controls

| Control | Location | Purpose |
|---|---|---|
| **Environment Badge** | Top bar | Shows the active environment (`LOCAL`, `STAGING`, `PROD`). Always confirm before making changes. |
| **Tenant Switcher** | Top bar | Enter a `tenant_key` and click **Switch**. Switching clears your selected account and resets any active Step-Up MFA grant. |
| **Step-Up Badge / Button** | Top bar & sidebar | High-risk actions require **Step-Up MFA** (`Verify Step-Up MFA`). Once verified, the badge turns green for **5 minutes**. |
| **Signed-In Account Pill** | Top bar | Shows your `<principal> (<role>)`. Click to open **Account & Settings**. |
| **Settings** | Top bar | Opens the **Account & Settings** page (operator profile, active tenant switch, step-up MFA, role permissions table, and **Log Out**). |
| **Refresh** | Top bar | Reloads the active page or tab from `corebank-backend`. |
| **Log Out / Sign Out** | Top bar, Settings & sidebar | Ends your session, clears navigation history, and removes session cookies immediately. |
| **← Back & Breadcrumb Bar** | Detail pages | Shows your current path (e.g., `Accounts / CB-… / Movement …`). Both the **← Back** button and your **web browser Back/Forward buttons** navigate through history; deep-link URL hashes reload directly for Account (`#accounts/account/<id>`), Payment (`#payments/payment/<id>`), and Settings (`#accounts/settings/me`). |

> **Display conventions:** Dates and times are formatted in **UTC** (e.g., `26 Dec 2026, 11:04:38`); hover over any date/time to view the exact raw ISO timestamp. Monetary amounts are rendered via exact decimal string formatting (never floats), right-aligned (`2` dp, or `0` dp for `JPY`) with **Currency** in a dedicated column.

### When Is Step-Up MFA Required?
Click **Verify Step-Up MFA** in the sidebar and enter your 6-digit MFA code (in local dev mode, any value is accepted) before performing any of these actions:
- **Unfreezing** a frozen account
- **Releasing** a fraud hold
- **Overriding** a non-partner AML/sanctions screening block
- **Requesting** a payment recall
- **Updating** fraud control settings
- **Approving** a Change Authority (maker-checker) request
- **Acknowledging or Resolving** a dead-lettered async command (`ops_approver` / `platform_admin`)
- **Committing** a migration batch

---

## 3. Account Management (`Accounts` tab)

### 3.1 Viewing Accounts
- The **Accounts** table lists tenant-scoped accounts with **Status** (`open`, `frozen`, `dormant`, `closed`) and **Identifier** filters, cursor-paginated **Load More**, clickable **Account ID** and **Identifier** links, Product Code, Status, Active Holds count, and Opened Date.
- Click an **Account ID**, **Identifier**, or **Inspect** to open the dedicated **Account Detail** page (`Accounts / <identifier>`).

### 3.2 Account Detail Page
- **Summary:** Account ID, status badge, product code, operating instructions (`any` vs. `all` joint approval), Freeze/Unfreeze, and Verify Integrity controls.
- **Customer PII:** Displays Full Name, Customer Ref, Email, Date of Birth, Address, City, Postcode, Locale, Segment, and Party ID when available from the customer directory.
- **Recent Movements / Deposits:** Lists `chain_seq`, clickable **Transaction ID**, right-aligned **Amount**, separate **Currency**, direction (`credit`/`debit`), channel, status, and booking date. Click any **Transaction ID** or **Inspect** to open the dedicated **Movement / Deposit Detail** page (`Accounts / <identifier> / Movement <id>`).
- **Holds & Freezes:** Displays active/historical holds (kind, amount, currency, status, expiry timestamp) and freeze count. Click **Inspect** on any hold to open the dedicated **Hold Detail** page, or (after verifying Step-Up MFA) click **Release (Step-Up)** on an active hold to release it directly.
- **Account Audit Trail:** Displays every audited change affecting the account (`occurred_at`, `actor`, `action`, clickable `entity_type:entity_id`, `reason`). Click **Inspect** to view the full JSON `detail` payload on the **Audit Event Detail** page.

### 3.3 Freezing & Unfreezing an Account
- **Freeze:** Click **Freeze Account**, enter a mandatory reason. The account is frozen with `scope: full` for 24 hours and logged to `audit_log`.
- **Unfreeze:** Verify **Step-Up MFA**, click **Unfreeze Account (Step-Up)**, and enter a mandatory reason.

### 3.4 Verifying Ledger Integrity
1. In the **Account Detail** panel, enter the currency (e.g., `USD`).
2. Click **Verify Integrity**.
3. The console calls `POST /api/v1/accounts/{id}/integrity/verify` to check contiguous `chain_seq`, `tip_mac`, and HMAC signatures:
   - **Verified:** Displays the number of checked movements and `tip_seq`.
   - **INTEGRITY FAILURE:** Stop operations on the account and escalate immediately to your administrator following the runbook in [back-office-admin-guide.md](back-office-admin-guide.md).

---

## 4. Payment Operations & Reconciliation (`Payments & Recon` tab)

### 4.1 Reconciliation Breaks
Displays read-only discrepancies detected between scheme/payment state and the ledger:
- **`reservation_not_captured`:** Payment completed on the scheme side, but the ledger capacity reservation is still held.
- **`reservation_not_released`:** Payment failed on the scheme side, but the ledger reservation is still held.
- **`overdue_pending`:** Payment is still `pending` past its `expected_by` timestamp.

### 4.2 Payments Queue, Detail Page & Recalls
- Filter by **Status** (`pending`, `completed`, `failed`), **Overdue Only**, and **Held Only**, and paginate via **Load More**. Pending payments past `expected_by` display a red **Overdue** badge alongside separate **Amount** / **Currency** columns and active hold badges.
- Click any **Payment ID** or **Inspect** to open the dedicated **Payment Detail** page (`Payments / Payment <id>`) with live `GET /api/v1/payments/{id}` status, beneficiary ID, timestamps, failure reason, and a clickable **Account ID** link to jump straight to Account Detail.
- To request a recall: verify **Step-Up MFA**, click **Recall**, and enter a justification. (A recall records a `recall_request` event; it does not directly reverse finalized scheme settlement.)

### 4.3 Funding Positions
Shows per-currency available liquidity, whether the route is confirmed, and the funding partner.

### 4.4 Bulk Payment Batches
1. Enter the source **Account ID** and **Currency**.
2. Paste a JSON array of items (`1` to `100` items max):
   ```json
   [{"beneficiary_id": "<uuid>", "amount": "25.00", "reference": "inv-001"}]
   ```
3. Click **Submit Batch**. The BFF automatically attaches an `Idempotency-Key` so retries do not duplicate the batch.

### 4.5 Recurring Schedules
1. Enter an **Account ID** and click **Load Schedules**.
2. Use **Skip** to skip the next occurrence or **Cancel** to cancel an active schedule.

---

## 5. AML, Sanctions Screening & Fraud Controls (`AML & Fraud` tab)

### 5.1 Screening Decisions Queue
Every screening decision displays its **Origin** (`ours`, `scheme`, or `funding_partner`), **Decision** (`block` / `allow`), and **Reason Code**:
- **`ours` / `scheme` blocks:** Clearable by authorized roles (`aml_analyst`, `ops_approver`, `compliance_officer`, `platform_admin`). Verify **Step-Up MFA**, click **Override (Step-Up)**, and enter a mandatory justification. Overrides are permanently recorded in `screening_overrides` and `audit_log`.
- **`funding_partner` blocks:** **Hard stop (Non-Overridable).** The override button is disabled in the UI and refused with `409 Conflict` by the backend. Do not attempt to bypass; escalate to Compliance / MLRO.

### 5.2 Fraud Holds Queue & Active Freezes Register
- **Fraud Holds Queue:** Displays cross-account holds (`first_time_beneficiary`, `velocity`, `unusual_amount`, `deposit_hold`, `migration_hold`) with separate **Amount** and **Currency** columns, status, and expiry timestamp. Click **Inspect** to open the **Hold Detail** page (`AML & Fraud / Hold <id>`) or **Release (Step-Up)** on an active hold (requires Step-Up MFA and `hold_release` permission). Holds automatically lapse after their disclosed expiry cap (default `72` hours).
- **Active Freezes Register:** Displays all currently active account freezes (`Account`, `Scope`, `Reason`, `Requested By`, `Expires`) with a direct **Unfreeze (Step-Up)** action for authorized roles.

### 5.3 Fraud Control Settings
- If no settings exist, the console displays: **"Controls are inert until configured."**
- Select a setting key (`hold_expiry_hours`, `first_time_beneficiary_hold`, `velocity_max_payments_per_day`, or `unusual_amount_thresholds`), enter a valid JSON value (e.g., `48`, `true`, or `{"USD":"5000"}`), verify **Step-Up MFA**, and click **Save (Step-Up)**.

---

## 6. Audit Trail & Governance (`Audit & Governance` tab)

### 6.1 Searching, Inspecting & Exporting the Audit Trail
- The **Audit Trail** table displays immutable records (`When`, `Actor`, `Action`, clickable `Entity`, `Reason`) with **Action** and **Actor** filters and **Load More** cursor pagination. Click any `account:<id>` or `payment:<id>` entity link to jump directly to its detail page, or click **Inspect** to open the dedicated **Audit Event Detail** page (`Audit Trail / Event #<id>`) with the full JSON payload.
- To export: choose **From** and **To** dates (max 366-day range) and **Format** (`CSV` or `JSON`), then click **Download Export**.
- The console displays the **`X-Content-SHA256`** checksum returned by the backend (both CSV and JSON are downloaded verbatim as raw bytes so the checksum matches byte-for-byte). Save this checksum alongside the downloaded file for auditor evidence. Every export automatically records an `audit_log_exported` entry in `audit_log`.

### 6.2 Dead-Letter Command Queue (`TR-24`)
- Displays async commands that failed permanently or exhausted retries (`command_type`, `command_id`, `account_id`, `error_reason`, `retry_count`, `age`, `owner`, `status`).
- Authorized approvers (`ops_approver`, `platform_admin`) can verify **Step-Up MFA** and click **Ack** (assigns ownership & marks `acknowledged`) or **Resolve (Step-Up)** (marks `resolved` with an optional resolution note; every transition is audited).

### 6.3 Change Authority (Maker-Checker)
- Displays pending, applied, and rejected `tenant_change_requests`.
- Authorized approvers can verify **Step-Up MFA** and click **Approve (Step-Up)** on pending requests. Self-approval (`approver == maker`) is blocked by the backend.

### 6.4 Disputes & Reimbursement Claims
- Read-only operational queues showing open transaction disputes and reimbursement claims for the active tenant.

---

## 7. Migration Cut-Over (`Migration` tab)

Restricted to **`migration_admin`** and **`platform_admin`**:
1. Enter the **Batch ID**.
2. Click **Run Dry-Run Parity Gate** to verify staged openings, control totals, and tolerances. Inspect the JSON output for any variance.
3. Once parity passes, verify **Step-Up MFA** and click **Commit Batch (Step-Up)** to atomically commit the migration batch.

---

## 8. Common Error Messages

Errors display in the red banner at the top of the screen with a **`req <id>`** correlation ID. Share that ID with support/engineering when escalating.

| Error | Meaning | What to Do |
|---|---|---|
| `401 Unauthorized` | Session expired or missing login. | Sign out and sign back in. |
| `403 Forbidden: step-up authentication required` | Action requires fresh MFA. | Click **Verify Step-Up MFA** and retry. |
| `403 Forbidden: role '...' is not permitted` | Your role cannot perform this action. | Request a colleague with the required role or contact your admin. |
| `404 Not Found` | Resource does not exist or belongs to another tenant. | Verify the active **Tenant** in the top bar and the resource UUID. |
| `409 Conflict` | Domain refusal (e.g., `funding_partner` hard stop, already frozen, expired hold). | Read the detail message; hard stops cannot be overridden. |
| `422 Unprocessable Entity` | Business or schema validation error (e.g., invalid currency precision or malformed payload). | Check the highlighted field/format in the error banner and retry. |
| `502 Upstream error` | BFF could not reach `corebank-backend`. | Contact your administrator to verify backend connectivity. |
