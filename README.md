# core-banking

**A security- and integrity-first, auditable, multi-currency, multi-tenant core banking
domain — built as a customer sub-ledger in Rust and PostgreSQL, specified from
requirements through to enforced behaviour.**

> **Security & Integrity First:** Every layer is built to **fail closed**, **prevent silent
> mutation**, and **prove tamper-evidence** — exact decimal money (no floats), append-only
> triggers blocking `UPDATE`/`DELETE`/`TRUNCATE`, per-account `HMAC-SHA256` hash chains
> (`chain_seq` / `tip_mac` / `key_id`), fail-closed PostgreSQL Row-Level Security across
> 58 tables, 3-role DB separation, signed RBAC across API (11 roles) and Back Office
> BFF/UI (9 roles), step-up MFA, and immutable audit trails with SHA-256 export manifests.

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
error is a small closed set (`Db` / `Migration` / `Validation` / `NotFound` / `Refused{reason}`), and
every refusal carries a message a customer or operator can act on.

### Append-only ledger and defense-in-depth security
The schema (59 tables) uses PostgreSQL triggers on 16 tables to reject edits and
`TRUNCATE` (`0009_security_hardening.sql`) on posted history, paired with
transactional per-`(account_id, currency)` `chain_seq` counters, `balances.tip_mac`
hash-chaining, and constant-time `HMAC-SHA256` `row_mac` signatures with `MacKeyRing`
key-versioning (`LEDGER_HMAC_SECRET`, `LEDGER_HMAC_KEY_ID`, `LEDGER_HMAC_RETIRED_KEYS`,
migrations `0008`/`0010`/`0014`/`0016`) to detect field tampering, middle deletions,
reordering, and tail deletions. Fail-closed PostgreSQL Row-Level Security (RLS) isolates
58 tables (all tenant- and account-scoped tables; only global scheme-code dictionary `scheme_status_mappings` is non-tenant, migrations
`0010`–`0013`, `0017`–`0018`) whenever `app.tenant_key` is set via `db::begin_tenant_tx` / `db::with_tenant_scope`, and
`backend/scripts/setup_db_roles.sql` separates `corebank_migrator` (DDL owner),
least-privilege `corebank_app` (fail-closed RLS runtime), and `corebank_worker`
(`BYPASSRLS` cross-tenant background workers), automated & verified (13/13 checks) by
`backend/scripts/bootstrap_db_security.sh`. Corrections are new linked movements, never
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
`(tenant_key, account_id)` for per-account ordering. `outbox::detect_divergence`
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
| Tests | **467** (across **91 suites**: 451 PostgreSQL integration & property/stateful fuzzing + 16 unit, plus `backend/fuzz/` libFuzzer targets) + **12** Back Office BFF & fuzzing tests + **13/13** DB security checks (`make db-security-verify`) |
| Code Coverage | **90.57%** Rust workspace line coverage (`16,694 / 18,432` lines; `84.21%` regions; `80.51%` functions via `cargo llvm-cov --workspace --all-targets`, gate `>= 80%`) — **91.07%** across domain `service/` (`11,358 / 12,472` lines), **95.09%** `api/` (`routes.rs` `97.40%`, `auth.rs` `94.55%`, `backoffice.rs` `92.97%`), **91.31%** `workers/` (`outbox_relay.rs` `92.00%`, `command_bus.rs` `91.69%`, `scheduler.rs` `88.83%`); Back Office BFF **95.25%** lines (`rbac.mjs` `100.00%`, `hmac.mjs` `100.00%`, `server.mjs` `92.21%`) |
| Mocks | **Zero in domain/DB** — all ledger & API tests execute real SQL against real PostgreSQL and triggers |
| Lints | `cargo fmt --check` + `clippy --all-targets -- -D warnings`: **0 warnings** |
| Schema & Migrations | 59 tables via `sqlx::migrate!` (`backend/migrations/0001..0018`); migrations are the single source of truth (verified against `backend/schema.sql`); append-only & `TRUNCATE` triggers on 16 tables; fail-closed RLS on 58 tables |
| Formal Verification | **16 Quint models** (all passing `typecheck`, `test`, and 500-sample `inv_all` simulation) covering every customer transaction + **11 Kani harnesses** (`#[cfg(kani)]`) — see [docs/formal-verification.md](docs/formal-verification.md) and [formal/README.md](formal/README.md) |

---

## Architecture

