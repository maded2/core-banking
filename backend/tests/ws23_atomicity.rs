//! Acceptance tests for implementation-plan workstream 2.3 (part 2b-ii) —
//! atomicity races in dispute resolution and suspense handling (FR-905,
//! FR-312). Plan item 1: multi-step writes commit in a single transaction.
//!
//! Three races verified by code reading before the fix (2026-12-13):
//!  * `issue_provisional_credit` checked the cumulative cap at pool level,
//!    then wrote movement + event + audit unwrapped — two concurrent
//!    credits both saw `credited = 0` and both passed, breaching the
//!    disputed amount.
//!  * `resolve_suspense` checked the status at pool level, then inserted
//!    the movement *before* a guarded UPDATE whose row count was never
//!    checked — a losing racer still moved money (double application).
//!  * `resolve_dispute` ran a guarded status UPDATE whose row count was
//!    never checked — a losing racer appended a duplicate outcome event.
//!
//! Method note: same as `concurrency_safety.rs` — multi_thread runtime with
//! a userspace start barrier, so the actors reach their checks in parallel
//! and the pre-fix windows open honestly.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{
    self, CreditOutcome, CreditRequest, ResolveSuspenseRequest,
};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::disputes::{
    self, Outcome, ProvisionalCreditRequest, RaiseDisputeRequest, ResolveDisputeRequest,
};
use corebank_backend::service::fraud::{self, NewHold};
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
    chrono::Utc::now().date_naive()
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
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

/// The account's opening movement — used as an anchor for non-dispute tests.
async fn opening_movement(db: &TestDb, account: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT id FROM movements WHERE account_id = $1 AND channel = 'opening'")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Create a fresh cleared debit movement on `from` (FR-905 disputes target debits).
async fn debit_movement(db: &TestDb, from: Uuid, to: Uuid, amount: &str) -> Uuid {
    corebank_backend::service::transfers::transfer(
        &db.pool,
        corebank_backend::service::transfers::TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: today(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .debit_movement_id
}

// ---------------------------------------------------------------------------
// FR-905: the cumulative provisional-credit cap is authoritative — the
// dispute row serialises concurrent credits, so the cap is never breached.
//
// The pre-fix window is scheduling-dependent (the cap read sits early in a
// short sequence), so each round races three actors and the test runs three
// fresh rounds: any round that doubles up is the RED evidence, and the
// post-fix row lock makes every round deterministic.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_provisional_credits_cannot_breach_the_disputed_cap() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "500.00").await;

    for round in 1..=3 {
        let movement = debit_movement(&db, a, b, "100.00").await;
        let dispute = disputes::raise_dispute(
            &db.pool,
            RaiseDisputeRequest {
                account_id: a,
                movement_id: movement,
                raised_by: "customer".into(),
                reason: "duplicate payment".into(),
                on_date: today(),
            },
        )
        .await
        .unwrap();

        let ready = Arc::new(AtomicUsize::new(0));
        let spawn_credit = |pool: sqlx::PgPool, ready: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                // Give descheduled rivals quanta of their own, so all
                // three issue their first query in one tight cluster.
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                disputes::issue_provisional_credit(
                    &pool,
                    ProvisionalCreditRequest {
                        dispute_id: dispute,
                        amount: d("60.00"),
                        actor: "dispute-ops".into(),
                        on_date: today(),
                    },
                )
                .await
            })
        };
        let (v1, v2, v3) = tokio::join!(
            spawn_credit(db.pool.clone(), ready.clone()),
            spawn_credit(db.pool.clone(), ready.clone()),
            spawn_credit(db.pool.clone(), ready),
        );
        let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
        let oks = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(
            oks, 1,
            "round {round}: 60 × 3 against a 100 disputed cap — exactly one may commit"
        );
        let credited: Decimal = sqlx::query_scalar(
            "SELECT coalesce(sum(m.amount), 0) FROM dispute_events e \
             JOIN movements m ON m.id = e.movement_id \
             WHERE e.dispute_id = $1 AND e.kind = 'provisional_credit'",
        )
        .bind(dispute)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            credited,
            d("60.00"),
            "round {round}: the disputed cap is never breached"
        );
    }
}

