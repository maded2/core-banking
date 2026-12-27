//! Comprehensive HTTP coverage for `/v1/**` routes, async command-bus edge,
//! Back Office query filters, cursor pagination, JSON/CSV audit export,
//! integrity violation reporting, and `ApiError` responses.

mod common;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::api::error::ApiError;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::db::ShardRouter;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::authority::{self, GrantMandateRequest, MandateRole};
use corebank_backend::service::change_authority::{self, SetAuthorityRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::reimbursement::{self, MarketConfig};
use corebank_backend::workers::command_bus::{
    CommandEnvelope, DEFAULT_COMMAND_TOPIC_PREFIX, InMemoryCommandBus, LedgerCommand,
    record_dead_letter, shard_command_topic,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    principal: &str,
    tenant: &str,
    role: &str,
    step_up: bool,
    idem: Option<&str>,
    body: Option<Value>,
) -> axum::response::Response {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-principal", principal)
        .header("x-tenant-key", tenant)
        .header("x-role", role);
    if step_up {
        b = b.header("x-step-up", "verified");
    }
    if let Some(k) = idem {
        b = b.header("idempotency-key", k);
    }
    let bytes = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    app.oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn api_async_command_bus_routes_and_sync_lifecycle_endpoints() {
    let db = TestDb::new().await;
    db.seed_product("SAVINGS", &["GBP", "USD"], true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', 0.05, 'act_365_fixed', 'monthly', 0, '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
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
        "INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) \
         VALUES ('platform', 'GBP', 'USD', 1.25) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = 1.25",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Synchronous routes: funded account opening, audit trail, statement, FX, transfer,
    //    hold release, interest accrue + capitalise, and account closure with residual sweep.
    let sync_app = api::router_with_config(db.pool.clone(), ApiConfig::default());
    let shared_owner = Uuid::now_v7();
    let ben_owner = Uuid::now_v7();

    let open1 = send(
        sync_app.clone(),
        "POST",
        "/v1/accounts",
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "product_code": "SAVINGS",
            "legal_owner": shared_owner,
            "beneficial_owners": [ben_owner],
            "initial_funding": { "amount": "500.00", "currency": "GBP" },
            "opened_on": "2026-01-01"
        })),
    )
    .await;
    assert_eq!(open1.status(), StatusCode::CREATED);
    let acct1: Uuid = json_body(open1).await["account_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let open2 = send(
        sync_app.clone(),
        "POST",
        "/v1/accounts",
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "product_code": "SAVINGS",
            "legal_owner": shared_owner,
            "opened_on": "2026-01-01"
        })),
    )
    .await;
    assert_eq!(open2.status(), StatusCode::CREATED);
    let acct2: Uuid = json_body(open2).await["account_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Account audit trail & statement.
    let trail_res = send(
        sync_app.clone(),
        "GET",
        &format!("/v1/accounts/{acct1}/audit-trail?from=2026-01-01&to=2026-12-31"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(trail_res.status(), StatusCode::OK);
    assert!(!json_body(trail_res).await.as_array().unwrap().is_empty());

    let stmt_res = send(
        sync_app.clone(),
        "GET",
        &format!("/v1/accounts/{acct1}/statements?currency=GBP&from=2026-01-01&to=2026-01-31"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(stmt_res.status(), StatusCode::OK);

    // Synchronous FX quote + execute.
    let q_res = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct1}/conversions/quote"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "from_currency": "GBP",
            "to_currency": "USD",
            "amount_from": "40.00",
            "ttl_seconds": 60
        })),
    )
    .await;
    assert_eq!(q_res.status(), StatusCode::CREATED);
    let q_id: Uuid = json_body(q_res).await["quote_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let exec_res = send(
        sync_app.clone(),
        "POST",
        "/v1/conversions/execute",
        "ops-1",
        "platform",
        "ops_agent",
        false,
        Some("sync-conv-1"),
        Some(json!({ "quote_id": q_id })),
    )
    .await;
    assert_eq!(exec_res.status(), StatusCode::OK);

    // Synchronous internal transfer acct1 -> acct2.
    let xfer_res = send(
        sync_app.clone(),
        "POST",
        "/v1/transfers",
        "ops-1",
        "platform",
        "ops_agent",
        false,
        Some("sync-xfer-1"),
        Some(json!({
            "from_account": acct1,
            "to_account": acct2,
            "amount": "25.00",
            "currency": "GBP",
            "reference": "gift",
            "value_date": "2026-01-15"
        })),
    )
    .await;
    assert_eq!(xfer_res.status(), StatusCode::CREATED);

    // Synchronous deposit hold + HTTP release_hold.
    let dep2 = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct1,
            money: Money::new(d("30.00"), Currency::Gbp).unwrap(),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-15"),
            booking_date: date("2026-01-15"),
            source_of_funds: None,
            idempotency_key: "hold-dep-sync".into(),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();
    deposits::hold_deposit(&db.pool, dep2.id, "manual hold", "ops-1")
        .await
        .unwrap();
    let hold_id: Uuid = sqlx::query_scalar("SELECT id FROM hold_details WHERE movement_id = $1")
        .bind(dep2.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();

    let rel_res = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct1}/holds/{hold_id}/release"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        None,
    )
    .await;
    assert_eq!(rel_res.status(), StatusCode::OK);

    // Interest accrue + month-end capitalise over HTTP.
    let acc_res = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct1}/interest/accrue"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "currency": "GBP", "on_date": "2026-01-31" })),
    )
    .await;
    assert_eq!(acc_res.status(), StatusCode::OK);

    let cap_res = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct1}/interest/capitalise"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "currency": "GBP", "period_end": "2026-01-31" })),
    )
    .await;
    assert_eq!(cap_res.status(), StatusCode::OK);

    // Close acct2 with residual sweep -> requires step-up (403 without, 200 with).
    let close_no_stepup = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct2}/close"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "residual_account": acct1,
            "on_date": chrono::Utc::now().date_naive().to_string()
        })),
    )
    .await;
    assert_eq!(close_no_stepup.status(), StatusCode::FORBIDDEN);

    let close_ok = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct2}/close"),
        "ops-1",
        "platform",
        "ops_agent",
        true,
        None,
        Some(json!({
            "residual_account": acct1,
            "on_date": chrono::Utc::now().date_naive().to_string()
        })),
    )
    .await;
    assert_eq!(close_ok.status(), StatusCode::OK);

    // 2. Async command-bus 202 Accepted routes (`router_with_shards_and_commands`).
    let bus = Arc::new(InMemoryCommandBus::new());
    let router = ShardRouter::single(db.pool.clone());
    let topic = shard_command_topic(DEFAULT_COMMAND_TOPIC_PREFIX, "default");
    let async_app = api::router_with_shards_and_commands(
        router,
        ApiConfig::default(),
        bus.clone(),
        DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
    );

    let acct3 = db.open_account("SAVINGS").await;
    let benef_res = send(
        sync_app.clone(),
        "POST",
        &format!("/v1/accounts/{acct1}/beneficiaries"),
        "ops-1",
        "platform",
        "ops_agent",
        true,
        None,
        Some(json!({ "name": "AsyncPayee", "currency": "GBP" })),
    )
    .await;
    let benef_id: Uuid = json_body(benef_res).await["beneficiary_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    for (method, uri, role, step_up, idem, payload) in [
        (
            "POST",
            "/v1/tenants".to_string(),
            "platform_admin",
            false,
            Some("cb-reg-1"),
            json!({ "tenant_key": "cb-async-t", "name": "CB Async" }),
        ),
        (
            "POST",
            "/v1/accounts".to_string(),
            "ops_agent",
            false,
            Some("cb-open-1"),
            json!({
                "product_code": "SAVINGS",
                "legal_owner": shared_owner,
                "initial_funding": { "amount": "10.00", "currency": "GBP" },
                "opened_on": "2026-02-01"
            }),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct1}/deposits"),
            "ops_agent",
            false,
            Some("cb-dep-1"),
            json!({
                "amount": "15.00",
                "currency": "GBP",
                "channel": "wire",
                "value_date": "2026-02-01",
                "booking_date": "2026-02-01"
            }),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct1}/payments"),
            "ops_agent",
            false,
            Some("cb-pay-1"),
            json!({
                "beneficiary_id": benef_id,
                "currency": "GBP",
                "amount": "12.00",
                "accept_post_funding": true
            }),
        ),
        (
            "POST",
            "/v1/transfers".to_string(),
            "ops_agent",
            false,
            Some("cb-xfer-1"),
            json!({
                "from_account": acct1,
                "to_account": acct3,
                "amount": "10.00",
                "currency": "GBP",
                "value_date": "2026-02-01"
            }),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct3}/freeze"),
            "ops_agent",
            false,
            None,
            json!({ "reason": "async freeze", "scope": "full", "duration_hours": 12 }),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct3}/holds/{}/release", Uuid::now_v7()),
            "ops_approver",
            true,
            None,
            json!({}),
        ),
        (
            "POST",
            format!("/v1/accounts/{acct3}/close"),
            "ops_agent",
            false,
            None,
            json!({ "on_date": "2026-02-01" }),
        ),
    ] {
        let res = send(
            async_app.clone(),
            method,
            &uri,
            "ops-1",
            "platform",
            role,
            step_up,
            idem,
            Some(payload),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::ACCEPTED,
            "expected 202 Accepted on {method} {uri}"
        );
    }
    assert_eq!(bus.topic_len(&topic).await, 8);
}

