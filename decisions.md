# Decision Log

Every decision that changes a customer-facing figure, a liability, or a regulatory footprint gets an entry here. Entries are append-only: a later decision supersedes an earlier one by reference, never by editing history.

**Status key:** `Decided` · `Provisional` (revisit by stated date) · `Superseded`

---

## DR-01 — Account identity model

| | |
|---|---|
| **Question** | Q-08: one identifier with per-currency balances, or one identifier per currency? |
| **Decision** | **One account identity; multiple per-currency balances inside it.** (Option A1 in `open-questions-options.md`) |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product (pending formal sign-off) |
| **Supersedes** | — |

### What is now true

1. An **account** has exactly one customer-facing identifier and one lifecycle state. Account number, ownership, mandate, dormancy, and closure are properties of the account — **not** of a currency.
2. **Each currency held is a balance inside that account**, with its own amount, holds, accrued interest, and per-currency rules (minimum balance, tier, fee, interest rate).
3. Currency is a **property of every balance and every movement**, never of the account.
4. Consolidated figures (totals, thresholds, statement summary) require a declared **primary currency** and a disclosed conversion basis (FR-203 stands unchanged).
5. "Account closure" is therefore a **single event** that must resolve **N residual balances**, N accrued-interest positions, and N sets of open items — not N closures.

### Why this option

- It is the only model in which "the account" survives a change of currency mix; the alternative (one identifier per currency) makes the customer's relationship ambiguous in conversation and forces N closures.
- It matches the market's stated practice that an account *contains* balances and that local receiving details are issued **per balance**, not per account [E21, E22 in `open-questions-options.md`].
- An IBAN carries no currency [E23], so identity and currency were never the same problem — separating them is correct on the merits, not just on precedent.

### What it forces (consequences that now need answers)

| # | Consequence | Where it lands |
|---|---|---|
| C1 | **Receiving details per balance.** A payment needs an address that resolves to (account, currency). With one identity and N balances, each balance needs its own local receiving details (IBAN / sort code + account number), or the currency must come from the message. **Sub-decision required — see Q-08a.** | FR-201a (new), Q-15 |
| C2 | **Inbound currency not held.** A payment may arrive in a currency the account does not hold. Must be one of: auto-open that balance / convert to an existing balance / hold in suspense and ask / return. **Sub-decision required — see Q-08b.** | FR-207b (new) |
| C3 | **Multi-currency closure.** Closure must define the fate of every residual balance, including minor ones whose conversion cost exceeds their value. | FR-1004 |
| C4 | **Per-currency dormancy.** If dormancy is "no transactions", it is a property of the account; but an account with activity in one currency only is not dormant in the others. The trigger must be defined at account level. | FR-1005, Q-12 |
| C5 | **Protection reporting per balance.** Deposit protection is per depositor per bank, with balances converted into the protection currency — so N balances produce one protected total, not N protected accounts. | SC-11, Q-29 |
| C6 | **Limits.** A limit stated "per account" now spans currencies, so aggregation needs a conversion rate and a disclosure of it. | FR-803, Q-27 |

### Sub-decisions opened by DR-01

- **Q-08a — Does each currency balance get its own receiving details?**
  **DECIDED — DR-03: no. The currency of an incoming payment is taken from the payment message; the account has one identity and no per-currency addresses.** (See DR-03 for the resolution rule and the constraints this creates.)
- **Q-08b — What happens when a credit arrives in a currency the account does not hold?**
  Options: (a) auto-open the balance if the currency is eligible for the product; (b) convert into the primary balance and tell the customer; (c) hold in suspense and request instructions; (d) return to sender. Recommended default: **(a) when eligible, (c) when not** — (b) is the option customers object to most, because value appears in the wrong currency without consent.

---

## DR-02 — "Same beneficial owner" evidence standard

| | |
|---|---|
| **Question** | Q-16: how is "same beneficial owner" established, evidenced, and kept current? |
| **Decision** | **KYC-derived ownership graph, corroborated by registry verification; where ownership cannot be evidenced, classify as third-party.** (Option B + C, fail-closed) |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Compliance (pending formal sign-off) |
| **Supersedes** | — |

### What is now true

1. Ownership classification is **derived from evidence held by the bank**, not declared by the customer at the point of transfer.
2. The **KYC ownership graph** is the primary source: it records natural-person owners and their interests, including intermediate corporate layers.
3. **Registry lookup** (e.g. PSC/UBO register) is the corroborating source where one exists; absence of a registry is not evidence of same-ownership.
4. The classification is **timestamped** and **versioned**: a transfer is classified under the ownership facts in force when it was made (BR-14), and a later change does not reclassify it.
5. **Fail-closed:** if ownership cannot be evidenced at the required standard, the transfer is treated as **third-party** — priced, limited, and controlled accordingly. The customer may contest the classification through a reviewable path, but the default is the stricter treatment.
6. The classification covers **joint accounts, corporate groups, trusts, nominees, and POA** explicitly — the cases where "same customer record" is wrong.
7. Consumer self-declaration alone is **not** sufficient to obtain same-owner treatment.

### Why this option

- The legal concept of beneficial ownership has a threshold — **25% + 1 share or >25% ownership interest**, with national freedom to set a lower bar [E13]. Using the graph aligns the commercial classification with the regulatory one instead of inventing a second, weaker definition.
- "Same owner" for fee and limit purposes is **not a regulated term**; the bank may define it, but the definition has to be defensible in a complaint or an audit. A self-declaration is not.
- Fail-closed is the only direction that is safe: the cost of wrongly granting free/instant treatment is abuse (mule networks, currency arbitrage); the cost of wrongly withholding it is a complaint, which is recoverable.

### What it forces (consequences that now need answers)

| # | Consequence | Where it lands |
|---|---|---|
| C1 | **Refresh cadence.** The graph must be refreshed; a stale graph silently degrades to third-party for the affected customers. Cadence and customer notification are needed. | FR-109, Q-31 |
| C2 | **Explainability.** A customer refused same-owner treatment must be told *why*, in terms that do not disclose another person's data. | FR-806 |
| C3 | **Dispute path.** Classification disputes become a first-class case type with a reviewable outcome. | FR-905 |
| C4 | **Pre-condition for Q-17.** Free/instant own-account transfers are now only defensible **because** the classification is evidenced. If Q-17 chooses "free and unlimited", DR-02 is the control that makes it safe. | Q-17 |
| C5 | **Corporate structures.** Groups with layered ownership need the graph to resolve "same ultimate owner" across entities, not just direct holdings. | FR-502 |
| C6 | **Cost.** Registry lookups and periodic refresh are a running cost per customer, not a one-off at onboarding. | — |

### Assumptions to validate

- **A-DR02-1:** the launch market has an accessible ownership registry for corporate customers. If not, B alone (KYC graph) must carry the standard, and the fail-closed default becomes much more common — which changes the customer experience materially.

---

## DR-03 — Currency of an incoming payment is taken from the message

| | |
|---|---|
| **Question** | Q-08a: does each currency balance get its own receiving details? |
| **Decision** | **No.** One account identity, no per-currency addresses. The currency of an incoming payment is determined **from the payment message**, and the credit is applied to the balance in that currency. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product |
| **Supersedes** | Q-08a recommendation (per-balance details, issued on demand) in `decisions.md` |

### Currency resolution rule (must exist, in this order)

1. **Explicit currency in the message** — where the rail carries one (SWIFT field 32A; ISO 20022 `IntrBkSttlmAmt/@Ccy`). Use it.
2. **Currency implied by the rail** — where the rail is single-currency by construction (a GBP sort-code/account-number credit is GBP; an ACH credit is USD; a SEPA credit is EUR; a domestic instant credit is the domestic currency). Use the rail's currency.
3. **Neither** — reject at the channel, never guess, never default to the primary currency.

### What this decision does not remove

You still need **one receiving address per rail** you accept money on. That is a rail requirement, not a currency one: a SEPA credit needs an IBAN, a UK credit needs a sort code and account number. The decision removes *currency-specific* addresses, not *rail-specific* ones. The same address may therefore receive several currencies where the rail can carry them.

### Consequences and accepted risks

| # | Consequence | Handling required |
|---|---|---|
| R1 | A credit may arrive in a currency the customer does not hold | Q-08b still open; auto-open if eligible, else suspense |
| R2 | A credit may arrive in a currency the product does not support | Reject or return with a reason code; never convert silently |
| R3 | A sender may believe they are paying into a specific balance and be wrong; the money lands in a different balance | Customer-facing details must state the rule plainly; statements must show the credited currency explicitly; this becomes a recurring service contact |
| R4 | All inbound currency routing depends on counterparty message quality (a stripped or absent currency field) | Resolution rule step 2 (rail-implied currency) is the fallback, not a guess |
| R5 | Same-currency rails still work unchanged | No additional receiving identity needed |
| R6 | Multi-currency statements must show, per line, the currency actually credited | FR-210 unchanged, but now load-bearing |

### Requirements this changes

