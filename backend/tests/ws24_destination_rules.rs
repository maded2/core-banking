//! Acceptance tests for implementation-plan workstream 2.4 (item 2, part d) —
//! destination rules: TR-17 cross-tenant ban, destination-currency
//! eligibility, and landing-balance auto-creation.
//!
//! Verified gaps before the fix (2026-12-13, by reading the code):
//!  * `transfer()`/`transfer_inner` never compared tenants — money moved
//!    freely across tenant boundaries (TR-17).
//!  * Neither the transfer credit leg nor the conversion credit leg checked
//!    the destination product's `eligible_currencies` — money landed where
//!    it is not offered (FR-204/DR-03), and no balances row was created.
//!
//! The fix: transfers refuse across tenants and into unoffered currencies;
//! eligible landings auto-create the balances row when it is missing (the
//! DR-04 shape credits use) — the landing balance exists before the credit
//! lands.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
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

async fn open_acct_in_tenant(db: &TestDb, tenant: &str, product: &str) -> Uuid {
    accounts::open_account_in_tenant(
        &db.pool,
        tenant,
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

async fn xfer(db: &TestDb, from: Uuid, to: Uuid, amount: &str) -> transfers::TransferResult {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: gbp(amount),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: today(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// TR-17: a transfer never crosses tenant boundaries — not even between two
// accounts of the same customer.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfers_do_not_cross_tenants() {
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
    let a1 = open_acct(&db, "CURRENT").await;
    let a2 = open_acct_in_tenant(&db, "acme", "ACME-CURRENT").await;
    let a3 = open_acct(&db, "CURRENT").await;
    fund(&db, a1, Currency::Gbp, "500.00").await;

    let x = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a1,
            to_account: a2,
            money: gbp("100.00"),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: today(),
            actor: "customer".into(),
        },
    )
    .await;
    let err = x.expect_err("a transfer cannot cross tenants (TR-17)");
    assert!(
        err.to_string().contains("TR-17"),
        "the refusal names the rule: {err}"
    );

    // Control — the same tenant lands.
    xfer(&db, a1, a3, "100.00").await;
}

// ---------------------------------------------------------------------------
// FR-204/DR-03: money never lands where it is not offered — the destination
// product must offer the currency.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfers_do_not_land_in_unoffered_currencies() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_product(&db, "EURONLY", &["EUR"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "EURONLY").await;
    fund(&db, a, Currency::Gbp, "500.00").await;

    let x = transfers::transfer(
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
    let err = x.expect_err("GBP is not offered by the destination product");
    assert!(
        err.to_string().contains("not offered"),
        "the refusal names the rule: {err}"
    );
}

// ---------------------------------------------------------------------------
// DR-04: the landing balance exists before the credit lands — auto-created
// when the destination is eligible but the row is missing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_landing_balance_is_created_when_missing() {
    let db = TestDb::new().await;
    seed_product(&db, "BOTH", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "BOTH").await;
    let b = open_acct(&db, "BOTH").await;
    fund(&db, a, Currency::Gbp, "500.00").await;
    // The destination is eligible for GBP but the row is gone — a product
    // whose eligible list grew after opening, or a row removed in error,
    // must still land: the balance is auto-created.
    sqlx::query("DELETE FROM balances WHERE account_id = $1 AND currency = 'GBP'")
        .bind(b)
        .execute(&db.pool)
        .await
        .unwrap();

    xfer(&db, a, b, "100.00").await;
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM balances WHERE account_id = $1 AND currency = 'GBP'",
    )
    .bind(b)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(origin, "auto_created");
}

// ---------------------------------------------------------------------------
// FR-204: a conversion refuses into a currency the product does not offer.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn conversions_do_not_land_in_unoffered_currencies() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "500.00").await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', 1.16)")
        .execute(&db.pool)
        .await
        .unwrap();

    let q = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: a,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 3600,
            spread: Decimal::ZERO,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    let ex = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q.id,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer-app".into(),
        },
    )
    .await;
    let err = ex.expect_err("EUR is not offered by the account's product");
    assert!(
        err.to_string().contains("not offered"),
        "the refusal names the rule: {err}"
    );
}

// ---------------------------------------------------------------------------
// DR-04 on the conversion path: the landing balance is auto-created when the
// target currency is offered but the row is missing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_conversion_landing_balance_is_created_when_missing() {
    let db = TestDb::new().await;
    seed_product(&db, "BOTH", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "BOTH").await;
    fund(&db, a, Currency::Gbp, "500.00").await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', 1.16)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM balances WHERE account_id = $1 AND currency = 'EUR'")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    let q = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: a,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 3600,
            spread: Decimal::ZERO,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q.id,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "customer-app".into(),
        },
    )
    .await
    .expect("the conversion executes");
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM balances WHERE account_id = $1 AND currency = 'EUR'",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(origin, "auto_created");
}
