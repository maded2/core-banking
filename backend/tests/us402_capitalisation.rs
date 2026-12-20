//! Acceptance tests for US-402 — interest capitalises monthly and I can
//! verify the math.
//!
//! Story criteria (user-stories.md):
//!  * Capitalisation happens monthly on the last calendar day, paid into
//!    the balance as principal; the new principal accrues from the day
//!    after posting (FR-608, DR-13).
//!  * The advertised APY is derived from monthly capitalisation of a daily
//!    accrual, not the nominal rate (FR-608a).
//!  * Closing an account before capitalisation pays accrued interest
//!    (FR-608).
//!  * Rate changes take effect from an effective date, applied pro rata
//!    within a period (FR-604).
//!  * Withholding tax, where applicable, is computed, deducted, reported
//!    and disclosed (FR-610).
//!  * DoD (FR-611): mid-period open, zero/negative balance, last-day rate
//!    change, leap year, closure with unpaid accrual. (Dormancy gating is
//!    defined with US-702, Epic 7 — noted here, not tested in this story.)

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest, CapitaliseRequest, SettleRequest};
use corebank_backend::service::statements;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_savings(db: &TestDb) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'SAVINGS', 'Savings', true, ARRAY['GBP','EUR'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_terms(
    db: &TestDb,
    currency: &str,
    rate: &str,
    from: &str,
    to: Option<&str>,
    withholding: &str,
) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from, effective_to) \
         VALUES ($1, 'SAVINGS', $2, $3, 'act_365_fixed', 'monthly', $4, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(currency)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(Decimal::from_str_exact(withholding).unwrap())
    .bind(date(from))
    .bind(to.map(date))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_savings(db: &TestDb) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "SAVINGS".into(),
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

async fn fund(db: &TestDb, account: Uuid, amount: &str, value: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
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
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
    m.id
}

async fn accrue(db: &TestDb, account: Uuid, on: &str) -> interest::Accrual {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date(on),
        },
    )
    .await
    .unwrap()
}

async fn capitalise(
    db: &TestDb,
    account: Uuid,
    period_end: &str,
) -> corebank_backend::error::Result<Option<interest::Posting>> {
    interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: account,
            currency: Currency::Gbp,
            period_end: date(period_end),
            actor: "capitalisation-engine".into(),
        },
    )
    .await
}

async fn booked(db: &TestDb, account: Uuid, on: &str) -> Decimal {
    statements::balance_as_of(&db.pool, account, Currency::Gbp, date(on))
        .await
        .unwrap()
        .booked
}

// ---------------------------------------------------------------------------
// FR-608 / DR-13: capitalisation on the last calendar day, paid into the
// balance as principal; the new principal accrues from the day after.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn monthly_capitalisation_pays_accrued_interest_as_principal() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    for day in ["2026-01-15", "2026-01-16", "2026-01-17"] {
        accrue(&db, account, day).await;
    }
    // 3 × 3.65 = 10.95 accrued.

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("January accrued something");
    assert!(posting.created);
    assert_eq!(posting.accrued_total, d("10.95"));
    assert_eq!(posting.gross, d("10.95"));
    assert_eq!(posting.net, d("10.95"));
    assert_eq!(posting.withholding, Decimal::ZERO);
    assert!(posting.movement_id.is_some());

    // Paid into the balance as principal.
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36510.95"));

    // The new principal accrues from the day after posting (DR-13).
    let feb = accrue(&db, account, "2026-02-01").await;
    assert_eq!(feb.booked_balance, d("36510.95"));

    // Re-capitalising the same month is the rail: no double payment.
    let again = capitalise(&db, account, "2026-01-31").await.unwrap();
    match again {
        Some(p) => {
            assert!(!p.created, "the rail must mark the replay");
            assert_eq!(p.id, posting.id);
        }
        None => panic!("the existing posting must come back, marked not created"),
    }
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36510.95"));
}

// ---------------------------------------------------------------------------
// FR-608: capitalisation is monthly — on the last calendar day. A
// mid-month date is refused with a reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn capitalisation_is_month_end_only() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    accrue(&db, account, "2026-01-15").await;

    let err = capitalise(&db, account, "2026-01-15").await.unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("month") || msg.contains("last calendar day"),
        "the refusal should explain the cadence: {msg}"
    );
}