| ID | Change |
|---|---|
| FR-201a | Replaced: from "each balance must be addressable" to **"the currency of every inbound credit must be resolved by the stated precedence rule, and the resolved balance must be unambiguous"** |
| FR-207b | Strengthened: becomes the *only* protection against R1/R2 — it is no longer an edge case |
| FR-2xx (new) | Customer-facing payment details must state that inbound payments are credited in the currency of the payment |

### Revisit trigger

Revisit DR-03 if either becomes true: (a) customers are regularly paying into an unintended balance (measured as service contacts per 1,000 multi-currency credits); or (b) a target market's rail cannot convey currency and the product offers more than one currency on that rail. Under either, per-currency details return as the fix and DR-03 must be refreshed, not patched.

---

## DR-04 — A credit in a supported currency auto-creates the balance

| | |
|---|---|
| **Question** | Q-08b: what happens when a credit arrives in a currency the account does not hold? |
| **Decision** | If the currency is **supported by the account's product**, a **new balance is created** and the credit applied to it. No conversion, no suspense, no return. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product |
| **Depends on** | DR-01 (one identity, N balances), DR-03 (currency from the message) |

### What this closes

R1 of DR-03 is resolved: the account grows a balance rather than the payment being held, converted, or bounced. The customer receives the money in the currency it was sent in — the outcome least likely to generate a complaint.

### What this does not close

**An unsupported currency is still a separate path** (DR-03 R2). *Supported* must mean *supported by the product* (FR-204 currency eligibility), not *supported by the bank*, and certainly not *any ISO 4217 code*. A credit in an ineligible currency must be **held in suspense and returned or escalated**. Auto-creating a balance for any currency that arrives would let a sender create liabilities the product was never priced for.

### Six rules that must accompany the decision

| # | Rule | Why |
|---|---|---|
| 1 | **Eligibility gate.** Auto-creation only within the product's declared currency set; the set is explicit, versioned, and closed by default. | Prevents a stray credit creating an unpriced liability |
| 2 | **Creation is an event.** Record date, source credit, and product-eligibility version; show a new balance on the statement. | Audit and dispute questions |
| 3 | **Notify the customer.** A balance appearing is a change to their product; silence is what turns it into a complaint. | Conduct — the customer never asked for this balance |
| 4 | **Fees and minimums apply from the disclosed point, never retroactively.** If the product charges per currency, a small credit must not silently trigger a monthly fee. Either the new balance is fee-exempt until funded above a threshold, or the terms say automatic creation can attract the fee. | The sharpest conduct risk in this decision |
| 5 | **Zero-balance cleanup.** If the credit is later reversed the balance may end at zero. Define whether it persists, closes after N days, or closes at once — reconciled with statement continuity (FR-703) and reopening (Q-33). | Otherwise balances accumulate and never disappear |
| 6 | **Blocked states do not auto-create.** On a frozen, restricted, dormant, or closing account the credit goes to suspense. | A blocked account must not grow |

### Consequences

| # | Consequence | Handling |
|---|---|---|
| A1 | A customer can end up holding a currency they never chose, with its own rate, minimum and fee | Rules 3 and 4; currency set disclosed at opening |
| A2 | Balance count per account becomes unbounded over time | Rules 1 and 5 |
| A3 | Small balances in exotic currencies are uneconomic to convert or close | FR-1004 closure policy and conversion minimums |
| A4 | Consolidated totals and limits now include a balance the customer did not open | FR-203 conversion basis must be disclosed |
| A5 | Auto-creation is inbound-only; it never grants the ability to *fund* a new currency | Outbound conversion stays with Q-09 / Q-10 |
| A6 | Deposit-protection totals now span an automatically created balance | SC-11 unchanged; reporting must include it |

### Requirements changed

| ID | Change |
|---|---|
| FR-207b | Final: **auto-open the balance when the currency is eligible for the product; suspense otherwise.** Conversion is removed as an outcome; return applies only to ineligible or blocked cases. |
| FR-201c (new) | A balance created by an inbound credit MUST be recorded as a creation event, notified to the customer, and visible on the statement. |
| FR-1002 | Product currency eligibility must be **effective-dated**, so a balance created under an earlier eligibility set remains valid after the set changes. |

### Revisit triggers

- Fee complaints attributable to automatically created balances (rule 4 failing).
- Balance count per account growing without bound (rule 5 failing).
- Any credit in an **ineligible** currency being auto-created rather than suspended — a control failure, not a tuning issue.

---

## DR-05 — Launch currency set (Q-13, part 1)

| | |
|---|---|
| **Question** | Q-13: which currencies at launch? |
| **Decision** | **HKD, CNY, USD, SGD, JPY, GBP, EUR, AUD, NZD** — nine currencies. ("YEN" is recorded as **JPY**, the ISO 4217 code for the Japanese yen.) |
| **Status** | **Partially decided** — currency set agreed; **rails and participant model still open** |
| **Decided by** | Product |

### What this fixes immediately

1. The product's **eligible currency set** for DR-04 auto-creation is exactly these nine. Nothing else may auto-create a balance.
2. **FX pairs**: nine currencies = **36 ordered pairs**. Triangulation is unavoidable; Q-10 must be answered as *which* base currency, not *whether*.
3. **Nine holiday calendars and nine cut-off schedules** drive value dating, interest accrual days (Q-19), and payment expectations.
4. **Nine sets of protection and disclosure rules**, because a balance in one currency may be booked in a jurisdiction other than the customer's (Q-29).

### Per-currency realities this set forces

| Currency | Clearing reality | Flag |
|---|---|---|
| **HKD** | Domestic RTGS + instant retail scheme | Pegged to USD within a band — narrow spread, low FX margin |
| **CNY** | **Two different currencies share one ISO code.** Onshore **CNY** is managed and cleared onshore; offshore **CNH** trades freely and uses a market rate. See DR-05a | **Blocking sub-decision** |
| **USD** | RTGS + batch + instant; usually via correspondent or US presence | Requires a US-accessible funding path |
| **SGD** | Instant retail + batch + RTGS | Managed basket float; MAS band, not a free float |
| **JPY** | Domestic Zengin + BOJ-NET | **0 decimal places** — no minor unit. Breaks any assumption of 2-decimal money |
| **GBP** | Instant + batch + RTGS | Irrevocable instant rail; APP reimbursement regime applies (Q-36) |
| **EUR** | SEPA credit transfer + SEPA instant + T2 | 10-second finality; 2-month notice rules (Q-20) |
| **AUD** | Instant 24/7 (ISO 20022) + batch + RTGS | Free float; instant is the default expectation |
| **NZD** | Batch/RTGS; **no 24/7 instant retail rail at launch** *(unverified — confirm)* | Cannot promise instant here |

### Consequence: "instant" cannot be a uniform product promise

Four of the nine have a genuine 24/7 instant rail (GBP, EUR, AUD, and SGD/HKD by domestic scheme). NZD almost certainly does not, and USD instant depends on participation. So "instant transfer" is a **per-currency capability**, not an account capability — and the status model (Q-15) must be able to say "this currency has no instant rail" without looking broken.

### Consequence: JPY breaks the money model

Every assumption that an amount has two decimals fails for JPY. Rounding (Q-23), display, fees, interest accrual, and FX conversion all need a **per-currency minor-unit rule** rather than a global constant. Zero-decimal currencies are a classic source of off-by-100 errors at the boundary between product and ledger.

### Consequence: pegged and managed currencies change the FX economics

HKD is pegged, SGD and CNY are managed. Their spreads are structurally narrower and their official rates are policy rates, not market-clearing prices. A pricing model calibrated on freely floating pairs (GBP/USD, AUD/NZD) will mis-price the Asian pairs — and an "ECB reference rate + spread" disclosure model (Q-09) has no ECB reference rate for HKD/SGD/CNY at all.

### Consequence: funding and liquidity

Nine currencies imply nine funding positions — either nostros, correspondents, or a partner bank per currency. Until that is settled, the currencies with no funding path are names on a list, not products.

### Sub-decision opened: DR-05a — CNY or CNH?

| Option | Means | Requires |
|---|---|---|
| **CNH (offshore)** | Deliverable renminbi outside the mainland, market rate | Hong Kong/offshore clearing access; the normal choice for a multi-currency retail account |
| **CNY (onshore)** | Onshore renminbi, managed rate, onshore clearing | Mainland presence, onshore account structure, PBOC/CIBM access |
| **Both, distinguished internally** | Two balances both labelled CNY | An internal sub-currency identifier, because ISO 4217 has only **CNY** — statements and messages cannot tell them apart otherwise |

Default recommendation: **CNH**, labelled to the customer as "CNY" but recorded internally as offshore renminbi. If both are ever needed, the internal identifier is mandatory — otherwise two economically different balances become indistinguishable in every statement and report.

### Still open under Q-13

- **Which rail per currency**, and whether the bank is a **direct participant** or reaches the rail through a correspondent/partner. This decides finality, cut-off, cost, and who owns the return handling.
- **Confirmation of the NZD position** (no instant retail rail at launch).

---

## DR-06 — Currency set finalised at eight; rails reached through a partner

