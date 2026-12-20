//! Acceptance tests for US-202 — Track my payment through exactly three
//! states.
//!
//! Story criteria (user-stories.md):
//!  * Exactly three customer states, one vocabulary across all schemes and
//!    currencies; scheme-native codes are never shown (FR-402, FR-417,
//!    DR-19).
//!  * Each state carries a time: Pending has an expected-by, Failed a
//!    timestamp, Completed is final (FR-402b).
//!  * Every customer state maps to a declared scheme status; an unmapped
//!    code raises an alarm and never defaults to Pending (FR-416).
//!  * Status enquiry is available (FR-414).
//!  * DoD: finality is understood as the scheme's, not the status's
//!    (FR-402b).

mod common;

use chrono::{Duration, NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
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

/// Funded GBP account + beneficiary + declared scheme mapping for the
/// 'fps' scheme: ACSP → pending, ACSC → completed, RJCT → failed.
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

    // The declared mapping (FR-416): one vocabulary, declared per scheme.
    for (code, state) in [
        ("ACSP", "pending"),
        ("ACSC", "completed"),
        ("RJCT", "failed"),
    ] {
        sqlx::query(
            "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
             VALUES ('fps', $1, $2)",
        )
        .bind(code)
        .bind(state)
        .execute(&db.pool)
        .await
        .unwrap();
    }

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

async fn submit(db: &TestDb, account: Uuid, beneficiary: Uuid) -> Uuid {
    let sub = payments::submit_payment(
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
    .unwrap();
    sub.payment_id
}

// ---------------------------------------------------------------------------
// FR-402b: Pending carries an expected-by — the customer knows how long
// they are expected to wait.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn pending_payment_carries_an_expected_by_time() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let payment = submit(&db, account, beneficiary).await;

    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "pending");
    assert!(
        view.expected_by.is_some(),
        "a pending payment must carry an expected-by time"
    );
    assert!(view.completed_at.is_none());
    assert!(view.failed_at.is_none());
}

// ---------------------------------------------------------------------------
// FR-402 / FR-417: the declared mapping translates scheme codes into the
// one customer vocabulary — Completed and Failed, each with its time.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn declared_mapping_moves_payments_through_the_three_states() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;

    // Payment 1: completes.
    let p1 = submit(&db, account, beneficiary).await;
    let now = Utc::now();

    let view = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: p1,
            scheme: "fps".into(),
            scheme_code: "ACSP".into(),
            occurred_at: now,
            reason: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(view.state, "pending", "ACSP maps to pending");

    let view = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: p1,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: now + Duration::hours(2),
            reason: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(view.state, "completed");
    assert!(view.completed_at.is_some(), "Completed carries its time");

    // Payment 2: fails — with a readable reason.
    let p2 = submit(&db, account, beneficiary).await;
    let view = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: p2,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: now + Duration::hours(1),
            reason: Some("beneficiary account closed".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(view.state, "failed");
    assert!(view.failed_at.is_some(), "Failed carries a timestamp");
    assert_eq!(
        view.failure_reason.as_deref(),
        Some("beneficiary account closed")
    );
}

// ---------------------------------------------------------------------------
// FR-416: an unmapped scheme code raises an alarm and never defaults to
// Pending — the customer is never shown a state nobody declared.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unmapped_scheme_code_raises_an_alarm_and_never_defaults() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let payment = submit(&db, account, beneficiary).await;

    let err = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "ZZZZ".into(), // not in the declared mapping
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    // FR-417 / R6: the refusal is plain language and must NOT echo the
    // scheme-native code — the alarm row carries the code for operations.
    assert!(
        msg.contains("unmapped") || msg.contains("not declared"),
        "the refusal should describe the unmapped status in plain language: {msg}"
    );
    assert!(
        !msg.contains("zzzz"),
        "FR-417: the refusal must not leak the scheme-native code: {msg}"
    );

    // An alarm was raised — operations can see it.
    let alarms: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'unmapped_scheme_code_alarm' AND entity_id = $1",
    )
    .bind(payment.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(alarms, 1, "an unmapped code must raise an alarm");

    // The payment is untouched — still pending, still with its expected-by.
    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "pending");
    assert!(view.expected_by.is_some());
}

// ---------------------------------------------------------------------------
// FR-402b DoD: Completed is final — the scheme's finality, not the
// status's. A late scheme code cannot reopen a completed payment.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn completed_payment_is_final() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let payment = submit(&db, account, beneficiary).await;
    let now = Utc::now();

    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: now,
            reason: None,
        },
    )
    .await
    .unwrap();

    // A failed code arriving after completion must not reopen it — a
    // S8: replay-tolerant — a completed payment is final, but re-delivering
    // the same status returns the current state (idempotent 200) instead of
    // an error. The state must not have changed.
    let view = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: now + Duration::hours(1),
            reason: Some("too late".into()),
        },
    )
    .await
    .expect("replay of a final state returns the current view, not an error");
    assert_eq!(view.state, "completed", "the state must not have changed");
}

// ---------------------------------------------------------------------------
// FR-402: Failed always carries a mandatory readable reason — even when
// the scheme gives none, the customer is not left without an explanation.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn failed_payment_always_carries_a_readable_reason() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let payment = submit(&db, account, beneficiary).await;

    let view = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: Utc::now(),
            reason: None, // the scheme gave nothing
        },
    )
    .await
    .unwrap();

    assert_eq!(view.state, "failed");
    let reason = view
        .failure_reason
        .expect("Failed must carry a readable reason");
    assert!(
        reason.len() > 5,
        "the reason must be a real sentence: {reason}"
    );
    // And it is plain language, not the scheme code (FR-417).
    assert!(
        !reason.contains("RJCT"),
        "scheme-native codes never surface: {reason}"
    );
}

// ---------------------------------------------------------------------------
// FR-414: status enquiry is available at any time, for any payment.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn status_enquiry_is_available() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let payment = submit(&db, account, beneficiary).await;

    // Enquiry before any scheme activity.
    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "pending");

    // Enquiry after completion.
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();
    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "completed");

    // Unknown payment: a clear NotFound, never a silent default.
    let err = payments::payment_status(&db.pool, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(matches!(err, corebank_backend::error::Error::NotFound(_)));

    // The stored row carries the same facts (the row is the record, the
    // view is the vocabulary).
    let row = sqlx::query(
        "SELECT status, expected_by IS NOT NULL AS has_expected_by \
         FROM payments WHERE id = $1",
    )
    .bind(payment)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "completed");
    assert!(row.try_get::<bool, _>("has_expected_by").unwrap());
}