// ---------------------------------------------------------------------------
// DR-16 / FR-206: rounding happens exactly once — at capitalisation. The
// unrounded total and the paid figure are distinct.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rounding_happens_once_at_capitalisation() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.05", "2026-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "1000.00", "2026-01-01").await;
    for day in ["2026-01-15", "2026-01-16", "2026-01-17"] {
        accrue(&db, account, day).await;
    }
    // 3 × (1000 × 0.05 / 365) = 0.410958904… — genuinely unrounded.

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("January accrued something");
    assert_eq!(posting.gross, d("0.41"), "rounded exactly once, to pence");
    assert_ne!(posting.accrued_total, posting.gross, "the totals differ");
    assert!(posting.accrued_total > d("0.41") && posting.accrued_total < d("0.42"));

    // The movement pays the rounded figure.
    let amount: Decimal = sqlx::query_scalar("SELECT amount FROM movements WHERE id = $1")
        .bind(posting.movement_id.expect("a movement"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(amount, d("0.41"));
}

// ---------------------------------------------------------------------------
// FR-610: withholding tax is computed, deducted (only the net is paid in),
// reported and disclosed (posting record + audit detail).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn withholding_tax_is_computed_deducted_and_reported() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0.2").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    accrue(&db, account, "2026-01-31").await; // 3.65 accrued.

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("January accrued something");
    assert_eq!(posting.gross, d("3.65"));
    assert_eq!(posting.withholding_rate, d("0.2"));
    assert_eq!(posting.withholding, d("0.73"));
    assert_eq!(posting.net, d("2.92"), "only the net is paid in");

    let amount: Decimal = sqlx::query_scalar("SELECT amount FROM movements WHERE id = $1")
        .bind(posting.movement_id.expect("a movement"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(amount, d("2.92"));
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36502.92"));

    // Reported and disclosed: the audit detail carries the breakdown.
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'interest_capitalised' \
         AND entity_id = $1",
    )
    .bind(posting.id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(detail["withholding"], "0.73");
    assert_eq!(detail["net"], "2.92");
}

// ---------------------------------------------------------------------------
// FR-608 / FR-611: closing before capitalisation pays accrued interest —
// mid-month settlement, and no double-pay afterwards.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closing_before_capitalisation_pays_accrued_interest() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    for day in ["2026-01-10", "2026-01-11", "2026-01-12"] {
        accrue(&db, account, day).await;
    }

    let posting = interest::settle_accrued_on_closure(
        &db.pool,
        SettleRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-15"),
            actor: "closure-engine".into(),
        },
    )
    .await
    .unwrap()
    .expect("accrued interest is paid at closure");
    assert_eq!(posting.net, d("10.95"));
    assert_eq!(posting.period_end, date("2026-01-15"));
    assert_eq!(booked(&db, account, "2026-01-15").await, d("36510.95"));

    // Settling the same day again is the rail: the existing posting comes
    // back marked as a replay, and nothing is paid twice.
    let again = interest::settle_accrued_on_closure(
        &db.pool,
        SettleRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-15"),
            actor: "closure-engine".into(),
        },
    )
    .await
    .unwrap()
    .expect("the replay must come back");
    assert!(!again.created, "the rail must mark the replay");
    assert_eq!(again.id, posting.id);

    // The month-end capitalisation must not re-post settled accruals.
    assert!(
        capitalise(&db, account, "2026-01-31")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(booked(&db, account, "2026-01-15").await, d("36510.95"));
}

// ---------------------------------------------------------------------------
// FR-604: rate changes take effect from their effective date, applied
// pro rata within the period — each day accrues at the rate in force.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rate_change_applies_pro_rata_within_period() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", Some("2026-01-14"), "0").await;
    seed_terms(&db, "GBP", "0.073", "2026-01-15", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;

    let before = accrue(&db, account, "2026-01-14").await;
    assert_eq!(
        before.accrued_amount,
        d("3.65"),
        "old rate on the last old day"
    );
    let after = accrue(&db, account, "2026-01-15").await;
    assert_eq!(
        after.accrued_amount,
        d("7.30"),
        "new rate from its effective date"
    );

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("the period accrued");
    assert_eq!(posting.gross, d("10.95"), "the period capitalises pro rata");
}