| | |
|---|---|
| **Question** | Q-13 (remaining half): rails and participant model |
| **Decision** | **Remove NZD.** Launch set is **HKD, CNY, USD, SGD, JPY, GBP, EUR, AUD** — eight currencies. **Clearing is reached via a partner, not as a direct scheme participant.** |
| **Status** | **Decided** — 2026-11-29. Supersedes DR-05 on the currency set and closes Q-13's participant question. |
| **Decided by** | Product + Treasury |

### What changes from DR-05

| Item | Before | Now |
|---|---|---|
| Currency count | 9 (incl. NZD) | **8** |
| FX pairs | 36 | **28** |
| Holiday calendars / cut-offs | 9 | **8** |
| Non-instant currency | NZD was the one likely gap | **None by scheme** — but instantness is now bounded by the partner, not the scheme (see C2) |
| Rail membership | Open | **Partner-mediated** |

### What the partner model fixes

1. **You inherit the partner's rail coverage, cut-offs, and value dates.** You do not set them; you map them.
2. **Your finality is derivative.** A payment is final when the partner says it is (or when the scheme behind the partner says so). The customer-facing status (Q-15) must be traceable to a partner status, not invented.
3. **You have one reconciliation boundary per partner**, not one per rail — fewer breaks, but a break is now a partner-side event you cannot fix yourself.

### What the partner model constrains — the six that matter

| # | Constraint | What it forces |
|---|---|---|
| C1 | **SLA ceiling.** Your availability cannot exceed the partner's. NFR-04/34's numbers are capped by a contract you do not control. | Express SLAs per currency, with the partner dependency disclosed internally |
| C2 | **Instantness is a partner feature.** A currency with a 24/7 instant rail is not instant through you unless the partner offers it. "Instant" becomes a per-currency, per-partner capability. | Q-15 must carry a "rail unavailable" state; the product promise is per currency |
| C3 | **Regulatory responsibility does not transfer.** The customer is yours; the obligation to resolve disputes, reimburse (Q-36), and meet disclosure duties stays with you even when the failure is the partner's. | Dispute clocks (Q-30) run against you, not the partner |
| C4 | **Double screening.** The partner screens for sanctions/AML and so must you. Two screeners on one payment means duplicate false positives and a queue that neither side owns. | Define who is the decision-maker on a hit and who holds the payment |
| C5 | **Value-date gap.** The partner's value date and your booking date will differ (time zones: Asia-Pacific vs Europe). Accrual (Q-19), availability (FR-302), and statements must bridge that gap explicitly — not silently pick one. | A stated value-date convention per currency |
| C6 | **Cost pass-through.** Partner fees are per payment and per currency, in the partner's currency. Your fee schedule (Q-14) must absorb or pass through a cost you do not set — and the customer sees one price, not two. | Fee policy must be margin-aware, not cost-plus-literal |

### Consequence: Q-13's remaining half is now partner selection, not rail selection

With rails reached through a partner, the open question is no longer "which scheme do we join" but "**one global partner or several local ones**". That is a new sub-decision:

- **DR-06a — single multi-currency partner vs per-currency partners.**
  - *Single partner*: one integration, one status vocabulary, one reconciliation, one contract. Concentration risk, and every currency is only as good as that partner's weakest rail.
  - *Per-currency partners*: better local rails and pricing, independence if one fails. Two to eight integrations, two to eight status mappings, and a reconciliation per partner.
  - *Hybrid*: one partner for the four majors, local partners for HKD/SGD/CNY/AUD.
  Recommended default: **hybrid** — it keeps the status model tractable (one vocabulary for the bulk of volume) while buying local quality where the money actually moves.

### Also still open

- **DR-05a — CNY onshore vs CNH offshore.** Unchanged and still blocking: ISO 4217 has one code for two economically different currencies.

---

## DR-07 — Three contexts at once, with full continuity migration

| | |
|---|---|
| **Question** | Q-01a (context) and Q-01b (migration scope) |
| **Decision** | Contexts **1-A (new bank), 1-B (core replacement), and 1-D (BaaS/white-label)** must all be supported. Migration scope is **M4 — full continuity**. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Sponsor + Product |
| **Consequence** | The largest scope expansion in this log. It converts migration from a project into a product capability, and it makes multi-tenancy structural rather than aspirational. |

### The three contexts are not alternatives — they are three operating modes

| Mode | What it means for the same system |
|---|---|
| **1-A New bank** | Day-one completeness; no legacy; history starts at go-live for the first tenant |
| **1-B Replacement** | Parity, cut-over accuracy, parallel run, and an opening position per account |
| **1-D BaaS** | Per-tenant product config, limits, disclosure text, SLAs — and per-tenant *migration* |

Supporting all three simultaneously means: **the system must be able to receive a book of business at any time, from any source, into any tenant** — not once, at a scheduled cut-over.

### What M4 forces

| # | Obligation |
|---|---|
| 1 | **N balances per account**, each with its own accrued-to-date interest, carried as an opening figure — never recomputed under the new convention |
| 2 | **Open items**: holds, in-flight payments, scheduled and recurring instructions, standing beneficiaries |
| 3 | **History to a stated depth**, including the **documents as issued** (statements, advices) — not merely the transactions behind them |
| 4 | **Reconstruction of any imported date** exactly as the customer was shown it (extends FR-706 backwards) |
| 5 | **In-flight at the partner**: items already at the clearing partner (DR-06) during switchover cannot be migrated — they must be shadowed until they settle |
| 6 | **Parallel-run agreement**: a defined tolerance between legacy and new for balances, accruals, and fees, with every difference explained rather than tolerated |
| 7 | **Seam disclosure**: the customer is told what the opening balance includes and how pre-migration interest was calculated |
| 8 | **Tenant isolation**: migrated data of one tenant must be invisible to every other |

### The structural consequence: every calculation rule becomes a parameter

With three modes and per-tenant books arriving from different systems, the following can no longer be system constants. Each is a **per-tenant, per-product, effective-dated parameter**:

- balance basis and day-count convention (Q-19)
- compounding and capitalisation cycle (Q-21)
- rounding point and direction (Q-23)
- rate-change notice period (Q-20)
- hold maxima (Q-12)
- dispute clocks (Q-30)
- currency set (DR-05/DR-06)
- base currency (Q-35)

This validates the earlier defaults and raises their status: Q-35's "parametrise the base currency" and Q-20's "discretionary with a reference mechanism available" were correct, but they are now **mandatory**, because a tenant migrating from a system with different conventions must keep its own.

### Tensions this creates

| Tension | Why it matters |
|---|---|
| **History vs tenant isolation** | M4 means long, per-tenant histories. Retention (FR-907) and isolation (NFR-14) must hold simultaneously, including in backups. |
| **Per-tenant SLAs vs partner ceiling** | A tenant SLA cannot exceed the partner's (DR-06 C1). With several tenants, the weakest partner caps what can be sold. |
| **Per-tenant rules vs one status model** | Tenants inheriting different conventions still share one payment status vocabulary (Q-15). The vocabulary must be neutral to the conventions behind it. |
| **Repeatable migration vs audit** | A migration that can happen any time must still produce a single, evidenced cut-over point per tenant — otherwise FR-703 (balances reconcile) has no anchor. |

### Requirements added

See **§6.11 P11 — Migration and cut-over** in `problem-analysis.md` (FR-1101 to FR-1109).

### Risks this accepts

- **Scope**: migration becomes a permanent capability with permanent test burden, not a one-off.
- **Acceptance**: under 1-B, the acceptance test shifts from "the feature works" to "the migrated book agrees" — a much higher bar.
- **Per-tenant variance**: every rule that can differ will differ, and each difference is a support and audit surface.
- **Cut-over failure mode**: an in-flight payment at the partner during switchover is the single most likely cause of a visible, customer-facing incident.

---

## DR-08 — Source-agnostic migration; standardise at the seam

| | |
|---|---|
| **Question** | Q-37 (which legacy systems must be supported) and Q-38 (standardise or preserve legacy conventions at migration) |
| **Decision** | Migration must accept an **unknown source system** through a **replaceable, source-specific adapter**, without changing the account / balance / movement model. At the seam, the account **adopts the platform convention**; the legacy convention is not preserved. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Architecture (scope agreed as a capability requirement) |
| **Depends on** | DR-07 (contexts 1-A/1-B/1-D, scope M4) |

### Note on wording

"Adapter framework" describes a solution shape. What is decided here is the **capability and its constraints**, not the mechanism: the domain model must be **source-independent**, and everything that knows about a particular source must be replaceable without touching the model. How that is achieved is not decided by this entry and is out of scope for a problem analysis.

### What Q-37 now means

| Before | Now |
|---|---|
| Enumerate the legacy systems to support | **No fixed list.** Any source, provided it can be expressed in the normalised input contract |
| Scope bounded by known sources | Scope bounded by the **contract**, not by the sources |
| Each source a project | Each source a **mapping artefact** plus evidence |

### What Q-38 resolves to, and why it is forced

You cannot preserve a convention from a system you have not seen. So:

