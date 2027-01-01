# Core Banking Platform — Sales Overview

**An auditable, multi-currency, multi-tenant core banking domain — engineered for trust, proven by 467 automated tests across 91 suites (+ 12 Back Office BFF & fuzzing tests).**

This document is a capability tour for decision-makers. Every claim traces to the repository: the requirements baseline (`problem-analysis.md`), the append-only decision record (`decisions.md`, DR-01…DR-25), the story map (`user-stories.md`, 37 stories across 10 epics), and the implementation itself (`backend/` + `backoffice/`). The repository carries 100+ commits: 37 story commits — one per story — plus baseline, scaffold, harness, Part 2 remediation (WS 2.1–2.6), Phases 1–4 production-readiness hardening, R1–R13 remediation, Back Office BFF/SPA, and 2026-12-26 security/RLS hardening.

**Appendix A** carries the functional deep-dive: the enforced behaviour of every domain — the rules the system applies, the refusals it emits, and the state machines the schema enforces.

---

## The elevator pitch

Most core banking projects fail in the same places: money that can be silently edited, migrations that "mostly work," one bank's rules leaking into another's, and an audit trail assembled after the fact. This platform is built the opposite way — **an append-only customer sub-ledger where every mutation is attributed, interest rates, fee policies, customer limits and disclosures are effective-dated and never retroactive, every currency conversion fails closed rather than guessing, and every feature traces to a numbered requirement and a recorded decision.** The result is a core you can explain to a regulator, a board, and an acquirer's technical due diligence — with the evidence in the repo.

---

## Built for three operating modes

The requirements baseline decided (DR-07) that one platform must serve three very different buyers. The system is shaped for all three:

| Mode | What the platform gives you |
|---|---|
| **New bank launch** | Complete day-one domain: accounts, deposits, payments, transfers, interest, fees, statements — with the governance (mandates, limits, fraud controls) that regulators expect from launch day. |
| **Core replacement** | A migration engine with a **parity gate**: the incoming book must reconcile — or carry a declared A-14 exception — before cut-over commits (R-08/FR-1111), and the cut-over commits as **one transaction** (TR-14). History and documents carry over *as issued*; open items continue across the seam. |
| **BaaS / embedded finance** | Product and configuration tenancy: each tenant gets isolated products, interest terms (enforced by a composite `(tenant_key, product_code)` foreign key), fee policies, customer limits, disclosures, and its own **change-authority governance** — shaped for shard-per-tenant partitioning (DR-20). |

---

## What it does

### Accounts & money
- **One account identity, eight currencies** (DR-01): GBP, EUR, USD, HKD, SGD, JPY, AUD, and CNY — where CNY is offshore renminbi (CNH) with an internal market marker and customer-facing display convention (DR-11). JPY has no minor unit; the money layer handles it natively.
- **Exact money, never floats**: every amount is a decimal with currency-aware exponent and display rounding. Booked vs available vs pending vs held balances are distinct, tested semantics.
- **Auto-create on credit** (DR-04): a credit in a product-eligible currency opens the balance automatically; everything else routes to suspense with a resolution path.

### Payments out (via clearing partner)
- Full lifecycle: beneficiary management → FX-quoted submission → scheme status (accepted / settled / rejected) → **returns and recalls** → funding gates.
- A payment that cannot be funded **fails for funding** — with a reason — never silently, never partially. Acceptance claims the confirmed funding position atomically; a funding failure restores it.
- Recurring schedules (daily/weekly/monthly) with an idempotency rail: a retry or second pass can never double-pay. Batches, aged-pending reporting, and scheduled internal transfers included.

### Transfers & FX
- Internal transfers with **ownership evidence**: same-legal-owner transfers are fast; third-party transfers fail closed without evidence (DR-02).
- Conversion on directional rates — a missing rate **fails closed with a reason**, never as zero.

### Interest that survives audit
- Daily accrual, monthly capitalisation, postings with reversals, adjustments, and accrual restatements.
- Configurable terms: fixed rates, marginal vs whole-balance tiering, min-balance suppression — all effective-dated, all append-only.
- Savings interest settles on closure; reported accrued interest includes migrated opening figures from the cut-over date (post-cutover accruals capitalise automatically; the migrated opening figure is paid exactly once, at the first posting).

