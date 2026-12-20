//! Acceptance tests for US-105 — See exactly which balances my money is in.
//!
//! Story criteria (user-stories.md):
//!  * Per currency I can see: booked, available, held, pending credits,
//!    pending debits, and value-dated figures (FR-701). Accrued-not-posted
//!    arrives with interest (Epic 4); the view is built to admit it.
//!  * Holds show the availability they reduce (FR-704) — covered by the
//!    held figure and the US-002 hold tests; re-asserted here as part of
//!    the labelled set.
//!  * Back-valued movements have a defined effect on availability and on
//!    the temporal view (FR-705).
//!  * DoD: the state as of any past date reproduces what the customer was
//!    shown then — including imported dates (FR-706).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::statements::{self, StatementRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

async fn setup(db: &TestDb) -> Uuid {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    opened.account.id
}

async fn deposit(db: &TestDb, account: Uuid, amount: &str, value: &str, booking: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp(amount),
            channel: "cash".into(),
            counterparty: None,
            value_date: date(value),
            booking_date: date(booking),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    m.id
}

// ---------------------------------------------------------------------------
// FR-701: every distinguishable figure is exposed per currency — booked,
// available, held, pending credits, pending debits — and they are
// internally consistent (available = booked − held − pending).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn every_distinguishable_figure_is_exposed_per_currency() {
    let db = TestDb::new().await;
    let account = setup(&db).await;

    // 100 received (pending credit), 200 cleared then held, 50 cleared.
    deposit(&db, account, "100.00", "2026-02-01", "2026-02-01").await;
    let m2 = deposit(&db, account, "200.00", "2026-02-01", "2026-02-01").await;
    deposits::clear_deposit(&db.pool, m2, "sys").await.unwrap();
    deposits::hold_deposit(&db.pool, m2, "review", "risk-1")
        .await
        .unwrap();
    let m3 = deposit(&db, account, "50.00", "2026-02-01", "2026-02-01").await;
    deposits::clear_deposit(&db.pool, m3, "sys").await.unwrap();

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();

    assert_eq!(view.booked, d("350.00"));
    assert_eq!(view.held, d("200.00"));
    assert_eq!(view.pending, d("100.00"), "pending credits");
    assert_eq!(
        view.pending_debits,
        Decimal::ZERO,
        "no pending debits exist"
    );
    assert_eq!(view.available, d("50.00"));
    // Consistency: available is booked minus what is not spendable.
    assert_eq!(
        view.available,
        view.booked - view.held - view.pending - view.pending_debits
    );
}

// ---------------------------------------------------------------------------
// FR-705: a back-valued movement (value date in the past, booked later —
// the imported-or-corrected case) has a defined effect: it belongs to the
// business day it is value-dated to, in both the temporal view and the
// statement for that period.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn back_valued_movement_lands_on_its_value_date() {
    let db = TestDb::new().await;
    let account = setup(&db).await;

    // Value-dated Jan 20, booked Feb 2 (back-valued).
    let m = deposit(&db, account, "80.00", "2026-01-20", "2026-02-02").await;
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();

    // The temporal view as of Jan 31 includes it — value date governs.
    let jan = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-31"))
        .await
        .unwrap();
    assert_eq!(jan.booked, d("80.00"));

    // The January statement includes it; the February statement does not
    // double-count it (it is not value-dated in February).
    let january = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(january.lines.len(), 1);
    assert_eq!(january.closing.booked, d("80.00"));

    let february = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-02-01"),
            to: date("2026-02-28"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        february.lines.len(),
        0,
        "booking date does not place a movement"
    );
    // Opening of February carries it forward.
    assert_eq!(february.opening.booked, d("80.00"));
    assert_eq!(february.closing.booked, d("80.00"));
}

// ---------------------------------------------------------------------------
// FR-705 / FR-706: a back-valued reversal (debiting a past day) reduces the
// temporal figure for that past day — availability and history stay one
// truth.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn back_valued_reversal_reduces_the_past_temporal_figure() {
    let db = TestDb::new().await;
    let account = setup(&db).await;

    let m = deposit(&db, account, "100.00", "2026-01-15", "2026-01-15").await;
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();

    // Reversal value-dated Jan 25 (back-valued relative to a Feb booking).
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m,
            amount: gbp("100.00"),
            reason: "late recall of a January credit".into(),
            value_date: date("2026-01-25"),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();

    // As of Jan 20 (before the reversal's value date): still 100.
    let before = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-20"))
        .await
        .unwrap();
    assert_eq!(before.booked, d("100.00"));

    // As of Jan 31 (after): zero.
    let after = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-31"))
        .await
        .unwrap();
    assert_eq!(after.booked, Decimal::ZERO);
}

// ---------------------------------------------------------------------------
// FR-706 DoD: the temporal view reproduces what the customer was shown then
// — an "imported date" case: a movement whose value date precedes the
// account's own opening convention is still placed by its value date.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn temporal_view_reproduces_the_past_including_imported_dates() {
    let db = TestDb::new().await;
    let account = setup(&db).await;

    // An imported opening balance, value-dated before the account was
    // formally opened in this system (migration case, FR-1105 territory).
    deposit(&db, account, "500.00", "2025-12-01", "2026-01-01").await;

    // As of 2025-12-31 the customer "was shown" 500 — reproducible.
    let as_of = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2025-12-31"))
        .await
        .unwrap();
    assert_eq!(as_of.booked, d("500.00"));

    // And today's view still carries it.
    let today = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(today.booked, d("500.00"));
}
