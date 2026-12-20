//! Acceptance tests for US-404 — Rates, tiers and conditions are
//! configurable.
//!
//! Story criteria (user-stories.md):
//!  * Tiered rates with defined marginal vs whole-balance behaviour
//!    (FR-605).
//!  * Minimum-balance conditions, per currency (FR-606).
//!  * Promotional rates with automatic reversion (FR-615).
//!  * Configuration is effective-dated and never retroactive to
//!    calculated interest, fees or issued statements (FR-1002).
//!
//! Notes:
//!  * Negotiable: rate type and notice (fixed/floating/discretionary) is
//!    Q-20 — fixed rates are what this story implements.
//!  * Tenant scoping (FR-1008, DR-07): the tenant dimension lands with
//!    US-901 (Epic 9), which scopes these effective-dated parameters per
//!    tenant — the story map sequences tenant configuration on top of
//!    the parameters this story creates ("tenant configuration assumes
//!    product parameters exist to configure").

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::statements;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb, code: &str) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, true, ARRAY['GBP','EUR'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_terms(
    db: &TestDb,
    product: &str,
    currency: &str,
    rate: &str,
    from: &str,
    to: Option<&str>,
    tier_mode: &str,
    tiers: serde_json::Value,
    min_balance: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, tier_mode, tiers, \
         min_balance, effective_from, effective_to) \
         VALUES ($1, $2, $3, $4, 'act_365_fixed', 'monthly', 0, $5, $6, $7, $8, $9)",
    )
    .bind(Uuid::now_v7())
    .bind(product)
    .bind(currency)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(tier_mode)
    .bind(&tiers)
    .bind(min_balance.map(|s| Decimal::from_str_exact(s).unwrap()))
    .bind(date(from))
    .bind(to.map(date))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_flat(
    db: &TestDb,
    product: &str,
    currency: &str,
    rate: &str,
    from: &str,
    to: Option<&str>,
) {
    seed_terms(
        db,
        product,
        currency,
        rate,
        from,
        to,
        "flat",
        serde_json::json!([]),
        None,
    )
    .await;
}

async fn open_savings(db: &TestDb, product: &str) -> Uuid {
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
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

const TWO_BANDS: &str =
    r#"[{"up_to": "10000.00", "rate": "0.03650000"}, {"up_to": null, "rate": "0.01000000"}]"#;

fn bands(v: &str) -> serde_json::Value {
    serde_json::from_str(v).unwrap()
}

// ---------------------------------------------------------------------------
// FR-605: marginal tiering — each band's rate applies to the portion of
// the balance within that band.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn marginal_tiers_apply_each_band_to_its_portion() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms(
        &db,
        "SAVINGS",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "marginal",
        bands(TWO_BANDS),
        None,
    )
    .await;
    let account = open_savings(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "17300.00").await;

    let a = accrue(&db, account, Currency::Gbp, "2026-01-31").await;
    // 10000 × 0.0365 + 7300 × 0.01 = 365 + 73 = 438 → 438/365 = 1.20.
    assert_eq!(a.accrued_amount, d("1.20"));
    assert_eq!(a.tier_detail["mode"], "marginal");
    let applied = a.tier_detail["bands"].as_array().unwrap();
    assert_eq!(applied.len(), 2);
    assert_eq!(
        applied[0]["portion"]
            .as_str()
            .unwrap()
            .parse::<Decimal>()
            .unwrap(),
        d("10000.00")
    );
    assert_eq!(
        applied[1]["portion"]
            .as_str()
            .unwrap()
            .parse::<Decimal>()
            .unwrap(),
        d("7300.00")
    );
    // The stored rate is the effective weighted rate.
    assert_eq!(a.annual_rate, d("0.02531792"));
}

// ---------------------------------------------------------------------------
// FR-605: whole-balance tiering — the matched band's rate applies to the
// ENTIRE balance.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn whole_balance_tiers_apply_the_matched_band_to_everything() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms(
        &db,
        "SAVINGS",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "whole_balance",
        bands(TWO_BANDS),
        None,
    )
    .await;

    // In the first band: 7300 × 0.0365 = 266.45 → /365 = 0.73.
    let low = open_savings(&db, "SAVINGS").await;
    fund(&db, low, Currency::Gbp, "7300.00").await;
    let a_low = accrue(&db, low, Currency::Gbp, "2026-01-31").await;
    assert_eq!(a_low.accrued_amount, d("0.73"));
    assert_eq!(a_low.tier_detail["mode"], "whole_balance");

    // Above the threshold: the unbounded band's rate on the whole balance:
    // 14600 × 0.01 = 146 → /365 = 0.40.
    let high = open_savings(&db, "SAVINGS").await;
    fund(&db, high, Currency::Gbp, "14600.00").await;
    let a_high = accrue(&db, high, Currency::Gbp, "2026-01-31").await;
    assert_eq!(a_high.accrued_amount, d("0.40"));
    assert_eq!(
        a_high.tier_detail["band_rate"]
            .as_str()
            .unwrap()
            .parse::<Decimal>()
            .unwrap(),
        d("0.01")
    );
}

