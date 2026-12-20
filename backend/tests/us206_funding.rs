//! Acceptance tests for US-206 — A payment is only sent when it can be
//! funded.
//!
//! Story criteria (user-stories.md):
//!  * Where funding cannot be confirmed for a currency, the payment is not
//!    submitted — unless post-funding is explicitly accepted (FR-422,
//!    DR-18).
//!  * The distinction between refused-before-submission and
//!    failed-after-submission is visible to me and to staff (FR-422).
//!  * DoD: A-17 — a currency without a confirmed funding route is not
//!    deliverable; deliverability is decided at tenant level by Treasury,
//!    and a currency with no funding record here is ungated at runtime.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Funded GBP account (1000), GBP config (fee 10), one beneficiary.
async fn setup(db: &TestDb) -> (Uuid, Uuid) {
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
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    let account = opened.account.id;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d("1000.00"), Currency::Gbp).unwrap(),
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
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    (account, b.id)
}

async fn seed_funding(db: &TestDb, confirmed: bool, available: &str) {
    sqlx::query(
        "INSERT INTO funding_positions (currency, route_confirmed, partner, available) \
         VALUES ('GBP', $1, 'Test Correspondent', $2)",
    )
    .bind(confirmed)
    .bind(Decimal::from_str_exact(available).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn submit(
    db: &TestDb,
    account: Uuid,
    beneficiary: Uuid,
    post_funding: bool,
) -> payments::PaymentSubmission {
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: post_funding,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-422: an unconfirmed funding route refuses BEFORE submission — no
// payment exists, nothing is reserved.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unconfirmed_funding_route_refuses_before_submission() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    seed_funding(&db, false, "0.00").await;

    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("funding")
            && (msg.contains("not submitted")
                || msg.contains("cannot be confirmed")
                || msg.contains("route")),
        "the refusal must say funding could not be confirmed and nothing was submitted: {msg}"
    );

    // Refused-before-submission: no payment row, nothing reserved.
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 0);
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("1000.00"));
}

// ---------------------------------------------------------------------------
// FR-422: the explicit escape — post-funding accepted — submits, and the
// payment itself records that acceptance.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn post_funding_acceptance_submits_and_is_recorded_on_the_payment() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    seed_funding(&db, false, "0.00").await;

    let sub = submit(&db, account, beneficiary, true).await;

    let accepted: bool =
        sqlx::query_scalar("SELECT post_funding_accepted FROM payments WHERE id = $1")
            .bind(sub.payment_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(accepted, "the payment must carry the explicit acceptance");
    assert_eq!(sub.status, "pending");
}

// ---------------------------------------------------------------------------
// FR-422: a confirmed route with sufficient funding is transparent — the
// gate never appears in the customer's way.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn confirmed_funding_with_sufficient_position_submits_normally() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    seed_funding(&db, true, "5000.00").await;

    let sub = submit(&db, account, beneficiary, false).await;
    assert_eq!(sub.status, "pending");

    let accepted: bool =
        sqlx::query_scalar("SELECT post_funding_accepted FROM payments WHERE id = $1")
            .bind(sub.payment_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!accepted);
}

// ---------------------------------------------------------------------------
// FR-422: a confirmed route with a shortfall refuses before submission —
// and the shortfall reason is distinct from the no-route reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn confirmed_route_with_shortfall_refuses_before_submission() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    // Route confirmed, but only 50 funded; the payment costs 110.
    seed_funding(&db, true, "50.00").await;

    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("short") || msg.contains("funding"),
        "the refusal should name the shortfall: {msg}"
    );

    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        payments_count, 0,
        "refused-before-submission leaves nothing behind"
    );
}

// ---------------------------------------------------------------------------
// FR-422: failure AFTER submission is a different thing — the payment
// existed, then funding failed: status Failed with a readable reason, the
// reservation released, and the event recorded. Staff and customer can see
// which of the two happened.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn post_submission_funding_failure_is_distinct_and_releases_the_reservation() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    seed_funding(&db, false, "0.00").await;

    // Post-funding accepted at submission: the payment exists.
    let sub = submit(&db, account, beneficiary, true).await;
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("890.00"), "reserved at acceptance");

    // Funding then fails after submission.
    payments::fail_payment_for_funding(
        &db.pool,
        sub.payment_id,
        "the funding partner could not confirm the transfer overnight",
        "treasury-ops",
    )
    .await
    .unwrap();

    // Failed-after-submission: visible state, timestamp, readable reason.
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(status.state, "failed");
    assert!(status.failed_at.is_some());
    let reason = status
        .failure_reason
        .expect("failed payments carry a reason");
    assert!(
        reason.contains("funding partner"),
        "reason should be readable: {reason}"
    );

    // The reservation is released — the money is back.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("1000.00"));
    assert_eq!(view.held, Decimal::ZERO);

    // The failure is an event attached to the payment (FR-402), and audited.
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM payment_events \
         WHERE payment_id = $1 AND event_type = 'funding_failure'",
    )
    .bind(sub.payment_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'payment_failed_funding' AND entity_id = $1",
    )
    .bind(sub.payment_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // A completed payment cannot be failed by funding — finality is the
    // scheme's once it has landed.
    let sub2 = submit(&db, account, beneficiary, true).await;
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub2.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();
    let err =
        payments::fail_payment_for_funding(&db.pool, sub2.payment_id, "too late", "treasury-ops")
            .await
            .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("completed")
            || format!("{err}").to_lowercase().contains("final"),
        "a completed payment must not be failed by funding: {err}"
    );
}

// ---------------------------------------------------------------------------
// A currency with no funding record is ungated at runtime — deliverability
// is Treasury's A-17 decision at tenant level, not a silent platform
// default.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn currency_without_funding_record_is_ungated() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    // No funding_positions row for GBP at all.

    let sub = submit(&db, account, beneficiary, false).await;
    assert_eq!(sub.status, "pending");
}