### Authority, limits & fraud controls
- **Mandate roles** with structural segregation (one role per principal per account), operating instructions (any/all), and an approval workflow with a single source-of-truth lifecycle matrix.
- **Customer limits** per currency per operation, aggregated by legal owner, layered with the mandate layer — composition rules documented and tested.
- **Fraud controls that explain themselves**: first-time-beneficiary holds, velocity checks, unusual-amount thresholds — each hold carries reason, amount, currency, expiry and authorising party; release is audited. Account freeze/unfreeze with reason, scope and duration. Screening-block overrides are contrast-tested: staff-clearable vs funding-partner hard stops that refuse their own override.

### Evidence & disputes
- Statements per currency, **value-dated temporal balance snapshots as of any date from cut-over onward** (FR-706 — computed over movements by value date), consolidated statements on a declared FX basis, search, and export.
- Disputes with **tracked clocks** (raise → investigate → provisional credit → resolve), deadline configuration, and reconciliation breaks reported with context.
- Reimbursement machinery (markets, claims, decisions, payouts, overdue detection) ships configuration-driven and **inert until the policy question is answered** — no silent defaults on a regulated topic.

### Lifecycle, dormancy & fees
- Closure with a **preview** and a guarantee: no stranded money (TR-22).
- Dormancy is policy, not discovery: configurable thresholds, notices, scan engine, reactivation.
- Fees are predictable: per-tenant/per-product policies, monthly sweep, event fees, waivers.

### Migration without fear (the replacement-mode headline)
- Book intake from an **unknown source**: staged openings, open items carried across the seam (a carried hold is a held debit — `balance_view` booked balance unchanged, availability reduced), shadow settlements, history and documents as issued.
- A generated **seam disclosure** documents what crossed and how.
- The cut-over commits through a **parity gate**: declared tolerances, dry runs, and recorded difference explanations gate commitment (R-08) — and a book with **neither** control totals **nor** a declared A-14 exception is refused: parity or an explicit exception scopes the cut-over (FR-1111). The cut-over commits as **one transaction**: a mid-book failure moves nothing, and the book stays staged and retryable (TR-14).

### One platform, many tenants
- Tenant registry with status control; **jurisdiction scope per tenant** (configurable, composition semantics gated on the open question — documented, not guessed).
- Per-tenant products, interest terms (composite `(tenant_key, product_code)` FK), fee policies, customer limits, and versioned effective-dated **disclosures** — tenant-scoped configuration designed for shard-per-tenant isolation (DR-20).
- **Change authority governance** (Q-31): each tenant chooses automatic passthrough, single approver, maker-checker, or committee quorum for changes to rates, limits and disclosures. Every change is effective-dated and **never retroactive** (NFR-15): the January figure stays the January figure.

---

## Integrity by design — the differentiators

| Principle | What it prevents |
|---|---|
| **Append-only customer sub-ledger** (DB-enforced triggers) | Silent edits, backdated corrections, "temporary" tweaks that become history-forging. Corrections are new rows, always. |
| **Attribution on every mutation** (FR-901: who/what/when/why) | The "we don't know who approved that" conversation. Every service mutation records its actor in the audit trail. |
| **Idempotency rails** (transfers, batches, schedules, interest, fees, payments, deposits, conversions) | Double-transfers, duplicate batch runs, or repeated passes anywhere money moves. Replays return the existing record, marked as such; interrupted batches resume per item. |
| **In-transaction event recording** (TR-08, DR-22) | The reconciliation gap between ledger and event stream: a committed movement missing from the stream, or an event for money that never moved. Every movements write and state flip records its event in the same transaction; `detect_divergence` is the check. |
| **Row-level serialisation on the money paths** (NFR-02) | The lost-update race: two concurrent outflows both reading a stale position. Owner rows lock; the authoritative re-check reads committed state. |
| **Atomic cut-over** (TR-14) | The half-migrated book: accounts opened without their movements, or movements without accounts, after a mid-cut-over failure. The migration commits as one transaction or not at all. |
| **Fail-closed FX and ownership** | Money appearing from a missing rate, or a third-party payment slipping through without evidence. |
| **Effective-dated configuration** | Retroactive interest-rate, limit, fee-policy, or disclosure changes corrupting already-calculated figures. |
| **Segregation of duties** (structural) | One person both initiating and approving on the transfer approval or change-authority rails. The role model makes self-approval impossible. |
| **Requirement traceability** | Features that nobody can explain. Every behaviour cites its FR/DR/Q code; open questions are recorded with the choice made and why. |

