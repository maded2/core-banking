# Core Banking System — Problem Analysis & Requirements Baseline

**Version:** 0.3 (reassessed against decisions DR-01 to DR-19)
**Supersedes:** v0.2 (which was reassessed only to DR-09)
**Status:** Requirements baseline. No solution, architecture, or technology decisions are contained in this document.

> **What changed in v0.3**
>
> | Change | Cause |
> |---|---|
> | **The clearing model was corrected twice.** "Partner" conflated three layers: messaging, clearing/settlement, and funding. They are now distinct, and most payment requirements changed as a result. | DR-17 |
> | **Funding sits with partner (correspondent) banks**, so the customer's real cut-off is the *earliest* binding constraint, not the published one. | DR-18 |
> | **Customer-facing payment status is three states**, with returns modelled as events rather than statuses. One success criterion had to be rewritten because it was unsatisfiable. | DR-19 |
> | **The renminbi was decided twice** — onshore CNY, then offshore CNH. The final answer keeps a market marker, because both share ISO code `CNY`. | DR-10 → DR-11 |
> | **The entire interest model is now closed**: basis, day count, capitalisation, rounding. | DR-12, DR-13, DR-15, DR-16 |
> | **Credit is explicitly deferred**, with a boundary rule that negative balances stay representable. | DR-14 |
>
> Nine decisions since v0.2 (DR-10 … DR-19) touched 24 requirements. No requirement in this version is marked open at the blocking level.

---

## 1. Problem Statement and Context

### 1.1 The problem

Build a core banking capability that can open and maintain customer accounts of distinct types, hold **several currencies simultaneously inside one account**, accept money in, move money out over payment schemes, move money between accounts, and pay **interest that accrues daily** on savings balances — while serving, from the same capability, **three different operating modes**:

| Mode | What it demands |
|---|---|
| **New bank** | Day-one completeness; no legacy; history starts at go-live |
| **Core replacement** | Parity, cut-over accuracy, parallel run, an opening position per account |
| **BaaS / white-label** | Per-tenant product configuration, limits, disclosures, SLAs — and per-tenant migration |

All three at once means **every rule that could differ will differ**, and the system must be able to receive a book of business at any time, from a source it has not seen, without changing its own model (DR-08).

### 1.2 The three layers of a payment, and why the distinction matters

A vendor answers only the first. This table is the single most consequential structure in this document.

| Layer | Who provides it | What it decides |
|---|---|---|
| **Messaging / connectivity** | A **vendor** (SWIFT gateway, scheme connection) | Whether the instruction arrives |
| **Clearing and settlement** | The **scheme**, via direct membership or a sponsor | Whether the payment is final |
| **Funding / liquidity** | **Partner (correspondent) banks** — nostros per currency | Whether the payment can be sent at all |

Consequences: **finality is the scheme's**, not the vendor's; **cut-offs are published scheme cut-offs**, but the customer's *effective* cut-off is the earliest constraint across all three layers; **screening and the regulatory relationship are the institution's**, whatever tooling the vendor supplies. The vendor can fail, and when it does the institution still answers to the customer and to the scheme.

### 1.3 Why this is hard

1. **Money is not a number.** Every balance is (amount, currency, value date, availability, accounting classification).
2. **Currency and identity were never the same problem.** One account identity holds N balances; an IBAN carries no currency at all.
3. **"Same beneficial owner" is an evidence standard, not a data field** — and it drives fees, limits and fraud controls.
4. **Daily accrual is a different obligation from monthly interest.** Accrual is continuous and restatable; capitalisation is discrete.
5. **Finality is not binary** — and over a scheme, none of those states are the institution's to declare.
6. **Migration is continuous.** Under three modes, cut-over is an operation, not a date.
7. **Two of the eight currencies are not ordinary.** CNY is offshore renminbi behind a shared ISO code; JPY has no minor unit.

---

## 2. Stakeholder Analysis

| # | Stakeholder | Primary interest | Will object to |
|---|---|---|---|
| S-01 | Retail customer (single owner) | Correct balance, interest as advertised, predictable fees | Unexplained holds; interest that differs from the illustration; rates moving between quote and execution |
| S-02 | Joint / multi-holder customer | Defined access; no surprises | Unilateral removal of funds; ambiguous approval trail |
| S-03 | Corporate / SME with mandates | Segregation of duties, limits, bulk payments | Partial batch failures without a report |
| S-04 | **BaaS tenant** | Their own product rules, their own SLA, their own book | Changes to *their* configuration caused by another tenant |
| S-05 | **Scheme operator** | Message validity, cut-offs, scheme compliance | Malformed messages; missed cut-offs |
| S-06 | **Connectivity vendor** | Uptime and message integrity | Being treated as the clearer, or being blamed for a scheme rule |
| S-07 | **Partner (funding) bank** | Nostro conduct, credit exposure, own screening | Unfunded submissions; being asked to override their own block |
| S-08 | Branch / contact-centre agent | One trustworthy view; ability to act within authority | Screens that disagree with the customer's statement |
| S-09 | Back-office operations | Deterministic correction paths | Fixing data without a record |
| S-10 | Finance / Treasury | Ledger agreement, FX position, interest expense | Balances that exist in the product but not in the books |
| S-11 | Risk & Fraud | Limits, velocity, first-time payee, screening | Controls bypassed by splitting across currencies or accounts |
| S-12 | Compliance / AML / KYC | Source of funds, beneficial ownership, reporting | Same-owner transfers excluded from monitoring without justification |
| S-13 | Audit | Immutable evidence, complete population | Retroactive edits without audit trail |
| S-14 | Regulator | Consumer protection, prudential reporting, protection accuracy | Interest miscalculation; unreimbursed fraud |
| S-15 | Product owner | Time to market, configurability, unit economics | Requirements that hard-code one product's rules |
| S-16 | Migration / onboarding team | Repeatable, evidenced cut-over per tenant | Being told "the source is unknown" after the contract is signed |

**T-1:** Fraud and AML want stricter treatment of same-owner transfers than customers expect. Resolved in principle by DR-02; the customer-facing cost is still open (Q-17).
**T-2:** Tenant autonomy versus platform consistency. Every per-tenant parameter is a support and audit surface; every shared default is a tenant complaint.
**T-3:** The funding bank's cut-off is earlier than the scheme's, and only operations knows by how much. The customer must be told the earlier one.

