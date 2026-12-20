//! WS 2.4 item 3 — funding reserve/decrement/restore (FR-422 / DR-18).
//!
//! The funding gate is a fast refusal; the reservation is the guarantee.
//! submit_payment decrements `funding_positions.available` atomically
//! inside the submit transaction, so concurrent submissions cannot
//! overcommit the confirmed position; the position is restored when the
//! payment fails before settlement (funding failure or scheme failure),
//! consumed when it settles, and never touched when submission ran on
//! explicit post-funding acceptance.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Product + payment configuration (fees 5 + 3 + 2 = 10.00 per payment).
async fn seed_env(db: &TestDb) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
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
}

/// A fresh account (1000.00 GBP cleared) with its own beneficiary — the
/// race is on the shared per-currency funding position, never on one
/// account.
async fn make_actor(db: &TestDb) -> (Uuid, Uuid) {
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
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    (account, b.id)
}

async fn seed_funding(db: &TestDb, confirmed: bool, available: &str) {
    sqlx::query(
        "INSERT INTO funding_positions (currency, route_confirmed, partner, available) \
         VALUES ('GBP', $1, 'Test Correspondent', $2)",
    )
    .bind(confirmed)
    .bind(d(available))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn funding_available(db: &TestDb) -> Decimal {
    sqlx::query_scalar("SELECT available FROM funding_positions WHERE currency = 'GBP'")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn submit_from(
    pool: &sqlx::PgPool,
    account: Uuid,
    beneficiary: Uuid,
    amount: &str,
    post_funding: bool,
) -> payments::PaymentSubmission {
    payments::submit_payment(
        pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d(amount),
            reference: None,
            instant_requested: false,
            accept_post_funding: post_funding,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// WS 2.4: the reservation, not the gate, is the guarantee. Three
// concurrent submissions race on one confirmed position — the conditional
// decrement inside each transaction serialises them, so the position can
// never be overcommitted.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_submissions_cannot_overcommit_the_funding_position() {
    let db = TestDb::new().await;
    seed_env(&db).await;
    seed_funding(&db, true, "1000.00").await;

    for round in 0..3 {
        // Fresh position and fresh actors each round.
        sqlx::query("UPDATE funding_positions SET available = 1000.00 WHERE currency = 'GBP'")
            .execute(&db.pool)
            .await
            .unwrap();
        let actors = vec![
            make_actor(&db).await,
            make_actor(&db).await,
            make_actor(&db).await,
        ];

        let ready = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for (account, beneficiary) in actors {
            let pool = db.pool.clone();
            let ready = ready.clone();
            handles.push(tokio::spawn(async move {
                // Userspace barrier: every actor starts at the same instant,
                // so the race window opens honestly (std atomics + yield —
                // no extra tokio features).
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                payments::submit_payment(
                    &pool,
                    SubmitPaymentRequest {
                        idempotency_key: Uuid::now_v7().to_string(),
                        account_id: account,
                        beneficiary_id: beneficiary,
                        currency: "GBP".into(),
                        amount: d("600.00"),
                        reference: None,
                        instant_requested: false,
                        accept_post_funding: false,
                        actor: "customer-app".into(),
                    },
                )
                .await
                .is_ok()
            }));
        }
        let mut oks = 0;
        for h in handles {
            if h.await.unwrap() {
                oks += 1;
            }
        }
        assert_eq!(
            oks, 1,
            "round {round}: exactly one submission may claim the confirmed position"
        );
        assert_eq!(
            funding_available(&db).await,
            d("390.00"),
            "round {round}: the claim decremented the position by amount + fees"
        );
    }
}

// ---------------------------------------------------------------------------
// FR-422 / DR-18: the reservation is taken at acceptance and restored
// when funding fails before settlement — the position never left.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn confirmed_funding_is_reserved_at_acceptance_and_restored_on_failure() {
    let db = TestDb::new().await;
    seed_env(&db).await;
    seed_funding(&db, true, "1000.00").await;
    let (a, b) = make_actor(&db).await;

    let sub = submit_from(&db.pool, a, b, "100.00", false).await;
    assert_eq!(
        funding_available(&db).await,
        d("890.00"),
        "amount + fees are reserved at acceptance"
    );

    payments::fail_payment_for_funding(
        &db.pool,
        sub.payment_id,
        "the partner could not confirm the transfer",
        "treasury-ops",
    )
    .await
    .unwrap();
    assert_eq!(
        funding_available(&db).await,
        d("1000.00"),
        "the position is restored when funding fails before settlement"
    );
}

// ---------------------------------------------------------------------------
// Scheme failure before settlement restores the position too (TR-22
// release, funding side) — and the state machine is untouched.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scheme_failure_restores_the_reserved_position() {
    let db = TestDb::new().await;
    seed_env(&db).await;
    seed_funding(&db, true, "1000.00").await;
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'RJCT', 'failed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (a, b) = make_actor(&db).await;

    let sub = submit_from(&db.pool, a, b, "100.00", false).await;
    assert_eq!(
        funding_available(&db).await,
        d("890.00"),
        "reserved at acceptance"
    );

    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: Utc::now(),
            reason: Some("the receiving bank rejected the payment".into()),
        },
    )
    .await
    .unwrap();

    assert_eq!(
        funding_available(&db).await,
        d("1000.00"),
        "scheme failure restores the position"
    );
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(status.state, "failed");
}

// ---------------------------------------------------------------------------
// Post-funding acceptance reserves nothing — there is no confirmed
// position to take — and restores nothing on failure.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn post_funding_acceptance_reserves_nothing_and_restores_nothing() {
    let db = TestDb::new().await;
    seed_env(&db).await;
    seed_funding(&db, true, "50.00").await; // shortfall: 100 + 10 > 50
    let (a, b) = make_actor(&db).await;

    let sub = submit_from(&db.pool, a, b, "100.00", true).await;
    assert_eq!(
        funding_available(&db).await,
        d("50.00"),
        "post-funding acceptance reserves nothing"
    );

    payments::fail_payment_for_funding(
        &db.pool,
        sub.payment_id,
        "the partner could not confirm the transfer",
        "treasury-ops",
    )
    .await
    .unwrap();
    assert_eq!(
        funding_available(&db).await,
        d("50.00"),
        "and restores nothing"
    );
}

// ---------------------------------------------------------------------------
// Settlement consumes the reservation: the position is not restored —
// the money genuinely left.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn settlement_consumes_the_reservation() {
    let db = TestDb::new().await;
    seed_env(&db).await;
    seed_funding(&db, true, "1000.00").await;
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (a, b) = make_actor(&db).await;

    let sub = submit_from(&db.pool, a, b, "100.00", false).await;
    assert_eq!(
        funding_available(&db).await,
        d("890.00"),
        "reserved at acceptance"
    );

    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        funding_available(&db).await,
        d("890.00"),
        "the reservation is consumed at settlement"
    );
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(status.state, "completed");
}
