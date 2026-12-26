# User Stories — Core Banking Capability

**Derived from:** `problem-analysis.md` v0.3, `decisions.md` DR-01…DR-21, `technical-requirements.md` v0.1
**Technique:** Elephant Carpaccio — the first epic is the thinnest possible end-to-end slice (open → deposit → transfer → statement → interest) that a single customer can actually use. Every later epic thickens that skeleton without breaking it.
**Traceability:** each story cites the FRs it realises and the DRs that fix its shape. Where an open question (Q-xx) changes the story's details, that is flagged — the story is still *negotiable* on those points, never on its value.

---

## Problem summary

A core banking capability that opens and maintains customer accounts of distinct types, holds **several currencies simultaneously inside one account**, accepts money in, moves money out over payment schemes, moves money between accounts, and pays **interest that accrues daily** on savings balances — while serving three operating modes at once: a new bank, a core replacement, and a BaaS/white-label tenant. Every rule that could differ per tenant will differ, and a book of business may arrive from an unseen source at any time (DR-07, DR-08).

Out of scope by decision (DR-09): investments, cards, credit/lending. Stories below never assume these; §6.6.2 of the baseline is a boundary record only.

## Personas used in stories

| Persona | Source |
|---|---|
| **Retail customer** (single owner) | S-01, J-1…J-8 |
| **Joint-account holder** | S-02 |
| **Corporate/SME treasury user** with mandates | S-03 |
| **BaaS tenant operator** | S-04 |
| **Branch/contact-centre agent** | S-08 |
| **Back-office operations analyst** | S-09 |
| **Risk & fraud analyst** | S-11 |
| **Compliance/KYC officer** | S-12 |
| **Auditor** | S-13 |
| **Product owner** | S-15 |
| **Migration/onboarding lead** | S-16 |
| **Finance/Treasury** | S-10 |

Scheme operators, connectivity vendors and partner banks appear as counterparties whose behaviour the stories must respect (cut-offs, screening blocks, nostros), not as actors with their own acceptance criteria.

---

# Epic 0 — Walking skeleton (thinnest vertical slice)

> Goal: one retail customer, one current account in one currency, can open it, fund it, see a correct balance, move money to another of their own accounts, and read a statement that reproduces every movement. No interest, no extra currencies, no schemes yet. This epic alone is demo-able.

### US-001 — Open my first account and get an identifier
**As a** retail customer
**I want** to open a current account, choose it from the account types offered to me, and receive an identifier I can give to others
**So that** I can start putting money in and being paid.

**Acceptance criteria**
- I am shown only the account types and currencies my bank offers me (eligibility is per product, closed by default — FR-204, FR-1003).
- I see, before I commit, the fees that apply and the minimum-balance conditions, if any (FR-1003, J-1).
- On completion I receive an account identifier and can see the account with a zero (or opening-funded) balance in each currency I am eligible to hold (FR-201).
- The account has exactly one type, and that type determines its interest behaviour and fee schedule (FR-102).
- My ownership is recorded: I am the legal owner (FR-103).

**Definition of done**
- A customer can complete opening end-to-end and the account appears in every view staff use, with the same facts.
- Every term in force at opening is reproducible later (terms snapshot — FR-109).

### US-002 — Put money into my account and know when it is usable
**As a** retail customer
**I want** to deposit money and see not just that it was received, but when I can actually use it
**So that** I never plan spending around money that is merely "on its way".

**Acceptance criteria**
- The deposit records the channel, counterparty and value date (FR-301).
- I can distinguish received / cleared / available / held for the deposit (FR-302).
- If the deposit is later reversed, I am told what happened and what it means for my balance, including when the reversal would take me negative (FR-303, FR-211).
- If a deposit refuses (limit, restriction), I am told the reason in plain terms (FR-307).

**Definition of done**
- Movements reconcile exactly to the booked balance for the account (BR-02).
- A reversal is visible as its own movement, never as an edit (FR-902).

### US-003 — Move money between my own accounts instantly
**As a** retail customer
**I want** to transfer money between two accounts I hold, in the same currency, without it being treated like an external payment
**So that** internal moves are predictable, fast, and priced (or free) as promised.

**Acceptance criteria**
- The transfer debits one of my balances and credits the other; the debit and credit are never in divergent states (FR-505).
- Finality and timing are defined and disclosed for internal transfers, independent of external schemes (FR-503).
- A reference I attach appears on both sides (FR-510).
- If I try to move more than the available balance, the transfer is refused with a reason before commitment (FR-803 at minimum, per Q-27 composition — negotiable detail).

