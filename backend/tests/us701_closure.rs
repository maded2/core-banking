//! Acceptance tests for US-701 — Close my account without stranding money.
//!
//! Story criteria (user-stories.md):
//!  * Closure outcomes are defined for residual balances in every
//!    currency, accrual, holds, schedules and pending payments (FR-1004).
//!  * Accrued interest is paid at closure (FR-608).
//!  * A zero balance left by a reversal at closure is resolved by a
//!    stated rule (FR-216).
//!
//! Definition of done: closure is recorded and reproducible (FR-901); the
//! account cannot sit partly deposit and partly investment (FR-112, DR-09
//! boundary — every product in this skeleton is deposit-type, so closure
//! never creates a mixed regime; the boundary is documented, not built).
//!
//! Defined choices (documented):
//!  * Q-33 (may a closed account be reopened; does a zero balance
//!    survive?) is unresolved — closure is terminal in this skeleton and
//!    a zero residual creates no movement; the closure record documents
//!    the zero (FR-216 stated rule).
//!  * Residuals are paid to a nominated receiving account, whose product
//!    must offer every currency with a residual — an unpayable currency
//!    refuses closure rather than stranding money (FR-1004).
//!  * Holds are released at closure (funds enter the residual); pending
//!    payments are failed and their reservations released (TR-22);
//!    schedules are cancelled; interest is settled mid-month (FR-608).
//!  * The preview states all of this before anything is executed — the
//!    customer knows in advance what closure will do.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::lifecycle::{self, CloseAccountRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use rust_decimal::Decimal;
use sqlx::Row;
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
         VALUES ($1, $2, $2, true, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str, owner: Uuid) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: owner,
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
    m.id
}

async fn seed_terms(db: &TestDb, product: &str, ccy: &str, rate: &str, from: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, effective_from) \
         VALUES ($1, $2, $3, $4, 'act_365_fixed', $5)",
    )
    .bind(Uuid::now_v7())
    .bind(product)
    .bind(ccy)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(date(from))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn accrue(db: &TestDb, account: Uuid, ccy: Currency, on: &str) {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: ccy,
            on_date: date(on),
        },
    )
    .await
    .unwrap();
}

async fn booked_ccy(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND currency = $2 \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account)
    .bind(ccy.code())
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn account_status(db: &TestDb, account: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn set_status(db: &TestDb, account: Uuid, status: &str) {
    sqlx::query("UPDATE accounts SET status = $2 WHERE id = $1")
        .bind(account)
        .bind(status)
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn setup_payments(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn pending_payment(db: &TestDb, account: Uuid, amount: &str) -> Uuid {
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d(amount),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap()
    .payment_id
}

async fn add_schedule(db: &TestDb, account: Uuid, to: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_schedules (id, account_id, kind, to_account, currency, \
         amount, frequency, next_run_date, status, created_by) \
         VALUES ($1, $2, 'transfer', $3, 'GBP', '50.00', 'monthly', $4, 'active', 'test')",
    )
    .bind(id)
    .bind(account)
    .bind(to)
    .bind(date("2026-02-01"))
    .execute(&db.pool)
    .await
    .unwrap();
    id
}

// ---------------------------------------------------------------------------
// The customer knows in advance: the preview states every outcome
// (FR-1004) before anything is executed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closure_preview_states_what_closure_will_do() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_terms(&db, "SAVINGS", "GBP", "0.0365", "2026-01-01").await;
    let x = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let eur_m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("500.00"), Currency::Eur).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .id;
    deposits::hold_deposit(&db.pool, eur_m, "source-of-funds query", "ops")
        .await
        .unwrap();
    accrue(&db, a, Currency::Gbp, "2026-01-15").await; // 1000 × 0.0365/365 = 0.10
    setup_payments(&db).await;
    let _payment = pending_payment(&db, a, "100.00").await;
    let _schedule = add_schedule(&db, a, b).await;

    // The preview runs "now" — the payment's reservation is value-dated
    // today, so the window must include it.
    let preview = lifecycle::closure_preview(&db.pool, a, chrono::Utc::now().date_naive())
        .await
        .unwrap();

    let gbp = preview
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Gbp)
        .unwrap();
    // WS 2.1 canonical booked: the held reservation debit reduces
    // availability only (TR-22) — booked stays at the funding figure.
    assert_eq!(gbp.booked, d("1000.00"));
    assert_eq!(
        gbp.accrued_interest,
        d("0.10"),
        "FR-608: the accrual is disclosed"
    );
    assert_eq!(gbp.held_count, 0);
    let eur = preview
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Eur)
        .unwrap();
    assert_eq!(eur.booked, d("500.00"));
    assert_eq!(eur.held_amount, d("500.00"), "the hold is disclosed");
    assert_eq!(eur.held_count, 1);

    assert_eq!(preview.pending_payments, 1);
    assert_eq!(preview.pending_payment_amount, d("100.00"));
    assert_eq!(preview.active_schedules, 1);

    // Every outcome FR-1004 asks about is stated, including the FR-216
    // zero-balance rule.
    let joined = preview.stated_outcomes.join(" | ").to_lowercase();
    assert!(
        joined.contains("zero"),
        "the zero-balance rule is stated: {joined}"
    );
    assert!(
        joined.contains("fr-608"),
        "interest at closure is stated: {joined}"
    );
    assert!(
        joined.contains("holds") || joined.contains("hold"),
        "holds are stated"
    );
    assert!(
        joined.contains("pending payments"),
        "pending payments are stated"
    );
    assert!(
        joined.contains("schedules") || joined.contains("schedule"),
        "schedules are stated"
    );
}

