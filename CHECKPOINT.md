# Checkpoint — 2026-12-26

**State:** requirements baseline **v0.3** complete, all blocking requirement questions closed, **25** decisions recorded (`DR-01 … DR-25`; `DR-20` confirmed **Decided**).
**Not yet:** options refresh against the vendor model, downstream GL consumer, and three contract-stage verifications.

---

## Current state — 2026-12-26

Implementation delivered and hardened: 37 stories across 10 epics, Part 2
remediation (WS 2.1–2.6), Phases 1–4 production-readiness remediation,
R1–R13 remediation series, Back Office API + zero-dependency Node.js BFF/SPA
(`backoffice/`), 100-account synthetic replay harness (`backend/replay/`,
`backend/examples/replay_100.rs`), and 2026-12-26 security/RLS/observability
hardening (`sqlx::migrate!` `0001..0018`, fail-closed RLS across 58 tables
incl. `audit_log` and `command_dead_letters` + full `backoffice.rs` tenant-tx plumbing, 3-role DB
separation `corebank_migrator`/`corebank_app`/`corebank_worker` with
`WORKER_DATABASE_URL` + `RUN_MIGRATIONS_ONLY=true`, wired `MacKeyRing` key
rotation + frozen `movements.key_id`/`tenant_key`, fail-closed BFF & backend
RBAC, shared `ApiMetrics` on `INTERNAL_LISTEN_ADDR`, 16-shard `ReplayCache`
with `256,000` capacity / `10,000` per-tenant cap, per-job scheduler advisory
locks incl. daily interest accrual & month-end capitalisation, DR-13/DR-14/DR-16
domain completeness, TR-22 async pre-acceptance checks, and TR-24 DB-backed
dead-letter queue with Back Office UI controls).
Suite: **467 tests** (**91 suites**; 451 integration & property/stateful fuzzing + 16 unit, plus `backend/fuzz/` libFuzzer targets) + **12** Back
Office BFF & fuzzing tests, `cargo fmt --check` clean, `cargo clippy --all-targets -- -D warnings`
0 warnings, `make db-security-verify` 12/12 checks passing.
Coverage (`2026-12-27`): Rust workspace **90.57%** lines (`16,694 / 18,432`),
**84.21%** regions, **80.51%** functions (`cargo llvm-cov --workspace --all-targets`,
gate `>= 80%`) — domain `service/` **91.07%** (`11,358 / 12,472` lines), `api/`
**95.09%** (`routes.rs` `97.40%`, `auth.rs` `94.55%`, `backoffice.rs` `92.97%`), `workers/` **91.31%** (`outbox_relay.rs` `92.00%`, `command_bus.rs` `91.69%`, `scheduler.rs` `88.83%`);
Back Office BFF **95.25%** lines (`rbac.mjs` `100.00%`, `hmac.mjs` `100.00%`,
`server.mjs` `92.21%`).
Formal verification (`2027-01-01`): **16 Quint formal models** in `formal/models/` (all passing `quint typecheck`, `quint test --backend=typescript`, and 500-sample `inv_all` simulation) covering all customer transactions, ledger conservation, payments, transfers, FX, suspense, schedules, interest, fees, mandates/lifecycle, fraud hard stops, governance/RLS, disputes, closure/dormancy, and migration cut-over, plus **11 Kani proof harnesses** (`#[cfg(kani)]`) in `backend/src/`. See `docs/formal-verification.md`.
The open questions below remain open — none blocks core delivery.

**R1–R13 remediation series (ATDD, RED→GREEN→REFACTOR):** completed after the
Phases 1–4 hardening — concurrent idempotency serialisation (R1), outbox
ordering under partial failure (R2), first-class `audit_log` columns (R3),
transactional tenant-validated config setters (R4), request-bound fail-closed
auth (R5), FR-417 plain-language errors (R6), schema/migrations single source
of truth (R7), injectable domain Clock (R8), migration-policy/scheduler/metrics
hardening (R9), tenant FX pricing bounds (R10), `Idempotency-Key` header +
core lifecycle API surface (R11), hold-uniqueness/integrity guards (R12),
and doc-count/coverage CI gates (R13). Migrations now span `0001..0017`.

---

## Numbers

| | Count |
|---|---|
| Decisions recorded (DR-01 … DR-25) | **25** (DR-05 superseded by DR-06; DR-10 superseded by DR-11; DR-20 Decided) |
| Requirements (FR) | 158 |
| Business rules (BR) | 30 |
| Non-functional requirements (NFR) | 21 |
| Success criteria (SC) | 20 |
| Assumptions (A) | 13 |
| Risks (R) | 18 |
| Questions open | **26** |
| Questions blocking the requirement set | **0** |

---

## Decided (25)

