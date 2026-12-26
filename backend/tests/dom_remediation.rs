//! Integration tests for DOM-01..DOM-05 remediation tasks.
//!
//! Covers:
//! - DOM-01 (FR-422): tenant opt-in fail-closed funding-route gating
//! - DOM-02 (TR-22): async command-bus pre-acceptance balance/limit checks & conversion routing
//! - DOM-03 (TR-24): PostgreSQL `command_dead_letters` queue + `/v1/ops/dead-letters` resolution
//! - DOM-04 (DR-13 Rule 4 / DR-16 Rule 4): same-day capitalisation exclusion, rounding residue
//!   attribution, and scheduler daily accrual + month-end capitalisation jobs
//! - DOM-05 (DR-14): `debit_policy`, `negative_cause`, `negative_since` tracking & recovery

mod common;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::db::ShardRouter;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::interest::{self, AccrualRequest, CapitaliseRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::tenancy;
use corebank_backend::workers::command_bus::{
    CommandEnvelope, DEFAULT_COMMAND_TOPIC_PREFIX, InMemoryCommandBus, LedgerCommand,
    record_dead_letter, shard_command_topic,
};
use corebank_backend::workers::scheduler::{JobWatermarks, run_periodic_jobs_once};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::Row;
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

#[tokio::test]
async fn dom01_fail_closed_funding_route_when_tenant_policy_enabled() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["USD"], false).await;
    let acct = db.open_account("CURRENT").await;

    let dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: Money::new(d("1000.00"), Currency::Usd).unwrap(),
            channel: "wire".into(),
            counterparty: Some("Sender".into()),
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: Some("savings".into()),
            idempotency_key: "dom01-dep-1".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, dep.id, "test")
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('USD', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Alice".into(),
            currency: "USD".into(),
            scheme_details: json!({"routing": "021000021", "account": "12345678"}),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();

    // Enable strict fail-closed funding route policy for tenant 'platform'.
    tenancy::set_require_funding_route(&db.pool, "platform", true, "treasury-1")
        .await
        .unwrap();
    assert!(
        tenancy::require_funding_route(&db.pool, "platform")
            .await
            .unwrap()
    );

    // No funding_positions row exists for USD -> refused fail-closed.
    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef.id,
            currency: "USD".into(),
            amount: d("100.00"),
            reference: Some("strict-check".into()),
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "dom01-pay-refused".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("no confirmed funding route is configured"),
        "expected fail-closed funding refusal, got: {err}"
    );

    // Explicit accept_post_funding overrides the funding gate (FR-422).
    let accepted = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef.id,
            currency: "USD".into(),
            amount: d("100.00"),
            reference: Some("post-funded".into()),
            instant_requested: false,
            accept_post_funding: true,
            idempotency_key: "dom01-pay-postfunded".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(accepted.status, "pending");
}

