//! Acceptance tests for US-102 — A credit in a currency I don't hold
//! creates the balance, and tells me.
//!
//! Story criteria (user-stories.md):
//!  * If the currency is eligible for my product, the balance is created
//!    and the credit applies (FR-207b, DR-04).
//!  * The creation is a recorded, notified event and visible on the
//!    statement (FR-201c).
//!  * If the currency is *not* eligible, or my account is
//!    frozen/restricted/dormant/closing, the money goes to suspense with
//!    a defined resolution path (FR-312).
//!  * Silent conversion is prohibited (FR-207b).
//!  * Fee treatment of the new balance is disclosed at creation (FR-215).
//!  * DoD: a zero balance left by a reversal is resolved by a stated rule
//!    that keeps statement continuity (FR-216).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{self, CreditOutcome, CreditRequest};
use corebank_backend::service::deposits;
use corebank_backend::service::statements::{self, StatementRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn money(ccy: Currency, s: &str) -> Money {
    Money::new(d(s), ccy).unwrap()
}

/// Seed a CURRENT product with the given eligible currencies.
async fn seed_product(db: &TestDb, eligible: &[&str]) {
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
}

async fn open_current(db: &TestDb) -> Uuid {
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

/// Simulate the product becoming eligible for more currencies after the
/// account was opened (effective-dated product change, FR-204/FR-1002).
async fn widen_eligibility(db: &TestDb, currency: &str) {
    sqlx::query(
        "UPDATE products SET eligible_currencies = eligible_currencies || $1 \
         WHERE code = 'CURRENT'",
    )
    .bind([currency])
    .execute(&db.pool)
    .await
    .unwrap();
}

fn credit_req(account: Uuid, m: Money) -> CreditRequest {
    CreditRequest {
        idempotency_key: Uuid::now_v7().to_string(),
        account_id: account,
        money: m,
        channel: "scheme-credit".into(),
        counterparty: Some("external payer".into()),
        value_date: date("2026-02-01"),
        booking_date: date("2026-02-01"),
        reference: Some("INV-2026-001".into()),
        actor: "system".into(),
    }
}

// ---------------------------------------------------------------------------
// FR-207b / DR-04: an eligible credit in a currency the account does not
// hold creates the balance and applies the credit.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn eligible_credit_creates_the_balance_and_applies() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP"]).await;
    let account = open_current(&db).await;

    // The product widens to include EUR after opening.
    widen_eligibility(&db, "EUR").await;

    let outcome = credits::credit(&db.pool, credit_req(account, money(Currency::Eur, "50.00")))
        .await
        .unwrap();

    match outcome {
        CreditOutcome::Applied {
            balance_created,
            fee_treatment,
            ..
        } => {
            assert!(
                balance_created,
                "the EUR balance did not exist: it must be created"
            );
            assert!(
                fee_treatment.to_lowercase().contains("fee"),
                "fee treatment must be disclosed at creation: {fee_treatment}"
            );
        }
        other => panic!("expected Applied, got {other:?}"),
    }

    // The balance exists, marked auto-created, and the money is booked.
    let row = sqlx::query("SELECT origin FROM balances WHERE account_id = $1 AND currency = 'EUR'")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.try_get::<String, _>("origin").unwrap(), "auto_created");

    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(eur.booked, d("50.00"));

    // FR-201c: the creation is a recorded, notified event.
    let notified: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'balance_auto_created' AND entity_id = $1",
    )
    .bind(account.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(notified, 1, "balance creation must be a recorded event");
}

