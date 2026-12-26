# Core Banking — RESTful API & Pulsar Messaging Specification

This document describes the HTTP `/v1` edge API, per-tenant database sharding, and the Pulsar command/event messaging contracts implemented in `corebank-backend`.

---

## 1. Architecture & Sharding Topology

```text
  HTTP Client
       │
       │  REST /v1/** (x-tenant-key, x-principal, idempotency-key)
       ▼
  REST Edge (Axum) ──[GET reads]──────────────────► ShardRouter (tenant_key → PgPool)
       │                                                    │
       │ [Write commands when ENABLE_COMMAND_BUS=true]      │
       ▼                                                    ▼
  Pulsar Command Topic                             Tenant DB Cluster (PostgreSQL 16)
  persistent://{prefix}-{shard_id}                 ├─ Per-tenant isolation (DR-20 / TR-15)
  Key: {tenant_key}:{account_id}                   └─ event_outbox: HASH (account_id), 16 partitions
       │                                                    │
       │ Key_Shared subscription                            │ Outbox relay (ENABLE_OUTBOX_RELAY=true)
       ▼                                                    ▼
  Per-Shard Command Consumer ──[ACID tx]───────────► Pulsar Event Topic
  (executes against shard PgPool)                    persistent://{PULSAR_OUTBOX_TOPIC}
                                                     Key: {tenant_key}:{account_id}, sequenceId: seq
```

### Configuration (Environment Variables)

