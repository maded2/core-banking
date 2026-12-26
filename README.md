# core-banking

**A security- and integrity-first, auditable, multi-currency, multi-tenant core banking
domain — built as a customer sub-ledger in Rust and PostgreSQL, specified from
requirements through to enforced behaviour.**

> **Security & Integrity First:** Every layer is built to **fail closed**, **prevent silent
> mutation**, and **prove tamper-evidence** — exact decimal money (no floats), append-only
> triggers blocking `UPDATE`/`DELETE`/`TRUNCATE`, per-account `HMAC-SHA256` hash chains
> (`chain_seq` / `tip_mac`), fail-closed PostgreSQL Row-Level Security, least-privilege DB
> roles, signed 9-role RBAC across API/BFF/UI, step-up MFA, and immutable audit trails with
> SHA-256 export manifests.

`core-banking` is the domain core for a core banking platform serving three operating
models: a **new bank launch**, a **core replacement** (with a transactional migration
engine and parity gate), and **BaaS / embedded finance** (product and configuration
tenancy). It covers accounts and multi-currency balances, deposits, outbound payments
via a clearing partner, internal transfers and FX conversion, savings interest, fees,
authority and limits, fraud controls, statements, disputes, dormancy, closure, and
migration.

The repository is both an implementation and a decision record: every enforced behaviour
traces back to a numbered requirement (`FR-*`), a recorded decision (`DR-*`), or a
documented open question — and is pinned by an acceptance test running against real
PostgreSQL.

---

## What it does

- **Accounts & money** — one account identity with up to eight currency balances
  (GBP, EUR, USD, HKD, SGD, JPY, AUD, CNY/offshore CNH), exact decimal money with
  currency-aware exponents (JPY has no minor unit), and distinct booked / available /
  pending / held semantics.
- **Deposits & credits** — receive → clear/hold/fail lifecycle, holds with reason and
  expiry, linked reversals (never edits), and automatic balance creation on credit for
  product-eligible currencies. Inbound credits on non-open or dormant accounts route to
  suspense with a single-resolution path.
- **Payments out** — beneficiaries, FX-quoted submission, scheme status mapping, returns
  and recalls, funding-position reservations, recurring schedules, batches, and
  fail-closed funding gates.
- **Transfers & FX** — atomic internal transfers with ownership-evidence classification
  (third-party transfers fail closed without evidence), directional FX conversion with
  explicit refusal when a rate is missing.
- **Interest** — daily accrual on closing booked balances (value-dated), tiered rates
  (marginal or whole-balance), monthly capitalisation, reversals and restatements,
  effective-dated configuration, and migrated opening accrual paid exactly once.
- **Authority, limits & fraud** — mandate roles with structural segregation, joint-account
  `any`/`all` operating instructions, per-currency customer limits aggregated by legal
  owner, first-time-beneficiary holds, velocity checks, unusual-amount thresholds,
  freeze/unfreeze, and contrast-tested screening overrides (staff-clearable vs
  funding-partner hard stop).
- **Statements, disputes & reconciliation** — per-currency and consolidated statements,
  value-dated temporal balance snapshots from cut-over onward, dispute clocks,
  reconciliation breaks, and configuration-driven (inert until policy-signed) reimbursement
  machinery.
- **Lifecycle, dormancy & fees** — closure with a preview that refuses stranded money,
  negative balances, future-dated movements or open suspense; policy-driven dormancy
  scanning and reactivation; tenant/product fee policies, sweeps, event fees and waivers.
- **Migration** — unknown-source book intake, staged openings, carried open items across
  the seam (a carried hold reduces availability without changing booked balance), shadow
  settlements, history and documents as issued, a generated seam disclosure, a parity
  gate (reconcile or declare an explicit `A-14` exception), and an **atomic cut-over**
  that commits as one transaction.
- **Tenancy** — tenant registry and status control, per-tenant products, interest terms,
  fees, limits, versioned effective-dated disclosures, jurisdiction scope, and
  configurable change-authority governance (passthrough / single approver / maker-checker
  / committee quorum).

---

## Technical highlights

