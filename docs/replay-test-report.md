# 100-Account Synthetic Replay & Back Office Verification Report

**Date:** 2026-12-26  
**Environment:** Local PostgreSQL 16 (`cb-postgres:5432`, migrations `0001..0015`), `corebank-backend` (`127.0.0.1:3000`, internal ops `127.0.0.1:9090`), `corebank-backoffice` BFF + Web SPA (`127.0.0.1:4000`).  
**Source Artifacts:** [generate_dataset.py](../backend/replay/generate_dataset.py) · [manifest.json](../backend/replay/fixtures/manifest.json) · [replay_100.rs](../backend/examples/replay_100.rs) · [last_report.json](../backend/replay/last_report.json)

---

## 1. Test Objective & Dataset

Generate and replay **100 synthetic test accounts** and **1,556 chronological transactions** (`2026-11-01` to `2026-11-30`) against real `corebank_backend` domain services and PostgreSQL (zero mocks) to verify:

1. **Functionality**
2. **Audit & Integrity**
3. **End of Day (EOD)**
4. **Statements**
5. **Performance**

### Synthetic Data Sources Modeled
- `mbazouz/synthetic-bank-dataset` — relational customers/accounts/transactions across US, UK, and FR locales (salaries, rent, subscriptions, daily spending).
- `kavyaturlapati/Synthetic-Financial-Data-Generator-Feature-Pipeline` — scheduled paydays, recurring bills, and real Merchant Category Codes (MCCs).
- `namebrandon/Sparkov_Data_Generation` — customer demographics/addresses paired with categorized merchant spending over a configurable date range.
- `nandoabreu/mass-data-generator` — CSV exports of people, accounts, and positive/negative transactions.

### Dataset Summary (`seed=42`)
| File | Rows | SHA-256 |
|---|---:|---|
| `customers.csv` | 100 | `4afa7e46bff1396c9d689ae27ac5ba95d6142c528a9eb58c73574a6fe9f5b9df` |
| `accounts.csv` | 100 | `ef3d3e89ad5d353ec5eadb5ed24bbdc27628b1732d94c46190e8997e1d750dae` |
| `merchants.csv` | 30 | `49783da783375275b45cf2d0b90d3f145ade63b3c173f6018f29ca38fdc47afb` |
| `transactions.csv` | 1,556 | `820e974a6ca4455f8dddf666ad5e979f4b02617640201f850354d3bcd1c9f80f` |

- **By Locale:** `34` UK (`GBP`), `33` US (`USD`), `33` FR (`EUR`)
- **By Product:** `60` `CURRENT`, `40` `SAVINGS` (including `2` quiet dormancy candidates opened `2026-10-02`)
- **By Transaction Kind:** `1,242` `payment_completed`, `216` `deposit_cleared`, `38` `internal_transfer`, `25` `fx_conversion` (incl. zero-decimal `JPY`), `15` `deposit_hold_release`, `10` `deposit_reversal`, `10` `payment_failed` (`RJCT` scheme mapping)

---

## 2. Replay Test Results (All 5 Suites)

Executed twice: first in an **isolated throwaway schema** (`replay_100_30f8`, auto-dropped on exit) and then persistently into the live **`public` schema** using the same `LEDGER_HMAC_SECRET` as the running `corebank-backend` server. Metrics below are from the live `public` run ([last_report.json](../backend/replay/last_report.json)).

### Suite 1 — Functionality
| Check | Result |
|---|---|
| Accounts opened | **100 / 100** |
| Transactions attempted | **1,556** |
| Expected fail-closed refusals | **7** (`5` `payment_completed` insufficient balance, `2` `fx_conversion` insufficient balance/rule) |
| Deposit idempotency replay | **PASS** (`idempotency_deposit_ok: true`, zero duplicate movement) |
| TR-14 payload-mismatch refusal | **PASS** (`idempotency_mismatch_refused: true`) |
| Transfer idempotency replay | **PASS** (`idempotency_transfer_ok: true`, `duplicated: true`) |
| Missing FX rate refusal (`GBP -> CNY`) | **PASS** (`missing_fx_refused: true`) |
| Closure guard on funded account | **PASS** (`closure_refused_with_balance: true`; `replay_100.rs` updated 2026-12-26 to call `lifecycle::close_account` directly and assert refusal) |

### Suite 2 — Audit & Integrity
| Check | Result |
|---|---|
| Accounts with audit trail | **100 / 100** (`1,915` entries pre-scheduler; `2,012` after scheduler pass) |
| `UPDATE movements` blocked by trigger | **PASS** |
| `DELETE FROM movements` blocked by trigger | **PASS** |
| `TRUNCATE TABLE movements` blocked by trigger | **PASS** |
| `DELETE FROM audit_log` blocked by trigger | **PASS** |
| HMAC-SHA256 chain violations (pre-EOD) | **0** |
| HMAC-SHA256 chain violations (post-EOD) | **0** |
| Outbox divergence (`missing_events` / `orphan_events`) | **0 / 0** |

### Suite 3 — End of Day (EOD)
| Check | Result |
|---|---|
| Daily accrual rows created (`40` SAVINGS × `30` days) | **1,200** |
| Accrual idempotent re-run (`2026-11-30`) | **PASS** (`created: false`) |
| Accounts capitalised (`2026-11-30`) | **40 / 40** (`3,677.52` nominal total across currencies) |
| Dormancy scan (`periodic_worker`) | **2 / 2** quiet candidates noticed (later transitioned to `dormant` by the live background scheduler) |
| Fee sweep charges / skipped | **70 / 0** |
| Reconciliation breaks | **0** |