---

## Quality evidence — measured, not asserted

| Metric | Value |
|---|---|
| User stories delivered | **37 / 37** across 10 epics, strict ATDD (Red → Green → Refactor → Commit) |
| Git commits | **100+** — 37 story commits plus Part 2 remediation (WS 2.1–2.6), Phases 1–4 production-readiness, R1–R13 remediation, Back Office BFF/SPA, replay harness, and security/RLS hardening |
| Tests | **467** across **91 suites** (451 PostgreSQL integration & property/stateful fuzzing + 16 unit, plus `backend/fuzz/` libFuzzer targets) + **12** Back Office BFF & fuzzing tests + **13/13** DB security checks |
| Test-to-code ratio | **~1.4 : 1** (~37.4k lines of tests vs ~27.4k lines of Rust source) |
| Mocks | **Zero in domain/DB.** Every ledger & API test runs real SQL against real PostgreSQL with real triggers, fail-closed RLS, and per-test schema isolation |
| Lints | **`cargo fmt --check` + `clippy --all-targets -- -D warnings`: 0 warnings** |
| Code coverage | **90.57%** Rust workspace line coverage (`16,694 / 18,432` lines; `84.21%` regions; `80.51%` functions via `cargo llvm-cov --workspace --all-targets`, gate `>= 80%`), with **91.07%** across domain `service/` (`balance.rs` `100%`, `statements.rs` `99.3%`, `lifecycle.rs` `98.7%`, `accounts.rs` `98.1%`, `interest.rs` `95.2%`), **95.09%** `api/` (`routes.rs` `97.4%`, `auth.rs` `94.6%`, `backoffice.rs` `93.0%`), **91.31%** `workers/` (`outbox_relay.rs` `92.0%`, `command_bus.rs` `91.7%`, `scheduler.rs` `88.8%`); Back Office BFF **95.25%** lines (`rbac.mjs` `100.00%`, `hmac.mjs` `100.00%`, `server.mjs` `92.21%`) |
| Database schema | 59 tables (`migrations/0001..0018`) — append-only & `TRUNCATE` triggers across 16 tables, fail-closed RLS across 58 tables, 3-role DB separation (`make db-security-verify`: 13/13 checks), `HMAC-SHA256` hash chains with `MacKeyRing` key rotation, 16-partition `HASH (account_id)` transactional event outbox |
| Formal verification | **16 Quint models** (passing `typecheck`, `test`, and simulation with zero invariant violations) covering all customer transactions + **11 Kani Rust proof harnesses** (`docs/formal-verification.md`) |

The tests pin **behaviour, not just shapes**: idempotent replays, append-only enforcement, no retroactivity, fail-closed conversions, segregation, limit layering, hold expiry, screening-override contrast, freeze semantics, cross-tenant isolation, migration parity, atomic cut-over, tenant-isolated migration books, in-transaction event streams, funding-position reservations, closure without stranded money, dormancy inbound-only, fee predictability, dispute clocks, reimbursement deadlines.

---

## The technical platform

| Layer | Choice |
|---|---|
| Language | Rust (edition 2024), rustc 1.92 — memory safety and exact decimal money (`rust_decimal`) with no float anywhere in the path |
| Data | PostgreSQL via `sqlx` (runtime-tokio); single canonical schema; UUIDv7 keys; JSONB for flexible, versioned configuration |
| Async | Tokio multi-thread runtime; service functions are pure async APIs over a connection pool |
| Errors | A 5-variant domain error (`Db` / `Migration` / `Validation` / `NotFound` / `Refused{reason}`) mapped to RFC 9457 Problem Details — **every refusal carries a plain-language reason** (FR-806) |
| Architecture | Library-first domain core: 24 service modules, 158+ public service functions, `/v1` Axum HTTP API (`api`), Pulsar relay/command bus/scheduler (`workers`), and zero-dependency Node.js Back Office BFF/SPA (`backoffice/`) |
| Dev environment | Docker Compose (`cb-postgres` PostgreSQL 16 + `cb-pulsar` 3.3.6), optional `localemu` EKS/RDS, Makefile (`up / down / psql / build / run / test / test-backoffice / check / migrate / db-security-verify / emu-*`) |
| Size | ~27.4k lines Rust src + ~2.5k lines SQL migrations (`~2.4k` canonical `schema.sql`) + ~37.4k lines of tests + ~3.3k lines Back Office BFF/SPA |