### Exact money, fail-closed by construction
All amounts use `rust_decimal` — no floats anywhere in the money path — with
currency-specific exponents and display rounding. Missing FX rates, unknown products or
currencies, invalid ownership evidence, unwired funding, and unmapped scheme statuses all
**refuse with a plain-language reason** rather than defaulting or guessing. The domain
error is a small closed set (`Db` / `Validation` / `NotFound` / `Refused{reason}`), and
every refusal carries a message a customer or operator can act on.

### Append-only ledger and defense-in-depth security
The schema (58 tables) uses PostgreSQL triggers on 16 tables to reject edits and
`TRUNCATE` (`0009_security_hardening.sql`) on posted history, paired with
transactional per-`(account_id, currency)` `chain_seq` counters, `balances.tip_mac`
hash-chaining, and constant-time `HMAC-SHA256` `row_mac` signatures
(`LEDGER_HMAC_SECRET`, migrations `0008`/`0010`) to detect field tampering, middle
deletions, reordering, and tail deletions. PostgreSQL Row-Level Security (RLS) isolates
17 tenant-scoped tables when `app.tenant_key` is set (`0010_ledger_prev_mac_and_rls.sql`),
and `backend/scripts/setup_db_roles.sql` separates `corebank_migrator` from
least-privilege `corebank_app` (automated & verified by
`backend/scripts/bootstrap_db_security.sh`). Corrections are new linked movements, never
updates: deposit/transfer reversals, fee waivers, and interest reversals are guarded by
partial unique indexes and row locks so they can happen once. Fee charges are uniquely
indexed per `(account_id, reference)`, and reimbursement claims enforce segregation of
duties at both service and database levels. Attribution (`initiated_by`, `approved_by`)
is frozen at the database level, and illegal backward movement-state transitions are
rejected by trigger.

### Concurrency safety and universal idempotency
Money paths open their transaction before checking lifecycle, balances or limits, acquire
sorted `FOR UPDATE` row locks on `(account_id, currency)` and owner-scoped limit rows, and
re-check committed state before acting — closing lost-update and double-spend races
across payments, FX, transfers, reversals, fees, disputes and claims. Operations are keyed
on `(tenant_key, idempotency_key)`; replays return the existing record marked as such, and
interrupted payment batches resume per item. Concurrency behaviour is pinned by tests
using parallel task joins.

### Transactional outbox and event stream
Every movement write and state flip records a canonical event in the `event_outbox` table
**inside the same ACID transaction** (`DR-22`). A publish seam (`publish_pending`) drains
events in sequence order behind an `EventPublisher` trait, partitioned by
`(tenant_key, account_id)` for per-account ordering. `reconciliation::detect_divergence`
checks the ledger against the stream, closing the gap between committed money and emitted
events.

### Transactional, tenant-aware migration
`migration::commit_batch` wraps the whole cut-over in one transaction: a mid-book failure
moves nothing and leaves the book staged and retryable. Product lookups are scoped to the
batch tenant, beneficiary keys are per source account, zero and negative opening balances
are carried under `DR-14`, and commitment requires either control totals reconciled through
the parity gate or an explicit `A-14` declared exception.

### Effective-dated, non-retroactive configuration
Interest terms, fee policies, customer limits, disclosures and change-authority rules are
versioned and effective-dated — a past figure stays the past figure. Tenant configuration
uses composite keys where isolation matters (`interest_terms` carries a composite
`(tenant_key, product_code)` foreign key), shaped for shard-per-tenant partitioning
(`DR-20`). Interest is defined precisely: closing booked balance, value-dated, Act/365
fixed, capitalised monthly, rounded once at capitalisation.

### Auditable specification, measured quality
The system was built story-by-story using strict ATDD (Red → Green → Refactor → Commit):
37 stories across 10 epics, followed by a six-workstream remediation (WS 2.1–2.6) that
hardened balance math, interest, concurrency, idempotency, triggers, migration and
outboxing.

| Metric | Value |
|---|---|
| Tests | **435** (across **84 suites**, including P0–P2 hardening, P4 HTTP/worker suites and R1–R13 remediation acceptance suites) |
| Mocks | **Zero in domain/DB** — all ledger & API tests execute real SQL against real PostgreSQL and triggers |
| Lints | `cargo fmt --check` + `clippy --all-targets -- -D warnings`: **0 warnings** |
| Schema & Migrations | 58 tables via `sqlx::migrate!` (`backend/migrations/0001..0015`); migrations are the single source of truth (CI verifies the schema matches `backend/schema.sql`); append-only & `TRUNCATE` triggers on 16 tables; RLS on 17 tenant-scoped tables |

