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

use chrono::{NaiveDate, NaiveDateTime};
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{
    self, CreditOutcome, CreditRequest, ResolveSuspenseRequest,
};
use corebank_backend::service::disputes::{
    self, Outcome, RaiseDisputeRequest, ResolveDisputeRequest,
};
use corebank_backend::service::fraud;
use corebank_backend::service::lifecycle;
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};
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
async fn insert_movement(
    db: &TestDb,
    account: Uuid,
    channel: Option<&str>,
    status: &str,
    on: &str,
) {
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
    let status: String = sqlx::query_scalar("SELECT status FROM suspense WHERE id = $1")
        .bind(sid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "held");
    let movements: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM movements WHERE account_id = $1")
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

fn today() -> NaiveDate {
    chrono::Utc::now().date_naive()
}

// ---------------------------------------------------------------------------
// FR-911 (decision: follow the plan): resolving records the truth — a
// deadline already past its due date at resolution stamps 'breached', an
// on-time one stamps 'met'. The history is never rewritten into on-time.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn resolving_a_dispute_records_late_deadlines_as_breached() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    disputes::set_dispute_clock(&db.pool, "investigation_days", 5, "policy-team")
        .await
        .unwrap();
    disputes::set_dispute_clock(&db.pool, "reimbursement_days", 30, "policy-team")
        .await
        .unwrap();
    let a = open_acct(&db, "CURRENT").await;

    // Raised ten days ago: the investigation deadline (due +5) fell five
    // days ago; the reimbursement deadline (due +30) is still ahead.
    let on = today() - chrono::Duration::days(10);
    let movement = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '100.00', 'debit', $3, $3, 'cleared', 'transfer', 'test')",
    )
    .bind(movement)
    .bind(a)
    .bind(on)
    .execute(&db.pool)
    .await
    .unwrap();
    let dispute = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: movement,
            raised_by: "customer".into(),
            reason: "duplicate payment".into(),
            on_date: on,
        },
    )
    .await
    .unwrap();

    disputes::resolve_dispute(
        &db.pool,
        ResolveDisputeRequest {
            dispute_id: dispute,
            outcome: Outcome::Upheld,
            actor: "dispute-ops".into(),
            reason: "claim verified".into(),
        },
    )
    .await
    .unwrap();

    let inv: String = sqlx::query_scalar(
        "SELECT status FROM dispute_deadlines \
         WHERE dispute_id = $1 AND kind = 'investigation_days'",
    )
    .bind(dispute)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        inv, "breached",
        "a deadline already past its due date records its breach at resolution"
    );
    let reb: String = sqlx::query_scalar(
        "SELECT status FROM dispute_deadlines \
         WHERE dispute_id = $1 AND kind = 'reimbursement_days'",
    )
    .bind(dispute)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(reb, "met", "an on-time deadline settles as met");
}

// ---------------------------------------------------------------------------
// FR-805 (WS 2.4): a scheme 'completed' deferred by a fraud hold does not
// wait forever — releasing the hold finalises the completion the scheme
// already reported: the payment completes at the scheme's own timestamp
// and its reservation is captured (TR-22).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn releasing_a_hold_finalises_the_completion_it_deferred() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "CURRENT").await;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '200.00', 'credit', '2026-01-05', '2026-01-05', \
         'cleared', 'opening', 'system')",
    )
    .bind(Uuid::now_v7())
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: b.id,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // A fraud hold stands on the payment.
    let hold = fraud::insert_hold(
        &db.pool,
        &fraud::NewHold {
            payment_id: Some(sub.payment_id),
            movement_id: None,
            account_id: a,
            kind: "first_time_beneficiary",
            reason: "first payment to this beneficiary",
            amount: d("100.00"),
            currency: "GBP",
            authorising_party: "fraud-ops",
            expiry_hours: 24,
        },
    )
    .await
    .unwrap();

    // The scheme reports completion while the hold is active: deferred —
    // the payment waits.
    let reported = NaiveDateTime::parse_from_str("2026-01-10 12:00:00", "%Y-%m-%d %H:%M:%S")
        .unwrap()
        .and_utc();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: reported,
            reason: None,
        },
    )
    .await
    .unwrap();
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(status.state, "pending", "the hold defers the completion");

    // Releasing the hold finalises what the scheme already reported.
    fraud::release_hold(&db.pool, hold, "fraud-ops")
        .await
        .unwrap();
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(
        status.state, "completed",
        "the deferred completion finalises on release"
    );
    assert_eq!(
        status.completed_at,
        Some(reported),
        "the payment completes at the scheme's own timestamp"
    );

    // TR-22 capture: the reservation became the real debit.
    let reservation: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(sub.reservation_movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        reservation, "cleared",
        "the reservation is captured at finalisation"
    );
}
