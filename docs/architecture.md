# System Architecture & Infrastructure

This document describes the runtime and infrastructure architecture of `core-banking`, distinguishing components implemented in the repository today from optional/recommended production infrastructure.

---

## High-Level Architecture

A top-to-bottom view of how traffic, async events, and data flow through the system.

- **Solid boxes (blue/green):** Implemented in this repository
- **Dashed boxes (gray):** Production or optional infrastructure

```mermaid
flowchart TB
    classDef impl fill:#e8f4fd,stroke:#1f6feb,stroke-width:1.5px,color:#0d1117
    classDef data fill:#e6f6ec,stroke:#1a7f37,stroke-width:1.5px,color:#0d1117
    classDef infra fill:#f6f8fa,stroke:#6e7781,stroke-width:1.5px,stroke-dasharray: 5 5,color:#24292f

    subgraph Clients["1. Callers"]
        C1["Customer / Partner Apps"]:::infra
        C2["Ops / Admin Console"]:::infra
        C3["Scheme Webhooks"]:::infra
    end

    subgraph Edge["2. Edge"]
        GW["API Gateway / LB\nTLS + Rate Limiting\nHMAC Signer"]:::infra
    end

    subgraph Core["3. corebank-backend (Rust / Axum)"]
        API["Public API\n/v1/**\nAuth + RBAC"]:::impl
        OPS["Internal Ops\n/healthz /readyz\n/metrics"]:::impl
        WORKERS["Per-Shard Workers\nOutbox Relay\nCommand Consumer\nScheduler"]:::impl
    end

    subgraph Async["4. Messaging & Cache"]
        REDIS["Redis (optional)\nShared ReplayCache"]:::infra
        PULSAR["Apache Pulsar\nledger-commands (+DLQ)\nledger-events"]:::impl
    end

    subgraph DB["5. Sharded PostgreSQL 16"]
        PG["Shard DBs 0..N\nTriggers + MAC Chain\nFail-Closed RLS"]:::data
    end

    subgraph Out["6. Downstream & Ops"]
        GL["GL / Analytics\nAudit Consumers"]:::infra
        MON["Prometheus &\nJSON Logs"]:::infra
    end

    C1 & C2 & C3 --> GW
    GW --> API
    API -.->|"multi-replica nonce check"| REDIS
    API -->|"sync tx (begin_tenant_tx)"| PG
    API -->|"async commands"| PULSAR
    PULSAR -->|"Key_Shared"| WORKERS
    WORKERS -->|"read / write"| PG
    PG -->|"outbox poll"| WORKERS
    WORKERS -->|"ledger-events"| PULSAR
    PULSAR --> GL
    OPS --> MON
```

---

## Security & Trust Boundaries

How credentials, isolation, and tamper-evidence are enforced across the runtime and database layers.

```mermaid
flowchart TB
    classDef impl fill:#e8f4fd,stroke:#1f6feb,stroke-width:1.5px,color:#0d1117
    classDef data fill:#e6f6ec,stroke:#1a7f37,stroke-width:1.5px,color:#0d1117
    classDef sec fill:#fff8e1,stroke:#bf8700,stroke-width:1.5px,color:#0d1117

    KMS["Secrets Manager / Vault\n• AUTH_HMAC_SECRET (>= 32B)\n• LEDGER_HMAC_SECRET (>= 32B, cached once)\n• COMMAND_BUS_HMAC_SECRET (>= 32B)\n• PULSAR_JWT_TOKEN (validated at startup)"]:::sec

    subgraph Runtime["Application Trust Boundary"]
        AUTH["Request Verification\n• HMAC-SHA256 + +-60s skew\n• (tenant, principal, nonce) replay cache\n• Signed x-role RBAC + account access"]:::impl
        BUS["Command Bus Security\n• wss:// enforced outside dev\n• HMAC envelope + tenant re-check\n• ACK-verified DLQ forwarding"]:::impl
    end

    subgraph Storage["Database Trust Boundary (PostgreSQL 16)"]
        APP["Role: corebank_app\nSELECT / INSERT / UPDATE only\nNo DELETE, TRUNCATE, or TRIGGER"]:::data
        MIG["Role: corebank_migrator\nDDL Owner (migrations 0001-0012)"]:::sec
        RLS["Fail-Closed RLS (27 tables)\n17 tenant + 9 core ledger + audit_log\nBound via app.tenant_key"]:::data
        CHAIN["Tamper Evidence\nAppend-only triggers\nprev_mac / tip_mac hash chain"]:::data
    end

    KMS -->|"API auth key"| AUTH
    KMS -->|"JWT & bus HMAC"| BUS
    KMS -->|"ledger MAC key"| CHAIN
    AUTH --> APP
    BUS --> APP
    APP --> RLS
    RLS --> CHAIN
    MIG -.->|"schema bootstrap"| Storage
```