### Suite 4 — Statements
| Check | Result |
|---|---|
| Full-month statements generated (`2026-11-01..2026-11-30`) | **100 / 100** |
| Exact opening → closing booked reconciliation | **100 / 100** (`0` mismatches) |
| Statement lines inside November window | **427** |
| Consolidated FX multi-currency statement | **PASS** (`2` currencies) |
| JSON statement export | **PASS** |
| Mid-month temporal `balance_as_of` (`2026-11-15`) | **PASS** |

### Suite 5 — Performance
| Operation | Count | Wall (ms) | Throughput | Min | p50 | p95 | p99 | Max |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Account opening *(wall includes beneficiary setup; throughput is `open_account` only)* | 100 | 458.51 | 283.19 ops/s | 3.03 ms | 3.29 ms | 4.61 ms | 5.05 ms | 11.83 ms |
| Transaction replay (sequential) | 1,556 | 14,914.17 | 104.35 ops/s | 1.27 ms | 10.19 ms | 11.32 ms | 13.13 ms | 54.31 ms |
| Concurrent deposit burst (50 parallel) | 50 | 114.20 | 437.83 ops/s | 99.16 ms | 105.33 ms | 110.16 ms | 113.76 ms | 113.76 ms |
| EOD daily accrual | 1,200 | 1,945.76 | 616.98 ops/s | 1.45 ms | 1.60 ms | 1.79 ms | 2.05 ms | 4.11 ms |
| Monthly interest capitalisation | 40 | 106.61 | — | — | — | — | — | — |
| Audit trail read + trigger probes *(this run also wrapped the 654.77 ms HMAC scan below; decoupled in `replay_100.rs` on 2026-12-26)* | 100 | 904.99 | — | — | — | — | — | — |
| Full HMAC hash-chain scan | all chains | 654.77 | — | — | — | — | — | — |
| Statement generation | 100 | 330.55 | 302.73 ops/s | 2.68 ms | 3.22 ms | 3.84 ms | 5.17 ms | 5.82 ms |

---

## 3. Live Database Counts (`corebank.public`)

| Table | Rows |
|---|---:|
| `accounts` | 100 |
| `movements` | 1,880 |
| `payments` | 1,247 |
| `interest_accruals` | 1,200 |
| `interest_postings` | 40 |
| `audit_log` | 2,012 |
| `event_outbox` | 3,383 |

---

## 4. Notable Findings & Observations

1. **TR-14 idempotency payload hash check confirmed live:** During harness development, reusing an idempotency key with a changed `channel` (deposit) or `reference` (transfer) was immediately refused with `Refused { reason: "this idempotency key was used with a different ... payload (TR-14)" }`.
2. **Payment value-dating uses server clock:** `payments::submit_payment` assigns value dates using the server's UTC clock (`2026-12-26`), so outbound payments landed outside the `2026-11-01..2026-11-30` statement window (`427` lines inside November vs. `1,556` total replayed transactions). Booked reconciliation remained `100/100` exact.
3. **Fail-closed configuration guards:** The replay confirmed that `payment_configs` must be seeded before submitting outbound payments, and `scheme_status_mappings` must declare `ACSC` / `RJCT` mappings before recording scheme outcomes.
4. **Local port `8080` shadow:** An existing local `python3` process occupied `127.0.0.1:8080`, shadowing `cb-pulsar`'s admin port on loopback, so `ENABLE_OUTBOX_RELAY` and `ENABLE_COMMAND_BUS` were kept `false` for the local run.

---

## 5. Back Office BFF & UI Verification

- **Health checks:**
  - `GET http://127.0.0.1:9090/healthz` → `200 {"status":"ok"}`
  - `GET http://127.0.0.1:9090/readyz` → `200 {"shards":1,"status":"ready"}`
  - `GET http://127.0.0.1:4000/` → `200`
  - `GET http://127.0.0.1:4000/api/auth/session` → `200 {"authenticated":false}`
- **Account Detail RBAC check:** Verified `GET /api/v1/accounts?limit=1` plus `/accounts/:id`, `/movements`, `/holds`, and `/freezes` all return `200` for valid Back Office roles (`ops_agent`, `ops_approver`, `aml_analyst`, `fraud_analyst`, `auditor`, `migration_admin`).
- **Additional live endpoint checks:**
  - `GET /api/v1/payments/:id` → `200`
  - `GET /api/v1/fraud/holds?limit=5` → `200` (15 replayed holds present)
  - `GET /api/v1/audit-trail?account_id=<id>&limit=5` → `200`
  - `GET /api/customers/:partyId` → `200` (e.g., `CUST-0100`, `Poppy Wright`, `Manchester M1 1AE`)
- **Automated BFF & syntax checks:**
  - `node --check backoffice/src/server.mjs && node --check backoffice/public/app.js` → exit `0`
  - `npm --prefix backoffice test` → **3/3 pass** (`canonicalAuthPayload`, session/CSRF/step-up/HMAC signing, RBAC per route)

---

## 6. How to Reproduce

```bash
# 1. Regenerate deterministic fixtures
python3 backend/replay/generate_dataset.py --accounts 100 --seed 42 --days 30

# 2. Run isolated replay verification (auto-drops schema)
cargo run --manifest-path backend/Cargo.toml --example replay_100

# 3. Or replay into live public schema (matching server LEDGER_HMAC_SECRET)
DATABASE_URL="postgres://corebank:corebank_dev@localhost:5432/corebank" \
LEDGER_HMAC_SECRET="corebank-local-dev-ledger-hmac-key-32b!!" \
cargo run --manifest-path backend/Cargo.toml --example replay_100 -- --target-schema public

# 4. Run Back Office BFF tests
npm --prefix backoffice test
```
