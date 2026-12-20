//! Acceptance tests for implementation-plan workstream 2.4 (item 1) —
//! the append-only trigger's attribution and terminal-state guards.
//!
//! Verified gaps before the fix (2026-12-13, by reading reject_mutation):
//!  * the movements immutability chain omits `initiated_by` AND
//!    `approved_by` — attribution is editable today;
//!  * there is no terminal-state guard — any status→status transition
//!    passes, so a settled movement can be un-settled.
//!
//! The permitted lifecycle is unchanged: received→cleared, received/
//! cleared→held, held→cleared/cancelled, received→failed/cancelled, and
//! reason edits at any state. What becomes structural is the dead end:
//! cleared, failed and cancelled do not give way — the ledger never
//! un-settles, un-fails or un-cancels.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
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

async fn deposit_raw(db: &TestDb, account: Uuid, amount: &str, channel: &str) -> Uuid {
    deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: account,
            money: gbp(amount),
            channel: channel.into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "teller".into(),
        },
    )
    .await
    .unwrap()
    .id
}

/// A cleared movement: deposited and cleared (received → cleared).
async fn fund_cleared(db: &TestDb, account: Uuid, amount: &str) -> Uuid {
    let m = deposit_raw(db, account, amount, "opening").await;
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();
    m
}

async fn movement_by_channel(db: &TestDb, account: Uuid, channel: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM movements WHERE account_id = $1 AND channel = $2")
        .bind(account)
        .bind(channel)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-901/FR-902: who moved money is part of the record — attribution is
// never editable, by anyone, through any path.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn attribution_fields_are_immutable() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund_cleared(&db, a, "100.00").await;
    let m = movement_by_channel(&db, a, "opening").await;

    let r = sqlx::query("UPDATE movements SET initiated_by = 'somebody-else' WHERE id = $1")
        .bind(m)
        .execute(&db.pool)
        .await;
    let err = r.expect_err("initiated_by must be immutable — attribution is not editable");
    assert!(
        err.to_string().contains("append-only"),
        "the refusal names the rule: {err}"
    );

    let r = sqlx::query("UPDATE movements SET approved_by = 'somebody-else' WHERE id = $1")
        .bind(m)
        .execute(&db.pool)
        .await;
    let err = r.expect_err("approved_by must be immutable — attribution is not editable");
    assert!(
        err.to_string().contains("append-only"),
        "the refusal names the rule: {err}"
    );

    // The record stands as it was written.
    let (initiated, approved): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT initiated_by, approved_by FROM movements WHERE id = $1")
            .bind(m)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(initiated.as_deref(), Some("teller"));
    assert_eq!(approved, None);
}

// ---------------------------------------------------------------------------
// The ledger's dead ends: cleared, failed and cancelled do not give way —
// a settled movement is never un-settled, a failed or cancelled one never
// resurrected. The permitted lifecycle around them is untouched.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn terminal_movement_states_are_not_exited() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    let cleared = fund_cleared(&db, a, "100.00").await;

    // received → failed and received → cancelled are permitted paths —
    // the cheque-return shape us004 uses, and a teller correction.
    let m_fail = deposit_raw(&db, a, "50.00", "branch-cash").await;
    sqlx::query("UPDATE movements SET status = 'failed', reason = 'cheque returned' WHERE id = $1")
        .bind(m_fail)
        .execute(&db.pool)
        .await
        .unwrap();
    let m_cancel = deposit_raw(&db, a, "60.00", "branch-cash").await;
    sqlx::query("UPDATE movements SET status = 'cancelled', reason = 'teller error' WHERE id = $1")
        .bind(m_cancel)
        .execute(&db.pool)
        .await
        .unwrap();

    for (id, from, to) in [
        (cleared, "cleared", "cancelled"),
        (cleared, "cleared", "failed"),
        (m_fail, "failed", "cleared"),
        (m_cancel, "cancelled", "cleared"),
    ] {
        let r = sqlx::query("UPDATE movements SET status = $2 WHERE id = $1")
            .bind(id)
            .bind(to)
            .execute(&db.pool)
            .await;
        let err = r.expect_err(&format!(
            "{from} → {to} must be refused — terminal states are dead ends"
        ));
        assert!(
            err.to_string().contains("cannot move to"),
            "the refusal names the transition: {err}"
        );
    }

    // Positive controls — the permitted lifecycle still works, and reason
    // stays editable at any state (the ledger's only mutable fields).
    let m_ok = deposit_raw(&db, a, "70.00", "branch-cash").await;
    deposits::clear_deposit(&db.pool, m_ok, "sys")
        .await
        .unwrap();
    sqlx::query("UPDATE movements SET reason = 'annotated' WHERE id = $1")
        .bind(m_ok)
        .execute(&db.pool)
        .await
        .unwrap();
}
