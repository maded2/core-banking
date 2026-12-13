//! Acceptance tests for US-401 — daily interest accrual (FR-601, DR-12/15,
//! FR-609, FR-206a/607, FR-602). Tier/min-balance basis (FR-601a) lands
//! with configuration (US-404); this story fixes the basis itself.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::statements::{self, StatementRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_products(db: &TestDb) {
    for (code, pays) in [("SAVINGS", true), ("CURRENT", false)] {
        sqlx::query(
            "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
             fee_schedule, min_balance) \
             VALUES ($1, $2, $2, $3, ARRAY['GBP','EUR'], '{}', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(code)
        .bind(pays)
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

async fn seed_terms(db: &TestDb, currency: &str, rate: &str, from: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, effective_from) \
         VALUES ($1, 'SAVINGS', $2, $3, 'act_365_fixed', 'monthly', $4)",
    )
    .bind(Uuid::now_v7())
    .bind(currency)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(date(from))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_account(db: &TestDb, product: &str) -> Uuid {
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str, value: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date(value),
            booking_date: date(value),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys").await.unwrap();
}

async fn accrue(db: &TestDb, account: Uuid, ccy: Currency, on: &str) -> interest::Accrual {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: ccy,
            on_date: date(on),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-601 / DR-12 / DR-15: daily accrual on the closing booked balance,
// Act/365 fixed — and the balance is the value-dated one.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn daily_accrual_on_closing_booked_balance_act_365() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2026-01-01").await;
    // Back-valued top-up: value-dated Jan 10, booked Jan 20 — the Jan 15
    // accrual must see it (value date governs, DR-12).
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status) \
         VALUES ($1, $2, 'GBP', 1000.00, 'credit', '2026-01-10', '2026-01-20', 'cleared')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .execute(&db.pool)
    .await
    .unwrap();

    let a = accrue(&db, account, Currency::Gbp, "2026-01-15").await;
    // 37500 × 0.0365 / 365 = exactly 3.75.
    assert_eq!(a.accrued_amount, d("3.75"));
    assert_eq!(a.booked_balance, d("37500.00"));
    assert_eq!(a.annual_rate, d("0.0365"));
    assert_eq!(a.day_count_basis, "act_365_fixed");
    assert!(a.created);
    assert_eq!(a.accrual_date, date("2026-01-15"));
}

// ---------------------------------------------------------------------------
// DR-15: Act/365 FIXED — the divisor is 365 in every year, leap years
// included. A 366-day basis would give 3.640027…; we assert 3.65.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn leap_year_still_divides_by_365() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2020-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2024-02-01").await;

    let a = accrue(&db, account, Currency::Gbp, "2024-02-29").await;
    assert_eq!(a.accrued_amount, d("3.65"));
}

// ---------------------------------------------------------------------------
// FR-609: accrual is per currency independently, never netted.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn accrual_is_per_currency_and_never_netted() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2020-01-01").await;
    seed_terms(&db, "EUR", "0.02", "2020-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2024-02-01").await;
    fund(&db, account, Currency::Eur, "36500.00", "2024-02-01").await;

    let gbp = accrue(&db, account, Currency::Gbp, "2024-02-29").await;
    let eur = accrue(&db, account, Currency::Eur, "2024-02-29").await;

    assert_eq!(gbp.booked_balance, d("36500.00"), "GBP sees GBP only");
    assert_eq!(gbp.accrued_amount, d("3.65"));
    assert_eq!(eur.booked_balance, d("36500.00"), "EUR sees EUR only");
    assert_eq!(eur.accrued_amount, d("2.00"));
}

// ---------------------------------------------------------------------------
// The (account, currency, day) key is the rail: re-running a day can never
// double-accrue.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn same_day_accrual_is_idempotent() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2026-01-01").await;

    let first = accrue(&db, account, Currency::Gbp, "2026-01-15").await;
    assert!(first.created);
    let second = accrue(&db, account, Currency::Gbp, "2026-01-15").await;
    assert!(!second.created);
    assert_eq!(second.id, first.id);

    let total = interest::accrued_interest(
        &db.pool,
        account,
        Currency::Gbp,
        date("2026-01-15"),
    )
    .await
    .unwrap();
    assert_eq!(total, d("3.65"), "one day accrued, not two");
}

