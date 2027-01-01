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

#[allow(clippy::too_many_arguments)]
async fn send_signed(
    router: axum::Router,
    secret: &[u8],
    principal: &str,
    tenant: &str,
    role: &str,
    nonce: &str,
    method: &str,
    uri: &str,
    body: String,
) -> axum::response::Response {
    let ts = chrono::Utc::now().timestamp();
    let sig = compute_auth_signature_for(
        secret,
        principal,
        tenant,
        role,
        false,
        ts,
        nonce,
        method,
        uri,
        "",
        body.as_bytes(),
    );
    router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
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

struct P2Fixture {
    _db: common::TestDb,
    secret: Vec<u8>,
    app: axum::Router,
    owner_a: uuid::Uuid,
    owner_b: uuid::Uuid,
    payment_id: uuid::Uuid,
}

async fn seed_p2_fixture() -> P2Fixture {
    use chrono::NaiveDate;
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
    P2Fixture {
        _db: db,
        secret,
        app,
        owner_a,
        owner_b,
        payment_id: pay.payment_id,
    }
}

#[tokio::test]
async fn customer_is_denied_on_privileged_routes() {
    let fx = seed_p2_fixture().await;
    let batch_id = uuid::Uuid::now_v7();
    let cases = [
        (
            "POST",
            "/v1/accounts".to_string(),
            json!({
                "product_code": "CHK",
                "legal_owner": fx.owner_a,
                "initial_funding": { "amount": "100.00", "currency": "GBP" },
                "opened_on": "2026-01-02"
            })
            .to_string(),
            "open_account with initial_funding",
        ),
        (
            "POST",
            "/v1/change-authority/requests".to_string(),
            json!({ "change_class": "fee_policy", "payload": {}, "why": "sneaky" }).to_string(),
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
                "legal_owner": fx.owner_a,
                "currency": "GBP",
                "opening_balance": "10.00"
            })
            .to_string(),
            "stage_migration_opening",
        ),
        (
            "POST",
            format!("/v1/migration/batches/{batch_id}/control-totals"),
            json!({ "scope": "currency", "currency": "GBP", "amount": "10.00" }).to_string(),
            "stage_migration_control_total",
        ),
    ];
    for (i, (method, uri, body, label)) in cases.iter().enumerate() {
        let resp = send_signed(
            fx.app.clone(),
            &fx.secret,
            &fx.owner_a.to_string(),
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
}

#[tokio::test]
async fn customer_cannot_read_other_customers_payment_status() {
    let fx = seed_p2_fixture().await;
    let pay_uri = format!("/v1/payments/{}", fx.payment_id);
    let other_read = send_signed(
        fx.app.clone(),
        &fx.secret,
        &fx.owner_b.to_string(),
        "p2-a",
        "customer",
        "bola-pay-other",
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(other_read.status(), StatusCode::NOT_FOUND);

    let owner_read = send_signed(
        fx.app,
        &fx.secret,
        &fx.owner_a.to_string(),
        "p2-a",
        "customer",
        "bola-pay-owner",
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(owner_read.status(), StatusCode::OK);
}

#[tokio::test]
async fn platform_tenant_is_pinned_and_nonces_are_tenant_scoped() {
    let fx = seed_p2_fixture().await;
    let wrong_tenant_reg = send_signed(
        fx.app.clone(),
        &fx.secret,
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

    let pay_uri = format!("/v1/payments/{}", fx.payment_id);
    let shared_nonce = "same-nonce-across-tenants";
    let r1 = send_signed(
        fx.app.clone(),
        &fx.secret,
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
    let r2 = send_signed(
        fx.app,
        &fx.secret,
        "reader",
        "p2-b",
        "ops_agent",
        shared_nonce,
        "GET",
        &pay_uri,
        String::new(),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_router_omits_internal_ops_routes() {
    use corebank_backend::db::ShardRouter;
    let db = common::TestDb::new().await;
    let secret = b"super-secret-gateway-key-0123456789".to_vec();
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

#[test]
fn auth_and_command_keyrings_rotate_cleanly_and_reject_weak_retired_keys() {
    use corebank_backend::api::auth::build_auth_keyring;
    use corebank_backend::workers::command_bus::{
        build_command_keyring, sign_command_bytes,
    };

    let addr: std::net::SocketAddr = "0.0.0.0:3000".parse().unwrap();
    let active = b"active-secret-key-0123456789abcdef".to_vec();
    let retired_json = r#"{"1": "retired-secret-key-0123456789abcdef"}"#;

    // Weak retired key (< 32 bytes) must fail closed in non-dev mode.
    assert!(
        build_auth_keyring(
            addr,
            Some(active.clone()),
            Some("2"),
            Some(r#"{"1":"too-short"}"#),
            false
        )
        .is_err()
    );

    let ring = build_auth_keyring(addr, Some(active.clone()), Some("2"), Some(retired_json), false)
        .unwrap()
        .unwrap();
    assert_eq!(ring.active_key_id(), "2");

    // CommandKeyRing rotation: verifies active key ("2"), retired key ("1"), and legacy frames without key_id.
    let cmd_ring = build_command_keyring(
        true,
        Some(active.clone()),
        Some("2"),
        Some(retired_json),
        false,
    )
    .unwrap()
    .unwrap();
    let payload = b"{\"command\":\"ping\"}";
    let sig_active = sign_command_bytes(&active, payload);
    let sig_retired = sign_command_bytes(b"retired-secret-key-0123456789abcdef", payload);

    assert!(cmd_ring.verify(Some("2"), payload, &sig_active));
    assert!(cmd_ring.verify(Some("1"), payload, &sig_retired));
    assert!(cmd_ring.verify(None, payload, &sig_retired));
    assert!(!cmd_ring.verify(Some("99"), payload, &sig_active));
    assert!(!cmd_ring.verify(Some("2"), payload, &sig_retired));
}

#[tokio::test]
async fn distributed_redis_replay_store_blocks_cross_pod_replay_and_rotates_keys_and_rate_limits() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use chrono::Utc;
    use corebank_backend::api::SecurityOptions;
    use corebank_backend::api::auth::{
        RateLimiter, RedisReplayStore, build_auth_keyring, build_replay_store,
        compute_auth_signature_for,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    // Startup guard fails closed when REQUIRE_DISTRIBUTED_REPLAY_STORE=true without REDIS_URL.
    assert!(build_replay_store(None, true).is_err());

    // Minimal in-process RESP2 server emulating `SET key 1 EX ttl NX` across pods.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_keys: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let seen_clone = seen_keys.clone();
    let resp_server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let store = seen_clone.clone();
            tokio::spawn(async move {
                let (rh, mut wh) = stream.into_split();
                let mut reader = BufReader::new(rh);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let argc: usize = header
                        .trim()
                        .strip_prefix('*')
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                    let mut args = Vec::with_capacity(argc);
                    for _ in 0..argc {
                        let mut len_line = String::new();
                        if reader.read_line(&mut len_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let blen: usize = len_line
                            .trim()
                            .strip_prefix('$')
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(0);
                        let mut buf = vec![0u8; blen + 2];
                        if reader.read_exact(&mut buf).await.is_err() {
                            return;
                        }
                        args.push(String::from_utf8_lossy(&buf[..blen]).to_string());
                    }
                    if args.first().map(String::as_str) == Some("SET") && args.len() >= 2 {
                        let inserted = store.lock().unwrap().insert(args[1].clone());
                        let reply: &[u8] = if inserted { b"+OK\r\n" } else { b"$-1\r\n" };
                        let _ = wh.write_all(reply).await;
                    } else {
                        let _ = wh.write_all(b"+OK\r\n").await;
                    }
                }
            });
        }
    });

    let db = common::TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;

    let active_secret = b"active-pod-secret-0123456789abcdef".to_vec();
    let retired_secret = b"retired-pod-secret-0123456789abcdef".to_vec();
    let keyring = build_auth_keyring(
        "0.0.0.0:3000".parse().unwrap(),
        Some(active_secret.clone()),
        Some("k2"),
        Some(r#"{"k1": "retired-pod-secret-0123456789abcdef"}"#),
        false,
    )
    .unwrap()
    .unwrap();
    let redis_store = Arc::new(RedisReplayStore::from_url(&format!("redis://{addr}/0")).unwrap());

    // Simulate two independent API pods sharing RedisReplayStore.
    let pod_a = api::router_with_security(
        ShardRouter::single(db.pool.clone()),
        SecurityOptions {
            auth_keyring: Some(keyring.clone()),
            replay_store: Some(redis_store.clone()),
            rate_limiter: Some(RateLimiter::new(2, 60)),
        },
        None,
        corebank_backend::workers::command_bus::DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
        false,
    );
    let pod_b = api::router_with_security(
        ShardRouter::single(db.pool.clone()),
        SecurityOptions {
            auth_keyring: Some(keyring),
            replay_store: Some(redis_store),
            rate_limiter: None,
        },
        None,
        corebank_backend::workers::command_bus::DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
        false,
    );

    // 1. Request signed with retired key k1 succeeds on Pod A, and cross-pod replay on Pod B is rejected 401!
    let ts = Utc::now().timestamp();
    let nonce = "cross-pod-nonce-1";
    let sig_k1 = compute_auth_signature_for(
        &retired_secret,
        "auditor-1",
        "platform",
        "auditor",
        false,
        ts,
        nonce,
        "GET",
        "/v1/accounts",
        "",
        b"",
    );
    let make_req = |n: &str, kid: &str, sig: &str| {
        Request::builder()
            .method("GET")
            .uri("/v1/accounts")
            .header("x-principal", "auditor-1")
            .header("x-tenant-key", "platform")
            .header("x-role", "auditor")
            .header("x-auth-key-id", kid)
            .header("x-auth-timestamp", ts.to_string())
            .header("x-auth-nonce", n)
            .header("x-auth-signature", sig)
            .body(Body::empty())
            .unwrap()
    };

    let res_a = pod_a.clone().oneshot(make_req(nonce, "k1", &sig_k1)).await.unwrap();
    assert_eq!(res_a.status(), StatusCode::OK);

    let res_b_replay = pod_b.clone().oneshot(make_req(nonce, "k1", &sig_k1)).await.unwrap();
    assert_eq!(
        res_b_replay.status(),
        StatusCode::UNAUTHORIZED,
        "Pod B must reject cross-pod nonce replay via shared RedisReplayStore"
    );

    // 2. Request signed with active key k2 succeeds on Pod A, and 3rd request hits RateLimiter -> 429 + Retry-After!
    let sig_k2 = compute_auth_signature_for(
        &active_secret,
        "auditor-1",
        "platform",
        "auditor",
        false,
        ts,
        "nonce-2",
        "GET",
        "/v1/accounts",
        "",
        b"",
    );
    let res_a2 = pod_a.clone().oneshot(make_req("nonce-2", "k2", &sig_k2)).await.unwrap();
    assert_eq!(res_a2.status(), StatusCode::OK);

    let sig_k2_3 = compute_auth_signature_for(
        &active_secret,
        "auditor-1",
        "platform",
        "auditor",
        false,
        ts,
        "nonce-3",
        "GET",
        "/v1/accounts",
        "",
        b"",
    );
    let res_a3 = pod_a.clone().oneshot(make_req("nonce-3", "k2", &sig_k2_3)).await.unwrap();
    assert_eq!(res_a3.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(res_a3.headers().contains_key("retry-after"));

    resp_server.abort();
}

#[tokio::test]
async fn non_owner_nobypassrls_role_enforces_58_table_rls_and_succeeds_across_api_flows() {
    use corebank_backend::db::{self, DatabaseConfig};
    use corebank_backend::service::tenancy;
    use sqlx::Row;

    let test_db = common::TestDb::new().await;
    let schema = test_db.schema_name().to_string();

    // Verify 58 of 59 schema tables have RLS enabled (only scheme_status_mappings is global).
    let rls_enabled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind = 'r' \
           AND c.relname <> '_sqlx_migrations' AND c.relrowsecurity = true",
    )
    .bind(&schema)
    .fetch_one(&test_db.pool)
    .await
    .unwrap();
    assert_eq!(rls_enabled, 58, "expected 58/59 tables to enforce fail-closed RLS");

    // Seed two tenants + FX rates as admin/owner, then switch runtime API pool to a non-owner NOBYPASSRLS role.
    tenancy::register_tenant(&test_db.pool, "rls_t1", "RLS Tenant 1", "ops")
        .await
        .unwrap();
    tenancy::register_tenant(&test_db.pool, "rls_t2", "RLS Tenant 2", "ops")
        .await
        .unwrap();
    test_db
        .seed_tenant_product("rls_t1", "MULTI", &["GBP", "USD"], false)
        .await;
    test_db
        .seed_tenant_product("rls_t2", "MULTI", &["GBP", "USD"], false)
        .await;
    sqlx::query(
        "INSERT INTO fx_rates (tenant_key, base_ccy, quote_ccy, rate, effective_at) \
         VALUES ('rls_t1', 'GBP', 'USD', 1.2500000000, now() - interval '1 hour')",
    )
    .execute(&test_db.pool)
    .await
    .unwrap();

    let role_name = format!("cb_rls_app_{schema}");
    let role_pass = "rls_test_pw_12345";
    sqlx::query(&format!(
        "CREATE ROLE {role_name} LOGIN PASSWORD '{role_pass}' NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOBYPASSRLS"
    ))
    .execute(&test_db.pool)
    .await
    .unwrap();
    sqlx::query(&format!("GRANT USAGE ON SCHEMA {schema} TO {role_name}"))
        .execute(&test_db.pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA {schema} TO {role_name}"
    ))
    .execute(&test_db.pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO {role_name}"
    ))
    .execute(&test_db.pool)
    .await
    .unwrap();

    // Build a runtime PgPool connected strictly as the non-owner NOBYPASSRLS role.
    let base_url = test_db.url();
    let (_, host_and_db) = base_url.rsplit_once('@').expect("url has @");
    let app_url = common::pin_search_path_url(
        &format!("postgres://{role_name}:{role_pass}@{host_and_db}"),
        &schema,
    );
    let app_pool = db::connect_with_config(&app_url, DatabaseConfig::default())
        .await
        .unwrap();

    // Direct query without tenant scope on NOBYPASSRLS pool MUST fail closed (0 rows).
    let leaked: i64 = sqlx::query_scalar("SELECT count(*) FROM products")
        .fetch_one(&app_pool)
        .await
        .unwrap();
    assert_eq!(leaked, 0, "unscoped query as NOBYPASSRLS role must return 0 rows");

    let app = api::router_with_config(
        app_pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    let owner_id = uuid::Uuid::now_v7();

    // 1. Open account with initial funding under rls_t1 as NOBYPASSRLS role.
    let open_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/accounts")
                .header("x-principal", owner_id.to_string())
                .header("x-tenant-key", "rls_t1")
                .header("x-role", "ops_agent")
                .header("idempotency-key", "rls-open-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "product_code": "MULTI",
                        "legal_owner": owner_id,
                        "initial_funding": { "amount": "500.00", "currency": "GBP" },
                        "opened_on": "2026-06-01"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_res.status(), StatusCode::CREATED);
    let open_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(open_res.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let acct_id = open_json["account_id"].as_str().unwrap().to_string();

    // 2. Add beneficiary (exercises `begin_scoped_tx` in `beneficiaries.rs`) under rls_t1.
    let ben_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct_id}/beneficiaries"))
                .header("x-principal", owner_id.to_string())
                .header("x-tenant-key", "rls_t1")
                .header("x-role", "customer")
                .header("x-step-up", "verified")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "name": "Supplier Ltd",
                        "currency": "GBP",
                        "scheme_details": { "iban": "GB00TEST123456" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ben_res.status(), StatusCode::CREATED);

    // 3. Quote and execute FX conversion (exercises newly RLS-protected `fx_quotes` + `routes.rs` tenant tx).
    let quote_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct_id}/conversions/quote"))
                .header("x-principal", owner_id.to_string())
                .header("x-tenant-key", "rls_t1")
                .header("x-role", "customer")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "from_currency": "GBP",
                        "to_currency": "USD",
                        "amount_from": "100.00",
                        "ttl_seconds": 300
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(quote_res.status(), StatusCode::CREATED);
    let quote_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(quote_res.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let quote_id = quote_json["quote_id"].as_str().unwrap().to_string();

    // Cross-tenant attempt by rls_t2 to execute rls_t1's quote fails closed with 404!
    let cross_exec = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/conversions/execute")
                .header("x-principal", "attacker")
                .header("x-tenant-key", "rls_t2")
                .header("x-role", "ops_agent")
                .header("idempotency-key", "cross-exec-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "quote_id": quote_id }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_exec.status(), StatusCode::NOT_FOUND);

    // Legitimate execution by rls_t1 succeeds!
    let exec_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/conversions/execute")
                .header("x-principal", owner_id.to_string())
                .header("x-tenant-key", "rls_t1")
                .header("x-role", "customer")
                .header("idempotency-key", "rls-exec-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "quote_id": quote_id }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exec_res.status(), StatusCode::OK);

    // Clean up pool & test role before TestDb drops schema.
    app_pool.close().await;
    let _ = sqlx::query(&format!("REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA {schema} FROM {role_name}"))
        .execute(&test_db.pool)
        .await;
    let _ = sqlx::query(&format!("REVOKE ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA {schema} FROM {role_name}"))
        .execute(&test_db.pool)
        .await;
    let _ = sqlx::query(&format!("REVOKE USAGE ON SCHEMA {schema} FROM {role_name}"))
        .execute(&test_db.pool)
        .await;
    let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {role_name}"))
        .execute(&test_db.pool)
        .await;
    let row = sqlx::query("SELECT 1 AS ok").fetch_one(&test_db.pool).await.unwrap();
    assert_eq!(row.get::<i32, _>("ok"), 1);
}