**Definition of done**
- Ownership relationship between the two accounts is derived from evidence, and where evidence is missing the transfer fails closed to third-party treatment (FR-502, DR-02).
- Resubmission of the same instruction never moves money twice (FR-411 principle).

### US-004 — See my balance and my history on a statement
**As a** retail customer
**I want** a statement for any period showing every movement — including failed, cancelled and reversed ones — and a balance I understand
**So that** I can check my bank against my own records and dispute anything wrong.

**Acceptance criteria**
- Any displayed "balance" states *which* balance it is: booked, available, held (FR-701, FR-702).
- The statement shows opening, closing and all movements for the period (FR-903).
- Failed and reversed items appear, linked to what they relate to (FR-903, FR-402a).
- I can view the balance and history *as of any past date* (FR-706).

**Definition of done**
- Movements reconcile to the booked balance for any date range (FR-703).
- The statement is reproducible by an auditor from the record of movements (FR-901).

### US-005 — My money never disappears silently
**As a** retail customer
**I want** every change to my money to carry who did it, when, and why
**So that** if something looks wrong I (or my bank) can always reconstruct it.

**Acceptance criteria**
- Every state change affecting money or entitlement is permanently recorded with who/what/when/why (FR-901).
- Corrections are new records; nothing is deleted or edited in place (FR-902).
- Staff can explain any refusal I received with a reason they can act on (FR-806).

**Definition of done**
- An auditor can take any period and reproduce the complete population of changes (S-13 interest).

---

# Epic 1 — Multi-currency: one account, many balances (P2, P7)

### US-101 — Hold several currencies in one account
**As a** retail customer (or corporate)
**I want** one account that holds balances in each of the currencies my product supports
**So that** I have one relationship and one statement set, not eight accounts.

**Acceptance criteria**
- Each currency has an independent balance, holds and interest (FR-201, DR-01).
- I see each balance separately, plus a meaningful total on a declared primary/reporting currency with a disclosed conversion basis (FR-203).
- Currencies I can hold are a product parameter, shown to me at opening (FR-204).
- An inbound credit is credited **in the currency of the payment**; the system never defaults to my primary currency (FR-201a, DR-03).
- My receiving details state that credits arrive in the payment's currency and which currencies are accepted (FR-201b).

**Definition of done**
- Every movement is attributable to exactly one currency; ambiguous input is rejected, not guessed (FR-202).

### US-102 — A credit in a currency I don't hold creates the balance, and tells me
**As a** retail customer
**I want** money arriving in an eligible currency I don't yet hold to simply appear as a new balance — with a notice — rather than being bounced or silently converted
**So that** I am never surprised by a returned payment or an unexpected exchange.

**Acceptance criteria**
- If the currency is eligible for my product, the balance is created and the credit applies (FR-207b, DR-04).
- The creation is a recorded, notified event and visible on the statement (FR-201c).
- If the currency is *not* eligible, or my account is frozen/restricted/dormant/closing, the money goes to suspense with a defined resolution path (FR-312).
- Silent conversion is prohibited (FR-207b).
- Fee treatment of the new balance is disclosed at creation (FR-215).

**Definition of done**
- A zero balance left by a reversal is resolved by a stated rule that keeps statement continuity (FR-216).

### US-103 — Convert between my currencies with the rate visible before I commit
**As a** retail customer
**I want** to convert between two of my balances and see the rate, timestamp, spread, rounding and resulting amounts *before* I confirm
**So that** I never experience the "rate moved between quote and execution" complaint (S-01).

**Acceptance criteria**
- The conversion screen/disclosure shows rate, timestamp, spread, rounding and both resulting amounts before commitment (FR-205).
- What happens when the quote is no longer valid at execution is defined and disclosed (FR-207).
- Conversion amounts are computed in exact decimal arithmetic and rounded at quote time to the target currency's minor unit, including zero-decimal JPY (FR-206).
- A refused conversion distinguishes "not convertible" from "insufficient funds" (FR-217).
- **Negotiable:** the rate policy itself (reference+spread vs market+variable vs provider) is Q-09 — the story's *disclosure* requirements hold regardless.

**Definition of done**
- All eight launch currencies carry a conversion-permission class; all are freely convertible at launch (FR-217).

### US-104 — My renminbi balance is unambiguous
**As a** retail customer holding CNY
**I want** my renminbi balance to be clearly the offshore one, and an inbound "CNY" payment to land in the right place every time
**So that** I never have a balance I can't explain.

**Acceptance criteria**
- The balance is displayed as CNY but is internally offshore renminbi (CNH) with a market marker (FR-214, DR-11).
- An inbound CNY credit is never ambiguous about which balance it belongs to (FR-214).
- **Dependency:** deliverability of CNY is gated by verification A-16 (offshore CNH clearing access) — if it fails, this story is descoped for that tenant, not re-specified.

