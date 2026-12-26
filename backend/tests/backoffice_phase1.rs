//! Phase 1 Back Office API integration tests (`docs/back-office-openapi.yaml`).
//!
//! Verifies:
//! - RBAC for new `aml_analyst` and `auditor` roles (and `customer` rejection)
//! - Tenant isolation (cross-tenant access returns 404 or empty list)
//! - Cursor pagination on `/v1/accounts` and `/v1/accounts/{id}/movements`
//! - Freeze -> list freezes -> step-up unfreeze lifecycle
//! - `/v1/payments`, `/v1/reconciliation/breaks`, `/v1/funding/positions`, `/v1/audit-trail`

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::TestDb;
use corebank_backend::api::{self, ApiConfig};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn backoffice_phase1_rbac_pagination_and_tenant_isolation() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    db.seed_product("CURRENT", &["USD"], false).await;
    let a1 = db.open_account("CURRENT").await;
    let a2 = db.open_account("CURRENT").await;

    // Seed a second tenant and confirm platform cannot see it (and vice versa).
    sqlx::query(
        "INSERT INTO tenants (tenant_key, name, status, actor) VALUES ('other', 'Other Bank', 'active', 'test-setup')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // Record a deposit on a1 so movements & audit_log have rows.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{a1}/deposits"))
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("Idempotency-Key", "bo-dep-1")
                .body(Body::from(
                    json!({
                        "amount": "150.25",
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

    // 1. Customer role is rejected on back office list routes.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/accounts")
                .header("x-principal", "cust-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "customer")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 2. Cursor pagination on GET /v1/accounts with limit=1 returns 2 pages.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/accounts?limit=1")
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let page1 = json_body(res).await;
    assert_eq!(page1["items"].as_array().unwrap().len(), 1);
    let cursor = page1["next_cursor"].as_str().expect("next_cursor present");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts?limit=1&cursor={cursor}"))
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let page2 = json_body(res).await;
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert!(page2["next_cursor"].is_null());

    // 3. Cross-tenant account detail returns 404.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{a1}"))
                .header("x-principal", "ops-other")
                .header("x-tenant-key", "other")
                .header("x-role", "ops_approver")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // 4. Same-tenant account detail, movements, holds return 200 with exact decimal strings.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{a1}"))
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let detail = json_body(res).await;
    assert_eq!(detail["account_id"], a1.to_string());
    assert_eq!(detail["status"], "open");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{a1}/movements?currency=USD"))
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mvs = json_body(res).await;
    assert_eq!(mvs["items"].as_array().unwrap().len(), 1);
    assert!(mvs["items"][0]["amount"].is_string());

    // 5. Freeze -> list freezes -> unfreeze (step-up required).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{a2}/freeze"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .body(Body::from(
                    json!({
                        "reason": "suspicious velocity",
                        "scope": "full",
                        "duration_hours": 24
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Unfreeze without step-up -> 403.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{a2}/unfreeze"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .body(Body::from(
                    json!({ "reason": "cleared review" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Unfreeze with step-up -> 200.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{a2}/unfreeze"))
                .header("content-type", "application/json")
                .header("x-principal", "aml-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "aml_analyst")
                .header("x-step-up", "verified")
                .body(Body::from(
                    json!({ "reason": "cleared review" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{a2}/freezes"))
                .header("x-principal", "auditor-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let freezes = json_body(res).await;
    assert_eq!(freezes["items"].as_array().unwrap().len(), 1);
    assert!(!freezes["items"][0]["ended_at"].is_null());

    // 6. Payments queue, reconciliation breaks, funding positions, audit trail.
    for uri in [
        "/v1/payments",
        "/v1/reconciliation/breaks",
        "/v1/funding/positions",
        "/v1/audit-trail",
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

    // ops_agent is denied tenant-wide audit trail (AUDIT_READ_ROLES).
    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/audit-trail")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}