---

## Architecture

| Layer | Choice |
|---|---|
| Language | Rust (edition 2024) |
| Data | PostgreSQL via `sqlx` (tokio runtime); single canonical schema; UUIDv7 keys; JSONB config |
| Async | Tokio multi-thread runtime; `axum` `/v1` HTTP API + async domain-service APIs + advisory-locked workers |
| Core design | Customer sub-ledger: 23 service modules, `api` (`/v1`, `/metrics`, HMAC/step-up auth, RFC 9457, 30s timeout, 1 MiB limit), `workers` (Pulsar relay & scheduler) |
| Errors | Closed domain error enum mapped to RFC 9457 Problem Details on HTTP; every refusal carries an actionable reason |
| Dev environment | Docker Compose (`postgres:16` + Pulsar 3.3.6), optional `localemu` for EKS/RDS, GitHub Actions CI, Makefile |

The domain core is deliberately scoped as the **customer sub-ledger**. Double-entry
General Ledger postings (nostro, suspense, interest expense, tax withholding, fee income,
FX position) and correspondent nostro reconciliation belong to a downstream GL consumer
reading the outbox event stream — not to this crate.

---

## Getting started

Prerequisites: Rust toolchain and Docker (postgres:16 + Pulsar via `make up`). `localemu`
(k3d EKS + emulated RDS) is optional and used only for the cloud-emulation path.

```bash
make up                  # start local PostgreSQL 16 + Pulsar (auto-bootstraps dev/.env)
make test                # cargo test against PostgreSQL (435 tests)
make db-security-verify  # bootstrap DB roles and verify immutability + RLS controls
make check               # cargo fmt --check + cargo clippy -- -D warnings
make build               # cargo build
make run                 # start the HTTP server + periodic scheduler (+ optional outbox relay)
make psql                # open psql into local PostgreSQL
```

**API surface (R11):** `/v1` covers account opening, balances, audit trail,
statements, deposits, beneficiaries (add/list), payments (submit, scheme
status, status, return), batches, schedules, freeze/hold release, interest,
closure, conversions, transfers, limits, fee policies, change authority,
disputes, reimbursement, and migration (receive, stage openings/control
totals/exceptions, dry-run, commit). All keyed commands accept the
`Idempotency-Key` header (body field is the fallback). The remaining
service functions (mandate/approval rails, fraud-setting administration,
dispute investigation, dormancy scans, fee sweeps, statement search/export,
reconciliation breaks, shadow settlements) are **Rust-API-only** by design —
they are operator tools invoked from the worker/binary, not customer-facing
endpoints.

Set `DATABASE_URL` if you use an external PostgreSQL instance, and run
`make migrate` (or let `main` apply `backend/migrations/` automatically at startup;
production deployments should run migrations as a dedicated job — see `RUN_MIGRATIONS`).

**Migration policy (R9):** `RUN_MIGRATIONS` defaults to `false`. Replicas never
auto-migrate at boot; run `make migrate` (or `cargo sqlx migrate run`) as a
dedicated, single-instance job before rolling new binaries. Local dev can set
`RUN_MIGRATIONS=true` on a single instance.

---

## Repository map