**Definition of done**
- Statements and totals treat CNY consistently with the disclosed convention.

### US-105 — See exactly which balances my money is in
**As a** retail customer
**I want** every view of my money to state booked vs available vs held vs pending, per currency
**So that** I am never confused about whether I can spend it.

**Acceptance criteria**
- Per currency I can see: booked, available, held, pending credits, pending debits, accrued-not-posted, and value-dated figures (FR-701).
- Holds show owner, reason, expiry and the availability they reduce (FR-704).
- Back-valued movements have a defined effect on availability, accrual and issued statements (FR-705).

**Definition of done**
- Temporal view: the state as of any past date reproduces what I was shown then, including imported dates (FR-706).

---

# Epic 2 — Money out: payments over schemes (P4)

### US-201 — Pay someone for the first time
**As a** retail customer
**I want** to add a beneficiary and send a payment, being told the cost, the speed, the expected value date and the effective cut-off *before* I submit
**So that** I know exactly what I am committing to.

**Acceptance criteria**
- Beneficiary management distinguishes first-time from previously used (FR-404).
- I am told the one customer-visible price that already includes vendor, correspondent and scheme fees (FR-419, DR-17).
- I am told the **effective cut-off** — the earliest binding constraint across vendor, scheme and funding partner — and the expected value date (FR-421, FR-403).
- "Instant" is offered only where a real instant route exists; otherwise the model states "no instant route" without appearing broken (FR-420).
- Screening refusal reasons distinguish our block, the funding partner's hard stop, and the scheme's (FR-418). The funding partner's block cannot be overridden.

**Definition of done**
- Submission reserves capacity at acceptance (holds the balance/limit), not only at processing (FR-405/DR-21 principle, TR-22).
- A submission returns immediately with a status handle; the outcome arrives as an event (TR-19).

### US-202 — Track my payment through exactly three states
**As a** retail customer
**I want** my payment to show Pending, Completed or Failed — with a readable reason on Failed — and never a state I have to decode
**So that** "Completed" means something and scheme jargon never reaches me.

**Acceptance criteria**
- Exactly three customer states, one vocabulary across all schemes and currencies; scheme-native codes are never shown (FR-402, FR-417, DR-19).
- Each state carries a time: Pending has an expected-by, Failed a timestamp, Completed is final (FR-402b).
- Every customer state maps to a declared scheme status; an unmapped code raises an alarm and never defaults to Pending (FR-416).
- Status enquiry is available (FR-414).

**Definition of done**
- Finality is understood as the scheme's, not the status's (FR-402b).

### US-203 — When a payment comes back, I get the money and an explanation
**As a** retail customer
**I want** a returned payment to appear as a new credit linked to the original, with the reason in plain terms
**So that** a "Completed" payment that bounces never leaves me guessing which of three failures occurred.

**Acceptance criteria**
- A return posts a new credit movement linked to the original, with a reason; a Completed payment is never silently reversed (FR-402a, DR-19).
- Returns, recalls and scheme rejections are events attached to the payment, never statuses (FR-402).
- Return fees, if any, are charged per the disclosed policy (FR-407; **negotiable:** who bears them is Q-14).
- My remittance reference is preserved end-to-end, including on returns (FR-412).
- **Negotiable:** who bears reversal loss is Q-11.

**Definition of done**
- I can request a recall where the scheme permits (FR-414/415).

### US-204 — Schedule and repeat payments safely
**As a** retail customer (or corporate treasury user)
**I want** standing and recurring payments that I can skip, amend or cancel, and that behave predictably when funds are short
**So that** my obligations continue without manual effort and never fail silently.

**Acceptance criteria**
- I can set up scheduled/recurring instructions with skip/amend/cancel (FR-408).
- Insufficient-funds behaviour is defined and disclosed before I create the schedule.
- Cancellation/amendment windows have disclosed cut-offs (FR-410).
- Retry or resubmission never duplicates effect (FR-411).

**Definition of done**
- A payment stuck after exhausted retries is visible, aged and owned — never dropped (FR-906 / TR-24 principle, in user terms: support can always tell me what happened to it).

### US-205 — Pay in bulk with per-item results
**As a** corporate/SME treasury user
**I want** to submit a batch of payments and get a result per item plus a reconcilable batch total
**So that** one failure in a hundred never leaves me not knowing which hundred failed.