---

## 3. Problem Decomposition

```
P1  Account structure & ownership        — what an account is, who owns it, who may act
P2  Multi-currency balances              — N balances inside one account
P3  Money in (deposits)                  — external value entering
P4  Money out (payments)                 — value leaving over schemes, funded by nostros
P5  Money sideways (transfers)           — between accounts, own and third-party
P6  Interest & earnings                  — daily accrual, monthly capitalisation  [P6.2 investments: DEFERRED]
P7  Balance semantics                    — ledger / available / held / pending / valued
P8  Controls, limits & authorisation     — who may do what, up to how much
P9  Truth, correction & evidence         — statements, reversals, disputes, audit
P10 Product configuration & lifecycle    — per-tenant, per-product, effective-dated
P11 Migration & cut-over                 — books arriving from unknown sources
```

---

## 4. User Needs and Pain Points

**J-1 Open an account.** Choose a type; know which of the eight currencies can be held; know the rate and how it is calculated; know fees before committing; receive an identifier counterparties can use.
*Pain:* learning about a per-currency minimum or fee after the fact.

**J-2 Put money in.** Know when money is usable, not merely "received"; distinguish held from available; know what happens if the deposit is later reversed.
*Pain:* provisional credit that becomes a negative balance days later.

**J-3 Hold and convert multiple currencies.** See each balance separately and a meaningful total; convert with a visible rate; understand rounding and fees.
*Pain:* totals that sum unconverted currencies; rates applied at an undisclosed moment.

**J-4 Pay someone else.** Add a beneficiary; know cost, speed, finality and cut-off; be told clearly when a payment is returned and why.
*Pain:* "Completed" on a payment that comes back — and no explanation of which of the three possible failures occurred.

**J-5 Move money between own accounts.** Instant, free or predictably priced, correct across currencies, usable for schedules.
*Pain:* own-account transfers treated as external payments.

**J-6 Earn interest.** A disclosed rate; accrual matching the daily balance they can see; a predictable posting date; a statement line they can reproduce.
*Pain:* interest that cannot be recomputed from the statement; a leap year that pays 0.27% more with no explanation.

**J-7 Review and dispute.** Statements per currency and consolidated; history including pending, held, reversed and failed items; a complaints path with timelines.
*Pain:* history that omits failed or reversed items.

**J-8 Close or rest.** Know what happens to residual balances in several currencies, to accrued-but-unpaid interest, and to schedules.
*Pain:* balances stranded in a minor currency; accrued interest forfeited without notice.

**J-9 Change provider.** For a tenant or migrating book: no visible seam — balances, history and open items continue, and the customer is told what changed.
*Pain:* a standing order that silently stops.

---

## 5. Scope

### 5.1 In scope

* Account opening, maintenance and closure for **current** and **savings** (daily interest accrual) types.
* **Eight currencies in one account**: **GBP, EUR, USD, HKD, SGD, JPY, AUD**, and **CNY** — which is **offshore renminbi (CNH), displayed to customers as CNY**, and carries an internal market marker. ⟦DR-11⟧
* **Deposits**: value entering from outside (cash, cheque, incoming transfer, scheme credit, internal funding).
* **Payments out**: outbound over schemes, funded through correspondent nostros, including beneficiaries, scheduled/recurring instructions, and bulk submission.
* **Transfers**: between accounts inside the bank, same and different beneficial owner.
* **Daily interest accrual** with monthly capitalisation; fees; limits; controls; statements; disputes.
* **Product configuration** per tenant, per product, effective-dated.
* **Migration and cut-over** for books arriving from unknown sources, with full continuity.

### 5.2 Out of scope (DR-09)

**Investment accounts, trading, valuation, custody, investment income** *(deferred — retained as a boundary record in §6.6.2)*; **cards and card scheme processing** *(deferred)*; **credit, lending and overdraft products** *(deferred as a later module — DR-14)*; insurance; tax advice beyond interest withholding; mortgage servicing; teller logistics; branch operations.

### 5.3 Adjacent but unavoidable dependencies

