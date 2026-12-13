# Core Banking Platform — Sales Overview

**An auditable, multi-currency, multi-tenant core banking domain — engineered for trust, proven by 239 acceptance tests.**

This document is a capability tour for decision-makers. Every claim traces to the repository: the requirements baseline (`problem-analysis.md`), the append-only decision record (`decisions.md`, DR-01…DR-19), the story map (`user-stories.md`, 37 stories across 10 epics), and the implementation itself (`backend/`). The repository carries 43 commits: 37 story commits — one per story — plus baseline, scaffold, harness and documentation.

**Appendix A** carries the functional deep-dive: the enforced behaviour of every domain — the rules the system applies, the refusals it emits, and the state machines the schema enforces.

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
| Git commits | **43** — 37 story commits plus baseline, scaffold, harness and documentation |
| Tests | **239** (236 integration + 3 unit) in **38 suites** |
| Test-to-code ratio | **> 1 : 1** (17.3k lines of tests vs 13.4k lines of source) |
| Mocks | **Zero.** Every test runs real SQL against real PostgreSQL with real triggers and real isolation (per-test schemas) |
| Lints | **clippy: 0 warnings**, enforced on every commit |
| Line coverage | **93.94%** of executable lines (5,116/5,446), instrumented across the full suite (cargo-tarpaulin); **94.9%** over the 21 domain-service modules (5,059/5,333) — every module ≥ 89%, three at 100%. The largest uncovered blocks are the dev scaffold (`main.rs`), the schema-application helpers (the test harness applies the DDL directly), data-record accessors, and service edge branches |
| Functional coverage | **92.8%** of the public API directly exercised (116/125, counting unit tests); remainder: internal helpers covered through their public entry points, schema-application helpers the harness bypasses, and one display helper |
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

**Today:** the complete domain core as a Rust library with the full 239-test acceptance suite, the canonical schema, the decision record, and the requirements baseline. Every story is committed, every refusal is explained, every open question is documented with the choice made.

**Next integration steps (staged, not speculative):**
- **HTTP API layer** — the technical requirements target API-first delivery (99.99%, ACID + events); the domain core is the tested foundation it will expose.
- **Event publishing** — Pulsar infrastructure is staged in the dev environment; event streams (payment events, scheme status, audit) currently land in database tables and will project to Pulsar.
- **Policy-gated regimes** — reimbursement (Q-36/Q-30), jurisdiction composition (Q-29), and legal-PSP status (Q-41) ship inert-by-configuration. When the policy answers land, they activate by configuration — no re-architecture, no silent defaults in the meantime.

---

## Why buyers choose this

1. **You can hand it to a regulator.** Append-only ledger, full attribution, effective-dated configuration, requirement traceability — the evidence is the repo.
2. **You can hand it to an acquirer.** 43 clean commits, strict ATDD, zero mocks, clippy-zero, test-to-code above 1:1, 93.9% measured line coverage. Due diligence is a reading exercise, not an archaeology dig.
3. **You can migrate onto it without fear.** The parity gate (R-08) means cut-over commits only when the numbers prove they should.
4. **You can run many brands on it.** Structural tenant isolation with per-tenant governance — products, rates, fees, limits, disclosures, change authority.
5. **You inherit the thinking, not just the code.** The decision record (DR-01…DR-19), the options analysis, and the open-questions register come with the system — every negotiable question has a documented choice and rationale.

---

## Next steps

- **Technical evaluation**: run the suite (`make test` — 239 tests against a stock PostgreSQL), read the decision record, walk the story map.
- **Pilot scoping**: pick an operating mode (launch / replacement / BaaS) and a first domain slice; the migration engine and the parity gate make even a replacement pilot reversible by design.
- **Integration planning**: the HTTP API and event layers are the next wiring steps on a frozen, fully-tested domain core.

---

## Appendix A — Functional deep-dive: enforced behaviour

*What follows is the functional surface as **enforced behaviour** — the rules the system applies and the refusals it emits. Every line corresponds to a test in the acceptance suite (236 integration tests pin these contracts), a verbatim refusal message in the code, or a schema CHECK constraint. Refusals carry plain-language reasons (FR-806); a selection is quoted throughout.*

### A.1 Accounts, products & tenancy
- Opening grants an identifier counterparties can use (FR-1003), zero balances per eligible currency, and is recorded in the audit trail; initial funding records the money.
- **Terms snapshot at opening** — fees, minimum balance and rates are captured when the account opens, so past behaviour is reproducible from the record alone.
- Eligibility is per **tenant × product**; an unknown product or currency is refused, never defaulted (`no product '{}' is offered`, `unknown currency '{currency}' (FR-1112)`).
- Receiving details state accepted currencies and the payment-currency rule.
- Joint accounts record legal and beneficial ownership separately; `any`/`all` operating instructions are enforced on every movement.
- Tenant status gates openings — a suspended tenant cannot onboard.