| Layer | Choice |
|---|---|
| Language | Rust (edition 2024) |
| Data | PostgreSQL via `sqlx` (tokio runtime); single canonical schema; UUIDv7 keys; JSONB config |
| Async | Tokio multi-thread runtime; `axum` `/v1` HTTP API + async domain-service APIs + advisory-locked workers |
| Core design | Customer sub-ledger: 24 service modules, `api` (`/v1`, `/metrics`, HMAC/step-up auth, RFC 9457, 30s timeout, 1 MiB limit), `workers` (Pulsar relay, command bus & scheduler), plus `backoffice/` Node.js BFF/SPA |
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
make test                # cargo test against PostgreSQL (467 tests)
make test-backoffice     # Back Office BFF, RBAC & fuzzing tests (11 tests)
make fuzz-test           # property/stateful Rust fuzzing + Back Office fuzzing suites
make verify-formal       # typecheck, test, and simulate all 16 Quint formal models
make verify-kani         # run all 11 Kani Rust bounded model checking harnesses
make db-security-verify  # bootstrap 3 DB roles and verify immutability + RLS (12/12 checks)
make check               # cargo fmt --check + cargo clippy --all-targets -- -D warnings
make build               # cargo build
make run                 # start the HTTP server + periodic scheduler (+ optional outbox relay)
make psql                # open psql into local PostgreSQL
```

**API surface (R11 + Back Office Phases 1–3):** `/v1` covers account opening/listing/detail,
balances, movements, holds, freezes/unfreeze, tenant & per-account audit trails (+ SHA-256
export), ledger hash-chain verification, statements, deposits, beneficiaries (add/list),
payments (submit, queue, recall, scheme status, status, return), batches (submit, list,
detail), schedules (create, list, amend/skip/cancel), AML screening queue/override, fraud
holds/freezes/settings, reconciliation breaks, funding positions, dead-letter queue
(`ops/dead-letters`), interest, closure,
conversions, transfers, limits, fee policies, change authority (list/submit/approve),
disputes (list/raise), reimbursement (list/file/decide), and migration (receive, stage
openings/control totals/exceptions, dry-run, commit). All keyed commands accept the
`Idempotency-Key` header (body field is the fallback). Lower-level domain operations
(mandate/approval rails, dispute investigation, dormancy scans, fee sweeps, statement
search/export, reimbursement payout, shadow settlements) remain **Rust-API-only** operator
primitives invoked from workers or service binaries.

**Migration policy (R9):** `RUN_MIGRATIONS` defaults to `false`. Replicas never
auto-migrate at boot; run `RUN_MIGRATIONS_ONLY=true` (dedicated K8s pre-sync job as
`corebank_migrator`) or `make migrate` before rolling new binaries. Local dev can set
`RUN_MIGRATIONS=true` on a single instance alongside `ALLOW_INSECURE_DEV_AUTH=true`.

---

## Repository map

| Path | What it is |
|---|---|
| [`backend/`](./backend/) | Rust domain core (`src/`), canonical schema (`schema.sql`), synthetic replay harness (`replay/`, `examples/replay_100.rs`), and acceptance/unit tests (`tests/`) |
| [`backoffice/`](./backoffice/) | Zero-dependency Node.js BFF + Web SPA for Account Management, Payments/Recon, AML/Fraud, Audit & Governance, Migration, and Settings |
| [`docs/replay-test-report.md`](./docs/replay-test-report.md) | 100-account synthetic replay & Back Office verification report (Functionality, Audit, EOD, Statements, Performance) |
| [`SALES.md`](./SALES.md) | Capability overview for decision-makers, measured quality evidence, and **Appendix A**: enforced behaviour deep-dive |
| [`CHECKPOINT.md`](./CHECKPOINT.md) | Status snapshot — what is decided, delivered, open, and next |
| [`problem-analysis.md`](./problem-analysis.md) | Requirements baseline (v0.3): FRs, BRs, NFRs, success criteria, assumptions and risks |
| [`technical-requirements.md`](./technical-requirements.md) | Technical requirements baseline: cloud, API-first, 99.99%, ACID + events, and their tensions |
| [`open-questions-options.md`](./open-questions-options.md) | Options analysis with external evidence and least-regret defaults |
| [`decisions.md`](./decisions.md) | Append-only decision record (DR-01 … DR-25): what was decided, why, and what it forces |
| [`decisions-to-make.md`](./decisions-to-make.md) | Working checklist of outstanding decisions with sign-off rules |
| [`user-stories.md`](./user-stories.md) | Story map: 37 stories across 10 epics |
| [`implementation-plan.md`](./implementation-plan.md) | Part 1 alignment + Part 2 remediation plan (WS 2.1–2.6) and deliverables |
| [`dev/`](./dev/) | Local development environment (Docker Compose, env files) |

---

## Status & what's next

### Available & Running

| Component | Endpoint / Location | What's Available |
|---|---|---|
| **Core Banking API** (`corebank-backend`) | `http://127.0.0.1:3000` | Versioned `/v1/**` REST API (accounts, deposits, payments, transfers, FX, interest, fees, disputes, governance, migration, back-office queues), signed HMAC auth, 11-role API RBAC, step-up MFA, RFC 9457 errors, and per-job advisory-locked periodic scheduler |
| **Internal Ops Listener** *(opt-in via `INTERNAL_LISTEN_ADDR`)* | `http://127.0.0.1:9090` | `/healthz`, `/readyz`, and `/metrics` sharing live `ApiMetrics` counters with the public API (separated from public `/v1/**` traffic when configured) |
| **Back Office BFF & Web SPA** (`backoffice/`) | `http://127.0.0.1:4000` | Fail-closed 9-role operational console for Account Management, Payments & Reconciliation, AML & Fraud, Audit & Governance, Migration, Account & Settings, and Log Out |
| **PostgreSQL 16** (`cb-postgres`) | `localhost:5432` | Live `corebank` database (migrations `0001..0018`, append-only & `TRUNCATE` triggers, `HMAC-SHA256` hash chains with `key_id` rotation, fail-closed tenant RLS across 58 tables, `HASH (account_id)` outbox partitioning) |
| **Apache Pulsar 3.3.6** (`cb-pulsar`) | `localhost:6650` (broker) / `8080` (admin) | Optional per-shard command bus and outbox relay (`ENABLE_COMMAND_BUS` / `ENABLE_OUTBOX_RELAY`) |
| **Synthetic Replay Harness** | `backend/replay/` · `backend/examples/replay_100.rs` | Deterministic 100-account / 1,556-transaction dataset and runner for Functionality, Audit/Integrity, EOD, Statements, and Performance — see [Replay Test Report](docs/replay-test-report.md) |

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