// ---------------------------------------------------------------------------
// FR-611: last-day rate change — the new rate applies from the final day
// of the month; the month-end capitalisation covers the split.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn last_day_rate_change_takes_effect_that_day() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", Some("2026-01-30"), "0").await;
    seed_terms(&db, "GBP", "0.073", "2026-01-31", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;

    assert_eq!(
        accrue(&db, account, "2026-01-30").await.accrued_amount,
        d("3.65")
    );
    assert_eq!(
        accrue(&db, account, "2026-01-31").await.accrued_amount,
        d("7.30")
    );

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("the period accrued");
    assert_eq!(posting.gross, d("10.95"));
}

// ---------------------------------------------------------------------------
// FR-611: leap year — Feb 29th IS the month end in a leap year, and
// Feb 28th is not.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn leap_year_month_end_is_feb_29th() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2024-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2024-02-01").await;

    // Feb 28th is not the month end in a leap year.
    assert!(capitalise(&db, account, "2024-02-28").await.is_err());

    accrue(&db, account, "2024-02-29").await;
    let posting = capitalise(&db, account, "2024-02-29")
        .await
        .unwrap()
        .expect("February accrued");
    assert_eq!(posting.gross, d("3.65"));
}

// ---------------------------------------------------------------------------
// FR-611 / FR-612 boundary: zero and negative balances post nothing — no
// zero movements, no negative interest at launch.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn zero_and_negative_balances_post_nothing() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0").await;

    // Zero balance.
    let empty = open_savings(&db).await;
    accrue(&db, empty, "2026-01-31").await;
    assert!(
        capitalise(&db, empty, "2026-01-31")
            .await
            .unwrap()
            .is_none()
    );

    // Transient negative (over-reversal, US-002 mechanics).
    let neg = open_savings(&db).await;
    let m = fund(&db, neg, "100.00", "2026-01-01").await;
    deposits::reverse_deposit(
        &db.pool,
        deposits::ReverseRequest {
            movement_id: m,
            amount: Money::new(d("150.00"), Currency::Gbp).unwrap(),
            reason: "duplicate credit".into(),
            value_date: date("2026-01-15"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
    accrue(&db, neg, "2026-01-31").await;
    assert!(capitalise(&db, neg, "2026-01-31").await.unwrap().is_none());

    // No interest movements anywhere.
    let interest_movements: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM movements WHERE channel LIKE 'interest%'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(interest_movements, 0);
    assert_eq!(booked(&db, neg, "2026-01-31").await, d("-50.00"));
}

// ---------------------------------------------------------------------------
// FR-611: mid-period opening — the month-end capitalisation posts only
// what accrued since the money arrived.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mid_period_opening_capitalises_only_what_accrued() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    seed_terms(&db, "GBP", "0.0365", "2026-01-01", None, "0").await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-20").await;

    // Before the money arrived: nothing accrues.
    assert_eq!(
        accrue(&db, account, "2026-01-10").await.accrued_amount,
        Decimal::ZERO
    );
    assert_eq!(
        accrue(&db, account, "2026-01-31").await.accrued_amount,
        d("3.65")
    );

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .unwrap()
        .expect("January accrued");
    assert_eq!(posting.gross, d("3.65"));
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36503.65"));
}

// ---------------------------------------------------------------------------
// FR-608a: the advertised APY is derived from monthly capitalisation of a
// daily accrual — it exceeds the nominal rate, compounds more in a leap
// year, and is zero at a zero rate.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn advertised_apy_exceeds_nominal_and_compounds_monthly() {
    let apy = interest::advertised_apy(d("0.05"), 2026);
    assert!(
        apy > d("0.05"),
        "monthly capitalisation compounds above nominal: {apy}"
    );
    assert!(
        apy < d("0.052"),
        "sanity ceiling (~5.11% for 5% nominal): {apy}"
    );

    // 366 accrual days compound more than 365.
    let leap = interest::advertised_apy(d("0.05"), 2024);
    assert!(leap > apy, "leap year APY {leap} should exceed {apy}");

    assert_eq!(interest::advertised_apy(Decimal::ZERO, 2026), Decimal::ZERO);
    assert!(
        interest::advertised_apy(d("0.10"), 2026) > apy,
        "monotonic in rate"
    );
}
