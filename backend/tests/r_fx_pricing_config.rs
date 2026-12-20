//! R10 — tenant-configured FX pricing (spread/TTL bounds).
//!
//! ATDD RED phase. User story: "As a bank, I want the conversion spread and
//! quote TTL to be tenant-configured with bounds, so a caller cannot give
//! themselves a zero margin or a 24h locked rate."
//!
//! GIVEN a tenant FX pricing config (min spread, max TTL)
//! WHEN a quote is requested with an out-of-range spread or TTL
//! THEN it is refused; when no config row exists the previous behaviour holds.

mod common;

use common::{TestDb, d};
use corebank_backend::money::Currency;
use corebank_backend::service::conversion::{self, QuoteRequest};

async fn seed_fx(db: &TestDb) -> uuid::Uuid {
    db.seed_product("CURRENT", &["GBP", "USD"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    sqlx::query(
        "INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) \
         VALUES ('platform', 'GBP', 'USD', 1.25)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    acct
}

#[tokio::test]
async fn quote_spread_and_ttl_are_bounded_by_tenant_pricing_config() {
    let db = TestDb::new().await;
    let acct = seed_fx(&db).await;

    // No config row yet: the request values are honoured (legacy behaviour).
    let baseline = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd,
            amount_from: d("100.00"),
            ttl_seconds: 600,
            spread: d("0.01"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(baseline.is_ok(), "no config row keeps legacy behaviour");

    // Configure bounds: spread must be >= 0.02, ttl <= 900.
    sqlx::query(
        "INSERT INTO fx_pricing_policies (tenant_key, min_spread, max_ttl_seconds, actor) \
         VALUES ('platform', 0.02, 900, 'treasury')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let zero_spread = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd,
            amount_from: d("100.00"),
            ttl_seconds: 600,
            spread: d("0.00"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        zero_spread.is_err(),
        "a spread below the configured minimum must be refused"
    );

    let long_ttl = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd,
            amount_from: d("100.00"),
            ttl_seconds: 86_400,
            spread: d("0.02"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        long_ttl.is_err(),
        "a TTL beyond the configured maximum must be refused"
    );

    let ok = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Usd,
            amount_from: d("100.00"),
            ttl_seconds: 900,
            spread: d("0.02"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(ok.is_ok(), "in-range request succeeds: {ok:?}");
}