- **At the seam the account adopts the platform convention** (balance basis, day count, compounding, rounding, notice periods).
- **Pre-migration accrual is carried as an opening figure** and never recomputed (FR-1102).
- **The change of convention is disclosed** to the customer (FR-1108): the effective rate may change at migration even where the nominal rate does not.
- A tenant that genuinely requires its legacy convention must be configured to *match* it under the platform's parameter set — not to run a parallel unmodelled convention.

### The five things an unknown source cannot be allowed to decide

| # | Obligation | Why |
|---|---|---|
| 1 | **Control totals.** Every migration must reconcile to the source's own reported totals per currency, per account, and in aggregate. A book that cannot be reconciled cannot be cut over. | Unknown source ≠ unknown truth. The source knows its own totals even if you do not know its schema |
| 2 | **Unmapped fields fail the migration.** No silent defaults, no "assume GBP", no "if absent then zero". | Adapter frameworks convert mapping errors into plausible-looking data — the worst failure mode in a migration |
| 3 | **Mapping artefacts are versioned and retained as evidence.** Which mapping produced which opening balance, on which date, by whom. | The only way to defend a migrated figure years later |
| 4 | **Derived opening figures must be declared.** Where the source has no per-currency accrued interest (common in older cores), the opening figure is either computed by a **declared, disclosed method** or set to zero — never inferred silently. | FR-1102 assume the data exists; often it does not |
| 5 | **Dry-run comparison before commitment**, per tenant, with differences reported in the same terms the parallel-run tolerance uses (FR-1107). | Cut-over is irreversible in customer terms even when it is reversible technically |

### Cautions this decision should carry into design

- **Generality is proved by real sources, not imagined ones.** A contract designed before seeing two or three real books usually fits none of them. The contract should be generalised *from* real sources and then tested against one it has never seen.
- **The adapter is where data quietly changes meaning.** Currency, value date, sign convention, and "balance" vs "available" are the four fields that consistently mismatch between cores. Each needs an explicit mapping decision, not a default.
- **Some sources cannot satisfy M4.** If a source has no statement archive, FR-1104 cannot be met for that tenant. That must be a declared exception recorded at migration, not discovered later.

### Requirements added

| ID | Requirement |
|---|---|
| FR-1110 | The account / balance / movement model MUST be **independent of any source system**; source-specific interpretation MUST be replaceable without model change. |
| FR-1111 | Every migration MUST reconcile to the **source's control totals** per currency, per account, and in aggregate, before cut-over. |
| FR-1112 | An **unmapped or ambiguous field MUST fail the migration**; no default currency, no implicit zero, no silent coercion. |
| FR-1113 | Mapping definitions MUST be **versioned, retained, and attributable** to the migration they produced. |
| FR-1114 | Where the source lacks per-currency accrued interest, the opening figure MUST come from a **declared and disclosed method**, or be zero — never an inference. |
| FR-1115 | A **dry run** MUST be executable per tenant, producing a difference report in parallel-run terms, before any commitment. |

---

## DR-09 — Scope is 2-B: deposits, internal transfers, and outbound payments

| | |
|---|---|
| **Question** | Q-02: is the out-of-scope list right? |
| **Decision** | **Option 2-B.** In scope: accounts (current + savings), ownership and mandates, daily interest accrual, deposits and inbound clearing, internal transfers (own and third-party), **outbound payments with beneficiaries, schedules and bulk**, statements, limits, controls, disputes, migration. Out: **investments, cards, credit**. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Sponsor |

### Recorded conflict with the original brief

The initiating brief named "current / saving … **and investment accounts**". 2-B does not include them. This is recorded as a **deliberate deferral**, not an oversight, because the investment requirements are governed by a different regime (MiFID II cost disclosure, CSDR settlement, no deposit protection) and cannot ride on the deposit model. The investment requirements remain in §6.6.2 of `problem-analysis.md` marked **DEFERRED** — kept as a boundary record and as the specification of the next increment, excluded from acceptance.

### What 2-B makes mandatory that was optional

| Item | Change |
|---|---|
| **Q-36 — push-payment fraud reimbursement** | Now **mandatory** wherever the launch market imposes it. Outbound payments to third parties exist, so the obligation has an object. |
| **Q-15 — status vocabulary** | Must express returned/reversed/traced payments, not just credited deposits. |
| **Q-13 — partner capability** | The partner must be able to **originate** payouts, not merely receive. A deposit-only partner caps the product at 2-A (a check to run against DR-06). |
| **Bulk/batch payments** | Now in scope; corporate and BaaS tenants will expect per-item results (FR-409). |
| **Beneficiary verification / first-time payee controls** | Now in scope; they protect the payment rail, not the deposit side. |

### What 2-B quietly removes or defers

| Item | Effect |
|---|---|
| **Q-24, Q-07** (investment scope, investment structure) | **Deferred**, not open. Remove from the decision list; retain as the next increment's questions. |
| **Q-03 options C and D** (unarranged and arranged overdraft) | **Out of scope** — a credit product. Q-03 reduces to: *zero floor* or *transient negative* only. |
| **Third dispute model (chargebacks)** | Avoided. Q-30 covers deposit errors and pushed payments only. |
| **Deposit-protection disclosure split** | Simplified — no positions to exclude from protection. |
| **Card scheme certification** | Avoided entirely. |

### Boundary that must still be preserved

1. **Account-type taxonomy must admit a non-deposit type later** without invalidating statements, protection reporting, or the balance model. The deferral is a scope decision, not a licence to model "account type" as a closed enum of two.
2. **The debit side of a payment must not assume an overdraft exists** (Q-03): with credit out of scope, an insufficient balance at release must fail cleanly.
3. **Investment data must not be smuggled into the balance model** as an "other" currency balance. That is the specific mistake that makes 2-C expensive later.

### Risks accepted

- **Tenant demand arrives before the increment is built.** Under DR-07 a BaaS tenant can ask for 2-C on day one; the answer is now contractual, not technical.
- **Dormant requirements rot.** Deferred investment requirements need an owner and a review date, or they will be wrong by the time they are built.
- **Partner payout gap discovered late.** If the partner cannot originate payouts, 2-B is not deliverable; this must be verified before the partner contract is signed, not after.

---

## DR-10 — "CNY" means onshore renminbi

| | |
|---|---|
| **Question** | Q-39 / DR-05a: offshore CNH or onshore CNY? |
| **Decision** | **Onshore CNY.** The product's renminbi balance is mainland renminbi, not offshore renminbi. There is no separate CNH balance. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Treasury + Product |
| **Effect** | One of the eight currencies changes *class*, not just *name*. |

### Why this is bigger than a currency code

CNH and CNY share ISO 4217 code **CNY** but are different economic objects: CNH is market-priced and deliverable offshore; CNY is managed by the PBOC, cleared onshore, and subject to capital-account rules. Choosing onshore CNY therefore changes five things at once.

| # | Consequence | What must now be true |
|---|---|---|
| C1 | **Clearing path.** Onshore CNY cannot be cleared offshore. It needs a mainland clearing relationship, a CNY clearing bank, or CIPS participation — **through the partner** (DR-06). | Verify the partner can clear onshore CNY **before** the contract, not after. New assumption A-16 |
| C2 | **Convertibility.** Onshore CNY is not freely convertible. Cross-border conversion is subject to capital-account rules and, in many cases, documentation. | A **restricted currency class** is required: CNY cannot behave like GBP in the conversion rules (FR-217) |
| C3 | **Rate regime.** CNY trades against a managed central parity within a band, not at a market-clearing price. | Q-09's "market + spread" model does not apply to CNY; a reference/parity-based basis is required, and the difference must be disclosed |
| C4 | **Deposit rates.** CNY deposit rates are administratively guided rather than market-set. | The discretionary-rate model (Q-20 option C) may not be available for this currency; promotional pricing may be constrained |
| C5 | **Eligibility.** Who may hold onshore CNY, and for what purpose, is restricted. | Currency eligibility (FR-204) is not merely "product supports CNY" — it needs a customer-eligibility condition, and a refusal reason (FR-307/806) |
| C6 | **Reporting and protection.** Onshore balances may fall under mainland reporting and a different deposit-protection scheme. | Q-29's jurisdiction matrix now includes a market the institution may not be licensed in |

### The requirement this creates

**Currency class (FR-217).** The system must distinguish currencies by *conversion permission*, not just by code:

- **freely convertible** — GBP, EUR, USD, SGD, AUD, HKD, JPY: any balance converts to any other under the normal rules;
- **restricted** — CNY: conversion subject to eligibility, purpose and limits, with conversion refusals explainable and distinct from "insufficient funds".

Without this, the product will promise "convert between any currencies" (FR-205) and then fail selectively on exactly one currency — which is the pattern that generates the worst complaints, because the customer assumes a bug.

### Conflict to resolve explicitly

FR-205 (conversion between balances) and Q-10 (pairs/triangulation) were written assuming all balances are interchangeable. With CNY restricted:

- the **pair list** must record which pairs are unrestricted, restricted, or unsupported;
- the **quote validity** rule (FR-207) needs a CNY variant, because a managed parity does not move intraday the way a market rate does;
- the **disclosure** must state that CNY conversion may be refused for reasons other than balance.

### If this meant "renminbi labelled CNY but held offshore"

