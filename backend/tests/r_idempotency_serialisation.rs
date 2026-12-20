//! R1 — concurrent idempotency serialisation (ATDD RED phase).
//!
//! User story: "As a payments operations engineer, I want concurrent requests
//! carrying the same idempotency key to execute exactly once so a client
//! retry can never double-move money."
//!
//! Acceptance criteria (all must fail on today's code):
//!  1. Concurrent `submit_payment` with one key → one payment, one reservation
//!     movement, identical PaymentSubmission, no Error::Db.
//!  2. Concurrent `execute_conversion` with one key → one conversion pair,
//!     identical ConversionResult, no Error::Db.
//!  3. Concurrent `transfer` with one key → one transfer pair, identical
//!     TransferResult, no Error::Db.

mod common;

use std::sync::Arc;

use common::{TestDb, d, date};
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

async fn seed_gbp_payment_rail(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed'), ('fps', 'RJCT', 'failed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn add_benef(db: &TestDb, account_id: uuid::Uuid) -> uuid::Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id,
            name: "Vendor Co".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "20-00-00", "account": "11112222"}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id
}

fn assert_not_db_error<T: std::fmt::Debug>(r: &Result<T, Error>, what: &str) {
    if let Err(e) = r {
        assert!(
            !matches!(e, Error::Db(_)),
            "{what}: concurrent duplicate surfaced a raw database error: {e:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_payment_submissions_execute_once_and_replay() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = add_benef(&db, acct).await;

    db.warm_connections(6).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            payments::submit_payment(
                &pool,
                SubmitPaymentRequest {
                    account_id: acct,
                    beneficiary_id: benef,
                    currency: "GBP".into(),
                    amount: d("100.00"),
                    reference: Some("SAME-KEY".into()),
                    instant_requested: false,
                    accept_post_funding: false,
                    idempotency_key: "same-payment-key".into(),
                    actor: "customer".into(),
                },
            )
            .await
        }));
    }
    let mut results = Vec::new();
    for h in tasks {
        results.push(h.await.unwrap());
    }
    for r in &results {
        assert_not_db_error(r, "submit_payment");
    }
    let ids: Vec<uuid::Uuid> = results
        .iter()
        .map(|r| r.as_ref().expect("all three must succeed").payment_id)
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "exactly one payment must be created; got {ids:?}"
    );

    let payments: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM payments")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let reservations: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE channel = 'payment-reservation'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(payments, 1, "one payment row");
    assert_eq!(reservations, 1, "one reservation movement");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_conversion_executions_execute_once_and_replay() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP", "USD"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    sqlx::query("INSERT INTO fx_rates (tenant_key, from_ccy, to_ccy, rate) VALUES ('platform', 'GBP', 'USD', 1.25)")
        .execute(&db.pool)
        .await
        .unwrap();

    let quote = conversion::quote_conversion(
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
    .await
    .unwrap();

    db.warm_connections(6).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        let quote_id = quote.id;
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            conversion::execute_conversion(
                &pool,
                ExecuteRequest {
                    quote_id,
                    idempotency_key: "same-conversion-key".into(),
                    actor: "customer".into(),
                },
            )
            .await
        }));
    }
    let mut results = Vec::new();
    for h in tasks {
        results.push(h.await.unwrap());
    }
    for r in &results {
        assert_not_db_error(r, "execute_conversion");
    }
    let ids: Vec<uuid::Uuid> = results
        .iter()
        .map(|r| {
            r.as_ref()
                .expect("all three must succeed")
                .debit_movement_id
        })
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "exactly one conversion must be executed; got {ids:?}"
    );

    let conversions: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM movements WHERE channel = 'conversion'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(conversions, 2, "one debit+credit conversion pair");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_transfers_execute_once_and_replay() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let from = db.open_account("CURRENT").await;
    let to = db.open_account("CURRENT").await;
    db.fund_cleared(from, Currency::Gbp, "1000.00").await;

    db.warm_connections(6).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            transfers::transfer(
                &pool,
                TransferRequest {
                    from_account: from,
                    to_account: to,
                    money: Money::new(d("100.00"), Currency::Gbp).unwrap(),
                    reference: Some("SAME-XFER".into()),
                    idempotency_key: "same-transfer-key".into(),
                    value_date: date("2026-01-15"),
                    actor: "customer".into(),
                },
            )
            .await
        }));
    }
    let mut results = Vec::new();
    for h in tasks {
        results.push(h.await.unwrap());
    }
    for r in &results {
        assert_not_db_error(r, "transfer");
    }
    let ids: Vec<uuid::Uuid> = results
        .iter()
        .map(|r| {
            r.as_ref()
                .expect("all three must succeed")
                .debit_movement_id
        })
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "exactly one transfer must be executed; got {ids:?}"
    );

    let legs: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE ownership_class IS NOT NULL",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(legs, 2, "one debit+credit transfer pair");
}
