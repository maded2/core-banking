# Decisions To Make

**26 outstanding** — 23 from the original 35 (10 decided, 2 deferred with the investment increment), plus **Q-36**, **Q-40**, and **Q-41** opened during analysis. Sub-questions Q-08a, Q-08b, Q-19a, Q-37 and Q-38 are all decided.

`[ ]` open · `[x]` decided · `[~]` provisional

---

## Blocking the requirement set

**None left.** Every question that could change a customer-facing figure or a liability message is decided. Three verifications remain — each can remove a currency if it fails:

- [ ] **A-09** — scheme access per currency (direct / sponsor / correspondent)
- [ ] **A-16** — offshore CNH clearing access
- [ ] **A-17** — a funding partner per currency, with a fallback for the majors

## Interest and evidence — remainder

- [ ] **Q-22 · Restatement window.** None / current period / any period via adjustment / + reissue?
  → FR-603, BR-08. Must be at least as long as the longest dispute window.
- [ ] **Q-25 · Statement immutability.** Immutable + corrections / reissue / + erratum / live view only?
  → FR-903, BR-21. The evidence problem in every dispute.

## Payment chain — remaining

- [ ] **Q-11 · Reversal loss.** Customer / bank / insurance / prevention by holds?
  → BR-17, R-05.
- [ ] **Q-14 · Return fees.** Customer / bank / only if customer caused / charged in primary currency?
  → FR-407/209.
- [ ] **Q-09 · FX policy.** Reference + fixed spread / market + variable / provider — **and what happens when the quote expires?**
  → FR-205/206/207.
- [ ] **Q-10 · Pairs and triangulation.** All direct / via a base currency / liquid only / whitelist?
  → Must disclose when a cross-rate is derived.
- [ ] **Q-27 · Limit composition.** Per transaction / account-day / customer aggregated / user role / layered?
  → FR-803/804. Layered is the only one that resists cross-currency splitting.
- [ ] **Q-17 · Own-account transfers.** Free & unlimited / free with caps / free but not instant / priced?
  → FR-502/503. Safe only because DR-02 evidences ownership.
- [ ] **Q-18 · Misdirection liability.** Customer / bank guarantee / verify at entry / first-use hold?
  → FR-505, FR-905.

## Regime and operations

- [ ] **Q-36 · Push-payment fraud reimbursement.** In which markets, what cap, what excess, what evidence? *(Mandatory since DR-09.)*
  → FR-909/910/911.
- [ ] **Q-30 · Dispute clocks.** 60-day / 13-month / 5-day reimbursement — and how are concurrent deadlines managed?
  → FR-905/911.
- [ ] **Q-29 · Jurisdictions.** One entity / EEA+UK / US+EU+UK / multi-entity — **per tenant**?
  → FR-904/907, tax, dormancy.
- [ ] **Q-20 · Rate type and notice.** Fixed / floating on a reference / discretionary / promotional — per tenant and market?
  → FR-604/615, FR-1002.
- [ ] **Q-31 · Change authority.** Single approver / maker-checker / committee / automatic passthrough — **and per tenant**?
  → FR-1002, NFR-15.
- [ ] **Q-12 · Hold maxima.** Statutory / risk-based within a disclosed max / instruments only / none?
  → FR-304, FR-1005.
- [ ] **Q-26 · Backdating window.** Same day / current period / 90 days / unlimited with approval?
  → BR-08.

## Partner

- [ ] **Q-40 · Connectivity and settlement model.** Which vendor(s) per scheme, **and** how clearing/settlement access is obtained per currency (direct membership / sponsor / correspondent). *(Reframed by DR-17 — these are two decisions, not one.)*
  → FR-401/416, R-16. Sets how many status mappings, reconciliations and cut-offs must be absorbed.
- [ ] **Q-41 · Legal PSP and scheme participant per tenant.** Who is the legal PSP and scheme participant for each BaaS tenant, and how are cross-tenant movements settled? *(Opened by DR-17; blocks US-901 commercial sign-off.)*
  → FR-1009, TR-17.

## Product detail

- [ ] **Q-04 · Revocation vs in-flight.** Block all / honour received orders / future-dated only / recall each?
  → Revoking a **mandate** ≠ cancelling an accepted **order** — say which.
- [ ] **Q-05 · Type change mid-life.** In place / new account + migration / not permitted / variant only?
- [ ] **Q-06 · Joint accounts on death.** Survivorship / shares / freeze / jurisdiction-configured?
- [ ] **Q-28 · Control escalation.** No override / maker-checker / break-glass / tiered?
- [ ] **Q-32 · Zero-balance opening.** Inactive / minimum deposit / pending / virtual?
- [ ] **Q-33 · Reopen closed account.** Never / same identifier / new identifier linked / conditional? *(Interacts with FR-216 zero-balance cleanup.)*
- [ ] **Q-34 · Service levels.** 99.9% / 99.99% / business hours / tiered — **and per tenant, under the vendor and scheme ceiling**?
- [ ] **Q-35 · Entity and base currency.** Single / multi-currency reporting / multi-entity / multi-tenant books?

---

## Already decided

| Ref | Decision | Record |
|---|---|---|
| Q-08, Q-08a, Q-08b | One identity + N balances; currency from message; auto-create on eligible currency | DR-01, DR-03, DR-04 |
| Q-16 | KYC graph + registry, fail-closed | DR-02 |
| Q-13, Q-39 | Eight currencies; offshore CNH | DR-05, DR-06, DR-11 |
| — | Vendor connectivity ≠ clearing ≠ funding; finality is the scheme's | DR-17 |
| Q-19 | Daily accrual on closing booked balance, value-dated | DR-12 |
| Q-19a | Act/365 fixed — 1/365 in every year, leap years included | DR-15 |
| Q-21 | Capitalised monthly, paid into balance | DR-13 |
| Q-23 | Rounding once, at month-end capitalisation | DR-16 |
| Q-15 | Three customer states: Pending / Completed / Failed; returns are events | DR-19 |
| Q-03 | Zero floor + transient negative; overdraft is a later module | DR-14 |
| Q-01, Q-37, Q-38 | Three modes; full-continuity migration; source-agnostic | DR-07, DR-08 |
| Q-02 | Scope 2-B — no investments, cards or credit | DR-09 |
| — | Funding via partner bank nostros; effective cut-off; shortfall handling | DR-18 |
| TQ-08 | Tenant-keyed DB sharding + `HASH (account_id)` outbox + per-shard Pulsar | DR-20 |
| — | Message-driven money movement; transactional outbox + pluggable publisher | DR-21, DR-22 |
| — | Opt-in migrations + fail-closed auth; tenant FX pricing bounds; API surface + step-up matrix | DR-23, DR-24, DR-25 |

## Deferred with the investment increment

- **Q-07 · Investment structure** — combined / cash+securities / nominee / fund units
- **Q-24 · Investment scope** — listed / funds & ETFs / advisory / full custody

---

## Sign-off

| Answer type | Who signs |
|---|---|
| Changes a customer-facing figure (Q-19, Q-21, Q-23, Q-09, Q-27) | Product + Finance, written & dated |
| Changes who bears a loss (Q-11, Q-17, Q-18, Q-03, Q-36) | Legal + Risk |
| Changes customer notice (Q-20, Q-31, Q-05) | Compliance |
| Changes regulatory footprint (Q-29, Q-30, Q-36, Q-12) | Compliance + Legal |
| Changes the platform's shape (Q-40, Q-35) | Sponsor + Treasury |
