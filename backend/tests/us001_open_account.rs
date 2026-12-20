//! Acceptance tests for US-001 — Open my first account and get an identifier.
//!
//! Story criteria (user-stories.md):
//!  * I am shown only the account types and currencies my bank offers me
//!    (eligibility per product, closed by default — FR-204, FR-1003).
//!  * I see, before I commit, the fees and minimum-balance conditions (J-1).
//!  * On completion I receive an identifier and see the account with a zero
//!    (or opening-funded) balance in each currency I am eligible to hold.
//!  * The account has exactly one type determining interest behaviour and
//!    fee schedule (FR-102).
//!  * My ownership is recorded: I am the legal owner (FR-103).

mod common;

use chrono::Utc;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};

/// Seed a product directly (product configuration itself is Epic 9/US-901;
/// US-001 only consumes it).
async fn seed_product(
    db: &TestDb,
    code: &str,
    pays_interest: bool,
    eligible: &[&str],
    fee_schedule: serde_json::Value,
    min_balance: serde_json::Value,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(code)
    .bind(code)
    .bind(pays_interest)
    .bind(eligible)
    .bind(&fee_schedule)
    .bind(&min_balance)
    .execute(&db.pool)
    .await
    .unwrap();
    id
}

async fn balance_count(db: &TestDb, account: Uuid) -> i64 {
    sqlx::query("SELECT count(*)::bigint AS n FROM balances WHERE account_id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
        .try_get("n")
        .unwrap()
}

async fn booked(db: &TestDb, account: Uuid, currency: Currency) -> Decimal {
    sqlx::query(
        "SELECT coalesce(sum(case when direction = 'credit' then amount else -amount end), 0) \
         AS booked FROM movements WHERE account_id = $1 AND currency = $2 \
         AND status NOT IN ('failed', 'cancelled', 'reversed')",
    )
    .bind(account)
    .bind(currency.code())
    .fetch_one(&db.pool)
    .await
    .unwrap()
    .try_get("booked")
    .unwrap()
}

// ---------------------------------------------------------------------------
// Given a current product offering GBP and EUR, When I open an account,
// Then I get an identifier and a zero balance in each eligible currency.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn opening_grants_identifier_and_zero_balances_per_eligible_currency() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "CURRENT",
        false,
        &["GBP", "EUR"],
        serde_json::json!({"monthly_fee": "5.00 GBP"}),
        serde_json::json!({}),
    )
    .await;
    let me = Uuid::now_v7();

    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: me,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: Utc::now().date_naive(),
            actor: "customer-selfservice".into(),
        },
    )
    .await
    .unwrap();

    // I receive an account identifier I can give to others.
    assert!(!opened.identifier.is_empty());

    // A zero balance exists in each currency I am eligible to hold.
    assert_eq!(balance_count(&db, opened.account.id).await, 2);
    assert_eq!(
        booked(&db, opened.account.id, Currency::Gbp).await,
        Decimal::ZERO
    );
    assert_eq!(
        booked(&db, opened.account.id, Currency::Eur).await,
        Decimal::ZERO
    );

    // The account is open and tied to exactly one product (FR-102).
    assert_eq!(opened.account.status.as_str(), "open");
    let product_codes: Vec<String> = sqlx::query_scalar(
        "SELECT p.code FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(opened.account.id)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(product_codes, vec!["CURRENT".to_string()]);
}

// ---------------------------------------------------------------------------
// Opening with funds: the initial funding is recorded and the balance shows it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn opening_with_initial_funding_records_the_money() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "CURRENT",
        false,
        &["GBP"],
        serde_json::json!({}),
        serde_json::json!({}),
    )
    .await;

    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: Some(
                Money::new(Decimal::from_str_exact("250.00").unwrap(), Currency::Gbp).unwrap(),
            ),
            opened_on: Utc::now().date_naive(),
            actor: "branch-agent".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(
        booked(&db, opened.account.id, Currency::Gbp).await,
        Decimal::from_str_exact("250.00").unwrap()
    );
}

