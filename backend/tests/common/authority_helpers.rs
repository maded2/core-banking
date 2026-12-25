//! Shared fixtures for `us501_authority_*` integration suites.
#![allow(dead_code, unused_imports, clippy::too_many_arguments)]

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use super::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::authority::{
    self, DecideApprovalRequest, Decision, GrantMandateRequest, MandateRole, SubmitApprovalRequest,
};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

pub fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

pub fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

pub async fn seed_product(db: &TestDb, code: &str) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, true, ARRAY['GBP','EUR'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .execute(&db.pool)
    .await
    .unwrap();
}

pub async fn open_savings(db: &TestDb, product: &str) -> Uuid {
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

pub async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

pub async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    ccy: Currency,
    amount: &str,
    on: &str,
    actor: &str,
) -> Result<transfers::TransferResult, Error> {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), ccy).unwrap(),
            reference: None,
            idempotency_key: format!("xfer-{from}-{to}-{amount}-{on}-{actor}"),
            value_date: date(on),
            actor: actor.into(),
        },
    )
    .await
}

pub async fn grant(
    db: &TestDb,
    account: Uuid,
    principal: &str,
    role: MandateRole,
    limits: serde_json::Value,
    on: &str,
    by: &str,
) {
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: account,
            principal: principal.into(),
            role,
            limits,
            granted_on: date(on),
            granted_by: by.into(),
        },
    )
    .await
    .unwrap();
}

pub async fn submit_approval(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    ccy: Currency,
    amount: &str,
    on: &str,
    by: &str,
) -> Uuid {
    authority::submit_for_approval(
        &db.pool,
        authority::SubmitApprovalRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), ccy).unwrap(),
            reference: None,
            value_date: date(on),
            initiated_by: by.into(),
        },
    )
    .await
    .unwrap()
}

pub async fn decide(
    db: &TestDb,
    id: Uuid,
    decision: Decision,
    by: &str,
    on: &str,
) -> Result<authority::DecidedApproval, Error> {
    authority::decide_approval(
        &db.pool,
        authority::DecideApprovalRequest {
            request_id: id,
            decision,
            decided_by: by.into(),
            on_date: date(on),
            reason: None,
        },
    )
    .await
}

/// Booked balance straight from the movements — the ground truth.
pub async fn booked(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND currency = $2 \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account)
    .bind(ccy.code())
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

pub async fn movement_actors(db: &TestDb, id: Uuid) -> (Option<String>, Option<String>) {
    let row = sqlx::query("SELECT initiated_by, approved_by FROM movements WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    (
        row.try_get("initiated_by").unwrap(),
        row.try_get("approved_by").unwrap(),
    )
}

pub async fn approval_status(db: &TestDb, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-104: mandate roles gate who can act — view reads nothing that moves,
// initiate moves, administer administers, and one principal holds one role.
// ---------------------------------------------------------------------------
