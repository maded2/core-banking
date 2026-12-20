//! Acceptance tests for US-103 — Convert between my currencies with the
//! rate visible before I commit.
//!
//! Story criteria (user-stories.md):
//!  * The conversion shows rate, timestamp, spread, rounding and both
//!    resulting amounts before commitment (FR-205).
//!  * What happens when the quote is no longer valid at execution is
//!    defined and disclosed (FR-207).
//!  * Rounding is applied once, to the currency's minor unit, including
//!    zero-decimal JPY (FR-206, DR-16).
//!  * A refused conversion distinguishes "not convertible" from
//!    "insufficient funds" (FR-217).
//!  * Negotiable: the rate policy itself is Q-09 — the disclosure
//!    requirements hold regardless.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::Currency;
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Seed a CURRENT product (GBP, EUR, JPY) and open a funded account.
async fn setup(db: &TestDb) -> Uuid {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP','EUR','JPY'], '{}', '{}')",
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

    // Fund 1000 GBP, cleared.
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: corebank_backend::money::Money::new(d("1000.00"), Currency::Gbp).unwrap(),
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

    account
}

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

// ---------------------------------------------------------------------------
// FR-205: the quote exposes rate, timestamp, spread, rounding and both
// resulting amounts — and commits nothing by itself.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn quote_exposes_every_disclosure_component_before_commitment() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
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

    // Rate and spread are both disclosed.
    assert_eq!(quote.rate, d("1.1750"));
    assert_eq!(quote.spread, d("0.0150"));
    // Timestamps: quoted and expiring.
    assert!(quote.expires_at > quote.quoted_at);
    // Both resulting amounts: 100 GBP at rate 1.1750 minus spread 0.0150
    // = 1.1600 per GBP → 116.00 EUR.
    assert_eq!(quote.amount_from, d("100.00"));
    assert_eq!(quote.amount_to, d("116.00"));

    // Nothing has moved yet — the quote is a disclosure, not a commitment.
    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(gbp.booked, d("1000.00"));
    assert_eq!(eur.booked, d("0.00"));
}

// ---------------------------------------------------------------------------
// Executing the quote moves the money exactly as disclosed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn executing_the_quote_moves_money_exactly_as_disclosed() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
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

    let result = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            quote_id: quote.id,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(gbp.booked, d("900.00"));
    assert_eq!(eur.booked, d("116.00"));
    assert_eq!(result.amount_from, d("100.00"));
    assert_eq!(result.amount_to, d("116.00"));
}

// ---------------------------------------------------------------------------
// FR-207: an expired quote is refused at execution — defined behaviour,
// disclosed reason — and the customer can simply re-quote.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn expired_quote_is_refused_at_execution_with_a_reason() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 60,
            spread: d("0.0150"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE fx_quotes SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(quote.id)
        .execute(&db.pool)
        .await
        .unwrap();

    let err = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            quote_id: quote.id,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("expired") || msg.contains("no longer valid") || msg.contains("quote"),
        "refusal should explain the quote problem: {msg}"
    );

    // Nothing moved.
    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(gbp.booked, d("1000.00"));
}

// ---------------------------------------------------------------------------
// FR-206 / DR-16: rounding to the currency minor unit — zero-decimal JPY.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn jpy_conversion_rounds_to_zero_decimals() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "JPY", "190.4567").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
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

    // 100 × 190.4567 = 19045.67 → JPY has no minor unit: 19046 (half-up)
    // or 19045 — either is acceptable as long as it is a whole yen and
    // the quote discloses it.
    assert_eq!(
        quote.amount_to.scale(),
        0,
        "JPY amounts must carry no decimals, got {}",
        quote.amount_to
    );

    conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            quote_id: quote.id,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let jpy = deposits::balance_view(&db.pool, account, Currency::Jpy)
        .await
        .unwrap();
    assert_eq!(
        jpy.booked.scale(),
        0,
        "booked JPY must be whole yen, got {}",
        jpy.booked
    );
}

// ---------------------------------------------------------------------------
// FR-217: refusals distinguish "not convertible" from "insufficient funds".
// ---------------------------------------------------------------------------
#[tokio::test]
async fn refusal_distinguishes_not_convertible_from_insufficient_funds() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    // Not convertible: no rate exists for this pair.
    let err = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd, // no GBP→USD rate seeded
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0150"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let not_convertible = format!("{err}").to_lowercase();
    assert!(
        not_convertible.contains("convert")
            || not_convertible.contains("rate")
            || not_convertible.contains("usd"),
        "should name the convertibility problem: {not_convertible}"
    );

    // Insufficient funds: a valid pair, but more than the balance.
    let err = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("5000.00"), // only 1000 available
            ttl_seconds: 300,
            spread: d("0.0150"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let insufficient = format!("{err}").to_lowercase();
    assert!(
        insufficient.contains("insufficient")
            || insufficient.contains("available")
            || insufficient.contains("balance"),
        "should name the funds problem: {insufficient}"
    );

    // The two refusals are distinguishable — different reasons, not one
    // generic error (FR-217).
    assert_ne!(not_convertible, insufficient);
}

// ---------------------------------------------------------------------------
// FR-901: the conversion is audited — who converted, what, when.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn conversion_is_audited() {
    let db = TestDb::new().await;
    let account = setup(&db).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: account,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("50.00"),
            ttl_seconds: 300,
            spread: d("0.0150"),
            actor: "customer-app-9".into(),
        },
    )
    .await
    .unwrap();

    conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            quote_id: quote.id,
            actor: "customer-app-9".into(),
        },
    )
    .await
    .unwrap();

    let entries: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log WHERE action = 'conversion_executed'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(entries, 1);
}