#[tokio::test]
async fn dom02_async_command_bus_pre_acceptance_capacity_and_conversion_routing() {
    let db = TestDb::new().await;
    db.seed_product("MULTI", &["USD", "GBP"], false).await;
    let acct1 = db.open_account("MULTI").await;
    let acct2 = db.open_account("MULTI").await;

    let dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct1,
            money: Money::new(d("100.00"), Currency::Usd).unwrap(),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "dom02-dep-1".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, dep.id, "test")
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('USD', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct1,
            name: "Bob".into(),
            currency: "USD".into(),
            scheme_details: json!({"routing": "021000021", "account": "99999999"}),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) \
         VALUES ('platform', 'USD', 'GBP', 0.80) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = 0.80",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let bus = Arc::new(InMemoryCommandBus::default());
    let router = ShardRouter::single(db.pool.clone());
    let topic = shard_command_topic(
        DEFAULT_COMMAND_TOPIC_PREFIX,
        router.shard_id_for_tenant("platform"),
    );
    let app = api::router_with_shards_and_commands(
        router,
        ApiConfig {
            auth_hmac_secret: None,
        },
        bus.clone(),
        DEFAULT_COMMAND_TOPIC_PREFIX.to_string(),
    );

    // Over-balance transfer must fail closed at HTTP acceptance (not 202) and publish nothing.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/transfers")
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("idempotency-key", "dom02-xfer-over")
                .body(Body::from(
                    json!({
                        "from_account": acct1,
                        "to_account": acct2,
                        "amount": "500.00",
                        "currency": "USD",
                        "value_date": "2026-01-10"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(bus.topic_len(&topic).await, 0);

    // Over-balance payment must fail closed at HTTP acceptance (not 202) and publish nothing.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct1}/payments"))
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("idempotency-key", "dom02-pay-over")
                .body(Body::from(
                    json!({
                        "beneficiary_id": benef.id,
                        "currency": "USD",
                        "amount": "500.00"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(bus.topic_len(&topic).await, 0);

    // Quote FX conversion for 50.00 USD -> GBP and execute via command bus (202 Accepted).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/accounts/{acct1}/conversions/quote"))
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .body(Body::from(
                    json!({
                        "from_currency": "USD",
                        "to_currency": "GBP",
                        "amount_from": "50.00",
                        "ttl_seconds": 60
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let quote_id: Uuid = json_body(res).await["quote_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/conversions/execute")
                .header("content-type", "application/json")
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .header("idempotency-key", "dom02-conv-1")
                .body(Body::from(json!({ "quote_id": quote_id }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    assert_eq!(bus.topic_len(&topic).await, 1);

    // Consumer drains the shard command topic, executes the conversion, and updates balances.
    let processed = bus.drain_topic(&topic, &db.pool).await.unwrap();
    assert_eq!(processed, 1);
    let gbp = deposits::balance_view(&db.pool, acct1, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(gbp.booked, d("40.00"));
}

#[tokio::test]
async fn dom03_command_dead_letters_queue_and_backoffice_resolution() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["USD"], false).await;
    let acct = db.open_account("CURRENT").await;

    sqlx::query(
        "INSERT INTO tenants (tenant_key, name, status, actor) VALUES ('other', 'Other', 'active', 'test')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let env = CommandEnvelope {
        command_id: Uuid::now_v7(),
        tenant_key: "platform".into(),
        idempotency_key: "dom03-cmd-1".into(),
        actor: "ops-1".into(),
        account_id: Some(acct),
        command: LedgerCommand::FreezeAccount {
            account_id: acct,
            reason: "test failure".into(),
            scope: "full".into(),
            duration_hours: 24,
        },
    };

    let dlq_id = record_dead_letter(
        &db.pool,
        &env,
        "public/default/ledger-commands-shard-0",
        "permanent domain refusal",
        5,
    )
    .await
    .unwrap();

    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    // Auditor in tenant 'platform' can read open dead letters with age_seconds.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/ops/dead-letters?status=open")
                .header("x-principal", "aud-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], dlq_id.to_string());
    assert_eq!(items[0]["command_type"], "freeze_account");
    assert_eq!(items[0]["retry_count"], 5);
    assert_eq!(items[0]["status"], "open");
    assert!(items[0]["age_seconds"].as_i64().unwrap() >= 0);

    // Other tenant sees zero dead letters.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/ops/dead-letters")
                .header("x-principal", "aud-other")
                .header("x-tenant-key", "other")
                .header("x-role", "auditor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_body(res).await["items"].as_array().unwrap().len(), 0);

    // Auditor cannot resolve (403); ops_approver without step-up gets 403.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/ops/dead-letters/{dlq_id}/resolve"))
                .header("content-type", "application/json")
                .header("x-principal", "aud-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "auditor")
                .header("x-step-up", "verified")
                .body(Body::from(json!({ "action": "resolve" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/ops/dead-letters/{dlq_id}/resolve"))
                .header("content-type", "application/json")
                .header("x-principal", "app-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_approver")
                .body(Body::from(json!({ "action": "resolve" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // ops_approver with step-up resolves and records audit entry.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/ops/dead-letters/{dlq_id}/resolve"))
                .header("content-type", "application/json")
                .header("x-principal", "app-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_approver")
                .header("x-step-up", "verified")
                .body(Body::from(
                    json!({ "action": "resolve", "owner": "ops-lead", "note": "replayed manually" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let resolved = json_body(res).await;
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["owner"], "ops-lead");

    let audit_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'command_dead_letter_resolved' AND entity_id = $1",
    )
    .bind(dlq_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audit_cnt, 1);
}

#[tokio::test]
async fn dom04_interest_rule4_rounding_residue_and_scheduler_jobs() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, 'SAVINGS', 'Savings', true, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', 0.05, 'act_365_fixed', 'monthly', 0, '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let acct = db.open_account("SAVINGS").await;
    let dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: Money::new(d("10000.00"), Currency::Gbp).unwrap(),
            channel: "fps".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            idempotency_key: "dom04-dep-1".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, dep.id, "test")
        .await
        .unwrap();

    // Run scheduler pass on month-end (2026-01-31): triggers daily accrual + month-end capitalisation.
    let mut wm = JobWatermarks::default();
    let report = run_periodic_jobs_once(&db.pool, date("2026-01-31"), "scheduler-test", &mut wm)
        .await
        .unwrap();
    assert!(report.acquired_leader_lock);
    assert_eq!(report.interest_accrued, 1);
    assert_eq!(report.interest_capitalised, 1);

    // DR-16 Rule 4: verify rounding_residue & rounding_attributed_to persisted on interest_postings.
    let row = sqlx::query(
        "SELECT accrued_total, gross, rounding_residue, rounding_attributed_to \
         FROM interest_postings WHERE account_id = $1 AND currency = 'GBP' AND period_end = '2026-01-31'",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let unrounded: Decimal = row.try_get("accrued_total").unwrap();
    let gross: Decimal = row.try_get("gross").unwrap();
    let residue: Decimal = row.try_get("rounding_residue").unwrap();
    let attributed: String = row.try_get("rounding_attributed_to").unwrap();
    assert_eq!(residue, gross - unrounded);
    assert_eq!(attributed, "bank_interest_rounding_account");

    // DR-13 Rule 4: even if accrual runs AFTER capitalisation on period_end, the same-day
    // interest-capitalisation credit is excluded from period_end's accrual base.
    let acct2 = db.open_account("SAVINGS").await;
    let dep2 = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct2,
            money: Money::new(d("10000.00"), Currency::Gbp).unwrap(),
            channel: "fps".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            idempotency_key: "dom04-dep-2".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, dep2.id, "test")
        .await
        .unwrap();
    // Accrue 2026-02-01..2026-02-27, capitalise on 2026-02-28 FIRST, then accrue 2026-02-28.
    for day in 1..=27 {
        interest::accrue_day(
            &db.pool,
            AccrualRequest {
                account_id: acct2,
                currency: Currency::Gbp,
                on_date: NaiveDate::from_ymd_opt(2026, 2, day).unwrap(),
            },
        )
        .await
        .unwrap();
    }
    let posted = interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: acct2,
            currency: Currency::Gbp,
            period_end: date("2026-02-28"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .expect("posting created");
    assert!(posted.net > Decimal::ZERO);

    let last_day = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: acct2,
            currency: Currency::Gbp,
            on_date: date("2026-02-28"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        last_day.booked_balance,
        d("10000.00"),
        "DR-13 Rule 4: capitalised interest posted on period_end must not accrue on period_end"
    );

    // Next day (2026-03-01) DOES include the capitalised principal.
    let next_day = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: acct2,
            currency: Currency::Gbp,
            on_date: date("2026-03-01"),
        },
    )
    .await
    .unwrap();
    assert_eq!(next_day.booked_balance, d("10000.00") + posted.net);
}

#[tokio::test]
async fn dom05_transient_negative_balance_tracking_and_balance_api() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["USD"], false).await;
    let acct = db.open_account("CURRENT").await;

    let dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: Money::new(d("50.00"), Currency::Usd).unwrap(),
            channel: "ach".into(),
            counterparty: Some("Payer".into()),
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "dom05-dep-1".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, dep.id, "test")
        .await
        .unwrap();

    // Reversal pushes balance to -30.00 USD -> tracks negative_cause and negative_since.
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: dep.id,
            amount: Money::new(d("80.00"), Currency::Usd).unwrap(),
            reason: "ACH R01 return".into(),
            value_date: date("2026-01-11"),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();

    let app = api::router_with_config(
        db.pool.clone(),
        ApiConfig {
            auth_hmac_secret: None,
        },
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{acct}/balances/USD"))
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bal = json_body(res).await;
    assert_eq!(d(bal["booked"].as_str().unwrap()), d("-30.00"));
    assert_eq!(bal["debit_policy"], "transient_only");
    assert_eq!(bal["negative_cause"], "deposit_reversal");
    assert!(bal["negative_since"].is_string());
    assert!(
        bal["negative_debt"]
            .as_str()
            .unwrap()
            .contains("deposit_reversal")
    );

    // Clearing a new deposit brings balance back to +20.00 USD -> clears negative_cause/since.
    let recovery = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: Money::new(d("50.00"), Currency::Usd).unwrap(),
            channel: "wire".into(),
            counterparty: Some("Topup".into()),
            value_date: date("2026-01-12"),
            booking_date: date("2026-01-12"),
            source_of_funds: None,
            idempotency_key: "dom05-dep-2".into(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, recovery.id, "test")
        .await
        .unwrap();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{acct}/balances/USD"))
                .header("x-principal", "ops-1")
                .header("x-tenant-key", "platform")
                .header("x-role", "ops_agent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let recovered = json_body(res).await;
    assert_eq!(d(recovered["booked"].as_str().unwrap()), d("20.00"));
    assert_eq!(recovered["debit_policy"], "transient_only");
    assert!(recovered["negative_cause"].is_null());
    assert!(recovered["negative_since"].is_null());
    assert!(recovered["negative_debt"].is_null());
}
