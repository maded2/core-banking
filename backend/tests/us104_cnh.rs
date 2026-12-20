//! Acceptance tests for US-104 — My renminbi balance is unambiguous.
//!
//! Story criteria (user-stories.md):
//!  * The balance is displayed as CNY but is internally offshore renminbi
//!    (CNH) with a market marker (FR-214, DR-11).
//!  * An inbound CNY credit is never ambiguous about which balance it
//!    belongs to (FR-214).
//!  * DoD: statements and totals treat CNY consistently with the
//!    disclosed convention.
//!
//! Dependency note: deliverability of CNY is gated by verification A-16
//! (offshore CNH clearing access). If it fails, CNY is descoped for that
//! tenant — this story's model does not change.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{self, CreditRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::statements::{self, StatementRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn cny(s: &str) -> Money {
    Money::new(d(s), Currency::Cny).unwrap()
}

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

// ---------------------------------------------------------------------------
// FR-214 / DR-11: the CNY balance carries the offshore market marker
// internally, while every customer-facing surface displays CNY.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn cny_balance_is_marked_cnh_internally_and_displayed_as_cny() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP", "CNY"]).await;
    let account = open_current(&db).await;

    // Internal marker: the CNY balance row is marked CNH; GBP is not.
    let markers: Vec<(String, Option<String>)> = sqlx::query(
        "SELECT currency, market_marker FROM balances WHERE account_id = $1 ORDER BY currency",
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r.try_get::<String, _>("currency").unwrap(),
            r.try_get::<Option<String>, _>("market_marker").unwrap(),
        )
    })
    .collect();

    assert!(
        markers.contains(&("CNY".to_string(), Some("CNH".to_string()))),
        "CNY balance must carry the CNH market marker: {markers:?}"
    );
    assert!(
        markers.contains(&("GBP".to_string(), None)),
        "non-renminbi balances carry no market marker: {markers:?}"
    );

    // Customer-facing surfaces display CNY, never CNH (DR-11).
    let details = accounts::receiving_details(&db.pool, account)
        .await
        .unwrap();
    assert!(
        details.statement.contains("CNY"),
        "receiving details must display CNY: {}",
        details.statement
    );
    assert!(
        !details.statement.contains("CNH"),
        "CNH is an internal marker, never customer-facing: {}",
        details.statement
    );
}

// ---------------------------------------------------------------------------
// FR-214: an inbound CNY credit is never ambiguous — it lands in the one
// CNY balance, marked CNH internally, and no other balance is touched.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn inbound_cny_credit_lands_in_the_one_cny_balance() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP", "CNY"]).await;
    let account = open_current(&db).await;

    let outcome = credits::credit(
        &db.pool,
        CreditRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: cny("500.00"),
            channel: "scheme-credit".into(),
            counterparty: Some("corporate payer".into()),
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            reference: Some("TRADE-77".into()),
            actor: "system".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, credits::CreditOutcome::Applied { .. }));

    // Exactly one CNY balance exists — there is nothing to be ambiguous
    // between (FR-214).
    let cny_balances: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM balances WHERE account_id = $1 AND currency = 'CNY'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(cny_balances, 1);

    let view = deposits::balance_view(&db.pool, account, Currency::Cny)
        .await
        .unwrap();
    assert_eq!(view.booked, d("500.00"));
    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(gbp.booked, Decimal::ZERO, "no other balance is touched");

    // The movement is attributed to exactly one currency, displayed CNY.
    assert_eq!(view.currency, Currency::Cny);
    assert_eq!(view.currency.to_string(), "CNY");
}

// ---------------------------------------------------------------------------
// DoD: the statement treats CNY consistently with the disclosed convention
// — displayed as CNY, movements attributed to that one balance.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_displays_cny_consistently() {
    let db = TestDb::new().await;
    seed_product(&db, &["GBP", "CNY"]).await;
    let account = open_current(&db).await;

    deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: cny("250.00"),
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();

    let stmt = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Cny,
            from: date("2026-02-01"),
            to: date("2026-02-28"),
        },
    )
    .await
    .unwrap();

    assert_eq!(stmt.currency.to_string(), "CNY");
    assert_eq!(stmt.closing.booked, d("250.00"));
    assert_eq!(stmt.lines.len(), 1);
    // Every line is attributed to the CNY balance — one currency, no
    // ambiguity (FR-202, FR-214).
    for line in &stmt.lines {
        assert_eq!(line.movement.currency, Currency::Cny);
    }
}