That is a different decision with different consequences (offshore clearing, market rate, free convertibility). It would be recorded as a new DR superseding this one. It is materially cheaper to operate and is what most multi-currency accounts do — so if the intent was the *label* rather than the *onshore currency*, say so, because the difference is a mainland clearing relationship and a capital-account regime.

---

## DR-11 — "CNY" means offshore renminbi (CNH)

| | |
|---|---|
| **Question** | Q-39 / DR-05a: offshore CNH or onshore CNY? |
| **Decision** | **Offshore renminbi (CNH).** The product holds renminbi deliverable and cleared **offshore**, priced at market. It is displayed to customers as **CNY**. No onshore renminbi balance exists. |
| **Status** | **Decided** — 2026-11-29. **Supersedes DR-10** (onshore CNY). |
| **Decided by** | Treasury + Product |
| **Note** | Recorded from "use CNN instead", read as **CNH**. CNN is not a currency code. |

### What this reverses, and what it does not

| # | Item | Under DR-10 (CNY) | Now (CNH) |
|---|---|---|---|
| C1 | **Clearing** | Mainland clearing relationship or CIPS | **Offshore clearing** — the normal capability of a multi-currency partner |
| C2 | **Convertibility** | Restricted; capital-account rules | **Freely convertible at market** |
| C3 | **Rate regime** | Managed central parity within a band | Market price; standard spread model applies |
| C4 | **Deposit rates** | Administratively guided | Market-driven; discretionary pricing available |
| C5 | **Eligibility** | Purpose- and residency-restricted | Normal eligibility; no mainland condition |
| C6 | **Reporting/protection** | Possibly mainland scheme | Depends on the booking entity, not the currency |
| — | **FR-217 currency class** | CNY was `restricted` | All eight currencies are now `freely convertible`; the class field is **retained** as a structural guard |

**What does not change:** onshore and offshore renminbi **share ISO 4217 code CNY**. Messages will arrive bearing `CNY` with no indication of which market they settle in. The system must therefore still carry a **market/location marker** on the renminbi balance (offshore vs onshore) even though only one is used, so that:

- an incoming `CNY` credit is never ambiguous about which balance it belongs to;
- a future decision to add onshore renminbi does not require relabelling history;
- statements can disclose which renminbi the customer holds, because their convertibility differs.

This is the same reasoning that justified FR-214 under DR-10 — it survives the reversal, with a narrower purpose: **not to choose between the two markets, but to record which one applies.**

### Consequences accepted

1. **Q-09 simplifies** — CNH is market-priced, so "reference + spread" or "market + spread" both work. The managed-parity special case disappears.
2. **Q-20 simplifies** — market-driven deposit rates return; discretionary pricing is available.
3. **Q-10 simplifies** — CNY becomes an ordinary pair, normally triangulated through USD, and the triangulation must be disclosed.
4. **Eligibility reverts to normal** — no mainland purpose test, so FR-307/806 need no CNY-specific refusal reason.
5. **Product claim becomes honest** — "convert between any of the eight currencies" is true again, which is what FR-205 promises.

### Verification

**A-17 (replaces A-16):** the partner can clear **offshore CNH**. This is materially easier than onshore clearing and is a standard capability of multi-currency partners — but it is still an assumption until confirmed, because a partner that offers only onshore CNY makes the currency undeliverable in this form.

### Residual risk

**R-23:** a customer or a counterparty bank may assume "CNY" means onshore renminbi, and send or expect funds that can only move onshore. The mitigation is disclosure (FR-201b) and the market marker above — not silence.

---

## DR-12 — Accrual is on the daily closing booked balance

| | |
|---|---|
| **Question** | Q-19 |
| **Decision** | Interest accrues on the **closing booked balance** of each currency, **per day**. Tier and minimum-balance tests use the **same basis**. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Finance |
| **Residual** | Day count recorded as **Act/365, with 1/366 in leap years** (permitted by [E1]) — confirm or override |

### Rules that follow from the choice

| # | Rule | Why |
|---|---|---|
| 1 | **The accrual day is the value date, not the booking date.** A credit valued today accrues from today even if it books tomorrow. | With a partner, the value-date gap (FR-311) is routine. Using booking date silently underpays the customer for days the money was already theirs |
| 2 | **A balance created by an inbound credit accrues from that credit's value date** — including on the day it is created. | Otherwise auto-created balances (DR-04) systematically lose their first day of interest |
| 3 | **Same basis for minimum-balance and tier tests** as for the accrual itself. | A different basis for testing minimums is the most common source of unreproducible interest |
| 4 | Zero or negative closing balance accrues nothing (no debit interest until the overdraft module — DR-14). | Consistent with credit being out of scope |
| 5 | A back-dated movement restates the **affected closing balances**, not the whole period. | Keeps FR-603 adjustments proportionate and explainable |

### Consequence to watch

A **closing** balance makes intraday events invisible to interest. A payment that leaves at 09:00 and a deposit that lands at 16:00 both count as if they happened at end of day — which is exactly what makes the figure reproducible from a statement, and equally what makes "why did I earn less this month" a recurring conversation when large amounts sweep out on the last day.

That trade-off is accepted here in exchange for reproducibility (SC-01). It should be disclosed in plain terms, not just described as "calculated daily".

---

## DR-13 — Capitalised monthly; interest is paid into the balance

| | |
|---|---|
| **Question** | Q-21 |
| **Decision** | Accrue **daily**; **capitalise and pay monthly**. Capitalised interest becomes **principal** and accrues thereafter. Compounding therefore happens **monthly**, at capitalisation — not daily. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Finance |
| **Interpretation** | Read as *calculated daily, paid monthly* (option 21-B). If the intent was **daily compounding** (21-D), the APY changes and this entry must be reopened — the difference is small per month but compounds and is visible on an annual illustration |

### Rules that follow

| # | Rule | Why |
|---|---|---|
| 1 | **Capitalisation date** = last calendar day of the month; accrual runs through that day inclusive. | A single, testable date |
| 2 | If the capitalisation date is not a business day, **accrual still ends at month end**; the posting may land on the next business day, and the new principal accrues **from the day after posting**. | Without this, a weekend month-end silently changes the answer |
| 3 | **Payment = capitalisation.** Interest is paid into the balance, not out to a separate account. | "Paid monthly" and "compounded" are the same event here |
| 4 | On the capitalisation day the **new principal does not earn that day's interest**; it starts the next day. | Prevents double-counting the capitalisation day, which is invisible in totals but visible to a customer who recomputes |
| 5 | **Closure before capitalisation**: accrued interest is settled and paid. If any product forfeits it, that forfeiture must be disclosed at opening (per [E2]). | The default must be payment, not forfeiture |
| 6 | Capitalisation is **per currency**: a month-end posts once per balance, never netted. | FR-609 |

### What this makes the APY

Monthly capitalisation of a daily accrual is the standard retail construction, and the APY must be derived from **this** compounding — not from the nominal rate. A rate quoted as "5%" capitalised monthly is not a 5% APY, and the difference must be disclosed wherever the rate is advertised.

---

## DR-14 — Overdraft is a later module; today the floor is zero

| | |
|---|---|
| **Question** | Q-03 (narrowed by DR-09 — credit out of scope) |
| **Decision** | **No overdraft at launch.** A debit balance exists only as a **transient negative** created by a reversed credit, is **disclosed as a debt**, and is recovered from the next credit. An overdraft capability is a **module to be added later**. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Risk |

### The boundary rule (the important part)

**Representable is not the same as permitted.** The balance model must be able to hold a negative amount and explain it, *even though the product currently permits only the transient case* — because a core invariant of the form "a balance is never negative" cannot be relaxed later without changing the same model that statements, limits and interest are built on.

| # | Rule |
|---|---|
| 1 | A **per-currency debit policy** exists as a field, with exactly one value enabled at launch: *transient only*. |
| 2 | Every negative balance carries a **cause** (reversed credit, partner return) and an **age**. An unexplained negative is a defect, not a state. |
| 3 | Release logic treats "insufficient available balance" as **fail**, not as an implicit overdraft. |
| 4 | Nothing in the interest, statement or limit model may **assume** a non-negative balance in a way that cannot be switched off. |
| 5 | The later module adds: debit interest, agreed limits per currency, arrears, statements — **without** changing the account or balance model. |
| 6 | The customer terms **disclose** the transient case and the fact that the balance becomes a debt. |

### Consequence

With no overdraft, **a returned credit after spending is the customer's debt from the moment it happens** — and the only thing standing between that and a complaint is the disclosure in rule 6 plus a clear statement line. This is the case that generates the most anger in retail banking, and it is entirely a communication problem, not a product one.

---

## DR-15 — Day count confirmed: Act/365 fixed

| | |
|---|---|
| **Question** | Q-19a (residual of DR-12) |
| **Decision** | **Act/365, fixed denominator.** Accrual uses 1/365 of the annual rate **in every year, including leap years**. No 1/366 variant. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Finance |
| **Effect** | Closes the residual in DR-12 and overrides its "1/366 in leap years" note |

### The measurable consequence