| Variable | Default | Description |
|---|---|---|
| `LISTEN_ADDR` | `127.0.0.1:3000` | HTTP bind address. Always requires `AUTH_HMAC_SECRET` (`>= 32` bytes) unless `ALLOW_INSECURE_DEV_AUTH=true` on loopback. |
| `INTERNAL_LISTEN_ADDR` | *(unset)* | Optional separate bind address for `/healthz`, `/readyz`, and `/metrics` only (`api::split_routers_with_shards`, sharing `ApiMetrics` with public `/v1/**`). |
| `ALLOW_INSECURE_DEV_AUTH` | `false` | Local development opt-in allowing loopback startup without `AUTH_HMAC_SECRET`, `LEDGER_HMAC_SECRET`, `COMMAND_BUS_HMAC_SECRET`, `DATABASE_URL`, or `wss://` Pulsar URLs. |
| `AUTH_HMAC_SECRET` | *(required)* | HMAC-SHA256 secret (`>= 32` bytes) for verifying `x-auth-signature`. |
| `LEDGER_HMAC_SECRET` | *(required)* | Active HMAC-SHA256 secret (`>= 32` bytes) for sealing and verifying `movements.row_mac` and `balances.tip_mac` (`0008`/`0010`/`0014`/`0016`). |
| `LEDGER_HMAC_KEY_ID` | `1` | Active MAC key version (`SMALLINT >= 1`) stamped onto `balances.key_id` and `movements.key_id`. |
| `LEDGER_HMAC_RETIRED_KEYS` | *(unset)* | Optional JSON map `{"1": "<old-secret>"}` of retired MAC keys (`>= 32` bytes each) kept for verifying historical movements. |
| `DATABASE_URL` | *(required)* | Fallback single-shard PostgreSQL URL (`"default"`). |
| `WORKER_DATABASE_URL` | *(unset)* | Optional dedicated PostgreSQL URL (`corebank_worker` with `BYPASSRLS`) for cross-tenant `scheduler` / `outbox_relay` / `command_bus`. |
| `DB_SSL_MODE` | `prefer` | PostgreSQL TLS mode (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`). Always applied when connecting. |
| `DB_MAX_CONNECTIONS` / `DB_MIN_CONNECTIONS` | `20` / `2` | Connection pool upper and lower bounds per shard. |
| `DB_ACQUIRE_TIMEOUT_SECS` / `DB_IDLE_TIMEOUT_SECS` | `10` / `300` | Pool acquire and idle connection timeouts in seconds. |
| `SHARD_URLS` | *(unset)* | JSON map `{"shard_id": "postgres://..."}` for multi-cluster shards. |
| `TENANT_SHARDS` | *(unset)* | JSON map `{"tenant_key": "shard_id"}` pinning tenants to shards (unmapped tenants use FNV-1a consistent hashing). |
| `RUN_MIGRATIONS` / `RUN_MIGRATIONS_ONLY` | `false` / `false` | Set `RUN_MIGRATIONS_ONLY=true` on a dedicated `corebank_migrator` Job to apply `sqlx` migrations across all shards and exit; `RUN_MIGRATIONS=true` applies on single-instance dev boot. |
| `ENABLE_SCHEDULER` | `true` | Spawns per-shard periodic workers (set `false` on stateless API-only pods). |
| `ENABLE_COMMAND_BUS` | `false` | When `true`, command-routed write endpoints publish to per-shard Pulsar topics and return `202 Accepted`. |
| `PULSAR_ADMIN_URL` | `http://localhost:8080` | Pulsar HTTP/WebSocket admin base URL (`https://`/`wss://` required unless `ALLOW_INSECURE_DEV_AUTH=true`). |
| `PULSAR_JWT_TOKEN` | *(unset)* | Optional Pulsar JWT token sent as `Authorization: Bearer <token>` on WebSocket handshakes. |
| `COMMAND_BUS_HMAC_SECRET` | *(required when bus enabled)* | HMAC-SHA256 secret (`>= 32` bytes) required when `ENABLE_COMMAND_BUS=true` (unless `ALLOW_INSECURE_DEV_AUTH=true`) for signing/verifying `CommandEnvelope` and DLQ frames. |
| `COMMAND_BUS_MAX_RETRIES` | `5` | Maximum transient `Db`/`Migration` redelivery attempts before a command is moved into `command_dead_letters` and `{topic}-dlq` (`TR-24`). |
| `PULSAR_COMMAND_TOPIC_PREFIX` | `public/default/ledger-commands` | Prefix for per-shard command topics (`{prefix}-{shard_id}`). |
| `PULSAR_COMMAND_SUBSCRIPTION` | `corebank-shard-worker` | Pulsar `Key_Shared` subscription name for shard consumers. |
| `ENABLE_OUTBOX_RELAY` | `false` | When `true`, spawns one outbox relay task per shard. |
| `PULSAR_OUTBOX_TOPIC` | `public/default/ledger-events` | Pulsar topic for outbound `event_outbox` events. |
| `LOG_FORMAT` / `RUST_LOG` | `text` / `corebank_backend=info,tower_http=info` | Structured `json` vs `text` logs and tracing filter. |

---

## 2. RESTful HTTP API

### 2.1 Authentication, RBAC & Request Headers

All `/v1/**` endpoints require:

| Header | Required | Description |
|---|---|---|
| `x-principal` | Yes | Authenticated caller / actor identifier (rejects `\|` and ASCII control chars). |
| `x-tenant-key` | Yes | Tenant identifier used for authorization and shard routing (rejects `\|` and ASCII control chars). |
| `x-role` | No (defaults to `customer`) | Caller role: `customer`, `ops_agent`, `ops_approver`, `scheme_webhook`, `migration_admin`, `platform_admin`, `aml_analyst`, `fraud_analyst`, `reconciliation_analyst`, `compliance_officer`, or `auditor`. Signed by HMAC. |
| `x-step-up` | Conditional | Set to `true`, `verified`, or `1` for all 14 step-up actions: `beneficiary creation`, `release_hold`, `set_limit`, `set_fee_policy`, `approve_change_request`, `decide_reimbursement_claim`, `commit_migration_book`, `declare_migration_exception`, `close_account` (with `residual_account`), `unfreeze_account`, `override_screening_block`, `update_fraud_setting`, `recall_payment`, and `resolve_dead_letter`. |
| `idempotency-key` | Conditional | Required on idempotent money-moving endpoints (`deposits`, `transfers`, `payments`, `batches`, `conversions/execute`) unless provided in body. Signed by HMAC when present. |
| `x-auth-timestamp` | When `AUTH_HMAC_SECRET` is set | Unix epoch seconds (must be within `±60s`). |
| `x-auth-nonce` | When `AUTH_HMAC_SECRET` is set | Single-use nonce keyed as `(tenant_key, principal, nonce)` with `120s` TTL (`256,000` total capacity across 16 shards, `10,000` per-tenant cap). |
| `x-auth-signature` | When `AUTH_HMAC_SECRET` is set | Hex HMAC-SHA256 over **length-prefixed** `(principal, tenant_key, role, step_up, timestamp, nonce, method, path_and_query, idempotency_key, sha256_hex(body))`. |

**Authorization & Hardening Controls:**
* **Customer BOLA protection:** On customer-facing account routes, `Role::Customer` callers must match `account_owners.party_id` or hold an active `account_mandates` row on the target account (returns `404 NotFound` on mismatch).
* **Uniform `404` tenant isolation:** Cross-tenant access to accounts, change requests, reimbursement claims, and migration batches returns `404 NotFound`.
* **Server-clock dates:** `POST /v1/transfers` requires `value_date` in the JSON payload for schema compatibility but overrides it with the server clock; `POST /v1/disputes` and `POST /v1/reimbursement/claims` override `on_date` with the server clock for `Role::Customer`.
* **Request & response bounds:** `1 MiB` body limit, `30s` request timeout, `MAX_BATCH_ITEMS = 100`, `366`-day statement range cap, text length bounds (`512` / `4096` bytes), JSON depth `<= 8` / size `<= 64 KiB`, and security headers (`Cache-Control: no-store`, `Pragma: no-cache`, `X-Content-Type-Options: nosniff`).

### 2.2 Error Format (RFC 9457)

Errors return `application/problem+json` with `type`, `title`, `status`, and `detail` (`backend/src/api/error.rs`).

### 2.3 Synchronous vs. Event-Driven Responses

* **When `ENABLE_COMMAND_BUS=false` (default):** Write endpoints execute synchronously against the tenant's shard `PgPool` and return `200 OK` / `201 Created`.
* **When `ENABLE_COMMAND_BUS=true`:** Command-routed write endpoints (marked **Async `202`** below) run pre-acceptance balance/limit capacity checks (`TR-22`) on outbound money commands (`payments`, `transfers`, `conversions/execute`), then publish a `CommandEnvelope` to the tenant's shard Pulsar topic and return immediately:

```json
HTTP/1.1 202 Accepted
{
  "status": "accepted",
  "command_id": "0195f0a1-...",
  "shard": "shard-0",
  "topic": "public/default/ledger-commands-shard-0",
  "idempotency_key": "dep-123"
}
```

### 2.4 Endpoints

#### Operations & Health
| Method | Path | Mode | Description |
|---|---|---|---|
| `GET` | `/healthz` | Sync `200` | Liveness probe (`{"status": "ok"}`). |
| `GET` | `/readyz` | Sync `200` | Checks DB connectivity & migrations on **all** shards (`{"status": "ready", "shards": N}`). |
| `GET` | `/metrics` | Sync `200` | Prometheus text metrics (`corebank_http_requests_total`, `corebank_http_errors_total`, `corebank_shards_total`, `corebank_outbox_unpublished_events`, `corebank_outbox_oldest_unpublished_age_seconds`). |

#### Tenants & Accounts
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/tenants` | Async `202` / Sync `201` | Register a tenant on its target shard (`{tenant_key, name}`). |
| `POST` | `/v1/accounts` | Async `202` / Sync `201` | Open an account (`{product_code, legal_owner, beneficial_owners?, initial_funding?, opened_on}`). |
| `GET` | `/v1/accounts/{id}/balances/{currency}` | Sync `200` | Read `account_id`, `currency`, `booked`, `available`, `held`, `pending`, `pending_debits`, `debit_policy`, `negative_cause`, `negative_since`, and `negative_debt` (`DR-14`). |
| `GET` | `/v1/accounts/{id}/audit-trail` | Sync `200` | Query account audit trail (`?from=&to=`). |
| `GET` | `/v1/accounts/{id}/statements` | Sync `200` | Generate account statement (`?currency=&from=&to=`). |
| `POST` | `/v1/accounts/{id}/close` | Async `202` / Sync `200` | Close account (`{residual_account?, on_date}`). |

#### Deposits, Transfers & FX
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/accounts/{id}/deposits` | Async `202` / Sync `201` | Record inbound deposit (`{amount, currency, channel, counterparty?, value_date, booking_date, source_of_funds?, idempotency_key?}`). |
| `POST` | `/v1/transfers` | Async `202` / Sync `201` | Atomic same-tenant internal transfer (`{from_account, to_account, amount, currency, reference?, value_date, idempotency_key?}`). |
| `POST` | `/v1/accounts/{id}/conversions/quote` | Sync `201` | Request FX conversion quote. |
| `POST` | `/v1/conversions/execute` | Async `202` / Sync `200` | Execute FX conversion against a quote (pre-acceptance balance check when async). |

#### Payments, Beneficiaries, Batches & Schedules
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/accounts/{id}/beneficiaries` | Sync `201` | Register a payment beneficiary. |
| `GET` | `/v1/accounts/{id}/beneficiaries` | Sync `200` | List beneficiaries for an account. |
| `POST` | `/v1/accounts/{id}/payments` | Async `202` / Sync `201` | Submit outbound payment (`{beneficiary_id, currency, amount, reference?, instant_requested, accept_post_funding, idempotency_key?}`). |
| `GET` | `/v1/payments/{id}` | Sync `200` | Read payment status and settlement state. |
| `POST` | `/v1/payments/{id}/scheme-status` | Sync `200` | Record external scheme status update. |
| `POST` | `/v1/payments/{id}/return` | Sync `200` | Record inbound payment return. |
| `POST` | `/v1/accounts/{id}/batches` | Sync `201` | Submit bulk payment batch. |
| `POST` | `/v1/accounts/{id}/schedules` | Sync `201` | Create recurring payment schedule. |

#### Fraud, Limits, Interest & Governance
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/accounts/{id}/freeze` | Async `202` / Sync `200` | Freeze account (`{reason, scope, duration_hours}`). |
| `POST` | `/v1/accounts/{id}/holds/{hold_id}/release` | Async `202` / Sync `200` | Release fraud hold by `hold_id` (requires `x-step-up`). |
| `POST` | `/v1/accounts/{id}/interest/accrue` | Sync `200` | Run daily interest accrual. |
| `POST` | `/v1/accounts/{id}/interest/capitalise` | Sync `200` | Capitalise accrued interest. |
| `POST` | `/v1/limits` | Sync `201` | Configure customer outflow limit (requires `x-step-up`). |
| `POST` | `/v1/fees/policies` | Sync `201` | Configure product fee policy (requires `x-step-up`). |
| `POST` | `/v1/change-authority/requests` | Sync `201` | Submit maker/checker change request. |
| `POST` | `/v1/change-authority/requests/{id}/approve` | Sync `200` | Approve change request. |
| `GET` | `/v1/ops/dead-letters` | Sync `200` | List tenant-scoped dead-lettered commands with `age_seconds`, retry count, owner, and status (`TR-24`). |
| `POST` | `/v1/ops/dead-letters/{id}/resolve` | Sync `200` | Acknowledge or resolve a dead-lettered command (requires `ops_approver`/`platform_admin` + `x-step-up`). |

#### Disputes, Reimbursement & Migration
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/disputes` | Sync `201` | Raise transaction dispute. |
| `POST` | `/v1/reimbursement/claims` | Sync `201` | File reimbursement claim. |
| `POST` | `/v1/reimbursement/claims/{id}/decide` | Sync `200` | Decide reimbursement claim. |
| `POST` | `/v1/migration/batches` | Sync `201` | Receive migration book. |
| `POST` | `/v1/migration/batches/{id}/openings` | Sync `200` | Stage migration opening balances. |
| `POST` | `/v1/migration/batches/{id}/control-totals` | Sync `200` | Stage migration control totals. |
| `POST` | `/v1/migration/batches/{id}/exceptions` | Sync `200` | Declare migration exception. |
| `POST` | `/v1/migration/batches/{id}/dry-run` | Sync `200` | Dry-run migration parity gate. |
| `POST` | `/v1/migration/batches/{id}/commit` | Sync `200` | Atomically commit migration batch. |

---

## 3. Pulsar Messaging Contracts

### 3.1 Inbound Per-Shard Command Topics

* **Topic Naming:** `persistent://{PULSAR_COMMAND_TOPIC_PREFIX}-{shard_id}` (e.g. `persistent://public/default/ledger-commands-shard-0`).
* **WebSocket Producer Endpoint:** `{ws_base}/ws/v2/producer/persistent/{topic}`
* **WebSocket Consumer Endpoint:** `{ws_base}/ws/v2/consumer/persistent/{topic}/{subscription}?subscriptionType=Key_Shared`
* **Partition Key:** `{tenant_key}:{account_id}` when `account_id` is present, otherwise `{tenant_key}`.

#### Producer WebSocket Frame

```json
{
  "payload": "<base64-encoded CommandEnvelope JSON>",
  "key": "tenant-alpha:0195f0a1-...",
  "properties": {
    "command_id": "0195f0a1-...",
    "tenant_key": "tenant-alpha",
    "idempotency_key": "dep-123"
  }
}
```

#### `CommandEnvelope` Schema

```json
{
  "command_id": "0195f0a1-0000-7000-8000-000000000001",
  "tenant_key": "tenant-alpha",
  "idempotency_key": "dep-123",
  "actor": "teller-1",
  "account_id": "0195f0a1-0000-7000-8000-000000000002",
  "command": {
    "type": "record_deposit",
    "account_id": "0195f0a1-0000-7000-8000-000000000002",
    "amount": "250.00",
    "currency": "USD",
    "channel": "wire",
    "counterparty": null,
    "value_date": "2026-06-01",
    "booking_date": "2026-06-01",
    "source_of_funds": null
  }
}
```

#### `LedgerCommand` Variants (`command.type`)

| `type` | Fields |
|---|---|
| `register_tenant` | `tenant_key: string`, `name: string` |
| `open_account` | `product_code: string`, `legal_owner: uuid`, `beneficial_owners: uuid[]`, `initial_amount?: decimal`, `initial_currency?: string`, `opened_on: date` |
| `record_deposit` | `account_id: uuid`, `amount: decimal`, `currency: string`, `channel: string`, `counterparty?: string`, `value_date: date`, `booking_date: date`, `source_of_funds?: string` |
| `execute_transfer` | `from_account: uuid`, `to_account: uuid`, `amount: decimal`, `currency: string`, `reference?: string`, `value_date: date` |
| `submit_payment` | `account_id: uuid`, `beneficiary_id: uuid`, `currency: string`, `amount: decimal`, `reference?: string`, `instant_requested: bool`, `accept_post_funding: bool` |
| `close_account` | `account_id: uuid`, `residual_account?: uuid`, `on_date: date` |
| `freeze_account` | `account_id: uuid`, `reason: string`, `scope: string`, `duration_hours: i64` |
| `release_hold` | `account_id: uuid`, `hold_id: uuid` |
| `execute_conversion` | `quote_id: uuid` |

#### Consumer Auth, Ack / Nack & Idempotency

* When `PULSAR_JWT_TOKEN` is set, WebSocket handshakes include `Authorization: Bearer <token>`.
* When `COMMAND_BUS_HMAC_SECRET` is set, producer frames attach `properties.signature` (hex HMAC-SHA256 over decoded payload bytes) and consumers reject unsigned/tampered frames before execution.
* On execution, `execute_command` re-verifies tenant ownership on every account-scoped command (and `release_hold` verifies `hold_id` belongs to `account_id`).
* On commit, the shard consumer sends `{"messageId": "<msg_id>"}`.
* On transient `Db`/`Migration` errors, the shard consumer sends `{"type": "negativeAcknowledge", "messageId": "<msg_id>"}` up to `COMMAND_BUS_MAX_RETRIES` (default `5`); once exhausted, it persists the failure into `command_dead_letters`, forwards to `{topic}-dlq`, and ACKs the source frame (`TR-24`).
* On permanent domain errors (`Validation`/`NotFound`/`Refused`), the consumer persists the failure into `command_dead_letters`, forwards the envelope to `{topic}-dlq` via a cached WebSocket producer (attaching `properties.error` and HMAC signature when configured), verifies the broker's DLQ ACK (`result == "ok"`), and ACKs the source frame **only after** DLQ delivery succeeds (otherwise sends `negativeAcknowledge`).
* Duplicate redeliveries are absorbed by `(tenant_key, idempotency_key)` locks in `operations` (`TR-21`).

---

### 3.2 Outbound Ledger Event Topic (Transactional Outbox)

* **Topic:** `persistent://{PULSAR_OUTBOX_TOPIC}` (default `public/default/ledger-events`).
* **Producer Endpoint:** `{ws_base}/ws/v2/producer/persistent/{topic}`
* **Partition Key:** `{tenant_key}:{account_id}` (`TR-09` per-account ordering).
* **Sequence ID:** `event_outbox.seq` (monotonic per shard).

#### Producer WebSocket Frame

```json
{
  "payload": "<base64-encoded OutboxEvent JSON>",
  "key": "tenant-alpha:0195f0a1-0000-7000-8000-000000000002",
  "sequenceId": 42,
  "properties": {
    "event_id": "0195f0a1-0000-7000-8000-000000000099",
    "event_type": "wire",
    "schema_version": "1"
  }
}
```

#### `OutboxEvent` Payload Schema (`schema_version = 1`)

```json
{
  "event_id": "0195f0a1-0000-7000-8000-000000000099",
  "tenant_key": "tenant-alpha",
  "account_id": "0195f0a1-0000-7000-8000-000000000002",
  "currency": "USD",
  "event_type": "wire",
  "schema_version": 1,
  "payload": {
    "movement_id": "0195f0a1-0000-7000-8000-000000000055",
    "channel": "wire",
    "direction": "credit",
    "amount": "250.00",
    "currency": "USD",
    "value_date": "2026-06-01",
    "booking_date": "2026-06-01",
    "status": "cleared",
    "fee_breakdown": null,
    "withholding_tax": null,
    "fx_quote_id": null,
    "rate": null,
    "spread": null
  }
}
```

Downstream consumers deduplicate on `event_id` (`TR-08`, `DR-22`).

---

## 4. Back Office Operations API

See [back-office-spec.md](back-office-spec.md) and [back-office-openapi.yaml](back-office-openapi.yaml) for the full Back Office read, queue, AML override, reconciliation, audit export, integrity verification, and BFF/SPA architecture (`backoffice/`).