// ---------------------------------------------------------------------------
// FR-606: minimum-balance conditions are per currency — below the
// threshold nothing accrues (and the record says why); another currency's
// account is unaffected.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn minimum_balance_conditions_are_per_currency() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms(
        &db,
        "SAVINGS",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "flat",
        serde_json::json!([]),
        Some("10000.00"),
    )
    .await;
    // EUR carries no minimum condition.
    seed_flat(&db, "SAVINGS", "EUR", "0.0365", "2026-01-01", None).await;

    // Below the minimum: suppressed, and the record says why.
    let low = open_savings(&db, "SAVINGS").await;
    fund(&db, low, Currency::Gbp, "5000.00").await;
    let a_low = accrue(&db, low, Currency::Gbp, "2026-01-31").await;
    assert_eq!(a_low.accrued_amount, Decimal::ZERO);
    let why = a_low.suppressed.expect("suppression must be recorded");
    assert!(
        why.to_lowercase().contains("minimum-balance") || why.to_lowercase().contains("below"),
        "the record must explain the suppression: {why}"
    );
    assert_eq!(a_low.booked_balance, d("5000.00"));

    // At or above: normal accrual (15000 × 0.0365 / 365 = 1.50).
    let high = open_savings(&db, "SAVINGS").await;
    fund(&db, high, Currency::Gbp, "15000.00").await;
    let a_high = accrue(&db, high, Currency::Gbp, "2026-01-31").await;
    assert_eq!(a_high.accrued_amount, d("1.50"));
    assert!(a_high.suppressed.is_none());

    // The GBP condition never touches EUR (5000 × 0.0365 / 365 = 0.50).
    let eur = open_savings(&db, "SAVINGS").await;
    fund(&db, eur, Currency::Eur, "5000.00").await;
    let a_eur = accrue(&db, eur, Currency::Eur, "2026-01-31").await;
    assert_eq!(a_eur.accrued_amount, d("0.50"));
    assert!(a_eur.suppressed.is_none());
}

// ---------------------------------------------------------------------------
// FR-615: a promotional rate applies within its window and reverts
// automatically when the window closes.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn promotional_rate_reverts_automatically_after_its_window() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_flat(&db, "SAVINGS", "GBP", "0.0365", "2026-01-01", None).await;
    seed_flat(
        &db,
        "SAVINGS",
        "GBP",
        "0.073",
        "2026-02-01",
        Some("2026-02-28"),
    )
    .await;
    let account = open_savings(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00").await;

    // Before the window: the base rate (3.65).
    assert_eq!(
        accrue(&db, account, Currency::Gbp, "2026-01-15")
            .await
            .accrued_amount,
        d("3.65")
    );
    // Inside the window: the promotional rate (7.30).
    assert_eq!(
        accrue(&db, account, Currency::Gbp, "2026-02-14")
            .await
            .accrued_amount,
        d("7.30")
    );
    assert_eq!(
        accrue(&db, account, Currency::Gbp, "2026-02-28")
            .await
            .accrued_amount,
        d("7.30")
    );
    // After the window: automatic reversion (3.65).
    assert_eq!(
        accrue(&db, account, Currency::Gbp, "2026-03-05")
            .await
            .accrued_amount,
        d("3.65")
    );
}

// ---------------------------------------------------------------------------
// FR-1002: configuration changes are new effective-dated rows — never
// retroactive to calculated interest, and the old rows are uneditable.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn configuration_changes_are_never_retroactive() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_flat(&db, "SAVINGS", "GBP", "0.0365", "2026-01-01", None).await;
    let account = open_savings(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "36500.00").await;
    let a15 = accrue(&db, account, Currency::Gbp, "2026-01-15").await;
    assert_eq!(a15.accrued_amount, d("3.65"));

    // Editing a terms row is refused — configuration history is append-only.
    let upd = sqlx::query("UPDATE interest_terms SET annual_rate = 0.073")
        .execute(&db.pool)
        .await;
    assert!(upd.is_err(), "terms rows must be immutable");

    // A change is a new effective-dated row.
    seed_flat(&db, "SAVINGS", "GBP", "0.073", "2026-02-01", None).await;

    // The past is untouched.
    let row =
        sqlx::query("SELECT annual_rate, accrued_amount FROM interest_accruals WHERE id = $1")
            .bind(a15.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        row.try_get::<Decimal, _>("annual_rate").unwrap(),
        d("0.0365")
    );
    assert_eq!(
        row.try_get::<Decimal, _>("accrued_amount").unwrap(),
        d("3.65")
    );
    let as_of_jan =
        interest::accrued_interest(&db.pool, account, Currency::Gbp, date("2026-01-31"))
            .await
            .unwrap();
    assert_eq!(as_of_jan, d("3.65"));
    // …and the statement tells the same story.
    let snap = statements::balance_as_of(&db.pool, account, Currency::Gbp, date("2026-01-31"))
        .await
        .unwrap();
    assert_eq!(snap.accrued_interest, d("3.65"));

    // Prospectively, the new rate applies (7.30).
    assert_eq!(
        accrue(&db, account, Currency::Gbp, "2026-02-01")
            .await
            .accrued_amount,
        d("7.30")
    );
}

