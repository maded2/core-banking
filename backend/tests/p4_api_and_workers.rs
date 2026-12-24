mod common;

use std::future::Future;
use std::pin::Pin;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use corebank_backend::api::auth::compute_auth_signature_for;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::db;
use corebank_backend::error::Result;
use corebank_backend::service::outbox::{self, OutboxEvent};
use corebank_backend::workers::outbox_relay::{AsyncEventPublisher, drain_outbox_once};
use corebank_backend::workers::scheduler::run_periodic_jobs_once;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn healthz_and_readyz_succeed() {
    let db = common::TestDb::new().await;
    let app = api::router(db.pool.clone());

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_body(res).await["status"], "ok");

    let res = app
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_body(res).await["status"], "ready");
}

#[tokio::test]
async fn api_enforces_auth_tenant_isolation_step_up_and_rfc9457_errors() {
    let db = common::TestDb::new().await;
    let app = api::router(db.pool.clone());

    // 1. Missing auth headers -> 401 RFC 9457 Problem Details
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauth.headers().get("content-type").unwrap(),
        "application/problem+json"
    );

    // Register tenant-a and tenant-b
    for t in ["tenant-a", "tenant-b"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tenants")
                    .header("content-type", "application/json")
                    .header("x-principal", "ops-admin")
                    .header("x-tenant-key", "platform")
                    .header("x-role", "platform_admin")
                    .body(Body::from(
                        json!({ "tenant_key": t, "name": t }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
    }
    db.seed_tenant_product("tenant-a", "CURRENT", &["GBP"], false)
        .await;

    // 2. Open account in tenant-a
    let owner_a = Uuid::now_v7();
    let owner_a_str = owner_a.to_string();
    let open_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/accounts")
                .header("content-type", "application/json")
                .header("x-principal", "onboarding")
                .header("x-tenant-key", "tenant-a")
                .body(Body::from(
                    json!({
                        "product_code": "CURRENT",
                        "legal_owner": owner_a,
                        "opened_on": "2026-01-01"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_res.status(), StatusCode::CREATED);
    let acct_id = json_body(open_res).await["account_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. Cross-tenant balance read -> 403 Forbidden
    let cross_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{acct_id}/balances/GBP"))
                .header("x-principal", "spy")
                .header("x-tenant-key", "tenant-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // S7: cross-tenant access returns 404, not 403, to avoid disclosing
    // the existence of another tenant's resources.
    assert_eq!(cross_res.status(), StatusCode::NOT_FOUND);

    // 4. Beneficiary creation without step-up -> 403 Forbidden; with step-up -> 201 Created
    let no_step_up = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct_id}/beneficiaries"))
                .header("content-type", "application/json")
                .header("x-principal", &owner_a_str)
                .header("x-tenant-key", "tenant-a")
                .body(Body::from(
                    json!({ "name": "Vendor", "currency": "GBP" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_step_up.status(), StatusCode::FORBIDDEN);

    let with_step_up = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct_id}/beneficiaries"))
                .header("content-type", "application/json")
                .header("x-principal", &owner_a_str)
                .header("x-tenant-key", "tenant-a")
                .header("x-step-up", "verified")
                .body(Body::from(
                    json!({ "name": "Vendor", "currency": "GBP" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(with_step_up.status(), StatusCode::CREATED);

    // 5. Validation error (negative deposit) -> 422, NotFound -> 404
    let bad_dep = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct_id}/deposits"))
                .header("content-type", "application/json")
                .header("x-principal", "teller")
                .header("x-tenant-key", "tenant-a")
                .header("x-role", "ops_agent")
                .body(Body::from(
                    json!({
                        "amount": "-10.00",
                        "currency": "GBP",
                        "channel": "wire",
                        "value_date": "2026-01-05",
                        "booking_date": "2026-01-05",
                        "idempotency_key": "bad-dep-1"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_dep.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let missing_acct = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{}/balances/GBP", Uuid::now_v7()))
                .header("x-principal", "cust-a")
                .header("x-tenant-key", "tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_acct.status(), StatusCode::NOT_FOUND);
}

#[derive(Default)]
struct MockAsyncPublisher {
    events: Vec<OutboxEvent>,
}

impl AsyncEventPublisher for MockAsyncPublisher {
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

#[tokio::test]
async fn outbox_relay_periodic_worker_and_url_redaction_work() {
    assert_eq!(
        db::redact_url("postgres://corebank:supersecret@db.internal:5432/corebank"),
        "postgres://***:***@db.internal:5432/corebank"
    );

    let db = common::TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, corebank_backend::money::Currency::Gbp, "100.00")
        .await;

    let mut publisher = MockAsyncPublisher::default();
    let drained = drain_outbox_once(&db.pool, &mut publisher, 50)
        .await
        .unwrap();
    assert!(drained >= 1);
    assert_eq!(publisher.events.len(), drained);

    let unpublished: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(unpublished, 0);

    let mut watermarks = corebank_backend::workers::scheduler::JobWatermarks::default();
    let report = run_periodic_jobs_once(&db.pool, d("2026-01-31"), "test-worker", &mut watermarks)
        .await
        .unwrap();
    assert!(report.acquired_leader_lock);
}

#[tokio::test]
async fn hmac_auth_metrics_expanded_routes_and_outbox_movement_id_work() {
    let db = common::TestDb::new().await;
    let secret = b"super-secret-gateway-key".to_vec();
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: Some(secret.clone()),
        },
    );

    // 1. Unsigned request -> 401
    let unsigned = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/tenants")
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .body(Body::from(
                    json!({ "tenant_key": "hmac-t", "name": "HMAC Bank" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);

    // 2. Signed request (R5 / C-1 / C-2: request-bound signature over method+path+query+role+idem+nonce+body) -> 201
    let ts = chrono::Utc::now().timestamp();
    let body_text = json!({ "tenant_key": "hmac-t", "name": "HMAC Bank" }).to_string();
    let sig = compute_auth_signature_for(
        &secret,
        "ops",
        "platform",
        "platform_admin",
        false,
        ts,
        "p4-nonce-1",
        "POST",
        "/v1/tenants",
        "",
        body_text.as_bytes(),
    );
    let signed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/tenants")
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "p4-nonce-1")
                .header("x-auth-signature", sig)
                .body(Body::from(body_text))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(signed.status(), StatusCode::CREATED);

    // 3. /metrics returns Prometheus counters and outbox gauge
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
    let bytes = to_bytes(metrics_res.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("corebank_http_requests_total"));
    assert!(text.contains("corebank_outbox_unpublished_events"));

    // 4. Freeze endpoint + outbox movement_id population
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, corebank_backend::money::Currency::Gbp, "50.00")
        .await;

    let linked_outbox: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox WHERE account_id = $1 AND movement_id IS NOT NULL",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(linked_outbox >= 1);
    let div = outbox::detect_divergence(&db.pool).await.unwrap();
    assert_eq!(div.movements_without_events, 0);
    assert_eq!(div.events_without_movements, 0);

    let freeze_body =
        json!({ "reason": "aml review", "scope": "full", "duration_hours": 24 }).to_string();
    let freeze_uri = format!("/v1/accounts/{acct}/freeze");
    let freeze_sig = compute_auth_signature_for(
        &secret,
        "compliance",
        "platform",
        "ops_agent",
        false,
        ts,
        "p4-nonce-2",
        "POST",
        &freeze_uri,
        "",
        freeze_body.as_bytes(),
    );
    let freeze_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(freeze_uri)
                .header("content-type", "application/json")
                .header("x-principal", "compliance")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "p4-nonce-2")
                .header("x-auth-signature", freeze_sig)
                .body(Body::from(freeze_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(freeze_res.status(), StatusCode::OK);
}
