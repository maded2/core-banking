# Core Banking Platform — Sales Overview

**An auditable, multi-currency, multi-tenant core banking domain — engineered for trust, proven by 236 acceptance tests.**

This document is a capability tour for decision-makers. Every claim traces to the repository: the requirements baseline (`problem-analysis.md`), the append-only decision record (`decisions.md`, DR-01…DR-19), the story map (`user-stories.md`, 37 stories across 10 epics), and the implementation itself (`backend/`, 40 commits — one per story).

---

## The elevator pitch

Most core banking projects fail in the same places: money that can be silently edited, migrations that "mostly work," one bank's rules leaking into another's, and an audit trail assembled after the fact. This platform is built the opposite way — **an append-only ledger where every mutation is attributed, every rate and limit is effective-dated and never retroactive, every currency conversion fails closed rather than guessing, and every feature traces to a numbered requirement and a recorded decision.** The result is a core you can explain to a regulator, a board, and an acquirer's technical due diligence — with the evidence in the repo.

---

## Built for three operating modes

The requirements baseline decided (DR-07) that one platform must serve three very different buyers. The system is shaped for all three:

| Mode | What the platform gives you |
|---|---|
| **New bank launch** | Complete day-one domain: accounts, deposits, payments, transfers, interest, fees, statements — with the governance (mandates, limits, fraud controls) that regulators expect from launch day. |
| **Core replacement** | A migration engine with a **parity gate**: the incoming book must reconcile to declared control totals before cut-over commits (R-08). History and documents carry over *as issued*; open items continue across the seam. |
| **BaaS / embedded finance** | True multi-tenancy: each tenant gets isolated products, rates, fees, limits, disclosures, and its own **change-authority governance** — with platform-level guarantees, not convention. |

---

## What it does

### Accounts & money
- **One account identity, eight currencies** (DR-01): GBP, EUR, USD, HKD, SGD, JPY, AUD, and CNY — where CNY is offshore renminbi (CNH) with an internal market marker and customer-facing display convention (DR-11). JPY has no minor unit; the money layer handles it natively.
- **Exact money, never floats**: every amount is a decimal with currency-aware exponent and display rounding. Booked vs available vs pending vs held balances are distinct, tested semantics.
- **Auto-create on credit** (DR-04): a credit in a product-eligible currency opens the balance automatically; everything else routes to suspense with a resolution path.

### Payments out (via clearing partner)
- Full lifecycle: beneficiary management → FX-quoted submission → scheme status (accepted / settled / rejected) → **returns and recalls** → funding gates.
- A payment that cannot be funded **fails for funding** — with a reason — never silently, never partially.
- Recurring schedules (daily/weekly/monthly) with an idempotency rail: a retry or second pass can never double-pay. Batches, aged-pending reporting, and scheduled internal transfers included.

### Transfers & FX
- Internal transfers with **ownership evidence**: same-legal-owner transfers are fast; third-party transfers fail closed without evidence (DR-02).
- Conversion on directional rates — a missing rate **fails closed with a reason**, never as zero.

### Interest that survives audit
- Daily accrual, monthly capitalisation, postings with reversals, adjustments, and accrual restatements.
- Configurable terms: fixed rates, marginal vs whole-balance tiering, min-balance suppression — all effective-dated, all append-only.
- Savings interest settles on closure; accrued interest includes migrated opening figures.

### Authority, limits & fraud controls
- **Mandate roles** with structural segregation (one role per principal per account), operating instructions (any/all), and an approval workflow with a single source-of-truth lifecycle matrix.
- **Customer limits** per currency per operation, aggregated by legal owner, layered with the mandate layer — composition rules documented and tested.
- **Fraud controls that explain themselves**: first-time-beneficiary holds, velocity checks, unusual-amount thresholds — each hold carries reason, amount, currency, expiry and authorising party; release is audited. Account freeze/unfreeze with reason, scope and duration. Screening-block overrides are contrast-tested: staff-clearable vs funding-partner hard stops that refuse their own override.

### Evidence & disputes
- Statements per currency, **time-travel balances as of any past date** (FR-706 — reproducing what the customer saw), consolidated statements on a declared FX basis, search, and export.
- Disputes with **tracked clocks** (raise → investigate → provisional credit → resolve), deadline configuration, and reconciliation breaks reported with context.
- Reimbursement machinery (markets, claims, decisions, payouts, overdue detection) ships configuration-driven and **inert until the policy question is answered** — no silent defaults on a regulated topic.

### Lifecycle, dormancy & fees
- Closure with a **preview** and a guarantee: no stranded money (TR-22).
- Dormancy is policy, not discovery: configurable thresholds, notices, scan engine, reactivation.
- Fees are predictable: per-tenant/per-product policies, monthly sweep, event fees, waivers.

### Migration without fear (the replacement-mode headline)
- Book intake from an **unknown source**: staged openings, open items carried across the seam (a carried hold is a held debit — booked unchanged, availability reduced), shadow settlements, history and documents as issued.
- A generated **seam disclosure** documents what crossed and how.
- The cut-over commits only through a **parity gate**: control totals, declared tolerances, dry runs, difference explanation, declared exceptions (R-08). If the numbers don't prove it, it doesn't commit.

### One platform, many tenants
- Tenant registry with status control; **jurisdiction scope per tenant** (configurable, composition semantics gated on the open question — documented, not guessed).
- Per-tenant products, interest terms, fee policies, customer limits, and versioned effective-dated **disclosures** — isolation enforced structurally (composite tenant keys), not by convention.
- **Change authority governance** (Q-31): each tenant chooses automatic passthrough, single approver, maker-checker, or committee quorum for changes to rates, limits and disclosures. Every change is effective-dated and **never retroactive** (NFR-15): the January figure stays the January figure.