---

## What ships today — and what's wired next

Honesty is a feature, especially with technical due diligence:

**Today:** the customer sub-ledger domain core, versioned `/v1` HTTP API (with signed HMAC auth, 11-role API RBAC, step-up MFA, and RFC 9457 errors), Back Office BFF & Web SPA (`backoffice/`, fail-closed 9-role RBAC), per-shard Pulsar outbox relay & command bus (`workers/`), per-job advisory-locked scheduler, and tenant-keyed `ShardRouter` (`DR-20` confirmed **Decided**), verified across **467 tests** (**91 suites**) + **12 Back Office BFF & fuzzing tests** against real PostgreSQL, alongside the canonical schema, decision record (`DR-01…DR-25`), and requirements baseline.

**Next integration & hardening steps (staged, not speculative):**
- **Downstream General Ledger consumer (`DR-21`, `DR-22`, `TR-06`, `TR-08`, `FR-423`)** — the sub-ledger side and Pulsar outbox relay (`workers/outbox_relay.rs`) are delivered: every movements write and state flip records into an atomic transactional outbox (divergence detectable via `outbox::detect_divergence`), and publishes in `(tenant_key, account_id)` partition order (`TR-09`). Remaining: the **downstream General Ledger consumer**, which posts double-entry house/nostro/income/expense counterpart legs and performs `FR-423` correspondent nostro statement reconciliation.
- **Enterprise OIDC/IdP, Redis `ReplayStore`, and cross-shard reporting (`TR-07`, `TR-11`, `TR-18`)** — production IdP/TOTP wiring for Back Office SSO & step-up MFA, Redis-backed `ReplayStore` for multi-pod clusters, external scheme file ingestion (`TR-11`), and a dedicated cross-shard reporting projection (`TR-18` / `TQ-10`).
- **Policy-gated regimes** — reimbursement (Q-36/Q-30), jurisdiction composition (Q-29), and legal-PSP status (Q-41) ship inert-by-configuration. When the policy answers land, they activate by configuration — no re-architecture, no silent defaults in the meantime.

---

## Why buyers choose this

1. **You can hand it to a regulator.** Append-only customer sub-ledger, full attribution, effective-dated configuration, fail-closed RLS across 58 tables, hash-chained `HMAC-SHA256` movement MACs, requirement traceability — the evidence is the repo.
2. **You can hand it to an acquirer.** 100+ clean commits, strict ATDD, zero mocks in domain/DB, `fmt` + `clippy` zero, **90.57%** measured Rust workspace line coverage (**91.07%** domain `service/`, **95.09%** `api/`, **91.31%** `workers/`, `>= 80%` gate), **95.25%** Back Office BFF line coverage (`rbac.mjs` `100%`, `hmac.mjs` `100%`), property/stateful fuzzing, and automated 12-check DB security verification. Due diligence is a reading exercise, not an archaeology dig.
3. **You can migrate onto it without fear.** When control totals are supplied, the parity gate (R-08) blocks cut-over until the numbers reconcile or every difference beyond tolerance is explained on the record.
4. **You can run many brands on it.** Tenant-scoped product and configuration governance — products, interest terms, fees, limits, disclosures, change authority — backed by `ShardRouter` and fail-closed RLS (DR-20).
5. **You inherit the thinking, not just the code.** The decision record (DR-01…DR-25), the options analysis, and the open-questions register come with the system — every negotiable question has a documented choice and rationale.

---

## Next steps