With a fixed 365 denominator, a leap year accrues **366 days at 1/365**, so a full leap year pays `366/365 ≈ 1.00274` of the nominal annual rate — about **0.27% more interest than a normal year**, for the identical balance.

That is a deliberate, defensible choice (it is the common GBP/deposit convention and it is permitted by [E1]), but it is **visible**: a customer comparing two February statements, or an annual illustration that ignores leap years, will find a discrepancy. The disclosure should say so rather than leave it to be discovered.

If the intent was parity with a nominal rate in every year, the alternative is **Act/366 in leap years** (also permitted), which pays exactly the nominal rate in both. That would be a new DR superseding this one.

### Rules confirmed

| # | Rule |
|---|---|
| 1 | Daily rate = annual rate ÷ **365**, always. |
| 2 | Accrual counts **actual days** in the period, including 29 February. |
| 3 | The **APY disclosure** must reflect this, not assume 365 days per year. |
| 4 | Where a period spans a year boundary, each day is accrued at the same 1/365 rate. |

---

## DR-16 — Rounding happens once, at month-end capitalisation

| | |
|---|---|
| **Question** | Q-23 |
| **Decision** | Accrual carries **full precision** through the month. The amount is rounded **once, to the currency's minor unit, at month-end capitalisation** — the same event that credits it (DR-13). Nothing is rounded daily. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product + Finance |
| **Depends on** | DR-12 (basis), DR-13 (capitalisation), DR-15 (Act/365) |

### Rules that follow

| # | Rule | Why |
|---|---|---|
| 1 | **Round once per balance, per capitalisation** — not per day, not per rate period. | Daily rounding of a small balance loses or gains value every day; over a year the drift is visible and unexplainable |
| 2 | **Closure before month-end is a settlement point**: accrued interest is settled and rounded then. | Otherwise a closed account never gets its final rounding, or gets it twice |
| 3 | **Rounding must work for zero-decimal currencies (JPY).** In JPY the residue is a whole yen, so the same rule produces a proportionally larger adjustment. | FR-206's per-currency minor-unit rule is not cosmetic |
| 4 | **The rounding difference is attributed and reportable** — it is a gain or loss to a named party, never a silent absorb. | BR-05 |
| 5 | **Daily figures shown to a customer are informational and unrounded in computation**, rounded only for display. The credited amount is the authoritative figure. | Prevents the customer reconciling to the wrong number |
| 6 | A **restatement** (Q-22) recomputes unrounded accrual and re-rounds at the next settlement — it does not re-round each past day. | Keeps restatement arithmetic stable |

### The disclosure problem this creates

With month-end rounding, **the sum of the daily accrued figures will not equal the credited interest**. The gap is small (sub-minor-unit per day) but it is exactly the kind of gap a determined customer finds and cannot explain — and in JPY, where the minor unit is a whole yen, it is larger.

The statement must therefore show **accrued (unrounded) and credited (rounded)** as distinct figures, with the difference stated, rather than presenting one number that implies the other.

### Interaction with the rest of the interest model

| Decision | Interaction |
|---|---|
| DR-12 (closing balance, value-dated) | Unrounded accrual per day is summed across the month; a mid-month back-dated movement restates only the affected days' unrounded amounts |
| DR-13 (monthly capitalisation) | Rounding and crediting are the **same event** — there is no separate "rounding day" to explain |
| DR-15 (Act/365 fixed) | The 1/365 daily rate yields long decimals; carrying them is what makes month-end rounding coherent |

---

## DR-17 — Connectivity comes from a vendor; clearing and settlement do not

| | |
|---|---|
| **Question** | Corrects DR-06's participant model |
| **Decision** | Payments are sent and received over **schemes** (SWIFT, FPS and the equivalents for the other currencies) reached through a **vendor for connectivity** — not through a partner who clears on the institution's behalf. The eight-currency set from DR-05/DR-06 stands. |
| **Status** | **Decided** — 2026-11-29. **Partially supersedes DR-06** (the participant-model half only; the currency set and the removal of NZD are unaffected). |
| **Decided by** | Sponsor + Treasury |

### Why the distinction is not terminology

A vendor supplies a **pipe**. It does not become the payer's bank, it does not absorb returns, and it does not own the customer relationship. That reverses several conclusions drawn from DR-06 — and it exposes something the word "partner" was hiding: **three layers were being treated as one.**

| Layer | What it is | Who must provide it | Answered by "vendor"? |
|---|---|---|---|
| **1. Messaging / connectivity** | The pipe that carries the instruction (SWIFT messaging, FPS connection, scheme gateway) | A vendor | **Yes** |
| **2. Clearing and settlement** | The scheme's rules and the actual movement of value between institutions | **Scheme membership or a sponsor** — this is the institution's own obligation | **No** |
| **3. Funding and liquidity** | The accounts the value moves through — nostros, central-bank settlement accounts, prefunding | **Correspondent banks and treasury operations** | **No** |

SWIFT is the sharpest illustration: it is a **messaging network**. It carries the instruction; correspondent banks move the money. "We use SWIFT" therefore answers layer 1 and leaves layers 2 and 3 entirely open.

### What changes from DR-06

| # | Was (DR-06) | Now (DR-17) |
|---|---|---|
| C1 | Finality "derivative" — the partner declares it | Finality is **the scheme's**, and the institution is **directly accountable to scheme rules** |
| C2 | Cut-offs and coverage inherited from the partner | Cut-offs are the **published scheme cut-offs**, known in advance — not a commercial arrangement |
| C3 | SLAs capped by the partner | Capped by the **vendor's availability** and the **scheme's operating windows**, which are different constraints |
| C4 | Double screening with the partner | **Screening is the institution's obligation.** A vendor may supply tooling or a screening service; liability does not move |
| C5 | Partner fees passed through | **Vendor fees + correspondent fees + scheme fees**, all of which must collapse into one customer-visible price |
| C6 | Partner concentration risk | **Three separate concentrations**: vendor, correspondent, and scheme membership |

### What this reopens

| # | Consequence | What must now be answered |
|---|---|---|
| 1 | **Scheme access per currency** is unresolved for all eight. FPS needs GBP settlement; SEPA needs a CSM and euro settlement; USD needs Fedwire/CHIPS reach; HKD, SGD, JPY, AUD and CNH each have their own scheme and membership rules. | Whether the institution is a **direct participant**, uses a **sponsor**, or reaches the scheme **indirectly through a correspondent** — per currency. New assumption **A-18** |
| 2 | **Nostro and prefunding** now sit inside scope as a requirement, not an implementation detail: value cannot move without funded accounts in each currency. | Who funds, how often, and what happens when a nostro is short. Feeds Q-35 and Treasury's role |
| 3 | **Returns and recalls are governed by scheme rules**, not a commercial agreement — so the timelines in Q-30 and Q-36 must be derived from each scheme's rulebook, not negotiated | Per-currency return windows |
| 4 | **Who is the legal payment service provider per tenant?** Under DR-07's BaaS mode, the platform may run the technology while the tenant (or a sponsor bank) holds the licence and scheme membership. | **Q-41 (new)**: the PSP and scheme participant per tenant. This decides who screens, who bears returns, and who is named in the disclosure |

### What survives unchanged

- The **eight-currency set** and the removal of NZD (DR-05/DR-06).
- **Per-currency value dates and cut-offs** — now sourced from scheme rulebooks rather than a partner's schedule, but the requirement (FR-311, FR-403) is identical.
- **Offshore CNH** (DR-11) — but the clearing route must now be verified as a scheme access question, not a partner capability.
- The **customer-facing disclosure** obligations, which were always the institution's.

### Effect on requirements

FR-416–FR-420 are rewritten in `problem-analysis.md`: the traceability target becomes the **scheme status** rather than a partner status, screening ownership becomes explicit and singular, and the dependency being declared is vendor + correspondent + scheme rather than a single partner.

---

## DR-18 — Funding sits with partner (correspondent) banks

| | |
|---|---|
| **Question** | Layer 3 of DR-17: where the money actually sits |
| **Decision** | Each currency is funded through **partner banks holding nostro accounts**. The vendor carries messages; schemes clear and settle; the partner banks hold the liquidity. |
| **Status** | **Decided** — 2026-11-29. Completes DR-17's three layers. |
| **Decided by** | Treasury |

### The model, complete

| Layer | Provider |
|---|---|
| Messaging / connectivity | Vendor |
| Clearing and settlement | Scheme membership or sponsor |
| **Funding / liquidity** | **Partner (correspondent) banks — nostro accounts per currency** |

### Four consequences that reach into the product

