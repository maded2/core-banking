//! WS 2.4 item 3 — close_account guards & FR-312 dormant-receiver routing.
//!
//! Closure refuses, before anything moves, on: a negative booked balance,
//! movements dated after the closure date, and unresolved held suspense —
//! each with an actionable message. A residual payout to a DORMANT
//! receiving account cannot be a direct credit (FR-312): it is routed
//! through a held suspense entry against the receiver, which lands when
//! the account is reactivated.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::lifecycle::{self, CloseAccountRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $3, false, $4, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(code)
    .bind(
        currencies
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>(),
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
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

async fn raw_movement(
    db: &TestDb,
    account: Uuid,
    direction: &str,
    amount: &str,
    channel: &str,
    on: &str,
) {
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', $3, $4, $5, $5, 'cleared', $6, 'system')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(d(amount))
    .bind(direction)
    .bind(date(on))
    .bind(channel)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn account_status(db: &TestDb, account: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn booked(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    deposits::balance_view(&db.pool, account, ccy)
        .await
        .unwrap()
        .booked
}

async fn close(
    db: &TestDb,
    account: Uuid,
    residual: Option<Uuid>,
    on: &str,
) -> Result<lifecycle::ClosureResult, Error> {
    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: account,
            residual_account: residual,
            actor: "ops".into(),
            on_date: date(on),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// FR-1004 (WS 2.4): a negative booked balance at the closure date refuses
// closure with a message that says what to do — and nothing moves.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn negative_balance_refuses_closure_actionably() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "100.00").await;
    // A fee beyond the balance drives the booked figure negative.
    raw_movement(&db, a, "debit", "150.00", "fee", "2026-01-10").await;

    let err = close(&db, a, None, "2026-01-31")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("negative"),
        "the refusal names the problem: {err}"
    );
    assert!(err.contains("GBP"), "the refusal names the currency: {err}");
    assert_eq!(account_status(&db, a).await, "open", "nothing moved");
}

// ---------------------------------------------------------------------------
// FR-1004 (WS 2.4): movements dated after the closure date would land on a
// closed account — refuse, actionable, nothing moves.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn future_dated_movements_refuse_closure() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "100.00").await;
    raw_movement(&db, a, "credit", "50.00", "transfer", "2026-02-01").await;

    let err = close(&db, a, None, "2026-01-31")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("after the closure date"),
        "the refusal explains the dating: {err}"
    );
    assert_eq!(account_status(&db, a).await, "open", "nothing moved");
}

// ---------------------------------------------------------------------------
// FR-1004 (WS 2.4): unresolved held suspense entries are obligations on the
// account — refuse, actionable, nothing moves.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn held_suspense_refuses_closure() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "100.00").await;
    sqlx::query(
        "INSERT INTO suspense (id, account_id, currency, amount, value_date, \
         reason, status) \
         VALUES ($1, $2, 'GBP', $3, $4, $5, 'held')",
    )
    .bind(Uuid::now_v7())
    .bind(a)
    .bind(d("40.00"))
    .bind(date("2026-01-10"))
    .bind("unresolved incoming credit")
    .execute(&db.pool)
    .await
    .unwrap();

    let err = close(&db, a, None, "2026-01-31")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("suspense"),
        "the refusal names the obligation: {err}"
    );
    assert!(err.contains("GBP"), "the refusal names the currency: {err}");
    assert_eq!(account_status(&db, a).await, "open", "nothing moved");
}

// ---------------------------------------------------------------------------
// FR-312 (WS 2.4): a residual payout to a DORMANT receiver is not a direct
// credit — it is routed through a held suspense entry against the receiver
// (landing on reactivation), while the closing account still empties and
// the disposition names the route.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dormant_receiver_takes_residual_through_suspense() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let r = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "500.00").await;
    fund(&db, r, Currency::Gbp, "10.00").await;
    sqlx::query("UPDATE accounts SET status = 'dormant' WHERE id = $1")
        .bind(r)
        .execute(&db.pool)
        .await
        .unwrap();

    let result = close(&db, a, Some(r), "2026-01-31").await.unwrap();
    assert_eq!(account_status(&db, a).await, "closed");

    let disp = result
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Gbp)
        .unwrap();
    assert_eq!(disp.residual, d("500.00"));
    assert!(
        disp.payout_debit_id.is_some(),
        "the residual leaves the closing account"
    );
    assert!(
        disp.payout_credit_id.is_none(),
        "no direct credit to a dormant receiver"
    );
    assert!(
        disp.suspense_id.is_some(),
        "the payout is routed through suspense (FR-312)"
    );
    assert!(!disp.zero_rule_applied);

    let sus: (Uuid, String, Decimal, String, NaiveDate) = sqlx::query_as(
        "SELECT account_id, currency, amount, status, value_date FROM suspense \
         WHERE id = $1",
    )
    .bind(disp.suspense_id.unwrap())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(sus.0, r, "the suspense entry stands against the receiver");
    assert_eq!(sus.1, "GBP");
    assert_eq!(sus.2, d("500.00"));
    assert_eq!(sus.3, "held");
    assert_eq!(sus.4, date("2026-01-31"));

    // The receiver's own money is untouched; the closing account is empty.
    assert_eq!(booked(&db, r, Currency::Gbp).await, d("10.00"));
    assert_eq!(booked(&db, a, Currency::Gbp).await, Decimal::ZERO);
}