---

## Component Reference

| Component | Status | Purpose / Key Implementation Details |
| :--- | :--- | :--- |
| **API Gateway / Load Balancer** | Production infra | Terminates TLS, authenticates users/webhooks, signs requests with `AUTH_HMAC_SECRET`, and enforces per-tenant rate limiting. |
| **Public HTTP API (`LISTEN_ADDR`)** | Implemented | Axum `/v1/**` router ([routes.rs](../backend/src/api/routes.rs)) with length-prefixed HMAC-SHA256 request signing ([auth.rs](../backend/src/api/auth.rs)), `±60s` clock skew, RBAC (`Role`), `verify_account_access`, 256-byte header bounds, body/text limits, and security headers (`Cache-Control: no-store`, `Pragma: no-cache`, `X-Content-Type-Options: nosniff`). |
| **Internal Ops Listener (`INTERNAL_LISTEN_ADDR`)** | Implemented | Serves `/healthz`, `/readyz`, and `/metrics` separately; when configured, those routes are omitted from the public listener (`public_router_with_shards`). |
| **Shared `ReplayCache` (Redis)** | Optional infra | Replaces the per-process in-memory `HashMap` in [auth.rs](../backend/src/api/auth.rs) when running **2+ API replicas**. Single-replica deployments already enforce `(tenant_key, principal, nonce)` scoping, per-tenant quotas (`10,000`), and opportunistic pruning at 80% capacity. |
| **Apache Pulsar (`wss://` + JWT)** | Implemented | Carries per-shard async commands (`ledger-commands-{shard_id}` + `{topic}-dlq`) and outbox events (`public/default/ledger-events`). Enforces `wss://` (outside dev), startup-validated `PULSAR_JWT_TOKEN`, HMAC command envelopes, and ACK-verified DLQ forwarding. |
| **Outbox Relay Worker** | Implemented | Polls `event_outbox` (`FOR UPDATE SKIP LOCKED`) per shard in [outbox_relay.rs](../backend/src/workers/outbox_relay.rs) and publishes in `seq` order to Pulsar. |
| **Command Bus Consumer** | Implemented | Per-shard `Key_Shared` consumer in [command_bus.rs](../backend/src/workers/command_bus.rs) verifying HMAC signatures and tenant ownership before executing commands; caches a DLQ WebSocket producer and verifies DLQ ACKs before ACKing source frames. |
| **Periodic Scheduler Worker** | Implemented | Runs under a PostgreSQL advisory lock in [scheduler.rs](../backend/src/workers/scheduler.rs) for due schedules, dormancy scans, daily fee sweeps, and hourly reconciliation. |
| **Sharded PostgreSQL 16** | Implemented | Routed via `ShardRouter` ([db.rs](../backend/src/db.rs)) using `SHARD_URLS` and `TENANT_SHARDS`. Enforces append-only `UPDATE`/`DELETE`/`TRUNCATE` triggers, `prev_mac`/`tip_mac` hash-chaining ([integrity.rs](../backend/src/service/integrity.rs)), and fail-closed RLS across 17 tenant-scoped tables, 9 core account/ledger tables, and `audit_log` (migrations `0009`–`0012`). |
| **DB Role Separation & Bootstrap** | Implemented | [setup_db_roles.sql](../backend/scripts/setup_db_roles.sql) and [bootstrap_db_security.sh](../backend/scripts/bootstrap_db_security.sh) separate `corebank_migrator` (DDL owner) from `corebank_app` (runtime least-privilege role: no `DELETE`, `TRUNCATE`, or `TRIGGER`), verified via `make db-security-verify`. |
| **Secrets Manager / KMS** | Production infra | Injects `AUTH_HMAC_SECRET`, `LEDGER_HMAC_SECRET` (cached once at startup via `OnceLock`), `COMMAND_BUS_HMAC_SECRET`, `PULSAR_JWT_TOKEN`, and DB credentials. |
| **Prometheus / Log Aggregator** | Production infra | Scrapes `/metrics` on `INTERNAL_LISTEN_ADDR` and ingests structured JSON logs (`LOG_FORMAT=json`). |

