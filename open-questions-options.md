# Open Questions — Options Analysis with External Evidence

**Version:** 0.1
**Companion to:** `problem-analysis.md` v0.1
**Purpose:** For each of the 35 open questions (Q-01 … Q-35), present the realistic options, what external evidence bears on them, what distinguishes the options, and the least-regret default pending a business decision.
**Status:** Options only. No option here is an implementation proposal, and no option is chosen on the reader's behalf.

---

## 1. Method and Confidence Grading

Sources were retrieved from primary legal/regulatory texts and named institutional publications. Where a source could not be retrieved, the claim is marked **Unverified** and is not relied on.

| Grade | Meaning |
|---|---|
| **A — Primary law/rule** | Text of a statute, regulation, directive, or scheme rule retrieved directly |
| **B — Official guidance/institution** | Regulator, central bank, or scheme operator publication |
| **C — Market documentation** | Provider's own published product documentation (describes market practice, not rules) |
| **D — Unverified** | Plausible, widely repeated, but not confirmed from a primary source here — never load-bearing |

**Important limitation:** Most of these questions are *commercial* questions, not legal ones. The law usually constrains the *disclosure* of a choice rather than the choice itself. Only six questions are materially constrained by external rule (Q-19, Q-20, Q-21, Q-25, Q-30, and the deposit-protection part of Q-29). The rest are business decisions where research supplies *market precedent*, not answers.

---

## 2. Evidence Register

| ID | Finding used below | Grade | Source |
|---|---|---|---|
| E1 | Interest must be calculated on the **full amount of principal for each day**, using either the **daily balance** or **average daily balance** method; daily rate of at least **1/365**, and **1/366 may be used in a leap year**; interest accrues until the day funds are withdrawn | A | 12 CFR 1030.7 — https://www.ecfr.gov/current/title-12/chapter-X/part-1030/subpart-A/section-1030.7 |
| E2 | **No compounding frequency is mandated**; the institution chooses and must disclose it, including the **effect of closing an account before accrued interest is credited** | A | 12 CFR 1030.7(b); 1030.4(b)(1)(ii) |
| E3 | **30 calendar days' advance notice** required for a change that reduces the APY or adversely affects the consumer; **variable-rate changes are exempt** from notice | A | 12 CFR 1030.5(a) — https://www.ecfr.gov/current/title-12/chapter-X/part-1030/subpart-A/section-1030.5 |
| E4 | Periodic statements must show **APY earned**, **amount of interest earned**, and **fees itemised by type and amount**, plus period length | A | 12 CFR 1030.6 |
| E5 | Cheque availability: **2nd business day** (local), **5th business day** (non-local, non-proprietary ATM); exceptions for **new accounts**, **large deposits above $6,725/day**, redeposited cheques, and reasonable doubt of collectibility | A | 12 CFR 229.12, 229.13 — https://www.ecfr.gov/current/title-12/chapter-II/subchapter-A/part-229 |
| E6 | Error resolution: consumer must notify within **60 days** of the statement; institution investigates within **10 business days**, or **45 days** if it provisionally credits within 10 business days; corrects within **1 business day** of the finding | A | 12 CFR 1005.11 — https://www.ecfr.gov/current/title-12/chapter-X/part-1005/subpart-A/section-1005.11 |
| E7 | Overdraft fees on ATM/one-time debit require an **affirmative opt-in**, separate notice, and a right to revoke | A | 12 CFR 1005.17 |
| E8 | Interest/exchange-rate changes may be applied **immediately without notice only if** agreed in the framework contract **and** based on an agreed **reference rate**; otherwise **2 months'** notice and a free right to exit. Favourable changes may be applied without notice | A | PSD2 Art. 54 — https://www.legislation.gov.uk/eudr/2015/2366/article/54 |
| E9 | Before initiation, the payer must be told the **actual or reference exchange rate** to be applied, and all charges with a breakdown | A | PSD2 Art. 45 |
| E10 | Notification limit for unauthorised/incorrectly executed transactions: **13 months** from debit date (unless information was never provided) | A | PSD2 Art. 71 |
| E11 | Currency conversion charges must be expressed as a **percentage mark-up over the latest ECB reference rates**; for two non-euro currencies "a mark-up might have to be based on **a rate derived from two ECB rates**" | A | Reg. (EU) 2019/518 recital 7 — https://www.legislation.gov.uk/eur/2019/518 |
| E12 | ECB reference rates are **EUR-based**, published around **16:00 CET** each working day from a ~14:10 CET concertation, and "**using the rates for transaction purposes is strongly discouraged**" | B | https://www.ecb.europa.eu/stats/policy_and_exchange_rates/euro_reference_exchange_rates/html/index.en.html |
| E13 | Beneficial ownership: **25% + 1 share or >25% ownership interest** is an indication of direct/indirect ownership; lower thresholds may be set nationally | A | Directive 2015/849 Art. 3(6)(a) — https://www.legislation.gov.uk/eudr/2015/849/article/3 |
| E14 | Deposit protection: **€100,000** per depositor aggregate, with limited temporary higher coverage | A | Directive 2014/49/EU Art. 6 |
| E15 | UK deposit protection is **£120,000 from December 2025** (previously £85,000) | B | https://www.fscs.org.uk/ |
| E16 | US deposit protection: **at least $250,000** per depositor per insured bank | B | https://www.fdic.gov/resources/deposit-insurance/ |
| E17 | UK "dormant" = account open for **15 years** with **no transactions** by or on the instructions of the holder | A | Dormant Bank and Building Society Accounts Act 2008, s.10 |
| E18 | SEPA instant payments must settle in **under 10 seconds**; TIPS settled 99% in **under 5 seconds** in 2024 | B | TARGET Instant Payment Settlement (Eurosystem) |
| E19 | Settlement cycle: US moved to **T+1 on 28 May 2024**; UK plans **T+1 from 11 October 2027** (currently T+2) | B | Market settlement-cycle references |
| E20 | UK APP-fraud reimbursement: from **7 October 2024**, reimbursement within **5 business days**, outcome within **35 business days**, **£85,000 cap**, optional **£100 excess**, claim within **13 months** | B | https://www.psr.org.uk/information-for-consumers/app-fraud-reimbursement-protections/ |
| E21 | A multi-currency account **contains one or more balances**, and **each balance can be issued local account details** (e.g. GBP sort code + account number, EUR IBAN + BIC) | C | https://docs.wise.com/guides/product/accounts |
| E22 | A "multi-currency IBAN" is **a single IBAN that can accept funds in many currencies** | C | https://help.revolut.com/business/help/receiving-payments/transfers-info/international-iban/ |
| E23 | IBAN = **country code + 2 check digits + country-specific BBAN** (up to 34 chars). **There is no currency element in an IBAN** | A/C | ISO 13616 structure, per national BBAN registries |
| E24 | Consumer liability for **unauthorised** transfers is capped at **$50** (notified within 2 business days) or **$500** (late notice) — a liability cap for fraud, not a rule for returned deposits | A | 12 CFR 1005.6 — https://www.ecfr.gov/current/title-12/chapter-X/part-1005/subpart-A/section-1005.6 |
| E25 | Investment firms must disclose **all costs and charges**, including the cost of the financial instrument itself and any third-party payments | A | MiFID II Art. 24(4)(c) — https://www.legislation.gov.uk/eudr/2014/65/article/24 |
| E26 | A payment order becomes **irrevocable once received by the payer's PSP**; consent may be withdrawn **until the moment of irrevocability**; direct debits and future-dated orders carry defined carve-outs | A | PSD2 Art. 64(3), Art. 80 — https://www.legislation.gov.uk/eudr/2015/2366/article/80 |

**Facts refreshed by this research (and now wrong in the prior document if not updated):**

- UK deposit protection is **£120,000** from December 2025, not £85,000 (§9 SC-11 of `problem-analysis.md` should be re-based).
- UK dormancy is **15 years with no transactions** — a single, testable criterion.
- The UK APP-reimbursement regime (**£85,000 cap, 5 business days, 13-month window**) creates a *reimbursement obligation* on push-payment fraud that no requirement in the prior document reflects. This is a scope gap, not a formatting issue.
- US cheque availability maxima are **2 / 5 business days**, large-deposit exception **$6,725**, and **new accounts** get extended holds — these are the concrete numbers behind FR-302/FR-304.
- The **13-month** notification limit (PSD2) and **60-day** error window (Reg E) are the two bounds any dispute requirement must sit inside.

