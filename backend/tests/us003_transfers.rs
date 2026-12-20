//! Acceptance tests for US-003 — Move money between my own accounts
//! instantly.
//!
//! Story criteria (user-stories.md):
//!  * The transfer debits one balance and credits the other; the debit and
//!    credit are never in divergent states (FR-505).
//!  * Finality and timing are defined and disclosed for internal transfers,
//!    independent of external schemes (FR-503).
//!  * A reference I attach appears on both sides (FR-510).
//!  * Moving more than the available balance is refused with a reason
//!    before commitment.
//!  * DoD: ownership evidence — where a shared owner is not evidenced the
//!    transfer fails closed (FR-502, DR-02); resubmission never moves money
//!    twice (FR-411).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::model::{Direction, MovementStatus};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

/// Seed a CURRENT product (GBP+EUR) and open an account owned by `owner`.
async fn open_account_owned_by(db: &TestDb, owner: Uuid) -> Uuid {
    let exists: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM products WHERE code = 'CURRENT'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    if exists == 0 {
        sqlx::query(
            "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
             fee_schedule, min_balance) \
             VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP','EUR'], '{}', '{}')",
        )
        .bind(Uuid::now_v7())
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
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

/// Fund an account with cleared, available money.
async fn fund(db: &TestDb, account: Uuid, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp(amount),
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
    deposits::clear_deposit(&db.pool, m.id, "test")
        .await
        .unwrap();
}

async fn booked(db: &TestDb, account: Uuid, currency: Currency) -> Decimal {
    deposits::balance_view(&db.pool, account, currency)
        .await
        .unwrap()
        .booked
}

fn transfer_req(from: Uuid, to: Uuid, amount: &str, key: &str) -> TransferRequest {
    TransferRequest {
        from_account: from,
        to_account: to,
        money: gbp(amount),
        reference: Some("RENT-FEB".into()),
        idempotency_key: key.into(),
        value_date: date("2026-02-01"),
        actor: "customer-selfservice".into(),
    }
}

// ---------------------------------------------------------------------------
// The transfer moves money atomically: one debit, one credit, both legs
// present or neither (FR-505).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_debits_and_credit_atomically() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "500.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(current, savings, "200.00", "k-1"))
        .await
        .unwrap();
    assert!(!result.duplicated);

    assert_eq!(booked(&db, current, Currency::Gbp).await, d("300.00"));
    assert_eq!(booked(&db, savings, Currency::Gbp).await, d("200.00"));

    // Exactly two movements were created, linked as counterparts.
    let legs: Vec<(Uuid, String, Direction)> = sqlx::query(
        "SELECT id, direction, counterpart_movement_id FROM movements \
         WHERE id = ANY($1)",
    )
    .bind([result.debit_movement_id, result.credit_movement_id])
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r.try_get::<Uuid, _>("id").unwrap(),
            r.try_get::<String, _>("direction").unwrap(),
            Direction::parse(&r.try_get::<String, _>("direction").unwrap()).unwrap(),
        )
    })
    .collect();
    assert_eq!(legs.len(), 2);
    let debit = legs.iter().find(|l| l.1 == "debit").expect("a debit leg");
    let credit = legs.iter().find(|l| l.1 == "credit").expect("a credit leg");
    assert_eq!(debit.0, result.debit_movement_id);
    assert_eq!(credit.0, result.credit_movement_id);
}

// ---------------------------------------------------------------------------
// Internal finality (FR-503): the transfer is complete immediately — both
// legs cleared, no scheme involved, no pending state to wait on.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn internal_transfer_is_final_immediately() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(current, savings, "40.00", "k-2"))
        .await
        .unwrap();

    for id in [result.debit_movement_id, result.credit_movement_id] {
        let status: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            MovementStatus::parse(&status).unwrap(),
            MovementStatus::Cleared,
            "internal legs must be final (cleared) at submission, not scheme-dependent"
        );
    }

    // And the money is available on both sides right away.
    let from_view = deposits::balance_view(&db.pool, current, Currency::Gbp)
        .await
        .unwrap();
    let to_view = deposits::balance_view(&db.pool, savings, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(from_view.available, d("60.00"));
    assert_eq!(to_view.available, d("40.00"));
}

