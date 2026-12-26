# Core Banking — Database Schema Documentation

The ledger database runs on **PostgreSQL 16** and comprises **59 tables** managed by versioned `sqlx` migrations in [backend/migrations/](../backend/migrations/0001_initial_schema.sql) (`0001` through `0017`). [backend/schema.sql](../backend/schema.sql) is kept in lockstep and verified by [schema_source_of_truth.rs](../backend/tests/schema_source_of_truth.rs).

---

## 1. Sharding & Partitioning Architecture

* **Physical Cluster Sharding (`DR-20`, `TR-15`):** Each tenant is routed to a dedicated PostgreSQL cluster/pool by `ShardRouter` keyed on `tenant_key`. All tables for a tenant live in the same shard so internal transfers, owner-level limits, funding positions, and idempotency keys execute within a single shard-local ACID transaction.
* **In-Shard Declarative Partitioning (`0007_shard_partitioning.sql`):** Within each shard, `event_outbox` is natively partitioned via `PARTITION BY HASH (account_id)` into **16 leaf partitions** (`event_outbox_p0`..`event_outbox_p15`) with `PRIMARY KEY (account_id, seq)` and `UNIQUE (account_id, event_id)`.

---

## 2. Core Entity Relationships

```mermaid
erDiagram
    tenants ||--o{ products : "owns"
    tenants ||--o{ operations : "idempotency"
    tenants ||--o{ funding_positions : "funds"
    products ||--o{ accounts : "instantiates"
    accounts ||--o{ account_owners : "owned by"
    accounts ||--o{ balances : "holds currency"
    balances ||--o{ movements : "records"
    movements ||--o{ event_outbox : "emits"
    accounts ||--o{ payments : "initiates"
    beneficiaries ||--o{ payments : "receives"
    accounts ||--o{ interest_accruals : "accrues"
    accounts ||--o{ disputes : "raises"
```

---

## 3. Table Catalogue (59 Tables)

### 3.1 Tenancy, Disclosures & Change Authority

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `tenants` | `tenant_key` | Registered tenants (`name`, `status` active/suspended, `require_funding_route` (`0017`), `actor`, `created_at`). |
| `tenant_disclosures` | `id` | Append-only versioned disclosures per `(tenant_key, doc_type, product_code, jurisdiction, version)`. |
| `tenant_change_authority` | `tenant_key` | Maker/checker governance settings per tenant (`mode`, `rules` JSONB, `actor`, `updated_at`). |
| `tenant_change_requests` | `id` | Pending/applied/rejected configuration change requests (`tenant_key`, `change_class`, `payload`, `maker`, `why`, `status`). |
| `tenant_change_approvals` | `id` | Append-only approval/rejection decisions linked to `tenant_change_requests(id)`. |

### 3.2 Products, Accounts, Ownership & Core Ledger

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `products` | `id` | Tenant-scoped product definitions (`UNIQUE (tenant_key, code)`, `pays_interest`, `eligible_currencies`, `fee_schedule`, `min_balance`). |
| `accounts` | `id` | Customer accounts (`product_id`, `identifier`, `status`, `operating_instructions`, `dormant_since`, `reactivated_on`, `opened_on`, `terms_snapshot`). |
| `ownership_relationships` | `id` | Versioned, time-bounded ownership/related-party evidence between `from_account` and `to_account`. |
| `account_owners` | `(account_id, party_id, role)` | Legal and beneficial owners per account (`role`). |
| `balances` | `(account_id, currency)` | Per-account, per-currency balance buckets (`origin`, `created_on`, `market_marker`, `tenant_key`, `last_seq`, `tip_mac`, `key_id`, `debit_policy`, `negative_cause`, `negative_since` (`0017`)). |
| `movements` | `id` | Append-only ledger movements (`account_id`, `currency`, `amount`, `direction`, `status`, `value_date`, `booking_date`, `channel`, `counterpart_movement_id`, `ownership_class`, `initiated_by`, `approved_by`, `tenant_key`, `chain_seq`, `row_mac`, `key_id`). |
| `operations` | `(tenant_key, idempotency_key)` | Tenant-scoped command idempotency store (`result` JSONB, `created_at`). |
| `suspense` | `id` | Unapplied/suspense items (`account_id`, `currency`, `amount`, `reason`, `status`). |