---

## 3. The Seven Structural Questions

These change the shape of everything else. Answer them first.

### Q-08 — One identifier with per-currency balances, or one identifier per currency?

**Why it blocks:** FR-201/202/203/210, payment addressing, statements, limits, fees, deposit protection reporting, dormancy. Everything downstream inherits this choice.

**What the research shows.** Three market models coexist, and none is "wrong":

- **Model A — account contains balances; balances are addressable.** Wise documents that one account contains one or more balances and *each balance can be issued local account details* [E21]. Revolut's "multi-currency IBAN" is a *single* IBAN that accepts funds in many currencies [E22].
- **Model B — one identifier per currency position**, grouped commercially (the traditional private-banking multi-currency account; each currency has its own account number).
- **Model C — single identifier, single currency, conversion on receipt** (rejected by the stated requirement).

Decisive technical fact: **an IBAN carries no currency** [E23]. Currency is conveyed by the scheme, by the creditor account's own currency, or by an explicit field in the message. So "one identifier" does not by itself tell a sender which balance they are crediting — the receiving side must disambiguate.

| Option | Shape | Fits when | Cost / risk |
|---|---|---|---|
| **A1** | One account ID; N currency balances; **per-currency receiving details** (each with its own IBAN/local number) | You want one customer-facing account with "like-local" receiving in several countries | N identifiers to issue, screen, and reconcile; "which balance did this credit hit" must be rule-based |
| **A2** | One account ID; N balances; **one receiving identifier only**; incoming currency determined by message currency, converted if not held | Simplest addressing | Sender cannot force a currency; conversion surprises; FR-207 becomes load-bearing on *inbound* too |
| **B1** | One identifier **per currency**, linked by a grouping ID | Statements/limits are naturally per currency; corporate treasurers expect it | Customers juggling 5 numbers; "the account" becomes ambiguous in conversation |
| **B2** | Primary identifier + **secondary per-currency identifiers** used only for receiving | Hybrid: relationship managed on the primary, addressing works per currency | Must define precedence when a payment quotes the primary but a non-primary currency |

**What decides it:** how counterparties will actually address payments (scheme reality), whether a customer must *choose* a currency when giving details, and whether product pricing is per account or per currency balance.

**Least-regret default:** **B2** — a primary account identifier for relationship and statements, plus per-currency receiving details where a scheme requires one. It is the only option that survives a later move to either A1 or B1 without re-issuing identity. Note this is a *default*, not a decision: A2 is defensible if launch rails are single-currency.

**Couples with:** Q-10 (which currencies need addressing), Q-25 (statement per currency), Q-29 (protection per currency).

---

### Q-19 — What balance basis does daily accrual use, and which day count?

**Why it blocks:** FR-601/602, SC-01, interest expense. This is the single largest source of customer disputes in deposit products.

**What the research shows.** The permitted set is narrower than most product teams assume:

- Interest must be calculated on the **full amount of principal for each day** — either **daily balance** or **average daily balance** [E1].
- Daily rate must be **at least 1/365**, and **1/366 may be used in a leap year** [E1]. (In practice this is Act/365 or Act/366 — not 30/360.)
- The **same method** must be used to determine any minimum balance to earn interest [E1].
- Accrual must **start no later than the EFAA business day** and continue **until the day funds are withdrawn** [E1].
- The chosen method must be **disclosed** and the customer must be able to reproduce it [E1, E3].

| Option | Basis | Day count | Effect |
|---|---|---|---|
| **19-A** | Closing **booked** balance | Act/365 (Act/366 in leap) | Simple, reproducible, standard retail practice. Ignores intraday and uncleared funds |
| **19-B** | **Minimum daily** balance | Act/365 | Lowest interest cost; punishes any same-day in/out; customer-hostile if undisclosed |
| **19-C** | **Average daily** balance over the period | Periodic rate from 1/365 | Matches US "average daily balance method" [E1]; smooths volatility; harder for a customer to verify day-by-day |
| **19-D** | **Collected** balance (excludes uncleared) | Act/365 | Correct economically; requires clearing-aware balance, so it couples to FR-302 |
| **19-E** | **Available** balance (excludes holds) | Act/365 | Never pays on money the customer cannot use; penalises held funds the customer was told were credited |

**What decides it:** whether the product promise is "interest on what you have" (A) or "interest on what is really yours" (D/E), and whether the customer must be able to check it daily (A) or only per period (C).

**Least-regret default:** **19-A with Act/365** (Act/366 in leap years). It is the only option that is simultaneously defensible under [E1], computable from a printed statement, and free of a dependency on clearing state. **19-D is the more economically honest default if the bank wants to avoid paying on reversable credits** — but it must be disclosed as such.

**Warning:** 19-A and 19-D differ most on exactly the days that matter (large cheque deposits, FX conversions landing mid-day, returned payments). The gap is measurable and should be quantified before choosing.

**Couples with:** Q-21 (does accrual compound), Q-23 (rounding), Q-26 (restatement).

---

### Q-21 — Does capitalised interest become accrual-bearing principal?

**Why it blocks:** FR-608, BR-09, APY disclosure, tax withholding timing.

**What the research shows.** Reg DD mandates no compounding frequency at all [E2] — the choice is the institution's, but **the frequency, the crediting event, and the effect of closing the account must be disclosed** [E2], and the APY must be computed on the actual compounding [E2/E4]. So: free choice, mandatory transparency.

| Option | Mechanics | Customer effect | Where it fits |
|---|---|---|---|
| **21-A** | Accrue daily; **post to a separate accrued-interest position**; pay out without ever adding to principal | No compounding; simplest to explain; lowest cost | "Simple interest" savings |
| **21-B** | Accrue daily; **capitalise monthly into principal**; accrual continues on the *new* principal from the capitalisation date | Compounding monthly — the retail norm | Standard savings |
| **21-C** | Accrue daily; capitalise monthly; but **accrual computed on end-of-day principal excluding the month's accrual** until capitalisation | Compounding only at capitalisation, not daily | Matches a literal reading of "interest on balance" |
| **21-D** | Accrue and compound **daily** (APY-equivalent), capitalise monthly | Highest cost; hardest to reproduce exactly | Premium/notice products |

**What decides it:** the advertised APY. 21-A/B/C produce materially different APYs for the same nominal rate, and the APY is the number the customer compares.

**Least-regret default:** **21-B**, because it is (a) what customers expect from "interest paid monthly", (b) what APY illustrations typically assume, and (c) still exactly reproducible **if** the capitalisation date is disclosed and accrual restarts from the new principal.

**Couples with:** Q-19 (restating accrual when principal changes), Q-23 (rounding at capitalisation), Q-22 (restating a capitalisation).

---

### Q-13 — Which rails and currencies at launch?

**Why it blocks:** FR-401/403/407, the entire status model (Q-15), cut-offs, fees, reconciliation, treasury funding.

**What the research shows.** The rails differ on the one dimension that matters — **finality**, and therefore what "completed" may honestly mean:

| Rail family | Speed | Finality / reversal reality |
|---|---|---|
| SEPA instant (SCT Inst / TIPS) | settled **<10s**, 99% <5s [E18] | Irrevocable once settled; recovery is by request |
| Domestic instant (UK FPS-type) | seconds | Irrevocable once sent; recovery by recipient consent |
| ACH-type batch | next-day cycles | Return windows measured in **days** (consumer unauthorised returns are much longer than business returns) |
| SWIFT/correspondent | hours–days | Irrevocable at settlement; recalls are requests; **no** guarantee |
| Internal book transfer | instantaneous | Fully reversible until the counterparty uses the funds |

The **customer-facing obligation** is not the rail's finality, it is the *reimbursement* regime attached to it. In the UK, push-payment fraud now carries a hard obligation: reimburse within **5 business days**, decide within **35**, up to **£85,000**, claim window **13 months**, optional **£100 excess** [E20]. In the EU, the notification limit for unauthorised or incorrectly executed payments is **13 months** [E10]. In the US, error resolution runs off **60 days from statement** with **10/45 business-day** investigation clocks and provisional credit [E6].

