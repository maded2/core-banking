mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::db::ShardRouter;
use corebank_backend::error::Result;
use corebank_backend::service::outbox::OutboxEvent;
use corebank_backend::workers::command_bus::{InMemoryCommandBus, shard_command_topic};
use corebank_backend::workers::outbox_relay::{AsyncEventPublisher, drain_outbox_once};
use corebank_backend::workers::scheduler::{JobWatermarks, run_periodic_jobs_once};
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Default)]
struct RecordingAsyncPublisher {
    events: Vec<OutboxEvent>,
}

impl AsyncEventPublisher for RecordingAsyncPublisher {
    fn publish<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.events.push(event.clone());
            Ok(())
        })
    }
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn build_two_shard_router(db0: &common::TestDb, db1: &common::TestDb) -> ShardRouter {
    let mut shards = BTreeMap::new();
    shards.insert("shard-0".to_string(), db0.pool.clone());
    shards.insert("shard-1".to_string(), db1.pool.clone());

    let mut overrides = BTreeMap::new();
    overrides.insert("tenant-alpha".to_string(), "shard-0".to_string());
    overrides.insert("tenant-beta".to_string(), "shard-1".to_string());

    ShardRouter::from_shards(shards, "shard-0", overrides).expect("valid two-shard router")
}

#[tokio::test]
async fn multi_shard_api_routes_tenants_independently_and_aggregates_ops() {
    let shard0 = common::TestDb::new().await;
    let shard1 = common::TestDb::new().await;
    let router = build_two_shard_router(&shard0, &shard1);

    // Consistent hashing for unmapped tenants is deterministic.
    let s_unmapped_1 = router.shard_id_for_tenant("tenant-gamma").to_string();
    let s_unmapped_2 = router.shard_id_for_tenant("tenant-gamma").to_string();
    assert_eq!(s_unmapped_1, s_unmapped_2);

    let app = api::router_with_shards(router.clone(), ApiConfig::default());

    // /readyz checks all shards and reports shard count.
    let ready = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready.status(), StatusCode::OK);
    let ready_json = json_body(ready).await;
    assert_eq!(ready_json["status"], "ready");
    assert_eq!(ready_json["shards"], 2);

    // Register tenant-alpha (routed to shard-0) and tenant-beta (routed to shard-1).
    for (tenant, name) in [("tenant-alpha", "Alpha Bank"), ("tenant-beta", "Beta Bank")] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tenants")
                    .header("content-type", "application/json")
                    .header("x-principal", "platform-admin")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "platform_admin")
                    .body(Body::from(
                        json!({ "tenant_key": tenant, "name": name }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
    }

    // Verify physical isolation: tenant-alpha exists only on shard0, tenant-beta only on shard1.
    let alpha_on_0: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM tenants WHERE tenant_key = 'tenant-alpha'",
    )
    .fetch_one(&shard0.pool)
    .await
    .unwrap();
    let alpha_on_1: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM tenants WHERE tenant_key = 'tenant-alpha'",
    )
    .fetch_one(&shard1.pool)
    .await
    .unwrap();
    let beta_on_0: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM tenants WHERE tenant_key = 'tenant-beta'")
            .fetch_one(&shard0.pool)
            .await
            .unwrap();
    let beta_on_1: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM tenants WHERE tenant_key = 'tenant-beta'")
            .fetch_one(&shard1.pool)
            .await
            .unwrap();
    assert_eq!((alpha_on_0, alpha_on_1), (1, 0));
    assert_eq!((beta_on_0, beta_on_1), (0, 1));

    // Seed a product on each tenant's shard, open accounts via HTTP, and deposit.
    let mut accounts = Vec::new();
    for (tenant, db) in [("tenant-alpha", &shard0), ("tenant-beta", &shard1)] {
        db.seed_tenant_product(tenant, "CHK", &["USD"], false).await;

        let owner = Uuid::now_v7();
        let open_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/accounts")
                    .header("content-type", "application/json")
                    .header("x-principal", "ops-1")
                    .header("x-tenant-key", tenant)
                    .body(Body::from(
                        json!({
                            "product_code": "CHK",
                            "legal_owner": owner,
                            "opened_on": "2026-06-01"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(open_res.status(), StatusCode::CREATED);
        let acct_id: Uuid = json_body(open_res).await["account_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        accounts.push((tenant, acct_id));

        let dep_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/accounts/{acct_id}/deposits"))
                    .header("content-type", "application/json")
                    .header("x-principal", "teller-1")
                    .header("x-tenant-key", tenant)
                    .header("x-role", "ops_agent")
                    .header("idempotency-key", format!("dep-{tenant}-1"))
                    .body(Body::from(
                        json!({
                            "amount": "250.00",
                            "currency": "USD",
                            "channel": "wire",
                            "value_date": "2026-06-01",
                            "booking_date": "2026-06-01"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dep_res.status(), StatusCode::CREATED);
    }

    // pool_for_account resolves each account to its owning shard.
    let p0 = router.pool_for_account(accounts[0].1).await.unwrap();
    let p1 = router.pool_for_account(accounts[1].1).await.unwrap();
    let count_0: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM accounts WHERE id = $1")
        .bind(accounts[0].1)
        .fetch_one(p0)
        .await
        .unwrap();
    let count_1: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM accounts WHERE id = $1")
        .bind(accounts[1].1)
        .fetch_one(p1)
        .await
        .unwrap();
    assert_eq!((count_0, count_1), (1, 1));
    assert!(router.pool_for_account(Uuid::now_v7()).await.is_err());

    // /metrics aggregates unpublished outbox events across both shards.
    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(
        to_bytes(metrics_res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics_text.contains("corebank_shards_total 2"));
    assert!(metrics_text.contains("corebank_outbox_unpublished_events 2"));

    // Per-shard outbox relay drains only its own shard's events.
    let mut pub0 = RecordingAsyncPublisher::default();
    let drained0 = drain_outbox_once(&shard0.pool, &mut pub0, 10)
        .await
        .unwrap();
    assert_eq!(drained0, 1);
    assert_eq!(pub0.events[0].tenant_key, "tenant-alpha");

    let mut pub1 = RecordingAsyncPublisher::default();
    let drained1 = drain_outbox_once(&shard1.pool, &mut pub1, 10)
        .await
        .unwrap();
    assert_eq!(drained1, 1);
    assert_eq!(pub1.events[0].tenant_key, "tenant-beta");

    // Per-shard periodic scheduler runs independently on each shard.
    let as_of = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
    let mut wm0 = JobWatermarks::default();
    let mut wm1 = JobWatermarks::default();
    let rep0 = run_periodic_jobs_once(&shard0.pool, as_of, "sched-0", &mut wm0)
        .await
        .unwrap();
    let rep1 = run_periodic_jobs_once(&shard1.pool, as_of, "sched-1", &mut wm1)
        .await
        .unwrap();
    assert!(rep0.acquired_leader_lock);
    assert!(rep1.acquired_leader_lock);
}

#[tokio::test]
async fn event_outbox_is_natively_hash_partitioned_by_account_id() {
    let db = common::TestDb::new().await;

    let relkind: String = sqlx::query_scalar(
        "SELECT relkind::text FROM pg_class WHERE oid = 'event_outbox'::regclass",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(relkind, "p", "event_outbox must be a partitioned table");

    let partition_count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_inherits WHERE inhparent = 'event_outbox'::regclass",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(partition_count, 16);

    // Insert events across multiple accounts and verify rows land in leaf partitions.
    db.seed_product("CHK", &["USD"], false).await;
    let acct1 = db.open_account("CHK").await;
    let acct2 = db.open_account("CHK").await;

    db.fund_cleared(acct1, corebank_backend::money::Currency::Usd, "100.00")
        .await;
    db.fund_cleared(acct2, corebank_backend::money::Currency::Usd, "100.00")
        .await;

    let rows = sqlx::query(
        "SELECT tableoid::regclass::text AS leaf_partition, account_id \
         FROM event_outbox ORDER BY seq",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        let leaf: String = row.try_get("leaf_partition").unwrap();
        assert!(
            leaf.contains("event_outbox_p"),
            "expected leaf partition event_outbox_p*, got {leaf}"
        );
    }
}

#[tokio::test]
async fn http_edge_routes_commands_to_per_shard_topics_and_executes_asynchronously() {
    let shard0 = common::TestDb::new().await;
    let shard1 = common::TestDb::new().await;
    let router = build_two_shard_router(&shard0, &shard1);

    let bus = Arc::new(InMemoryCommandBus::new());
    let prefix = "public/default/ledger-commands";
    let app = api::router_with_shards_and_commands(
        router,
        ApiConfig::default(),
        bus.clone(),
        prefix.to_string(),
    );

    let topic0 = shard_command_topic(prefix, "shard-0");
    let topic1 = shard_command_topic(prefix, "shard-1");

    // 1. Register tenants at HTTP edge -> 202 Accepted, routed to per-shard topics.
    for (tenant, name, expected_topic) in [
        ("tenant-alpha", "Alpha Bank", &topic0),
        ("tenant-beta", "Beta Bank", &topic1),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tenants")
                    .header("content-type", "application/json")
                    .header("x-principal", "platform-admin")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "platform_admin")
                    .body(Body::from(
                        json!({ "tenant_key": tenant, "name": name }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED);
        let body = json_body(res).await;
        assert_eq!(body["status"], "accepted");
        assert_eq!(body["topic"], expected_topic.as_str());
    }

    assert_eq!(bus.topic_len(&topic0).await, 1);
    assert_eq!(bus.topic_len(&topic1).await, 1);

    // Not committed until each shard's consumer processes its topic.
    let pre_count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM tenants WHERE tenant_key = 'tenant-alpha'",
    )
    .fetch_one(&shard0.pool)
    .await
    .unwrap();
    assert_eq!(pre_count, 0);

    assert_eq!(bus.drain_topic(&topic0, &shard0.pool).await.unwrap(), 1);
    assert_eq!(bus.drain_topic(&topic1, &shard1.pool).await.unwrap(), 1);

    // 2. Seed products & open accounts, then deposit via HTTP edge -> 202 Accepted -> drain.
    for (tenant, db, topic) in [
        ("tenant-alpha", &shard0, &topic0),
        ("tenant-beta", &shard1, &topic1),
    ] {
        db.seed_tenant_product(tenant, "CHK", &["USD"], false).await;
        let owner = Uuid::now_v7();
        let opened = corebank_backend::service::accounts::open_account_in_tenant(
            &db.pool,
            tenant,
            corebank_backend::service::accounts::OpenAccountRequest {
                product_code: "CHK".to_string(),
                legal_owner: owner,
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(),
                actor: "setup".to_string(),
            },
        )
        .await
        .unwrap();
        let acct_id = opened.account.id;

        let dep_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/accounts/{acct_id}/deposits"))
                    .header("content-type", "application/json")
                    .header("x-principal", "teller-1")
                    .header("x-tenant-key", tenant)
                    .header("x-role", "ops_agent")
                    .header("idempotency-key", format!("async-dep-{tenant}"))
                    .body(Body::from(
                        json!({
                            "amount": "250.00",
                            "currency": "USD",
                            "channel": "wire",
                            "value_date": "2026-06-01",
                            "booking_date": "2026-06-01"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dep_res.status(), StatusCode::ACCEPTED);
        assert_eq!(json_body(dep_res).await["topic"], topic.as_str());

        assert_eq!(bus.drain_topic(topic, &db.pool).await.unwrap(), 1);

        // Read query hits the tenant's shard DB and sees the settled balance.
        let bal_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/accounts/{acct_id}/balances/USD"))
                    .header("x-principal", "reader-1")
                    .header("x-tenant-key", tenant)
                    .header("x-role", "ops_agent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bal_res.status(), StatusCode::OK);
        assert_eq!(json_body(bal_res).await["booked"], "250");
    }
}
