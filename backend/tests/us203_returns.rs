//! Acceptance tests for US-203 — When a payment comes back, I get the
//! money and an explanation.
//!
//! Story criteria (user-stories.md):
//!  * A returned payment appears as a new credit linked to the original,
//!    with the reason in plain terms (FR-402a, DR-19).
//!  * Returns, recalls and scheme rejections are events attached to the
//!    payment, never statuses (FR-402).
//!  * Return fees, if any, are charged per the disclosed policy
//!    (FR-407; negotiable: who bears them is Q-14 — this skeleton refunds
//!    amount + fee, since a payment that never landed costs the customer
//!    nothing).
//!  * My remittance reference is preserved end-to-end, including on
//!    returns (FR-412).
//!  * DoD: I can request a recall where the scheme permits (FR-415).
//!
//! Negotiable: who bears reversal loss is Q-11.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecallRequest, RecordReturnRequest, RecordSchemeStatusRequest,
    SubmitPaymentRequest,
};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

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

/// Submit + complete a payment; returns (payment_id, reservation_id).
async fn submitted_and_completed(
    db: &TestDb,
    account: Uuid,
    beneficiary: Uuid,
    reference: &str,
) -> (Uuid, Uuid) {
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: Some(reference.into()),
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();

    (sub.payment_id, sub.reservation_movement_id)
}

// ---------------------------------------------------------------------------
// FR-402a / DR-19: a returned payment is a NEW credit linked to the
// original — the payment's status is never silently changed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn return_posts_a_new_linked_credit_and_never_changes_the_status() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let (payment, _reservation) =
        submitted_and_completed(&db, account, beneficiary, "INV-77").await;

    let result = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "beneficiary bank could not apply the payment".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap();

    // The payment is still Completed — the return is an event, not a
    // status (FR-402, DR-19).
    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "completed");

    // The return is attached to the payment as an event.
    let events: Vec<(String, serde_json::Value)> = sqlx::query(
        "SELECT event_type, detail FROM payment_events WHERE payment_id = $1 ORDER BY occurred_at",
    )
    .bind(payment)
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r.try_get::<String, _>("event_type").unwrap(),
            r.try_get::<serde_json::Value, _>("detail").unwrap(),
        )
    })
    .collect();
    assert!(
        events.iter().any(|(t, detail)| t == "return"
            && detail["credit_movement_id"].as_str()
                == Some(&result.credit_movement_id.to_string())),
        "the return event must link the new credit: {events:?}"
    );

    // The new credit carries the plain-language reason.
    let row = sqlx::query("SELECT reason, direction, status FROM movements WHERE id = $1")
        .bind(result.credit_movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("reason").unwrap(),
        "beneficiary bank could not apply the payment"
    );
    assert_eq!(row.try_get::<String, _>("direction").unwrap(), "credit");
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "cleared");
}

// ---------------------------------------------------------------------------
// FR-412: the remittance reference is preserved end-to-end, including on
// returns — the credit is recognisable as the return of INV-77.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reference_is_preserved_end_to_end_on_returns() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let (payment, _) = submitted_and_completed(&db, account, beneficiary, "INV-77").await;

    let result = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "recall by sender".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap();

    let reference: Option<String> =
        sqlx::query_scalar("SELECT reference FROM movements WHERE id = $1")
            .bind(result.credit_movement_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        reference.as_deref(),
        Some("INV-77"),
        "the original reference must survive onto the return credit"
    );
}

// ---------------------------------------------------------------------------
// The money actually comes back: completion captured the reservation, and
// the return credits the full cost (amount + fee — Q-14 negotiable, Q-11
// reversal loss not borne by the customer for a payment that never
// landed).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn return_refunds_the_full_cost_and_balances_reconcile() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;

    // At submission: 100 + 10 fee held.
    let (payment, reservation) = {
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
        (sub.payment_id, sub.reservation_movement_id)
    };

    let held = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(held.available, d("890.00"));

    // Completion captures the reservation: the hold becomes a real debit.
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

    let captured: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(reservation)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        captured, "cleared",
        "completion must capture the reservation"
    );
    let after_complete = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(after_complete.booked, d("890.00"));
    assert_eq!(after_complete.held, Decimal::ZERO);

    // The return credits the full cost back.
    let result = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "beneficiary bank rejected the payment".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(result.amount_returned, d("110.00"));

    let after_return = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(after_return.booked, d("1000.00"));
    assert_eq!(after_return.available, d("1000.00"));
}

// ---------------------------------------------------------------------------
// FR-407: the reason is mandatory and plain — a return without one is
// refused; the same payment cannot be returned twice.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn return_requires_a_plain_reason_and_cannot_happen_twice() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let (payment, _) = submitted_and_completed(&db, account, beneficiary, "INV-88").await;

    // Empty reason refused.
    let err = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "   ".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("reason"),
        "a return without a reason must be refused: {err}"
    );

    // A valid return, then a second attempt refused.
    payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "sender recalled the payment".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap();

    let err = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: payment,
            reason: "returned again".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("already") || msg.contains("twice") || msg.contains("return"),
        "a double return must be refused: {msg}"
    );
}

// ---------------------------------------------------------------------------
// A pending payment has not landed anywhere — there is nothing to return.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn return_of_a_pending_payment_is_refused() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("50.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let err = payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: sub.payment_id,
            reason: "somebody said so".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("pending") || msg.contains("not landed") || msg.contains("completed"),
        "the refusal should explain why: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-415 DoD: a recall request is recorded as an event — it never changes
// the payment's status (finality is the scheme's).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn recall_request_is_an_event_and_never_a_status_change() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let (payment, _) = submitted_and_completed(&db, account, beneficiary, "INV-99").await;

    let event_id = payments::request_recall(
        &db.pool,
        RecallRequest {
            payment_id: payment,
            occurred_at: Utc::now(),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // The event exists and is attached to the payment.
    let event_type: String =
        sqlx::query_scalar("SELECT event_type FROM payment_events WHERE id = $1")
            .bind(event_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(event_type, "recall_request");

    // The status is untouched.
    let view = payments::payment_status(&db.pool, payment).await.unwrap();
    assert_eq!(view.state, "completed");
}
