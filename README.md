# core-banking

Problem analysis, requirements baseline, and decision record for a new core banking
capability: accounts, deposits, outbound payments via a clearing partner, transfers,
and multi-currency balances inside a single account — with current and savings
(daily interest accrual) account types across eight currencies.

| File | What it is |
|---|---|
| [`SALES.md`](./SALES.md) | **Sales overview** — capability tour, differentiators, measured quality evidence, platform shape, plus Appendix A: functional deep-dive of enforced behaviour |
| [`CHECKPOINT.md`](./CHECKPOINT.md) | **Status snapshot** — what is decided, what is open, what to verify |
| [`problem-analysis.md`](./problem-analysis.md) | **v0.3** — requirements baseline, reassessed against decisions DR-01…DR-19 |
| [`technical-requirements.md`](./technical-requirements.md) | **v0.1** — cloud, API-first, 99.99%, ACID + events; and the tensions they create |
| [`open-questions-options.md`](./open-questions-options.md) | Options analysis for each open question, with external evidence and least-regret defaults |
| [`decisions.md`](./decisions.md) | Append-only decision log: what was decided, why, and what it forces |
| [`decisions-to-make.md`](./decisions-to-make.md) | Working checklist of the decisions still outstanding, with sign-off rules |

Nothing here prescribes an implementation. The documents state **what** must be solved
and **why**, and record what has been decided so far.

## Decided so far

| Decision | Subject |
|---|---|
| DR-01 | One account identity, N per-currency balances |
| DR-02 | Same-beneficial-owner: KYC graph + registry, fail-closed |
| DR-03 | No per-currency receiving details; currency resolved from the message |
| DR-04 | A credit in a product-eligible currency auto-creates the balance |
| DR-05 / DR-06 | Eight currencies; clearing via a partner; NZD removed |
| DR-07 | Three modes (new bank, replacement, BaaS) and full-continuity migration |
| DR-08 | Source-agnostic migration; conventions standardised at the seam |
| DR-09 | Scope 2-B: no investments, cards or credit |
| DR-10 | ~~"CNY" means onshore renminbi~~ — **superseded by DR-11** |
| DR-11 | "CNY" means offshore renminbi (CNH), displayed as CNY |
| DR-12 | Accrual on the daily closing booked balance, value-dated |
| DR-13 | Capitalised monthly; interest paid into the balance; APY from monthly compounding |
| DR-14 | Zero floor + transient negative; overdraft is a later module |
| DR-15 | Act/365 fixed — 1/365 in every year, including leap years |
| DR-16 | Rounding once, at month-end capitalisation |
| DR-17 | Vendor for connectivity; clearing, settlement and funding stay ours (supersedes DR-06's participant half) |
| DR-18 | Funding held with partner (correspondent) banks; effective cut-off is the earliest binding constraint |
| DR-19 | Three customer states — Pending / Completed / Failed; returns are events, not statuses |
| DR-20 *(provisional)* | Shard the database, keyed on tenant; no distributed transactions in the payment path |
| DR-21 | Money movement is message-driven: commands in, one atomic movement + one event out |

## Stability condition

**No blocking questions remain.** The set is stable subject to three verifications, each of
which can remove a currency if it fails:

- **A-09** scheme access per currency (direct / sponsor / correspondent)
- **A-16** offshore CNH clearing
- **A-17** a funding partner per currency, with a fallback for the majors

All interest questions are closed: basis (DR-12), day count (DR-15), capitalisation
(DR-13), rounding (DR-16).
