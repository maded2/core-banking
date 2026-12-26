# Technical Requirements

**Version:** 0.1 — first technical statement of requirements
**Companion to:** `problem-analysis.md` v0.3
**Scope:** Technical constraints the solution must satisfy. These are *requirements*, not designs: they state what must be true and what must be provable, not how.

> Six technical constraints were stated. Recorded as **TR-01 … TR-06**. Writing them down and incorporating `DR-20` / `DR-21` exposed **18 consequences** they force (**TR-07 … TR-24**) and **9 tensions** that cannot all be satisfied simultaneously (**T-1 … T-9**). The tensions are the useful part: each one is a decision that will otherwise be made accidentally by whoever builds first.

---

## 1. Stated requirements

| ID | Requirement | Level |
|---|---|---|
| TR-01 | The solution is **cloud-hosted**. No capability may require on-premises infrastructure to function. | MUST |
| TR-02 | **Everything is API-driven.** Every capability reachable by a channel, a tenant, or an operator is reachable through a documented API, versioned and independently authorisable. | MUST |
| TR-03 | **99.99% availability** (≈52 minutes unplanned downtime per year) for money-moving functions, deployed across **multiple availability zones**, with **regional replication**. | MUST |
| TR-04 | A **separate web UI** sits on top of the API. The UI holds no privileged path to data or behaviour. | MUST |
| TR-05 | **ACID relational database**, PostgreSQL on AWS RDS. | MUST |
| TR-06 | **All business events are published to a messaging platform** (Kafka or Pulsar) for downstream consumption. | MUST |

---

## 2. Consequences these force

Each is a requirement that follows from the six above. They are stated so that "cloud", "API-driven" and "events" cannot be satisfied in name only.

| ID | Requirement | Follows from | Level |
|---|---|---|---|
| TR-07 | **Data residency is a first-class attribute.** Every record belongs to a tenant and a jurisdiction; replication topology must not move a tenant's data outside its permitted region, even for availability. | TR-01, TR-03 + DR-07 | MUST |
| TR-08 | **Consistency between committed state and published events is enforced, not hoped for.** No committed money movement may be missing from the event stream; no event may exist for a movement that did not commit. Divergence must be detectable by reconciliation. | TR-05, TR-06 | MUST |
| TR-09 | **Event ordering is guaranteed per account** (and per currency balance), so that any consumer reconstructing a balance arrives at the same answer as the ledger, regardless of partition or replay. | TR-06, NFR-08 | MUST |
| TR-10 | **Events are a governed contract**: canonical catalogue, versioned schemas, per-tenant isolation, and a retention period that matches FR-907. A schema change must not silently alter a consumer's meaning. | TR-06, FR-1113, NFR-19 | MUST |
| TR-11 | **External scheme interfaces may be file or batch, and must not bypass validation.** SWIFT messages, scheme batch files and cheque clearing files enter through the same validation path as API calls, and are normalised at the boundary. "API-driven" applies to the system's own capability, not to the schemes' transports. | TR-02, FR-401, FR-409 | MUST |
| TR-12 | **Authentication, authorisation and step-up are enforced by the API, never by the UI.** The UI is one client among several; a rule that exists only in the UI does not exist. | TR-02, TR-04 | MUST |
| TR-13 | **Money-moving state is append-only.** Updates to posted movements, balances derived from them, and issued statements are prohibited; corrections are new records. The database must make this enforceable, not merely conventional. | TR-05, FR-901, FR-902 | MUST |
| TR-14 | **Every batch operation is restartable without double effect** — month-end capitalisation, interest posting, statement generation, bulk payments. Restart after a failure must be idempotent per balance, per period, per item. | TR-03, TR-05, FR-601, FR-409 | MUST |
| TR-15 | **The database is sharded, keyed on tenant**, so that every operation between accounts of the same tenant — including internal transfers and limit checks — executes within a single shard. ⟦DR-20⟧ | TR-05, FR-501 | MUST |
| TR-16 | **No distributed transaction in the payment path.** Any operation that requires two-phase commit across shards is a modelling error, not a throughput problem. | TR-15, TR-03 | MUST |
| TR-17 | **Cross-tenant value movement is a payment between legal entities**, with a hand-over point, a status and two-sided reconciliation — never a transfer. | TR-15, FR-507, Q-41 | MUST |
| TR-18 | **Reporting figures may not be produced by joining shards transactionally.** Platform-level aggregates have their own path and their own staleness allowance. | TR-15, C2 | MUST |
| TR-19 | **The API acknowledges; it does not settle.** A submission returns a status handle immediately; the outcome arrives as an event. No response may imply settlement, and none may block until processing completes. ⟦DR-21⟧ | TR-02, DR-21 | MUST |
| TR-20 | **Commands and events are separate streams.** Commands are never replayed into execution; events are freely replayable. | DR-21, TR-08 | MUST |
| TR-21 | **Every command carries an idempotency key**; a duplicate returns the original outcome and moves no money. | DR-21, FR-411 | MUST |
| TR-22 | **Submission reserves capacity** — the balance or limit is held at acceptance, not only checked at processing. | DR-21, FR-405 | MUST |
| TR-23 | **One commercial intent is one atomic transaction.** An internal transfer debits and credits within a single shard-local commit; it is never two messages. | DR-21, TR-16, FR-505 | MUST |
| TR-24 | **Stuck messages are visible, aged and owned.** Exhausted retries and dead-letters land in suspense with an age and an operator queue — never dropped. | DR-21, FR-906 | MUST |