Identity/KYC verification; sanctions and AML screening *(the institution's obligation, possibly tooled by the vendor — FR-418)*; FX rate provisioning; scheme access and connectivity; correspondent banks and nostros; general ledger; notification delivery; statement rendering; deposit-protection reporting.

---

## 6. Functional Requirements

`MUST` = non-negotiable · `SHOULD` = strongly expected · `MAY` = optional.
**⟦DR-nn⟧** marks a requirement fixed by a recorded decision; re-opening it requires a new decision.

### 6.1 P1 — Account structure, ownership, authority

| ID | Requirement | Level |
|---|---|---|
| FR-101 | Distinguish **account** (container), **currency balance** (per-currency position), and **owner/mandate**. ⟦DR-01⟧ | MUST |
| FR-102 | An account has exactly one **account type** determining interest behaviour, allowed operations and fee schedule. | MUST |
| FR-103 | One or more **legal owners**, and separately **beneficial owners** where they differ. | MUST |
| FR-104 | **Mandates**: roles (view, initiate, approve, administer) with limits. | MUST |
| FR-105 | Enforce **authority at the moment of action**, with revocation semantics keyed to the order's point of irrevocability. *(Q-04)* | MUST |
| FR-106 | **Joint-account operating instructions** enforced on every movement. | MUST |
| FR-107 | **Lifecycle states**, each defining which operations are permitted. | MUST |
| FR-108 | **Product variants** without new account types; the variant is recorded at opening. | SHOULD |
| FR-109 | The **terms snapshot** in force at any past date is reproducible, including per-tenant conventions. ⟦DR-07⟧ | MUST |
| FR-110 | **Householding** for limits, statements, pricing. | SHOULD |
| FR-111 | The **account-type taxonomy admits a non-deposit type later** without invalidating statements, protection reporting or the balance model. ⟦DR-09⟧ | MUST |
| FR-112 | No account may sit partly in the deposit regime and partly in the investment regime. ⟦DR-09⟧ | MUST |

### 6.2 P2 — Multi-currency balances

| ID | Requirement | Level |
|---|---|---|
| FR-201 | An account holds **N currencies**, each with independent balance, holds and interest. ⟦DR-01⟧ | MUST |
| FR-201a | Inbound currency is resolved by precedence: **(1) explicit in message, (2) implied by a single-currency scheme, (3) reject.** Never default to the primary currency. ⟦DR-03⟧ | MUST |
| FR-201b | Customer-facing details state that inbound payments are credited **in the currency of the payment**, and which currencies are accepted. ⟦DR-03⟧ | MUST |
| FR-201c | A balance created by an inbound credit is a **recorded, notified creation event**, visible on the statement. ⟦DR-04⟧ | MUST |
| FR-202 | Every movement is attributable to **exactly one currency**; ambiguity is rejected. | MUST |
| FR-203 | A declared **primary/reporting currency** with a disclosed conversion basis for totals and single-figure rules. | MUST |
| FR-204 | **Currency eligibility is a product parameter** (per tenant), effective-dated, closed by default. ⟦DR-04, DR-07⟧ | MUST |
| FR-205 | Conversion between balances exposes rate, timestamp, spread, rounding and resulting amounts **before** commitment. | MUST |
| FR-206 | Rounding is applied **once per balance, at month-end capitalisation**, to the currency's minor unit — including **zero-decimal JPY**. Daily figures are computed unrounded, rounded for display; the difference is attributed and reportable. ⟦DR-16⟧ | MUST |
| FR-206a | Statements show **accrued (unrounded)** and **credited (rounded)** as distinct figures. ⟦DR-16⟧ | MUST |
| FR-207 | Behaviour when a **quote is no longer valid** at execution is defined and disclosed. | MUST |
| FR-207b | A credit in a currency the account does not hold **creates the balance** when eligible for the product; otherwise it goes to **suspense**. Silent conversion is prohibited. ⟦DR-04⟧ | MUST |
| FR-208 | Thresholds expressed as a single amount have a **defined currency and conversion basis**. | MUST |
| FR-209 | Fees may be charged in a currency the account does not hold, with a defined outcome. | MUST |
| FR-210 | Statements are available **per currency and consolidated**, with the consolidation basis stated. | MUST |
| FR-211 | Negative balances exist as a **per-currency policy field**; at launch only **transient negative** (reversed credit, scheme return) is enabled, disclosed as a debt. The model must remain able to represent and explain a negative amount. ⟦DR-14⟧ | MUST |
| FR-212 | Cross-currency transfers between accounts with no currency in common. | SHOULD |
| FR-213 | Withdrawn or unsupported currencies remain reportable and convertible under a defined policy. | SHOULD |
| FR-214 | The renminbi balance is **offshore CNH**, displayed as CNY, carrying an internal **market marker**; an inbound `CNY` credit is never ambiguous about which balance it belongs to. ⟦DR-11⟧ | MUST |
| FR-215 | Auto-created balances have **explicit fee treatment**: exempt until funded above a disclosed threshold, or disclosed as fee-bearing at creation. ⟦DR-04⟧ | MUST |
| FR-216 | A zero balance created by a reversal is resolved by a defined rule that does not break statement continuity. ⟦DR-04⟧ | MUST |
| FR-217 | Currencies carry a **conversion-permission class** (freely convertible / restricted). All eight are freely convertible at launch; the class remains mandatory so a future restricted currency cannot break the conversion model, and refusal reasons distinguish "not convertible" from "insufficient funds". ⟦DR-11⟧ | MUST |

### 6.3 P3 — Deposits

| ID | Requirement | Level |
|---|---|---|
| FR-301 | Accept value from multiple channels; record channel, counterparty and **value date**. | MUST |
| FR-302 | Distinguish **received / cleared / available / held** and expose the distinction. | MUST |
| FR-303 | **Provisional credit with subsequent reversal**, including the consequence when the reversal exceeds available balance. | MUST |
| FR-304 | **Holds** with reason, amount, currency, expiry and authorising party. | MUST |
| FR-305 | **Cash and cheque deposits** with defined clearing timelines per currency and channel. | MUST |
| FR-306 | Incoming scheme credits, including **unidentified receipts**, with a suspense/return policy. | MUST |
| FR-307 | **Deposit limits and restrictions** with a communicated refusal reason. | MUST |
| FR-308 | **Source of funds** recorded where required. | MUST |
| FR-309 | Future-dated and recurring deposits. | SHOULD |
| FR-310 | Instrument-level tracking (cheque lifecycle independent of balance). | SHOULD |
| FR-311 | Where the **scheme's value date differs from the booking date**, the difference is bridged by a stated convention. ⟦DR-17⟧ | MUST |
| FR-312 | A credit in an eligible currency the account does not hold creates the balance before the credit applies; on a frozen, restricted, dormant or closing account it goes to **suspense**. ⟦DR-04⟧ | MUST |

### 6.4 P4 — Payments

| ID | Requirement | Level |
|---|---|---|
| FR-401 | **Outbound payments** for each of the eight currencies over the relevant scheme; record the scheme and the access route (direct / sponsor / correspondent). ⟦DR-17⟧ | MUST |
| FR-402 | The customer sees exactly **three** states — **Pending, Completed, Failed** — with a mandatory readable reason on Failed. Returns, recalls and scheme rejections are **events attached to a payment**, never statuses. ⟦DR-19⟧ | MUST |
| FR-402a | A return posts a **new credit movement** linked to the original, with a reason; a Completed payment is never silently reversed. ⟦DR-19⟧ | MUST |
| FR-402b | Every state carries a time: Pending has an expected-by, Failed a timestamp, Completed is final — but finality is the **scheme's**, not the status's. ⟦DR-19⟧ | MUST |
| FR-403 | **Cut-offs and value-date calendars** per currency and scheme; the customer is told the expected value date before submission. | MUST |
| FR-404 | **Beneficiary management**, distinguishing first-time from previously used. | MUST |
| FR-405 | **Limits** by amount, currency, frequency, beneficiary, channel and tier, applied at a defined lifecycle point. | MUST |
| FR-406 | **Fees** with defined charging and disclosure before commitment. | MUST |
| FR-407 | **Returns, rejects and recalls**: credit back, charge return fees, communicate the reason in plain terms. | MUST |
| FR-408 | **Scheduled and recurring payments**, with skip/amend/cancel and insufficient-funds behaviour. | MUST |
| FR-409 | **Bulk/batch submission** with per-item results and a reconcilable batch total. ⟦DR-09⟧ | MUST |
| FR-410 | **Cancellation/amendment windows** with disclosed cut-offs. | MUST |
| FR-411 | **No duplicate effect** on retry or resubmission — including after a vendor outage where the customer was told "do not resend". | MUST |
| FR-412 | **References/remittance** preserved end-to-end, including on returns. | MUST |
| FR-413 | **Cross-currency payments** with disclosed rate and fee. | MUST |
| FR-414 | Payment status enquiry and recall requests. | SHOULD |
| FR-415 | Stop-payment on instruments where the scheme permits. | SHOULD |
| FR-416 | Every state is **traceable to a scheme status** through a **declared mapping**; an unmapped code raises an alarm and never defaults to Pending. ⟦DR-17, DR-19⟧ | MUST |
| FR-417 | **One vocabulary across all schemes and currencies**; scheme-native codes never shown. ⟦DR-19⟧ | MUST |
| FR-418 | **Screening is the institution's obligation with exactly one decision-maker.** Three refusal origins (ours, funding partner's, scheme's) are distinguished by reason code, and the funding partner's block is a hard stop that cannot be overridden. ⟦DR-17, DR-18⟧ | MUST |
| FR-419 | **Vendor, correspondent and scheme fees** collapse into one customer-visible price. ⟦DR-17⟧ | MUST |
| FR-420 | "Instant" is promised **only** for currencies and schemes that provide it; the model expresses "no instant route" without appearing broken. ⟦DR-17⟧ | MUST |
| FR-421 | The customer is told the **effective cut-off** per currency — the **earliest binding constraint** across vendor, scheme and funding partner — not the published one. ⟦DR-18⟧ | MUST |
| FR-422 | **Nostro shortfall behaviour is defined per currency.** A payment is not submitted when funding cannot be confirmed, unless post-funding is explicitly accepted; refusal-before-submission and failure-after are distinct. ⟦DR-18⟧ | MUST |
| FR-423 | **Nostro statements per currency are mandatory control totals** for payment reconciliation. ⟦DR-18⟧ | MUST |

### 6.5 P5 — Transfers

| ID | Requirement | Level |
|---|---|---|
| FR-501 | Transfers **between any two accounts held**, same or different beneficial owner. | MUST |
| FR-502 | Ownership relationship (`same-beneficial-owner`, `related-party`, `third-party`) derived from the **KYC ownership graph corroborated by registry verification**, timestamped and versioned; **fail closed to third-party** where not evidenced. ⟦DR-02⟧ | MUST |
| FR-503 | Same-currency internal transfers have **defined finality and timing**, independent of external schemes. | MUST |
| FR-504 | Cross-currency own-account transfers apply FR-205/206/207. | MUST |
| FR-505 | A transfer is **atomic in customer-visible terms**: no state where the debit succeeded and the credit is permanently absent without an explained pending/failed state. | MUST |
| FR-506 | Third-party internal transfers carry the same fraud, limit and verification expectations as external payments, adjusted for reduced settlement risk. | MUST |
| FR-507 | Transfers to non-customers become payments, with a disclosed hand-over point. | MUST |
| FR-508 | Scheduled and recurring transfers. | MUST |
| FR-509 | Reversal/cancellation only where funds are recoverable, stated before confirmation. | MUST |
| FR-510 | References preserved on both sides. | MUST |
| FR-512 | Transfers between customers of the institution where currencies differ. | SHOULD |
| FR-513 | Ownership classification is **reviewable and contestable**; a refusal is explained without disclosing another person's data. ⟦DR-02⟧ | MUST |
| FR-514 | The ownership graph is **refreshed on a defined cadence**; a stale graph degrades to third-party rather than persisting a stale exemption. ⟦DR-02⟧ | MUST |
| FR-511 | Request-to-pay / pull payments. | MAY |

### 6.6 P6 — Interest

#### 6.6.1 Savings — daily accrual on the closing balance

*All conventions are per-tenant, per-product, effective-dated parameters (DR-07). All four interest questions are decided.*

| ID | Requirement | Level |
|---|---|---|
| FR-601 | Accrual is **daily on the closing booked balance** per currency, at **Act/365 fixed** (1/365 in every year, including leap years), accruing on the **value date**, not the booking date. ⟦DR-12, DR-15⟧ | MUST |
| FR-601a | Tier and minimum-balance tests use the **same basis** as accrual; a balance created by an inbound credit accrues from that credit's value date. ⟦DR-12⟧ | MUST |
| FR-602 | Accrual is **reproducible** from a statement. | MUST |
| FR-603 | Accrual is **restatable** through an explicit, auditable adjustment. | MUST |
| FR-604 | Rate changes take effect from an **effective date/time**, applied pro rata within a period. | MUST |
| FR-605 | **Tiered rates** with defined marginal vs whole-balance behaviour. | MUST |
| FR-606 | **Minimum-balance conditions**, disclosed per currency. | MUST |
| FR-607 | **Accrued** and **posted/capitalised** interest are distinct; both appear on statements. | MUST |
| FR-608 | **Capitalisation is monthly, on the last calendar day**, paid into the balance as principal; the new principal accrues from the day after posting; closing before capitalisation pays accrued interest. ⟦DR-13⟧ | MUST |
| FR-608a | The advertised **APY is derived from monthly capitalisation of a daily accrual**, not from the nominal rate. ⟦DR-13⟧ | MUST |
| FR-609 | Accrual is **per currency independently**; never netted. | MUST |
| FR-610 | Withholding tax computed, deducted, reported and disclosed. | MUST |
| FR-611 | Edge cases defined: mid-period open/close, zero/negative balance, dormancy, last-day rate change, leap year, closure with unpaid accrual. | MUST |
| FR-612 | **Negative interest** supported where a currency or product requires it. | MUST |
| FR-613 | Interest postings reversible through an auditable adjustment. | MUST |
| FR-614 | Notice/term conditions (notice period, fixed term, maturity, early-withdrawal penalty). | SHOULD |
| FR-615 | Promotional rates with automatic reversion. | SHOULD |
| FR-616 | Every convention in this section is a **parameter**, not a constant, so a migrating tenant can match or deliberately change it. ⟦DR-07⟧ | MUST |

#### 6.6.2 Investment accounts — **DEFERRED ⟦DR-09⟧**

> Out of scope. Retained as the **boundary record**: an account may not be half deposit, half investment (FR-112), and investment value must not enter the balance model as an "other" currency. If a tenant demands this increment, these requirements define it. Not in the acceptance set.

| ID | Requirement | Level |
|---|---|---|
| FR-621 | Separate **cash** from **invested value**; both independently reported. | DEFERRED |
| FR-622 | Income events with entitlement, pay date, withholding, reinvestment. | DEFERRED |
| FR-623 | Reproducible valuation as of a date, with source and timestamp retained. | DEFERRED |
| FR-624 | Cost basis and realised/unrealised gain to customer and tax reporting standard. | DEFERRED |
| FR-625 | Trade settlement as a **cash obligation with a settlement date** distinct from trade date, including failed/unsettled states. | DEFERRED |
| FR-626 | Fees per account and per currency with disclosed basis. | DEFERRED |
| FR-627 | Model portfolios and drift reporting. | DEFERRED |

### 6.7 P7 — Balance semantics

| ID | Requirement | Level |
|---|---|---|
| FR-701 | Expose per currency: booked, available, held, pending credits, pending debits, accrued-not-posted, value-dated. | MUST |
| FR-702 | Any displayed "balance" states **which** balance it is. | MUST |
| FR-703 | Movements always reconcile to the booked balance for any date range. | MUST |
| FR-704 | Holds have owner, reason, expiry, release/capture path, and are visible in the amount they reduce availability. | MUST |
| FR-705 | Define how **back-valued** movements affect availability, accrual, issued statements and submitted reports. | MUST |
| FR-706 | **Temporal view**: the balance and state as of any past date, reproducing what the customer was shown — including **imported dates**. ⟦DR-07, DR-08⟧ | MUST |

### 6.8 P8 — Controls, limits, authorisation

| ID | Requirement | Level |
|---|---|---|
| FR-801 | Every movement has an identified **initiator** and, where required, **approver**. | MUST |
| FR-802 | **Segregation of duties** enforceable. | MUST |
| FR-803 | Limits apply **across currencies** on a defined basis so splitting cannot circumvent them. | MUST |
| FR-804 | Limits apply across channels and accounts where the policy is customer-level. | MUST |
| FR-805 | Fraud controls: first-time beneficiary, velocity, unusual amount, sanctions screening before release. | MUST |
| FR-806 | Controls are **explainable**: a refusal carries a reason staff can act on. | MUST |
| FR-807 | **Freeze/restrict** with reason, scope, duration and audit trail. | MUST |

### 6.9 P9 — Truth, correction, evidence

| ID | Requirement | Level |
|---|---|---|
| FR-901 | Every state change affecting money or entitlement is **permanently recorded** with who/what/when/why. | MUST |
| FR-902 | **Reversals and corrections** are first-class operations, distinct from deletion or edit. | MUST |
| FR-903 | Statements for **any period and currency**: opening, closing, all movements including failed/cancelled/reversed, accrued interest, fees, tax withheld. | MUST |
| FR-904 | Statement content satisfies **disclosure requirements** per jurisdiction and per tenant. | MUST |
| FR-905 | **Dispute handling** linking claim, movement, investigation, outcome and provisional credit. | MUST |
| FR-906 | **Operational reconciliation** against schemes, correspondents and the ledger, surfacing breaks with context. | MUST |
| FR-907 | Retention per law and dispute windows, retrievable in usable form — including **migrated documents**. | MUST |
| FR-908 | Customer-initiated transaction search and export. | SHOULD |
| FR-909 | Where the market imposes **push-payment fraud reimbursement**, the system supports a claim, a decision, a payment out, and the deadline clock. ⟦DR-09⟧ | MUST |
| FR-910 | A claim records **vulnerability indicators** and the basis for any excess or refusal. | MUST |
| FR-911 | A single dispute carries **multiple concurrent deadlines**, each tracked separately. | MUST |

### 6.10 P10 — Product configuration and lifecycle

| ID | Requirement | Level |
|---|---|---|
| FR-1001 | Types, variants, rates, tiers, day counts, fees, limits, currencies and mandates are **configurable without new account types**. | MUST |
| FR-1002 | Configuration is **effective-dated** and never retroactive to calculated interest, fees or issued statements; **currency eligibility is effective-dated**. | MUST |
| FR-1003 | Account opening: eligibility, evidence, initial funding or zero-balance opening, identifier issuance. | MUST |
| FR-1004 | Closure defines outcomes for residual balances **in every currency**, accrual, holds, schedules and pending payments. | MUST |
| FR-1005 | Dormancy: trigger, notice, restrictions, fees, reactivation, escheatment — **account-level**, even where activity exists in only one currency. | MUST |
| FR-1006 | Fees: periodic, event-based, conditional — per currency with a defined settlement currency. | MUST |
| FR-1007 | Pricing by segment/household; refunds and waivers as auditable operations. | SHOULD |
| FR-1008 | Product configuration is **tenant-scoped**: one tenant's rates, currencies, limits and disclosures never apply to another. ⟦DR-07⟧ | MUST |
| FR-1009 | Disclosure text is **per tenant and per jurisdiction**, versioned with the product. ⟦DR-07⟧ | MUST |

### 6.11 P11 — Migration and cut-over ⟦DR-07, DR-08⟧

| ID | Requirement | Level |
|---|---|---|
| FR-1101 | Receiving a book of business is a **repeatable operation**, per tenant, at any time. | MUST |
| FR-1102 | Migration carries **each currency balance separately**, with **accrued-to-date as an opening figure**; pre-migration accrual is never recomputed under the new convention. | MUST |
| FR-1103 | Migration carries **open items**: holds, in-flight payments, scheduled/recurring instructions, beneficiaries. | MUST |
| FR-1104 | Migration carries **history to a stated depth**, including **documents as issued**, not only transactions. | MUST |
| FR-1105 | Any **imported date** is reconstructible exactly as shown. | MUST |
| FR-1106 | Items **in flight at a scheme or correspondent** are shadowed until settled, then reconciled. ⟦DR-17⟧ | MUST |
| FR-1107 | A **parallel-run tolerance** for balances, accruals and fees; differences outside it are explained before cut-over is complete. | MUST |
| FR-1108 | The **seam is disclosed**: what the opening balance includes and how pre-migration interest was calculated. | MUST |
| FR-1109 | Migrated data is **isolated per tenant**, including history, statements and recovery. | MUST |
| FR-1110 | The account/balance/movement model is **independent of any source system**. | MUST |
| FR-1111 | Every migration reconciles to the **source's control totals** per currency, per account and in aggregate. | MUST |
| FR-1112 | An **unmapped or ambiguous field fails the migration**; no default currency, no implicit zero. | MUST |
| FR-1113 | Mapping definitions are **versioned, retained and attributable**. | MUST |
| FR-1114 | Where the source lacks per-currency accrued interest, the opening figure is **declared and disclosed**, or zero. | MUST |
| FR-1115 | A **dry run** per tenant, producing a difference report in parallel-run terms, before commitment. | MUST |

---

## 7. Business Rules

**Money and value**
- BR-01 Every movement has currency, amount with defined precision, value date and booking date.
- BR-02 Within a currency, movements reconcile to that balance's booked amount.
- BR-03 Every movement has a counterpart; nothing sits in transit indefinitely.
- BR-04 Amounts use the currency's minor units — **JPY has none**.
- BR-05 Rounding differences are assigned to a named party and reported.

**Time**
- BR-06 Every time-dependent rule declares its time zone and calendar.
- BR-07 "Daily" means a defined banking-day boundary, consistent across accrual, cut-offs, limits and statements.
- BR-08 Back-dating is permitted only within a declared window and always produces explicit restatement.

**Currency resolution** ⟦DR-03⟧
- BR-23 Inbound currency resolves by precedence: explicit, scheme-implied, else reject.
- BR-24 No movement may default to the primary currency.
- BR-25 A balance created by a credit is a disclosed, notified event.

**Interest** ⟦DR-12 … DR-16⟧
- BR-09 Accrual is an obligation whether or not posted.
- BR-10 No interest on money not available under the disclosed basis.
- BR-11 A rate change never retroactively affects a disclosed period.
- BR-12 Interest and tax are per currency per account; never netted.
- BR-28 Rounding happens once per settlement, never daily; the residue is attributed.

**Ownership and authority**
- BR-13 A movement is authorised only if the actor held authority at the time of action.
- BR-14 Ownership classification is evidence-based and time-stamped; changes never reclassify past transfers. ⟦DR-02⟧
- BR-15 Joint instructions bind every movement.

**Payments and funding** ⟦DR-17, DR-18, DR-19⟧
- BR-16 Finality is the **scheme's** to declare, not the institution's and not the vendor's.
- BR-17 A returned payment reverses its credit; the resulting negative is the customer's obligation and is disclosed as such.
- BR-18 No instruction executes twice.
- BR-19 A payment exceeding the available balance is not released. Credit is out of scope and overdraft is a later module, so the outcome is **failure**.
- BR-20 Fees are disclosed before commitment and never silently netted.
- BR-29 A payment is not submitted unless its currency is funded, unless post-funding is explicitly accepted.
- BR-30 The customer is told the effective cut-off, not the published one.

**Evidence and tenancy**
- BR-21 Anything shown to a customer is reconstructible exactly.
- BR-22 No record of a money movement or entitlement is ever deleted.
- BR-26 One tenant's data, configuration and disclosures are invisible to every other. ⟦DR-07⟧
- BR-27 A migrated figure is defensible only if its source, mapping and cut-over are recorded. ⟦DR-08⟧

---

## 8. Non-Functional Requirements

| ID | Obligation | Why |
|---|---|---|
| NFR-01 | **Correctness before availability.** Degraded service is acceptable; a wrong balance is not. | Trust, audit, regulator |
| NFR-02 | **No double-spend, no lost movement** under retry or duplicate submission. | Direct loss |
| NFR-03 | **Reconcilable at all times**; breaks surfaced, not accumulated. | Finance, audit |
| NFR-04 | Disclosed **availability** per function, capped by the **vendor's availability** and the **scheme's operating windows**. ⟦DR-17⟧ | The promise cannot exceed what is delegable |
| NFR-05 | Disclosed **latency** for internal transfers, deposit credit and accrual visibility. | Product promise |
| NFR-06 | Peak behaviour: month-end capitalisation, payroll-day credits, cut-off bursts. | Predictable failure mode |
| NFR-07 | **Idempotency of commercial intent.** | Loss prevention |
| NFR-08 | Deterministic result for the same value date regardless of arrival order. | Reproducibility |
| NFR-09 | **Explainability** of every computed figure. | Service, audit |
| NFR-10 | **Auditability and non-repudiation.** | Regulation |
| NFR-11 | Data protection and purpose-limited access. | Regulation |
| NFR-12 | Retention per law and dispute windows. | Regulation |
| NFR-13 | Declared **RTO/RPO**; financial record loss is not permitted. | Continuity |
| NFR-14 | **Multi-tenancy is mandatory**: isolation of data, configuration, disclosures, SLAs, history and recovery. ⟦DR-07⟧ | BaaS mode |
| NFR-15 | **Change safety**: effective-dated, reversible without corrupting history. | Agility |
| NFR-16 | Observability of money: suspense, in-transit, unreconciled, per currency. | Ops control |
| NFR-17 | Understandable figures, statements, refusals and reasons. | Consumer protection |
| NFR-18 | Growth in accounts, tenants and currencies does not change per-account behaviour. | Economics |
| NFR-19 | **Parameter governance**: every rule that can differ per tenant is a versioned, attributable parameter — never a code path. | The only way three modes coexist |
| NFR-20 | **Dependency is declared three ways** — vendor, correspondent, scheme — with what is owned, what is inherited, and what happens when each degrades. ⟦DR-17, DR-18⟧ | Accountability |
| NFR-21 | **Migration is repeatable without degradation**: a second tenant's migration is no harder than the first. ⟦DR-08⟧ | BaaS economics |

---

## 9. Success Criteria

| ID | Criterion |
|---|---|
| SC-01 | Interest is reproducible by the customer from the disclosed rate, basis, day count and rounding point, for 100% of sampled periods — **and recomputable for pre-migration periods from migrated documents**. |
| SC-02 | A returned payment is communicated as a **distinct event with a reason, on the day it is received**, and is traceable to the original. ⟦DR-19⟧ |
| SC-03 | Every multi-currency account shows per-currency balances and a stated consolidation basis. |
| SC-04 | All failures, refusals and returns carry an understandable reason (measured by complaints on this topic). |
| SC-05 | Zero unreconciled differences in customer balances vs books at daily close. |
| SC-06 | Manual corrections below an agreed proportion of movements, all evidenced. |
| SC-07 | Straight-through processing at or above target; every exception categorised. |
| SC-08 | Interest expense per currency matches accrual within a disclosed tolerance. |
| SC-09 | FX position per currency explainable from customer conversions, with no unexplained residual. |
| SC-10 | Any sampled historical balance reconstructible as shown — including imported dates. |
| SC-11 | Deposit-protection reporting reconciles to customer-level balances per currency. |
| SC-12 | Zero unresolved audit findings on money-movement evidence. |
| SC-13 | New product variants, including per-tenant ones, introduced without domain change. |
| SC-14 | Account application to usable account within target. |
| SC-15 | Every migration reconciles to source control totals; every cut-over has an evidenced sign-off. |
| SC-16 | No tenant can observe another tenant's data, configuration or disclosure text — verified by test. |
| SC-17 | A currency with no instant scheme never shows an "instant" promise. |
| SC-18 | A balance auto-created by a credit never triggers a fee the customer was not told about. |
| SC-19 | The cut-off shown to the customer is the **effective** one: in a sample of submissions, no payment is accepted after the binding constraint for its currency. ⟦DR-18⟧ |
| SC-20 | In a sample of vendor outages, no customer was offered "resend" while the payment was still Pending — and no duplicate payment resulted. ⟦DR-19⟧ |

---

## 10. Assumptions Requiring Validation

| ID | Assumption | Impact if wrong |
|---|---|---|
| A-01 | The institution is a licensed deposit-taker; deposit protection and interest disclosure apply. | Compliance section changes |
| A-03 | Savings interest accrues daily and is capitalised monthly. | Confirmed by DR-13 |
| A-04 | Own-account transfers are same-day, low-risk, priced differently. | Fee/limit/control inversion |
| A-06 | FX rates come from a rate source with a spread; the institution does not make a market. | FX complexity changes |
| A-08 | KYC and screening exist; screening is the **institution's obligation**, possibly tooled by the vendor (FR-418). | Decision ownership unclear |
| A-09 | The institution is a **direct or sponsor-supported scheme participant** in each of the eight currencies, with funded nostros where required. ⟦DR-17⟧ | That currency is not deliverable |
| A-11 | Interest withholding tax applies in at least one market. | Reporting changes |
| A-12 | "Daily" is one banking day per currency's market — eight calendars. | Multi-calendar correctness |
| A-13 | Offshore renminbi (CNH), displayed as CNY. ⟦DR-11⟧ | Market marker, disclosure |
| A-14 | Every source system can supply per-currency balances and control totals. ⟦DR-08⟧ | FR-1102/1111 unachievable for that tenant |
| A-15 | Some sources **lack a statement archive**, making FR-1104 a declared exception. | M4 promise downgraded per tenant |
| A-16 | The institution has (or has a sponsor providing) **offshore CNH clearing access**. ⟦DR-11, DR-17⟧ | CNY is not deliverable |
| A-17 | At least one **partner bank funds each currency**, with a declared fallback for the majors. ⟦DR-18⟧ | A currency stops rather than degrades |

---

## 11. Risks and Unknowns

| ID | Risk | Why it matters |
|---|---|---|
| R-05 | **Negative-balance handling undecided in detail** (Q-11, Q-17). | Recovery, conduct |
| R-06 | **Status vocabulary settled but flat** (DR-19): three states under-describe "unknown" vs "awaiting". | Support cannot distinguish; R-24 |
| R-07 | **FX rate timing and quote validity undefined** (Q-09). | Conversion surprises |
| R-08 | **Migration is the acceptance bar** under 1-B — "the feature works" is no longer the test. | Delivery |
| R-09 | **Jurisdictions unconfirmed** (Q-29), multiplied by tenants. | Disclosure, retention, tax |
| R-11 | **Limit composition undefined** (Q-27). | Cross-currency circumvention |
| R-12 | **Dormancy regime unknown** — eight markets, different triggers. | Compliance |
| R-13 | **Fee currency settlement undefined** (Q-14). | Silent conversions |
| R-15 | **Dispute timelines unknown** (Q-30), now including Q-36. | Evidence cannot be produced in time |
| **R-16** | **Three concentrations**: vendor (connectivity), correspondent (nostro), scheme membership. Any one failing stops a currency. ⟦DR-17, DR-18⟧ | Three different suppliers, three failure modes |
| **R-17** | **Tenant variance explosion** — every parameter that can differ will. ⟦DR-07⟧ | Support and audit surface |
| **R-18** | **Auto-created balance sprawl**: dust balances, unexpected per-currency fees. ⟦DR-04⟧ | SC-18 is the only control |
| **R-19** | **CNH disclosed as CNY**: a counterparty may assume onshore. ⟦DR-11⟧ | Funds that can only move onshore |
| **R-20** | **JPY zero-decimal** mishandled at a boundary. | Off-by-100 errors |
| **R-21** | **In-flight at cut-over** — the most likely visible incident in a migration. | FR-1106 is the only mitigation |
| **R-22** | **Deferred investment requirements rot** without an owner and review date. | The increment will be mis-specified |
| **R-23** | **Funding-bank de-risking**: a partner can exit a currency with little notice. ⟦DR-18⟧ | The currency stops, not degrades |
| **R-24** | **Three states under-describe the money**; if support cannot tell "unknown" from "awaiting", the model is wrong. ⟦DR-19⟧ | Revisit trigger, not a label patch |

---

## 12. Open Questions

**Decided — do not re-open without a new DR:** Q-01, Q-02, Q-03, Q-08, Q-08a, Q-08b, Q-13, Q-15, Q-16, Q-19, Q-19a, Q-21, Q-23, Q-37, Q-38, Q-39 (see `decisions.md`).
**Deferred with the investment increment:** Q-07, Q-24.
**No blocking questions remain.** The set is stable subject to A-09, A-16 and A-17.

| ID | Question | Blocks | Owner |
|---|---|---|---|
| Q-20 | Rate type (fixed / reference-linked / discretionary) and notice period, per tenant and market? | FR-604/615, FR-1002 | Product + Compliance |
| Q-22 | How far back may accrual be restated, and what is disclosed? | FR-603, BR-08 | Compliance |
| Q-25 | Statements immutable-with-corrections, or reissued? | FR-903, BR-21 | Compliance + Ops |
| Q-11 | Who bears the loss when a reversal outruns the funds? | BR-17, R-05 | Risk |
| Q-09 | FX source, spread, quote validity and rounding per currency; which reference rate for the five non-ECB currencies? | FR-205/206/207 | Treasury |
| Q-10 | Direct pairs or triangulated; disclosed how? | FR-205, Q-09 | Treasury |
| Q-14 | Return/recall fee bearer, and in which currency? | FR-407/209 | Product |
| Q-27 | How do customer / user / account / product limits compose? | FR-803/804 | Risk |
| Q-17 | Are own-account transfers free and instant, and with what caps? | FR-502/503 | Product + Risk |
| Q-18 | Who is liable when an internal transfer is credited to the wrong account? | FR-505, FR-905 | Legal |
| Q-12 | Hold maxima per channel and currency; who may override? | FR-304, FR-1005 | Risk + Ops |
| Q-26 | Maximum back-dating window? | BR-08 | Ops |
| Q-29 | Which jurisdictions at launch, and per tenant? | FR-904/907, tax, dormancy | Compliance + Legal |
| Q-30 | Which dispute clocks apply, and how are concurrent deadlines managed? | FR-905/911 | Compliance |
| Q-31 | Who may change rates, fees and limits — per tenant, with what approval? | FR-1002, NFR-15 | Business + Compliance |
| Q-36 | Push-payment fraud reimbursement: which markets, what cap, what excess, what evidence? | FR-909/910 | Compliance + Legal |
| Q-04 | Revocation versus in-flight: which event binds? | FR-105, BR-13 | Compliance + Legal |
| Q-05 | Can an account change type or variant mid-life? | FR-102/108/109 | Product |
| Q-06 | Joint accounts on death — survivorship, shares, or freeze? | FR-106 | Legal |
| Q-28 | Escalation when a control blocks an urgent payment? | FR-806 | Ops |
| Q-32 | Can an account open at zero balance, and in what state? | FR-1003 | Product |
| Q-33 | Can a closed account be reopened; does a zero balance survive? | FR-1004, FR-216 | Product |
| Q-34 | Service levels per function, per tenant, under the vendor/scheme ceiling? | NFR-04 | Business |
| Q-35 | Base currency per tenant; single or multi-entity books? | FR-203, NFR-14 | Business |
| Q-40 | Vendor per scheme, **and** settlement access per currency (direct / sponsor / correspondent). | FR-401/416, R-16 | Treasury + Ops |
| Q-41 | Who is the legal PSP and scheme participant per tenant — platform, tenant, or sponsor bank? | FR-418, FR-909, disclosures | Compliance + Legal |

---

## 13. Glossary

| Term | Meaning |
|---|---|
| **Account** | Container owned by one or more parties, holding one or more currency balances |
| **Currency balance** | Amount, holds and accruals for one currency inside an account |
| **Tenant** | An entity whose book runs on this capability with its own configuration, disclosures and migration |
| **Vendor (connectivity)** | Supplier of the pipe that carries instructions to and from a scheme. Does not clear, settle or absorb returns |
| **Scheme** | The clearing/settlement arrangement (FPS, SEPA, SWIFT-carried correspondent payments, and each market's equivalent) |
| **Partner (funding) bank** | A correspondent bank holding nostro accounts through which a currency is funded |
| **Booked balance** | What has been definitively recorded |
| **Available balance** | Booked − holds − pending debits + released pending credits |
| **Value date** | Date from which a movement earns or costs interest |
| **Effective cut-off** | The earliest binding constraint across vendor, scheme and funding partner |
| **Accrual** | Interest earned but not posted |
| **Capitalisation** | Monthly event converting accrual into booked principal |
| **Beneficial owner** | Natural person(s) who ultimately own or control the funds |
| **Mandate** | Authority granted to a party to act on an account |
| **Finality** | Point beyond which a movement cannot be unilaterally reversed — declared by the **scheme** |
| **Suspense** | Position for value not attributable to a customer account |
| **Same-beneficial-owner transfer** | Movement between accounts with identical beneficial owners, evidenced per DR-02 |
| **Restatement** | Recomputation of a past obligation with an explicit adjustment |
| **Seam** | The cut-over boundary between a migrated book and the platform's conventions |
| **Control totals** | The source system's own reported totals, used to prove a migration |
| **CNH** | Offshore renminbi, market-priced, displayed as CNY; shares ISO code `CNY` with onshore renminbi |
| **Pending / Completed / Failed** | The three customer-facing payment states; returns are events, not states |

---

## 14. What This Document Deliberately Does Not Cover

No architecture, data structures, technology, delivery sequencing, staffing, vendor selection or operating model.

- `decisions.md` — what is decided and what it forces (DR-01 … DR-19)
- `open-questions-options.md` — options and evidence for what is not decided *(written before DR-17; Q-09, Q-10, Q-11 and Q-30 still describe a partner that clears and need re-basing)*
- `decisions-to-make.md` — the working checklist
- `CHECKPOINT.md` — status snapshot

**Stability condition:** no blocking questions remain. Three verifications can still remove a currency — **A-09** (scheme access), **A-16** (offshore CNH clearing), **A-17** (funding partner with fallback) — and two bound M4 per tenant: **A-14** (sources supply per-currency balances and control totals) and **A-15** (some sources lack a statement archive).