| Path | What it is |
|---|---|
| [`backend/`](./backend/) | Rust domain core (`src/`), canonical schema (`schema.sql`), synthetic replay harness (`replay/`, `examples/replay_100.rs`), and acceptance/unit tests (`tests/`) |
| [`backoffice/`](./backoffice/) | Zero-dependency Node.js BFF + Web SPA for Account Management, Payments/Recon, AML/Fraud, Audit & Governance, and Settings |
| [`docs/replay-test-report.md`](./docs/replay-test-report.md) | 100-account synthetic replay & Back Office verification report (Functionality, Audit, EOD, Statements, Performance) |
| [`SALES.md`](./SALES.md) | Capability overview for decision-makers, measured quality evidence, and **Appendix A**: enforced behaviour deep-dive |
| [`CHECKPOINT.md`](./CHECKPOINT.md) | Status snapshot — what is decided, delivered, open, and next |
| [`problem-analysis.md`](./problem-analysis.md) | Requirements baseline (v0.3): FRs, BRs, NFRs, success criteria, assumptions and risks |
| [`technical-requirements.md`](./technical-requirements.md) | Technical requirements baseline: cloud, API-first, 99.99%, ACID + events, and their tensions |
| [`open-questions-options.md`](./open-questions-options.md) | Options analysis with external evidence and least-regret defaults |
| [`decisions.md`](./decisions.md) | Append-only decision record (DR-01 … DR-22): what was decided, why, and what it forces |
| [`decisions-to-make.md`](./decisions-to-make.md) | Working checklist of outstanding decisions with sign-off rules |
| [`user-stories.md`](./user-stories.md) | Story map: 37 stories across 10 epics |
| [`implementation-plan.md`](./implementation-plan.md) | Part 1 alignment + Part 2 remediation plan (WS 2.1–2.6) and deliverables |
| [`dev/`](./dev/) | Local development environment (Docker Compose, env files) |

---

## Status & what's next

**Delivered today:** the customer sub-ledger domain core, versioned `/v1` HTTP API
(`axum` with tenant isolation, signed `x-role` RBAC + customer owner/mandate checks,
length-prefixed `AUTH_HMAC_SECRET` signatures with `Idempotency-Key`/`path_and_query`/nonce
replay protection, step-up enforcement, optional `INTERNAL_LISTEN_ADDR` ops listener,
`/metrics`, security headers, and RFC 9457 Problem Details),
multi-cluster tenant sharding (`ShardRouter` via `SHARD_URLS`/`TENANT_SHARDS`),
native `HASH (account_id)` partitioning on `event_outbox` (`0007_shard_partitioning.sql`),
secured per-shard Pulsar command bus (`wss://`, `PULSAR_JWT_TOKEN`, `COMMAND_BUS_HMAC_SECRET`),
per-shard Pulsar WebSocket outbox relay + advisory-locked periodic workers,
hash-chained tamper-evident movement signing (`LEDGER_HMAC_SECRET` with per-balance
`chain_seq` + `tip_mac` + constant-time `HMAC-SHA256`), `BEFORE TRUNCATE` triggers,
tenant RLS policies, automated DB role verification (`make db-security-verify`),
`sqlx::migrate!` migrations (`0001..0015`, adding fail-closed RLS hardening,
`audit_log` RLS, denormalized `tenant_key` RLS, `MacKeyRing` `key_id` rotation,
and Back Office query indexes), the zero-dependency **Back Office BFF + Web SPA**
([`backoffice/`](./backoffice/): 9-role RBAC, dedicated detail pages with
breadcrumbs & browser Back/Forward history, cross-linked Account/Payment/Transaction
IDs, Customer PII lookup, Account Audit Trail, Account & Settings, and Log Out),
the deterministic **100-account synthetic replay & verification harness**
(`backend/replay/generate_dataset.py` + `backend/examples/replay_100.rs` verifying
Functionality, Audit/Integrity, EOD, Statements, and Performance — see
[Replay Test Report](docs/replay-test-report.md)), and full test coverage against
real PostgreSQL.
See [System Architecture & Infrastructure](docs/architecture.md), [Security Controls & Hardening](docs/security.md), [API & Pulsar Messaging](docs/api-and-pulsar-messaging.md), [Database Schema](docs/database-schema.md), [Back Office User Manual](docs/back-office-user-manual.md), and [Back Office Admin Guide](docs/back-office-admin-guide.md).
All blocking questions are closed; 26 non-blocking questions remain documented with the
choice made — policy-gated regimes (reimbursement, jurisdiction composition, legal PSP)
ship inert by configuration until policy sign-off.

**Next, deliberately staged:**
- **Downstream General Ledger consumer** (`DR-21`, `DR-22`, `TR-06`/`TR-08`/`TR-09`) — consume the Pulsar `ledger-events` topic to post double-entry counterpart legs and perform nostro reconciliation (`FR-423`).
- **Operational verifications** — scheme access per currency (`A-09`), offshore CNH clearing (`A-16`), and a funding partner per currency (`A-17`), each of which could remove a currency rather than change a requirement.

---

## License

MIT — see [`LICENSE`](./LICENSE).