**Acceptance criteria**
- Bulk submission reports per-item results and a batch total that reconciles (FR-409).
- Limits apply at a defined lifecycle point and I am told which limit stopped an item (FR-405, FR-806).
- Batch restart after failure has no double effect (FR-411 principle).

**Definition of done**
- Cross-currency payments in a batch disclose rate and fee per item (FR-413).

### US-206 — A payment is only sent when it can be funded
**As a** retail customer
**I want** to be told *before submission* if my payment cannot be funded, rather than having it fail after I committed
**So that** refusal-before-submission and failure-after-submission are never confused with each other.

**Acceptance criteria**
- Where funding cannot be confirmed for a currency, the payment is not submitted — unless post-funding is explicitly accepted (FR-422, DR-18).
- The distinction between refused-before-submission and failed-after-submission is visible to me and to staff (FR-422).

**Definition of done**
- **Dependency:** per-currency funding partners and fallbacks are verification A-17; a currency without a confirmed funding route is not deliverable, and customers of that tenant are not shown it as an option.

---

# Epic 3 — Money sideways: transfers (P5)

### US-301 — Transfer to someone else's account at our bank
**As a** retail customer
**I want** to move money to another customer's account inside the bank, with the same protections I expect from an external payment where they matter
**So that** internal moves are convenient but not carelessly trusted.

**Acceptance criteria**
- Transfers work between any two accounts held, same or different beneficial owner (FR-501).
- Ownership relationship (same-owner / related-party / third-party) is derived from the KYC ownership graph corroborated by registry verification, timestamped and versioned (FR-502, DR-02).
- Where ownership is not evidenced, the transfer **fails closed** to third-party treatment (FR-502).
- Third-party internal transfers carry the same fraud, limit and verification expectations as external payments, adjusted for reduced settlement risk (FR-506).
- A refusal based on ownership classification is explained without disclosing another person's data, and is contestable (FR-513).

**Definition of done**
- The ownership graph refreshes on a defined cadence; a stale graph degrades to third-party rather than keeping a stale exemption (FR-514).
- Transfer to a non-customer becomes a payment with a disclosed hand-over point (FR-507).

### US-302 — Schedule transfers between my accounts
**As a** retail customer
**I want** scheduled/recurring transfers between my own accounts
**So that** routine movements (e.g. current → savings) happen without me.

**Acceptance criteria**
- Scheduled/recurring transfers supported with the same skip/amend/cancel behaviour as payments (FR-508).
- Reversal/cancellation only where funds are recoverable, stated before confirmation (FR-509).
- Cross-currency own-account transfers disclose rate, spread and resulting amounts per US-103 (FR-504 → FR-205/206/207).

**Definition of done**
- **Negotiable:** pricing of own-account transfers (free/unlimited, capped, non-instant, or priced) is Q-17 — safe only because DR-02 evidences ownership; the story holds under any answer.

---

# Epic 4 — Interest: earn what was advertised (P6.1)

### US-401 — See interest accrue daily on my savings balance
**As a** savings customer
**I want** interest to accrue every day on the balance I can see, so the figure growing in my account matches the illustration I was given
**So that** interest is predictable, not a mystery monthly number.

**Acceptance criteria**
- Accrual is daily on the closing booked balance per currency, Act/365 fixed (1/365 in every year, including leap years), on the value date (FR-601, DR-12/DR-15).
- Tier and minimum-balance tests use the same basis (FR-601a).
- Accrual is per currency independently, never netted (FR-609).
- Accrued (unrounded) and credited (rounded) figures are distinct on statements (FR-206a, FR-607, DR-16).

**Definition of done**
- Accrual is reproducible from a statement (FR-602).
- **Dependency:** A-09 scheme access does not gate interest; no external verification blocks this epic.

### US-402 — Interest capitalises monthly and I can verify the math
**As a** savings customer
**I want** accrued interest to be paid into my balance monthly, with the APY I was quoted derived from that same monthly compounding
**So that** the advertised rate and the paid rate are the same promise.

**Acceptance criteria**
- Capitalisation happens monthly on the last calendar day, paid into the balance as principal; the new principal accrues from the day after (FR-608, DR-13).
- The advertised APY is derived from monthly capitalisation of a daily accrual, not the nominal rate (FR-608a).
- Closing an account before capitalisation pays accrued interest (FR-608).
- Rate changes take effect from an effective date/time, applied pro rata within a period (FR-604).
- Withholding tax, where applicable, is computed, deducted, reported and disclosed (FR-610).

**Definition of done**
- Edge cases behave as defined: mid-period open/close, zero/negative balance, dormancy, last-day rate change, leap year, closure with unpaid accrual (FR-611).

