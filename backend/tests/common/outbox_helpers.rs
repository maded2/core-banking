//! Shared fixtures for `ws26_outbox_*` integration suites.
#![allow(dead_code)]

use chrono::NaiveDate;
use rust_decimal::Decimal;
use uuid::Uuid;

use super::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

pub fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

pub fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

pub async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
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

pub async fn seed_interest_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, true, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

pub async fn open_acct(db: &TestDb, product: &str) -> Uuid {
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    opened.account.id
}

pub async fn deposit(db: &TestDb, account: Uuid, amount: &str, channel: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            channel: channel.into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    m.id
}

pub async fn clear(db: &TestDb, movement: Uuid) {
    deposits::clear_deposit(&db.pool, movement, "sys")
        .await
        .unwrap();
}

pub async fn xfer(db: &TestDb, from: Uuid, to: Uuid, amount: &str) -> transfers::TransferResult {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: date("2026-01-10"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap()
}

pub async fn seed_rate(db: &TestDb, from: &str, to: &str, rate: &str) {
    sqlx::query(
        "INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = EXCLUDED.rate",
    )
    .bind(from)
    .bind(to)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
}

pub async fn payloads(db: &TestDb, sql: &str) -> Vec<serde_json::Value> {
    let texts: Vec<String> = sqlx::query_scalar(sql).fetch_all(&db.pool).await.unwrap();
    texts
        .iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect()
}