// ---------------------------------------------------------------------------
// FR-312: a suspended credit applies once — the status transition is the
// gate, and it happens before any movement exists.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_suspense_resolutions_apply_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    for round in 1..=3 {
        sqlx::query("UPDATE accounts SET status = 'frozen' WHERE id = $1")
            .bind(a)
            .execute(&db.pool)
            .await
            .unwrap();
        let outcome = credits::credit(
            &db.pool,
            CreditRequest {
                account_id: a,
                money: gbp("200.00"),
                channel: "inbound-message".into(),
                counterparty: None,
                value_date: today(),
                booking_date: today(),
                reference: None,
                idempotency_key: Uuid::now_v7().to_string(),
                actor: "message-router".into(),
            },
        )
        .await
        .unwrap();
        let suspense_id = match outcome {
            CreditOutcome::Suspended { suspense_id, .. } => suspense_id,
            other => panic!("expected Suspended, got {other:?}"),
        };
        // The account reopens — the suspended credit may now apply.
        sqlx::query("UPDATE accounts SET status = 'open' WHERE id = $1")
            .bind(a)
            .execute(&db.pool)
            .await
            .unwrap();

        let ready = Arc::new(AtomicUsize::new(0));
        let spawn_resolve = |pool: sqlx::PgPool, ready: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                credits::resolve_suspense(
                    &pool,
                    ResolveSuspenseRequest {
                        suspense_id,
                        actor: "ops".into(),
                        apply: true,
                        on_date: today(),
                    },
                )
                .await
            })
        };
        let (v1, v2, v3) = tokio::join!(
            spawn_resolve(db.pool.clone(), ready.clone()),
            spawn_resolve(db.pool.clone(), ready.clone()),
            spawn_resolve(db.pool.clone(), ready),
        );
        let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
        let oks = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(oks, 1, "round {round}: the suspense entry resolves once");
        let movements: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND channel = 'suspense-resolution'",
        )
        .bind(a)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            movements, round,
            "round {round}: the credit applied exactly once per round"
        );
    }
}

// ---------------------------------------------------------------------------
// FR-905: the outcome is decided once — the guarded transition is the gate,
// and a losing racer is refused instead of recording a duplicate outcome.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_dispute_resolutions_record_one_outcome() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let b = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "500.00").await;

    for round in 1..=3 {
        let movement = debit_movement(&db, a, b, "100.00").await;
        let dispute = disputes::raise_dispute(
            &db.pool,
            RaiseDisputeRequest {
                account_id: a,
                movement_id: movement,
                raised_by: "customer".into(),
                reason: "duplicate payment".into(),
                on_date: today(),
            },
        )
        .await
        .unwrap();

        let ready = Arc::new(AtomicUsize::new(0));
        let spawn_resolve = |pool: sqlx::PgPool, ready: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                disputes::resolve_dispute(
                    &pool,
                    ResolveDisputeRequest {
                        dispute_id: dispute,
                        outcome: Outcome::Upheld,
                        actor: "dispute-ops".into(),
                        reason: "claim verified".into(),
                    },
                )
                .await
            })
        };
        let (v1, v2, v3) = tokio::join!(
            spawn_resolve(db.pool.clone(), ready.clone()),
            spawn_resolve(db.pool.clone(), ready.clone()),
            spawn_resolve(db.pool.clone(), ready),
        );
        let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
        let oks = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(oks, 1, "round {round}: the outcome is decided once");
        let outcomes: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM dispute_events \
             WHERE dispute_id = $1 AND kind = 'outcome'",
        )
        .bind(dispute)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            outcomes, 1,
            "round {round}: exactly one outcome is recorded"
        );
    }
}

// ---------------------------------------------------------------------------
// FR-304 / Q-12: a hold is released once — the guarded transition's row
// count is checked, so a losing racer is refused instead of recording a
// release that never happened.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_hold_releases_record_one_release() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    // A hold must hang off a real movement (hold_details CHECK) — the
    // opening deposit is the anchor.
    fund(&db, a, Currency::Gbp, "100.00").await;
    let mv = opening_movement(&db, a).await;

    for round in 1..=2 {
        let hold_id = fraud::insert_hold(
            &db.pool,
            &NewHold {
                payment_id: None,
                movement_id: Some(mv),
                account_id: a,
                kind: "velocity",
                reason: "burst of outflows under test",
                amount: d("50.00"),
                currency: "GBP",
                authorising_party: "fraud-engine",
                expiry_hours: 72,
            },
        )
        .await
        .unwrap();

        let ready = Arc::new(AtomicUsize::new(0));
        let spawn_release = |pool: sqlx::PgPool, ready: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                ready.fetch_add(1, Ordering::SeqCst);
                while ready.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                fraud::release_hold(&pool, hold_id, "staff").await
            })
        };
        let (v1, v2, v3) = tokio::join!(
            spawn_release(db.pool.clone(), ready.clone()),
            spawn_release(db.pool.clone(), ready.clone()),
            spawn_release(db.pool.clone(), ready),
        );
        let results = [v1.unwrap(), v2.unwrap(), v3.unwrap()];
        let oks = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(oks, 1, "round {round}: the hold is released once");
        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM audit_log WHERE action = 'hold_released'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(audits, round, "round {round}: one release record per round");
    }
}