// ---------------------------------------------------------------------------
// FR-1004 / FR-608: closure settles the accrual mid-month, pays every
// residual out to the nominated account, and records the whole
// disposition (FR-901: recorded and reproducible).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closure_settles_interest_and_pays_residuals() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_terms(&db, "SAVINGS", "GBP", "0.0365", "2026-01-01").await;
    let x = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let r = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    fund(&db, a, Currency::Eur, "500.00").await;
    accrue(&db, a, Currency::Gbp, "2026-01-15").await; // 0.10 accrued

    let result = lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: a,
            residual_account: Some(r),
            actor: "ops".into(),
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();

    assert_eq!(account_status(&db, a).await, "closed");

    // GBP: interest settled mid-month (0.10 net) and paid out with the residual.
    let gbp = result
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Gbp)
        .unwrap();
    assert_eq!(gbp.interest_settled, Some(d("0.10")));
    assert_eq!(gbp.residual, d("1000.10"));
    assert!(gbp.payout_debit_id.is_some());
    assert!(!gbp.zero_rule_applied);
    // EUR: nothing accrued — settled is None, the balance pays out.
    let eur = result
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Eur)
        .unwrap();
    assert_eq!(eur.interest_settled, None);
    assert_eq!(eur.residual, d("500.00"));

    // Nothing stranded: the closing account is empty, the receiving
    // account holds everything.
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, Decimal::ZERO);
    assert_eq!(booked_ccy(&db, a, Currency::Eur).await, Decimal::ZERO);
    assert_eq!(booked_ccy(&db, r, Currency::Gbp).await, d("1000.10"));
    assert_eq!(booked_ccy(&db, r, Currency::Eur).await, d("500.00"));

    // The payout legs are identified movements (FR-801/FR-901).
    let row = sqlx::query("SELECT channel, initiated_by, direction FROM movements WHERE id = $1")
        .bind(gbp.payout_debit_id.unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("channel").unwrap(),
        "account-closure"
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("ops")
    );
    assert_eq!(row.try_get::<String, _>("direction").unwrap(), "debit");

    // Recorded and reproducible: the closure audit carries the disposition.
    let detail: serde_json::Value =
        sqlx::query_scalar("SELECT detail FROM audit_log WHERE action = 'account_closed'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(detail["per_currency"].as_array().unwrap().len(), 2);
}

