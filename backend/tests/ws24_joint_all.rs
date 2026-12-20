//! Acceptance tests for implementation-plan workstream 2.4 (item 2, part b) —
//! joint-'all' operating instructions are enforced on every outbound path,
//! and conversions consume the customer's outflow limits.
//!
//! Verified gaps before the fix (2026-12-13, by reading the code):
//!  * `operating_instructions == 'all'` was enforced only in transfers() —
//!    submit_payment, submit_batch and the conversion paths moved money
//!    straight out of a joint account that requires second-holder approval
//!    (FR-106).
//!  * Conversions never consulted limits::check_outflow at all — the debit
//!    side is an outflow like any other (FR-803/FR-806).
//!
//! decide_approval needs no new gate: the approval rail is the sanctioned
//! path for 'all' accounts (submit_for_approval requires 'all' at
//! submission), and its execution runs through transfer_inner, which has
//! carried the in-tx owner-lock + authoritative limit re-check since WS
//! 2.3 part 2b-i.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::batches::{self, BatchItemRequest, SubmitBatchRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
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

async fn seed_payment_config(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: Uuid::now_v7(),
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

async fn owner_of(db: &TestDb, account: Uuid) -> Uuid {
    sqlx::query_scalar(
        "SELECT party_id FROM account_owners WHERE account_id = $1 AND role = 'legal_owner'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn set_instructions(db: &TestDb, account: Uuid, value: &str) {
    sqlx::query("UPDATE accounts SET operating_instructions = $2 WHERE id = $1")
        .bind(account)
        .bind(value)
        .execute(&db.pool)
        .await
        .unwrap();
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

async fn quote_gbp_eur(db: &TestDb, account: Uuid, amount: &str) -> Uuid {
    conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d(amount),
            ttl_seconds: 3600,
            spread: Decimal::ZERO,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

// ---------------------------------------------------------------------------
// FR-106: under 'all', money out moves only through the approval rail —
// payments, batches and conversions refuse directly; the transfer path
// already refused, and that pin stands.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn joint_all_accounts_refuse_payments_and_batches() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let benef = beneficiary(&db, a).await;
    set_instructions(&db, a, "all").await;

    let pay = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer".into(),
        },
    )
    .await;
    let err = pay.expect_err("a payment cannot move directly under 'all' (FR-106)");
    assert!(
        err.to_string().contains("FR-106"),
        "the refusal names the rule: {err}"
    );

    let batch = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: a,
            currency: "GBP".into(),
            idempotency_key: Uuid::now_v7().to_string(),
            items: vec![BatchItemRequest {
                beneficiary_id: benef,
                amount: d("100.00"),
                reference: None,
            }],
            actor: "corporate-app".into(),
        },
    )
    .await;
    let err = batch.expect_err("a batch cannot move directly under 'all' (FR-106)");
    assert!(
        err.to_string().contains("FR-106"),
        "the refusal names the rule: {err}"
    );

    // Control — the transfer path already refused 'all' accounts; that pin stands.
    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("100.00"),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: today(),
            actor: "customer".into(),
        },
    )
    .await;
    let err = xfer.expect_err("the transfer path refuses 'all' accounts (FR-106)");
    assert!(err.to_string().contains("FR-106"));

    // Control — with 'any' restored, the payment is accepted.
    set_instructions(&db, a, "any").await;
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer".into(),
        },
    )
    .await
    .expect("with 'any' the payment is accepted");
}

// ---------------------------------------------------------------------------
// FR-106 + FR-803/FR-806: a conversion refuses under 'all' instructions,
// and otherwise its debit side consumes the customer's daily outflow limit
// exactly like any other outflow.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn conversions_enforce_joint_all_and_outflow_limits() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
    seed_payment_config(&db).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', 1.16)")
        .execute(&db.pool)
        .await
        .unwrap();

    // FR-106: a joint account's conversion refuses at the moment of action.
    set_instructions(&db, a, "all").await;
    let q = quote_gbp_eur(&db, a, "150.00").await;
    let ex = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer-app".into(),
        },
    )
    .await;
    let err = ex.expect_err("a conversion cannot move directly under 'all' (FR-106)");
    assert!(
        err.to_string().contains("FR-106"),
        "the refusal names the rule: {err}"
    );
    set_instructions(&db, a, "any").await;

    // FR-803/FR-806: the conversion's debit side consumes daily_out.
    let owner = owner_of(&db, a).await;
    set_daily_out(&db, owner, "100.00", "platform").await;
    let q = quote_gbp_eur(&db, a, "150.00").await;
    let ex = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer-app".into(),
        },
    )
    .await;
    let err = ex.expect_err("150 GBP ≈ 150 against a 100 daily limit must be refused");
    assert!(
        err.to_string().contains("limit"),
        "the refusal names the limit: {err}"
    );

    // Control — inside the limit, the conversion executes.
    let q = quote_gbp_eur(&db, a, "50.00").await;
    conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer-app".into(),
        },
    )
    .await
    .expect("50 GBP ≈ 50 is inside the 100 daily limit");
}