---

## 3. Tensions — decisions that must be made explicitly

None of these can be resolved by the six stated requirements; each is a trade-off with a customer-visible or legal consequence.

### T-1 — Synchronous cross-region writes versus latency

| | |
|---|---|
| **The conflict** | "ACID" plus "regional replication" invites synchronous commit across regions. Every write then pays the inter-region round trip (tens of milliseconds), multiplied by however many writes a payment needs. |
| **What must be decided** | **RPO per data class**, and whether cross-region write confirmation is required for money movements or only for reporting and backups. |
| **Why it matters** | RPO = 0 across regions cannot coexist with low-latency writes on a single writer. Promising both means the latency floor silently becomes a product constraint — and instant payments are measured in seconds, with many accounts and many checks per payment. |

### T-2 — 99.99% platform availability versus scheme and vendor windows

| | |
|---|---|
| **The conflict** | NFR-04 already caps availability at the vendor's and the scheme's. A 99.99% platform number is real, but it is not the customer-facing promise. |
| **What must be decided** | Which **functions** carry 99.99%, and what is published for the rest. Batch and schedule functions do not need it; payment submission does. |
| **Why it matters** | Advertising 99.99% "for payments" while a rail is closed over a weekend is a false claim that will be quoted back. SC-17 already forbids promising instant where no instant route exists; the same discipline applies to availability. |

### T-3 — Replication versus residency

| | |
|---|---|
| **The conflict** | "Regional replication" and "tenant data may not leave its jurisdiction" are compatible only if replication respects residency — which may mean a *different* topology per tenant, not one global one. |
| **What must be decided** | Whether residency is enforced at tenant level (TR-07) or at platform level. Tenant-level is the only version compatible with BaaS across jurisdictions. |
| **Why it matters** | A cross-border replica is a legal breach even when it is an availability feature. |

### T-4 — The event stream versus the ledger as sources of truth

| | |
|---|---|
| **The conflict** | If downstream reporting, statements or fraud monitoring consume events, then the event stream becomes an operational source of truth — but the ledger is the authoritative one. Two truths will disagree eventually. |
| **What must be decided** | What is derivable from events and what must be read from the ledger; and how a divergence is detected and corrected. |
| **Why it matters** | TR-08 makes divergence detectable; without a stated rule on which side is authoritative, reconciliation becomes an argument. |

### T-5 — Event payloads versus personal data and tenancy

| | |
|---|---|
| **The conflict** | Business events carry customer identifiers and amounts. A shared bus is a wider attack surface than a database, and retention obligations cut both ways: keep long enough to defend, not so long that personal data outlives its purpose. |
| **What must be decided** | Whether topics are per tenant or shared with tenant-scoped keys, and what personal data is allowed in an event versus referenced. |
| **Why it matters** | BR-26 (tenant isolation) applies to the bus, not only the database. A shared topic with a filtering bug is an information breach. |

### T-6 — Month-end capitalisation versus ACID write throughput
| | |
|---|---|
| **The conflict** | Capitalisation posts per balance per currency — the largest write burst in the system, concentrated in one banking day per market, with eight calendars. |
| **What must be decided** | The throughput requirement for that window and the acceptable duration; and whether capitalisation may span the day boundary. |
| **Why it matters** | ACID guarantees are easy to keep and hard to keep *fast*. If month-end takes 14 hours, the availability target is met and the customer still gets their interest late. |

---

### T-7 — Sharding versus cross-shard guarantees

| | |
|---|---|
| **The conflict** | Sharding buys throughput and blast-radius reduction, and charges for it in distributed correctness: transfers, limit checks and consolidated statements all become cross-shard problems unless the key is chosen carefully. |
| **What must be decided** | The shard key (DR-20 decides **`tenant_key`** for physical DB clusters, with **`account_id`** for in-shard `HASH` partitioning and Pulsar message keys), and the prohibition on distributed transactions in the payment path. |
| **Why it matters** | A shard key of account or customer would put a two-phase commit in the highest-volume write in the system, making the 99.99% target and the failover story incompatible with each other. |

