# Checkpoint — 2026-11-29

**State:** requirements baseline **v0.3** complete, all blocking questions closed, 19 decisions recorded.
**Not yet:** options refresh against the vendor model, and three contract-stage verifications.

---

## Current state — 2026-12-25

Implementation delivered and hardened: 37 stories across 10 epics, Part 2
remediation (WS 2.1–2.6), Phases 1–4 production-readiness remediation,
R1–R13 remediation series, and 2026-12-25 security/performance/test-quality
hardening (`sqlx::migrate!` `0001..0014`, fail-closed RLS across 27 tables
incl. `audit_log` with denormalized `tenant_key` on `balances`/`movements`/
`payments`, 3-role DB separation `corebank_migrator`/`corebank_app`/
`corebank_worker`, hash-chained ledger MACs with `key_id` rotation, 16-shard
`ReplayCache` + `ReplayStore` trait, per-job scheduler advisory locks,
reference K8s manifests, `docs/architecture.md`, `docs/security.md`, 11 new
pure unit tests, and 3 oversized test suites split into 7 focused suites).
Suite: **435 tests** (84 suites), `cargo fmt --check` clean, clippy 0 warnings.
The open questions below remain open — none blocks delivery.

**R1–R13 remediation series (ATDD, RED→GREEN→REFACTOR):** completed after the
Phases 1–4 hardening — concurrent idempotency serialisation (R1), outbox
ordering under partial failure (R2), first-class `audit_log` columns (R3),
transactional tenant-validated config setters (R4), request-bound fail-closed
auth (R5), FR-417 plain-language errors (R6), schema/migrations single source
of truth (R7), injectable domain Clock (R8), migration-policy/scheduler/metrics
hardening (R9), tenant FX pricing bounds (R10), `Idempotency-Key` header +
core lifecycle API surface (R11), hold-uniqueness/integrity guards (R12),
and doc-count/coverage CI gates (R13). Migrations now `0001..0005`.

---

## Numbers

| | Count |
|---|---|
| Decisions recorded (DR-01 … DR-21) | **21** (DR-20 provisional) |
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
| **Currency** | DR-05/06 eight currencies (no NZD) · DR-11 offshore CNH |
| **Scope** | DR-09 deposits + internal transfers + outbound payments; no investments, cards, credit |
| **Delivery** | DR-07 three modes + M4 migration · DR-08 source-agnostic migration, standardise at the seam |
| **Interest** | DR-12 closing balance, value-dated · DR-15 Act/365 fixed · DR-13 monthly capitalisation · DR-16 round once at month end |
| **Credit** | DR-14 zero floor + transient negative; overdraft is a later module |
| **Payments** | DR-17 vendor ≠ clearing ≠ funding · DR-18 funding with partner banks · DR-19 three states |
| **Events** | DR-21 message-driven movement · DR-22 transactional outbox, pluggable publisher |
| **S-series** | DR-23 migration opt-in · DR-24 tenant FX pricing bounds · DR-25 API surface + step-up matrix |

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
