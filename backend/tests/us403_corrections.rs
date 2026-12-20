//! Acceptance tests for US-403 — Interest can be corrected without
//! rewriting history.
//!
//! Story criteria (user-stories.md):
//!  * Accrual is restatable through an explicit, auditable adjustment
//!    (FR-603).
//!  * Interest postings are reversible through an auditable adjustment
//!    (FR-613).
//!  * DoD (FR-616): conventions stay effective-dated parameters (they live
//!    in interest_terms, US-401) — nothing here hard-codes one.
//!
//! Negotiable: the restatement window is Q-22 ("none / current period /
//! any period via adjustment"; at least the longest dispute window).
//! This story implements **any period via adjustment** — the most
//! permissive option, which satisfies the requirement under any Q-22
//! answer. Tightening it later is a policy change, not a structural one.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{
    self, AccrualRequest, CapitaliseRequest, RestateRequest, ReversePostingRequest,
};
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
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', 0.0365, 'act_365_fixed', 'monthly', 0, '2026-01-01')",
    )
    .bind(Uuid::now_v7())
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

async fn fund(db: &TestDb, account: Uuid, amount: &str, value: &str) {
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

async fn accrued(db: &TestDb, account: Uuid, as_of: &str) -> Decimal {
    interest::accrued_interest(&db.pool, account, Currency::Gbp, date(as_of))
        .await
        .unwrap()
}

async fn booked(db: &TestDb, account: Uuid, on: &str) -> Decimal {
    statements::balance_as_of(&db.pool, account, Currency::Gbp, date(on))
        .await
        .unwrap()
        .booked
}

async fn capitalise(db: &TestDb, account: Uuid, period_end: &str) -> Option<interest::Posting> {
    interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: account,
            currency: Currency::Gbp,
            period_end: date(period_end),
            actor: "engine".into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-603: restating an accrual is an explicit, auditable adjustment. The
// original record is never edited — what the customer was told stands,
// and the correction is a new record beside it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn restating_an_accrual_is_explicit_auditable_and_never_edits_history() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    let a15 = accrue(&db, account, "2026-01-15").await;
    accrue(&db, account, "2026-01-16").await;
    assert_eq!(accrued(&db, account, "2026-01-16").await, d("7.30"));

    let adjustment = interest::restate_accrual(
        &db.pool,
        RestateRequest {
            account_id: account,
            currency: Currency::Gbp,
            target_accrual_id: a15.id,
            delta: d("-1.00"),
            reason: "rate misapplied on that day".into(),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();

    // The correction is attributed to the accrual's business day.
    assert_eq!(accrued(&db, account, "2026-01-14").await, Decimal::ZERO);
    assert_eq!(accrued(&db, account, "2026-01-16").await, d("6.30"));

    // The statement view tells the same story — one truth.
    let snap = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-16"))
        .await
        .unwrap();
    assert_eq!(snap.accrued_interest, d("6.30"));

    // The original accrual is untouched.
    let original: Decimal =
        sqlx::query_scalar("SELECT accrued_amount FROM interest_accruals WHERE id = $1")
            .bind(a15.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(original, d("3.65"));

    // The adjustment is explicit: kind, target, signed delta, day, who, why.
    let row = sqlx::query(
        "SELECT kind, target_id, delta, effective_date, reason, actor \
         FROM interest_adjustments WHERE id = $1",
    )
    .bind(adjustment)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        row.try_get::<String, _>("kind").unwrap(),
        "accrual_restatement"
    );
    assert_eq!(row.try_get::<Uuid, _>("target_id").unwrap(), a15.id);
    assert_eq!(row.try_get::<Decimal, _>("delta").unwrap(), d("-1.00"));
    assert_eq!(
        row.try_get::<NaiveDate, _>("effective_date").unwrap(),
        date("2026-01-15")
    );
    assert_eq!(row.try_get::<String, _>("actor").unwrap(), "ops-1");

    // …and audited.
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log WHERE action = 'accrual_rested'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

// ---------------------------------------------------------------------------
// FR-613: a posting is reversed through an auditable adjustment — the
// money comes back out, the posting history is never rewritten.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_posting_is_reversed_through_an_audited_adjustment() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    accrue(&db, account, "2026-01-31").await;
    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .expect("January accrued");
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36503.65"));

    let rev = interest::reverse_posting(
        &db.pool,
        ReversePostingRequest {
            posting_id: posting.id,
            value_date: date("2026-02-01"),
            reason: "capitalised on a closed account".into(),
            actor: "ops-2".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rev.amount, d("3.65"));

    // Exactly what was paid in comes back out.
    assert_eq!(booked(&db, account, "2026-02-01").await, d("36500.00"));

    // The posting record is never edited.
    let row = sqlx::query("SELECT gross, net FROM interest_postings WHERE id = $1")
        .bind(posting.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.try_get::<Decimal, _>("gross").unwrap(), d("3.65"));
    assert_eq!(row.try_get::<Decimal, _>("net").unwrap(), d("3.65"));

    // The reversal is recorded and audited.
    let kind: String = sqlx::query_scalar("SELECT kind FROM interest_adjustments WHERE id = $1")
        .bind(rev.adjustment_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kind, "posting_reversal");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'interest_posting_reversed'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

// ---------------------------------------------------------------------------
// The rail: a posting cannot be reversed twice — the second reversal
// would pay twice.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_posting_cannot_be_reversed_twice() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    accrue(&db, account, "2026-01-31").await;
    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .expect("January accrued");

    let req = || ReversePostingRequest {
        posting_id: posting.id,
        value_date: date("2026-02-01"),
        reason: "wrong period".into(),
        actor: "ops-2".into(),
    };
    interest::reverse_posting(&db.pool, req()).await.unwrap();

    let err = interest::reverse_posting(&db.pool, req())
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(msg.contains("already"), "names the rail: {msg}");
    assert_eq!(booked(&db, account, "2026-02-01").await, d("36500.00"));
}

// ---------------------------------------------------------------------------
// FR-603 end-to-end: the restated figure — not the original — is what
// capitalisation pays.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn restatements_flow_into_capitalisation() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    let account = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    let a15 = accrue(&db, account, "2026-01-15").await;
    accrue(&db, account, "2026-01-16").await;

    interest::restate_accrual(
        &db.pool,
        RestateRequest {
            account_id: account,
            currency: Currency::Gbp,
            target_accrual_id: a15.id,
            delta: d("-1.00"),
            reason: "back-valued movement mis-booked".into(),
            actor: "ops-1".into(),
        },
    )
    .await
    .unwrap();

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .expect("January accrued");
    assert_eq!(posting.accrued_total, d("6.30"));
    assert_eq!(posting.gross, d("6.30"));
    assert_eq!(posting.net, d("6.30"));
    assert_eq!(booked(&db, account, "2026-01-31").await, d("36506.30"));
}

// ---------------------------------------------------------------------------
// Corrections validate their targets — never a silent wrong-account or
// no-op adjustment.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn corrections_validate_their_targets() {
    let db = TestDb::new().await;
    seed_savings(&db).await;
    let account = open_savings(&db).await;
    let other = open_savings(&db).await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    let a15 = accrue(&db, account, "2026-01-15").await;
    // An accrual on another account (zero balance still records the day).
    accrue(&db, other, "2026-01-15").await;
    let other_accrual: Uuid = sqlx::query_scalar(
        "SELECT id FROM interest_accruals WHERE account_id = $1 AND accrual_date = '2026-01-15'",
    )
    .bind(other)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let restate = |target: Uuid, delta: &str, reason: &str| RestateRequest {
        account_id: account,
        currency: Currency::Gbp,
        target_accrual_id: target,
        delta: d(delta),
        reason: reason.into(),
        actor: "ops-1".into(),
    };

    // Unknown target.
    assert!(
        interest::restate_accrual(&db.pool, restate(Uuid::now_v7(), "-1.00", "oops"))
            .await
            .is_err()
    );
    // Another account's accrual.
    assert!(
        interest::restate_accrual(&db.pool, restate(other_accrual, "-1.00", "oops"))
            .await
            .is_err()
    );
    // A no-op adjustment.
    assert!(
        interest::restate_accrual(&db.pool, restate(a15.id, "0", "oops"))
            .await
            .is_err()
    );
    // An empty reason.
    assert!(
        interest::restate_accrual(&db.pool, restate(a15.id, "-1.00", "   "))
            .await
            .is_err()
    );

    // Reversing an unknown posting.
    let err = interest::reverse_posting(
        &db.pool,
        ReversePostingRequest {
            posting_id: Uuid::now_v7(),
            value_date: date("2026-02-01"),
            reason: "oops".into(),
            actor: "ops-2".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, corebank_backend::error::Error::NotFound(_)));

    // The valid target was untouched by the failed attempts.
    assert_eq!(accrued(&db, account, "2026-01-16").await, d("3.65"));
}
