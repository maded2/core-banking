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
    step_up: bool,
    ts: i64,
    method: &str,
    uri: &str,
    body: &str,
) -> String {
    compute_auth_signature_for(
        secret,
        principal,
        tenant,
        step_up,
        ts,
        method,
        uri,
        body.as_bytes(),
    )
}

#[tokio::test]
async fn signature_is_bound_to_method_path_and_body() {
    let db = common::TestDb::new().await;
    let secret = b"super-secret-gateway-key".to_vec();
    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: Some(secret.clone()),
        },
    );
    let ts = chrono::Utc::now().timestamp();
    let uri = "/v1/tenants";
    let body = json!({ "tenant_key": "r5-a", "name": "R5 Bank" }).to_string();
    let sig = req_sig(&secret, "ops", "platform", false, ts, "POST", uri, &body).await;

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
                .header("x-auth-timestamp", ts.to_string())
                .header("x-auth-signature", &sig)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::CREATED);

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
                .header("x-auth-timestamp", ts.to_string())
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
                .header("x-auth-timestamp", ts.to_string())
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
    use corebank_backend::api::auth::require_secure_listen_or_secret;
    use std::net::SocketAddr;
    let public: SocketAddr = "0.0.0.0:3000".parse().unwrap();
    assert!(require_secure_listen_or_secret(public, None).is_err());
    assert!(require_secure_listen_or_secret(public, Some(b"k")).is_ok());
    let local: SocketAddr = "127.0.0.1:3000".parse().unwrap();
    assert!(require_secure_listen_or_secret(local, None).is_ok());
}
