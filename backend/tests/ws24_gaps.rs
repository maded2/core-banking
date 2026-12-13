//! Acceptance tests for implementation-plan workstream 2.4 (item 3) —
//! lifecycle & suspense gaps.
//!
//! Verified gaps before the fix (2026-12-13, by reading the code):
//!  * `scan_dormancy` computed `last_activity` as max(value_date) over ALL
//!    movements — fee/interest postings and failed/cancelled movements
//!    held accounts open. The plan restricts activity to customer-
//!    initiated, non-failed movements.
//!  * `resolve_suspense(apply: true)` applied a suspended credit without
//!    re-verifying that the product still offers the currency, and without
//!    ensuring a landing balances row (FR-204, DR-04, FR-312).
//!
//! The dispute-deadline stamping item of WS 2.4 is NOT covered here — it
//! carries a flagged plan-vs-code contradiction awaiting a decision.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{
    self, CreditOutcome, CreditRequest, ResolveSuspenseRequest,
};
use corebank_backend::service::lifecycle;
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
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

async fn set_setting(db: &TestDb, key: &str, value: serde_json::Value) {
    lifecycle::set_dormancy_setting(&db.pool, key, value, "policy-team")
        .await
        .unwrap();
}

/// Insert a movement directly — item 1's terminal-state guard makes
/// UPDATE-based staging impossible, and the scan reads movements only.
async fn insert_movement(db: &TestDb, account: Uuid, channel: Option<&str>, status: &str, on: &str) {
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '10.00', 'credit', $3, $3, $4, $5, 'system')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(date(on))
    .bind(status)
    .bind(channel)
    .execute(&db.pool)
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------
// FR-1005: dormancy activity is customer-initiated and non-failed — system
// channels (fees, interest) and failed/cancelled movements never hold an
// account open.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dormancy_activity_ignores_system_and_failed_movements() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    set_setting(&db, "trigger_inactive_months", serde_json::json!(3)).await;
    set_setting(&db, "notice_period_days", serde_json::json!(30)).await;

    let a = open_acct(&db, "CURRENT").await;
    // None of these count as customer activity: a fee posting, an interest
    // posting, and a cancelled movement — all recent relative to as_of.
    insert_movement(&db, a, Some("fee"), "cleared", "2026-10-01").await;
    insert_movement(&db, a, Some("interest-settlement"), "cleared", "2026-10-10").await;
    insert_movement(&db, a, None, "cancelled", "2026-10-15").await;

    // Control: genuine customer activity counts and holds the account open.
    let b = open_acct(&db, "CURRENT").await;
    insert_movement(&db, b, Some("opening"), "cleared", "2026-10-01").await;

    let scan = lifecycle::scan_dormancy(&db.pool, date("2026-12-01"), "system")
        .await
        .unwrap();
    assert!(
        scan.noticed.contains(&a),
        "system and cancelled activity must not hold an account open — \
         the notice is issued"
    );
    assert!(
        !scan.noticed.contains(&b),
        "customer activity still counts as activity"
    );
}

// ---------------------------------------------------------------------------
// FR-204/FR-312: applying a suspended credit re-verifies eligibility — the
// product may have changed since the credit waited, and money never lands
// where it is not offered. The entry stays held on refusal.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn suspended_credits_reverify_eligibility_before_applying() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    // EUR is not offered — the credit waits in suspense (FR-207b).
    let outcome = credits::credit(
        &db.pool,
        CreditRequest {
            account_id: a,
            money: Money::new(d("200.00"), Currency::Eur).unwrap(),
            channel: "inbound-message".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "message-router".into(),
        },
    )
    .await
    .unwrap();
    let sid = match outcome {
        CreditOutcome::Suspended { suspense_id, .. } => suspense_id,
        other => panic!("expected Suspended, got {other:?}"),
    };

    // The account is open — but the currency is still not offered.
    let res = credits::resolve_suspense(
        &db.pool,
        ResolveSuspenseRequest {
            suspense_id: sid,
            actor: "ops".into(),
            apply: true,
            on_date: date("2026-02-02"),
        },
    )
    .await;
    let err = res.expect_err("an unoffered currency cannot be applied (FR-204)");
    assert!(
        err.to_string().contains("not offered"),
        "the refusal names the rule: {err}"
    );

    // The entry stays held — nothing was applied, nothing landed.
    let status: String =
        sqlx::query_scalar("SELECT status FROM suspense WHERE id = $1")
            .bind(sid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(status, "held");
    let movements: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE account_id = $1",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(movements, 0, "the refused application moved nothing");
}

// ---------------------------------------------------------------------------
// DR-04: the landing balance exists before the credit lands — auto-created
// when the currency is offered but the row is missing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn suspended_credit_landing_balance_is_created_when_missing() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "CURRENT").await;
    sqlx::query("UPDATE accounts SET status = 'frozen' WHERE id = $1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    let outcome = credits::credit(
        &db.pool,
        CreditRequest {
            account_id: a,
            money: gbp_eur("200.00"),
            channel: "inbound-message".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "message-router".into(),
        },
    )
    .await
    .unwrap();
    let sid = match outcome {
        CreditOutcome::Suspended { suspense_id, .. } => suspense_id,
        other => panic!("expected Suspended, got {other:?}"),
    };
    sqlx::query("UPDATE accounts SET status = 'open' WHERE id = $1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    // The landing row is gone — the product still offers EUR.
    sqlx::query("DELETE FROM balances WHERE account_id = $1 AND currency = 'EUR'")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    let resolved = credits::resolve_suspense(
        &db.pool,
        ResolveSuspenseRequest {
            suspense_id: sid,
            actor: "ops".into(),
            apply: true,
            on_date: date("2026-02-02"),
        },
    )
    .await
    .unwrap();
    assert_eq!(resolved.status, "resolved");
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM balances WHERE account_id = $1 AND currency = 'EUR'",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(origin, "auto_created");
}

fn gbp_eur(s: &str) -> Money {
    Money::new(d(s), Currency::Eur).unwrap()
}