### US-403 — Interest can be corrected without rewriting history
**As a** back-office operations analyst (on behalf of a customer)
**I want** to restate or reverse an interest posting through an explicit, auditable adjustment
**So that** errors are fixed without ever editing what the customer was told.

**Acceptance criteria**
- Accrual is restatable through an explicit, auditable adjustment (FR-603).
- Interest postings are reversible through an auditable adjustment (FR-613).
- **Negotiable:** the restatement window (none / current period / any period via adjustment) is Q-22; it must be at least as long as the longest dispute window.

**Definition of done**
- Every convention used is a per-tenant, per-product, effective-dated parameter, never a hard-coded constant (FR-616, DR-07).

### US-404 — Rates, tiers and conditions are configurable per tenant
**As a** product owner (BaaS tenant operator or internal)
**I want** rates, tiers, day counts, minimum balances and promotional rates to be configuration, effective-dated, and scoped to my tenant
**So that** I can launch and change products without new account types, and one tenant's rules never leak into another's.

**Acceptance criteria**
- Tiered rates with defined marginal vs whole-balance behaviour (FR-605).
- Minimum-balance conditions disclosed per currency (FR-606).
- Promotional rates with automatic reversion (FR-615).
- Configuration is effective-dated and never retroactive to calculated interest, fees or issued statements (FR-1002).
- Tenant-scoped: one tenant's rates, currencies, limits and disclosures never apply to another (FR-1008, DR-07).

**Definition of done**
- **Negotiable:** rate type and notice (fixed/floating/discretionary/promotional per tenant and market) is Q-20.

---

# Epic 5 — Authority, controls and limits (P1, P8)

### US-501 — Act on an account only within my authority
**As a** joint-account holder or corporate mandate holder
**I want** access, initiation and approval roles with limits, enforced at the moment I act
**So that** nobody can move money they are not authorised to move, and no one can quietly change the rules mid-transaction.

**Acceptance criteria**
- Mandate roles (view, initiate, approve, administer) with limits (FR-104).
- Authority is enforced at the moment of action; revocation semantics are keyed to the order's point of irrevocability (FR-105; **negotiable:** exact revocation window is Q-04).
- Joint-account operating instructions are enforced on every movement (FR-106).
- Every movement has an identified initiator and, where required, an approver; segregation of duties is enforceable (FR-801, FR-802).

**Definition of done**
- Account lifecycle states each define which operations are permitted (FR-107).

### US-502 — Limits that cannot be gamed by splitting
**As a** risk & fraud analyst
**I want** limits that apply across currencies, channels and accounts on a defined basis
**So that** a customer (or an attacker) cannot circumvent a limit by splitting across my currencies or accounts.

**Acceptance criteria**
- Limits apply across currencies on a defined basis (FR-803); thresholds expressed as single amounts have a defined currency and conversion basis (FR-208).
- Customer-level limits apply across channels and accounts (FR-804).
- A limit refusal carries a reason staff can act on (FR-806).

**Definition of done**
- **Negotiable:** limit composition (per transaction / account-day / customer-aggregated / role / layered) is Q-27 — layered is the only composition that resists cross-currency splitting.

### US-503 — Fraud controls that explain themselves
**As a** retail customer
**I want** first-time-beneficiary holds, velocity and unusual-amount checks to protect me — and when I'm stopped, to be told why
**So that** controls feel like protection, not obstruction.

**Acceptance criteria**
- Fraud controls include first-time beneficiary, velocity, unusual amount, and sanctions screening before release (FR-805).
- Screening is the institution's obligation with exactly one decision-maker; the three refusal origins are distinguished by reason code (FR-418).
- Holds carry reason, amount, currency, expiry and authorising party (FR-304).
- **Negotiable:** hold maxima (statutory vs risk-based within a disclosed max) is Q-12.

**Definition of done**
- Freeze/restrict operations carry reason, scope, duration and audit trail (FR-807).

---

# Epic 6 — Evidence, disputes and statements (P9)

### US-601 — Statements I can rely on, per currency and consolidated
**As a** retail customer
**I want** statements for any period and currency — including a consolidated view with its basis stated — satisfying my jurisdiction's disclosures
**So that** I have one trustworthy document set for tax, disputes and peace of mind.

**Acceptance criteria**
- Statements for any period and currency: opening, closing, all movements including failed/cancelled/reversed, accrued interest, fees, tax withheld (FR-903).
- Per-currency and consolidated views, with the consolidation basis stated (FR-210).
- Content satisfies disclosure requirements per jurisdiction and per tenant (FR-904).
- **Negotiable:** statement immutability model (immutable+corrections / reissue / erratum) is Q-25.