| Area | Decisions |
|---|---|
| **Structure** | DR-01 one identity + N balances · DR-03 currency from message · DR-04 auto-create balance |
| **Ownership** | DR-02 KYC graph + registry, fail-closed |
| **Currency** | DR-05/06 eight currencies (no NZD) · DR-10→DR-11 offshore CNH |
| **Scope** | DR-09 deposits + internal transfers + outbound payments; no investments, cards, credit |
| **Delivery** | DR-07 three modes + M4 migration · DR-08 source-agnostic migration, standardise at the seam |
| **Interest** | DR-12 closing balance, value-dated · DR-15 Act/365 fixed · DR-13 monthly capitalisation · DR-16 round once at month end |
| **Credit** | DR-14 zero floor + transient negative; overdraft is a later module |
| **Payments** | DR-17 vendor ≠ clearing ≠ funding · DR-18 funding with partner banks · DR-19 three states |
| **Sharding & Events** | DR-20 tenant-keyed sharding + `HASH (account_id)` outbox · DR-21 message-driven movement · DR-22 transactional outbox, pluggable publisher |
| **S-series** | DR-23 migration opt-in & fail-closed auth · DR-24 tenant FX pricing bounds · DR-25 API surface + step-up matrix |

---

## Open (26)

| Group | Questions | Count |
|---|---|---|
| Payment chain | Q-09 FX policy · Q-10 pairs · Q-11 reversal loss · Q-14 return fees · Q-17 own-account pricing · Q-18 misdirection · Q-27 limit composition | 7 |
| Regime & ops | Q-12 hold maxima · Q-20 rate/notice · Q-26 backdating · Q-29 jurisdictions · Q-30 dispute clocks · Q-31 change authority · Q-36 fraud reimbursement | 7 |
| Interest & evidence | Q-22 restatement window · Q-25 statement immutability | 2 |
| Product detail | Q-04 revocation · Q-05 type change · Q-06 survivorship · Q-28 escalation · Q-32 zero-balance opening · Q-33 reopen · Q-34 SLAs · Q-35 entity/base currency | 8 |
| Platform | Q-40 connectivity + settlement model · Q-41 legal PSP per tenant | 2 |
| Deferred | Q-07 investment structure · Q-24 investment scope | — |

**Highest-value next three:** Q-36 (mandatory, blocks FR-909), Q-30 (its clocks depend on Q-36), Q-09 (every conversion and limit depends on it).

---

## Three verifications, not decisions

Each can remove a currency rather than change a requirement:

| | Verify | If it fails |
|---|---|---|
| **A-09** | Scheme access per currency — direct, sponsor, or correspondent | That currency is not deliverable |
| **A-16** | Offshore CNH clearing access | CNY is not deliverable |
| **A-17** | A funding partner per currency, with a fallback for the majors | Currency stops rather than degrades when a partner exits |

Plus two migration assumptions that bound M4 per tenant: **A-14** (sources can supply per-currency balances and control totals) and **A-15** (some sources will lack a statement archive → FR-1104 becomes a declared exception).

---

## Top risks now

| | Risk | Why it is top |
|---|---|---|
| R-21 | In-flight at cut-over | The most likely visible incident in a migration |
| R-16 | Three concentrations — vendor, correspondent, scheme | Any one failing stops a currency |
| R-17 | Tenant variance explosion | Every parameter that can differ will; NFR-19 is the only governance |
| R-24 | Three states under-describe the money | If support can't tell "unknown" from "awaiting", the model is wrong |
| R-08 | Migration is the acceptance bar | Under 1-B, "the feature works" is no longer the test |

---

## What changed shape since v0.1

1. **Multi-currency** went from a property to a model: one identity, N balances, currency resolved from the message, balances created on receipt.
2. **Investments left scope** — retained only as a boundary record (§6.6.2) so they cannot creep back in as "another currency".
3. **Three operating modes** made multi-tenancy structural and turned migration into a repeatable capability.
4. **The clearing model was corrected twice**: partner → vendor + scheme + funding banks. The layers are now distinct, which changed cut-offs, screening ownership and the status model.

---

## Known inconsistencies to fix

| Where | Issue |
|---|---|
| `open-questions-options.md` | Written before DR-17/DR-18. Three sections still describe a "partner" that clears; Q-15 has been refreshed, the rest have not |
| `problem-analysis.md` §5.1 | ~~Lists eight currencies but not the CNH label or market marker~~ **fixed in v0.3** |
| `decisions.md` DR-06 | Retains “partner-mediated” rationale; superseded by DR-17 in substance but not struck through |

---

## Next steps

1. **Answer TQ-01 … TQ-07** in `technical-requirements.md` — RPO per data class, tenant isolation, month-end window, availability by function. Each has a customer-visible or legal consequence.
2. **Refresh `open-questions-options.md`** to the vendor/scheme/funding model — the options for Q-09, Q-10, Q-11 and Q-30 all assume a partner.
3. **Answer Q-36, Q-30, Q-09** — the only three that still change obligations rather than detail.
4. **Run the three verifications** with Treasury before any of this is socialised as a delivery scope.
