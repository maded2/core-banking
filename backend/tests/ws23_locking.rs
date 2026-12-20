//! Acceptance tests for implementation-plan workstream 2.3 (part 2b) —
//! plan item 1 residue: the owner-scoped limit lock and the tenant-scoped
//! `daily_out` aggregate.
//!
//! The race (verified by code reading, 2026-12-13): `check_outflow`'s
//! `per_transaction` layer is stateless, but `daily_out` compares the
//! attempt against *committed* usage read at pool level — two concurrent
//! outflows from two accounts of one customer both see the same usage and
//! both pass, breaching the limit. The fix: the customer's `legal_owner`
//! rows are locked `FOR UPDATE` inside the money transaction (ordered, so
//! deadlocks stay impossible) and the authoritative check re-runs on the
//! transaction's own connection under that lock — a loser re-reads
//! committed usage and is refused (FR-803/FR-806).
//!
//! The tenant scope (FR-1008): `check_outflow` already resolves limits
//! within the account's tenant, but the usage aggregation summed every
//! account the customer owns — across tenants. Usage is now scoped to the
//! tenant the limit operates in.
//!
//! RED expectation (pre-fix): the two races commit both outflows (2 oks
//! where 1 is allowed); the tenant test's platform payment is refused
//! because the other tenant's outflow counts against the limit.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    chrono::Utc::now().date_naive()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, false, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_tenant_product(db: &TestDb, tenant: &str, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, false, $4, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_payment_config(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (tenant_key, currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         SELECT tenant_key, 'GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00 \
         FROM tenants",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct_with(db: &TestDb, product: &str, owner: Uuid) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id
}

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

async fn beneficiary(db: &TestDb, account: Uuid) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Supplier Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

async fn set_daily_out(db: &TestDb, customer: Uuid, amount: &str, tenant: &str) {
    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: tenant.into(),
            customer_id: customer,
            scope: LimitScope::DailyOut,
            reference_currency: Currency::Gbp,
            limit_amount: d(amount),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "risk-team".into(),
        },
    )
    .await
    .unwrap();
}

async fn count(db: &TestDb, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&db.pool).await.unwrap()
}

// ---------------------------------------------------------------------------
// FR-803/FR-806: concurrent outflows from two accounts of one customer
// serialise on the customer's ownership rows — the loser re-reads
// committed usage and is refused, so the limit is never breached.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_outflows_cannot_breach_the_daily_limit() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let owner = Uuid::now_v7();
    let a1 = open_acct_with(&db, "CURRENT", owner).await;
    let a2 = open_acct_with(&db, "CURRENT", owner).await;
    fund(&db, a1, Currency::Gbp, "500.00").await;
    fund(&db, a2, Currency::Gbp, "500.00").await;
    let b1 = beneficiary(&db, a1).await;
    let b2 = beneficiary(&db, a2).await;
    set_daily_out(&db, owner, "200.00", "platform").await;

    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_pay = |pool: sqlx::PgPool,
                     account: Uuid,
                     benef: Uuid,
                     key: &'static str,
                     ready: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            payments::submit_payment(
                &pool,
                SubmitPaymentRequest {
                    account_id: account,
                    beneficiary_id: benef,
                    currency: "GBP".into(),
                    amount: d("150.00"),
                    reference: None,
                    instant_requested: false,
                    accept_post_funding: false,
                    idempotency_key: key.into(),
                    actor: "customer".into(),
                },
            )
            .await
        })
    };
    let (v1, v2) = tokio::join!(
        spawn_pay(db.pool.clone(), a1, b1, "limit-race-1", ready.clone()),
        spawn_pay(db.pool.clone(), a2, b2, "limit-race-2", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        oks, 1,
        "150 + 150 against a 200 daily limit — exactly one outflow may commit"
    );
    assert_eq!(count(&db, "SELECT count(*)::bigint FROM payments").await, 1);
}

// ---------------------------------------------------------------------------
// FR-1008: the daily_out aggregate is scoped to the tenant the limit
// operates in — one tenant's outflow never counts against another's usage.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_daily_out_aggregate_is_scoped_to_the_tenant() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO tenants (tenant_key, name, actor) \
         VALUES ('acme', 'Acme Bank', 'test')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_tenant_product(&db, "acme", "ACME-CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let owner = Uuid::now_v7();
    let a1 = open_acct_with(&db, "CURRENT", owner).await;
    let a2 = accounts::open_account_in_tenant(
        &db.pool,
        "acme",
        OpenAccountRequest {
            product_code: "ACME-CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    fund(&db, a1, Currency::Gbp, "500.00").await;
    fund(&db, a2, Currency::Gbp, "500.00").await;
    let b1 = beneficiary(&db, a1).await;
    let b2 = beneficiary(&db, a2).await;
    set_daily_out(&db, owner, "300.00", "platform").await;

    // The acme-tenant account carries no limit policy of its own — ungated.
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: a2,
            beneficiary_id: b2,
            currency: "GBP".into(),
            amount: d("200.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "tenant-x".into(),
            actor: "customer".into(),
        },
    )
    .await
    .expect("the acme account carries no limit — the payment goes through");

    // The platform limit sees only platform usage: 200 within the tenant,
    // 200 attempted — inside the 300 cap.
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: a1,
            beneficiary_id: b1,
            currency: "GBP".into(),
            amount: d("200.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "tenant-y".into(),
            actor: "customer".into(),
        },
    )
    .await
    .expect("the platform usage must be scoped to the platform tenant");
    assert_eq!(count(&db, "SELECT count(*)::bigint FROM payments").await, 2);
}

// ---------------------------------------------------------------------------
// The same serialisation covers the transfer path: two concurrent internal-
// customer outflows cannot both pass the daily aggregate.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_transfers_cannot_breach_the_daily_limit() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let a1 = open_acct_with(&db, "CURRENT", owner).await;
    let a2 = open_acct_with(&db, "CURRENT", owner).await;
    let b1 = open_acct_with(&db, "CURRENT", other).await;
    let b2 = open_acct_with(&db, "CURRENT", other).await;
    fund(&db, a1, Currency::Gbp, "500.00").await;
    fund(&db, a2, Currency::Gbp, "500.00").await;
    set_daily_out(&db, owner, "200.00", "platform").await;

    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_xfer =
        |pool: sqlx::PgPool, from: Uuid, to: Uuid, key: &'static str, ready: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
                transfers::transfer(
                    &pool,
                    TransferRequest {
                        from_account: from,
                        to_account: to,
                        money: gbp("150.00"),
                        reference: None,
                        idempotency_key: key.into(),
                        value_date: today(),
                        actor: "customer".into(),
                    },
                )
                .await
            })
        };
    let (v1, v2) = tokio::join!(
        spawn_xfer(db.pool.clone(), a1, b1, "xfer-race-1", ready.clone()),
        spawn_xfer(db.pool.clone(), a2, b2, "xfer-race-2", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        oks, 1,
        "150 + 150 against a 200 daily limit — exactly one transfer may commit"
    );
}