**Definition of done**
- Customer-initiated search and export of transactions is available (FR-908).
- Retention per law and dispute windows, retrievable in usable form (FR-907).

### US-602 — Dispute a transaction with tracked clocks
**As a** retail customer
**I want** to raise a dispute and see it linked to the movement, the investigation and the outcome, with every deadline tracked
**So that** I am never left wondering whether my claim was missed.

**Acceptance criteria**
- Dispute handling links claim, movement, investigation, outcome and any provisional credit (FR-905).
- A single dispute can carry multiple concurrent deadlines, each tracked separately (FR-911).
- **Negotiable:** the dispute clocks themselves (60-day / 13-month / 5-day reimbursement) are Q-30, which depends on Q-36.

**Definition of done**
- Operational reconciliation against schemes, correspondents and the ledger surfaces breaks with context (FR-906) — in user terms: support can always see where money and records disagree.

### US-603 — Fraud reimbursement where the law requires it
**As a** retail customer in a market with push-payment fraud reimbursement rules
**I want** to make a claim, receive a decision, and get reimbursed within the legal deadline where required
**So that** I am not out of pocket for authorised push payments to fraudsters.

**Acceptance criteria**
- The system supports a claim, a decision, a payment out, and the deadline clock (FR-909, DR-09).
- A claim records vulnerability indicators and the basis for any excess or refusal (FR-910).
- **Blocking dependency:** Q-36 (which markets, what cap, what excess, what evidence) is mandatory and unresolved — this story cannot be accepted until Q-36 and Q-30 are answered. It is the highest-value open question in the set.

**Definition of done**
- Reimbursement decisions are auditable (S-13/S-14 interest).

---

# Epic 7 — Lifecycle: open, rest, close (P10)

### US-701 — Close my account without stranding money
**As a** retail customer
**I want** to know in advance what happens to residual balances in every currency, accrued-but-unpaid interest, holds and schedules when I close
**So that** nothing of mine is stranded or forfeited silently.

**Acceptance criteria**
- Closure outcomes are defined for residual balances **in every currency**, accrual, holds, schedules and pending payments (FR-1004).
- Accrued interest is paid at closure (FR-608).
- A zero balance left by a reversal at closure is resolved by a stated rule (FR-216).

**Definition of done**
- Closure is recorded and reproducible (FR-901); the account cannot sit partly deposit and partly investment (FR-112, DR-09 boundary).

### US-702 — Dormancy is handled, not discovered
**As a** retail customer with a forgotten account
**I want** dormancy triggers, notices, restrictions and reactivation to follow a disclosed policy
**So that** my account is never frozen without warning, and never escheated without cause.

**Acceptance criteria**
- Dormancy trigger, notice, restrictions, fees, reactivation and escheatment are defined (FR-1005).
- Dormancy is account-level even where activity exists in only one currency (FR-1005).
- A credit arriving on a dormant account goes to suspense with a defined path (FR-312).

**Definition of done**
- **Negotiable:** account type change (current ↔ savings) rules are Q-05; survivorship on joint accounts is Q-06.

### US-703 — Fees I can predict
**As a** retail customer
**I want** periodic, event-based and conditional fees per currency, with a defined settlement currency, and waivers/refunds as visible operations
**So that** fee income never arrives as a surprise.

**Acceptance criteria**
- Fees are configurable per currency with a defined settlement currency (FR-1006).
- A fee in a currency I don't hold has a defined outcome (FR-209).
- Pricing by segment/household; refunds and waivers are auditable operations (FR-1007).

**Definition of done**
- Disclosure text is per tenant and per jurisdiction, versioned with the product (FR-1009, DR-07).

---

# Epic 8 — Migration and cut-over (P11) — the third mode made real

### US-801 — My book arrives from an unknown source and just works
**As a** migration/onboarding lead
**I want** receiving a book of business to be a repeatable operation per tenant, with each currency balance carried separately and accrued-to-date as an opening figure
**So that** cut-over is an operation I can run any time, not a project I fear.

**Acceptance criteria**
- Receiving a book is repeatable, per tenant, at any time (FR-1101).
- Each currency balance is carried separately; accrued-to-date is an opening figure; pre-migration accrual is never recomputed under the new convention (FR-1102).
- Where the source lacks per-currency accrued interest, the opening figure is declared and disclosed, or zero (FR-1114; assumption A-15 — some sources will lack a statement archive).
- The account/balance/movement model is independent of any source system (FR-1110, DR-08).

**Definition of done**
- Migrated data is isolated per tenant, including history, statements and recovery (FR-1109).

