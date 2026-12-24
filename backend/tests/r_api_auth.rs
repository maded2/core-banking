//! R5 — request-bound HMAC signatures (ATDD RED phase).
//!
//! User story: "As a security engineer, I want a signed request bound to its
//! method, path and body so a captured signature cannot be replayed against
//! another endpoint or with a doctored body."
//!
//! Acceptance criteria:
//!  1. A signature computed for `POST /v1/tenants` with body B is rejected
//!     when replayed against a different URI.
//!  2. The same signature is rejected when the body is changed.
//!  3. The same signature over the original method+path+body is accepted.

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use corebank_backend::api::auth::compute_auth_signature_for;
use corebank_backend::api::{self, ApiConfig};
use serde_json::json;
use tower::ServiceExt;

#[allow(clippy::too_many_arguments)]
async fn req_sig(
    secret: &[u8],
    principal: &str,
    tenant: &str,
    role: &str,
    step_up: bool,
    ts: i64,
    nonce: &str,
    method: &str,
    uri: &str,
    idempotency_key: &str,
    body: &str,
) -> String {
    compute_auth_signature_for(
        secret,
        principal,
        tenant,
        role,
        step_up,
        ts,
        nonce,
        method,
        uri,
        idempotency_key,
        body.as_bytes(),
    )
}

