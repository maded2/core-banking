//! Acceptance tests for US-002 — Put money into my account and know when
//! it is usable.
//!
//! Story criteria (user-stories.md):
//!  * The deposit records the channel, counterparty and value date (FR-301).
//!  * I can distinguish received / cleared / available / held (FR-302).
//!  * If the deposit is later reversed, I am told what happened and what it
//!    means for my balance, including when the reversal would take me
//!    negative (FR-303, FR-211).
//!  * If a deposit refuses (limit, restriction), I am told the reason in
//!    plain terms (FR-307).
//!  * DoD: movements reconcile exactly to the booked balance (BR-02);
//!    a reversal is visible as its own movement, never an edit (FR-902).

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Seed a CURRENT product eligible for GBP and open a funded-free account.
async fn open_current(db: &TestDb, eligible: &[&str]) -> Uuid {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, $2, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(eligible)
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
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    opened.account.id
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

// ---------------------------------------------------------------------------
// The deposit records channel, counterparty and value date (FR-301), and a
// fresh deposit is *received* — on the balance but not yet spendable.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn deposit_records_channel_counterparty_and_value_date() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("100.00"),
            channel: "branch-cash".into(),
            counterparty: Some("walk-in customer".into()),
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-7".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(m.status, corebank_backend::model::MovementStatus::Received);
    assert_eq!(m.value_date, date("2026-02-01"));
    assert_eq!(m.channel.as_deref(), Some("branch-cash"));
    assert_eq!(m.counterparty.as_deref(), Some("walk-in customer"));

    // FR-302: received is booked but not available yet.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("100.00"));
    assert_eq!(view.available, d("0.00"));
    assert_eq!(view.pending, d("100.00"));
    assert_eq!(view.held, d("0.00"));
}

// ---------------------------------------------------------------------------
// Clearing makes money usable: available catches up with booked (FR-302).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn clearing_makes_the_deposit_available() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("250.50"),
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "system".into(),
        },
    )
    .await
    .unwrap();

    deposits::clear_deposit(&db.pool, m.id, "clearing-system")
        .await
        .unwrap();

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("250.50"));
    assert_eq!(view.available, d("250.50"));
    assert_eq!(view.pending, d("0.00"));

    // The transition is a status change on the same movement — never an
    // edit of the money fields (FR-902).
    let row =
        sqlx::query("SELECT amount, currency, value_date, status FROM movements WHERE id = $1")
            .bind(m.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("250.50"));
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "cleared");
}

// ---------------------------------------------------------------------------
// A hold excludes money from availability, with a reason (FR-304, FR-704);
// releasing it restores availability.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn hold_reduces_availability_and_release_restores_it() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("500.00"),
            channel: "cheque".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-7".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "clearing-system")
        .await
        .unwrap();

    deposits::hold_deposit(&db.pool, m.id, "cheque under review", "risk-1")
        .await
        .unwrap();
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("500.00"));
    assert_eq!(view.available, d("0.00"));
    assert_eq!(view.held, d("500.00"));

    // The hold reason is visible (FR-704).
    let row = sqlx::query("SELECT reason, status FROM movements WHERE id = $1")
        .bind(m.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("reason").unwrap(),
        "cheque under review"
    );
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "held");

    deposits::release_hold(&db.pool, m.id, "risk-1")
        .await
        .unwrap();
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("500.00"));
    assert_eq!(view.held, d("0.00"));
}