### A.2 Money, balances & currencies
- One account identity, **eight currencies** (GBP, EUR, USD, HKD, SGD, JPY, AUD, CNY) with independent balances — a EUR credit never touches the GBP balance.
- CNY is offshore renminbi (CNH) internally and displayed as CNY to customers, with the market marker carried.
- JPY carries no minor unit — conversions round to whole yen.
- Booked / available / pending / held are distinct, labelled semantics; **negative balances are disclosed as debt**, never clamped or hidden.
- Exact decimal arithmetic throughout (rust_decimal); interest rounding happens once, at capitalisation.

### A.3 Deposits & credits
- Lifecycle `received → cleared | held | failed`; clearing makes the deposit available.
- Holds carry kind, reason, amount, currency and expiry; a second action on a settled hold refuses (`this hold is already {status}`).
- **Reversal is a linked movement, never an edit**; a movement cannot be reversed twice (`this movement has already been reversed`); a reversal beyond available balance discloses a debt; zero-residual reversals follow a stated rule.
- Dormant accounts still accept inbound credit — it waits in suspense and resolves (`held → resolved | returned`).
- Source of funds is recorded when required.

### A.4 Outbound payments
- Beneficiaries distinguish **first-time from used** — the distinction feeds fraud holds.
- Quotes disclose price, effective window, cut-off and value date **before commitment**; an expired quote refuses.
- Submission reserves capacity and returns a pending handle with an expected-by time; a beyond-available submission refuses **and reserves nothing**.
- Funding gates: an unconfirmed route or a confirmed shortfall refuses before submission; a post-acceptance funding failure is a distinct state that releases the reservation; a currency without a funding record is ungated.
- Scheme mappings are versioned, retained and attributable; an **unmapped scheme code raises an alarm and never defaults**.
- Returns post a **new linked credit** (the original status never changes), refund the full cost with reconciling balances, require a plain reason, and cannot happen twice; the reference is preserved end-to-end. Recalls are events, never status changes. A completed payment is final.

### A.5 Internal transfers & ownership
- Atomic debit + credit, final at submission; the reference appears on both legs.
- Ownership classification is evidence-based: a shared owner takes the fast path; corroborated current evidence classifies related parties; **stale evidence degrades to third-party**; no evidence **fails closed**.
- Third-party transfers are screened like external payments, and their refusals never disclose counterparty data.
- Internal transfers consume no customer limit.
- Reversal conditions are stated up front: a recoverable reversal restores both balances; a non-recoverable one refuses.

### A.6 Interest engine
- Daily accrual per currency, never netted; same-day accrual is idempotent; zero balances accrue and post nothing.
- Day-count discipline: a leap year still divides by 365; month-end capitalisation lands on Feb 29 in leap years; an unsupported day-count basis refuses.
- Capitalisation is month-end only and pays accrued interest as principal; a mid-period opening capitalises only what accrued; closure before capitalisation pays the accrued.
- Promotional rate windows revert automatically; a mid-period rate change applies pro-rata; a last-day change takes effect that day; missing terms refuse with a reason.
- **Both tier regimes are tested**: marginal (each band applies to its portion) and whole-balance (the matched band applies to everything). Malformed configuration refuses loudly — `tier bands must ascend by threshold`, `no tier band covers this balance`, `tiered rates require a non-empty list of bands`. Min-balance suppression is per currency.
- Advertised APY is computed — it exceeds the nominal rate and compounds monthly — never hand-entered.
- **Corrections never edit history**: accrual restatements and posting reversals are explicit, auditable adjustments that flow into capitalisation; a posting cannot be reversed twice.

### A.7 Authority, mandates & approvals
- Mandate roles gate who can act; once mandates exist, approval requires the approve role; **self-approval is refused**; single-approver mode needs a second pair of eyes.
- Revocation binds at the moment of action: before movement creation it voids pending approvals; committed movements stand.
- The FR-107 lifecycle matrix is the single source — open: everything; dormant: inbound only; frozen/closed: nothing. Refusals cite the state (`account is {other} (FR-107)`).
- Joint `all` instructions require a second holder; every movement records initiator and approver.

### A.8 Limits
- Layered per-transaction and daily scopes; they apply across channels; the customer daily limit spans currencies; totals aggregate by legal owner.
- **Splitting across accounts cannot circumvent** a limit.
- Limits are effective-dated, append-only, audited and tenant-scoped; mandate-layer refusals are actionable.

### A.9 Fraud & screening
- Velocity and unusual-amount holds are configuration-gated — inert with no settings; holds expire per the configured horizon (Q-12) and a lapsed hold no longer blocks.
- Screening refusals distinguish their origins; the FR-418 contrast is pinned: staff-clearable blocks versus funding-partner hard stops that **refuse their own override** (`only block decisions can be overridden`, `an override needs a reason`).
- Freeze/unfreeze carries reason, scope and duration; a double freeze refuses (`the account is already frozen (FR-807)`); freezes are audited.