async fn close_res(
    db: &TestDb,
    account: Uuid,
    residual: Option<Uuid>,
) -> Result<lifecycle::ClosureResult, Error> {
    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: account,
            residual_account: residual,
            actor: "ops".into(),
            on_date: date("2026-01-31"),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// FR-1004: holds are released, pending payments failed with their
// reservations released (TR-22), and schedules cancelled — every open
// item gets its defined outcome, nothing is left dangling.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closure_resolves_holds_payments_and_schedules() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let r = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a, Currency::Gbp, "200.00").await;
    let eur_m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("500.00"), Currency::Eur).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .id;
    deposits::hold_deposit(&db.pool, eur_m, "source-of-funds query", "ops")
        .await
        .unwrap();
    setup_payments(&db).await;
    let payment = pending_payment(&db, a, "100.00").await;
    let schedule = add_schedule(&db, a, b).await;

    let result = close_res(&db, a, Some(r)).await.unwrap();
    assert_eq!(result.holds_released, 1);
    assert_eq!(result.pending_payments_failed, 1);
    assert_eq!(result.schedules_cancelled, 1);

    // The hold is released and its funds entered the residual.
    let hold_status: String =
        sqlx::query_scalar("SELECT status FROM hold_details WHERE movement_id = $1")
            .bind(eur_m)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(hold_status, "released");
    let eur_status: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(eur_m)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(eur_status, "cleared");
    assert_eq!(booked_ccy(&db, r, Currency::Eur).await, d("500.00"));

    // The pending payment failed with a stated reason; its reservation is
    // released (TR-22).
    let (p_status, p_reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM payments WHERE id = $1")
            .bind(payment)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(p_status, "failed");
    assert!(
        p_reason
            .unwrap_or_default()
            .to_lowercase()
            .contains("closed"),
        "the failure reason says why"
    );
    let reserved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM movements m JOIN payments p ON p.reservation_movement_id = m.id \
         WHERE p.id = $1 AND m.status = 'cancelled'",
    )
    .bind(payment)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(reserved, 1);

    // The schedule is cancelled — nothing fires against a closed account.
    let sched_status: String =
        sqlx::query_scalar("SELECT status FROM payment_schedules WHERE id = $1")
            .bind(schedule)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(sched_status, "cancelled");

    // The GBP residual (200 — the reservation was released, not spent) paid out.
    assert_eq!(booked_ccy(&db, r, Currency::Gbp).await, d("200.00"));
    assert_eq!(account_status(&db, a).await, "closed");
}

// ---------------------------------------------------------------------------
// FR-216: a zero balance left by a reversal at closure is resolved by the
// stated rule — no payout movement, the closure record documents the zero.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn zero_residual_by_reversal_uses_the_stated_rule() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let r = open_acct(&db, "SAVINGS", x).await;
    let m = fund(&db, a, Currency::Gbp, "500.00").await;
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m,
            amount: Money::new(d("500.00"), Currency::Gbp).unwrap(),
            reason: "reversal test".into(),
            value_date: date("2026-01-05"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, Decimal::ZERO);

    let result = close_res(&db, a, Some(r)).await.unwrap();
    let gbp = result
        .per_currency
        .iter()
        .find(|c| c.currency == Currency::Gbp)
        .unwrap();
    assert_eq!(gbp.residual, Decimal::ZERO);
    assert!(
        gbp.zero_rule_applied,
        "FR-216: the stated rule resolves the zero"
    );
    assert!(gbp.payout_debit_id.is_none(), "no movement for nothing");
    assert_eq!(booked_ccy(&db, r, Currency::Gbp).await, Decimal::ZERO);
    assert_eq!(account_status(&db, a).await, "closed");

    // Statement continuity: the movements tell the whole story, untouched.
    let st = corebank_backend::service::statements::statement(
        &db.pool,
        corebank_backend::service::statements::StatementRequest {
            account_id: a,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.closing.booked, Decimal::ZERO);
    assert_eq!(st.lines.len(), 2, "deposit and reversal, both shown");
}

// ---------------------------------------------------------------------------
// The guards: frozen must be unfrozen first; closure is terminal until
// Q-33 is answered; an unpayable currency refuses rather than strands;
// the receiving account is not the closing account.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closure_guards() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_product(&db, "GBPONLY", &["GBP"]).await;
    let x = Uuid::now_v7();

    // Frozen: unfreeze first.
    let a1 = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a1, Currency::Gbp, "100.00").await;
    set_status(&db, a1, "frozen").await;
    let err = close_res(&db, a1, None).await.unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("frozen"),
        "names the state: {err}"
    );

    // Already closed: terminal (Q-33 unresolved).
    let a2 = open_acct(&db, "SAVINGS", x).await;
    set_status(&db, a2, "closed").await;
    let err = close_res(&db, a2, None).await.unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("closed"),
        "names the state: {err}"
    );

    // An unpayable currency refuses closure rather than stranding money.
    let a3 = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a3, Currency::Gbp, "100.00").await;
    fund(&db, a3, Currency::Eur, "100.00").await;
    let r3 = open_acct(&db, "GBPONLY", x).await;
    let err = close_res(&db, a3, Some(r3)).await.unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("eur")
            || format!("{err}").to_lowercase().contains("eligible")
            || format!("{err}").to_lowercase().contains("offer"),
        "names the unpayable currency: {err}"
    );
    assert_eq!(
        account_status(&db, a3).await,
        "open",
        "the refusal moved nothing"
    );

    // The receiving account is not the closing account.
    let a4 = open_acct(&db, "SAVINGS", x).await;
    fund(&db, a4, Currency::Gbp, "100.00").await;
    let err = close_res(&db, a4, Some(a4)).await.unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("itself"),
        "the guard is explained: {err}"
    );
}
