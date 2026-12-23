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
| `LISTEN_ADDR` | `127.0.0.1:3000` | HTTP bind address. Non-loopback requires `AUTH_HMAC_SECRET`. |
| `AUTH_HMAC_SECRET` | *(unset)* | HMAC-SHA256 secret for verifying `x-auth-signature`. |
| `LEDGER_HMAC_SECRET` | *(dev fallback)* | HMAC-SHA256 secret for sealing and verifying `movements.row_mac` (`0008_ledger_integrity_hmac.sql`). |
| `DATABASE_URL` | `postgres://corebank:corebank_dev@localhost:5432/corebank` | Fallback single-shard PostgreSQL URL (`"default"`). |
| `SHARD_URLS` | *(unset)* | JSON map `{"shard_id": "postgres://..."}` for multi-cluster shards. |
| `TENANT_SHARDS` | *(unset)* | JSON map `{"tenant_key": "shard_id"}` pinning tenants to shards (unmapped tenants use FNV-1a consistent hashing). |
| `RUN_MIGRATIONS` | `false` | Set `true` on bootstrap to run `sqlx` migrations across all shards. |
| `ENABLE_COMMAND_BUS` | `false` | When `true`, command-routed write endpoints publish to per-shard Pulsar topics and return `202 Accepted`. |
| `PULSAR_ADMIN_URL` | `http://localhost:8080` | Pulsar HTTP/WebSocket admin base URL (`http(s)` → `ws(s)`). |
| `PULSAR_COMMAND_TOPIC_PREFIX` | `public/default/ledger-commands` | Prefix for per-shard command topics (`{prefix}-{shard_id}`). |
| `PULSAR_COMMAND_SUBSCRIPTION` | `corebank-shard-worker` | Pulsar `Key_Shared` subscription name for shard consumers. |
| `ENABLE_OUTBOX_RELAY` | `false` | When `true`, spawns one outbox relay task per shard. |
| `PULSAR_OUTBOX_TOPIC` | `public/default/ledger-events` | Pulsar topic for outbound `event_outbox` events. |

---

## 2. RESTful HTTP API

### 2.1 Authentication & Request Headers

All `/v1/**` endpoints require:

| Header | Required | Description |
|---|---|---|
| `x-principal` | Yes | Authenticated caller / actor identifier. |
| `x-tenant-key` | Yes | Tenant identifier used for authorization and shard routing. |
| `x-step-up` | Conditional | Set to `true`, `verified`, or `1` for step-up actions (e.g. `release_hold`). |
| `idempotency-key` | Conditional | Required on idempotent money-moving endpoints (`deposits`, `transfers`, `payments`, `batches`, `conversions/execute`) unless provided in body. |
| `x-auth-timestamp` | When `AUTH_HMAC_SECRET` is set | Unix epoch seconds (must be within replay window). |
| `x-auth-signature` | When `AUTH_HMAC_SECRET` is set | Hex HMAC-SHA256 over `{principal}\|{tenant_key}\|{step_up}\|{timestamp}\|{method}\|{path}\|{sha256_hex(body)}`. |

### 2.2 Error Format (RFC 9457)

Errors return `application/problem+json` with `type`, `title`, `status`, `detail`, and `instance`.

### 2.3 Synchronous vs. Event-Driven Responses

* **When `ENABLE_COMMAND_BUS=false` (default):** Write endpoints execute synchronously against the tenant's shard `PgPool` and return `200 OK` / `201 Created`.
* **When `ENABLE_COMMAND_BUS=true`:** Command-routed write endpoints (marked **Async `202`** below) publish a `CommandEnvelope` to the tenant's shard Pulsar topic and return immediately:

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
| `GET` | `/v1/accounts/{id}/balances/{currency}` | Sync `200` | Read booked, available, held, and pending balances. |
| `GET` | `/v1/accounts/{id}/audit-trail` | Sync `200` | Query account audit trail (`?from=&to=`). |
| `GET` | `/v1/accounts/{id}/statements` | Sync `200` | Generate account statement (`?currency=&from=&to=`). |
| `POST` | `/v1/accounts/{id}/close` | Async `202` / Sync `200` | Close account (`{residual_account?, on_date}`). |

#### Deposits, Transfers & FX
| Method | Path | Mode | Description |
|---|---|---|---|
| `POST` | `/v1/accounts/{id}/deposits` | Async `202` / Sync `201` | Record inbound deposit (`{amount, currency, channel, counterparty?, value_date, booking_date, source_of_funds?, idempotency_key?}`). |
| `POST` | `/v1/transfers` | Async `202` / Sync `201` | Atomic same-tenant internal transfer (`{from_account, to_account, amount, currency, reference?, value_date, idempotency_key?}`). |
| `POST` | `/v1/accounts/{id}/conversions/quote` | Sync `200` | Request FX conversion quote. |
| `POST` | `/v1/conversions/execute` | Sync `200` | Execute FX conversion against a quote. |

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
| `POST` | `/v1/accounts/{id}/holds/{movement_id}/release` | Async `202` / Sync `200` | Release fraud hold (requires `x-step-up`). |
| `POST` | `/v1/accounts/{id}/interest/accrue` | Sync `200` | Run daily interest accrual. |
| `POST` | `/v1/accounts/{id}/interest/capitalise` | Sync `200` | Capitalise accrued interest. |
| `POST` | `/v1/limits` | Sync `200` | Configure customer outflow limit. |
| `POST` | `/v1/fees/policies` | Sync `200` | Configure product fee policy. |
| `POST` | `/v1/change-authority/requests` | Sync `201` | Submit maker/checker change request. |
| `POST` | `/v1/change-authority/requests/{id}/approve` | Sync `200` | Approve change request. |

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
| `release_hold` | `hold_id: uuid` |

#### Consumer Ack / Nack & Idempotency

* On commit, the shard consumer sends `{"messageId": "<msg_id>"}`.
* On failure, the shard consumer sends `{"type": "negativeAcknowledge", "messageId": "<msg_id>"}`.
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