| # | Consequence | What must now be true |
|---|---|---|
| 1 | **The effective cut-off is the earliest binding constraint** — not the scheme's published cut-off, and not the vendor's. A correspondent that stops processing at 16:00 makes the customer's real cut-off 16:00, whatever the scheme allows until 17:30. | FR-421: the customer is told the **effective** cut-off, and it is computed as the minimum across vendor, scheme and correspondent — per currency |
| 2 | **A nostro shortfall is a customer-visible event.** If a payment is submitted and the currency is unfunded, the outcome is either a refusal before submission or a failure after — and those are different states. | FR-422: shortfall behaviour is defined per currency; a payment is never submitted if funding cannot be confirmed, unless the product explicitly accepts post-funding |
| 3 | **The nostro statement per currency is a control total.** It is the only independent check that what left the bank equals what the scheme received. | FR-423: reconciliation against nostro statements is mandatory, per currency, and feeds FR-906 |
| 4 | **Partner banks screen and can stop payments.** Their block is a hard stop that cannot be overridden — different from our own screening refusal, and different again from a scheme rejection. | FR-418 extended: three distinct refusal origins, three distinct reasons |

### What this fixes, and what it leaves open

**Fixed:** *where* liquidity sits, and therefore what the reconciliation boundary is and why cut-offs can be earlier than published.

**Still open (inside Q-40):** *which* partner bank per currency, whether one bank covers several currencies, and whether instant schemes require **prefunding** — which decides whether an instant payment is possible outside the partner's operating hours. Prefunding is a product constraint disguised as a treasury one.

### Risk this concentrates

| Risk | Why |
|---|---|
| **De-risking** | A partner bank can exit a currency with little notice. The currency does not degrade; it stops. |
| **Single point of liquidity** | One partner across several currencies means one credit decision governs several products |
| **Cut-off opacity** | The published scheme cut-off and the real one differ, and only the operations team knows by how much |

Mitigation the requirements can enforce: a **declared fallback partner per major currency** (A-19), and the effective cut-off being computed rather than copied.

---

## DR-19 — Three customer-facing states: Pending, Completed, Failed

| | |
|---|---|
| **Question** | Q-15 |
| **Decision** | The customer sees **three** payment states — **Pending**, **Completed**, **Failed** — with a mandatory reason on Failed. Returns, recalls and scheme rejections are modelled as **separate events attached to a payment**, never as statuses. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Product |
| **Note on interpretation** | Read as the common triple **Pending / Completed / Failed**. A literal "sent / processing / done" triple has **no failure state**, which would make a rejected payment invisible to the customer — recorded here so the difference is deliberate, not accidental |

### Why the failure state is the load-bearing one

A three-state model is only coherent if one of the three can express refusal. Without it, a payment rejected by our screening, by the funding partner, or by the scheme has nowhere to live — and the alternatives are both bad: show it as Completed (a lie), or never show it at all (the customer assumes it went).

So the triple is **Pending → Completed** *or* **Pending → Failed**, and every Failed carries a reason the customer can read.

### What this deliberately does not model

| Case | Not a status — becomes | Consequence |
|---|---|---|
| **Returned after settlement** | A **new credit movement** on the account, linked to the original payment | A Completed payment can still come back. The customer learns it from the balance and an entry, not from the payment's status |
| **Recall requested** | A **case record** attached to a Completed payment | Its outcome may never resolve; a status would imply progress that does not exist |
| **Vendor outage / status unknown** | **Pending**, with wording that says we are checking | The customer must not be offered "resend" while Pending — otherwise the outage becomes a duplicate |
| **Scheme rejection before settlement** | **Failed** with the scheme's reason | Distinct from our own refusal by the reason code, not by the state |

### Rules this requires

| # | Rule |
|---|---|
| 1 | **Reason codes are mandatory on Failed**, and must be customer-readable — the three refusal origins (ours, funding partner, scheme) are distinguished by reason, not by state |
| 2 | **Every state carries a time**: Pending has an expected-by; Failed has a timestamp; Completed is final but not irreversible |
| 3 | **Returns create new movements**, so the account history — not the payment status — is the authoritative record of reversals |
| 4 | **A Completed payment is never silently reversed**: the return posts a visible credit with a reason and a link to the original |
| 5 | Scheme codes are still retained internally with a declared mapping to the three states; **an unmapped code raises an alarm**, it does not default to Pending |

### Consequence for the success criteria

SC-02 as written in v0.2 ("zero instances of completed later becoming a debit without prior pending/reversal communication") **cannot be satisfied by a three-state model** — completion is not finality. It must be restated as: *a return is communicated as a distinct event with a reason, on the day it is received, and is traceable to the original payment.* That is achievable and testable; the original wording is not.

### Accepted risk

R-24: **the three states under-describe the money.** "Pending" covers accepted-but-not-settled, vendor-unknown, and awaiting-scheme — three situations with different customer actions. The mitigation is wording per situation and a case record behind the state, not more states. If support starts being unable to tell these apart, that is the signal to revisit this decision, not to patch the labels.

---

## DR-20 — Scale by sharding, keyed on tenant (with per-account in-shard partitioning)

| | |
|---|---|
| **Question** | Is sharding adopted for scalability, and on what key? |
| **Decision** | **Two-level sharding is adopted:** (1) **Physical DB clusters are sharded by `tenant_key`** (each tenant is expected to use a separate PostgreSQL cluster via `ShardRouter`), keeping a tenant's accounts, balances, movements, limits, funding positions, and configuration in one shard; (2) **Within each shard**, high-volume append-only tables (`event_outbox`) are natively partitioned by `HASH (account_id)` across 16 leaf partitions (`0007_shard_partitioning.sql`); (3) **Processing is sharded per tenant/shard** via per-shard Pulsar command topics (`{PULSAR_COMMAND_TOPIC_PREFIX}-{shard_id}`, `Key_Shared` keyed by `{tenant_key}:{account_id}`), per-shard Pulsar command consumers, per-shard `scheduler` workers, and per-shard `outbox_relay` workers. |
| **Status** | **Decided** — 2026-12-23 (confirmed & implemented; TQ-08 resolved to dedicated DB cluster per tenant by default; TQ-09/TQ-10 remain bounded by TR-17/TR-18) |
| **Decided by** | Architecture + Product |

### Why tenant is the right key, and account or customer is not

The shard key decides which operations are cheap and which become distributed problems. In this domain the answer is unusually clear-cut.

| Operation | Frequency | Shard-by-tenant | Shard-by-account or customer |
|---|---|---|---|
| **Internal transfer** (FR-501) | Highest-volume multi-row write | **One shard** — both accounts belong to the tenant | **Cross-shard almost always** — distributed transaction in the hottest path |
| **Limit checks** (FR-803/804) | Every payment | Local to the tenant | Cross-shard aggregation before every release |
| **Consolidated statement** (FR-210) | Periodic | Local | Cross-shard read |
| **Interest capitalisation** (FR-608) | Monthly burst | Parallel across shards — **sharding helps** | Parallel |
| **Residency** (TR-07) | Every record | Maps 1:1 to a shard | Needs a second dimension |
| **Protection reporting** (SC-11) | Periodic | Cross-shard, batch | Cross-shard, batch |

Sharding on account or customer would put a distributed transaction in the highest-volume path in the system. Sharding on tenant moves that to a small, explicit, exceptional case.

### The constraint that follows, stated as a prohibition

**No distributed transactions in the payment path.** If a design requires two-phase commit to move money between accounts, the shard key is wrong — not the write path. Two-phase commit across shards buys correctness at the cost of a blocking coordinator, prepared transactions, and a failover story that cannot honestly promise 99.99%.

### Consequences

| # | Consequence | What must be true |
|---|---|---|
| C1 | **Cross-tenant value movement is not a transfer — it is a payment between two legal entities**, with a hand-over point, a status, and reconciliation on both sides. | Q-41 becomes load-bearing: the entities must exist before the movement can be modelled |
| C2 | **Platform-level figures** — total deposits, FX position, protection reporting, regulatory returns — need a reporting path that does not join across shards transactionally. | A reporting boundary is a requirement, not a reporting convenience |
| C3 | **Tenant sizing is uneven.** One large tenant needs a dedicated shard; many small tenants share pooled shards. | TQ-08: pooling policy, and the noise/isolation trade-off it creates (SC-16 still applies) |
| C4 | **Moving a tenant between shards is a migration**, not a maintenance task. | It reuses P11 outright: dry run, control totals, parallel-run tolerance, evidenced cut-over (FR-1111, FR-1107, FR-1115) |
| C5 | **Event partitioning and database sharding need not align.** Events remain ordered per account (TR-09); a consumer that assumes one partition equals one shard will be wrong. | Documented explicitly in the event contract (TR-10) |
| C6 | **Failure domains multiply.** More shards mean more instances, more failovers, more patching — and a smaller blast radius per failure. | 99.99% is measured per shard and reported per tenant, not averaged across the estate |

### Risks this creates

| ID | Risk |
|---|---|
| R-25 | **Hot shard** — one tenant's volume degrades its own service and, if pooled, its neighbours' |
| R-26 | **Operational multiplication** — every shard is another database to patch, back up, rehearse failover on, and prove residency for |
| R-27 | **Re-sharding cost** — a tenant move is a controlled migration with customer-visible risk; doing it frequently is a sign the sizing policy is wrong |

### Interaction with existing decisions

| Decision | Effect |
|---|---|
| TR-07 (residency) | Shard-per-tenant is the only topology in which residency is enforceable without a second key |
| TR-08 (event/state consistency) | Same-shard commit makes the pairing achievable without distributed coordination |
| DR-07 (three modes) | A new BaaS tenant is a new shard — onboarding and provisioning become the same operation |
| P11 (migration) | Tenant provisioning, tenant move, and book migration are the same machinery |