// ---------------------------------------------------------------------------
// FR-616: tier configuration is a parameter — malformed configuration is
// refused loudly, never silently guessed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn malformed_tier_configuration_is_refused() {
    let db = TestDb::new().await;

    // Empty bands in a tiered mode.
    seed_product(&db, "TIER_EMPTY").await;
    seed_terms(
        &db,
        "TIER_EMPTY",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "marginal",
        serde_json::json!([]),
        None,
    )
    .await;
    let e = open_savings(&db, "TIER_EMPTY").await;
    fund(&db, e, Currency::Gbp, "17300.00").await;
    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: e,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("band")
            || format!("{err}").to_lowercase().contains("tier"),
        "names the problem: {err}"
    );

    // A bounded top band: balances above it have no rate.
    seed_product(&db, "TIER_BOUNDED").await;
    seed_terms(
        &db,
        "TIER_BOUNDED",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "marginal",
        bands(r#"[{"up_to": "5000.00", "rate": "0.05000000"}]"#),
        None,
    )
    .await;
    let b = open_savings(&db, "TIER_BOUNDED").await;
    fund(&db, b, Currency::Gbp, "17300.00").await;
    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: b,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("unbounded")
            || format!("{err}").to_lowercase().contains("band"),
        "names the problem: {err}"
    );

    // A negative rate.
    seed_product(&db, "TIER_NEG").await;
    seed_terms(
        &db,
        "TIER_NEG",
        "GBP",
        "0.0365",
        "2026-01-01",
        None,
        "whole_balance",
        bands(r#"[{"up_to": null, "rate": "-0.01000000"}]"#),
        None,
    )
    .await;
    let n = open_savings(&db, "TIER_NEG").await;
    fund(&db, n, Currency::Gbp, "1000.00").await;
    assert!(
        interest::accrue_day(
            &db.pool,
            AccrualRequest {
                account_id: n,
                currency: Currency::Gbp,
                on_date: date("2026-01-31")
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// WS 2.2 item 1 — the ascending-band rail was dead code: `prev` was
// assigned only inside the branch that required it to already be set, so
// it never was, and "tier bands must ascend by threshold" never fired.
// Descending bands, a second unbounded band, and any bounded band after
// the unbounded one are all refused loudly (FR-616).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tier_bands_must_ascend_and_unbounded_must_be_last() {
    let db = TestDb::new().await;

    // Descending thresholds.
    seed_product(&db, "TIER_DESC").await;
    seed_terms(
        &db, "TIER_DESC", "GBP", "0.0365", "2026-01-01", None, "marginal",
        bands(r#"[{"up_to": "10000.00", "rate": "0.05000000"}, {"up_to": "5000.00", "rate": "0.03000000"}, {"up_to": null, "rate": "0.01000000"}]"#),
        None,
    )
    .await;
    let a = open_savings(&db, "TIER_DESC").await;
    fund(&db, a, Currency::Gbp, "17300.00").await;
    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: a,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("ascend"),
        "names the ascending rail: {err}"
    );

    // Two unbounded bands — only the last band may be unbounded.
    seed_product(&db, "TIER_DBL").await;
    seed_terms(
        &db, "TIER_DBL", "GBP", "0.0365", "2026-01-01", None, "marginal",
        bands(r#"[{"up_to": null, "rate": "0.05000000"}, {"up_to": null, "rate": "0.03000000"}, {"up_to": null, "rate": "0.01000000"}]"#),
        None,
    )
    .await;
    let b = open_savings(&db, "TIER_DBL").await;
    fund(&db, b, Currency::Gbp, "17300.00").await;
    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: b,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("unbounded"),
        "names the unbounded rail: {err}"
    );

    // A bounded band after the unbounded one can never be reached.
    seed_product(&db, "TIER_THEN").await;
    seed_terms(
        &db, "TIER_THEN", "GBP", "0.0365", "2026-01-01", None, "marginal",
        bands(r#"[{"up_to": null, "rate": "0.05000000"}, {"up_to": "5000.00", "rate": "0.03000000"}, {"up_to": null, "rate": "0.01000000"}]"#),
        None,
    )
    .await;
    let c = open_savings(&db, "TIER_THEN").await;
    fund(&db, c, Currency::Gbp, "17300.00").await;
    let err = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: c,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("unbounded"),
        "names the unreachable band: {err}"
    );
}
