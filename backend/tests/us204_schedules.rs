//! Acceptance tests for US-204 — Schedule and repeat payments safely.
//!
//! Story criteria (user-stories.md):
//!  * I can set up scheduled/recurring instructions with skip/amend/cancel
//!    (FR-408).
//!  * Insufficient-funds behaviour is defined and disclosed before I
//!    create the schedule.
//!  * Cancellation/amendment windows have disclosed cut-offs (FR-410).
//!  * Retry or resubmission never duplicates effect (FR-411).
//!  * DoD (TR-24 in user terms): a payment that is late is visible, aged
//!    and owned — support can always tell what happened; never dropped.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, AmendScheduleRequest, CreateScheduleRequest,
    RecordSchemeStatusRequest, SubmitPaymentRequest,
};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    Utc::now().date_naive()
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

    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Landlord Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    (account, b.id)
}

async fn create_schedule(
    db: &TestDb,
    account: Uuid,
    beneficiary: Uuid,
    amount: &str,
    freq: &str,
    next: NaiveDate,
) -> Uuid {
    let view = payments::create_schedule(
        &db.pool,
        CreateScheduleRequest {
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d(amount),
            frequency: freq.into(),
            next_run_date: next,
            reference: Some("RENT".into()),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    view.id
}

// ---------------------------------------------------------------------------
// FR-408 / FR-410: the behaviour and the windows are disclosed at creation
// — before the customer commits, not after something goes wrong.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn schedule_creation_discloses_behaviour_and_deadlines() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;

    let view = payments::create_schedule(
        &db.pool,
        CreateScheduleRequest {
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("250.00"),
            frequency: "monthly".into(),
            next_run_date: today() + chrono::Duration::days(10),
            reference: Some("RENT".into()),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(view.status, "active");
    let behaviour = view.insufficient_funds_behaviour.to_lowercase();
    assert!(
        behaviour.contains("skip"),
        "insufficient-funds behaviour must be disclosed: {}",
        view.insufficient_funds_behaviour
    );
    let deadline = view.amend_cancel_deadline.to_lowercase();
    assert!(
        deadline.contains("run day")
            || deadline.contains("day before")
            || deadline.contains("cut-off"),
        "the amend/cancel cut-off must be disclosed: {}",
        view.amend_cancel_deadline
    );
}

// ---------------------------------------------------------------------------
// FR-408 + FR-411: a due schedule runs exactly once per day and advances
// by its frequency; running again the same day never duplicates.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn due_schedules_run_once_and_advance_by_frequency() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let t = today();
    let schedule = create_schedule(&db, account, beneficiary, "100.00", "daily", t).await;

    // First run: due today → one payment submitted, date advances.
    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.schedules_due, 1);
    assert_eq!(report.payments_submitted, 1);
    assert_eq!(report.runs_skipped_insufficient_funds, 0);

    let next: NaiveDate =
        sqlx::query_scalar("SELECT next_run_date FROM payment_schedules WHERE id = $1")
            .bind(schedule)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        next,
        t + chrono::Duration::days(1),
        "daily advances by one day"
    );

    // FR-411 rail: force the date back to today and run again — the run
    // log's primary key refuses a second payment for the same occurrence.
    sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
        .bind(t)
        .bind(schedule)
        .execute(&db.pool)
        .await
        .unwrap();
    let report2 = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report2.payments_submitted, 0, "a rerun must not duplicate");
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 1);

    // The submitted payment carries the schedule's reference.
    let reference: Option<String> =
        sqlx::query_scalar("SELECT reference FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(reference.as_deref(), Some("RENT"));

    // Monthly clamping: 31 Jan → 28 Feb (2026 is not a leap year).
    let monthly = create_schedule(
        &db,
        account,
        beneficiary,
        "100.00",
        "monthly",
        date("2026-01-31"),
    )
    .await;
    let _ = monthly;
    sqlx::query("UPDATE payment_schedules SET next_run_date = '2026-01-31' WHERE id = $1")
        .bind(monthly)
        .execute(&db.pool)
        .await
        .unwrap();
    payments::run_due_schedules(&db.pool, date("2026-01-31"))
        .await
        .unwrap();
    let next: NaiveDate =
        sqlx::query_scalar("SELECT next_run_date FROM payment_schedules WHERE id = $1")
            .bind(monthly)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(next, date("2026-02-28"), "monthly clamps to month end");
}

