//! Acceptance tests for implementation-plan workstream 2.3 (part 1) —
//! concurrency safety. Plan item 3: races that must never double-spend or
//! double-pay.
//!
//! Verified race windows before the fix (2026-12-13, by code reading):
//!  * `transfer_inner` checked availability at pool level, then opened a
//!    transaction — concurrent debits could all pass the check before any
//!    committed (overspend).
//!  * `execute_conversion` / `execute_cross_currency_transfer` read the
//!    quote status at pool level; concurrent executors could all see
//!    'open' and all convert — the trailing status update was not a gate.
//!  * `pay_claim` had no transaction at all: it inserted the payout
//!    movement before the guarded status update, so a losing racer still
//!    moved money.
//!  * Reversals are already race-safe (WS 2.2: FOR UPDATE lock on the
//!    original + the audited reversal-record guard) — pinned as regression.
//!
//! Method note (honesty about the harness): probes confirmed this
//! environment is genuinely concurrent (two pg_sleep(0.3) finish in ~0.34s)
//! and that tokio scheduling interleaves futures — but on a current-thread
//! runtime with sub-millisecond localhost queries, one actor tends to
//! complete check→commit before rivals reach their checks, so a plain
//! `join!` of direct calls can pass even with the windows open. The money
//! races therefore spawn each actor as a task on a multi-thread runtime:
//! all actors reach their check points in parallel, the pre-fix windows
//! open, and post-fix the row locks / atomic gates make the outcomes
//! deterministic (exactly the asserted number of winners).

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::reimbursement::{
    self, DecideClaimRequest, Decision, FileClaimRequest, MarketConfig, PayClaimRequest,
};
use corebank_backend::service::transfers::{self, ReverseTransferRequest, TransferRequest};
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    Utc::now().date_naive()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, false, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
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

async fn booked(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    deposits::balance_view(&db.pool, account, ccy)
        .await
        .unwrap()
        .booked
}

async fn xfer_res(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    amount: &str,
    actor: &str,
) -> Result<transfers::TransferResult, Error> {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: gbp(amount),
            reference: None,
            idempotency_key: format!("cs-{}", Uuid::now_v7()),
            value_date: today(),
            actor: actor.into(),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// WS 2.3 — parallel debits against one balance: the availability check is
// authoritative only under the row lock; the losers re-read the committed
// figure and are refused. Three spawned actors reach the check in parallel.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_debits_cannot_overspend() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;

    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_debit = |pool: sqlx::PgPool, actor: &'static str, ready: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            // Userspace barrier: every actor starts at the same instant, so
            // the race window opens honestly (std atomics + yield — no extra
            // tokio features).
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
            transfers::transfer(
                &pool,
                TransferRequest {
                    from_account: a,
                    to_account: b,
                    money: gbp("400.00"),
                    reference: None,
                    idempotency_key: format!("cs-{actor}"),
                    value_date: today(),
                    actor: actor.into(),
                },
            )
            .await
        })
    };
    let (v1, v2, v3) = tokio::join!(
        spawn_debit(db.pool.clone(), "ops-1", ready.clone()),
        spawn_debit(db.pool.clone(), "ops-2", ready.clone()),
        spawn_debit(db.pool.clone(), "ops-3", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        oks, 2,
        "400 × 3 against 1000 — exactly two debits may commit"
    );
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("200.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("800.00"));
}

// ---------------------------------------------------------------------------
// WS 2.3 — one quote, one execution: the atomic claim on the quote row is
// the serialisation point; the losers are refused without moving money.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_fx_quote_executions_convert_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', 1.16)")
        .execute(&db.pool)
        .await
        .unwrap();

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: a,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 3600,
            spread: Decimal::ZERO,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_exec = |pool: sqlx::PgPool, actor: &'static str, ready: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
            conversion::execute_conversion(
                &pool,
                ExecuteRequest {
                    idempotency_key: Uuid::now_v7().to_string(),
                    quote_id: quote.id,
                    actor: actor.into(),
                },
            )
            .await
        })
    };
    let (v1, v2, v3) = tokio::join!(
        spawn_exec(db.pool.clone(), "ops-1", ready.clone()),
        spawn_exec(db.pool.clone(), "ops-2", ready.clone()),
        spawn_exec(db.pool.clone(), "ops-3", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "one quote, one execution");
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("900.00"));
    assert_eq!(booked(&db, a, Currency::Eur).await, d("116.00"));
}

// ---------------------------------------------------------------------------
// WS 2.3 — parallel reversals of one original: the WS 2.2 lock + record
// guard already serialises this; pinned as a regression.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_transfer_reversals_post_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;

    let t = xfer_res(&db, a, b, "100.00", "alice").await.unwrap();
    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_rev = |pool: sqlx::PgPool, actor: &'static str, ready: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            transfers::reverse_transfer(
                &pool,
                ReverseTransferRequest {
                    original_debit_movement_id: t.debit_movement_id,
                    reason: "sent in error".into(),
                    value_date: today(),
                    actor: actor.into(),
                },
            )
            .await
        })
    };
    let (v1, v2) = tokio::join!(
        spawn_rev(db.pool.clone(), "ops-1", ready.clone()),
        spawn_rev(db.pool.clone(), "ops-2", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "one original, one reversal");
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked(&db, b, Currency::Gbp).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// WS 2.3 — parallel claim payouts: the status transition is the gate, and
// it happens before any movement exists — S-13, nothing re-pays.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_claim_payouts_pay_once() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP"]).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "10000.00").await;

    reimbursement::set_reimbursement_market(
        &db.pool,
        &MarketConfig {
            market: "uk".into(),
            enabled: true,
            cap: Some(d("1000.00")),
            deadline_days: 30,
            interest_rate: Decimal::ZERO,
        },
        "policy-team",
    )
    .await
    .unwrap();

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Fraudster Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let payment = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("800.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .payment_id;

    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        payments::RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();

    let claim = reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: "uk".into(),
            account_id: a,
            payment_id: payment,
            amount_claimed: d("800.00"),
            vulnerability_indicators: vec!["elderly customer".into()],
            raised_by: "customer".into(),
            on_date: date("2026-01-10"),
        },
    )
    .await
    .unwrap();
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id: claim,
            outcome: Decision::Upheld,
            decision_basis: None,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();

    let ready = Arc::new(AtomicUsize::new(0));
    let spawn_pay = |pool: sqlx::PgPool, actor: &'static str, ready: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
            reimbursement::pay_claim(
                &pool,
                PayClaimRequest {
                    claim_id: claim,
                    actor: actor.into(),
                    on_date: date("2026-01-15"),
                },
            )
            .await
        })
    };
    let (v1, v2, v3) = tokio::join!(
        spawn_pay(db.pool.clone(), "ops-1", ready.clone()),
        spawn_pay(db.pool.clone(), "ops-2", ready.clone()),
        spawn_pay(db.pool.clone(), "ops-3", ready.clone()),
    );
    let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "one claim, one payout");
    let payouts: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements \
         WHERE channel = 'fraud-reimbursement' AND account_id = $1",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(payouts, 1, "exactly one payout movement exists");
}