// ---------------------------------------------------------------------------
// A provisional credit can be reversed — the reversal is its own movement
// linked to the original (FR-402a, FR-902), never an edit.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reversal_is_a_linked_movement_not_an_edit() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("300.00"),
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "system".into(),
        },
    )
    .await
    .unwrap();

    let rev = deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m.id,
            amount: gbp("300.00"),
            reason: "sender recalled the payment".into(),
            value_date: date("2026-02-03"),
            actor: "ops-3".into(),
        },
    )
    .await
    .unwrap();

    // Two movements exist: the original credit and the reversal debit.
    let count: i64 =
        sqlx::query("SELECT count(*)::bigint AS n FROM movements WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap()
            .try_get("n")
            .unwrap();
    assert_eq!(count, 2);

    // The reversal is linked to the original and carries the reason.
    assert_eq!(rev.counterpart_movement_id, Some(m.id));
    assert_eq!(rev.direction, corebank_backend::model::Direction::Debit);
    assert_eq!(rev.reason.as_deref(), Some("sender recalled the payment"));

    // Balance nets to zero; the original movement is untouched.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("0.00"));
    let orig = sqlx::query("SELECT amount, status FROM movements WHERE id = $1")
        .bind(m.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(orig.try_get::<Decimal, _>("amount").unwrap(), d("300.00"));
}

// ---------------------------------------------------------------------------
// FR-303 / FR-211: a reversal that exceeds what is available takes the
// balance negative — disclosed as a debt, not hidden.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reversal_beyond_available_balance_discloses_a_debt() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("100.00"),
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "system".into(),
        },
    )
    .await
    .unwrap();

    // Reverse more than was credited.
    let rev = deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m.id,
            amount: gbp("150.00"),
            reason: "duplicate credit, full clawback".into(),
            value_date: date("2026-02-02"),
            actor: "ops-3".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rev.amount, d("150.00"));

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("-50.00"));
    // FR-211: a transient negative is disclosed as a debt.
    let debt = view
        .negative_debt
        .expect("negative balance must be disclosed as debt");
    assert!(
        debt.to_lowercase().contains("debt") || debt.to_lowercase().contains("owe"),
        "disclosure should name the debt: {debt}"
    );
}

// ---------------------------------------------------------------------------
// FR-307: a deposit that must refuse carries a plain-language reason.
// A closed account accepts nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn deposit_to_a_closed_account_is_refused_with_a_reason() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    sqlx::query("UPDATE accounts SET status = 'closed' WHERE id = $1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();

    let err = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("50.00"),
            channel: "branch-cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-7".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("closed"),
        "reason should say the account is closed: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-308: source of funds is recorded where required.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn source_of_funds_is_recorded_when_required() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("9000.00"),
            channel: "branch-cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: Some("sale of a vehicle, receipt V-123".into()),
            actor: "teller-7".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        m.source_of_funds.as_deref(),
        Some("sale of a vehicle, receipt V-123")
    );

    // And it survives: the stored row carries it.
    let row = sqlx::query("SELECT source_of_funds FROM movements WHERE id = $1")
        .bind(m.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        row.try_get::<Option<String>, _>("source_of_funds")
            .unwrap()
            .is_some()
    );
}

// ---------------------------------------------------------------------------
// BR-02 DoD: within a currency, movements reconcile exactly to the booked
// balance — across a mixed lifecycle (received, cleared, held, reversed).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn movements_reconcile_to_the_booked_balance() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    // 100 received, not cleared.
    deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("100.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "t".into(),
        },
    )
    .await
    .unwrap();

    // 200 cleared then held.
    let m2 = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("200.00"),
            channel: "cheque".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "t".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m2.id, "sys")
        .await
        .unwrap();
    deposits::hold_deposit(&db.pool, m2.id, "review", "risk")
        .await
        .unwrap();

    // 50 cleared, then fully reversed.
    let m3 = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("50.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "t".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m3.id, "sys")
        .await
        .unwrap();
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m3.id,
            amount: gbp("50.00"),
            reason: "recall".into(),
            value_date: date("2026-02-02"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    // booked = 100 + 200 + 50 - 50 = 300; available = booked - held(200)
    // - pending(100) = 0 — the cleared 50 was reversed, so nothing is
    // spendable.
    assert_eq!(view.booked, d("300.00"));
    assert_eq!(view.available, d("0.00"));
    assert_eq!(view.held, d("200.00"));
    assert_eq!(view.pending, d("100.00"));

    // Reconciliation straight from the table: booked must equal the signed
    // sum of non-failed, non-cancelled movements.
    let summed: Decimal = sqlx::query(
        "SELECT coalesce(sum(case when direction='credit' then amount else -amount end),0) AS s \
         FROM movements WHERE account_id = $1 AND currency = 'GBP' \
         AND status NOT IN ('failed','cancelled')",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap()
    .try_get("s")
    .unwrap();
    assert_eq!(view.booked, summed);
}

// ---------------------------------------------------------------------------
// Deposits are audited: who put money in and when (FR-901).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn deposits_are_audited_with_actor() {
    let db = TestDb::new().await;
    let account = open_current(&db, &["GBP"]).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("10.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-42".into(),
        },
    )
    .await
    .unwrap();

    let actor: String = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE action = 'deposit_recorded' \
         AND entity_id = $1",
    )
    .bind(m.id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(actor, "teller-42");
    let _ = Utc::now(); // keep chrono import meaningful for later stories
}
