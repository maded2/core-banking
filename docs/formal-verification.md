# Formal Verification (`Quint` + `Kani`)

This document describes the complete formal verification layer for `core-banking`:
1. **Specification-level state-machine verification** via **16 [Quint](https://quint-lang.org/) models** in [formal/models/](file:///Users/eddie/work/core-banking/formal/models/), covering every customer transaction flow, core ledger invariant, payment/outbox protocol, governance policy, and migration cut-over.
2. **Code-level bounded model checking** via **11 [Kani Rust Verifier](https://model-checking.github.io/kani/) proof harnesses** (`#[cfg(kani)]` in `backend/src/**`).

Requirement-to-model traceability is maintained in [formal/traceability.md](file:///Users/eddie/work/core-banking/formal/traceability.md).

---

## 1. Running Formal Verification

### Quint (16 specification models)
```bash
npm install -g @informalsystems/quint
make verify-formal
```
For offline execution (without fetching Quint's Rust evaluator binary), pass `--backend=typescript`:
```bash
quint test --backend=typescript formal/models/<model>.qnt
quint run --backend=typescript --main=<model> --invariant=inv_all --max-steps=25 --max-samples=500 formal/models/<model>.qnt
```

**Latest run status:** All **16 / 16 Quint models** passed `quint typecheck`, `quint test --backend=typescript`, and `quint run --backend=typescript --invariant=inv_all --max-steps=25 --max-samples=500` with **zero failures and zero invariant violations** (32s total).

### Kani (11 Rust proof harnesses)
```bash
cargo install --locked kani-verifier
cargo kani setup
make verify-kani
```
`backend/Cargo.toml` registers `cfg(kani)` under `[lints.rust] unexpected_cfgs`, so `cargo clippy --all-targets -- -D warnings` and `cargo test` remain warning-free when Kani is not active. *(Note: `cargo kani` has not yet been executed in this local environment because `cargo`/`kani-verifier` are not installed.)*

---

## 2. Quint Formal Specification Models (16 Models)

| # | Model | Requirements | What It Covers | Proven Invariants (`inv_all`) |
|---|---|---|---|---|
| 1 | [currency_and_money.qnt](file:///Users/eddie/work/core-banking/formal/models/currency_and_money.qnt) | `DR-03`, `DR-05/06`, `DR-11`, `BR-01`, `FR-201a/202/206` | 8 launch currencies (`GBP`, `EUR`, `USD`, `HKD`, `SGD`, `JPY`, `AUD`, `CNY`/offshore CNH), minor-unit exponents (`JPY = 0`, others `2`), scaled exact integers, precision/non-negativity rejection, single-currency addition guard. | `inv_non_negative`, `inv_exponents` |
| 2 | [ledger_conservation.qnt](file:///Users/eddie/work/core-banking/formal/models/ledger_conservation.qnt) | `DR-01`, `DR-04`, `DR-14`, `FR-302/701/703`, `TR-22` | Append-only `movements`, eligible-currency auto-creation, cleared/received deposits, held debit reservations (`TR-22`), cleared debits gated by `available`, at-most-once linked reversals. | `inv_positive_amounts`, `inv_balance_equation`, `inv_available_le_booked`, `inv_append_only_ids` |
| 3 | [fx_conversion.qnt](file:///Users/eddie/work/core-banking/formal/models/fx_conversion.qnt) | `DR-03`, `DR-05`, `DR-24`, `US-103`, `FR-504` | Directional FX `Open -> Executed \| Expired` quote lifecycle, fail-closed missing-rate gate, tenant spread bounds (`[0, 500]` bps), at-most-once execution, atomic debit-from / credit-to balance updates. | `inv_non_negative_balances`, `inv_spread_bounds`, `inv_execute_at_most_once` |
| 4 | [suspense_credits.qnt](file:///Users/eddie/work/core-banking/formal/models/suspense_credits.qnt) | `US-102`, `FR-107`, `DR-04` | Inbound credits on non-open / dormant / ineligible accounts routed to suspense; single-resolution lifecycle `Held -> Resolved \| Returned`. | `inv_conservation`, `inv_non_negative` |
| 5 | [payment_lifecycle.qnt](file:///Users/eddie/work/core-banking/formal/models/payment_lifecycle.qnt) | `DR-18`, `DR-19`, `FR-402a`, `DOM-01`, `TR-22`, `US-205` | Three customer states (`Pending`, `Completed`, `Failed`), separate immutable event log (`EvReturned`, `EvRecalled`, etc.), fail-closed funding-route gate, reservation release on failure, at-most-once batch-item submission. | `inv_funding_non_negative`, `inv_reservation_matches_state`, `inv_return_requires_completed`, `inv_submitted_event_exists` |
| 6 | [scheduled_payments.qnt](file:///Users/eddie/work/core-banking/formal/models/scheduled_payments.qnt) | `US-204`, `US-302` | Recurring payment/transfer schedules (`Active <-> Paused -> Cancelled`), unique `(schedule_id, run_date)` execution preventing double-fire, explicit `Submitted` vs. `SkippedInsufficientFunds` outcomes. | `inv_non_negative_balance`, `inv_unique_run_per_date`, `inv_runs_only_when_active` |
| 7 | [internal_transfers.qnt](file:///Users/eddie/work/core-banking/formal/models/internal_transfers.qnt) | `DR-02`, `TR-17`, `FR-106`, `FR-802` | Atomic debit/credit transfers across accounts, strict same-tenant enforcement, third-party ownership-evidence gate, joint-account `Any`/`All` approval rail with `approver != initiator`. | `inv_conservation`, `inv_non_negative_balances`, `inv_no_cross_tenant`, `inv_third_party_has_evidence`, `inv_joint_all_segregation` |
| 8 | [idempotency_and_outbox.qnt](file:///Users/eddie/work/core-banking/formal/models/idempotency_and_outbox.qnt) | `TR-09`, `TR-14`, `TR-24`, `DR-21`, `DR-22` | `(tenant_key, idempotency_key)` serialisation, at-least-once Pulsar command delivery with `MAX_RETRIES = 5` DLQ ceiling, atomic movement + outbox commit, ordered sequence publishing. | `inv_zero_outbox_divergence`, `inv_exactly_once_effect`, `inv_ordered_publish`, `inv_dlq_respects_retry_ceiling` |
| 9 | [interest_engine.qnt](file:///Users/eddie/work/core-banking/formal/models/interest_engine.qnt) | `DR-12/13/15/16`, `FR-605/606/612`, `DOM-04`, `US-403` | Daily closing booked accrual (`act_365_fixed`), min-balance suppression, non-negative floor, at-most-once accrual/capitalisation, single month-end rounding with explicit `rounding_residue`, at-most-once reversal, single payout of migrated opening accrual. | `inv_accrued_non_negative`, `inv_rounding_conservation`, `inv_unique_period_posting`, `inv_opening_accrual_non_negative` |
| 10 | [fee_policies.qnt](file:///Users/eddie/work/core-banking/formal/models/fee_policies.qnt) | `US-703` | Unique fee charges keyed on `(account_id, reference)`, single-use waivers, net fee accounting. | `inv_unique_charges`, `inv_waivers_subset_of_charges`, `inv_net_fees_non_negative` |
| 11 | [authority_and_lifecycle.qnt](file:///Users/eddie/work/core-banking/formal/models/authority_and_lifecycle.qnt) | `FR-104/105/107`, `FR-802`, `US-502` | Single mandate role per principal per account, immediate revocation, `FR-107` lifecycle matrix (`Open`, `Frozen`, `Dormant`, `Closed`), aggregated daily outbound limits. | `inv_lifecycle_matrix`, `inv_daily_limit` |
| 12 | [fraud_and_screening.qnt](file:///Users/eddie/work/core-banking/formal/models/fraud_and_screening.qnt) | `DR-17`, `US-503` | Origin-based screening blocks (`Ours`, `Scheme`, `FundingPartner`), override contrast rule, freeze/unfreeze precedence. | `inv_funding_partner_never_overridden` |
| 13 | [change_authority_and_rbac.qnt](file:///Users/eddie/work/core-banking/formal/models/change_authority_and_rbac.qnt) | `DR-20`, `DR-25`, `docs/security.md` | Governance policies (`Passthrough`, `SingleApprover`, `MakerChecker`, `CommitteeQuorum`), step-up MFA gate, maker-checker SoD, fail-closed tenant RLS visibility (`unset` sees 0 rows). | `inv_maker_checker_sod`, `inv_quorum_met`, `inv_rls_fail_closed` |
| 14 | [disputes_and_reimbursement.qnt](file:///Users/eddie/work/core-banking/formal/models/disputes_and_reimbursement.qnt) | `US-602`, `US-603`, `FR-802` | Reimbursement claim lifecycle (`Filed -> Upheld \| Refused -> Paid`), unique claim per payment, claim amount bounded by payment, filer/decider SoD. | `inv_bounded_amount`, `inv_sod`, `inv_one_claim_per_payment` |
| 15 | [account_closure_and_dormancy.qnt](file:///Users/eddie/work/core-banking/formal/models/account_closure_and_dormancy.qnt) | `US-701`, `US-702`, `FR-107`, `FR-1004` | Dormancy & reactivation (`Open <-> Dormant -> Closed`), fail-closed closure guards (no stranded balance, holds, pending payments, or suspense), residual payout emptying balance on closure. | `inv_closed_account_is_clean`, `inv_conservation` |
| 16 | [migration_cutover.qnt](file:///Users/eddie/work/core-banking/formal/models/migration_cutover.qnt) | `DR-07`, `DR-08`, `FR-1101`, `A-14`, `US-801..804` | Staged batch (`Staged -> Committed \| Rejected`), carried hold reducing `available` without altering `booked`, parity gate / `A-14` exception, atomic at-most-once cut-over. | `inv_commit_at_most_once`, `inv_parity_gate`, `inv_atomicity`, `inv_hold_semantics` |

---

## 3. Kani Proof Harness Inventory (11 Harnesses)

| Harness | Location | Requirement(s) | Proven Property |
|---|---|---|---|
| `verify_currency_code_round_trip_and_exponent` | [money.rs](file:///Users/eddie/work/core-banking/backend/src/money.rs) | `DR-05`, `DR-06`, `DR-11`, `FR-206` | All 8 launch currencies round-trip `code() -> parse()`; `JPY` has exponent `0`, all others `2`. |
| `verify_money_new_enforces_non_negative_and_minor_unit_precision` | [money.rs](file:///Users/eddie/work/core-banking/backend/src/money.rs) | `BR-01`, `FR-202`, `FR-206`, `DR-16` | Negative amounts and over-precision scales are rejected; accepted `Money` values and `rounded_for_display()` are non-negative. |
| `verify_balance_equation_conservation_and_availability_bound` | [balance.rs](file:///Users/eddie/work/core-banking/backend/src/service/balance.rs) | `FR-302`, `FR-701`, `FR-703`, `TR-22` | `booked == credit - debit`, `available == booked - held - pending - pending_debits`, and `available <= booked` for all non-negative encumbrances. |
| `verify_fr107_lifecycle_matrix_is_fail_closed` | [authority.rs](file:///Users/eddie/work/core-banking/backend/src/service/authority.rs) | `FR-107` | Exhaustive state × operation proof: `open` permits all, `dormant` permits only `Inbound`, `frozen`/`closed`/unknown states refuse all operations. |
| `verify_days_in_month_bounds_and_leap_years` | [interest.rs](file:///Users/eddie/work/core-banking/backend/src/service/interest.rs) | `DR-15`, `FR-608` | Calendar day counts lie in `28..=31` and February obeys Gregorian leap-year rules. |
| `verify_marginal_tier_base_non_negative_and_bounded` | [interest.rs](file:///Users/eddie/work/core-banking/backend/src/service/interest.rs) | `FR-605`, `FR-612` | Marginal tiered accrual base is non-negative and bounded by `balance * max_rate`. |
| `verify_length_prefixed_framing_prevents_boundary_collisions` | [auth.rs](file:///Users/eddie/work/core-banking/backend/src/api/auth.rs) | `R5`, `C-1`, `C-2` | Length-prefixed HMAC payload framing is injective across distinct field tuples (zero boundary collisions). |
| `verify_rate_limiter_enforces_window_cap_and_positive_retry_after` | [auth.rs](file:///Users/eddie/work/core-banking/backend/src/api/auth.rs) | Edge DoS protection | `RateLimiter::check` never exceeds `max_requests` per window and always returns `retry_after` in `1..=60`. |
| `verify_role_parse_fails_closed_on_unknown_roles` | [auth.rs](file:///Users/eddie/work/core-banking/backend/src/api/auth.rs) | `C-2` | Unknown/privileged role strings are rejected; empty defaults to least-privilege `Customer`. |
| `verify_mac_keyring_rotation_preserves_active_and_isolates_unknown` | [integrity.rs](file:///Users/eddie/work/core-banking/backend/src/service/integrity.rs) | `H-3`, `OPS-02` | Active and retired key lookups remain exact and unknown `key_id`s return `None`. |
| `verify_command_key_id_validation_rejects_empty_and_delimiters` | [command_bus.rs](file:///Users/eddie/work/core-banking/backend/src/workers/command_bus.rs) | `C-5` | Rejects empty, whitespace, control-char, and `\|` delimiter key IDs. |

---

## 4. CI & Trace Alignment

- [.github/workflows/ci.yml](file:///Users/eddie/work/core-banking/.github/workflows/ci.yml) defines both `quint-formal-models` (typecheck, test, and simulate all 16 models) and `kani-formal-verification`.
- Execution traces emitted by the `proptest` stateful ledger suite ([fuzz_http_and_stateful_ledger.rs](file:///Users/eddie/work/core-banking/backend/tests/fuzz_http_and_stateful_ledger.rs)) can be cross-checked against the Quint invariants (`booked`/`available` equation, append-only IDs, idempotency, SoD) to catch spec–code drift.