#[tokio::test]
async fn signature_is_bound_to_method_path_and_body() {
    let db = common::TestDb::new().await;
    let secret = b"super-secret-gateway-key-0123456789".to_vec();
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: Some(secret.clone()),
        },
    );
    let ts = chrono::Utc::now().timestamp();
    let uri = "/v1/tenants";
    let body = json!({ "tenant_key": "r5-a", "name": "R5 Bank" }).to_string();
    let sig = req_sig(
        &secret,
        "ops",
        "platform",
        "platform_admin",
        false,
        ts,
        "nonce-1",
        "POST",
        uri,
        "",
        &body,
    )
    .await;

    // 1. Same signed body on the right URI → accepted.
    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-1")
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::CREATED);

    // 1b. Replaying the same nonce → rejected (C-1).
    let nonce_replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-1")
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(nonce_replay.status(), StatusCode::UNAUTHORIZED);

    // 1c. Modifying Idempotency-Key without re-signing → rejected (C-1).
    let idem_tampered = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-1")
                .header("idempotency-key", "injected-key")
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(idem_tampered.status(), StatusCode::UNAUTHORIZED);

    // 1d. Escalating x-role without re-signing → rejected (C-2).
    let role_tampered = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "customer")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-role")
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(role_tampered.status(), StatusCode::UNAUTHORIZED);

    // 2. Replay the same signature on a different URI → rejected.
    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/accounts")
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-2")
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        replay.status(),
        StatusCode::UNAUTHORIZED,
        "a signature bound to /v1/tenants must not authorise /v1/accounts"
    );

    // 3. Same signature with a doctored body → rejected.
    let doctored = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-principal", "ops")
                .header("x-tenant-key", "platform")
                .header("x-role", "platform_admin")
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-nonce", "nonce-3")
                .header("x-auth-signature", &sig)
                .body(Body::from(
                    json!({ "tenant_key": "r5-b", "name": "Tampered" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(doctored.status(), StatusCode::UNAUTHORIZED);

    // no-op read so to_bytes is exercised (keeps import honest)
    let _ = to_bytes(Body::empty(), 8).await;
}

#[test]
fn startup_refuses_non_loopback_listen_without_auth_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret_with_flag;
    use std::net::SocketAddr;
    let public: SocketAddr = "0.0.0.0:3000".parse().unwrap();
    let strong = b"0123456789abcdef0123456789abcdef";
    assert!(require_secure_listen_or_secret_with_flag(public, None, false).is_err());
    assert!(require_secure_listen_or_secret_with_flag(public, None, true).is_err());
    assert!(require_secure_listen_or_secret_with_flag(public, Some(b"short"), false).is_err());
    assert!(require_secure_listen_or_secret_with_flag(public, Some(strong), false).is_ok());
    let local: SocketAddr = "127.0.0.1:3000".parse().unwrap();
    assert!(require_secure_listen_or_secret_with_flag(local, None, false).is_err());
    assert!(require_secure_listen_or_secret_with_flag(local, None, true).is_ok());
}

#[tokio::test]
async fn phase2_rbac_bola_nonce_scoping_and_public_router() {
    use chrono::NaiveDate;
    use corebank_backend::db::ShardRouter;
    use corebank_backend::money::{Currency, Money};
    use corebank_backend::service::accounts::{self, OpenAccountRequest};
    use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
    use corebank_backend::service::tenancy;
    use rust_decimal::Decimal;
    use std::str::FromStr;
    use uuid::Uuid;

    let db = common::TestDb::new().await;
    let secret = b"super-secret-gateway-key-0123456789".to_vec();
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: Some(secret.clone()),
        },
    );

    // Helper to send a signed request.
    let send = |router: axum::Router,
                principal: &str,
                tenant: &str,
                role: &str,
                nonce: &str,
                method: &str,
                uri: &str,
                body: String| {
        let secret = secret.clone();
        let principal = principal.to_string();
        let tenant = tenant.to_string();
        let role = role.to_string();
        let nonce = nonce.to_string();
        let method = method.to_string();
        let uri = uri.to_string();
        async move {
            let ts = chrono::Utc::now().timestamp();
            let sig = compute_auth_signature_for(
                &secret,
                &principal,
                &tenant,
                &role,
                false,
                ts,
                &nonce,
                &method,
                &uri,
                "",
                body.as_bytes(),
            );
            router
                .oneshot(
                    Request::builder()
                        .method(method.as_str())
                        .uri(uri.as_str())
                        .header("content-type", "application/json")
                        .header("x-principal", principal)
                        .header("x-tenant-key", tenant)
                        .header("x-role", role)
                        .header("x-auth-timestamp", ts.to_string())
                        .header("x-auth-nonce", nonce)
                        .header("x-auth-signature", sig)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    // Seed tenants, product, payment config, two customers, an account and a payment.
    tenancy::register_tenant(&db.pool, "p2-a", "P2 Bank A", "ops")
        .await
        .unwrap();
    tenancy::register_tenant(&db.pool, "p2-b", "P2 Bank B", "ops")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, eligible_currencies) \
         VALUES ($1, 'p2-a', 'CHK', 'Checking', ARRAY['GBP'])",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_configs (tenant_key, currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('p2-a', 'GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let owner_a = Uuid::now_v7();
    let owner_b = Uuid::now_v7();
    let opened = accounts::open_account_in_tenant(
        &db.pool,
        "p2-a",
        OpenAccountRequest {
            product_code: "CHK".into(),
            legal_owner: owner_a,
            beneficial_owners: vec![],
            initial_funding: Some(
                Money::new(Decimal::from_str("500.00").unwrap(), Currency::Gbp).unwrap(),
            ),
            opened_on: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    let bene = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: opened.account.id,
            name: "Alice".into(),
            currency: "GBP".into(),
            scheme_details: json!({}),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    let pay = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: opened.account.id,
            beneficiary_id: bene.id,
            currency: "GBP".into(),
            amount: Decimal::from_str("25.00").unwrap(),
            reference: Some("rent".into()),
            instant_requested: false,
            accept_post_funding: true,
            idempotency_key: "p2-pay-1".into(),
            actor: owner_a.to_string(),
        },
    )
    .await
    .unwrap();

    // H-1: Customer denied (403) on all 5 privileged routes.
    let batch_id = Uuid::now_v7();
    let cases = [
        (
            "POST",
            "/v1/accounts".to_string(),
            json!({
                "product_code": "CHK",
                "legal_owner": owner_a,
                "initial_funding": { "amount": "100.00", "currency": "GBP" },
                "opened_on": "2026-01-02"
            })
            .to_string(),
            "open_account with initial_funding",
        ),
        (
            "POST",
            "/v1/change-authority/requests".to_string(),
            json!({
                "change_class": "fee_policy",
                "payload": {},
                "why": "sneaky"
            })
            .to_string(),
            "submit_change_request",
        ),
        (
            "POST",
            format!("/v1/migration/batches/{batch_id}/dry-run"),
            "{}".to_string(),
            "dry_run_migration_book",
        ),
        (
            "POST",
            format!("/v1/migration/batches/{batch_id}/openings"),
            json!({
                "source_account_id": "legacy-1",
                "product_code": "CHK",
                "legal_owner": owner_a,
                "currency": "GBP",
                "opening_balance": "10.00"
            })
            .to_string(),
            "stage_migration_opening",
        ),
        (
            "POST",
            format!("/v1/migration/batches/{batch_id}/control-totals"),
            json!({
                "scope": "currency",
                "currency": "GBP",
                "amount": "10.00"
            })
            .to_string(),
            "stage_migration_control_total",
        ),
    ];
    for (i, (method, uri, body, label)) in cases.iter().enumerate() {
        let resp = send(
            app.clone(),
            &owner_a.to_string(),
            "p2-a",
            "customer",
            &format!("cust-deny-{i}"),
            method,
            uri,
            body.clone(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "customer must be denied on {label}"
        );
    }

    // H-1: Customer B gets 404 reading Customer A's payment; Customer A gets 200.
    let pay_uri = format!("/v1/payments/{}", pay.payment_id);
    let other_read = send(
        app.clone(),
        &owner_b.to_string(),
        "p2-a",
        "customer",
        "bola-pay-other",
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(other_read.status(), StatusCode::NOT_FOUND);

    let owner_read = send(
        app.clone(),
        &owner_a.to_string(),
        "p2-a",
        "customer",
        "bola-pay-owner",
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(owner_read.status(), StatusCode::OK);

    // M-3: PlatformAdmin from non-platform tenant denied on POST /v1/tenants.
    let wrong_tenant_reg = send(
        app.clone(),
        "admin",
        "p2-a",
        "platform_admin",
        "m3-wrong-tenant",
        "POST",
        "/v1/tenants",
        json!({ "tenant_key": "p2-c", "name": "Rogue" }).to_string(),
    )
    .await;
    assert_eq!(wrong_tenant_reg.status(), StatusCode::FORBIDDEN);

    // M-2: Nonce cache is scoped by (tenant_key, principal, nonce).
    let shared_nonce = "same-nonce-across-tenants";
    let r1 = send(
        app.clone(),
        "reader",
        "p2-a",
        "ops_agent",
        shared_nonce,
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let r2 = send(
        app.clone(),
        "reader",
        "p2-b",
        "ops_agent",
        shared_nonce,
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    // Different tenant with same nonce must pass auth (and return 404 for cross-tenant payment).
    assert_eq!(r2.status(), StatusCode::NOT_FOUND);

    // L-2: public_router_with_shards omits /healthz, /readyz, /metrics.
    let public_app = api::public_router_with_shards(
        ShardRouter::single(db.pool.clone()),
        ApiConfig {
            auth_hmac_secret: Some(secret),
        },
        None,
        corebank_backend::workers::command_bus::DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
    );
    for ops_path in ["/healthz", "/readyz", "/metrics"] {
        let resp = public_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(ops_path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "public router must not expose {ops_path}"
        );
    }
}

#[test]
fn command_bus_secret_guard_enforces_length() {
    use corebank_backend::workers::command_bus::require_command_bus_secret_or_dev;
    let strong = b"0123456789abcdef0123456789abcdef";
    assert!(require_command_bus_secret_or_dev(Some(b"too-short")).is_err());
    assert!(require_command_bus_secret_or_dev(Some(strong)).is_ok());
}