#[tokio::test]
async fn api_schedules_batches_limits_fees_governance_disputes_claims_and_migration() {
    let db = TestDb::new().await;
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
        "INSERT INTO tenants (tenant_key, name, status, actor) \
         VALUES ('other', 'Other Tenant', 'active', 'setup')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let app = api::router_with_config(db.pool.clone(), ApiConfig::default());
    let cust_id = Uuid::now_v7();
    let open = send(
        app.clone(),
        "POST",
        "/v1/accounts",
        &cust_id.to_string(),
        "platform",
        "customer",
        false,
        None,
        Some(json!({
            "product_code": "CURRENT",
            "legal_owner": cust_id,
            "opened_on": "2026-01-01"
        })),
    )
    .await;
    let acct: Uuid = json_body(open).await["account_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let dep_id = db.fund_cleared(acct, Currency::Gbp, "1000.00").await;

    let benef_res = send(
        app.clone(),
        "POST",
        &format!("/v1/accounts/{acct}/beneficiaries"),
        &cust_id.to_string(),
        "platform",
        "customer",
        true,
        None,
        Some(json!({ "name": "Payee", "currency": "GBP" })),
    )
    .await;
    let benef_id: Uuid = json_body(benef_res).await["beneficiary_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // 1. Limits (per_transaction & daily_out) + Fee policies (periodic, event, conditional).
    for scope in ["per_transaction", "daily_out"] {
        let r = send(
            app.clone(),
            "POST",
            "/v1/limits",
            "app-1",
            "platform",
            "ops_approver",
            true,
            None,
            Some(json!({
                "customer_id": cust_id,
                "scope": scope,
                "reference_currency": "GBP",
                "limit_amount": "5000.00",
                "effective_from": "2026-01-01"
            })),
        )
        .await;
        assert_eq!(r.status(), StatusCode::CREATED);
    }

    for (kind, evt, cond) in [
        ("periodic", Value::Null, Value::Null),
        ("event", json!("wire_out"), Value::Null),
        ("conditional", Value::Null, json!("100.00")),
    ] {
        let r = send(
            app.clone(),
            "POST",
            "/v1/fees/policies",
            "app-1",
            "platform",
            "ops_approver",
            true,
            None,
            Some(json!({
                "product_code": "CURRENT",
                "currency": "GBP",
                "settlement_currency": "GBP",
                "kind": kind,
                "amount": "2.50",
                "event_name": evt,
                "condition_below": cond,
                "disclosure_text": "standard tariff",
                "effective_from": "2026-01-01"
            })),
        )
        .await;
        assert_eq!(r.status(), StatusCode::CREATED);
    }

    // 2. Payment Batches: >100 items 400, valid batch 201, list batches, get batch detail (+ 404).
    let oversized_items: Vec<Value> = (0..101)
        .map(|_| json!({ "beneficiary_id": benef_id, "amount": "1.00" }))
        .collect();
    let too_many = send(
        app.clone(),
        "POST",
        &format!("/v1/accounts/{acct}/batches"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        Some("batch-too-big"),
        Some(json!({ "currency": "GBP", "items": oversized_items })),
    )
    .await;
    assert_eq!(too_many.status(), StatusCode::BAD_REQUEST);

    let batch_res = send(
        app.clone(),
        "POST",
        &format!("/v1/accounts/{acct}/batches"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        Some("batch-ok-1"),
        Some(json!({
            "currency": "GBP",
            "items": [
                { "beneficiary_id": benef_id, "amount": "15.00", "reference": "b1" },
                { "beneficiary_id": benef_id, "amount": "20.00", "reference": "b2" }
            ]
        })),
    )
    .await;
    assert_eq!(batch_res.status(), StatusCode::CREATED);
    let batch_id: Uuid = json_body(batch_res).await["batch_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let batch_detail = send(
        app.clone(),
        "GET",
        &format!("/v1/batches/{batch_id}"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(batch_detail.status(), StatusCode::OK);
    assert_eq!(
        json_body(batch_detail).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let missing_batch = send(
        app.clone(),
        "GET",
        &format!("/v1/batches/{}", Uuid::now_v7()),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(missing_batch.status(), StatusCode::NOT_FOUND);

    // 3. Payment recall (empty reason -> 400, missing -> 404, valid -> 200).
    let pay_id: Uuid = sqlx::query_scalar("SELECT id FROM payments WHERE account_id = $1 LIMIT 1")
        .bind(acct)
        .fetch_one(&db.pool)
        .await
        .unwrap();

    let recall_empty = send(
        app.clone(),
        "POST",
        &format!("/v1/payments/{pay_id}/recall"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "reason": "   " })),
    )
    .await;
    assert_eq!(recall_empty.status(), StatusCode::BAD_REQUEST);

    let recall_missing = send(
        app.clone(),
        "POST",
        &format!("/v1/payments/{}/recall", Uuid::now_v7()),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "reason": "wrong recipient" })),
    )
    .await;
    assert_eq!(recall_missing.status(), StatusCode::NOT_FOUND);

    let recall_ok = send(
        app.clone(),
        "POST",
        &format!("/v1/payments/{pay_id}/recall"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "reason": "duplicate invoice" })),
    )
    .await;
    assert_eq!(recall_ok.status(), StatusCode::OK);

    // 4. Schedules: create -> list -> amend -> skip_next -> invalid action 400 -> cancel -> 404.
    let future_date = (chrono::Utc::now().date_naive() + chrono::Days::new(30)).to_string();
    let sched_res = send(
        app.clone(),
        "POST",
        &format!("/v1/accounts/{acct}/schedules"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "beneficiary_id": benef_id,
            "currency": "GBP",
            "amount": "25.00",
            "frequency": "monthly",
            "next_run_date": future_date,
            "reference": "rent"
        })),
    )
    .await;
    assert_eq!(sched_res.status(), StatusCode::CREATED);
    let sched_id: Uuid = json_body(sched_res).await["schedule_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let list_scheds = send(
        app.clone(),
        "GET",
        &format!("/v1/accounts/{acct}/schedules"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(list_scheds.status(), StatusCode::OK);
    assert_eq!(
        json_body(list_scheds).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let amend_res = send(
        app.clone(),
        "PATCH",
        &format!("/v1/schedules/{sched_id}"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "action": "amend", "amount": "30.00", "reference": "new rent" })),
    )
    .await;
    assert_eq!(amend_res.status(), StatusCode::OK);

    let skip_res = send(
        app.clone(),
        "PATCH",
        &format!("/v1/schedules/{sched_id}"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "action": "skip_next" })),
    )
    .await;
    assert_eq!(skip_res.status(), StatusCode::OK);

    let bad_sched_act = send(
        app.clone(),
        "PATCH",
        &format!("/v1/schedules/{sched_id}"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "action": "reboot" })),
    )
    .await;
    assert_eq!(bad_sched_act.status(), StatusCode::BAD_REQUEST);

    let cancel_res = send(
        app.clone(),
        "PATCH",
        &format!("/v1/schedules/{sched_id}"),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "action": "cancel" })),
    )
    .await;
    assert_eq!(cancel_res.status(), StatusCode::OK);

    let missing_sched = send(
        app.clone(),
        "PATCH",
        &format!("/v1/schedules/{}", Uuid::now_v7()),
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({ "action": "cancel" })),
    )
    .await;
    assert_eq!(missing_sched.status(), StatusCode::NOT_FOUND);

    // 5. Change authority: maker_checker submit -> list -> cross-tenant 404 -> approve.
    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: "platform".into(),
            mode: "maker_checker".into(),
            rules: json!({ "approvers": ["checker-1"] }),
            actor: "admin".into(),
        },
    )
    .await
    .unwrap();

    let chg_res = send(
        app.clone(),
        "POST",
        "/v1/change-authority/requests",
        "maker-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "change_class": "disclosure",
            "payload": {
                "doc_type": "fs_comp_sheet",
                "version": 1,
                "text": "Protected up to statutory limit",
                "effective_from": "2026-07-01"
            },
            "why": "annual regulatory update"
        })),
    )
    .await;
    assert_eq!(chg_res.status(), StatusCode::CREATED);
    let chg_id: Uuid = json_body(chg_res).await["request_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let chg_list = send(
        app.clone(),
        "GET",
        "/v1/change-authority/requests?status=pending",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(chg_list.status(), StatusCode::OK);
    assert_eq!(
        json_body(chg_list).await["items"].as_array().unwrap().len(),
        1
    );

    let chg_cross = send(
        app.clone(),
        "POST",
        &format!("/v1/change-authority/requests/{chg_id}/approve"),
        "checker-other",
        "other",
        "ops_approver",
        true,
        None,
        None,
    )
    .await;
    assert_eq!(chg_cross.status(), StatusCode::NOT_FOUND);

    let chg_app = send(
        app.clone(),
        "POST",
        &format!("/v1/change-authority/requests/{chg_id}/approve"),
        "checker-1",
        "platform",
        "ops_approver",
        true,
        None,
        None,
    )
    .await;
    assert_eq!(chg_app.status(), StatusCode::OK);

    // 6. Disputes & Reimbursement claims.
    // Complete `pay_id` via scheme webhook so we have a cleared debit movement + completed push payment.
    let _ = dep_id;
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let complete_pay = send(
        app.clone(),
        "POST",
        &format!("/v1/payments/{pay_id}/scheme-status"),
        "fps-hook",
        "platform",
        "scheme_webhook",
        false,
        None,
        Some(json!({
            "scheme": "fps",
            "scheme_code": "ACSC",
            "occurred_at": chrono::Utc::now().to_rfc3339()
        })),
    )
    .await;
    assert_eq!(complete_pay.status(), StatusCode::OK);

    let cleared_debit_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM movements WHERE account_id = $1 AND direction = 'debit' AND status = 'cleared' LIMIT 1",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let disp_res = send(
        app.clone(),
        "POST",
        "/v1/disputes",
        &cust_id.to_string(),
        "platform",
        "customer",
        false,
        None,
        Some(json!({
            "account_id": acct,
            "movement_id": cleared_debit_id,
            "reason": "unrecognised entry",
            "on_date": "2026-01-20"
        })),
    )
    .await;
    assert_eq!(disp_res.status(), StatusCode::CREATED);

    let disp_list = send(
        app.clone(),
        "GET",
        &format!("/v1/disputes?account_id={acct}&status=open"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(disp_list.status(), StatusCode::OK);
    assert_eq!(
        json_body(disp_list).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    reimbursement::set_reimbursement_market(
        &db.pool,
        &MarketConfig {
            market: "UK-PSR".into(),
            enabled: true,
            cap: Some(d("85000.00")),
            deadline_days: 5,
            interest_rate: Decimal::ZERO,
        },
        "policy-admin",
    )
    .await
    .unwrap();

    let claim_res = send(
        app.clone(),
        "POST",
        "/v1/reimbursement/claims",
        &cust_id.to_string(),
        "platform",
        "customer",
        false,
        None,
        Some(json!({
            "market": "UK-PSR",
            "account_id": acct,
            "payment_id": pay_id,
            "amount_claimed": "10.00",
            "vulnerability_indicators": ["bereavement"],
            "on_date": "2026-02-01"
        })),
    )
    .await;
    assert_eq!(claim_res.status(), StatusCode::CREATED);
    let claim_id: Uuid = json_body(claim_res).await["claim_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claim_list = send(
        app.clone(),
        "GET",
        &format!("/v1/reimbursement/claims?account_id={acct}"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(claim_list.status(), StatusCode::OK);
    assert_eq!(
        json_body(claim_list).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let claim_cross = send(
        app.clone(),
        "POST",
        &format!("/v1/reimbursement/claims/{claim_id}/decide"),
        "app-other",
        "other",
        "ops_approver",
        true,
        None,
        Some(json!({ "outcome": "refused", "decision_basis": "gross negligence" })),
    )
    .await;
    assert_eq!(claim_cross.status(), StatusCode::NOT_FOUND);

    let claim_bad = send(
        app.clone(),
        "POST",
        &format!("/v1/reimbursement/claims/{claim_id}/decide"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "outcome": "shrug" })),
    )
    .await;
    assert_eq!(claim_bad.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let claim_dec = send(
        app.clone(),
        "POST",
        &format!("/v1/reimbursement/claims/{claim_id}/decide"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "outcome": "refused", "decision_basis": "first-party fraud proven" })),
    )
    .await;
    assert_eq!(claim_dec.status(), StatusCode::OK);

    // 7. Migration dry-run, exception declaration, cross-tenant guard, and commit over HTTP.
    let mb_res = send(
        app.clone(),
        "POST",
        "/v1/migration/batches",
        "mig-1",
        "platform",
        "migration_admin",
        false,
        None,
        Some(json!({
            "source_name": "core-v0",
            "cutover_date": "2026-01-01",
            "mapping_version": "1.0"
        })),
    )
    .await;
    let mb_id: Uuid = json_body(mb_res).await["batch_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let st_open = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/openings"),
        "mig-1",
        "platform",
        "migration_admin",
        false,
        None,
        Some(json!({
            "source_account_id": "LEGACY-42",
            "product_code": "CURRENT",
            "legal_owner": Uuid::now_v7(),
            "currency": "GBP",
            "opening_balance": "250.00",
            "opening_accrued": "0.00",
            "accrued_disclosure": "migrated zero accrual"
        })),
    )
    .await;
    assert_eq!(st_open.status(), StatusCode::OK);

    let bad_ct = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/control-totals"),
        "mig-1",
        "platform",
        "migration_admin",
        false,
        None,
        Some(json!({ "scope": "galaxy", "currency": "GBP", "amount": "250.00" })),
    )
    .await;
    assert_eq!(bad_ct.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Cross-tenant dry-run returns 404.
    let cross_dry = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/dry-run"),
        "mig-other",
        "other",
        "migration_admin",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(cross_dry.status(), StatusCode::NOT_FOUND);

    let dry_res = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/dry-run"),
        "mig-1",
        "platform",
        "migration_admin",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(dry_res.status(), StatusCode::OK);

    // Declare A-14 exception and commit migration book with step-up.
    let exc_res = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/exceptions"),
        "mig-1",
        "platform",
        "migration_admin",
        true,
        None,
        Some(json!({
            "scope": "control_totals",
            "reason": "A-14 declared source control-total exception"
        })),
    )
    .await;
    assert_eq!(exc_res.status(), StatusCode::OK);

    let commit_res = send(
        app.clone(),
        "POST",
        &format!("/v1/migration/batches/{mb_id}/commit"),
        "mig-1",
        "platform",
        "migration_admin",
        true,
        None,
        None,
    )
    .await;
    assert_eq!(commit_res.status(), StatusCode::OK);
    assert_eq!(json_body(commit_res).await["accounts_created"], 1);
}