| Option | Launch set | Status model complexity | Note |
|---|---|---|---|
| **13-A** | One domestic instant rail + internal transfers | Low | Cheapest to launch; "completed" is honest |
| **13-B** | Domestic + one regional scheme (e.g. SEPA EUR) | Medium | Adds per-currency cut-offs and a second finality model |
| **13-C** | Domestic + regional + SWIFT/correspondent | High | Adds non-finality, recalls, MT/ISO message variants, nostro funding per currency |
| **13-D** | Instant-only across supported currencies | Medium | Requires 24/7 ops and screening that meets instant deadlines |

**What decides it:** the customer segment. A retail multi-currency proposition can be honest with A/B; a corporate proposition cannot avoid C.

**Least-regret default:** **13-B** — one instant domestic rail plus one regional scheme, with internal transfers fully modelled. It exercises every hard part (multi-currency, cut-offs, two finality models, FX) without importing correspondent-banking reconciliation.

**Couples with:** Q-10, Q-15, Q-17, Q-30.

---

### Q-16 — How is "same beneficial owner" established?

**Why it blocks:** FR-502, BR-14, fees, limits, AML monitoring, liability.

**What the research shows.** Two distinct things are being conflated, and the distinction matters:

1. **Regulatory beneficial ownership (UBO)** — a defined legal concept with a threshold: **25% + 1 share or >25% ownership interest**, with national freedom to set lower thresholds, and a fallback to senior managing official where no natural person is identifiable [E13].
2. **Commercial "same owner" classification** for fee/limit purposes — **not a regulated term anywhere in the sources reviewed**. The institution may define it, but any definition must be evidenced and defensible, because it is the boundary between "free and instant" and "priced and controlled".

| Option | Evidence used | Strength | Weakness |
|---|---|---|---|
| **16-A** | Customer **self-declaration** at account opening | Cheap, fast, customer-friendly | Wrong or stale; trivially gamed to obtain free transfers |
| **16-B** | **KYC ownership graph** (UBO register + corporate structure) with periodic refresh | Defensible; aligns with [E13] | Costly to maintain; fails on trusts, nominees, foreign structures |
| **16-C** | **Third-party registry verification** (PSC/UBO register lookup) | Independent, timestamped | Registry coverage and latency vary; still needs interpretation |
| **16-D** | **Per-transfer attestation** | Always current | Friction on every transfer; encourages mis-declaration |
| **16-E** | **Account-linkage rule**: same customer record ⇒ same owner | Zero effort | Wrong for joint accounts, corporate groups, POA, trusts — the exact cases that matter |

**What decides it:** the value at stake in the classification. If own-account transfers are free and unlimited (Q-17), the classification is the control that prevents abuse and must be strong (16-B/C). If own-account transfers are merely *cheaper and faster*, weak evidence is tolerable.

**Least-regret default:** **16-B with 16-C verification at onboarding**, refreshed annually, with a **conservative fallback**: where ownership cannot be evidenced, classify as third-party (fail closed).

**Couples with:** Q-17 (what the classification buys), Q-04 (who can change it).

---

### Q-03 — Are negative balances permitted?

**Why it blocks:** FR-211, BR-17/19, collections, credit licensing, interest on debit balances.

**What the research shows.** A negative balance is **not avoidable** — it is the mechanical outcome of a returned payment or reversed provisional credit [E5, E6]. The only choice is whether it is *designed* or *accidental*. Regulators treat the customer-protection side explicitly: overdraft fees on ATM/one-time debit require **affirmative opt-in**, segregated notice, and a revocable consent [E7]. Deposit protection is unaffected by the sign of a balance, but a *credit* balance is protected while a *debit* balance is an unsecured claim by the bank.

| Option | Mechanics | Licensing / disclosure | Cost to customer |
|---|---|---|---|
| **3-A** | **Hard floor at zero** per currency; insufficient funds ⇒ reject/return | Simplest; may still be breached by a later reversal | Returned-item fee + failed payment |
| **3-B** | **Transient technical negative** (created only by reversal), auto-recovered from next credit, **grace period, no fee**, disclosed | No credit product | Customer owes the amount; bank carries recovery risk |
| **3-C** | **Unarranged overdraft**: allowed up to a limit, fee + interest, disclosed | May be regulated credit depending on jurisdiction | Highest |
| **3-D** | **Arranged overdraft product** with agreed limit and pricing | Full credit regime | Predictable |

**What decides it:** whether the bank wants to hold a credit claim against customers at all, and whether it can recover it economically. 3-B is unavoidable in some form once FR-303 exists — the real question is whether 3-B is *disclosed as a debt* or silently tolerated.

**Least-regret default:** **3-A as the product rule, with 3-B as the only exception**, explicitly disclosed in the terms ("if a payment is returned after you have used the funds, your balance will become negative and you will owe us that amount"). This avoids a credit licence while making the unavoidable case honest.

**Couples with:** Q-11 (who bears the loss), Q-27 (limits), Q-14 (return fees).

---

### Q-09 — What is the FX rate and spread policy?

**Why it blocks:** FR-205/206/207, BR-20, conduct risk, revenue.

**What the research shows.**

- The payer must be told, **before initiation**, the **actual or reference rate** and a **breakdown of charges** [E9].
- Where charges are expressed for comparison, the benchmark is the **ECB reference rate**, and charges must be shown as a **percentage mark-up** over it [E11].
- The ECB's own rates are published ~**16:00 CET**, are **EUR-based**, and the ECB **explicitly discourages** their use for transactions [E12]. So "use the ECB rate" is a *disclosure* choice, not a *pricing* choice.
- Rate changes may be applied without notice only where the contract allows it **and** the rate is tied to an **agreed reference rate**; otherwise notice rules apply [E8].

| Option | Rate | Spread | Disclosure | Honest when |
|---|---|---|---|---|
| **9-A** | Bank-set single rate per pair, set daily | Embedded, undisclosed | "Rate of the day" | Never, for retail — fails [E9] |
| **9-B** | Reference (ECB/central bank) + **fixed disclosed spread** | Explicit % | Full: reference, timestamp, spread, final rate | Benchmarkable, easy to explain |
| **9-C** | Interbank/market + **variable spread** at execution, quote locked for N seconds | Explicit but moving | Full, with quote validity | Volatile pairs; needs a validity rule |
| **9-D** | Third-party rate provider + markup | Explicit | Full | Multi-currency at scale; adds vendor dependency |

**Decisive sub-question (not answered by research):** what happens when the quote expires — re-quote with consent, execute at new rate, or fail. All three are lawful; only one can be the published policy (FR-207).

**Least-regret default:** **9-B** — reference rate + fixed disclosed spread, quote valid for a short window (60–300s), expiry ⇒ explicit re-quote with consent. It satisfies [E9] and [E11] and is reproducible by the customer.

**Couples with:** Q-10 (triangulation), Q-27 (limits converted at which rate), Q-08 (inbound conversion).

---

## 4. Ownership, Structure, and Authority

### Q-01 — What is the driver, and is there an incumbent to migrate from?

**Why it blocks:** it decides whether history, cut-over, and parallel-run exist as requirements at all. It is the cheapest question to answer and the most expensive to assume wrongly.

**It is two questions, not one:**
- **Q-01a — organisational context:** what is being built and why.
- **Q-01b — migration scope:** what has to be carried across, and from where.

They are independent. A new bank (1-A) can still inherit a loan book or a migrated customer base; a replacement (1-B) can be a technical swap with no data movement. Answering only one leaves the requirement set unstable.

#### Q-01a — context

| Option | What it implies | Which requirements dominate |
|---|---|---|
| **1-A** New bank / new licence | No legacy; history starts at go-live | Completeness of the domain; regulatory obligations at day one |
| **1-B** Replacement of an incumbent core | Parity, migration, cut-over accuracy, parallel run | FR-706 becomes the acceptance test; every calculation needs a legacy comparison |
| **1-C** New product line on an existing core | Customer, ledger, and payment integration; multi-currency may already exist elsewhere | Boundary definition: what is this system the owner of, and what does it merely call |
| **1-D** BaaS / white-label | Tenant separation, per-tenant product config, contractual SLAs | NFR-14; per-tenant effective-dating (FR-1002); per-tenant limits |
| **1-E** Post-merger consolidation | Two product models to reconcile; conflicting conventions | Day-count, fee, and dormancy reconciliation before anything else |

