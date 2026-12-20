//! Acceptance tests for US-302 — Schedule transfers between my accounts.
//!
//! Story criteria (user-stories.md):
//!  * Scheduled/recurring transfers with the same skip/amend/cancel
//!    behaviour as payments (FR-508).
//!  * Reversal/cancellation only where funds are recoverable, stated
//!    before confirmation (FR-509).
//!  * Cross-currency own-account transfers disclose rate, spread and
//!    resulting amounts per US-103 (FR-504 → FR-205/206/207).
//!
//! Negotiable: own-account transfer pricing (Q-17) — the story holds
//! under any answer; nothing here prices the transfer.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::conversion::{self, CrossCurrencyTransferRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, CreateTransferScheduleRequest};
use corebank_backend::service::transfers::{self, ReverseTransferRequest, TransferRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    Utc::now().date_naive()
}

/// Product (GBP/EUR/JPY) plus three same-owner accounts: A funded 1000 GBP,
/// B and C empty.
async fn setup(db: &TestDb) -> (Uuid, Uuid, Uuid) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP','EUR','JPY'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let me = Uuid::now_v7();
    let mut accounts = Vec::new();
    for _ in 0..3 {
        let opened = accounts::open_account(
            &db.pool,
            OpenAccountRequest {
                product_code: "CURRENT".into(),
                legal_owner: me,
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: date("2026-01-05"),
                actor: "test".into(),
            },
        )
        .await
        .unwrap();
        accounts.push(opened.account.id);
    }

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: accounts[0],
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

    (accounts[0], accounts[1], accounts[2])
}

async fn booked(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    deposits::balance_view(&db.pool, account, ccy)
        .await
        .unwrap()
        .booked
}

fn xfer(from: Uuid, to: Uuid, amount: &str, key: &str) -> TransferRequest {
    TransferRequest {
        from_account: from,
        to_account: to,
        money: Money::new(d(amount), Currency::Gbp).unwrap(),
        reference: Some("XFER".into()),
        idempotency_key: key.into(),
        value_date: today(),
        actor: "customer-app".into(),
    }
}

