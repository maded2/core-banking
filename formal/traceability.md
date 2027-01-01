# Requirement-to-Formal-Model Traceability Matrix

Maps key specification identifiers to their **Quint** state-machine model, **Kani** Rust proof harness, or database/operational enforcement layer.

| ID | Summary | Quint Model | Kani Harness / Contract | Status |
|---|---|---|---|---|
| `DR-01` | One account identity, many balances | `ledger_conservation.qnt` | — | Phase 1 |
| `DR-03` | Incoming payment currency taken from message | `currency_and_money.qnt` | `money.rs::verify_money_new_enforces_non_negative_and_minor_unit_precision` | Phase 1 |
| `DR-04` | Eligible currency credit auto-creates balance | `ledger_conservation.qnt` | — | Phase 1 |
| `DR-05` / `DR-06` | Eight launch currencies (`GBP..CNY`) | `currency_and_money.qnt` | `money.rs::verify_currency_code_round_trip_and_exponent` | Phase 1 |
| `DR-11` | Offshore renminbi (`CNH`) displayed as `CNY` | `currency_and_money.qnt` | `money.rs::verify_currency_code_round_trip_and_exponent` | Phase 1 |
| `DR-14` | No overdraft at launch (`transient_only` floor) | `ledger_conservation.qnt` | — | Phase 1 |
| `DR-16` | Rounding once at month-end capitalisation | `interest_engine.qnt` | `money.rs` (display rounding) | Phase 3 |
| `BR-01` | Exact decimal money, no currency mixing | `currency_and_money.qnt` | `money.rs::verify_money_new_enforces_non_negative_and_minor_unit_precision` | Phase 1 |
| `FR-201a` / `FR-202` | Reject ambiguous/missing currency | `currency_and_money.qnt` | `money.rs` | Phase 1 |
| `FR-206` | Currency-aware minor units (`JPY = 0`, others `2`) | `currency_and_money.qnt` | `money.rs::verify_currency_code_round_trip_and_exponent` | Phase 1 |
| `FR-302` / `FR-701` / `FR-703` | Booked / available / held / pending semantics | `ledger_conservation.qnt` | `balance.rs::verify_balance_equation_conservation_and_availability_bound` | Phase 1 |
| `TR-22` | Payment reservation is a held debit | `ledger_conservation.qnt` | `balance.rs::verify_balance_equation_conservation_and_availability_bound` | Phase 1 |
| `FR-107` | Account lifecycle matrix | Planned (`authority_and_lifecycle.qnt`) | `authority.rs::verify_fr107_lifecycle_matrix_is_fail_closed` | Phase 4 (Kani done) |
| `DR-15` / `FR-605` / `FR-612` | Interest accrual (`act_365_fixed`, tiers, non-neg) | `interest_engine.qnt` | `interest.rs::verify_days_in_month_bounds_and_leap_years`, `verify_marginal_tier_base_non_negative_and_bounded` | Phase 3 (Quint + Kani done) |
| `US-703` | Fee charges & single-use waivers | `fee_policies.qnt` | — | Phase 3 |
| `DR-19` / `DR-18` / `FR-402a` | Payment states, separate events, funding gate | `payment_lifecycle.qnt` | — | Phase 2 |
| `TR-14` / `DR-21` / `DR-22` / `TR-09` | Idempotency, Pulsar commands, transactional outbox | `idempotency_and_outbox.qnt` | — | Phase 2 |
| `DR-02` / `TR-17` / `FR-106` | Atomic transfers, same-tenant, joint-account approval | `internal_transfers.qnt` | — | Phase 2 |
| `FR-104` / `FR-105` / `FR-106` / `FR-802` | Mandates, revocation, joint-account approval, SoD | `authority_and_lifecycle.qnt`, `internal_transfers.qnt`, `disputes_and_reimbursement.qnt` | `authority.rs::verify_fr107_lifecycle_matrix_is_fail_closed` | Phase 4 |
| `DR-17` | Screening overrides vs funding-partner hard stop | `fraud_and_screening.qnt` | — | Phase 4 |
| `DR-20` / `DR-25` | Tenancy, RLS, change authority, RBAC, step-up MFA | `change_authority_and_rbac.qnt` | `auth.rs::verify_role_parse_fails_closed_on_unknown_roles`, `verify_length_prefixed_framing_prevents_boundary_collisions` | Phase 4 |
| `US-602` / `US-603` | Disputes & reimbursement claim SoD / uniqueness | `disputes_and_reimbursement.qnt` | — | Phase 4 |
| `FR-1101` / `A-14` | Migration intake, parity gate, atomic cut-over | `migration_cutover.qnt` | — | Phase 5 |
| `DR-24` / `US-103` / `FR-504` | Directional FX quote/execute, spread bounds, expiry | `fx_conversion.qnt` | — | Customer tx |
| `US-102` | Suspense routing & single-resolution path | `suspense_credits.qnt` | — | Customer tx |
| `US-204` / `US-302` | Recurring payment/transfer schedules & skip on insufficient funds | `scheduled_payments.qnt` | — | Customer tx |
| `US-701` / `US-702` / `FR-1004` | Account closure guards, residual payout, dormancy/reactivation | `account_closure_and_dormancy.qnt` | — | Customer tx |
