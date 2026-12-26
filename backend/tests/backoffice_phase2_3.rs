//! Phase 2 & 3 Back Office API integration tests.

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::TestDb;
use corebank_backend::api::{self, ApiConfig};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn backoffice_phase2_aml_fraud_and_governance() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    db.seed_product("CURRENT", &["USD"], false).await;
    let acct = db.open_account("CURRENT").await;

    sqlx::query(
        "INSERT INTO tenants (tenant_key, name, status, actor) VALUES ('other', 'Other', 'active', 'test')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let our_block = Uuid::now_v7();
    let partner_block = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, 'block', 'SANCTIONS_MATCH', 'fuzzy match'), \
                ($3, 'funding_partner', $2, 'block', 'PARTNER_STOP', 'hard stop')",
    )
    .bind(our_block)
    .bind(acct)
    .bind(partner_block)
    .execute(&db.pool)
    .await
    .unwrap();

    // List screening decisions as aml_analyst.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/aml/screening-decisions?decision=block")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list = json_body(res).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let partner_item = items
        .iter()
        .find(|i| i["id"] == partner_block.to_string())
        .unwrap();
    assert_eq!(partner_item["overridable"], false);
    let our_item = items
        .iter()
        .find(|i| i["id"] == our_block.to_string())
        .unwrap();
    assert_eq!(our_item["overridable"], true);

    // Cross-tenant override -> 404.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/aml/screening-decisions/{our_block}/override"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-other")
                .header("x-tenant-key", "other")
                .header("x-role", "aml_analyst")
                .header("x-step-up", "verified")
                .body(Body::from(
                    json!({ "reason": "false positive" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Override without step-up -> 403.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/aml/screening-decisions/{our_block}/override"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .body(Body::from(
                    json!({ "reason": "false positive" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Funding partner block is a hard stop -> 409 Conflict.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/v1/aml/screening-decisions/{partner_block}/override"
                ))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .header("x-step-up", "verified")
                .body(Body::from(json!({ "reason": "try override" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);

    // Our block override succeeds with step-up.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/aml/screening-decisions/{our_block}/override"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .header("x-step-up", "verified")
                .body(Body::from(
                    json!({ "reason": "verified false positive" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Fraud settings PUT + GET.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/fraud/settings/hold_expiry_hours")
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .header("x-step-up", "verified")
                .body(Body::from(json!({ "value": 48 }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // SEC-11: fraud_setting_set and screening_block_overridden must populate tenant_key in audit_log.
    let tagged_audits: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action IN ('fraud_setting_set', 'screening_block_overridden') \
           AND tenant_key = 'platform'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(tagged_audits, 2);

    for uri in [
        "/v1/fraud/settings",
        "/v1/fraud/holds",
        "/v1/fraud/freezes",
        "/v1/change-authority/requests",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("x-principal", "auditor-1")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "auditor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected 200 for {uri}");
    }
}

#[tokio::test]
async fn backoffice_phase3_export_integrity_and_queues() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    db.seed_product("CURRENT", &["USD"], false).await;
    let acct = db.open_account("CURRENT").await;

    // Record a deposit so the balance exists and the MAC chain has a signed movement.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct}/deposits"))
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("Idempotency-Key", "p3-dep-1")
                .body(Body::from(
                    json!({
                        "amount": "100.00",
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
    assert_eq!(res.status(), StatusCode::CREATED);

    // Verify ledger hash-chain integrity.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct}/integrity/verify"))
                .header("content-type", "application/json")
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::from(json!({ "currency": "USD" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let report = json_body(res).await;
    assert_eq!(report["verified"], true);
    assert_eq!(report["checked_movements"], 1);
    assert_eq!(report["key_id"], 1);

    // SEC-01: fraud_analyst cannot invoke integrity/verify (aligned with ROLE_PERMISSIONS).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct}/integrity/verify"))
                .header("content-type", "application/json")
                .header("x-principal", "fraud-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "fraud_analyst")
                .body(Body::from(json!({ "currency": "USD" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // SEC-02: strictly read-only auditor is denied on money-movement endpoints.
    let acct2 = db.open_account("CURRENT").await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/transfers")
                .header("content-type", "application/json")
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .header("Idempotency-Key", "aud-xfer-denied")
                .body(Body::from(
                    json!({
                        "from_account": acct,
                        "to_account": acct2,
                        "amount": "10.00",
                        "currency": "USD",
                        "value_date": "2026-06-01"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // OPS-01: split_routers_with_shards shares ApiMetrics between public and internal /metrics.
    let (pub_app, int_app) = api::split_routers_with_shards(
        corebank_backend::db::ShardRouter::single(db.pool.clone()),
        ApiConfig {
            auth_hmac_secret: None,
        },
        None,
        "public/default/ledger-commands".to_string(),
    );
    let _ = pub_app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/accounts")
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let metrics_res = int_app
        .oneshot(
            Request::builder()
                .method("GET")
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
    assert!(
        metrics_text.contains("corebank_http_requests_total 1"),
        "expected shared counter >= 1 on internal /metrics, got:\n{metrics_text}"
    );

    // Audit trail CSV export includes X-Content-SHA256 header and logs itself.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/audit-trail/export?format=csv&from=2026-01-01&to=2026-12-31")
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().contains_key("x-content-sha256"));
    let csv = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    assert!(
        std::str::from_utf8(&csv)
            .unwrap()
            .starts_with("id,occurred_at,actor,")
    );

    let export_audits: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log WHERE action = 'audit_log_exported'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(export_audits, 1);

    // Phase 3 list queues.
    for uri in [
        format!("/v1/accounts/{acct}/batches"),
        format!("/v1/accounts/{acct}/schedules"),
        "/v1/disputes".to_string(),
        "/v1/reimbursement/claims".to_string(),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&uri)
                    .header("x-principal", "auditor-1")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "auditor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected 200 for {uri}");
    }
}