### 3.3 FX & Pricing

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `fx_rates` | `(tenant_key, from_ccy, to_ccy)` | Reference FX rates per tenant. |
| `fx_quotes` | `id` | Time-bounded FX conversion quotes (`account_id`, `credit_account`, `from_ccy`, `to_ccy`, `rate`, `spread`, `expires_at`, `status`). |
| `fx_pricing_policies` | `tenant_key` | Tenant-scoped FX spread/markup bounds (`0004_fx_pricing_policies.sql`). |

### 3.4 Payments, Beneficiaries, Schedules, Batches & Funding

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `beneficiaries` | `id` | Account-scoped payment beneficiaries (`account_id`, `name`, `currency`, `scheme_details` JSONB). |
| `payment_configs` | `(tenant_key, currency)` | Currency rail cut-offs, settlement windows, and instant eligibility. |
| `payments` | `id` | Outbound payments (`account_id`, `beneficiary_id`, `currency`, `amount`, `status`, `reservation_movement_id`, `expected_by`, `instant`, `tenant_key`). |
| `scheme_status_mappings` | `(scheme, scheme_code)` | Maps external rail status codes to internal payment states. |
| `payment_events` | `id` | Payment lifecycle event history (`payment_id`, `schedule_id`, `event_type`, `detail`). |
| `payment_schedules` | `id` | Recurring payment instructions (`account_id`, `beneficiary_id`, `frequency`, `next_run_date`, `status`). |
| `schedule_runs` | `(schedule_id, run_date)` | Idempotent execution log for due schedule runs (`payment_id`). |
| `payment_batches` | `id` | Bulk payment batch headers (`account_id`, `currency`, `total_amount`, `status`). |
| `payment_batch_items` | `id` | Individual items in a batch (`batch_id`, `beneficiary_id`, `amount`, `payment_id`, `outcome`). |
| `funding_positions` | `(tenant_key, currency)` | Tenant-level confirmed funding liquidity (`available`, `updated_at`). |
| `screening_decisions` | `id` | Sanctions/AML screening outcomes (`account_id`, `beneficiary_id`, `decision`, `origin`). |

### 3.5 Authority, Limits, Fraud, Dormancy & Fees

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `account_mandates` | `id` | Authorized signatories and mandate roles per account (`account_id`, `principal`, `role`). |
| `approval_requests` | `id` | Dual-control / joint-account approval requests (`account_id`, `operation`, `payload`, `status`). |
| `customer_limits` | `id` | Effective-dated customer outflow limits (`tenant_key`, `customer_id`, `scope`, `effective_from`, `limit_amount`). |
| `hold_details` | `id` | Detailed hold metadata linked to `movements(id)` and `accounts(id)`. |
| `fraud_control_settings` | `(tenant_key, setting)` | Tenant fraud velocity and threshold settings. |
| `account_freezes` | `id` | Active/expired account freezes (`account_id`, `scope`, `reason`, `expires_at`). |
| `screening_overrides` | `id` | Append-only operator overrides for screening hits. |
| `dormancy_settings` | `(tenant_key, setting)` | Tenant inactivity thresholds for dormancy notices/transitions. |
| `dormancy_notices` | `id` | Issued dormancy notices per account (`account_id`, `issued_on`). |
| `fee_policies` | `id` | Effective-dated product fee schedules (`tenant_key`, `product_code`, `effective_from`). |