### US-802 — Open items continue across the seam
**As a** retail customer whose bank changed provider
**I want** my standing orders, holds, in-flight payments and beneficiaries to continue across migration, with in-flight items shadowed until settled
**So that** no schedule silently stops and no payment is double-sent.

**Acceptance criteria**
- Migration carries open items: holds, in-flight payments, scheduled/recurring instructions, beneficiaries (FR-1103).
- Items in flight at a scheme or correspondent are shadowed until settled, then reconciled (FR-1106, DR-17).
- Any imported date is reconstructible exactly as shown (FR-1105).

**Definition of done**
- **Top risk R-21 (in-flight at cut-over) is the acceptance test:** the most likely visible incident in a migration has a defined, exercised path.

### US-803 — History and documents carry over as issued
**As a** retail customer
**I want** my history to a stated depth, including documents as issued, to remain retrievable after migration
**So that** my records survive the move.

**Acceptance criteria**
- Migration carries history to a stated depth, including documents as issued, not only transactions (FR-1104).
- Retention and retrievability obligations extend to migrated documents (FR-907).
- The seam is disclosed: what the opening balance includes and how pre-migration interest was calculated (FR-1108).

**Definition of done**
- **Assumption A-14:** sources can supply per-currency balances and control totals — if a source cannot, that tenant's migration is bounded accordingly (declared exception), not silently absorbed.

### US-804 — Prove the migration before committing to it
**As a** migration/onboarding lead
**I want** a dry run per tenant producing a difference report in parallel-run terms, and reconciliation to the source's control totals per currency, per account and in aggregate
**So that** cut-over accuracy is demonstrated, not hoped for.

**Acceptance criteria**
- A dry run per tenant produces a difference report before commitment (FR-1115).
- Every migration reconciles to source control totals per currency, per account, aggregate (FR-1111).
- A parallel-run tolerance exists for balances, accruals and fees; differences outside it are explained before cut-over is complete (FR-1107).
- An unmapped or ambiguous field **fails** the migration — no default currency, no implicit zero (FR-1112).
- Mapping definitions are versioned, retained and attributable (FR-1113).

**Definition of done**
- **Top risk R-08:** under replacement mode, "the feature works" is no longer the acceptance bar — migration parity is. This story is where that bar is set.

---

# Epic 9 — Tenancy and configuration at platform level (P10, DR-07)

### US-901 — My tenant's rules are my rules
**As a** BaaS tenant operator
**I want** product configuration, limits, currencies, disclosures and SLAs to be mine, effective-dated, and isolated from every other tenant
**So that** I can run my brand without another tenant's changes ever touching me.

**Acceptance criteria**
- Types, variants, rates, tiers, day counts, fees, limits, currencies and mandates are configurable without new account types (FR-1001).
- Configuration is tenant-scoped and effective-dated (FR-1002, FR-1008).
- The terms snapshot in force at any past date is reproducible, including per-tenant conventions (FR-109).

**Definition of done**
- **Top risk R-17 (tenant variance explosion):** every parameter that can differ will differ; configuration governance is the only defence.
- **Blocking dependency:** Q-41 (who is the legal PSP per tenant) decides who screens, who bears returns and who is named in disclosures — US-901's *isolation* holds regardless, but disclosure content depends on it.

### US-902 — Change authority over my configuration
**As a** BaaS tenant operator (or internal product owner)
**I want** changes to rates, limits and disclosures to follow an approval process I choose, with an audit trail
**So that** no single person can change my product silently.

**Acceptance criteria**
- Change authority (single approver / maker-checker / committee / automatic passthrough) is configurable per tenant (FR-1002, NFR-15; **negotiable:** Q-31).
- Every configuration change is recorded who/what/when/why (FR-901).
- No change is retroactive to calculated interest, fees or issued statements (FR-1002).

**Definition of done**
- Jurisdictional scope of disclosures and tax/dormancy rules is configurable per tenant (**negotiable:** Q-29 — one entity / EEA+UK / US+EU+UK / multi-entity).

---

# Sequencing rationale