// ---------------------------------------------------------------------------
// Eligibility is closed by default (FR-204): a product offering no currencies
// cannot be opened into, and an ineligible currency is refused with a reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn eligibility_is_closed_by_default() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "EMPTY",
        false,
        &[], // closed by default
        serde_json::json!({}),
        serde_json::json!({}),
    )
    .await;

    let err = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "EMPTY".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: Utc::now().date_naive(),
            actor: "customer-selfservice".into(),
        },
    )
    .await
    .unwrap_err();
    // A refusal carries a reason a person can act on (FR-806).
    let msg = format!("{err}");
    assert!(
        msg.to_lowercase().contains("currenc"),
        "reason should mention currency: {msg}"
    );
}

#[tokio::test]
async fn funding_in_an_ineligible_currency_is_refused_with_a_reason() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "CURRENT",
        false,
        &["GBP"], // USD not eligible
        serde_json::json!({}),
        serde_json::json!({}),
    )
    .await;

    let err = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: Some(
                Money::new(Decimal::from_str_exact("100.00").unwrap(), Currency::Usd).unwrap(),
            ),
            opened_on: Utc::now().date_naive(),
            actor: "customer-selfservice".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("usd") || msg.contains("not eligible") || msg.contains("eligib"),
        "reason should name the problem currency: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Terms in force at opening are captured and reproducible (FR-109, J-1):
// fees and minimum-balance conditions are part of what I saw before committing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn terms_snapshot_records_fees_and_minimum_balance_at_opening() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "SAVINGS",
        true,
        &["GBP"],
        serde_json::json!({"monthly_fee": "2.00 GBP"}),
        serde_json::json!({"min_balance_gbp": "1000.00"}),
    )
    .await;

    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: Utc::now().date_naive(),
            actor: "customer-selfservice".into(),
        },
    )
    .await
    .unwrap();

    let snapshot = &opened.account.terms_snapshot;
    assert_eq!(snapshot["fee_schedule"]["monthly_fee"], "2.00 GBP");
    assert_eq!(snapshot["min_balance"]["min_balance_gbp"], "1000.00");
    // The account type determines interest behaviour (FR-102) — recorded.
    assert_eq!(snapshot["pays_interest"], true);
}

// ---------------------------------------------------------------------------
// Ownership is recorded: I am the legal owner (FR-103), beneficial owners
// separately where they differ.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn legal_and_beneficial_ownership_are_recorded_separately() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "CURRENT",
        false,
        &["GBP"],
        serde_json::json!({}),
        serde_json::json!({}),
    )
    .await;
    let me = Uuid::now_v7();
    let beneficiary = Uuid::now_v7();

    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: me,
            beneficial_owners: vec![beneficiary],
            initial_funding: None,
            opened_on: Utc::now().date_naive(),
            actor: "branch-agent".into(),
        },
    )
    .await
    .unwrap();

    let owners: Vec<(Uuid, String)> = sqlx::query(
        "SELECT party_id, role FROM account_owners WHERE account_id = $1 ORDER BY role",
    )
    .bind(opened.account.id)
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r.try_get::<Uuid, _>("party_id").unwrap(),
            r.try_get::<String, _>("role").unwrap(),
        )
    })
    .collect();

    assert!(owners.contains(&(me, "legal_owner".to_string())));
    assert!(owners.contains(&(beneficiary, "beneficial_owner".to_string())));
}

// ---------------------------------------------------------------------------
// Opening is a state change affecting entitlement: it is permanently recorded
// with who / what / when (FR-901 — the audit trail itself is US-005, but the
// opening event must exist from day one).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn opening_is_recorded_in_the_audit_trail() {
    let db = TestDb::new().await;
    seed_product(
        &db,
        "CURRENT",
        false,
        &["GBP"],
        serde_json::json!({}),
        serde_json::json!({}),
    )
    .await;

    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: Utc::now().date_naive(),
            actor: "branch-agent-42".into(),
        },
    )
    .await
    .unwrap();

    let entry = sqlx::query(
        "SELECT actor, action, entity_id FROM audit_log \
         WHERE entity_type = 'account' AND entity_id = $1",
    )
    .bind(opened.account.id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        entry.try_get::<String, _>("actor").unwrap(),
        "branch-agent-42"
    );
    assert_eq!(
        entry.try_get::<String, _>("action").unwrap(),
        "account_opened"
    );
}