#### Q-01b — migration scope

| Option | Carried across | What it costs |
|---|---|---|
| **M0 — Nothing** | New accounts only; legacy stays open elsewhere | Two systems to run; customers hold accounts in both |
| **M1 — Opening position only** | Balances per currency + accrued interest to date; **no transaction history** | Cheapest. Statements start blank; disputes about pre-go-live activity have no evidence |
| **M2 — Position + history** | M1 + transaction history to a stated depth | History must be normalised into the new model's currency and value-date semantics |
| **M3 — Position + history + reproducible accruals** | M2 + enough rule data to **recompute** pre-go-live interest | The only option that satisfies FR-602 for periods before go-live |
| **M4 — Full continuity** | M3 + open holds, pending payments, scheduled/recurring instructions, beneficiaries, statements as issued | The only option where the customer sees no seam at all |

#### Three hazards specific to this system

1. **The accrual discontinuity.** If the legacy system used a different balance basis or day count from the one chosen in Q-19/Q-21, the interest already accrued under the old convention cannot be recomputed under the new one. The migration must carry **accrued-to-date as an opening figure** (not recompute it), and the seam must be disclosed — otherwise the first post-migration statement is unexplainable and FR-602 fails retrospectively.
2. **A balance is not a number.** The opening position is N currency balances per account, each with its own accrued interest, holds, and value-dating. A migration designed around "the balance" will silently drop the non-primary currencies.
3. **Open items are invisible until they break.** Holds, in-flight payments, and scheduled instructions have no balance to move. If they are not migrated, customers discover it when a standing order does not run or a hold disappears.

**What decides it:** whether FR-706 must cover **pre-go-live** dates. Under M3/M4 it must; under M0/M1 it must not, and FR-706 should say so explicitly rather than leaving the boundary ambiguous.

**Least-regret default:** assume **1-A or 1-B** and **M2 as the minimum**, with the model able to accept M3/M4 without redesign. The specific cheapest-now/expensive-later item is **FR-706 written to cover imported dates** — it costs nothing if migration never happens, and it is a rewrite if it does.

### Q-02 — Is the out-of-scope list right?

**Why it blocks:** it decides how many regulatory regimes, dispute types, and evidence standards the system must carry. Each increment is a new *kind* of obligation, not a new screen.

#### What each increment actually adds

| Capability | 2-A | 2-B | 2-C | 2-D | Regime it imports |
|---|---|---|---|---|---|
| Accounts, ownership, mandates | ✓ | ✓ | ✓ | ✓ | Deposit-taking |
| Daily interest accrual, statements | ✓ | ✓ | ✓ | ✓ | Deposit disclosure (E1–E4) |
| Inbound value, holds, clearing | ✓ | ✓ | ✓ | ✓ | Funds availability (E5) |
| Internal transfers (own + third party) | ✓ | ✓ | ✓ | ✓ | — |
| **Outbound payments to external beneficiaries** | — | ✓ | ✓ | ✓ | Payment services + scheme rules (E8–E10) |
| **Beneficiaries, schedules, bulk** | — | ✓ | ✓ | ✓ | Fraud/APP reimbursement (E20) |
| **Investment positions, valuation, income, cost basis** | — | — | ✓ | ✓ | MiFID II, CSDR, client assets (E19, E25) |
| **Cards** | — | — | — | ✓ | Scheme certification, chargebacks, 3DS |
| **Credit / overdraft** | — | — | — | ✓ | Consumer credit, affordability, arrears |

#### The consequence people miss: scope choice deletes obligations

- **Under 2-A there is no Q-36.** APP-fraud reimbursement exists because money can be pushed to a third party. With deposits and internal transfers only, the obligation has no object — and a whole dispute model, its 5-day clock, and its £85,000 cap disappear from the requirement set.
- **Under 2-C, deposit protection stops covering part of the account.** Investments sit outside DGS/FSCS/FDIC coverage, so a multi-currency account that also holds positions must tell the customer **which part of the balance is protected** — a disclosure obligation that does not exist under 2-A/2-B.
- **Under 2-D, a third dispute model arrives.** Cards bring chargebacks, whose timelines and evidence differ from both Reg E and PSD2 — a third clock alongside Q-30's already-multiple deadlines.

#### Options

| Option | Scope | Cost of the increment |
|---|---|---|
| **2-A** Deposits only | Accounts, deposits, internal transfers, interest | Cheapest; but no customer can be paid, and "core banking" without payouts is a narrow product |
| **2-B** + payments (no cards) | Adds outbound rails, beneficiaries, schedules, bulk | The realistic core-banking floor; imports the APP/authorised-push dispute regime |
| **2-C** + investments | Adds valuation, settlement, income, cost basis | A **second product on a shared customer record**, not an account type |
| **2-D** + cards + credit | Full universal bank | Cards alone import a scheme, a certification, and a chargeback model |

**What decides it:** the customer segment (can a customer be paid?), the partner's capability (DR-06 — a partner that cannot originate payouts caps you at 2-A regardless of ambition), and tenant demand under 1-D (a BaaS tenant may want 2-B while another wants 2-C).

**Least-regret default:** **2-B**, with investment quarantined behind an explicit boundary. 2-A is defensible only if the first tenants are deposit-only; 2-C is defensible only if a named tenant has committed to it.

### Q-04 — If authority is revoked after initiation, does the in-flight instruction execute?

**Why it blocks:** FR-105, BR-13, and the liability split when a revoked party's instruction still moves money.

**What the research shows.** In the EU this is not a free choice. A payment order is **irrevocable once received by the payer's PSP** (Art. 80(1)), and consent may be withdrawn only **up to the moment of irrevocability** (Art. 64(3)) [E26]. Two carve-outs exist: direct debits are revocable until the end of the business day preceding the debit (Art. 80(3)), and a future-dated order executed later than the agreed date may be revoked (Art. 80(4)).

That means the four options are not four policies — they are **one rule evaluated at two different dates**:

- the date the **payment order** becomes irrevocable (receipt by the PSP, or the agreed execution date for future-dated items); and
- the date the **mandate** is revoked (a separate event — revoking a person's authority is not the same as revoking a payment order).

Confusing those two is the defect these options exist to prevent.

| Option | Rule | Consequence | Legal fit |
|---|---|---|---|
| **4-A** Revocation is **immediate and absolute** — blocks anything not yet released | Safest for the customer | Conflicts with [E26] for orders already received | ✗ default |
| **4-B** Authority **snapshotted at authorisation** — in-flight items complete | Predictable operations | A revoked party's item still moves money | ✓ matches Art. 80(1) |
| **4-C** Revocation blocks **future-dated/scheduled** but not released items | Middle ground | Needs a precise definition of "released" | ✓ matches Art. 80(3)/(4) |
| **4-D** Revocation requires **explicit recall** of each in-flight item | Most controlled | Highest operational burden | Partial |

**What decides it:** which of the two dates the revoked event occurs before. If the mandate is revoked **before** the order is received → block (4-A). **After** → the order stands (4-B). Future-dated/scheduled → revocable until the preceding business day (4-C).

**Least-regret default:** **4-B and 4-C as one rule with two dates**, both disclosed, plus an explicit statement that revoking a **mandate** does not retroactively cancel an order already accepted — which is what the customer will assume unless told otherwise.

### Q-05 — Can an account change type or variant mid-life?

| Option | Mechanics | Risk |
|---|---|---|
| **5-A** In-place conversion, effective-dated, **same identifier and history** | Best customer experience; matches how switching is expected to work | Accrual continuity, fee proration, statement continuity must all be defined |
| **5-B** New account; balances, scheduled items, and beneficiaries **migrated**; old account closed | Clean product boundary | Customer must re-point payers; history splits |
| **5-C** Not permitted — close and reopen | Simplest | Hostile; guaranteed complaint source |
| **5-D** Variant change only (not type), in place | Cheap middle | Doesn't solve current→savings |

**Legal hook:** a change that reduces the APY or adversely affects the customer triggers **30 days' notice** [E3] and, in the EU, **2 months** unless reference-rate-linked [E8]. So 5-A is possible but must be notice-aware.

**Least-regret default:** **5-A**, with a hard rule that **accrued interest is settled and posted before conversion takes effect** — otherwise FR-603 and FR-608 collide.

### Q-06 — Joint accounts: survivorship, shares, and death

| Option | Rule on death | Fits |
|---|---|---|
| **6-A** **Joint tenancy with survivorship** — balance passes to survivor, account continues | Common law jurisdictions; simplest operations | UK/US retail norm |
| **6-B** **Tenancy in common** — defined shares; deceased's share falls to the estate | Civil-law and some US states | Needs share percentages per currency |
| **6-C** **Freeze on death** until probate/estate release | Safest against misappropriation | Blocks a grieving survivor; complaint risk |
| **6-D** **Jurisdiction-configured** — the rule is a product parameter | Multi-country | Requires legal sign-off per market |

**Hidden complexity:** with N currencies, survivorship must be applied **per currency position**, and accrued-but-unpaid interest must be attributed before the transfer. A joint account with a negative balance in one currency and a positive in another has no clean single answer.

**Least-regret default:** **6-D**, with 6-A as the launch-market default. The parameter must exist even if only one value is configured.

### Q-07 — Is an investment account one account or two?

| Option | Structure | Consequence |
|---|---|---|
| **7-A** Single account = **cash + positions**, one statement | Simplest customer view | Valuation and cash availability interleave; harder to audit |
| **7-B** **Cash account + securities account** linked | Clean separation (matches custody reality) | Two identifiers; customer must understand the link |
| **7-C** **Nominee/pooled** holdings with client-asset segregation at the provider | Scale | Beneficial ownership per holding; corporate actions per holder |
| **7-D** **Fund/wrapper** model — customer holds units | Simplest valuation (NAV) | No individual securities; limits product appeal |

**Research anchor:** settlement is **T+1 (US, since May 2024) / T+2 (UK until Oct 2027)** [E19], so "cash available" and "trade executed" are different dates by construction. 7-A can hide this; 7-B makes it explicit.

**Least-regret default:** **7-B**, because FR-621 ("separate cash from invested value") is already a requirement — and 7-A only satisfies it if the statement does the separating anyway.

---

## 5. Money In, Money Out, Money Sideways

### Q-10 — Which currency pairs are supported, and is triangulation disclosed?

| Option | Pairs | Consequence |
|---|---|---|
| **10-A** All pairs direct | Every combination | Requires a rate for every pair; thin pairs get bad rates |
| **10-B** All via a **base currency** (e.g. EUR/USD), cross rate derived | Any pair, derived | [E11] explicitly contemplates deriving a rate from two ECB rates; must disclose that the cross rate is derived |
| **10-C** Only liquid pairs; reject others | Narrow | Honest; fails customers with exotic needs |
| **10-D** Configurable whitelist per product | Governed | Needs an owner and a review cadence |

**Least-regret default:** **10-B**, with the derivation **disclosed** and the base currency a **parameter**, not a constant. This is also the only option consistent with using ECB reference rates [E12], which are EUR-based.

### Q-11 — Who bears the loss when a reversal outruns the funds?

| Option | Bearer | Consequence |
|---|---|---|
| **11-A** **Customer** — negative balance becomes a recoverable debt | Bank protected | Collections burden; conduct risk if not disclosed |
| **11-B** **Bank absorbs up to a threshold** | Customer-friendly | Predictable cost; must be priced into fees |
| **11-C** **Insurance/guarantee** | Third party | Cost; claim process |
| **11-D** **Prevent** — holds sized to the reversal window | No loss | Ties availability to clearing (FR-302) and annoys customers |

**What decides it:** the reversal windows of the chosen rails (Q-13). ACH-type returns can arrive **weeks** after credit; instant rails return in seconds and are irreversible, so the risk profile is completely different.

**Important distinction from the research:** the liability caps in consumer law (e.g. **$50 / $500** for unauthorised transfers [E24]) govern **fraud**, not **returned deposits**. No regime reviewed here shifts the loss from a returned cheque or recalled credit onto the bank. So 11-B (bank absorbs) is a *commercial* choice with no regulatory pull towards it — whereas 3-B (transient negative, disclosed as a debt) is the minimum the law already assumes.

**Least-regret default:** **11-A with a disclosed grace period and no fee** (i.e. 3-B), because 11-D and 11-C both add cost before the actual loss rate is known.

### Q-12 — What is the maximum hold, and who may override it?

**What the research shows.** US law sets concrete maxima that are a useful *benchmark* even outside the US: **2 business days** for local cheques, **5** for non-local, with exception holds for **new accounts**, **large deposits (>$6,725/day)**, redeposits, and reasonable doubt [E5].

| Option | Rule | Consequence |
|---|---|---|
| **12-A** **Statutory maxima per channel**, no discretion | Predictable; few complaints | Leaves fraud exposure on the table |
| **12-B** **Risk-based holds within a disclosed maximum** | Balances both | Requires per-channel maxima and override authority |
| **12-C** **Holds only on instruments** (cheques), never on electronic credits | Fast | Exposes the bank to ACH-type returns (Q-11) |
| **12-D** **No holds** except confirmed fraud | Best experience | Highest loss rate |

**Least-regret default:** **12-B**, with the maximum per channel/currency published in the terms and override restricted to a named role (couples to Q-04).

### Q-14 — Who pays return/recall fees, and in which currency?

| Option | Bearer | Currency |
|---|---|---|
| **14-A** Customer pays, **in the payment currency**, converting if not held | Cost-reflective | Requires a conversion rule (FR-209) |
| **14-B** Customer pays, **in the account's primary currency** | Simple | Bank absorbs the FX mismatch |
| **14-C** Bank absorbs | Goodwill | Unpriced cost |
| **14-D** Fee only where the customer caused the return | Fair | Requires a cause taxonomy — expensive to operate |

**Least-regret default:** **14-D**, because "who caused it" is information the bank already holds (reason code), and charging innocent customers for a beneficiary bank's return is the classic complaint generator.

### Q-15 — What payment status vocabulary does the customer see?

**Why it blocks:** it decides what a customer is told in the two moments that generate complaints — a payment that has not arrived, and one that came back.

**Reframed by DR-17/DR-18:** the target is the **scheme's** status, reached through a vendor, funded by a partner bank. Three refusal origins now exist — ours, the funding partner's, the scheme's — and a vendor outage creates a genuine *unknown*.

#### Two decisions, not one

1. **Granularity** — how many customer-visible states.
2. **Axis** — one state machine, or two independent facts (*did the money leave us* · *has it reached them*)?

The second matters more. "Completed" almost always means "we debited and sent it", which is not "it arrived" — and that conflation is the root of most payment complaints.

| Option | Model | Customer sees | Breaks when |
|---|---|---|---|
| **15-A** | Scheme-native codes passed through | `ACSC`, `PDNG`, `RJCT` | Always — unintelligible, unactionable |
| **15-B** | 3-state (sent / processing / done) | Simple | Cannot express "settled, then returned" or a vendor outage |
| **15-C** | Normalised **6–8 state single axis** | One plain-language state | Forces payer-side and scheme-side facts into one label; "completed" still lies |
| **15-D** | **Two axes** — funds position × scheme position, shown as one sentence | "Sent — not yet confirmed by the receiving bank" | More states to govern; display must collapse them |
| **15-E** | Scheme codes internally + normalised externally, **unmapped codes raise an alarm** | Plain language, nothing lost | Governance: every code needs a declared mapping |

#### Candidate state list (for 15-C / 15-D)

| Customer state | Means | Balance effect | Clock | Action offered |
|---|---|---|---|---|
| **Not sent — our check** | Validation, limits, or our screening | No debit | Immediate | Fix and retry |
| **Not sent — partner bank** | Our funding partner blocked it | No debit | Immediate | Contact us |
| **Sent — status unknown** | Vendor failure; we do not know if it left | Debit may have posted | Resolve within X hours | **Do not resend** |
| **Sent — awaiting confirmation** | Scheme has not responded | Debited | By [date/time] | Wait |
| **Settled** | Scheme confirmed | Debited | Final | None |
| **Returned** | Settled, then came back | Debited, then credited | Credited [date] | None — reason shown |
| **Recall requested** | We asked for it back | Debited | Response by [date] | Wait; no promise |
| **Rejected by scheme** | Scheme refused the instruction | Debited, then credited | Credited [date] | Fix and retry |

#### What decides it

- **Whether instant is promised** — sub-minute states are only honest where the scheme is instant.
- **Whether deadlines are computed from status** — Q-30/Q-36 need every non-terminal state to carry an owner and a time.
- **Whether an agent can explain it in one breath** — if not, the state is wrong, not the agent.

**Least-regret default:** **15-E's discipline with 15-D's model** — scheme codes retained internally with a declared mapping per code, two facts modelled, one sentence shown. Unmapped codes raise an alarm rather than defaulting to "processing", for the same reason FR-1112 fails a migration on an unmapped field: a plausible default is worse than a visible failure.

### Q-17 — Are own-account transfers free, instant, and unlimited?

| Option | Policy | Fraud exposure | Customer expectation |
|---|---|---|---|
| **17-A** Free, instant, unlimited | Best experience | Abuse via mule networks and currency arbitrage; impossible to unwind | Matches market |
| **17-B** Free and instant, with **velocity/amount caps** | Controlled | Limited | Mostly met |
| **17-C** Free but **not instant** (batch) | Cheap | Low | Fails the "my own money" expectation |
| **17-D** Priced like external | Revenue | Lowest | Actively hostile |

**Research relevance:** the UK reimbursement obligation [E20] attaches to **push payments to third parties**, not to own-account moves — which is the strongest external argument that own-account transfers *should* be treated differently. That argument does **not** extend to "unlimited": the exemption assumes the counterparty is genuinely the same owner, which is exactly Q-16.

**Least-regret default:** **17-B**. Free and instant is the market expectation; caps are the only thing that makes 16-A/16-E tolerable.

### Q-18 — Who is liable for an internal transfer credited to the wrong account?

| Option | Liability | Consequence |
|---|---|---|
| **18-A** Bank reverses if funds remain; **customer bears** if spent | Standard banking practice | Customer bears a typing error they may not have made |
| **18-B** **Bank guarantees recovery** up to a limit | Strong trust signal | Open-ended cost |
| **18-C** **Name/account verification at entry** prevents most cases | Prevention | Needs a verification capability; may not exist for internal accounts initially |
| **18-D** **First-use hold** on new beneficiaries | Prevention | Delays legitimate payments |

**Note the asymmetry:** if the error is the *bank's* (internal mapping), liability sits with the bank under any option. The options above govern *customer* error, which is where disputes actually arise.

**Least-regret default:** **18-A + 18-C where available**, with the reversal rule stated at the point of confirmation (FR-509).

---

## 6. Interest and Earnings Detail

### Q-20 — Fixed, floating, or discretionary rates, and what notice?

**What the research shows.** Two regimes, and they differ sharply:

- **US:** **30 calendar days'** notice for any change that reduces the APY or adversely affects the consumer; **variable-rate changes are exempt** [E3].
- **EU:** rate changes may be applied **immediately without notice** only where the contract allows it **and** the rate tracks an **agreed reference rate**; otherwise **2 months'** notice plus a free exit; **favourable** changes need no notice [E8].

| Option | Rate type | Notice obligation | Fits |
|---|---|---|---|
| **20-A** **Fixed for a term** | Locked, e.g. 12 months | Notice at maturity only | Term/notice products |
| **20-B** **Floating on a published reference** + margin | Moves with the index | Immediate application allowed if contractually agreed [E8]; notify after | Transparent, cheap to operate |
| **20-C** **Discretionary**, changed by the bank | Set by product | **30 days (US)** / **2 months (EU)** | Standard savings |
| **20-D** **Promotional with explicit expiry** | Fixed then reverts | Notice at start of promotion | Acquisition offers |

**The trap:** 20-C and 20-B look similar to a customer but carry completely different notice obligations. A product cannot be "discretionary with reference-rate language" — it is one or the other, and the contract must say which.

**Least-regret default:** **20-C with the 20-B mechanism available as a product parameter**. Discretionary pricing is the retail norm; the parameter matters because a future market may require reference-linked products, and retrofitting a reference-rate model into a discretionary product is a re-papering exercise.

### Q-22 — How far back may accrual be restated?

| Option | Window | Consequence |
|---|---|---|
| **22-A** **No restatement** — accrual locked at posting | Simple, stable statements | Punishes customers for bank-side back-dating; wrong interest persists |
| **22-B** **Current period only** | Contained | Cross-period corrections go unexplained |
| **22-C** **Any period, via an explicit adjustment entry** | Correct and auditable | Requires FR-603 machinery and customer explanation |
| **22-D** **22-C plus statement reissue** | Most transparent | Reissued statements create their own evidence problem (Q-25) |

**External anchors:** accounting treats material prior-period errors as restatements, not silent rewrites; the customer-notification window for unauthorised/incorrect payments is **13 months** [E10] and for US deposit errors **60 days** [E6]. Any window shorter than those leaves a live obligation that the system cannot satisfy.

**Least-regret default:** **22-C**, with the restatement window set to **at least the longer of (dispute window, tax reporting period)** — i.e. ≥13 months for EU-facing products.

### Q-23 — Where is rounding applied?

| Option | Rule | Reproducibility |
|---|---|---|
| **23-A** Round **each daily accrual** to the currency's minor unit | Per-day round-up/down | Easy to check daily; drifts vs. exact |
| **23-B** Retain **full precision** internally, round **only at posting** | Exact | Customer cannot reproduce daily figure exactly |
| **23-C** Round **per period** on the summed accrual | Matches statement total | Daily figures look odd |
| **23-D** **Banker's rounding** (half-to-even) at posting | Least bias at scale | Unfamiliar to customers |

**Tension to disclose, not resolve:** 23-A and 23-B produce different annual totals for the same rate. Whichever is chosen must be stated, because "reproducible interest" (SC-01) is only meaningful once the rounding point is disclosed.

**Least-regret default:** **23-B** with **23-A** used for any figure shown to a customer, and the discrepancy explained in the interest summary.

### Q-24 — What is in scope for investment accounts?

| Option | Universe | Valuation | Cost basis |
|---|---|---|---|
| **24-A** **Listed securities, execution-only** | Equities/bonds | Daily market price | FIFO/average per jurisdiction |
| **24-B** **Funds/ETFs only** | NAV per fund | Daily/weekly NAV | Simple |
| **24-C** **Advisory portfolios** | Model portfolios | Daily | Needs suitability records |
| **24-D** **Full custody** incl. corporate actions, income, tax lots | Everything | Daily + events | Complex, per-jurisdiction |

**Research anchors:** settlement differences (T+1 US / T+2 UK until 2027) [E19] mean "value" and "cash" diverge for at least one day; investments are **outside** deposit protection (unlike [E14]/[E15]/[E16]), which changes how a multi-currency customer must be told what is protected. Cost disclosure is also a hard obligation: **all costs and charges**, including the cost of the instrument and any third-party payments, must be disclosed [E25] — so "fee" is not a marketing field but a regulated statement, and it must be attributable per holding, not only per account.

**Least-regret default:** **24-B**. It delivers "investment account" with a valuation model that is defensible and a cost basis that is tractable, while 24-A already requires corporate-action handling in the first release.

---

## 7. Truth, Evidence, and Controls

### Q-25 — Are statements immutable or reissued?

| Option | Rule | Consequence |
|---|---|---|
| **25-A** **Immutable statement artefacts**; corrections appear as **new entries** in a later statement | Auditable; matches "what the customer was shown" | Customer sees a corrected balance with an unfamiliar entry |
| **25-B** **Reissue/replace** the statement | Clean final document | Two versions of the same period exist; disputes over which was "the" statement |
| **25-C** **Immutable + separate erratum** document | Both | Two documents to explain |
| **25-D** **Current view only** (no fixed statements) | Simplest | Fails FR-903/904 and most consumer-protection regimes |

**Research anchors:** statements must contain specific, comparable content — APY earned, interest amount, itemised fees [E4] — and must be able to support a **60-day** [E6] / **13-month** [E10] challenge window. 25-B makes the evidence for those windows ambiguous.

**Least-regret default:** **25-A**, with the correction surfaced as a **named adjustment line** (which also serves FR-603).

### Q-26 — What is the maximum back-dating window?

| Option | Window | Consequence |
|---|---|---|
| **26-A** Same banking day only | Clean ledger | Ops cannot fix yesterday's error without a correction entry |
| **26-B** Current statement period | Contained | Cross-period errors need restatement (Q-22) |
| **26-C** **Fixed window (e.g. 90 days)** with restatement | Predictable | Two regimes (in-window vs out) to operate |
| **26-D** Unlimited with approval | Maximum flexibility | Every historical figure becomes mutable in principle |

**Least-regret default:** **26-C at 90 days**, because it covers the operational reality (overnight and month-end corrections) while keeping the restatement blast radius small.

### Q-27 — How do customer, user, account, and product limits compose?

| Option | Composition | Bypass risk |
|---|---|---|
| **27-A** Per **transaction** only | Simple | Splitting trivially defeats it |
| **27-B** Per **account per day** | Standard retail | Cross-account splitting |
| **27-C** Per **customer/household, aggregated across accounts and converted to one currency** | Strong | Needs FX (Q-09) at limit-check time |
| **27-D** Per **user/role** (corporate mandates) | Necessary for corporates | Says nothing about the customer's total exposure |
| **27-E** **Layered**: all of the above, and the *lowest* binds | Strongest | Complexity; must be explainable (FR-806) |

**Research relevance:** aggregation across currencies is the only way to honour FR-803 (splitting across currencies must not circumvent a limit), and it forces a **limit-conversion rate** to be defined — a rule that must be disclosed, since a customer refused on a converted total will ask which rate was used.

**Least-regret default:** **27-E**, with the binding rule stated as "the lowest applicable limit wins" and the conversion rate disclosed on refusal.

### Q-28 — What is the escalation path when a control blocks an urgent payment?

| Option | Path | Risk |
|---|---|---|
| **28-A** **No override** | Zero discretion | Genuine emergencies fail; complaint risk |
| **28-B** **Maker-checker override** with mandatory reason | Controlled | Slower under time pressure |
| **28-C** **Break-glass** single approver + post-hoc review | Fast | Abuse; needs strong audit |
| **28-D** **Tiered by amount and control type** | Proportionate | Most complex to govern |

**Least-regret default:** **28-B**, with 28-C available only for time-critical rails where the alternative is certain failure, and every override surfaced in daily ops reporting.

### Q-29 — Which jurisdictions apply, and to what?

| Option | Footprint | What changes |
|---|---|---|
| **29-A** One jurisdiction, one entity | Narrow | Single disclosure, retention, tax, dormancy regime |
| **29-B** EEA + UK | Two regimes | €100k [E14] **vs** £120k [E15]; 2-month vs 30-day notice [E8, E3]; different complaint paths |
| **29-C** US + EU + UK | Three | Adds $250k [E16], Reg E/CC/DD machinery [E5–E7], state escheatment |
| **29-D** Multi-entity, configurable | Global | Everything becomes a parameter, including the day-count convention |

**The concrete consequence most teams miss:** deposit protection is **per depositor, per bank, per regime**, and multi-currency balances are converted into the protection currency at failure. So the *same* € + £ + $ balances can be partly protected and partly not — which must be explainable to the customer (SC-11).

**Least-regret default:** **29-A at launch with 29-D as the structural assumption**, because retrofitting multi-entity parameters after statements and tax logic exist is the most expensive change in this list.

### Q-30 — What dispute and complaint time limits must the system support?

| Option | Limits | Source |
|---|---|---|
| **30-A** **Reg E-style**: 60-day notice; 10 business days investigation; 45 with provisional credit; correct in 1 | US consumer EFT | [E6] |
| **30-B** **PSD2-style**: 13 months notification; refund within defined period | EU payments | [E10] |
| **30-C** **UK APP-style**: reimburse in 5 business days; decide in 35; claim within 13 months | UK push-payment fraud | [E20] |
| **30-D** **Contractual 30 days** | None | Fails both regimes |

**Least-regret default:** **support 30-A, 30-B and 30-C as configurable clocks**, because they are not alternatives — a bank operating in more than one market must satisfy all applicable ones simultaneously. The requirement should be "a dispute carries multiple deadlines", not "a dispute has a deadline".

---

## 8. Product, Configuration, and Non-Functional

### Q-31 — Who may change rates, fees, and limits, and with what process?

| Option | Authority | Notice coupling |
|---|---|---|
| **31-A** Single product owner | Fast | Impossible to evidence governance |
| **31-B** **Maker-checker** with effective-dating | Standard | Must also trigger customer notice [E3, E8] |
| **31-C** **Committee/ALCO** for rates; delegated for fees | Proportionate | Slow for promotions |
| **31-D** **Automatic passthrough** for reference-linked rates | No approval | Must be contractually pre-agreed [E8] |

**Least-regret default:** **31-B**, with the notice obligation computed **automatically** from the change type — because the notice requirement is a property of the change (adverse? reference-linked? promotional expiry?), not of the approver.

### Q-32 — Can an account be opened with zero balance?

| Option | State | Consequence |
|---|---|---|
| **32-A** Open at zero, **inactive until funded** | Enables pre-onboarding | Must define what "inactive" permits |
| **32-B** Require a **minimum initial deposit** | Simple | Friction; blocks some segments |
| **32-C** Open **pending** until KYC **and** funding | Safest | Two-step onboarding |
| **32-D** **Virtual account** activated on first credit | Modern | Identifier exists before the account "does" |

**Research relevance:** new accounts attract **longer cheque holds** [E5] precisely because they are unproven — so 32-A/32-C must inherit a distinct hold policy, not the standard one.

**Least-regret default:** **32-A with 32-C's pending state for unverified customers**, and a distinct new-account hold policy.

### Q-33 — Can a closed account be reopened?

| Option | Rule | Consequence |
|---|---|---|
| **33-A** No — new account, new identifier | Clean | Loses history continuity; payers must be re-pointed |
| **33-B** Reopen **same identifier** within N days, history preserved | Best experience | Must handle interest accrual across the gap (Q-22) |
| **33-C** Reopen with **new identifier**, **linked** history | Compromise | Two identifiers, one relationship |
| **33-D** Reopen only if no closure settlement occurred | Narrow | Most closures do settle |

**Least-regret default:** **33-B within 90 days**, because the accrual and statement questions are already answered for that window by Q-22/Q-26 — beyond it, the "same account" claim becomes hard to defend.

### Q-34 — What service levels must be promised?

| Option | Availability | Note |
|---|---|---|
| **34-A** **99.9%** (≈43 min/month) for balances and internal transfers | Standard retail | Statements/valuations may be lower tier |
| **34-B** **99.99%** (≈4 min/month) | Payments-critical | Costly; required if instant rails are the proposition |
| **34-C** **Business-hours only** for statements/valuations | Cheap | Must be disclosed as such |
| **34-D** **Tiered per function** | Honest | Requires per-function measurement |

**No external rule fixes these numbers** — they are commercial. The only hard constraint is NFR-01: degraded availability is preferable to a wrong balance, which means the SLA must be expressed per function, not per system.

**Least-regret default:** **34-D**, with 99.9% for balance/transfer and lower, disclosed targets for statement and valuation generation.

### Q-35 — One entity and one base currency, or multi-entity from the start?

| Option | Model | Consequence |
|---|---|---|
| **35-A** Single entity, single base currency | Simplest | Base currency becomes a hard-coded assumption everywhere |
| **35-B** Single entity, **multi-currency reporting** | Realistic | Reporting FX and revaluation enter scope |
| **35-C** **Multi-entity with local books** | Group structure | Intercompany, transfer pricing, local GAAP |
| **35-D** **Multi-tenant** | Platform | Tenant isolation, per-tenant config, per-tenant SLAs |

**Least-regret default:** **35-B**, and — critically — treat the **base currency as a parameter even if only one value is configured**. Option 35-A is the single cheapest decision to make now and the most expensive to reverse.

---

## 9. Coupling Map

```
Q-08 (identifier) ──┬─→ Q-10 (pairs) ──→ Q-09 (rate policy) ──→ Q-27 (limit conversion)
                    ├─→ Q-25 (statement per currency)
                    └─→ Q-29 (protection per currency)

Q-19 (basis) ──→ Q-21 (compounding) ──→ Q-23 (rounding) ──→ Q-22 (restatement) ──→ Q-25 (statements)

Q-13 (rails) ──┬─→ Q-15 (status vocabulary)
               ├─→ Q-11 (reversal loss) ──→ Q-03 (negative balance) ──→ Q-14 (return fees)
               └─→ Q-12 (hold periods)

Q-16 (ownership) ──→ Q-17 (own-account pricing) ──→ Q-18 (misdirection liability)

Q-26 (backdating) ──→ Q-22 ──→ Q-30 (dispute clocks)

Q-01 (context) ──→ migration requirements ──→ Q-33 (reopen) and FR-706 (historical view)
```

**Reading the map:** three chains account for most of the risk. **Q-19→Q-21→Q-23→Q-22→Q-25** is the "interest truth" chain: get any link wrong and SC-01 is unreachable. **Q-13→Q-15→Q-11→Q-03→Q-14** is the "payment truth" chain: it decides what the customer is told and who pays when it goes wrong. **Q-08→Q-10→Q-09→Q-27** is the "multi-currency" chain: it decides whether limits and pricing are computable at all.

---

## 10. Summary: Options and Least-Regret Defaults

| Q | Decision | Options | Least-regret default | Evidence strength |
|---|---|---|---|---|
| Q-01 | Context & migration | A new / B replace / C product line / D BaaS / E merger | Assume A or B possible | None (internal) |
| Q-02 | Scope boundary | A deposits / B +payments / C +investments / D +cards+credit | B | None (internal) |
| Q-03 | Negative balances | A floor / B transient / C unarranged OD / D arranged OD | A + B | A (E6, E7) |
| Q-04 | Revocation vs in-flight | A immediate / B snapshot / C future-dated only / D recall each | B + C as one rule, keyed to the irrevocability date | A (E26) |
| Q-05 | Type change mid-life | A in-place / B new account / C prohibited / D variant only | A | A (E3, E8) for notice |
| Q-06 | Joint survivorship | A survivorship / B shares / C freeze / D configurable | D (A default) | None |
| Q-07 | Investment structure | A combined / B cash+securities / C nominee / D fund units | B | B (E19) |
| **Q-08** | **Identifier model** | **A1 per-currency details / A2 one ID / B1 per-currency IDs / B2 hybrid** | **B2** | A (E23) + C (E21, E22) |
| Q-09 | FX policy | A bank rate / B ref+fixed spread / C market+variable / D provider | B | A (E9, E11, E12) |
| Q-10 | Pairs & triangulation | A all direct / B via base / C liquid only / D whitelist | B | A (E11, E12) |
| Q-11 | Reversal loss | A customer / B bank / C insurance / D prevent | A + grace | B (E5, E6) analog |
| Q-12 | Hold maxima | A statutory / B risk-based / C instruments only / D none | B | A (E5) |
| **Q-13** | **Rails at launch** | **A domestic / B +regional / C +SWIFT / D instant-only** | **B** | B (E18, E20) |
| Q-14 | Return fee bearer | A customer / B bank / C bank absorbs / D customer-caused | D | None |
| Q-15 | Status vocabulary | A rail-native / B 5-state / C two-level / D 3-state / E 3-state + events *(DECIDED: DR-19)* | E + D *(DR-19)* | A (E9, E10) |
| **Q-16** | **Same-owner evidence** | **A self-declare / B KYC graph / C registry / D per-transfer / E record match** | **B + C** | A (E13) |
| Q-17 | Own-account policy | A free unlimited / B free+caps / C free slow / D priced | B | B (E20, by contrast) |
| Q-18 | Misdirection liability | A customer / B bank guarantee / C verify at entry / D hold | A + C | B (E20) analog |
| **Q-19** | **Accrual basis** | **A closing / B minimum / C average / D collected / E available** | **A, Act/365** | **A (E1)** |
| Q-20 | Rate type & notice | A fixed / B floating ref / C discretionary / D promo | C (B available) | A (E3, E8) |
| **Q-21** | **Compounding** | **A none / B capitalise monthly / C capitalise only / D daily** | **B** | A (E2, E4) |
| Q-22 | Restatement window | A none / B current / C any via entry / D +reissue | C (≥13 months) | A (E6, E10) |
| Q-23 | Rounding point | A daily / B at posting / C per period / D banker's | B (+A for display) | C |
| Q-24 | Investment scope | A listed / B funds / C advisory / D full custody | B | B (E19) |
| Q-25 | Statement immutability | A immutable / B reissue / C +erratum / D live only | A | A (E4, E6, E10) |
| Q-26 | Backdating window | A same day / B period / C 90 days / D unlimited | C | C |
| Q-27 | Limit composition | A txn / B account/day / C customer aggregated / D user / E layered | E | None |
| Q-28 | Control escalation | A none / B maker-checker / C break-glass / D tiered | B (+C narrow) | None |
| Q-29 | Jurisdictions | A one / B EEA+UK / C US+EU+UK / D multi-entity | A + D structure | A (E14, E15, E16) |
| Q-30 | Dispute clocks | A Reg E / B PSD2 / C UK APP / D contractual | A+B+C configurable | A (E6, E10, E20) |
| Q-31 | Change authority | A single / B maker-checker / C committee / D auto | B | A (E3, E8) |
| Q-32 | Zero-balance opening | A inactive / B min deposit / C pending / D virtual | A + C | A (E5) |
| Q-33 | Reopen closed account | A never / B same ID / C new ID linked / D conditional | B (90 days) | None |
| Q-34 | Service levels | A 99.9 / B 99.99 / C business hours / D tiered | D | None |
| Q-35 | Entity & base currency | A single / B multi-ccy reporting / C multi-entity / D multi-tenant | B (parametrise) | None |

---

## 11. What This Research Did Not—and Cannot—Answer

Five questions are **not** research questions and will not be resolved by more sources:

1. **Q-01 / Q-02** — internal strategy. Every external fact in this document is downstream of them.
2. **Q-16's threshold** — the law sets 25% as an *indication*; where the *commercial* line sits (same owner for fee purposes) is a pricing and fraud-appetite decision.
3. **Q-17's caps** — no regulator publishes "how much an own-account transfer should be capped at".
4. **Q-19's basis** — [E1] permits several; it does not rank them. The ranking is a product-promise decision.
5. **Q-34's numbers** — commercial commitments, not rules.

And one **new** question this research surfaced, which is not in `problem-analysis.md` at all:

> **Q-36 — What is the reimbursement obligation for push-payment fraud, and does the system have to support it?**
> The UK regime imposes reimbursement within **5 business days**, a decision within **35**, a **£85,000** cap, an optional **£100** excess, and a **13-month** claim window [E20]. No requirement, business rule, or success criterion in the v0.1 document provides for this — there is no dispute clock, no reimbursement obligation, and no "was the customer vulnerable" record. If the launch market is the UK, this is a **scope gap**, not an open question.

---

## 12. Recommended Sequence for Answering

| Round | Questions | Why this order |
|---|---|---|
| **1 — Structural (1–2 weeks)** | Q-01, Q-02, Q-08, Q-13 | They determine what the requirement set even is. Q-08 and Q-13 unlock ~60% of the redlines |
| **2 — Truth chains (2–3 weeks)** | Q-19, Q-21, Q-23, Q-22, Q-25; and Q-15, Q-11, Q-03, Q-14 | These are the two chains that generate the most customer-visible error. Answer each chain as a *set*, not individually |
| **3 — Money and control (2–3 weeks)** | Q-09, Q-10, Q-27, Q-16, Q-17, Q-18, Q-11 | Pricing, limits, and fraud appetite are one conversation |
| **4 — Regime and operations (2 weeks)** | Q-29, Q-30, Q-36, Q-20, Q-31, Q-12, Q-26 | Compliance-driven; requires legal input |
| **5 — Product detail (continuous)** | Q-04, Q-05, Q-06, Q-07, Q-24, Q-28, Q-32, Q-33, Q-34, Q-35 | Can proceed in parallel; low blast radius individually |

**Rule of thumb:** any question whose answer changes **a customer-facing figure** (Q-19, Q-21, Q-23, Q-09, Q-27) needs a written, dated decision record. Any question whose answer changes **who bears a loss** (Q-11, Q-17, Q-18, Q-03) needs legal and risk sign-off, not just product.