| Wave | Epics | Why here |
|---|---|---|
| **1 — Walking skeleton** | Epic 0 | Thinnest end-to-end slice: proves the account/balance/movement model (DR-01) and the evidence principle (FR-901) with one customer, one currency. Everything later thickens this without breaking it. |
| **2 — Currency as a model** | Epics 1, 5 | Multi-currency is the defining property of this system (§1.3: "currency and identity were never the same problem"). Authority/limits land with it because limits-across-currencies (FR-803) is only meaningful once multiple balances exist. |
| **3 — Money out** | Epic 2 | Highest external-risk area: scheme, vendor and funding layers (DR-17/18) and the three-state model (DR-19). Verifications A-09/A-16/A-17 gate *which currencies* ship, not whether the epic is built. |
| **4 — Money sideways + interest** | Epics 3, 4 | Transfers reuse Epic 0/1 machinery; interest is fully decided (DR-12/13/15/16) with no external verification gating it — the safest high-value epic to run in parallel. |
| **5 — Evidence & disputes** | Epic 6 | Statements/disputes depend on movement history existing. US-603 is deliberately late *and flagged blocking*: Q-36/Q-30 must be answered first; it changes obligations, not detail. |
| **6 — Lifecycle & tenancy** | Epics 7, 9 | Closure/dormancy/fees assume the movement model; tenant configuration assumes product parameters exist to configure. |
| **7 — Migration last, but designed first** | Epic 8 | Migration is the acceptance bar under replacement mode (R-08) and continuous under BaaS. The *model* must be source-independent from Epic 0 (FR-1110), so its stories are built late but its constraints shape every earlier epic. |

**Cross-cutting from day one (not stories, constraints on all of them):**
- Every movement carries currency, amount with defined precision, value date and booking date (BR-01); every movement has a counterpart (BR-03).
- Resubmission never duplicates effect (FR-411) — idempotency is a property of Epic 0's skeleton, not a later feature.
- Investments, cards and credit never appear (DR-09 boundary, FR-112).

# Open-question exposure map

Stories are written so that **only the negotiable detail changes** when an open question is answered:

| Question | Affects | Does not affect |
|---|---|---|
| Q-36 / Q-30 (blocking) | US-603 acceptance, US-602 clocks | Epic 0–5 machinery |
| Q-09 / Q-10 (FX policy, pairs) | US-103 rate disclosure content | US-103's pre-commitment disclosure requirement |
| Q-11 / Q-14 / Q-18 (loss, return fees, misdirection) | US-203, US-201 fee attribution | Three-state model, return-as-event |
| Q-22 / Q-25 (restatement, immutability) | US-403 window, US-601 statement model | Auditability of adjustments |
| Q-27 / Q-12 (limits, holds) | US-502, US-503 composition | Cross-currency limit basis |
| Q-17 (own-account pricing) | US-302 pricing | Ownership-evidenced treatment |
| Q-20 / Q-31 / Q-29 (rates, authority, jurisdictions) | US-404, US-902, US-901 detail | Tenant isolation itself |
| Q-04 / Q-05 / Q-06 (revocation, type change, survivorship) | US-501, US-702 detail | Moment-of-action enforcement |

# Verifications that gate currency deliverability (not story validity)

| Verification | Removes |
|---|---|
| A-09 scheme access per currency | that currency from US-101/201/205 for affected tenants |
| A-16 offshore CNH clearing | US-104 (CNY) |
| A-17 funding partner per currency | US-206 for that currency |

# Completeness check

Every in-scope problem area is covered with no gaps and no overlap with deferred scope:

| Area | Epics/stories |
|---|---|
| P1 structure/ownership/authority | US-001, US-501 |
| P2 multi-currency | US-101…US-104 |
| P3 deposits | US-002 (skeleton), US-102 (auto-create path), US-503 (holds) |
| P4 payments | US-201…US-206 |
| P5 transfers | US-003, US-301, US-302 |
| P6.1 interest | US-401…US-404 (P6.2 investments excluded by DR-09) |
| P7 balance semantics | US-105 |
| P8 controls/limits | US-502, US-503 |
| P9 truth/evidence | US-004, US-005, US-601…US-603 |
| P10 configuration/lifecycle | US-701…US-703, US-901, US-902 |
| P11 migration | US-801…US-804 |

Journey coverage: J-1 (US-001), J-2 (US-002), J-3 (US-101/103/105), J-4 (US-201…203), J-5 (US-003/302), J-6 (US-401…404), J-7 (US-004/601/602), J-8 (US-701), J-9 (US-801…804). All nine customer journeys have at least one story; all sixteen stakeholders appear as actors or counterparties.

**How the set solves the problem:** Epic 0 proves the core model with one customer and one currency. Epics 1–5 thicken it along the exact axes the baseline identifies as hard — currency-as-model, the three payment layers, ownership-as-evidence, daily-accrual interest — while every hard-won decision (DR-01…DR-21) is embedded as an acceptance criterion rather than re-litigated. Epics 8–9 deliver the two modes that make this *not* a single-bank product: repeatable migration and tenant isolation. The open questions are quarantined in the exposure map so delivery can proceed around them, except Q-36/Q-30, which block US-603 by construction.
