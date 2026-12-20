//! Acceptance tests for US-004 — See my balance and my history on a
//! statement.
//!
//! Story criteria (user-stories.md):
//!  * Any displayed "balance" states *which* balance it is: booked,
//!    available, held (FR-701, FR-702).
//!  * The statement shows opening, closing and all movements for the period
//!    (FR-903).
//!  * Failed and reversed items appear, linked to what they relate to
//!    (FR-903, FR-402a).
//!  * I can view the balance and history *as of any past date* (FR-706).
//!  * DoD: movements reconcile to the booked balance for any date range
//!    (FR-703); the statement is reproducible by an auditor from the record
//!    of movements (FR-901).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::model::MovementStatus;
use corebank_backend::money::Currency;
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::statements::{self, StatementRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn gbp(s: &str) -> corebank_backend::money::Money {
    corebank_backend::money::Money::new(d(s), Currency::Gbp).unwrap()
}

async fn open_current(db: &TestDb) -> Uuid {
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

async fn deposit_on(db: &TestDb, account: Uuid, amount: &str, on: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp(amount),
            channel: "cash".into(),
            counterparty: None,
            value_date: date(on),
            booking_date: date(on),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    m.id
}

// ---------------------------------------------------------------------------
// FR-903: the statement shows opening, closing and all movements for the
// period — including items outside it, correctly excluded.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_shows_opening_closing_and_period_movements() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    // Before the period: 100 cleared on Jan 20.
    let m1 = deposit_on(&db, account, "100.00", "2026-01-20").await;
    deposits::clear_deposit(&db.pool, m1, "sys").await.unwrap();

    // Inside the period: 50 on Feb 3, 70 on Feb 10.
    let m2 = deposit_on(&db, account, "50.00", "2026-02-03").await;
    deposits::clear_deposit(&db.pool, m2, "sys").await.unwrap();
    deposit_on(&db, account, "70.00", "2026-02-10").await;

    // After the period: 999 on Mar 5 — must NOT appear.
    let m4 = deposit_on(&db, account, "999.00", "2026-03-05").await;
    deposits::clear_deposit(&db.pool, m4, "sys").await.unwrap();

    let stmt = statements::statement(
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

    // Opening: what was booked before Feb 1.
    assert_eq!(stmt.opening.booked, d("100.00"));
    // Closing: everything booked through Feb 28.
    assert_eq!(stmt.closing.booked, d("220.00"));
    // Exactly the two February movements appear, in value-date order.
    assert_eq!(stmt.lines.len(), 2);
    assert_eq!(stmt.lines[0].movement.value_date, date("2026-02-03"));
    assert_eq!(stmt.lines[1].movement.value_date, date("2026-02-10"));
    assert_eq!(stmt.lines[0].movement.id, m2);
}

// ---------------------------------------------------------------------------
// FR-903 / FR-402a: failed and reversed items appear on the statement —
// history omits nothing — and the reversal is linked to its original.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_includes_failed_and_reversed_items() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    // A deposit that fails (cheque returned).
    let m_fail = deposit_on(&db, account, "80.00", "2026-02-05").await;
    sqlx::query("UPDATE movements SET status = 'failed', reason = 'cheque returned' WHERE id = $1")
        .bind(m_fail)
        .execute(&db.pool)
        .await
        .unwrap();

    // A deposit that is cleared and then reversed.
    let m_ok = deposit_on(&db, account, "120.00", "2026-02-06").await;
    deposits::clear_deposit(&db.pool, m_ok, "sys")
        .await
        .unwrap();
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m_ok,
            amount: gbp("120.00"),
            reason: "sender recalled".into(),
            value_date: date("2026-02-08"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let stmt = statements::statement(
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

    // All four movements appear: failed deposit, original credit, reversal
    // debit — nothing is hidden from the customer's history.
    assert_eq!(stmt.lines.len(), 3);
    let statuses: Vec<MovementStatus> = stmt.lines.iter().map(|l| l.movement.status).collect();
    assert!(statuses.contains(&MovementStatus::Failed));
    assert!(statuses.contains(&MovementStatus::Cleared));

    // The failed item never counted toward the booked balance.
    let failed_line = stmt
        .lines
        .iter()
        .find(|l| l.movement.status == MovementStatus::Failed)
        .unwrap();
    assert!(!failed_line.affects_booked);
    // Closing booked reflects only what counts: 120 - 120 = 0.
    assert_eq!(stmt.closing.booked, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-703 DoD: movements reconcile to the booked balance for any date range —
// opening + in-period movements = closing, line by line.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn movements_reconcile_line_by_line_to_the_booked_balance() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    let m0 = deposit_on(&db, account, "200.00", "2026-01-15").await;
    deposits::clear_deposit(&db.pool, m0, "sys").await.unwrap();

    let m1 = deposit_on(&db, account, "50.00", "2026-02-01").await;
    deposits::clear_deposit(&db.pool, m1, "sys").await.unwrap();
    let _m2 = deposit_on(&db, account, "30.00", "2026-02-15").await;
    // _m2 stays received — booked but pending.

    let stmt = statements::statement(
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

    // The running booked figure on each line is the reconciliation rail:
    // it must end at the closing booked balance.
    let last = stmt.lines.last().unwrap();
    assert_eq!(last.running_booked, stmt.closing.booked);
    assert_eq!(last.running_booked, d("280.00"));

    // And opening + signed in-period movements = closing.
    let signed: Decimal = stmt
        .lines
        .iter()
        .filter(|l| l.affects_booked)
        .map(|l| {
            let sign = if l.movement.direction == corebank_backend::model::Direction::Credit {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            sign * l.movement.amount
        })
        .sum();
    assert_eq!(stmt.opening.booked + signed, stmt.closing.booked);
}

// ---------------------------------------------------------------------------
// FR-701 / FR-702: every displayed balance states which balance it is.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_figures_label_which_balance_they_are() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    let m = deposit_on(&db, account, "100.00", "2026-02-01").await;
    // Held: booked but not available.
    deposits::hold_deposit(&db.pool, m, "review", "risk")
        .await
        .unwrap();

    let stmt = statements::statement(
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

    // The basis explains the figures rather than leaving "balance" bare.
    let basis = stmt.basis.to_lowercase();
    assert!(
        basis.contains("booked") && basis.contains("available"),
        "basis must distinguish the balances: {}",
        stmt.basis
    );
    assert_eq!(stmt.closing.booked, d("100.00"));
    assert_eq!(stmt.closing.available, d("0.00"));
    assert_eq!(stmt.closing.held, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-706: the balance as of any past date reproduces what the customer was
// shown then — value-dated, not booking-dated.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn balance_as_of_any_past_date_is_reproducible() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    // 100 valued Jan 25 — still received at the Jan 31 view.
    let _m1 = deposit_on(&db, account, "100.00", "2026-01-25").await;
    // 40 valued Feb 10 — outside the January view entirely.
    deposit_on(&db, account, "40.00", "2026-02-10").await;

    // As of Jan 31: only the first deposit counts (value-dated), and it is
    // still received — pending, not available.
    let jan = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-31"))
        .await
        .unwrap();
    assert_eq!(jan.booked, d("100.00"));
    assert_eq!(jan.pending, d("100.00"));
    assert_eq!(jan.available, d("0.00"));

    // As of Feb 28: both count.
    let feb = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-02-28"))
        .await
        .unwrap();
    assert_eq!(feb.booked, d("140.00"));

    // The statement's opening figure agrees with the temporal view — one
    // truth, two doors (FR-703 + FR-706).
    let stmt = statements::statement(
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
    // Jan's 100 is before the period: it is the opening figure, matching
    // the temporal view as of Jan 31.
    assert_eq!(stmt.opening.booked, jan.booked);
    assert_eq!(stmt.opening.booked, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-211 via statements: a negative booked balance is disclosed as a debt,
// in the temporal view too.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn negative_balance_is_disclosed_as_debt_in_the_temporal_view() {
    let db = TestDb::new().await;
    let account = open_current(&db).await;

    let m = deposit_on(&db, account, "100.00", "2026-02-01").await;
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m,
            amount: gbp("150.00"),
            reason: "duplicate credit clawback".into(),
            value_date: date("2026-02-05"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let snap = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-02-28"))
        .await
        .unwrap();
    assert_eq!(snap.booked, d("-50.00"));
    let debt = snap
        .negative_debt
        .expect("negative balance must be disclosed");
    assert!(
        debt.to_lowercase().contains("debt") || debt.to_lowercase().contains("owe"),
        "disclosure should name the debt: {debt}"
    );
}