---

## DR-21 — Money movement is message-driven

| | |
|---|---|
| **Question** | How do deposits, payments and transfers enter and move through the system? |
| **Decision** | All three are **message-driven**: an instruction is published as a **command**, processed asynchronously, and results in **one committed movement plus one published event**. The API is the submission surface, not the execution path. |
| **Status** | **Decided** — 2026-11-29 |
| **Decided by** | Architecture |
| **Depends on** | TR-06 (events), DR-19 (three states), DR-20 (shard by tenant) |

### What this makes structurally correct

DR-19 chose three customer states and returns-as-events **before** this was decided. Message-driven processing makes that choice the natural one rather than a compromise: an accepted instruction is genuinely *Pending* until a consumer has processed it. The two decisions reinforce each other.

### Seven constraints that must accompany it

| # | Constraint | Why it fails otherwise |
|---|---|---|
| 1 | **One commercial intent = one message = one atomic transaction.** An internal transfer must debit and credit in a single shard-local transaction, not as two messages. | Two messages make it a saga, which breaks FR-505 (atomic in customer-visible terms): the customer can observe a debit with no credit |
| 2 | **Commands and events are different things.** Commands request; events record. A command topic must never be replayed into execution, and an event topic must be freely replayable. | Replaying commands is a double-spend. This is the single most dangerous confusion in an event-driven core |
| 3 | **Every command carries an idempotency key**, and a duplicate returns the original outcome rather than re-executing. | At-least-once delivery is the norm; without this, retries move money twice (FR-411, NFR-07) |
| 4 | **Submission places a reservation/hold.** The balance and limit checks that protect against over-commitment must bind at submission, not only at processing. | Between submission and processing the customer could otherwise commit the same funds twice, and both would pass validation |
| 5 | **Ordering is guaranteed per account and per limit-holder.** | Two concurrent debits on one balance, or two payments against one customer limit, can both pass a check and both execute |
| 6 | **A stuck message is visible and aged — never silently dropped.** Exhausted retries and dead-letters land in a suspense state that operations must clear, with an age. | Money in limbo with nobody watching is the worst failure mode in this architecture |
| 7 | **Physical channels emit the same message shape.** Cash and cheque deposits are physical events that must become messages at the boundary, not a separate path with its own rules. | Otherwise "all message-driven" is true of the easy 80% and false for the hardest cases |

### The conflict this creates with DR-19, and how it resolves

Asynchronous processing means "Pending" now covers **two different internal stages**: accepted-but-unprocessed, and processed-but-awaiting-scheme. DR-19 allows only three customer states.

Resolution: **keep the three customer states** (DR-19 stands) and expose the internal stage to **staff only**, with the customer seeing wording that differs by situation. That is consistent with R-24's mitigation — the state is a label, the case record carries the truth — but it makes the case record mandatory rather than optional.

### Latency budget

Message-driven processing adds queueing latency to every payment. On an instant rail the whole budget is measured in seconds, so **queueing time counts against the rail's deadline**, not against a separate internal target. A currency whose queueing budget exceeds its rail's window cannot honestly be called instant (FR-420).

### Requirement added

**TR-19:** the API returns an **acknowledgement with a status handle** immediately; the outcome is an event. A synchronous API response must never imply settlement, and must not block until processing completes.

---

## DR-22 — Event transport: transactional outbox with a pluggable publisher

| | |
|---|---|
| **Question** | How do sub-ledger movements reach the downstream General Ledger consumer — embed a messaging client in the ledger core, or keep recording in-transaction and make publishing a deployment concern? |
| **Decision** | **Transactional outbox with a publish seam.** Every `movements` write and state flip records its event inside the same ACID transaction (`event_outbox`); `publish_pending` drains unpublished rows in `seq` order behind an `EventPublisher` trait; the skeleton ships `RecordingPublisher`, and a deployment-layer Pulsar relay implements the trait, keying messages by `(tenant_key, account_id)`. No messaging client crate in the ledger core. |
| **Status** | **Decided** — 2026-12-13 |
| **Decided by** | Engineering (WS 2.6 remediation, decision (a)) |
| **Supersedes** | — |

### What is now true

- **TR-08 is enforced, not hoped for**: a committed movement cannot be missing from the event stream, and no event exists for a movement that did not commit — both sides live in one transaction. `detect_divergence` is the reconciliation surface: zero on both sides is the normal state.
- **TR-09 ordering**: `seq` is the per-account order; the relay's partition key `(tenant_key, account_id)` carries it across the partition.
- **At-least-once publishing**: a crash between publishing and marking re-offers the row; the GL consumer deduplicates on `event_id`.
- **TR-10 governance**: catalogue v1 — `event_type` is the movement's channel; every payload carries the canonical accounting attributes with its `schema_version`.

---

## Open Round-1 decisions

| Q | Question | Blocks |
|---|---|---|
| Q-01 | New bank / replacement / product line / BaaS / merger — and is there data to migrate? | History, cut-over, FR-706 scope |
| Q-02 | Deposits only / +payments / +investments / +cards & credit? | Whole scope |
| Q-13 | Which rails and currencies at launch? | Status model, cut-offs, fees, reconciliation |
| ~~Q-08a~~ | ~~Receiving details per currency balance?~~ **DECIDED — DR-03: no per-currency details; currency resolved from the message (explicit, else rail-implied, else reject).** | FR-201a revised |
| ~~Q-08b~~ | ~~Inbound credit in a currency not held?~~ **DECIDED — DR-04: auto-create the balance for a product-eligible currency; suspense otherwise.** | FR-207b final |

---

## DR-23 — Migrations are opt-in at server start

| | |
|---|---|
| **Question** | Should every server replica apply `backend/migrations/` at boot, or should migration be a dedicated operation? |
| **Decision** | **Opt-in.** `RUN_MIGRATIONS` defaults to `false`; production runs `make migrate` (or `cargo sqlx migrate run`) as a dedicated, single-instance job before rolling new binaries. A non-loopback listener without `AUTH_HMAC_SECRET` also refuses to start (fail-closed auth). |
| **Status** | **Decided** — 2026-12-20 |
| **Decided by** | Engineering (S1, S9) |
| **Supersedes** | — |

### What is now true

- Replicas never race DDL at boot; a rolling deploy cannot execute migrations twice.
- `readyz` verifies the schema is migrated (`to_regclass('movements')`) and returns 503 otherwise, so an unmigrated database never receives traffic.
- Local development works out of the box: the default listen address is loopback (`127.0.0.1:3000`), so the auth guard does not fire without a secret.

---

## DR-24 — Tenant FX pricing bounds

| | |
|---|---|
| **Question** | Should a caller be able to set the conversion spread and quote TTL, or should those be tenant-configured? |
| **Decision** | **Tenant-configured bounds.** `fx_pricing_policies` (migration 0004) carries per-tenant `min_spread` and `max_ttl_seconds`; `quote_conversion` refuses out-of-range requests. Absent a policy row, legacy behaviour holds (caller-supplied values honoured), so existing tenants are not broken. |
| **Status** | **Decided** — 2026-12-20 |
| **Decided by** | Engineering (R10) |
| **Supersedes** | — |

### What is now true

- A caller cannot give themselves a zero spread or a 24-hour locked rate when a policy exists.
- `set_fx_pricing_policy` writes the policy and its audit row in one transaction (R4 pattern).

---

## DR-25 — API surface and step-up matrix

| | |
|---|---|
| **Question** | Which capabilities belong on the `/v1` HTTP surface, and which endpoints require step-up authentication? |
| **Decision** | **Customer-facing and lifecycle operations on `/v1`; operator tools Rust-API-only.** `/v1` covers account opening, balances, audit trail, statements, deposits, beneficiaries, payments (submit/scheme-status/status/return), batches, schedules, freeze/hold release, interest, closure, conversions, transfers, limits, fee policies, change authority, disputes, reimbursement, and migration (receive/stage/dry-run/commit). All keyed commands accept the `Idempotency-Key` header (body field is the fallback). Mandate/approval rails, fraud-setting administration, dispute investigation, dormancy scans, fee sweeps, statement search/export, reconciliation breaks, and shadow settlements are operator tools invoked from the worker/binary, not customer-facing endpoints. **Step-up required for**: beneficiary creation, fraud-hold release, limit/fee-policy changes, change approvals, reimbursement decisions, migration commit, migration exception declaration. **Step-up not required for**: freeze/close/transfer/conversion (authority/mandate rails govern those); migration staging is retryable and non-destructive (the batch can be corrected or abandoned), so it does not require step-up — only `commit` (which moves money) does. |
| **Status** | **Decided** — 2026-12-20 |
| **Decided by** | Engineering (R11, S13) |
| **Supersedes** | — |

### What is now true

- The HTTP surface is complete for the customer lifecycle; the operator surface is documented as Rust-API-only.
- The step-up matrix is a conscious, documented decision — not an accident of which endpoints happened to call `require_step_up`.