---

## Key Environment Variables

| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `DATABASE_URL` | API / Workers | Primary PostgreSQL connection URL (required unless `ALLOW_INSECURE_DEV_AUTH=true`). |
| `SHARD_URLS` / `TENANT_SHARDS` | `ShardRouter` | Optional multi-shard PostgreSQL routing. |
| `DB_SSL_MODE` | `DatabaseConfig` | TLS mode for PostgreSQL connections (applied unconditionally). |
| `LISTEN_ADDR` | Public API | Socket address for `/v1/**` traffic (default `127.0.0.1:3000`). |
| `INTERNAL_LISTEN_ADDR` | Internal Ops | Optional dedicated socket address for `/healthz`, `/readyz`, `/metrics`. |
| `AUTH_HMAC_SECRET` | Public API | `>= 32`-byte HMAC secret verifying gateway-signed `/v1/**` requests. |
| `LEDGER_HMAC_SECRET` | Ledger Integrity | `>= 32`-byte HMAC secret signing `movements.row_mac` / `balances.tip_mac` chains. |
| `COMMAND_BUS_HMAC_SECRET` | Command Bus | `>= 32`-byte HMAC secret signing Pulsar command envelopes and DLQ frames (required when `ENABLE_COMMAND_BUS=true`). |
| `PULSAR_ADMIN_URL` | Pulsar Workers | Pulsar base URL (`https://` / `wss://` enforced outside dev). |
| `PULSAR_JWT_TOKEN` | Pulsar Workers | Optional Bearer JWT validated once at startup for Pulsar WebSocket connections. |
| `ENABLE_OUTBOX_RELAY` | Outbox Relay | Enables per-shard `event_outbox` → Pulsar publishing (`true`). |
| `ENABLE_COMMAND_BUS` | Command Bus | Enables async per-shard command publishing & consumption (`true`). |
| `ALLOW_INSECURE_DEV_AUTH` | Dev Only | Opt-in loopback-only bypass for local development (never set in production). |
| `LOG_FORMAT` | Observability | Set to `json` for structured JSON logs. |

---

## Deployment Topologies & Configuration

### Topology Comparison

| Topology | API Replicas | Shards | `ReplayCache` | Migrations | Connection Pooling |
| :--- | :---: | :---: | :--- | :--- | :--- |
| **1. Single Pod + Single Shard** | `1` | `1` | In-memory (built-in) | On startup or Job | Direct (`DB_MAX_CONNECTIONS=20`) |
| **2. Multi-Pod + Single Shard** | `2..N` | `1` | Shared Redis recommended | `RUN_MIGRATIONS=false` + K8s `Job` | Size `pods × DB_MAX_CONNECTIONS` or PgBouncer |
| **3. Multi-Pod + Multi-Shard** | `2..N` | `2..M` | Shared Redis recommended | `RUN_MIGRATIONS=false` + K8s `Job` per shard | Size `pods × shards × DB_MAX_CONNECTIONS` or PgBouncer per shard |

### 1. Single Pod + Single Shard

Simplest setup for small deployments or staging. Leave `SHARD_URLS` and `TENANT_SHARDS` unset so `ShardRouter` uses `DATABASE_URL` as the `"default"` shard.

```bash
LISTEN_ADDR=0.0.0.0:3000
INTERNAL_LISTEN_ADDR=0.0.0.0:9090

DATABASE_URL=postgres://corebank_app:<pass>@postgres:5432/corebank
DB_SSL_MODE=require
DB_MAX_CONNECTIONS=20
DB_MIN_CONNECTIONS=2
RUN_MIGRATIONS=false   # run schema bootstrap as a separate job with corebank_migrator

AUTH_HMAC_SECRET=<>=32-byte-secret>
LEDGER_HMAC_SECRET=<>=32-byte-secret>
LOG_FORMAT=json
```

### 2. Multiple Pods + Single Shard (Kubernetes HA)

All pods connect to the same PostgreSQL database and coordinate safely:
- **HTTP API:** Stateless behind a K8s `Service`/`Ingress`.
- **Command Consumers:** Pulsar `Key_Shared` distributes load across pods while preserving `{tenant_key}:{account_id}` ordering.
- **Outbox Relay:** `FOR UPDATE SKIP LOCKED` prevents pods from publishing the same outbox row twice.
- **Scheduler:** PostgreSQL advisory lock (`corebank-periodic-worker`) guarantees only one pod runs each periodic pass.