### T-8 — Sharding versus month-end burst and hot tenants

| | |
|---|---|
| **The conflict** | Capitalisation is the system's largest write burst and is shard-local (good). But one large tenant concentrates that burst on one shard, while pooled small tenants share one shard's capacity. |
| **What must be decided** | The pooling policy and the capitalisation window per market (T-6, TQ-05), now constrained by per-shard capacity. |
| **Why it matters** | A pooled shard turns one tenant's month-end into several tenants' latency. |

### T-9 — Asynchronous processing versus the promise of immediacy

| | |
|---|---|
| **The conflict** | Message-driven processing makes "accepted" and "processed" two different moments. Customers experience that gap as the payment being stuck, and instant rails measure the whole gap against a seconds-long deadline. |
| **What must be decided** | The **queueing budget per rail**, and how much of the customer promise is "we accepted it" versus "it is with the scheme". |
| **Why it matters** | A currency whose queueing budget exceeds its rail's window cannot honestly be called instant (FR-420), and a "Pending" that lasts longer than the rail's settlement time means the delay is ours, not the scheme's. |

---

## 4. Open technical questions

| ID | Question | Blocks | Owner |
|---|---|---|---|
| TQ-01 | **RPO/RTO per data class** — posted movements, balances, statements, event stream, configuration. | TR-03, T-1 | Architecture + Risk |
| TQ-02 | **Tenant isolation model** in the database — and how SC-16 is *proved* rather than asserted. | TR-05, TR-07, BR-26 | Architecture + Compliance |
| TQ-03 | **What may be derived from events** versus read from the ledger (T-4). | TR-06, TR-08 | Finance + Architecture |
| TQ-04 | **Personal data in events** — referenced or embedded; retention per event type. | TR-10, NFR-11 | Compliance |
| TQ-05 | **Month-end capitalisation window** — target duration, per market, with eight calendars. | TR-14, T-6 | Architecture + Finance |
| TQ-06 | **Availability by function**, not platform-wide (T-2): which functions carry 99.99%. | TR-03, NFR-04 | Business |
| TQ-07 | **Region topology per tenant** (T-3) — single global, or per-jurisdiction. | TR-07 | Architecture + Compliance |
| TQ-08 | **Tenant sizing and pooling policy** — resolved to dedicated DB cluster per tenant by default (`SHARD_URLS` / `TENANT_SHARDS`); pooled shards remain supported for small tenants (SC-16). | TR-15, C3 | Architecture + Compliance |
| TQ-09 | **Cross-tenant movement** — permitted, prohibited, or permitted only as a payment between tenants? | TR-17, Q-41 | Product + Legal |
| TQ-10 | **Which queries may cross shards**, and what staleness is acceptable for each (reporting, protection, FX position). | TR-18, T-4 | Finance + Architecture |
| TQ-11 | **Queueing budget per currency and rail** — what share of the instant deadline is ours before the scheme sees it? | TR-19, T-9, FR-420 | Architecture + Product |
| TQ-12 | **Dead-letter and stuck-payment policy** — retry limits (`COMMAND_BUS_MAX_RETRIES`, default `5`), ageing (`age_seconds`), ownership, and operator resolution are implemented via `command_dead_letters` + `/v1/ops/dead-letters` (`0017`); SLA escalation thresholds per market remain an Ops/Risk policy choice. | TR-24 | Ops + Risk |

## 5. Interaction with existing decisions

| Decision | Effect |
|---|---|
| **DR-07** (three modes, per-tenant parameters) | TR-07 and TR-10 turn tenant-scoping from a configuration concern into a data-residency and event-contract concern |
| **DR-08** (source-agnostic migration) | Mapping artefacts (FR-1113) are naturally versioned event schemas; migration and event governance should share one versioning discipline |
| **DR-17/DR-18** (vendor, scheme, funding banks) | TR-11's file/batch boundary is where scheme reality lives; TR-03's target cannot be met for a currency whose scheme is closed |
| **DR-19** (three states) | Event stream must carry the *event* (returned, recalled) separately from the state, or FR-402a is defeated downstream |
| **FR-901/FR-902** (evidence) | TR-13 makes append-only structural rather than procedural; TR-08 makes the event trail provable against the ledger |

---

## 6. What this document does not decide

Instance sizing, replication topology per region, and downstream reporting projections remain open under **TQ-01 … TQ-12** (`TQ-08` is resolved via `DR-20`: tenant-keyed physical DB clusters with `HASH (account_id)` in-shard outbox partitioning and Pulsar command/event topics; `TR-07` physical residency, `TR-11` external scheme file parsers, and `TR-18` cross-shard platform reporting remain explicitly staged against `TQ-07` and `TQ-10`). Decisions with customer-visible or legal consequences should be recorded in `decisions.md` when made.