async fn next_run(db: &TestDb, schedule: Uuid) -> NaiveDate {
    sqlx::query_scalar("SELECT next_run_date FROM payment_schedules WHERE id = $1")
        .bind(schedule)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-508: a transfer schedule runs like a payment schedule — due date
// arrives, money moves, the schedule advances; a same-day rerun duplicates
// nothing (the run log is the rail).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_schedule_runs_and_advances() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    let t = today();

    let view = payments::create_transfer_schedule(
        &db.pool,
        CreateTransferScheduleRequest {
            account_id: a,
            to_account: b,
            currency: "GBP".into(),
            amount: d("50.00"),
            frequency: "daily".into(),
            next_run_date: t,
            reference: Some("SWEEP".into()),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(view.kind, "transfer");
    assert_eq!(view.to_account, Some(b));
    assert!(view.beneficiary_id.is_none());

    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.schedules_due, 1);
    assert_eq!(report.payments_submitted, 1);

    assert_eq!(booked(&db, a, Currency::Gbp).await, d("950.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("50.00"));
    assert_eq!(next_run(&db, view.id).await, t + chrono::Duration::days(1));

    // FR-411 rail: force the date back and rerun — no second movement.
    sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
        .bind(t)
        .bind(view.id)
        .execute(&db.pool)
        .await
        .unwrap();
    let report2 = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report2.payments_submitted, 0);
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("950.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("50.00"));
}

// ---------------------------------------------------------------------------
// FR-508: transfer schedules get the same skip/amend/cancel behaviour and
// windows as payment schedules.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_schedule_skip_amend_and_cancel() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    let t = today();

    let view = payments::create_transfer_schedule(
        &db.pool,
        CreateTransferScheduleRequest {
            account_id: a,
            to_account: b,
            currency: "GBP".into(),
            amount: d("100.00"),
            frequency: "weekly".into(),
            next_run_date: t + chrono::Duration::days(3),
            reference: None,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // Skip: no money moves, the date advances, the skip is recorded.
    let skipped = payments::skip_next_occurrence(&db.pool, view.id, "customer-app")
        .await
        .unwrap();
    assert_eq!(skipped.next_run_date, t + chrono::Duration::days(10));
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM schedule_runs WHERE schedule_id = $1 AND run_date = $2",
    )
    .bind(view.id)
    .bind(t + chrono::Duration::days(3))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "skipped_by_customer");
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));

    // Amend within the window.
    let amended = payments::amend_schedule(
        &db.pool,
        payments::AmendScheduleRequest {
            schedule_id: view.id,
            amount: Some(d("125.00")),
            reference: None,
            next_run_date: None,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(amended.amount, d("125.00"));

    // Cancel within the window; a cancelled schedule never runs.
    let cancelled = payments::cancel_schedule(&db.pool, view.id, "customer-app")
        .await
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
        .bind(t)
        .bind(view.id)
        .execute(&db.pool)
        .await
        .unwrap();
    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.schedules_due, 0);
}

// ---------------------------------------------------------------------------
// FR-508 + the disclosed insufficient-funds behaviour: a transfer schedule
// that cannot be funded is a recorded skip, never a partial movement.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_schedule_insufficient_funds_is_a_recorded_skip() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    let t = today();

    let view = payments::create_transfer_schedule(
        &db.pool,
        CreateTransferScheduleRequest {
            account_id: a,
            to_account: b,
            currency: "GBP".into(),
            amount: d("5000.00"),
            frequency: "weekly".into(),
            next_run_date: t,
            reference: None,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let report = payments::run_due_schedules(&db.pool, t).await.unwrap();
    assert_eq!(report.payments_submitted, 0);
    assert_eq!(report.runs_skipped_insufficient_funds, 1);
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM schedule_runs WHERE schedule_id = $1 AND run_date = $2",
    )
    .bind(view.id)
    .bind(t)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "skipped_insufficient_funds");
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-509: reversal while the funds are recoverable posts linked legs and
// restores both balances.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_reversal_when_recoverable_restores_both_balances() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;

    let result = transfers::transfer(&db.pool, xfer(a, b, "100.00", "u302-rev-1"))
        .await
        .unwrap();
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("900.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("100.00"));

    let rev = transfers::reverse_transfer(
        &db.pool,
        ReverseTransferRequest {
            original_debit_movement_id: result.debit_movement_id,
            reason: "sent in error".into(),
            value_date: today(),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(rev.amount, d("100.00"));
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("0.00"));

    // The reversal legs are linked to each other, and the event is recorded.
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE counterpart_movement_id = $1",
    )
    .bind(rev.reversal_credit_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 1);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log WHERE action = 'transfer_reversed'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

// ---------------------------------------------------------------------------
// FR-509: reversal is refused where the funds are no longer recoverable —
// the destination has moved them on. Nothing moves; the reason is plain.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_reversal_when_not_recoverable_is_refused() {
    let db = TestDb::new().await;
    let (a, b, c) = setup(&db).await;

    let result = transfers::transfer(&db.pool, xfer(a, b, "100.00", "u302-rev-2"))
        .await
        .unwrap();
    // B moves the money on to C.
    transfers::transfer(&db.pool, xfer(b, c, "100.00", "u302-rev-2b"))
        .await
        .unwrap();
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("0.00"));

    let err = transfers::reverse_transfer(
        &db.pool,
        ReverseTransferRequest {
            original_debit_movement_id: result.debit_movement_id,
            reason: "changed my mind".into(),
            value_date: today(),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("recoverable") || msg.contains("no longer") || msg.contains("holds"),
        "the refusal should explain recoverability: {msg}"
    );

    // Nothing moved: the original transfer stands.
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("900.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("0.00"));
    assert_eq!(booked(&db, c, Currency::Gbp).await, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-509: the reversal condition is stated with the transfer itself —
// before the customer relies on it, not after something goes wrong.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_states_the_reversal_condition() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;

    let result = transfers::transfer(&db.pool, xfer(a, b, "10.00", "u302-policy"))
        .await
        .unwrap();
    let policy = result.reversal_policy.to_lowercase();
    assert!(
        policy.contains("recoverable") || policy.contains("reversed"),
        "the transfer must state its reversal condition: {}",
        result.reversal_policy
    );
}

// ---------------------------------------------------------------------------
// FR-504 → FR-205: the cross-currency own-account quote discloses rate,
// spread and both resulting amounts before anything is committed.
// ---------------------------------------------------------------------------
async fn seed_rate(db: &TestDb, from: &str, to: &str, rate: &str) {
    sqlx::query(
        "INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = EXCLUDED.rate",
    )
    .bind(from)
    .bind(to)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn cross_currency_quote_discloses_before_commitment() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: a,
            to_account: b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0150"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(quote.rate, d("1.1750"));
    assert_eq!(quote.spread, d("0.0150"));
    assert_eq!(quote.amount_from, d("100.00"));
    // 100 × (1.1750 − 0.0150) = 116.00
    assert_eq!(quote.amount_to, d("116.00"));
    assert!(quote.expires_at > quote.quoted_at);

    // Nothing has moved: the quote is a disclosure, not a commitment.
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked(&db, b, Currency::Eur).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-504 → FR-205/FR-411: executing moves exactly the disclosed amounts
// across the two accounts, and the quote is single-use.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn cross_currency_execute_moves_as_disclosed_once() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: a,
            to_account: b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0150"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let result =
        conversion::execute_cross_currency_transfer(&db.pool, quote.quote_id, "customer-app")
            .await
            .unwrap();
    assert_eq!(result.amount_from, d("100.00"));
    assert_eq!(result.amount_to, d("116.00"));

    assert_eq!(booked(&db, a, Currency::Gbp).await, d("900.00"));
    assert_eq!(booked(&db, b, Currency::Eur).await, d("116.00"));

    // The legs are linked, and the quote is spent.
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE counterpart_movement_id = $1",
    )
    .bind(result.credit_movement_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 1);

    let err = conversion::execute_cross_currency_transfer(&db.pool, quote.quote_id, "customer-app")
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("executed") || msg.contains("no longer"),
        "a spent quote must be refused: {msg}"
    );
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("900.00"));
    assert_eq!(booked(&db, b, Currency::Eur).await, d("116.00"));
}

// ---------------------------------------------------------------------------
// FR-504 → FR-207: an expired cross-currency quote is refused at execution
// and moves nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn cross_currency_expired_quote_is_refused() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: a,
            to_account: b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 60,
            spread: d("0.0000"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE fx_quotes SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(quote.quote_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let err = conversion::execute_cross_currency_transfer(&db.pool, quote.quote_id, "customer-app")
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("expired") || msg.contains("no longer valid") || msg.contains("quote"),
        "the refusal should explain the quote problem: {msg}"
    );
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked(&db, b, Currency::Eur).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-504 → FR-206/DR-16: rounding to the target minor unit — zero-decimal
// JPY carries whole yen.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn cross_currency_jpy_rounds_to_whole_yen() {
    let db = TestDb::new().await;
    let (a, b, _c) = setup(&db).await;
    seed_rate(&db, "GBP", "JPY", "190.4567").await;

    let quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: a,
            to_account: b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Jpy,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0000"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // 100 × 190.4567 = 19045.67 → whole yen.
    assert_eq!(quote.amount_to.scale(), 0, "JPY must carry no decimals");
    assert_eq!(quote.amount_to, d("19046"));
}