```bash
# Same core env as Topology 1, plus:
RUN_MIGRATIONS=false
DB_MAX_CONNECTIONS=10   # e.g. 6 pods × 10 = 60 max connections (or front with PgBouncer)
DB_MIN_CONNECTIONS=1

ENABLE_OUTBOX_RELAY=true
ENABLE_COMMAND_BUS=true
PULSAR_ADMIN_URL=https://pulsar.internal:8443
PULSAR_JWT_TOKEN=<jwt>
COMMAND_BUS_HMAC_SECRET=<>=32-byte-secret>
```

> **Multi-pod replay protection:** Today `ReplayCache` is an in-memory `HashMap` per pod. For strict cross-pod replay protection within the `±60s` clock-skew window, deploy a shared Redis-backed `ReplayCache` (`SET ... NX EX 120`).

### 3. Multiple Pods + Multiple Shards

Every pod loads `ShardRouter` from `SHARD_URLS` and `TENANT_SHARDS`, routes HTTP requests to the owning tenant's shard, and spawns per-shard workers (`outbox_relay`, `command_consumer`, `scheduler`) for every shard in `SHARD_URLS`.

```bash
RUN_MIGRATIONS=false

# JSON map of shard_id -> PostgreSQL URL (DATABASE_URL still required as fallback/default)
DATABASE_URL=postgres://corebank_app:<pass>@pg-shard-0:5432/corebank
SHARD_URLS='{"shard-0":"postgres://corebank_app:<pass>@pg-shard-0:5432/corebank","shard-1":"postgres://corebank_app:<pass>@pg-shard-1:5432/corebank"}'

# JSON map of tenant_key -> shard_id (unlisted tenants fall back to the first/default shard)
TENANT_SHARDS='{"acme":"shard-0","globex":"shard-1"}'

# Connection budget: pods × shards × DB_MAX_CONNECTIONS
# Example: 4 pods × 2 shards × 8 = 64 total connections (use PgBouncer for larger fleets)
DB_MAX_CONNECTIONS=8
DB_MIN_CONNECTIONS=1
DB_SSL_MODE=require

# Per-shard Pulsar topics resolve to: {prefix}-{shard_id}
ENABLE_OUTBOX_RELAY=true
ENABLE_COMMAND_BUS=true
PULSAR_ADMIN_URL=https://pulsar.internal:8443
PULSAR_JWT_TOKEN=<jwt>
PULSAR_COMMAND_TOPIC_PREFIX=public/default/ledger-commands
PULSAR_COMMAND_SUBSCRIPTION=corebank-shard-worker
COMMAND_BUS_HMAC_SECRET=<>=32-byte-secret>

AUTH_HMAC_SECRET=<>=32-byte-secret>
LEDGER_HMAC_SECRET=<>=32-byte-secret>
INTERNAL_LISTEN_ADDR=0.0.0.0:9090
LOG_FORMAT=json
```

> **Scaling beyond ~10 shards:** Instead of every pod connecting to every shard, deploy separate K8s `Deployment`s per shard subset (each with its own slice of `SHARD_URLS`) behind tenant-aware ingress routing.

### Kubernetes Operational Checklist

- **Probes:** Point `livenessProbe` to `INTERNAL_LISTEN_ADDR` `/healthz` and `readinessProbe` to `/readyz`; scrape Prometheus metrics from `/metrics`. Never expose `INTERNAL_LISTEN_ADDR` on the public Ingress.
- **Migrations:** Run `corebank_migrator` once per shard in a pre-rollout K8s `Job` (with `RUN_MIGRATIONS=false` on API/worker pods), then verify least-privilege + RLS via `backend/scripts/bootstrap_db_security.sh --verify-only`.
- **Connection Pool Formula:** Keep `max_pods × num_shards × DB_MAX_CONNECTIONS` comfortably below each shard's PostgreSQL `max_connections` (or deploy PgBouncer in transaction-pooling mode).
- **Graceful Shutdown:** Pods handle `SIGTERM` and drain active HTTP requests and worker loops cleanly before exit.

---

## Related Documentation

- [API & Pulsar Messaging](api-and-pulsar-messaging.md)
- [Database Schema](database-schema.md)
- [Kubernetes Example Manifests](../deploy/k8s-example.yaml)
- [Repository README](../README.md)
