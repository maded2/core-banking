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
        C2["Back Office BFF & Web SPA\n(backoffice/, 9-role RBAC)"]:::impl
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
        APP["Role: corebank_app\nSELECT / INSERT / UPDATE only\nFail-closed RLS"]:::data
        WRK["Role: corebank_worker\nBYPASSRLS (scheduler / relay)\nNo DELETE, TRUNCATE, or TRIGGER"]:::data
        MIG["Role: corebank_migrator\nDDL Owner (migrations 0001-0017)"]:::sec
        RLS["Fail-Closed RLS (28 tables)\n18 tenant + 9 core ledger + audit_log\nBound via app.tenant_key"]:::data
        CHAIN["Tamper Evidence\nAppend-only triggers\nprev_mac / tip_mac / key_id chain"]:::data
    end

    KMS -->|"API auth key"| AUTH
    KMS -->|"JWT & bus HMAC"| BUS
    KMS -->|"ledger MAC keyring"| CHAIN
    AUTH --> APP
    BUS --> WRK
    APP --> RLS
    WRK --> CHAIN
    RLS --> CHAIN
    MIG -.->|"schema bootstrap"| Storage
```

---

## Component Reference

| Component | Status | Purpose / Key Implementation Details |
| :--- | :--- | :--- |
| **API Gateway / Load Balancer** | Production infra | Terminates TLS, authenticates users/webhooks, signs requests with `AUTH_HMAC_SECRET`, and enforces per-tenant rate limiting. |
| **Public HTTP API (`LISTEN_ADDR`)** | Implemented | Axum `/v1/**` router ([routes.rs](../backend/src/api/routes.rs)) with length-prefixed HMAC-SHA256 request signing ([auth.rs](../backend/src/api/auth.rs)), `±60s` clock skew, RBAC (`Role`), `verify_account_access`, 256-byte header bounds, body/text limits, and security headers (`Cache-Control: no-store`, `Pragma: no-cache`, `X-Content-Type-Options: nosniff`). |
| **Back Office BFF & Web SPA (`backoffice/`)** | Implemented | Zero-dependency Node.js BFF + SPA ([server.mjs](../backoffice/src/server.mjs), [rbac.mjs](../backoffice/src/rbac.mjs)) with `HttpOnly; SameSite=Strict` cookies (plus `Secure` when `COOKIE_SECURE=true`), CSRF checks, fail-closed 9-role RBAC allowlist, server-side HMAC signing (`AUTH_HMAC_SECRET` never exposed to browser), and step-up MFA. |
| **Internal Ops Listener (`INTERNAL_LISTEN_ADDR`)** | Implemented | Serves `/healthz`, `/readyz`, and `/metrics` separately via `split_routers_with_shards`, sharing a single `Arc<ApiMetrics>` counter instance with the public `/v1/**` listener. |
| **Shared `ReplayCache` (Redis)** | Optional infra | Replaces the per-process 16-shard lock-striped `ReplayCache` ([auth.rs](../backend/src/api/auth.rs)) when running **2+ API replicas**. Single-replica deployments enforce `(tenant_key, principal, nonce)` scoping, `256,000` total capacity (`16,000`/shard), `10,000` per-tenant cap, `120s` TTL, and opportunistic pruning at 80% capacity via `ReplayStore`. |
| **Apache Pulsar (`wss://` + JWT)** | Implemented | Carries per-shard async commands (`ledger-commands-{shard_id}` + `{topic}-dlq`) and outbox events (`public/default/ledger-events`). Enforces `wss://` (outside dev), startup-validated `PULSAR_JWT_TOKEN`, HMAC command envelopes, and ACK-verified DLQ forwarding. |
| **Outbox Relay Worker** | Implemented | Polls `event_outbox` (`FOR UPDATE SKIP LOCKED`) per shard in [outbox_relay.rs](../backend/src/workers/outbox_relay.rs) and publishes in `seq` order to Pulsar (use `WORKER_DATABASE_URL` with `corebank_worker` in production). |
| **Command Bus Consumer** | Implemented | Per-shard `Key_Shared` consumer in [command_bus.rs](../backend/src/workers/command_bus.rs) verifying HMAC signatures and tenant ownership before executing commands; enforces `COMMAND_BUS_MAX_RETRIES` (default `5`), records failed commands in `command_dead_letters` (exposed at `/v1/ops/dead-letters`), and caches a DLQ WebSocket producer that verifies broker ACKs before ACKing source frames. |
| **Periodic Scheduler Worker** | Implemented | Runs under six per-job PostgreSQL advisory locks (`corebank-job-schedules`, `corebank-job-dormancy`, `corebank-job-fee-sweep`, `corebank-job-reconciliation`, `corebank-job-interest-accrual`, `corebank-job-interest-capitalisation`) in [scheduler.rs](../backend/src/workers/scheduler.rs) so independent jobs run concurrently across pods (`ENABLE_SCHEDULER=false` on API-only pods). |
| **Sharded PostgreSQL 16** | Implemented | Routed via `ShardRouter` ([db.rs](../backend/src/db.rs)) using `SHARD_URLS` and `TENANT_SHARDS` (FNV-1a consistent hashing for unlisted tenants). Enforces append-only `UPDATE`/`DELETE`/`TRUNCATE` triggers, `prev_mac`/`tip_mac`/`key_id` hash-chaining ([integrity.rs](../backend/src/service/integrity.rs)), and fail-closed RLS across 28 tables (18 tenant + 9 core ledger + `audit_log`; migrations `0001`–`0017`). |
| **DB Role Separation & Bootstrap** | Implemented | [setup_db_roles.sql](../backend/scripts/setup_db_roles.sql) and [bootstrap_db_security.sh](../backend/scripts/bootstrap_db_security.sh) separate `corebank_migrator` (DDL owner), `corebank_app` (API runtime, fail-closed RLS), and `corebank_worker` (`BYPASSRLS` for cross-tenant workers), verified via `make db-security-verify` (**12/12 checks**). |
| **Secrets Manager / KMS** | Production infra | Injects `AUTH_HMAC_SECRET`, `LEDGER_HMAC_SECRET` (cached once at startup via `OnceLock`), `COMMAND_BUS_HMAC_SECRET`, `PULSAR_JWT_TOKEN`, and DB credentials. |
| **Prometheus / Log Aggregator** | Production infra | Scrapes `/metrics` on `INTERNAL_LISTEN_ADDR` and ingests structured JSON logs (`LOG_FORMAT=json`). |

---

## Key Environment Variables

| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `DATABASE_URL` | API / Migrator | Primary PostgreSQL connection URL (required unless `ALLOW_INSECURE_DEV_AUTH=true`). |
| `WORKER_DATABASE_URL` | Workers | Optional dedicated PostgreSQL URL (`corebank_worker` with `BYPASSRLS`) for cross-tenant `scheduler` / `outbox_relay` / `command_bus`. |
| `SHARD_URLS` / `TENANT_SHARDS` | `ShardRouter` | Optional multi-shard PostgreSQL routing (FNV-1a consistent hashing for unmapped tenants). |
| `DB_SSL_MODE` / `DB_MAX_CONNECTIONS` / `DB_MIN_CONNECTIONS` / `DB_ACQUIRE_TIMEOUT_SECS` / `DB_IDLE_TIMEOUT_SECS` | `DatabaseConfig` | PostgreSQL TLS mode and pool sizing/timeouts (`20` / `2` / `10s` / `300s` defaults). |
| `RUN_MIGRATIONS` / `RUN_MIGRATIONS_ONLY` | Startup / Job | `RUN_MIGRATIONS=false` by default; `RUN_MIGRATIONS_ONLY=true` applies `sqlx` migrations across all shards and exits cleanly (for K8s PreSync Jobs). |
| `LISTEN_ADDR` | Public API | Socket address for `/v1/**` traffic (default `127.0.0.1:3000`). |
| `INTERNAL_LISTEN_ADDR` | Internal Ops | Optional dedicated socket address for `/healthz`, `/readyz`, `/metrics`. |
| `AUTH_HMAC_SECRET` | Public API | `>= 32`-byte HMAC secret verifying gateway/BFF-signed `/v1/**` requests. |
| `LEDGER_HMAC_SECRET` / `LEDGER_HMAC_KEY_ID` / `LEDGER_HMAC_RETIRED_KEYS` | Ledger Integrity | Active `>= 32`-byte HMAC secret, version ID (default `1`), and optional JSON map `{"1":"<old-secret>"}` for zero-downtime `MacKeyRing` rotation. |
| `COMMAND_BUS_HMAC_SECRET` / `COMMAND_BUS_MAX_RETRIES` | Command Bus | `>= 32`-byte HMAC secret signing Pulsar command envelopes and DLQ frames (required when `ENABLE_COMMAND_BUS=true`), and transient retry ceiling (default `5`) before dead-lettering to `command_dead_letters` + `{topic}-dlq`. |
| `PULSAR_ADMIN_URL` / `PULSAR_JWT_TOKEN` | Pulsar Workers | Pulsar base URL (`https://` / `wss://` enforced outside dev) and startup-validated Bearer JWT. |
| `ENABLE_SCHEDULER` / `ENABLE_OUTBOX_RELAY` / `ENABLE_COMMAND_BUS` | Workers | Feature flags (`ENABLE_SCHEDULER` defaults `true`, set `false` on stateless API-only pods; relay & bus default `false`). |
| `PULSAR_OUTBOX_TOPIC` / `PULSAR_COMMAND_TOPIC_PREFIX` / `PULSAR_COMMAND_SUBSCRIPTION` | Pulsar Workers | Topic and `Key_Shared` subscription naming overrides. |
| `ALLOW_INSECURE_DEV_AUTH` | Dev Only | Opt-in loopback-only bypass for local development (never set in production). |
| `LOG_FORMAT` / `RUST_LOG` | Observability | Structured `json` vs `text` logs and tracing filter directives. |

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
- **Scheduler:** Four per-job PostgreSQL advisory locks (`corebank-job-schedules`, `corebank-job-dormancy`, `corebank-job-fee-sweep`, `corebank-job-reconciliation`) guarantee each periodic job runs on at most one pod at a time while independent jobs run concurrently.

```bash
# Separate stateless API pods (corebank_app, ENABLE_SCHEDULER=false) from worker
# pods (WORKER_DATABASE_URL as corebank_worker with BYPASSRLS) — see deploy/k8s-example.yaml:
RUN_MIGRATIONS=false
DB_MAX_CONNECTIONS=10   # e.g. 6 pods × 10 = 60 max connections (or front with PgBouncer)
DB_MIN_CONNECTIONS=1

ENABLE_OUTBOX_RELAY=true
ENABLE_COMMAND_BUS=true
PULSAR_ADMIN_URL=https://pulsar.internal:8443
PULSAR_JWT_TOKEN=<jwt>
COMMAND_BUS_HMAC_SECRET=<>=32-byte-secret>
```

> **Multi-pod replay protection:** Today `ReplayCache` is a per-pod 16-shard lock-striped in-memory store behind `ReplayStore`. For strict cross-pod replay protection within the `±60s` clock-skew window, plug in a shared Redis-backed `ReplayStore` (`SET ... NX EX 120`).

### 3. Multiple Pods + Multiple Shards

Every pod loads `ShardRouter` from `SHARD_URLS` and `TENANT_SHARDS`, routes HTTP requests to the owning tenant's shard, and spawns per-shard workers (`outbox_relay`, `command_consumer`, `scheduler`) for every shard in `SHARD_URLS`.

```bash
RUN_MIGRATIONS=false

# JSON map of shard_id -> PostgreSQL URL (DATABASE_URL still required as fallback/default)
DATABASE_URL=postgres://corebank_app:<pass>@pg-shard-0:5432/corebank
SHARD_URLS='{"shard-0":"postgres://corebank_app:<pass>@pg-shard-0:5432/corebank","shard-1":"postgres://corebank_app:<pass>@pg-shard-1:5432/corebank"}'

# JSON map of tenant_key -> shard_id (unlisted tenants route via FNV-1a 64-bit consistent hashing)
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