// ---------------------------------------------------------------------------
// FR-206a / FR-607 / DR-16: the statement shows accrued interest unrounded
// and distinct — not folded into booked, not rounded to pence. (The
// credited/rounded figure arrives with capitalisation, US-402.)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_shows_accrued_unrounded_and_distinct_from_booked() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.05", "2026-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "1000.00", "2026-01-01").await;

    // 1000 × 0.05 / 365 = 0.136986… per day — genuinely unrounded.
    for day in ["2026-01-15", "2026-01-16", "2026-01-17"] {
        accrue(&db, account, Currency::Gbp, day).await;
    }

    let stmt = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();

    // Booked excludes accrual until capitalised (FR-607).
    assert_eq!(stmt.closing.booked, d("1000.00"));
    // Accrued is its own figure — three days of 0.136986… ≈ 0.4109…,
    // distinctly not the pence-rounded 0.41 (FR-206a, DR-16).
    let accrued = stmt.closing.accrued_interest;
    assert!(accrued > d("0.41") && accrued < d("0.42"), "got {accrued}");
    assert_ne!(accrued, d("0.41"));
    // And the basis says which figure is which (FR-702).
    assert!(stmt.basis.to_lowercase().contains("accrued"));
}

// ---------------------------------------------------------------------------
// FR-602 DoD: accrual is reproducible — from the recorded inputs (rate,
// basis, closing balance) and from the statement's own figures.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn accrual_is_reproducible_from_record_and_statement() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2020-01-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2026-01-01").await;

    let a = accrue(&db, account, Currency::Gbp, "2026-01-15").await;

    // Recompute from the record's own inputs: 36500 × 0.0365 / 365.
    let recomputed = a.booked_balance * a.annual_rate / Decimal::from(365u32);
    assert_eq!(a.accrued_amount, recomputed.round_dp(18));

    // The statement's booked figure for the same day is the basis.
    let snap = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-15"))
        .await
        .unwrap();
    assert_eq!(snap.booked, a.booked_balance);
}

// ---------------------------------------------------------------------------
// FR-102: interest behaviour is a property of the account type — a
// current account refuses accrual with a plain reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn account_type_that_does_not_pay_interest_refuses() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01").await;
    let account = open_account(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "1000.00", "2026-01-01").await;

    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(msg.contains("interest"), "names the problem: {msg}");
}

// ---------------------------------------------------------------------------
// No terms in effect on the date → refused with a reason, never a silent
// zero (rates are configuration, FR-616).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn missing_terms_refuse_with_a_reason() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    // Terms start mid-year; January accrual has nothing in effect.
    seed_terms(&db, "GBP", "0.0365", "2026-06-01").await;
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "1000.00", "2026-01-01").await;

    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("terms") || msg.contains("rate"),
        "names the problem: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-616: the day-count basis is a parameter, not a constant — the engine
// implements the decided basis (DR-15) and refuses anything else loudly.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unsupported_day_count_basis_is_refused() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', 0.0365, 'act_360', 'monthly', '2020-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    let account = open_account(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00", "2026-01-01").await;

    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("act_360") || msg.contains("basis"),
        "names the problem: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-612 boundary at launch: a non-positive balance accrues nothing —
// no negative interest until a product requires it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn zero_balance_accrues_nothing() {
    let db = TestDb::new().await;
    seed_products(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01").await;
    let account = open_account(&db, "SAVINGS").await;

    let a = accrue(&db, account, Currency::Gbp, "2026-01-15").await;
    assert_eq!(a.accrued_amount, Decimal::ZERO);
    assert_eq!(a.booked_balance, Decimal::ZERO);
}