### A.10 Statements, evidence & audit
- Statements show opening, closing and period movements; accrued interest appears unrounded and distinct from booked; failed and reversed items are included; corrections appear without editing history; fees and tax withheld are disclosed — computed, deducted and reported.
- **Time travel**: balance as of any past date is reproducible, including imported dates; a back-valued movement lands on its value date; a back-valued reversal reduces the past temporal figure.
- Consolidated statements state their basis and **fail closed without a rate**.
- Movements reconcile line by line to the booked balance; transactions are searchable and exportable; the audit trail filters to a period and reproduces the complete population of changes.

### A.11 Disputes & reimbursement
- A dispute needs a reason (FR-905); multiple deadlines are tracked separately; the claim → decision → payout → deadline clock is tracked; provisional credit moves money and links to the dispute.
- Overdue claims surface and a late payment is audited; an unconfigured market carries no obligation — the machinery stays inert until the policy answer lands (Q-36/Q-30).
- Reconciliation surfaces breaks with context (FR-906).

### A.12 Schedules & batches
- Schedule creation discloses behaviour and deadlines; runs advance deterministically; skip/amend/cancel work within the window but refuse once the run day arrives; insufficient funds on a run is a **recorded skip**, not a silent miss.
- Batches report per-item results with reasons and a reconciling total; a batch must be non-empty with positive amounts; a beyond-available batch refuses and reserves nothing; a same-key resubmission duplicates nothing; submission is audited.

### A.13 Fees
- Periodic fees are configurable per currency; conditional and dormant fees have validated parameters (`the dormant_fee parameter needs a currency`); amounts must be positive (FR-1006); event fees and waivers exist — a waiver needs a reason and is an auditable operation (FR-1007); monthly sweep with FX settlement.

### A.14 Lifecycle: dormancy & closure
- Closure preview states what closure will do; closure resolves holds, payments and schedules, settles interest and pays residuals; guards refuse unsafe closures.
- Dormancy is policy, not discovery: scan → notices → reactivation restores the account; inbound-only while dormant.

### A.15 Migration
- A book arrives from an unknown source and just works; openings get identifiers, zero balances per eligible currency, and a declared-or-zero opening accrual.
- **Unmapped open items fail; unmapped history and documents fail** — no silent defaults; open items continue across the seam; the seam is disclosed.
- Control totals reconcile within declared tolerances; the **commit gate blocks unexplained differences and passes once explained** (R-08); declared exceptions bound the migration (A-14).

### A.16 Change authority & configuration governance
- Per-tenant modes: automatic / single / maker-checker / committee; automatic passthrough applies and records why; approvers must be named (`approvers must be named (Q-31)`); a committee applies at quorum.
- **No change is retroactive** — pinned in the suite from both directions (NFR-15/FR-1002): the January figure stays the January figure.
- Jurisdiction scope is configurable per tenant; tenants register and isolate rates, terms and disclosures.

### A.17 Cross-cutting guarantees
- **Idempotency everywhere**: a same-key resubmission moves no money twice; a restart after partial failure replays the same outcomes; replays return the existing record marked `duplicated`.
- **Append-only is DB-enforced** — triggers, not code discipline: the database itself refuses edits and deletions of money records.
- **Plain-language refusals (FR-806)** with a systematic FR-1112 validation family — `must be a date / an amount / an identifier / a whole number / positive / out of range` — plus stored-value validation, so corrupt configuration fails loudly at read time (`stored rate is malformed (FR-1112)`).
- **Attribution on every mutation**: submission, transfer, conversion, opening, waiver, late payment, batch submission — all audited with actor.

### A.18 State machines enforced in the schema

| Record | States |
|---|---|
| Account (FR-107) | `open` → `frozen` / `dormant` → `closed` |
| Movement | direction `credit` / `debit`; `received` → `cleared` / `held` / `failed`, plus `reversed` / `cancelled` |
| Suspense credit | `held` → `resolved` / `returned` |
| Hold | `active` → `released` / `expired` / `cancelled` |
| Payment | `pending` → `completed` / `failed` |
| Payment batch | `open` → `closed` |
| Schedule | `active` → `paused` / `cancelled` |
| Approval | `pending` → `approved` / `rejected` / `cancelled` |
| Dispute | `open` → `investigating` → `resolved_upheld` / `resolved_rejected` |
| Dispute deadline | `open` → `met` / `breached` |
| Reimbursement claim | `filed` → `decided_upheld` / `decided_refused` → `paid` |
| Migration batch | `staged` → `committed` / `rejected` |
| Change request | `pending` → `applied` / `rejected` |
| Tenant | `active` / `suspended` |
| Change-authority mode | `automatic` / `single` / `maker_checker` / `committee` |
| Interest adjustment | `accrual_restatement` / `posting_reversal` |

*Every state above is a schema CHECK constraint: a record can never hold a state outside its machine, and the service layer writes only legal transitions.*

---

*Every number in this document is measured from the repository. Where the system is deliberately incomplete — policy-gated regimes, staged infrastructure — it says so.*