# Codebase-vs-Specification Assessment — 2026-12-23

**Scope:** `backend/` (Rust/axum/sqlx/PostgreSQL) assessed against
`technical-requirements.md` (TR-01..TR-24, T-1..T-6), `user-stories.md`
(FR/BR references), `decisions.md` (DR-01..DR-21), `docs/`, and the state
claimed in `CHECKPOINT.md`.

**Method:** full `cargo test --no-fail-fast` against a live PostgreSQL 16
(`DATABASE_URL=…localhost:33450/corebank`), `cargo fmt --check`,
`cargo clippy --all-targets`, `dev/check-doc-counts.sh`, plus targeted
source/schema inspection with file references.

**Result summary:** 418 tests executed → **411 passed, 7 failed**
(6 suites). All 7 failures trace to **one regression introduced by HEAD
(`3e3115d`, the sharding/HMAC commit)**. The R13 doc-count CI gate also
fails. `fmt` and `clippy` are clean, as claimed.

---

## 1. Critical finding — HEAD regression in `reject_mutation()` (P0)

Commit `3e3115d` ("feat: add multi-tenant DB sharding, per-shard Pulsar
command bus, and tamper-evident ledger signing") added
`migrations/0007_shard_partitioning.sql` and `0008_ledger_integrity_hmac.sql`.
Both `CREATE OR REPLACE FUNCTION reject_mutation()` and **both rewrites
dropped a rule that exists in `0001_initial_schema.sql`**:

```sql
-- present in 0001 (line ~1269), absent in 0007 and 0008:
OR (OLD.status = 'cleared' AND OLD.direction = 'credit' AND NEW.status = 'held')
```

That rule implements FR-304 / US-503 semantics: a *cleared credit* movement
(a settled cheque deposit) may still be put on hold for risk review.
Without it, `hold_deposit()` on a cleared cheque raises
`illegal movement status transition: cleared -> held`.

**Failing tests (all 7):**

| Suite | Test | Cause |
|---|---|---|
| `us002_deposits` | `hold_reduces_availability_and_release_restores_it` (:188) | credit rule dropped |
| `us002_deposits` | `movements_reconcile_to_the_booked_balance` (:470) | credit rule dropped |
| `us005_audit` | `trail_reproduces_the_complete_population_of_changes` (:106) | credit rule dropped |
| `us101_multicurrency` | `holds_are_per_currency_and_do_not_leak_across_balances` (:157) | credit rule dropped |
| `us105_balance_semantics` | `every_distinguishable_figure_is_exposed_per_currency` (:101) | credit rule dropped |
| `us503_fraud_controls` | `deposit_hold_carries_fr304_fields` (:558) | credit rule dropped |
| `ws24_trigger_guards` | `terminal_movement_states_are_not_exited` (:192) | refusal message changed from `movement is % — it cannot move to %` (0001) to `illegal movement status transition: % -> %` (0007/0008); test asserts the old wording |

The 7th failure is message-wording drift, not a behaviour change
(`cleared -> cancelled` is still refused, correctly).

**Fix:** restore the credit-direction clause in the `0008` definition of
`reject_mutation()` (the function that actually takes effect, since
migrations apply in order), and either restore the 0001-era message or
update `ws24_trigger_guards.rs:192`. Note `0007`'s copy should be kept in
sync for cleanliness even though `0008` supersedes it.

**Spec cross-check:** `docs/database-schema.md:145` documents the allowlist
*without* the credit rule — the docs also drifted from `0001`'s behaviour.
Whichever way the rule is settled, `0001`, `0007`, `0008`,
`docs/database-schema.md` and the tests must agree. Given FR-304
("Holds carry reason, amount, currency, expiry and authorising party") and
the cheque-hold user story, the rule is required; the docs line needs the
credit clause added.

---

## 2. CI gate failure — R13 doc counts (P1)

`dev/check-doc-counts.sh` (run by the CI docs job) computes **418 tests /
80 suites** from the tree but `README.md`, `SALES.md` and `CHECKPOINT.md`
still claim **413 tests / 78 suites** (README:124,156). The sharding commit
added tests without updating the doc headlines, so the gate fails:

```
doc drift: README.md does not contain '418' (expected count 418 tests)
doc drift: README.md does not contain '80' (expected count 80 suites)
doc drift: CHECKPOINT.md does not contain '418' (expected count 418 tests)
```

---

## 3. Stale `CHECKPOINT.md` claims (P2)

- Claims migrations `0001..0005`; the tree has **`0001..0008`** (0006 audit
  backfill trigger, 0007 shard partitioning, 0008 ledger HMAC). README:127
  is already updated to `0001..0008`; CHECKPOINT is not.
- Claims "413 tests, 0 failures"; actual at HEAD: 418 tests, 7 failures
  (§1). The checkpoint predates `3e3115d`.

---

## 4. Requirement conformance map (code-level)

### Met (verified with evidence)

| TR | Requirement | Evidence |
|----|-------------|----------|
| TR-02 | API-driven, versioned surface | `src/api/routes.rs` — `/v1/**` router, RFC 9457 errors (`src/api/error.rs`), `/healthz`, `/readyz`, `/metrics` |
| TR-06 | Events published from committed state | Transactional outbox (`src/service/outbox.rs`, events written in the money transaction, e.g. `deposits.rs:253`), relay `src/workers/outbox_relay.rs` drains `published_at IS NULL` in `seq` order with `FOR UPDATE SKIP LOCKED` |
| TR-08 | Committed state reconciles with events | Outbox rows are written in-transaction; relay flushes the published prefix on failure so ordering is preserved (R2 comment, `outbox_relay.rs:160-170`); `src/service/reconciliation.rs` surfaces breaks read-only (FR-906) |
| TR-09 | Per-account event ordering | Partition key `{tenant_key}:{account_id}` on publish (`outbox_relay.rs:76`); drain ordered by `seq` |
| TR-10 | Event contracts, versioned | Canonical catalogue + `SCHEMA_VERSION = 1` recorded on every row (`outbox.rs:13,30`) |
| TR-12 | Auth + step-up for sensitive ops | HMAC-SHA256 signature over `principal\|tenant\|step_up\|ts\|method\|path\|body_hash` (`src/api/auth.rs:105,166`), `require_step_up()` enforced e.g. beneficiary creation (`routes.rs:672`) per DR-25 |
| TR-13 | Append-only ledger | `reject_mutation()` triggers: DELETE refused everywhere; `movements` mutable only in `status`/`reason` with an explicit transition allowlist; `event_outbox` (and hash partitions `_p0.._p15`) mutable only `published_at` once; `0008` additionally freezes `chain_seq`/`row_mac` |
| TR-14 | Idempotent batch restart | `src/service/batches.rs:167-242` — interrupted batch with same key resumes per item; deterministic per-item keys |
| TR-15 | Tenant-keyed sharding | `ShardRouter` from `SHARD_URLS`/`TENANT_SHARDS` env (`src/db.rs:203-260`), FNV-1a hash fallback, per-tenant overrides, account→shard cache |
| TR-16 | No 2PC | `src/service/transfers.rs:328-517` — one `pool.begin()`/`commit()` per transfer; no cross-pool transaction anywhere |
| TR-17 | Cross-tenant movement = payment | `transfers.rs:268` — "a transfer never crosses tenant boundaries"; tenant resolved from the from-account (`require_active_account_tenant`) |
| TR-19 | Ack, not settle | `submit_payment` returns `201` with a status handle; settlement is a separate path (`src/service/payments/settlement.rs`, `schedules.rs`; `aged_pending_payments` for overdue visibility) |
| TR-20 | Command/event streams separated | `src/workers/command_bus.rs` — per-shard Pulsar command topics (`ENABLE_COMMAND_BUS`, `DEFAULT_COMMAND_TOPIC_PREFIX`), distinct from the event outbox topic |
| TR-21 | Idempotency keys | `Idempotency-Key` header with body fallback (`routes.rs:22,606`), tenant-scoped `operations` replay (`transfers.rs:61-72,184-188`) |
| TR-22 | Capacity reserved at acceptance | `submission.rs:40-44,299-311` — funding reservation + fraud holds created at acceptance (`TR-22` cited in code) |
| TR-24 (partial) | Stuck messages visible | Suspense parking with reason (`src/service/credits.rs:201-228`, FR-306/312); command consumer nacks on failure → Pulsar redelivery (`command_bus.rs:522`); at-least-once absorption documented (`command_bus.rs:263`). **Gap:** no explicit dead-letter/suspense queue or retry budget for commands — DLQ policy is left to broker configuration |

### Not verifiable from code (infrastructure/organisation-level)

- **TR-01/TR-03** (cloud hosting, 99.99 % multi-AZ): only dev infrastructure
  exists (`dev/localemu`, compose files). Deployment topology is out of
  repo scope; nothing in code contradicts it.
- **TR-04** (no privileged UI path): trivially met — the repo contains no
  web UI; operator tools are Rust-API/binary-only per DR-25.
- **TR-05** (PostgreSQL/RDS): met in spirit — sqlx + PostgreSQL 16,
  `sqlx::migrate!`; RDS is a deployment choice.
- **TR-07** (data residency): jurisdiction is modelled as a governance/
  disclosure attribute per tenant (`src/service/tenancy.rs:9-12,275-340`,
  FR-1009); physical residency controls are infrastructure-level. The code
  comment itself defers interpretation to Q-29/US-902.
- **TR-11** (file/batch ingestion validation): the migration seam is
  source-independent with minor-unit validation (`src/service/migration/*`,
  `check_minor_units`, FR-206); no scheme *file* parser (e.g. SWIFT) exists
  in-repo — acceptable if files arrive via the seam, but confirm against
  US-801 expectations.
- **TR-18** (reporting may not join shards transactionally): **no
  cross-shard reporting/aggregation path found** — `statements.rs`,
  `reconciliation.rs` and `scheduler.rs` never reference shards. With a
  single default shard this is latent, but the requirement's "platform
  aggregates have their own path" is unimplemented. Flag for TQ-10.

### Tensions (T-1..T-6) — spot checks

- **T-2/TR-23 vs TR-15:** transfers are single-shard and atomic
  (`transfers.rs`), consistent with TR-16/TR-23.
- **T-5/TR-21 vs TR-09:** per-account partition keys plus tenant-scoped
  idempotency keep ordering and replay coherent.
- **T-6 (schema evolution) vs TR-13:** `schema_version` on events plus
  additive-only migration style; `0007`'s table swap (`DROP TABLE
  event_outbox`) is a destructive migration step — acceptable pre-production
  but worth a note in the migration policy (README:177 area).

---

## 5. Claims vs reality

| CHECKPOINT.md claim | Reality |
|---|---|
| 413 tests, 0 failures | 418 tests, **7 failures** (§1) |
| migrations `0001..0005` | `0001..0008` |
| `cargo fmt --check` clean | ✅ clean |
| clippy 0 warnings | ✅ 0 warnings (`--all-targets`) |
| R1–R13 complete | R13 gate currently **fails** on doc counts (§2) |
| sharding + HMAC + command bus (new in `3e3115d`) | implemented with passing dedicated suites (`sharding*`, `ledger_integrity`, `concurrency_safety`) — but shipped with the §1 regression |

---

## 6. Recommended actions (priority order)

1. **P0** — Restore the credit-direction clause
   `(OLD.status='cleared' AND OLD.direction='credit' AND NEW.status='held')`
   in `0008`'s `reject_mutation()` (and `0007` for consistency); decide the
   refusal-message wording and align `ws24_trigger_guards.rs:192`; re-run
   the 6 failing suites.
2. **P1** — Update README/SALES/CHECKPOINT headline counts to 418/80 (and
   the new failure state) so `dev/check-doc-counts.sh` passes; refresh
   CHECKPOINT's migration list to `0001..0008`.
3. **P2** — Add the credit clause to the allowlist documented in
   `docs/database-schema.md:145`.
4. **P2** — Decide TR-18: either implement a platform-aggregate path or
   record the deferral against TQ-10.
5. **P3** — TR-24: consider an explicit dead-letter/suspense surface for
   command-bus messages instead of relying solely on broker DLQ policy.