### 3.6 Disputes & Reimbursement

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `disputes` | `id` | Customer transaction disputes (`account_id`, `movement_id`, `currency`, `amount`, `status`). |
| `dispute_deadlines` | `id` | Regulatory/scheme SLA deadlines per dispute. |
| `dispute_events` | `id` | Append-only dispute state transitions (`dispute_id`, `movement_id`, `kind`). |
| `dispute_clock_settings` | `(tenant_key, clock)` | Tenant dispute SLA clock configuration. |
| `reimbursement_markets` | `(tenant_key, market)` | Market-specific reimbursement rules and caps. |
| `reimbursement_claims` | `id` | Fraud/APP reimbursement claims (`account_id`, `paid_movement_id`, `status`, `decision_basis`). |

### 3.7 Interest Engine

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `interest_terms` | `id` | Append-only effective-dated interest rate tiers (`(tenant_key, product_code)` FK, `currency`, `effective_from`). |
| `interest_accruals` | `id` | Append-only daily Act/365 accrual records (`account_id`, `currency`, `accrual_date`, `accrued_amount`). |
| `interest_postings` | `id` | Append-only monthly capitalisation records (`account_id`, `movement_id`, `period_start`, `period_end`, `rounding_residue`, `rounding_attributed_to` (`0017`)). |
| `interest_adjustments` | `id` | Append-only interest reversals/corrections (unique `target_id` where `kind = 'posting_reversal'`). |

### 3.8 Migration

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `migration_batches` | `id` | Cut-over batch headers (`tenant` FK to `tenants`, `status`). |
| `migration_openings` | `id` | Staged opening balances (`batch_id`, `account_id`, `currency`, `opening_balance`, `opening_accrued`). |
| `migration_open_items` | `id` | Staged open items/holds (`UNIQUE (batch_id, source_account_id, (payload->>'currency')) WHERE kind = 'hold'`). |
| `migration_shadows` | `id` | Parallel-run shadow ledger comparisons (`batch_id`, `account_id`). |
| `migration_history` | `id` | Append-only historical movement imports. |
| `migration_documents` | `id` | Append-only migrated customer documents. |
| `migration_control_totals` | `id` | Staged control totals for parity gate verification. |
| `migration_exceptions` | `id` | Append-only declared `A-14` migration exceptions. |
| `migration_tolerance_settings` | `(tenant_key, kind)` | Tenant parity tolerance thresholds. |

### 3.9 Audit Log, Transactional Outbox & Command Dead Letters

| Table | Primary Key | Key Columns & Purpose |
|---|---|---|
| `audit_log` | `id` | Append-only audit trail (`occurred_at`, `actor`, `action`, `entity_type`, `entity_id`, `detail`, `reason`, `tenant_key`, `account_id`). |
| `event_outbox` | `(account_id, seq)` | **Hash-partitioned (`HASH (account_id)`, 16 partitions `event_outbox_p0..p15`)** transactional outbox (`event_id`, `tenant_key`, `account_id`, `movement_id`, `currency`, `event_type`, `schema_version`, `payload`, `created_at`, `published_at`). |
| `command_dead_letters` | `id` | Tenant-scoped dead-letter / stuck command operator queue (`0017`, `UNIQUE (tenant_key, command_id)`, `topic`, `command_type`, `payload`, `error_reason`, `retry_count`, `status`, `owner`, `created_at`, `updated_at`, `resolved_at`, `resolved_by`, `resolution_note`). |

---

## 4. Database-Enforced Invariants & Triggers

* **Append-Only Enforcement (`reject_mutation()` & `reject_truncate()`):** Installed on **16 tables** (`movements`, `audit_log`, `interest_terms`, `customer_limits`, `screening_overrides`, `dispute_events`, `fee_policies`, `migration_history`, `migration_documents`, `migration_exceptions`, `tenant_disclosures`, `tenant_change_approvals`, `interest_accruals`, `interest_postings`, `interest_adjustments`, and `event_outbox` / `event_outbox_p*`).
  * `DELETE` and `TRUNCATE` (`0009_security_hardening.sql`) are unconditionally rejected on all 16 tables.
  * `movements` `UPDATE` is restricted to `status`/`reason` with an explicit transition allowlist (`received -> cleared|held|failed|cancelled`, `held -> cleared|failed|cancelled`, `cleared -> reversed`, `cleared credit -> held`). `chain_seq`, `row_mac`, `tenant_key`, and `key_id` are frozen at insertion (`0008`/`0016`).
  * `event_outbox` (including `event_outbox_p0`..`p15`) `UPDATE` is restricted strictly to setting `published_at` from `NULL` to non-`NULL`.