- **Technical evaluation**: run the suite (`make test` — 467 tests against stock PostgreSQL 16 + `make test-backoffice` + `make fuzz-test` + `make db-security-verify`), read the decision record, walk the story map, and inspect the 100-account replay report (`docs/replay-test-report.md`).
- **Pilot scoping**: pick an operating mode (launch / replacement / BaaS) and a first domain slice; the migration engine and the parity gate make even a replacement pilot reversible by design.
- **Integration planning**: wire the downstream GL consumer on `ledger-events`, enterprise OIDC/IdP for the Back Office BFF, and scheme/treasury rails (`A-09`, `A-16`, `A-17`).

---

## Appendix A — Functional deep-dive: enforced behaviour

*What follows is the functional surface as **enforced behaviour** — the rules the system applies and the refusals it emits. Every line corresponds to a test in the acceptance suite (448 integration & fuzz tests + 16 unit tests pin these contracts), a verbatim refusal message in the code, or a schema CHECK constraint. Refusals carry plain-language reasons (FR-806); a selection is quoted throughout.*

### A.1 Accounts, products & tenancy
- Opening grants an identifier counterparties can use (FR-1003), zero balances per eligible currency, and is recorded in the audit trail; initial funding records the money.
- **Terms snapshot at opening** — fees, minimum balance and rates are captured when the account opens, so past behaviour is reproducible from the record alone.
- Eligibility is per **tenant × product**; an unknown product or currency is refused, never defaulted (`no product '{}' is offered`, `unknown currency '{currency}' (FR-1112)`).
- Receiving details state accepted currencies and the payment-currency rule.
- Joint accounts record legal and beneficial ownership separately; `any`/`all` operating instructions are enforced via the second-holder approval rail (`authority.rs`) — on internal transfers **and** on payments, batches, conversions and cross-currency transfers.
- Tenant status gates openings — a suspended tenant cannot onboard.

### A.2 Money, balances & currencies
- One account identity, **eight currencies** (GBP, EUR, USD, HKD, SGD, JPY, AUD, CNY) with independent balances — a EUR credit never touches the GBP balance.
- CNY is offshore renminbi (CNH) internally and displayed as CNY to customers, with the market marker carried.
- JPY carries no minor unit — `Money` validation, FX conversion quotes, and interest capitalisation validate and round to whole yen.
- Booked / available / pending / held are distinct, labelled semantics; **negative balances are disclosed as debt**, never clamped or hidden.
- Exact decimal arithmetic throughout (rust_decimal); interest rounding happens once, at capitalisation.

### A.3 Deposits & credits
- Lifecycle `received → cleared | held | failed`; clearing makes the deposit available.
- Holds carry kind, reason, amount, currency and expiry; releasing a non-active fraud hold refuses (`this hold is already {status}`), and resolving a settled suspense item refuses (`this suspense entry is already {status} — resolution happens once (FR-312)`).
- **Reversal is a linked movement, never an edit**; a reversal beyond available balance discloses a debt; zero-residual reversals follow a stated rule at closure (once-only guards are enforced on payment returns, fee waivers, and interest posting reversals; deposit and transfer reversals are locked to a single reversal — a second refuses).
- Inbound credits (`credits::credit`) on non-open or dormant accounts route to suspense and resolve once the account is open again (`held → resolved | returned`); direct deposits remain permitted on dormant accounts per the FR-107 lifecycle matrix.
- Source of funds is recorded when required.

### A.4 Outbound payments
- Beneficiaries distinguish **first-time from used** — the distinction feeds fraud holds.
- Quotes disclose price, effective window, cut-off and value date **before commitment**; an expired quote refuses.
- Submission reserves capacity and returns a pending handle with an expected-by time; a beyond-available submission refuses **and reserves nothing**.
- Funding gates: an unconfirmed route or a confirmed shortfall against the currency's declared `funding_positions.available` threshold refuses before submission; acceptance **claims the confirmed position atomically** (a concurrent submission cannot overcommit it), a post-acceptance funding failure is a distinct state that **restores** the position, and post-funding acceptance reserves nothing; a currency without a funding record is ungated.
- Scheme status mappings are declared per scheme (`scheme_status_mappings`), while migration mapping versions are retained and attributed on each batch; an **unmapped scheme code raises an audited alarm and never defaults**.
- Returns post a **new linked credit** (the original status never changes), refund the full cost with reconciling balances, require a plain reason, and cannot happen twice; the reference is preserved end-to-end. Recalls are events, never status changes. A completed payment is final.

