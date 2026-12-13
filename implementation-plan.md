# Implementation Plan — `SALES.md` Alignment & Customer Sub-Ledger Remediation

**Date:** 2026-12-13  
**Status:** Part 1 completed (`SALES.md` aligned to `backend/`); Part 2 **completed** — WS 2.1–2.6 delivered (22 commits; suite 319 tests, clippy 0 warnings).

## Architectural Decisions Locked In

1. **Plan Before Edits:** Changes are sequenced and gated on explicit review.
2. **Immediate Scope (`Part 1` — Zero `backend/` Changes) `[x] Completed`:** Update [`SALES.md`](./SALES.md) so every technical claim, table cell, and Appendix A bullet is 100% truthful against the existing `backend/` code and 239-test suite, without modifying any Rust or SQL files.
3. **General Ledger Boundary:** `corebank-backend` is scoped as the **customer sub-ledger**. Double-entry General Ledger counterpart postings (Nostro, Suspense GL, Interest Expense, Withholding Tax Payable, Fee Income, FX Position/Spread PnL, Rounding Residue) and `FR-423` nostro statement reconciliation belong to a **downstream GL consumer over Pulsar events** (`DR-21` / `TR-06`).

---

## Part 1 — Update `SALES.md` to Match Current Code (No `backend/` Changes) `[x] Completed`

**Target File:** [`SALES.md`](./SALES.md)  
**Verification Gate:** Confirmed `git diff` touches **only** `SALES.md`, all 15 quoted refusal strings in `SALES.md` match live `backend/src/` code (`0` dead-code quotes remain), and `cargo test --manifest-path backend/Cargo.toml` passes `239 / 239` tests.