// ---------------------------------------------------------------------------
// FR-408: insufficient funds — the disclosed behaviour is a recorded skip,
// never a partial payment and never a silent drop.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn insufficient_funds_is_a_recorded_skip_not_a_payment() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let t = today();
    // 5000 + 10 fee >> 1000 available.
    let schedule = create_schedule(&db, account, beneficiary, "5000.00", "weekly", t).await;

    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.payments_submitted, 0);
    assert_eq!(report.runs_skipped_insufficient_funds, 1);

    // The skip is recorded — the schedule's history shows it happened.
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM schedule_runs WHERE schedule_id = $1 AND run_date = $2",
    )
    .bind(schedule)
    .bind(t)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "skipped_insufficient_funds");

    // No payment exists, and the schedule advanced to the next week.
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 0);
    let next: NaiveDate =
        sqlx::query_scalar("SELECT next_run_date FROM payment_schedules WHERE id = $1")
            .bind(schedule)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(next, t + chrono::Duration::days(7));

    // The account is untouched.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("1000.00"));
}

// ---------------------------------------------------------------------------
// FR-408: skip / amend / cancel work within the window.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn skip_amend_and_cancel_work_within_the_window() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let t = today();
    let schedule = create_schedule(
        &db,
        account,
        beneficiary,
        "100.00",
        "weekly",
        t + chrono::Duration::days(3),
    )
    .await;

    // Skip: no payment, date advances, the skip is recorded.
    let view = payments::skip_next_occurrence(&db.pool, schedule, "customer-app")
        .await
        .unwrap();
    assert_eq!(
        view.next_run_date,
        t + chrono::Duration::days(10),
        "weekly skip advances by 7 days"
    );
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM schedule_runs WHERE schedule_id = $1 AND run_date = $2",
    )
    .bind(schedule)
    .bind(t + chrono::Duration::days(3))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "skipped_by_customer");

    // Amend within the window.
    let amended = payments::amend_schedule(
        &db.pool,
        AmendScheduleRequest {
            schedule_id: schedule,
            amount: Some(d("125.00")),
            reference: None,
            next_run_date: None,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(amended.amount, d("125.00"));

    // Cancel within the window.
    let cancelled = payments::cancel_schedule(&db.pool, schedule, "customer-app")
        .await
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");

    // A cancelled schedule never runs.
    sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
        .bind(t)
        .bind(schedule)
        .execute(&db.pool)
        .await
        .unwrap();
    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.schedules_due, 0);
}

// ---------------------------------------------------------------------------
// FR-410: once the run day has arrived, the window for that occurrence is
// closed — amend and cancel are refused with a reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn amend_and_cancel_are_refused_once_the_run_day_arrives() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;
    let t = today();
    // Next run is TODAY: the day-before cut-off has passed.
    let schedule = create_schedule(&db, account, beneficiary, "100.00", "daily", t).await;

    let err = payments::amend_schedule(
        &db.pool,
        AmendScheduleRequest {
            schedule_id: schedule,
            amount: Some(d("999.00")),
            reference: None,
            next_run_date: None,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("cut-off")
            || msg.contains("deadline")
            || msg.contains("run day")
            || msg.contains("too late"),
        "the refusal should explain the window: {msg}"
    );

    let err = payments::cancel_schedule(&db.pool, schedule, "customer-app")
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("cut-off")
            || msg.contains("deadline")
            || msg.contains("run day")
            || msg.contains("too late"),
        "the refusal should explain the window: {msg}"
    );
}

// ---------------------------------------------------------------------------
// TR-24 DoD: a late pending payment is visible, aged and owned — support
// can always tell what happened. Completed payments never age.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn aged_pending_payments_are_visible_and_completed_ones_are_not() {
    let db = TestDb::new().await;
    let (account, beneficiary) = setup(&db).await;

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

    let now = Utc::now();

    // Nothing is late yet.
    let aged = payments::aged_pending_payments(&db.pool, now)
        .await
        .unwrap();
    assert!(aged.is_empty());

    // Two days pass with the payment still pending.
    sqlx::query("UPDATE payments SET expected_by = $1 WHERE id = $2")
        .bind(now - chrono::Duration::days(2))
        .bind(sub.payment_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let aged = payments::aged_pending_payments(&db.pool, now)
        .await
        .unwrap();
    assert_eq!(aged.len(), 1);
    assert_eq!(aged[0].payment_id, sub.payment_id);
    assert!(
        aged[0].age >= chrono::Duration::days(2),
        "the age must be real"
    );
    assert_eq!(aged[0].account_id, account);

    // Completing it takes it off the aged list.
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
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: now,
            reason: None,
        },
    )
    .await
    .unwrap();
    let aged = payments::aged_pending_payments(&db.pool, now)
        .await
        .unwrap();
    assert!(aged.is_empty(), "a completed payment is not aged");
}