// ---------------------------------------------------------------------------
// FR-207b: a credit in a currency the product does not offer goes to
// suspense — and silent conversion is prohibited: no other balance moves.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn ineligible_credit_goes_to_suspense_without_conversion() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP", "EUR"]).await;
    let account = open_current(&db).await;

    let outcome = credits::credit(
        &db.pool,
        credit_req(account, money(Currency::Usd, "100.00")),
    )
    .await
    .unwrap();

    match outcome {
        CreditOutcome::Suspended { reason, .. } => {
            let lower = reason.to_lowercase();
            assert!(
                lower.contains("usd")
                    || lower.contains("not offered")
                    || lower.contains("eligible"),
                "suspense reason should name the problem: {reason}"
            );
        }
        other => panic!("expected Suspended, got {other:?}"),
    }

    // The money waits in suspense in its own currency — it is never
    // converted into GBP or EUR (FR-207b: silent conversion prohibited).
    let susp: (String, Decimal) =
        sqlx::query_as("SELECT currency, amount FROM suspense WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(susp.0, "USD");
    assert_eq!(susp.1, d("100.00"));

    // No existing balance moved.
    for ccy in [Currency::Gbp, Currency::Eur] {
        let view = deposits::balance_view(&db.pool, account, ccy)
            .await
            .unwrap();
        assert_eq!(view.booked, Decimal::ZERO, "{ccy} must be untouched");
    }
}

// ---------------------------------------------------------------------------
// FR-312: an eligible credit on a frozen account goes to suspense with a
// defined path — the money is not lost, and not forced in.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn eligible_credit_to_a_frozen_account_goes_to_suspense() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP"]).await;
    let account = open_current(&db).await;

    sqlx::query("UPDATE accounts SET status = 'frozen' WHERE id = $1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();

    let outcome = credits::credit(&db.pool, credit_req(account, money(Currency::Gbp, "75.00")))
        .await
        .unwrap();

    match outcome {
        CreditOutcome::Suspended { reason, .. } => {
            assert!(
                reason.to_lowercase().contains("frozen"),
                "suspense reason should say why: {reason}"
            );
        }
        other => panic!("expected Suspended, got {other:?}"),
    }

    let susp: Decimal = sqlx::query_scalar("SELECT amount FROM suspense WHERE account_id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(susp, d("75.00"));

    // The frozen account's booked balance did not move.
    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(gbp.booked, Decimal::ZERO);
}

// ---------------------------------------------------------------------------
// FR-201c: the auto-creation is visible on the statement — the movement
// caused by the credit appears in the period history.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn auto_created_credit_is_visible_on_the_statement() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP"]).await;
    let account = open_current(&db).await;
    widen_eligibility(&db, "EUR").await;

    credits::credit(&db.pool, credit_req(account, money(Currency::Eur, "60.00")))
        .await
        .unwrap();

    let stmt = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Eur,
            from: date("2026-02-01"),
            to: date("2026-02-28"),
        },
    )
    .await
    .unwrap();
    assert_eq!(stmt.lines.len(), 1);
    assert_eq!(stmt.lines[0].movement.amount, d("60.00"));
    assert_eq!(stmt.closing.booked, d("60.00"));
}

// ---------------------------------------------------------------------------
// FR-216 DoD: a zero balance left by a reversal is resolved by a stated
// rule — the balance is kept (not deleted), so statement continuity holds.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reversal_leaving_zero_keeps_the_balance_for_statement_continuity() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP"]).await;
    let account = open_current(&db).await;
    widen_eligibility(&db, "EUR").await;

    credits::credit(
        &db.pool,
        credit_req(account, money(Currency::Eur, "100.00")),
    )
    .await
    .unwrap();

    // Reverse the full auto-created credit.
    let m = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM movements WHERE account_id = $1 AND currency = 'EUR'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    deposits::reverse_deposit(
        &db.pool,
        deposits::ReverseRequest {
            movement_id: m,
            amount: money(Currency::Eur, "100.00"),
            reason: "sender recalled".into(),
            value_date: date("2026-02-05"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    // Stated rule (FR-216): the balance survives at zero — it is not
    // deleted, so history and statements stay continuous.
    let row = sqlx::query("SELECT origin FROM balances WHERE account_id = $1 AND currency = 'EUR'")
        .bind(account)
        .fetch_one(&db.pool)
        .await;
    assert!(row.is_ok(), "the auto-created balance must not be deleted");

    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(eur.booked, Decimal::ZERO);
}