#[tokio::test]
async fn backoffice_filters_json_csv_export_dead_letter_ack_and_ops_error_paths() {
    use axum::response::IntoResponse as _;

    // 1. Exercise ApiError response mappings directly.
    assert_eq!(
        ApiError::bad_request("bad").into_response().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        ApiError::unauthorized("unauth").into_response().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        ApiError::forbidden("forbid").into_response().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ApiError::service_unavailable("down")
            .into_response()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        ApiError::from(Error::Db(sqlx::Error::PoolTimedOut))
            .into_response()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        ApiError::from(Error::Db(sqlx::Error::RowNotFound))
            .into_response()
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );

    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let owner = Uuid::now_v7();
    let app = api::router_with_config(db.pool.clone(), ApiConfig::default());

    let open = send(
        app.clone(),
        "POST",
        "/v1/accounts",
        "ops-1",
        "platform",
        "ops_agent",
        false,
        None,
        Some(json!({
            "product_code": "CURRENT",
            "legal_owner": owner,
            "opened_on": "2026-01-01"
        })),
    )
    .await;
    let opened_json = json_body(open).await;
    let acct: Uuid = opened_json["account_id"].as_str().unwrap().parse().unwrap();
    let ident = opened_json["identifier"].as_str().unwrap().to_string();

    // Grant a mandate so `get_account_detail` populates `mandates`.
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: acct,
            principal: "delegate-1".into(),
            role: MandateRole::Administer,
            limits: json!({}),
            granted_on: date("2026-01-02"),
            granted_by: owner.to_string(),
        },
    )
    .await
    .unwrap();

    // Seed funding position, deposit + hold (with comma/quote reason for CSV escaping!).
    sqlx::query(
        "INSERT INTO funding_positions (tenant_key, currency, route_confirmed, partner, available) \
         VALUES ('platform', 'GBP', true, 'ClearBank', 250000.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let mv1 = db.fund_cleared(acct, Currency::Gbp, "100.00").await;
    let mv2 = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: Money::new(d("50.00"), Currency::Gbp).unwrap(),
            channel: "wire".into(),
            counterparty: Some("Quoted, \"Corp\"".into()),
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            idempotency_key: "bo-filt-dep-2".into(),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();
    deposits::hold_deposit(&db.pool, mv2.id, "risk, \"review\" needed", "ops-1")
        .await
        .unwrap();
    let _ = mv1;

    // 2. Account list with all filters, account detail with owners + mandates, holds, movements pagination.
    let list_accts = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/accounts?status=open&product_code=CURRENT&identifier={ident}&legal_owner={owner}"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(list_accts.status(), StatusCode::OK);
    assert_eq!(
        json_body(list_accts).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let detail = send(
        app.clone(),
        "GET",
        &format!("/v1/accounts/{acct}"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_json = json_body(detail).await;
    assert_eq!(detail_json["mandates"].as_array().unwrap().len(), 1);

    let holds = send(
        app.clone(),
        "GET",
        &format!("/v1/accounts/{acct}/holds?status=active"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(holds.status(), StatusCode::OK);
    assert_eq!(json_body(holds).await["items"].as_array().unwrap().len(), 1);

    let mvs_p1 = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/accounts/{acct}/movements?currency=GBP&from=2026-01-01&to=2026-12-31&limit=1"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(mvs_p1.status(), StatusCode::OK);
    let mvs_p1_json = json_body(mvs_p1).await;
    let mv_cursor = mvs_p1_json["next_cursor"].as_str().unwrap();

    let mvs_p2 = send(
        app.clone(),
        "GET",
        &format!("/v1/accounts/{acct}/movements?status=cleared&limit=1&cursor={mv_cursor}"),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(mvs_p2.status(), StatusCode::OK);

    // 3. Funding positions, fraud holds filter, audit search pagination, JSON & CSV exports.
    let fp_res = send(
        app.clone(),
        "GET",
        "/v1/funding/positions",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(fp_res.status(), StatusCode::OK);
    assert_eq!(
        json_body(fp_res).await["items"].as_array().unwrap().len(),
        1
    );

    let fh_res = send(
        app.clone(),
        "GET",
        "/v1/fraud/holds?status=active&kind=deposit_hold",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(fh_res.status(), StatusCode::OK);
    assert_eq!(
        json_body(fh_res).await["items"].as_array().unwrap().len(),
        1
    );

    let aud_p1 = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/audit-trail?account_id={acct}&entity_type=movement&from=2026-01-01&to=2026-12-31&limit=1"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(aud_p1.status(), StatusCode::OK);
    if let Some(cur) = json_body(aud_p1).await["next_cursor"].as_str() {
        let aud_p2 = send(
            app.clone(),
            "GET",
            &format!("/v1/audit-trail?limit=1&cursor={cur}"),
            "aud-1",
            "platform",
            "auditor",
            false,
            None,
            None,
        )
        .await;
        assert_eq!(aud_p2.status(), StatusCode::OK);
    }

    let exp_json = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/audit-trail/export?format=json&account_id={acct}&from=2026-01-01&to=2026-12-31"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(exp_json.status(), StatusCode::OK);
    assert!(exp_json.headers().contains_key("x-content-sha256"));
    assert!(!json_body(exp_json).await.as_array().unwrap().is_empty());

    let exp_csv = send(
        app.clone(),
        "GET",
        "/v1/audit-trail/export?format=csv&from=2026-01-01&to=2026-12-31",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(exp_csv.status(), StatusCode::OK);
    let csv_text = String::from_utf8(
        to_bytes(exp_csv.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    // Verifies `csv_escape` quoted a field containing commas and escaped `"` as `""`.
    assert!(csv_text.contains("\"\""));

    // 4. Dead-letter acknowledge branch + oversized note 400 + missing 404.
    let dlq_id = record_dead_letter(
        &db.pool,
        &CommandEnvelope {
            command_id: Uuid::now_v7(),
            tenant_key: "platform".into(),
            idempotency_key: "ack-test".into(),
            actor: "ops-1".into(),
            account_id: Some(acct),
            command: LedgerCommand::FreezeAccount {
                account_id: acct,
                reason: "err".into(),
                scope: "full".into(),
                duration_hours: 1,
            },
        },
        "public/default/ledger-commands-default",
        "transient failure",
        3,
    )
    .await
    .unwrap();

    let big_note = "n".repeat(600);
    let dlq_big = send(
        app.clone(),
        "POST",
        &format!("/v1/ops/dead-letters/{dlq_id}/resolve"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "action": "acknowledge", "note": big_note })),
    )
    .await;
    assert_eq!(dlq_big.status(), StatusCode::BAD_REQUEST);

    let dlq_missing = send(
        app.clone(),
        "POST",
        &format!("/v1/ops/dead-letters/{}/resolve", Uuid::now_v7()),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "action": "acknowledge" })),
    )
    .await;
    assert_eq!(dlq_missing.status(), StatusCode::NOT_FOUND);

    let dlq_ack = send(
        app.clone(),
        "POST",
        &format!("/v1/ops/dead-letters/{dlq_id}/resolve"),
        "app-1",
        "platform",
        "ops_approver",
        true,
        None,
        Some(json!({ "action": "acknowledge", "note": "investigating" })),
    )
    .await;
    assert_eq!(dlq_ack.status(), StatusCode::OK);
    assert_eq!(json_body(dlq_ack).await["status"], "acknowledged");

    // 5. Additional Back Office filter & pagination branches (payments, recon, screening, freezes).
    let pay_filt = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/payments?status=pending&currency=GBP&account_id={acct}&overdue_only=true&held_only=true&from=2026-01-01T00:00:00Z&to=2026-12-31T23:59:59Z&limit=1"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(pay_filt.status(), StatusCode::OK);

    let recon_filt = send(
        app.clone(),
        "GET",
        "/v1/reconciliation/breaks?kind=overdue_pending",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(recon_filt.status(), StatusCode::OK);

    let screen_filt = send(
        app.clone(),
        "GET",
        &format!(
            "/v1/aml/screening-decisions?decision=block&origin=ours&account_id={acct}&limit=1"
        ),
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(screen_filt.status(), StatusCode::OK);

    let freezes_all = send(
        app.clone(),
        "GET",
        "/v1/fraud/freezes?active_only=false&limit=1",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(freezes_all.status(), StatusCode::OK);

    let dlq_list_ack = send(
        app.clone(),
        "GET",
        "/v1/ops/dead-letters?status=acknowledged&limit=1",
        "aud-1",
        "platform",
        "auditor",
        false,
        None,
        None,
    )
    .await;
    assert_eq!(dlq_list_ack.status(), StatusCode::OK);
    assert_eq!(
        json_body(dlq_list_ack).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 6. Internal ops router: /healthz, /readyz, /metrics + 503 when pool is closed.
    let int_app = api::internal_router(ShardRouter::single(db.pool.clone()));
    for path in ["/healthz", "/readyz", "/metrics"] {
        let r = int_app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    db.pool.close().await;
    for path in ["/readyz", "/metrics"] {
        let r = int_app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
