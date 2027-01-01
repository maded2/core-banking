# Formal Models (`Quint`)

Executable [Quint](https://quint-lang.org/) specifications for `core-banking`, covering **every customer transaction flow**, core ledger invariant, payment/outbox protocol, governance policy, and migration cut-over.

See [docs/formal-verification.md](../docs/formal-verification.md) for the full invariant breakdown and companion **Kani** Rust proof harnesses, and [traceability.md](traceability.md) for requirement-to-model mapping.

## Model Inventory (16 Models)

```text
formal/
├── README.md
├── traceability.md
└── models/
    ├── currency_and_money.qnt            # 8 currencies, exponents (JPY=0), exact decimal, non-mixing
    ├── ledger_conservation.qnt           # Append-only movements, reservations (TR-22), reversals, balance equations
    ├── fx_conversion.qnt                 # Quote -> execute/expire, DR-24 spread bounds, atomic legs
    ├── suspense_credits.qnt              # Dormant/non-open inbound suspense, single-resolution path
    ├── payment_lifecycle.qnt             # 3 customer states (DR-19), event log (FR-402a), funding gate, batch resume
    ├── scheduled_payments.qnt            # Active/Paused/Cancelled, unique (schedule, date), insufficient-funds skip
    ├── internal_transfers.qnt            # Atomic legs, same-tenant (TR-17), DR-02 evidence, joint All SoD
    ├── idempotency_and_outbox.qnt        # TR-14 exactly-once, Pulsar retry/DLQ (TR-24), zero outbox divergence
    ├── interest_engine.qnt               # act_365_fixed, min-balance, single rounding + residue, opening accrual
    ├── fee_policies.qnt                  # Unique (account, reference) charges & single-use waivers
    ├── authority_and_lifecycle.qnt       # Single mandate role, revocation, FR-107 matrix, daily limits
    ├── fraud_and_screening.qnt           # Origin blocks, FundingPartner hard stop (DR-17)
    ├── change_authority_and_rbac.qnt     # Passthrough/Single/MakerChecker/Quorum, step-up MFA, fail-closed RLS
    ├── disputes_and_reimbursement.qnt    # Unique claim per payment, bounded amount, filer/decider SoD
    ├── account_closure_and_dormancy.qnt  # Dormancy/reactivation, fail-closed closure guards, residual payout
    └── migration_cutover.qnt             # Staged batch, carried hold, A-14 parity gate, atomic cut-over
```

## Installing & Running

```bash
npm install -g @informalsystems/quint
make verify-formal
```

For offline runs without downloading Quint's Rust evaluator binary, use `--backend=typescript`:

```bash
quint typecheck formal/models/ledger_conservation.qnt
quint test --backend=typescript formal/models/ledger_conservation.qnt
quint run --backend=typescript --main=ledger_conservation --invariant=inv_all --max-steps=25 --max-samples=500 formal/models/ledger_conservation.qnt
```

**Verified:** All 16 models pass `quint typecheck`, `quint test --backend=typescript`, and `quint run --backend=typescript --invariant=inv_all --max-steps=25 --max-samples=500` with zero failures or invariant violations.