### Step 1.1 — Position as Customer Sub-Ledger & Calibrate Elevator Pitch ([`SALES.md`](./SALES.md#L11-L15))
- **Lines 13–14:**
  - Change *"an append-only ledger where every mutation is attributed, every rate and limit is effective-dated and never retroactive"* to:
    *"an append-only **customer sub-ledger** where every mutation is attributed, **interest rates, fee policies, customer limits and disclosures** are effective-dated and never retroactive"*.
  - Why: Accurately reflects the sub-ledger boundary (downstream GL via Pulsar) and avoids implying `fx_rates` ([`backend/schema.sql`](./backend/schema.sql#L278-L283)) is effective-dated today.

### Step 1.2 — Calibrate Multi-Tenancy & Idempotency Claims in Overview ([`SALES.md`](./SALES.md#L25-L105))
- **Line 25 (Operating modes table — BaaS row) & Lines 71–73 (One platform, many tenants):**
  - Replace *"True multi-tenancy... with platform-level guarantees"* and *"isolation enforced structurally (composite tenant keys), not by convention"* with accurate wording:
    *"Product and configuration tenancy: each tenant gets isolated products, interest terms (enforced by a composite `(tenant_key, product_code)` foreign key), fee policies, customer limits, disclosures, and its own change-authority governance — shaped for shard-per-tenant partitioning (`DR-20`)."*
  - Why: Only `interest_terms` carries a composite tenant FK today ([`backend/schema.sql`](./backend/schema.sql#L1068-L1070)), while operational/settings tables (`fx_rates`, `payment_configs`, `operations`, fraud/dormancy/dispute settings) and `migration::commit_batch` product lookup remain platform-scoped in v0.1.
- **Line 39 (Payments out) & Line 83 (Differentiators — Idempotency rails) & Line 103 (Database schema):**
  - Scope idempotency accurately to the rails implemented today: **internal transfers, bulk payment batches, recurring schedule runs, daily interest accruals, monthly interest postings, and fee sweeps/events**.
  - On Line 103, adjust *"composite tenant keys"* to *"tenant-scoped configuration keys (`interest_terms` composite FK)"*.

### Step 1.3 — Calibrate Interest, Statements & Migration Summary Bullets ([`SALES.md`](./SALES.md#L46-L70))
- **Line 48 (Interest):**
  - Change *"Savings interest settles on closure; accrued interest includes migrated opening figures"* to:
    *"Savings interest settles on closure; reported accrued interest includes migrated opening figures from the cut-over date (post-cutover accruals capitalise automatically; payout of pre-migration opening accrual is held open as a documented product boundary)."* *(Superseded by WS 2.2: the migrated opening figure is reported from the cut-over date and paid exactly once, at the first posting — SALES.md carries the closed wording.)*
  - Why: Matches [`backend/src/service/interest.rs`](./backend/src/service/interest.rs#L326-L353) vs [`interest.rs`](./backend/src/service/interest.rs#L532-L549) and the documented boundary in [`backend/src/service/migration.rs`](./backend/src/service/migration.rs#L28-L30).
- **Line 56 (Evidence & disputes):**
  - Change *"time-travel balances as of any past date (FR-706 — reproducing what the customer saw)"* to:
    *"value-dated temporal balance snapshots as of any date from cut-over onward (FR-706 — computed over movements by value date)"*.
  - Why: Matches [`backend/src/service/statements.rs`](./backend/src/service/statements.rs#L10-L13) (movements use current lifecycle `status`, and pre-cutover `migration_history` rows are retrieved separately via `migration_history_for`).
- **Line 66 & Line 68 (Migration):**
  - Clarify on Line 66 that a carried hold reduces availability while keeping `deposits::balance_view` booked balance unchanged.
  - Clarify on Line 68 that when control totals are supplied (without an `A-14` declared exception), the parity gate blocks commitment until differences beyond tolerance are explained; books without control totals record the `A-14` scoping note in the seam disclosure ([`backend/src/service/migration.rs`](./backend/src/service/migration.rs#L627-L659)).

### Step 1.4 — Update "What ships today — and what's wired next" with Downstream Pulsar GL Architecture ([`SALES.md`](./SALES.md#L123-L135))
- Expand **"Today"** to state clearly that `corebank-backend` is the **customer sub-ledger domain library**, verified sequentially across 239 acceptance and unit tests against PostgreSQL.
- Expand **"Next integration & hardening steps"** to explicitly document:
  1. **HTTP API & authentication layer (`TR-02`, `TR-12`)** — exposing the Rust library over a versioned, authenticated API.
  2. **Transactional outbox, Pulsar event publishing & downstream General Ledger (`DR-21`, `TR-06`, `TR-08`, `BR-03`, `FR-423`)** — projecting atomic sub-ledger movements to Pulsar, where a **downstream General Ledger consumer** posts double-entry house/nostro/income/expense legs and performs `FR-423` correspondent nostro reconciliation.
  3. **Concurrency serialization & shard-wide tenant keys (`NFR-02`, `DR-20`, `TR-15`)** — adding row-level `FOR UPDATE` locking for concurrent traffic, universal command idempotency keys (single payments, deposits, FX execution), and shard-wide `tenant_key` propagation across operational and migration tables.
  4. **Policy-gated regimes** (`Q-36`/`Q-30`, `Q-29`, `Q-41`) — unchanged, activating by configuration once policy sign-off lands.

### Step 1.5 — Fix All Contradicted / Overstated Bullets in Appendix A ([`SALES.md`](./SALES.md#L155-L281))
1. **A.1 (Joint `'all'` instructions):** Scope to internal transfers via the second-holder approval rail (`authority.rs`), with outbound payment/batch/conversion surfaces staged next.
2. **A.2 (JPY minor unit):** Clarify `Money` validation, FX conversion quotes, and interest capitalisation validate and round to whole yen.
3. **A.3 (Deposit reversals):** Remove the dead-code quote (`this movement has already been reversed` at [`backend/src/service/deposits.rs:295`](./backend/src/service/deposits.rs#L294-L296)) and state accurately which surfaces enforce once-only reversal/return guards today vs. staged single-reversal locking for deposits and transfers.
4. **A.3 (Dormant inbound credit):** Distinguish `credits::credit` suspense routing on non-open/dormant accounts from direct `deposits::deposit` lifecycle permissions under `FR-107`.
5. **A.4 (Funding gates & Scheme mappings):** Clarify per-payment threshold comparison against `funding_positions.available`, and distinguish declared `scheme_status_mappings` from versioned/attributed migration batch mappings.
6. **A.6 (Interest engine):** Replace unreachable dead-code tier quotes (`tier bands must ascend by threshold`, `no tier band covers this balance`) with the three tested refusals in [`backend/tests/us404_configuration.rs`](./backend/tests/us404_configuration.rs#L340-L398): `tiered rates require a non-empty list of bands`, `the last tier band must be unbounded (up_to null)`, and `tier band 'rate' must be a non-negative amount`.
7. **A.7 & A.9 (Lifecycle & Fraud holds):** Quote the active `authority::check_lifecycle` refusal pattern and `funding partner blocks are hard stops and cannot be overridden (FR-418, DR-17)`, and clarify fraud hold release behaviour on subsequent `ACSC` scheme completion events.
8. **A.10 (Statements & Time travel):** Clarify payment reservation fee reporting, value-dated snapshots over current movement statuses, active `fx_rates` consolidation, and `migration_history_for` retrieval for pre-cutover history.
9. **A.15 & A.17 (Migration parity, Idempotency & Triggers):** Clarify `A-14` seam disclosure when totals are omitted, scope idempotency claims to implemented rails (including `"in_progress"` batch lockouts), and specify the 15 append-only trigger-protected tables and `movements` mutable lifecycle columns (`status`, `reason`).

---

## Part 2 — `backend/` Engineering Remediation Plan (Customer Sub-Ledger Blueprint) `[ ] Pending`

Execute the following six workstreams in strict ATDD order (`Red → Green → Refactor`), preserving the **customer sub-ledger** scope (no internal double-entry GL tables).

```mermaid
flowchart TD
    S1["Workstream 2.1: Canonical Sub-Ledger Balance & Statement Math"]
    S2["Workstream 2.2: Interest Engine & Single-Reversal Guards"]
    S3["Workstream 2.3: Concurrency Row-Locking & Universal Idempotency"]
    S4["Workstream 2.4: Trigger, Authority, Fraud & Lifecycle Hardening"]
    S5["Workstream 2.5: Transactional & Tenant-Aware Migration Engine"]
    S6["Workstream 2.6: Transactional Outbox for Downstream Pulsar GL"]

    S1 --> S2 --> S3 --> S4 --> S5 --> S6
```

### Workstream 2.1 — Canonical Sub-Ledger Balance & Statement Math
- [x] **1. Unify `booked` & `available` SQL calculations:**
  - Extract a single helper `compute_balance_snapshot(executor, account_id, currency, as_of_opt)` shared by [`deposits.rs`](./backend/src/service/deposits.rs#L349-L400), [`statements.rs`](./backend/src/service/statements.rs#L86-L134), [`interest.rs`](./backend/src/service/interest.rs#L118-L128), [`fees.rs`](./backend/src/service/fees.rs#L471-L486), and [`lifecycle.rs`](./backend/src/service/lifecycle.rs#L122-L132).
  - Fix double-subtraction of `'held'` debits in `statements::snapshot` (`booked` excludes `'held'` debits; `available = booked - held_credits - held_debits - pending_credits - pending_debits`, ensuring `pending_debits` (`direction = 'debit' AND status = 'received'`) are not subtracted twice).
- [x] **2. Fix per-currency statement fees & FX fee minor-unit rounding:**
  - Filter `Statement.fees` in [`statements.rs`](./backend/src/service/statements.rs#L196-L205) by `currency = req.currency` (counting captured/non-cancelled payment fees plus `channel = 'fee'` movements minus `channel = 'fee-waiver'`).
  - Add `.round_dp(settlement_ccy.exponent())` in [`fees.rs`](./backend/src/service/fees.rs#L311) so `JPY` fee conversions never write fractional yen (`BR-04`).

### Workstream 2.2 — Interest Engine & Single-Reversal Guards
- [x] **1. Fix `parse_tiers` ascending-band check ([`interest.rs`](./backend/src/service/interest.rs#L238-L265)):**
  - Move `prev = up_to;` outside `if let (Some(u), Some(p))` and reject any band following an unbounded (`up_to: null`) band; add descending-tier and multi-null tests in [`us404_configuration.rs`](./backend/tests/us404_configuration.rs).
- [x] **2. Reconcile `accrued_interest()` and `post_accrued()` ([`interest.rs`](./backend/src/service/interest.rs#L326-L353), [`L532-L549`](./backend/src/service/interest.rs#L532-L549)):**
  - Exclude accruals on or before `max(period_end)` in `interest_postings` from `accrued_interest()` so accrued-not-posted resets cleanly after monthly capitalisation.
  - Include uncommitted `migration_openings.opening_accrued` (when `covered_until.is_none()`) in `post_accrued()` so migrated opening accrual is paid once at first month-end or closure.
  - Guard `reverse_posting` when `net == Decimal::ZERO` so no zero-amount movement violates `CHECK (amount > 0)`.
- [x] **3. Prevent duplicate deposit and transfer reversals:**
  - Add a partial unique index `CREATE UNIQUE INDEX movements_single_reversal_idx ON movements (counterpart_movement_id) WHERE channel IN ('deposit-reversal', 'transfer-reversal', 'fee-waiver')` (and lock original movement rows `FOR UPDATE`) in [`deposits.rs`](./backend/src/service/deposits.rs#L279-L345) and [`transfers.rs`](./backend/src/service/transfers.rs#L373-L492), checking `view.available` rather than `view.booked` on transfer reversal.

### Workstream 2.3 — Concurrency Row-Locking & Universal Idempotency
- [x] **1. Serialize balance & limit checks inside transactions (`NFR-01`, `NFR-02`):**
  - Begin `tx = pool.begin().await?` *before* checking lifecycle, `available` balance, or `customer_limits`.
  - Acquire `SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE` (sorted by `(account_id, currency)` when locking two accounts/currencies in transfers or conversions to prevent deadlocks).
  - Acquire owner-scoped locks across **all** `legal_owner` rows (`fetch_all` ordered by `party_id` in [`limits.rs`](./backend/src/service/limits.rs#L138-L147)) and scope `daily_out` aggregation to `tenant_key`.
  - Wrap multi-step writes in `credits.rs`, `conversion.rs` (`UPDATE fx_quotes ... WHERE id = $1 AND status = 'open'`), `disputes.rs`, `reimbursement.rs`, `fees.rs`, `fraud.rs`, and `change_authority.rs` inside single `sqlx::Transaction` blocks.
- [x] **2. Universal tenant-scoped idempotency & resumable batches (`TR-14`, `TR-21`):**
  - Re-key `operations` to `PRIMARY KEY (tenant_key, idempotency_key)`.
  - Add `idempotency_key` to `SubmitPaymentRequest`, `DepositRequest`, `CreditRequest`, and `ExecuteRequest`.
  - Make `batches::submit_batch` resume unprocessed `payment_batch_items` (`WHERE outcome = 'pending'`) when recovering an `"in_progress"` batch.
- [x] **3. Concurrency test suite:**
  - Add `backend/tests/concurrency_safety.rs` using `tokio::join!` to verify parallel debits, parallel FX quote executions, parallel reversals, and parallel claim payouts never double-spend or double-pay.

### Workstream 2.4 — Trigger, Authority, Fraud, Funding & Lifecycle Hardening
- [x] **1. Freeze attribution & illegal backward transitions in `reject_mutation()` ([`schema.sql`](./backend/schema.sql#L1177-L1199)):**
  - Add `OR NEW.initiated_by IS DISTINCT FROM OLD.initiated_by OR NEW.approved_by IS DISTINCT FROM OLD.approved_by` and forbid transitions out of terminal movement states (`cleared` → `cancelled`/`failed`, `failed` → `cleared`, `cancelled` → `cleared`).
- [x] **2. Unify authority, joint `'all'` instructions, schedules & limits:**
  - Enforce `operating_instructions == 'all'` and `limits::check_outflow` across outbound payments, batches, conversions, and `authority::decide_approval`.
  - Validate `require_initiate` when creating schedules and store the authorising principal on `payment_schedules` so `run_due_schedules` checks/attributes the mandate holder rather than failing on `"schedule-engine"`.
  - Check destination `eligible_currencies` and auto-create `balances` rows on internal transfers and conversions; forbid cross-tenant transfers (`TR-17`).
- [x] **3. Close fraud, funding, dispute & lifecycle gaps:**
  - Reserve/decrement `funding_positions.available` inside `submit_payment` (and restore on funding/scheme failure before settlement).
  - In `fraud::release_hold`, check if a `scheme_status` `'completed'` event was already recorded while held and automatically finalize the payment and capture its reservation.
  - In `disputes::resolve_dispute`, set `status = CASE WHEN current_date > due_on THEN 'breached' ELSE 'met' END` on open deadlines.
  - In `lifecycle::close_account`, refuse closure with an actionable message if any balance is negative (`< 0`), future-dated movements exist, or held `suspense` entries remain unresolved; route payouts to `dormant` receiving accounts through `suspense` (`FR-312`).
  - In `lifecycle::scan_dormancy`, filter `last_activity` to customer-initiated non-failed movements (excluding `channel IN ('fee', 'fee-waiver', 'interest-capitalisation', 'interest-settlement', 'interest-reversal')` and `status IN ('failed', 'cancelled')`).
  - In `credits::resolve_suspense(..., apply: true)`, re-verify `eligible_currencies` and ensure the `balances` row exists before crediting.

### Workstream 2.5 — Transactional & Tenant-Aware Migration Engine
- [x] **1. Atomic cut-over commit:** Wrap `migration::commit_batch` ([`migration.rs`](./backend/src/service/migration.rs#L587-L1098)) in a single database transaction (passing `&mut tx` into internal account-opening, beneficiary, schedule, hold, shadow, and document helpers) so mid-batch failures roll back cleanly (`TR-14`).
- [x] **2. Tenant isolation:** Scope `products` lookups in `stage_account_opening` / `stage_open_item` by `tenant_key = batch.tenant` and open migrated accounts via `open_account_in_tenant` (`FR-1109`).
- [x] **3. Zero & negative opening balances:** Handle `opening_balance == 0` (open balance row with zero movement, matching `open_account`) and `opening_balance < 0` (`direction = 'debit', amount = abs(opening_balance)` per `DR-14`).
- [x] **4. Per-account beneficiary keys:** Key `beneficiary_map` by `(source_account_id, source_beneficiary_id)`.
- [x] **5. Mandatory parity or exception:** Require either `totals_count > 0` or an explicit `A-14` `declared_exception` before `commit_batch` succeeds (`FR-1111`).

### Workstream 2.6 — Transactional Outbox for Downstream Pulsar GL Consumer (`DR-21`, `TR-06`, `TR-08`, `BR-03`)
- [x] **1. Append-only outbox table:** Add `event_outbox` to `schema.sql`:
  - Columns: `(seq BIGSERIAL PRIMARY KEY, event_id UUID UNIQUE, tenant_key TEXT NOT NULL, account_id UUID NOT NULL, currency TEXT, event_type TEXT NOT NULL, schema_version INT NOT NULL, payload JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), published_at TIMESTAMPTZ)`.
  - Record canonical sub-ledger accounting attributes (`channel`, `direction`, `amount`, `currency`, `value_date`, `booking_date`, `fee_breakdown`, `withholding_tax`, `fx_quote_id`, `rate`, `spread`) inside the **same ACID transaction** as every `movements` write (`TR-08`).
- [x] **2. Per-account ordered Pulsar relay:** Partition/key Pulsar messages by `(tenant_key, account_id)` to guarantee per-account ordering (`TR-09`) so the **downstream General Ledger service** deterministically derives double-entry Nostro, Suspense, Interest Expense, Tax Withholding, Fee Income, and FX Position postings without coupling GL chart-of-accounts structure into `corebank-backend`. *(Delivered as the publish seam per DR-22 / decision (a): `publish_pending` drains in `seq` order behind an `EventPublisher` trait; the broker relay is deployment-layer.)*