### A.5 Internal transfers & ownership
- Atomic debit + credit, final at submission; the reference appears on both legs.
- Ownership classification is evidence-based: a shared owner takes the fast path; corroborated current evidence classifies related parties; **stale evidence degrades to third-party**; no evidence **fails closed**.
- Third-party transfers are screened like external payments, and their refusals never disclose counterparty data.
- Internal transfers consume no customer limit.
- Reversal conditions are stated up front: a recoverable reversal restores both balances; a non-recoverable one refuses. A transfer reverses **once** — a second reversal refuses.

### A.6 Interest engine
- Daily accrual per currency, never netted; same-day accrual is idempotent; zero balances accrue and post nothing.
- Day-count discipline: a leap year still divides by 365; month-end capitalisation lands on Feb 29 in leap years; an unsupported day-count basis refuses.
- Capitalisation is month-end only and pays post-cutover accrued interest as principal; a mid-period opening capitalises only what accrued; closure before capitalisation pays the accrued. The migrated `opening_accrued` is reported on `accrued_interest` from cut-over and **paid exactly once, at the first posting** (capitalisation or closure).
- Promotional rate windows revert automatically; a mid-period rate change applies pro-rata; a last-day change takes effect that day; missing terms refuse with a reason.
- **Both tier regimes are tested**: marginal (each band applies to its portion) and whole-balance (the matched band applies to everything). Malformed configuration refuses loudly — `tiered rates require a non-empty list of bands`, `the last tier band must be unbounded (up_to null)`, `tier band 'rate' must be a non-negative amount`. Min-balance suppression is per currency.
- Advertised APY is computed — it exceeds the nominal rate and compounds monthly — never hand-entered.
- **Corrections never edit history**: accrual restatements and posting reversals are explicit, auditable adjustments that flow into capitalisation; a posting cannot be reversed twice.

### A.7 Authority, mandates & approvals
- Mandate roles gate who can act; once mandates exist, approval requires the approve role; **self-approval is refused**; single-approver mode needs a second pair of eyes.
- Revocation binds at the moment of action: before movement creation it voids pending approvals; committed movements stand.
- The FR-107 lifecycle matrix is the single source — open: everything; dormant: inbound only; frozen/closed: nothing. Refusals cite the state (`{label} account is {status}; ... is not permitted in this state (FR-107)`).
- Joint `all` instructions require a second holder — on internal transfers, payments, batches, conversions and cross-currency transfers alike; transfer movements record initiator and approver.

### A.8 Limits
- Layered per-transaction and daily scopes; they apply across channels; the customer daily limit spans currencies; totals aggregate by legal owner.
- **Splitting across accounts cannot circumvent** a limit.
- Limits are effective-dated, append-only, audited and tenant-scoped; mandate-layer refusals are actionable.

### A.9 Fraud & screening
- Velocity and unusual-amount holds are configuration-gated — inert with no settings; holds expire per the configured horizon (Q-12). Releasing a hold **finalises any completion the scheme already reported while it stood** — the payment completes at the scheme's own timestamp, reservation captured; a lapsed hold blocks nothing.
- Screening refusals distinguish their origins; the FR-418 contrast is pinned: staff-clearable blocks versus funding-partner hard stops that **refuse their own override** (`funding partner blocks are hard stops and cannot be overridden (FR-418, DR-17)`, `only block decisions can be overridden`, `an override needs a reason`).
- Freeze/unfreeze carries reason, scope and duration; a double freeze refuses (`the account is already frozen (FR-807)`); freezes are audited.

### A.10 Statements, evidence & audit
- Statements show opening, closing and period movements; cumulative accrued interest appears unrounded and distinct from booked; failed and reversed items are included; corrections appear without editing history; payment reservation fees on the account and tax withheld are disclosed — computed, deducted and reported.
- **Value-dated temporal snapshots**: `balance_as_of` reproduces movement balances as of any date from cut-over onward using current movement statuses (including the imported cut-over date; pre-cutover `migration_history` is retrievable via `migration_history_for`); a back-valued movement lands on its value date; a back-valued reversal reduces the past value-dated figure.
- Consolidated statements convert closing balances at the active `fx_rates` pair, state their basis, and **fail closed without a rate**.
- Movements reconcile line by line to the booked balance; transactions are searchable and exportable; the audit trail filters to a period and reproduces the complete population of changes.