---

## Integrity by design — the differentiators

| Principle | What it prevents |
|---|---|
| **Append-only ledger** (DB-enforced triggers) | Silent edits, backdated corrections, "temporary" tweaks that become history-forging. Corrections are new rows, always. |
| **Attribution on every mutation** (FR-901: who/what/when/why) | The "we don't know who approved that" conversation. It cannot happen here. |
| **Idempotency rails** | Double-payments from retries, replays, or an operator's second click. Replays return the existing record, marked as such. |
| **Fail-closed FX and ownership** | Money appearing from a missing rate, or a third-party payment slipping through without evidence. |
| **Effective-dated configuration** | Retroactive rate changes corrupting already-calculated interest, fees or issued statements. |
| **Segregation of duties** (structural) | One person both initiating and approving. The role model makes it impossible, not just discouraged. |
| **Requirement traceability** | Features that nobody can explain. Every behaviour cites its FR/DR/Q code; open questions are recorded with the choice made and why. |

---

## Quality evidence — measured, not asserted

| Metric | Value |
|---|---|
| User stories delivered | **37 / 37** across 10 epics, strict ATDD (Red → Green → Refactor → Commit) |
| Git commits | **40** — one per story plus baseline and scaffold |
| Tests | **236** (233 integration + 3 unit) in **38 suites** |
| Test-to-code ratio | **> 1 : 1** (17.0k lines of tests vs 13.4k lines of source) |
| Mocks | **Zero.** Every test runs real SQL against real PostgreSQL with real triggers and real isolation (per-test schemas) |
| Lints | **clippy: 0 warnings**, enforced on every commit |
| Functional coverage | **90.4%** of public API directly exercised; remainder are internal helpers covered through their public entry points |
| Database schema | 56 tables, 1,352 lines — append-only triggers, composite tenant keys, idempotency PKs |

The tests pin **behaviour, not just shapes**: idempotent replays, append-only enforcement, no retroactivity, fail-closed conversions, segregation, limit layering, hold expiry, screening-override contrast, freeze semantics, cross-tenant isolation, migration parity, closure without stranded money, dormancy inbound-only, fee predictability, dispute clocks, reimbursement deadlines.

---

## The technical platform

| Layer | Choice |
|---|---|
| Language | Rust (edition 2024), rustc 1.92 — memory safety and exact decimal money (`rust_decimal`) with no float anywhere in the path |
| Data | PostgreSQL via `sqlx` (runtime-tokio); single canonical schema; UUIDv7 keys; JSONB for flexible, versioned configuration |
| Async | Tokio multi-thread runtime; service functions are pure async APIs over a connection pool |
| Errors | A 4-variant domain error (`Db` / `Validation` / `NotFound` / `Refused{reason}`) — **every refusal carries a plain-language reason** (FR-806) |
| Architecture | Library-first domain core: 21 service modules, 125 public functions, guard-then-act consistency, per-module audit helpers |
| Dev environment | Docker Compose (Pulsar 3.3.6 staged), emulated RDS PostgreSQL, Makefile (`up / down / psql / build / run / test / emu-*`) — a new engineer runs the full suite in one command |
| Size | ~13.4k lines Rust + 1.35k lines SQL + 17k lines of tests |

---

## What ships today — and what's wired next

Honesty is a feature, especially with technical due diligence:

**Today:** the complete domain core as a Rust library with the full 236-test acceptance suite, the canonical schema, the decision record, and the requirements baseline. Every story is committed, every refusal is explained, every open question is documented with the choice made.

**Next integration steps (staged, not speculative):**
- **HTTP API layer** — the technical requirements target API-first delivery (99.99%, ACID + events); the domain core is the tested foundation it will expose.
- **Event publishing** — Pulsar infrastructure is staged in the dev environment; event streams (payment events, scheme status, audit) currently land in database tables and will project to Pulsar.
- **Policy-gated regimes** — reimbursement (Q-36/Q-30), jurisdiction composition (Q-29), and legal-PSP status (Q-41) ship inert-by-configuration. When the policy answers land, they activate by configuration — no re-architecture, no silent defaults in the meantime.

---

## Why buyers choose this

1. **You can hand it to a regulator.** Append-only ledger, full attribution, effective-dated configuration, requirement traceability — the evidence is the repo.
2. **You can hand it to an acquirer.** 40 clean commits, one per story, strict ATDD, zero mocks, clippy-zero, test-to-code above 1:1. Due diligence is a reading exercise, not an archaeology dig.
3. **You can migrate onto it without fear.** The parity gate (R-08) means cut-over commits only when the numbers prove they should.
4. **You can run many brands on it.** Structural tenant isolation with per-tenant governance — products, rates, fees, limits, disclosures, change authority.
5. **You inherit the thinking, not just the code.** The decision record (DR-01…DR-19), the options analysis, and the open-questions register come with the system — every negotiable question has a documented choice and rationale.

---

## Next steps

- **Technical evaluation**: run the suite (`make test` — 236 tests against a stock PostgreSQL), read the decision record, walk the story map.
- **Pilot scoping**: pick an operating mode (launch / replacement / BaaS) and a first domain slice; the migration engine and the parity gate make even a replacement pilot reversible by design.
- **Integration planning**: the HTTP API and event layers are the next wiring steps on a frozen, fully-tested domain core.

*Every number in this document is measured from the repository. Where the system is deliberately incomplete — policy-gated regimes, staged infrastructure — it says so.*