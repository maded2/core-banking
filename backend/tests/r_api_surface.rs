//! R11 — HTTP API surface (ATDD RED phase).
//!
//! Acceptance criteria:
//!  1. `Idempotency-Key` header is accepted in place of the body field on
//!     deposit/payment/transfer/conversion/batch commands; an empty header
//!     is a 400.
//!  2. The payment lifecycle is reachable over HTTP: submit -> scheme status
//!     -> payment status -> return.
//!  3. Beneficiaries can be listed; migration openings and control totals
//!     can be staged over HTTP.

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::TestDb;
use corebank_backend::api::{self, ApiConfig};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn idempotency_key_header_is_accepted_and_empty_header_is_400() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    // Header-only (no body idempotency_key) must work.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct}/deposits"))
                .header("content-type", "application/json")
                .header("x-principal", "teller")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("Idempotency-Key", "hdr-dep-1")
                .body(Body::from(
                    json!({
                        "amount": "25.00", "currency": "GBP", "channel": "wire",
                        "value_date": "2026-01-10", "booking_date": "2026-01-10"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::CREATED,
        "header key must be accepted"
    );

    // Empty header must be a 400.
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct}/deposits"))
                .header("content-type", "application/json")
                .header("x-principal", "teller")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("Idempotency-Key", "  ")
                .body(Body::from(
                    json!({
                        "amount": "25.00", "currency": "GBP", "channel": "wire",
                        "value_date": "2026-01-10", "booking_date": "2026-01-10"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "empty header must 400"
    );
}

#[tokio::test]
async fn payment_lifecycle_is_reachable_over_http() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    db.seed_product("CURRENT", &["GBP"], false).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed'), ('fps', 'RJCT', 'failed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, corebank_backend::money::Currency::Gbp, "1000.00")
        .await;

    let post = |app: axum::Router, uri: String, body: serde_json::Value, step_up: bool| async move {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-principal", "customer")
            .header("x-tenant-key", "platform")
            .header("x-role", "platform_admin")
            .body(Body::from(body.to_string()))
            .unwrap();
        if step_up {
            req.headers_mut().insert(
                "x-step-up",
                axum::http::HeaderValue::from_static("verified"),
            );
        }
        app.oneshot(req).await.unwrap()
    };

    // Add a beneficiary.
    let res = post(
        app.clone(),
        format!("/v1/accounts/{acct}/beneficiaries"),
        json!({ "name": "Vendor Co", "currency": "GBP", "scheme_details": {} }),
        true,
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let benef_id: uuid::Uuid = serde_json::from_slice::<serde_json::Value>(
        &to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    )
    .unwrap()["beneficiary_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // List beneficiaries.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{acct}/beneficiaries"))
                .header("x-principal", "customer")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Submit a payment.
    let res = post(
        app.clone(),
        format!("/v1/accounts/{acct}/payments"),
        json!({
            "beneficiary_id": benef_id.to_string(),
            "currency": "GBP",
            "amount": "10.00",
            "idempotency_key": "r11-pay-1",
        }),
        false,
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let payment_id: uuid::Uuid = serde_json::from_slice::<serde_json::Value>(
        &to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    )
    .unwrap()["payment_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Scheme status -> completed.
    let res = post(
        app.clone(),
        format!("/v1/payments/{payment_id}/scheme-status"),
        json!({
            "scheme": "fps",
            "scheme_code": "ACSC",
            "occurred_at": chrono::Utc::now().to_rfc3339(),
        }),
        false,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);

    // Status query.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/payments/{payment_id}"))
                .header("x-principal", "customer")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v: serde_json::Value =
        serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["state"], "completed");

    // Return.
    let res = post(
        app.clone(),
        format!("/v1/payments/{payment_id}/return"),
        json!({
            "reason": "customer asked for the money back",
            "occurred_at": chrono::Utc::now().to_rfc3339(),
        }),
        false,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn migration_openings_and_control_totals_stage_over_http() {
    let db = TestDb::new().await;
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    db.seed_product("CURRENT", &["GBP"], false).await;

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/migration/batches")
                .header("content-type", "application/json")
                .header("x-principal", "migrator")
                .header("x-tenant-key", "platform")
                .header("x-role", "migration_admin")
                .body(Body::from(
                    json!({
                        "source_name": "legacy",
                        "cutover_date": "2026-01-01",
                        "mapping_version": "v1",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let batch_id: uuid::Uuid = serde_json::from_slice::<serde_json::Value>(
        &to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    )
    .unwrap()["batch_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/migration/batches/{batch_id}/openings"))
                .header("content-type", "application/json")
                .header("x-principal", "migrator")
                .header("x-tenant-key", "platform")
                .header("x-role", "migration_admin")
                .body(Body::from(
                    json!({
                        "source_account_id": "SRC-1",
                        "product_code": "CURRENT",
                        "legal_owner": uuid::Uuid::now_v7().to_string(),
                        "currency": "GBP",
                        "opening_balance": "1000.00",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/migration/batches/{batch_id}/control-totals"))
                .header("content-type", "application/json")
                .header("x-principal", "migrator")
                .header("x-tenant-key", "platform")
                .header("x-role", "migration_admin")
                .body(Body::from(
                    json!({
                        "scope": "currency",
                        "source_account_id": null,
                        "currency": "GBP",
                        "amount": "1000.00",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}