* **Hash-Chained Tamper-Evident Ledger Signing (`0008`/`0010`/`0014`/`0016`):** Each movement allocates a contiguous per-`(account_id, currency)` `chain_seq` from `balances.last_seq` inside the same ACID transaction, chains its length-prefixed `HMAC-SHA256` `row_mac` from the previous movement's `balances.tip_mac` using the active key in `MacKeyRing` (`LEDGER_HMAC_SECRET`, `LEDGER_HMAC_KEY_ID`, `LEDGER_HMAC_RETIRED_KEYS`, cached once via `OnceLock`), stamps `balances.key_id` and `movements.key_id` atomically via `movements_sync_key_id`, and verifies historical chains cleanly via `verify_account_chain_with_keyring`. Verification uses constant-time `verify_slice` and detects field tampering, middle deletions, reordering, and tail deletions.
* **Fee Uniqueness & Reimbursement SoD (`0009_security_hardening.sql`):** Partial unique index `movements_fee_unique_idx` enforces unique `(account_id, reference)` where `channel = 'fee' AND reference IS NOT NULL`; check constraint `reimbursement_claims_sod_chk` (`NOT VALID` for pre-existing rows, enforced on all new/updated rows) prevents `decided_by` from matching `raised_by`.
* **Fail-Closed Row-Level Security & Role Separation (`0010`–`0013`, `0017`, `backend/scripts/setup_db_roles.sql`):** Fail-closed RLS policies isolate **28 tables** (**18** direct tenant-scoped tables incl. `command_dead_letters`, **9** core account/ledger tables, and `audit_log`; the remaining 31 supporting tables rely on service/API tenant joins and shard isolation) for non-owner runtime roles whenever `app.tenant_key` is set via `db::begin_tenant_tx` / `db::set_tenant_context`. Migration `0013` denormalizes indexed `tenant_key` onto `balances`, `movements`, and `payments` (auto-populated and spoof-checked by `BEFORE INSERT` trigger `set_tenant_key_from_account()`), eliminating join overhead on hot-path RLS, and adds partial expression index `audit_log_detail_account_idx`. `setup_db_roles.sql` separates `corebank_migrator` (DDL owner), `corebank_app` (runtime least-privilege: no `DELETE`, `TRUNCATE`, `TRIGGER`, or `REFERENCES`), and `corebank_worker` (`BYPASSRLS` for cross-tenant `outbox_relay` / `scheduler`, still no `DELETE`/`TRUNCATE`/`TRIGGER`), verified automatically by `backend/scripts/bootstrap_db_security.sh` (`make db-security-verify` — **12/12 checks**).
* **Audit Backfill Trigger (`audit_log_backfill_columns`):** Automatically populates `audit_log.account_id` and `audit_log.tenant_key` on `INSERT` when omitted (`0006_audit_backfill_trigger.sql`).
* **Hot-Path Indexes:** Secondary indexes cover `event_outbox (seq) WHERE published_at IS NULL`, `event_outbox (tenant_key, account_id, seq)`, `event_outbox (movement_id)`, `audit_log (account_id, occurred_at, id)`, `audit_log (tenant_key, occurred_at, id)`, `audit_log (tenant_key, id DESC)`, `accounts (status, opened_on, id DESC)`, `payments (status, expected_by)`, `payments (tenant_key, status, submitted_at, id DESC)`, `screening_decisions (decision, origin, created_at, id DESC)`, `hold_details (status, expires_at, id DESC)`, `payment_schedules (status, next_run_date)`, `fee_policies`, and `customer_limits` (including `0015_backoffice_indexes.sql`).