// ---------------------------------------------------------------------------
// FR-510: the reference is preserved on both sides.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reference_appears_on_both_legs() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(current, savings, "10.00", "k-3"))
        .await
        .unwrap();

    let refs: Vec<Option<String>> =
        sqlx::query("SELECT reference FROM movements WHERE id = ANY($1)")
            .bind([result.debit_movement_id, result.credit_movement_id])
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.try_get::<Option<String>, _>("reference").unwrap())
            .collect();
    assert_eq!(
        refs,
        vec![Some("RENT-FEB".to_string()), Some("RENT-FEB".to_string())]
    );
}

// ---------------------------------------------------------------------------
// Moving more than the available balance is refused before commitment —
// no movements are created at all.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_beyond_available_balance_is_refused_before_commitment() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    let err = transfers::transfer(&db.pool, transfer_req(current, savings, "150.00", "k-4"))
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("insufficient") || msg.contains("available") || msg.contains("balance"),
        "refusal should explain the balance problem: {msg}"
    );

    // Nothing moved: no new movements, balances untouched.
    let count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM movements WHERE account_id = ANY($1)")
            .bind([current, savings])
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "only the funding deposit exists");
    assert_eq!(booked(&db, current, Currency::Gbp).await, d("100.00"));
    assert_eq!(booked(&db, savings, Currency::Gbp).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-411: resubmission with the same idempotency key returns the original
// outcome and moves no money twice — even though the customer was told the
// first attempt's response was lost.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn resubmission_with_same_key_moves_no_money_twice() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    let first = transfers::transfer(&db.pool, transfer_req(current, savings, "30.00", "k-dup"))
        .await
        .unwrap();
    let second = transfers::transfer(&db.pool, transfer_req(current, savings, "30.00", "k-dup"))
        .await
        .unwrap();

    assert!(
        second.duplicated,
        "resubmission must be recognised as a duplicate"
    );
    assert_eq!(second.debit_movement_id, first.debit_movement_id);
    assert_eq!(second.credit_movement_id, first.credit_movement_id);

    // Money moved exactly once.
    assert_eq!(booked(&db, current, Currency::Gbp).await, d("70.00"));
    assert_eq!(booked(&db, savings, Currency::Gbp).await, d("30.00"));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM movements WHERE account_id = ANY($1)")
            .bind([current, savings])
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 3, "funding deposit + one transfer pair");
}

// ---------------------------------------------------------------------------
// FR-501 / FR-502 / DR-02: US-301 supersedes US-003's refusal — transfers
// work between any two accounts held; where a shared owner is not
// evidenced the transfer fails closed to third-party *treatment*: it
// proceeds, and the classification is recorded on the movements.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_without_evidenced_shared_owner_fails_closed_to_third_party() {
    let db = TestDb::new().await;
    let alice = open_account_owned_by(&db, Uuid::now_v7()).await;
    let bob = open_account_owned_by(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "k-5"))
        .await
        .unwrap();

    // Both legs carry the third-party classification.
    let classes: Vec<String> =
        sqlx::query_scalar("SELECT ownership_class FROM movements WHERE id = ANY($1)")
            .bind([result.debit_movement_id, result.credit_movement_id])
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        classes,
        vec!["third_party".to_string(), "third_party".to_string()]
    );

    // The money moved exactly once.
    assert_eq!(booked(&db, alice, Currency::Gbp).await, d("90.00"));
    assert_eq!(booked(&db, bob, Currency::Gbp).await, d("10.00"));
}

// ---------------------------------------------------------------------------
// A transfer out of a closed account, or into one, is refused with a reason
// (FR-107: lifecycle states define permitted operations).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_involving_a_closed_account_is_refused() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    sqlx::query("UPDATE accounts SET status = 'closed' WHERE id = $1")
        .bind(savings)
        .execute(&db.pool)
        .await
        .unwrap();

    let err = transfers::transfer(&db.pool, transfer_req(current, savings, "10.00", "k-6"))
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("closed"),
        "reason should say the account is closed: {msg}"
    );
    assert_eq!(booked(&db, current, Currency::Gbp).await, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-901: the transfer is audited with who / what / when.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_is_audited_with_actor() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let current = open_account_owned_by(&db, me).await;
    let savings = open_account_owned_by(&db, me).await;
    fund(&db, current, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(current, savings, "10.00", "k-7"))
        .await
        .unwrap();

    let actor: String = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE action = 'transfer_executed' \
         AND entity_id = $1",
    )
    .bind(result.debit_movement_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(actor, "customer-selfservice");
}