### A.11 Disputes & reimbursement
- A dispute needs a reason (FR-905); multiple deadlines are tracked separately; the claim → decision → payout → deadline clock is tracked; provisional credit moves money and links to the dispute.
- Overdue claims surface and a late payment is audited; an unconfigured market carries no obligation — the machinery stays inert until the policy answer lands (Q-36/Q-30).
- Reconciliation surfaces breaks with context (FR-906).

### A.12 Schedules & batches
- Schedule creation discloses behaviour and deadlines; runs advance deterministically **under the schedule's stored authorising principal** (never a hardcoded engine); skip/amend/cancel work within the window but refuse once the run day arrives; insufficient funds on a run is a **recorded skip**, not a silent miss.
- Batches report per-item results with reasons and a reconciling total; a batch must be non-empty with positive amounts; a beyond-available batch refuses and reserves nothing; a same-key resubmission duplicates nothing; submission is audited.

### A.13 Fees
- Periodic fees are configurable per currency; conditional and dormant fees have validated parameters (`the dormant_fee parameter needs a currency`); amounts must be positive (FR-1006); event fees and waivers exist — a waiver needs a reason and is an auditable operation (FR-1007); monthly sweep with FX settlement.

### A.14 Lifecycle: dormancy & closure
- Closure preview states what closure will do; closure resolves holds, payments and schedules, settles interest and pays residuals. Guards refuse unsafe closures before anything moves — a frozen account, a negative balance, movements dated after the cut-over date, or unresolved suspense — and a residual to a **dormant** receiver routes through suspense, landing on reactivation (FR-312).
- Dormancy is policy, not discovery: scan → notices → reactivation restores the account; inbound-only while dormant.

### A.15 Migration
- A book arrives from an unknown source and just works; openings get identifiers, zero balances per eligible currency, and a declared-or-zero opening accrual. Zero openings carry no movement (the balance row stands, matching any opening); negative openings carry as a debit of the absolute figure (DR-14). Books are **tenant-isolated**: products resolve within the batch tenant, and accounts open under it (FR-1109).
- **Unmapped open items fail; unmapped history and documents fail** — no silent defaults; open items continue across the seam; the seam is disclosed. A beneficiary reference resolves against **its own source account** — two sources may carry the same source-side id without crossing.
- Control totals reconcile within declared tolerances; the **commit gate blocks unexplained differences and passes once explained** (R-08); a book with **neither** control totals **nor** a declared A-14 exception is refused — parity or an explicit exception scopes the cut-over (FR-1111).

### A.16 Change authority & configuration governance
- Per-tenant modes: automatic / single / maker-checker / committee; automatic passthrough applies and records why; approvers must be named (`approvers must be named (Q-31)`); a committee applies at quorum.
- **No change is retroactive** — pinned in the suite from both directions (NFR-15/FR-1002): the January figure stays the January figure.
- Jurisdiction scope is configurable per tenant; tenants register and isolate rates, terms and disclosures.

### A.17 Cross-cutting guarantees
- **Idempotency rails on transfers, batches, schedules, interest, fees, payments, deposits and conversions**: a same-key resubmission moves no money twice and returns the stored record marked `duplicated`; an interrupted `in_progress` batch **resumes per item** through its stored key.
- **Every movement speaks** (TR-08, DR-22): each `movements` write and state flip records its event in the same transaction — the downstream GL stream cannot diverge from the ledger, ordering per account is carried by `seq` and the `(tenant_key, account_id)` key, and `detect_divergence` is the reconciliation check.
- **Append-only is DB-enforced** — triggers, not code discipline: PostgreSQL refuses `DELETE` and `TRUNCATE` across 16 append-only tables (`0001`/`0009`) and freezes money-bearing, attribution, `chain_seq`, `row_mac`, `key_id`, and `tenant_key` fields on `movements` (`0008`/`0016`, allowing only lifecycle `status` and `reason` transitions).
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