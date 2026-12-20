//! ATDD Red Suite — Phase 1 / WS 1.1: Database triggers, partial unique
//! indexes, CHECK constraints, and account identifier collision resistance.
//!
//! Every test in this suite pins a verified P0 database or account-opening
//! defect from the codebase audit against real PostgreSQL.

mod common;

use std::collections::HashSet;
use std::sync::Arc;

use common::{TestDb, d, date};
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::outbox;
use tokio::sync::Barrier;
use uuid::Uuid;

async fn insert_raw_movement(
    db: &TestDb,
    account_id: Uuid,
    direction: &str,
    status: &str,
    channel: &str,
    counterpart: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, initiated_by) \
         VALUES ($1, $2, 'GBP', '100.00', $3, '2026-01-10', '2026-01-10', $4, $5, $6, 'test')",
    )
    .bind(id)
    .bind(account_id)
    .bind(direction)
    .bind(status)
    .bind(channel)
    .bind(counterpart)
    .execute(&db.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn trigger_rejects_unsettling_cleared_movement_to_held_or_received() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    let m1 = insert_raw_movement(&db, acct, "debit", "cleared", "transfer", None).await;
    let to_held = sqlx::query("UPDATE movements SET status = 'held' WHERE id = $1")
        .bind(m1)
        .execute(&db.pool)
        .await;
    assert!(
        to_held.is_err(),
        "cleared -> held must be rejected by reject_mutation() trigger"
    );

    let m2 = insert_raw_movement(&db, acct, "credit", "cleared", "deposit", None).await;
    let to_received = sqlx::query("UPDATE movements SET status = 'received' WHERE id = $1")
        .bind(m2)
        .execute(&db.pool)
        .await;
    assert!(
        to_received.is_err(),
        "cleared -> received must be rejected by reject_mutation() trigger"
    );
}

#[tokio::test]
async fn trigger_rejects_transitions_out_of_reversed_failed_and_cancelled() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    let rev = insert_raw_movement(&db, acct, "credit", "reversed", "deposit", None).await;
    assert!(
        sqlx::query("UPDATE movements SET status = 'cleared' WHERE id = $1")
            .bind(rev)
            .execute(&db.pool)
            .await
            .is_err(),
        "reversed -> cleared must be rejected"
    );

    let failed = insert_raw_movement(&db, acct, "credit", "failed", "deposit", None).await;
    assert!(
        sqlx::query("UPDATE movements SET status = 'held' WHERE id = $1")
            .bind(failed)
            .execute(&db.pool)
            .await
            .is_err(),
        "failed -> held must be rejected"
    );

    let cancelled =
        insert_raw_movement(&db, acct, "debit", "cancelled", "payment-reservation", None).await;
    assert!(
        sqlx::query("UPDATE movements SET status = 'held' WHERE id = $1")
            .bind(cancelled)
            .execute(&db.pool)
            .await
            .is_err(),
        "cancelled -> held must be rejected"
    );
}

#[tokio::test]
async fn event_outbox_is_append_only_except_published_at() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    let m = insert_raw_movement(&db, acct, "credit", "cleared", "deposit", None).await;
    outbox::record(&db.pool, m, "deposit", serde_json::json!({}))
        .await
        .unwrap();

    // Marking published_at once is permitted.
    sqlx::query("UPDATE event_outbox SET published_at = now() WHERE account_id = $1")
        .bind(acct)
        .execute(&db.pool)
        .await
        .expect("setting published_at on unpublished outbox row must succeed");

    // Mutating payload or deleting from event_outbox must be forbidden (TR-08 / TR-13).
    let tamper = sqlx::query("UPDATE event_outbox SET payload = '{}' WHERE account_id = $1")
        .bind(acct)
        .execute(&db.pool)
        .await;
    assert!(
        tamper.is_err(),
        "mutating event_outbox.payload must be rejected"
    );

    let delete = sqlx::query("DELETE FROM event_outbox WHERE account_id = $1")
        .bind(acct)
        .execute(&db.pool)
        .await;
    assert!(
        delete.is_err(),
        "deleting from event_outbox must be rejected"
    );
}

#[tokio::test]
async fn database_enforces_single_reversal_and_waiver_per_movement_via_unique_index() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    let orig_deposit = insert_raw_movement(&db, acct, "credit", "cleared", "deposit", None).await;
    insert_raw_movement(
        &db,
        acct,
        "debit",
        "cleared",
        "deposit-reversal",
        Some(orig_deposit),
    )
    .await;

    let dup_reversal = sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, initiated_by) \
         VALUES ($1, $2, 'GBP', '100.00', 'debit', '2026-01-11', '2026-01-11', \
                 'cleared', 'deposit-reversal', $3, 'ops')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .bind(orig_deposit)
    .execute(&db.pool)
    .await;
    assert!(
        dup_reversal.is_err(),
        "movements_single_reversal_idx must block a second deposit-reversal for the same original"
    );

    let orig_fee = insert_raw_movement(&db, acct, "debit", "cleared", "fee", None).await;
    insert_raw_movement(&db, acct, "credit", "cleared", "fee-waiver", Some(orig_fee)).await;
    let dup_waiver = sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, initiated_by) \
         VALUES ($1, $2, 'GBP', '100.00', 'credit', '2026-01-11', '2026-01-11', \
                 'cleared', 'fee-waiver', $3, 'ops')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .bind(orig_fee)
    .execute(&db.pool)
    .await;
    assert!(
        dup_waiver.is_err(),
        "movements_single_reversal_idx must block a second fee-waiver for the same fee"
    );
}

#[tokio::test]
async fn database_enforces_single_return_per_payment_and_single_posting_reversal() {
    let db = TestDb::new().await;
    db.seed_product("SAVINGS", &["GBP"], true).await;
    let acct = db.open_account("SAVINGS").await;

    let benef_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO beneficiaries (id, account_id, name, currency) VALUES ($1, $2, 'B', 'GBP')",
    )
    .bind(benef_id)
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();
    let pay_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payments (id, account_id, beneficiary_id, currency, amount, status) \
         VALUES ($1, $2, $3, 'GBP', '50.00', 'completed')",
    )
    .bind(pay_id)
    .bind(acct)
    .bind(benef_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at) \
         VALUES ($1, $2, 'return', now())",
    )
    .bind(Uuid::now_v7())
    .bind(pay_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let second_return = sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at) \
         VALUES ($1, $2, 'return', now())",
    )
    .bind(Uuid::now_v7())
    .bind(pay_id)
    .execute(&db.pool)
    .await;
    assert!(
        second_return.is_err(),
        "payment_events must enforce at most one 'return' event per payment_id"
    );

    let posting_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO interest_postings (id, account_id, currency, period_start, period_end, \
         accrued_total, gross, withholding_rate, withholding, net) \
         VALUES ($1, $2, 'GBP', '2026-01-01', '2026-01-31', '1.00', '1.00', '0', '0', '1.00')",
    )
    .bind(posting_id)
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO interest_adjustments (id, account_id, currency, kind, target_id, \
         delta, effective_date, reason, actor) \
         VALUES ($1, $2, 'GBP', 'posting_reversal', $3, '-1.00', '2026-01-31', 'err', 'ops')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .bind(posting_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let dup_posting_rev = sqlx::query(
        "INSERT INTO interest_adjustments (id, account_id, currency, kind, target_id, \
         delta, effective_date, reason, actor) \
         VALUES ($1, $2, 'GBP', 'posting_reversal', $3, '-1.00', '2026-01-31', 'err', 'ops')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .bind(posting_id)
    .execute(&db.pool)
    .await;
    assert!(
        dup_posting_rev.is_err(),
        "interest_adjustments must enforce at most one posting_reversal per target_id"
    );
}

#[tokio::test]
async fn database_enforces_single_active_mandate_and_single_active_dormancy_notice() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    sqlx::query(
        "INSERT INTO account_mandates (id, account_id, principal, role, granted_on) \
         VALUES ($1, $2, 'alice', 'initiate', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();

    let second_active_mandate = sqlx::query(
        "INSERT INTO account_mandates (id, account_id, principal, role, granted_on) \
         VALUES ($1, $2, 'alice', 'approve', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await;
    assert!(
        second_active_mandate.is_err(),
        "FR-802: a principal cannot hold two active mandates on the same account"
    );

    sqlx::query(
        "INSERT INTO dormancy_notices (id, account_id, issued_on, issued_by, notice_text) \
         VALUES ($1, $2, '2026-06-01', 'sys', 'dormancy notice')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();

    let second_open_notice = sqlx::query(
        "INSERT INTO dormancy_notices (id, account_id, issued_on, issued_by, notice_text) \
         VALUES ($1, $2, '2026-06-02', 'sys', 'duplicate dormancy notice')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await;
    assert!(
        second_open_notice.is_err(),
        "at most one open dormancy_notices row may exist per account"
    );
}

#[tokio::test]
async fn database_enforces_positive_fx_quote_amount_to_nonnegative_spread_and_bounded_withholding()
{
    let db = TestDb::new().await;
    db.seed_product("SAVINGS", &["GBP", "JPY"], true).await;
    let acct = db.open_account("SAVINGS").await;

    let zero_to_quote = sqlx::query(
        "INSERT INTO fx_quotes (id, account_id, from_ccy, to_ccy, amount_from, \
         rate, spread, amount_to, expires_at, actor) \
         VALUES ($1, $2, 'JPY', 'GBP', '1', '0.005', '0', '0', now() + interval '5 minutes', 'app')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await;
    assert!(
        zero_to_quote.is_err(),
        "fx_quotes.amount_to <= 0 must be rejected"
    );

    let neg_spread_quote = sqlx::query(
        "INSERT INTO fx_quotes (id, account_id, from_ccy, to_ccy, amount_from, \
         rate, spread, amount_to, expires_at, actor) \
         VALUES ($1, $2, 'GBP', 'JPY', '10.00', '190', '-0.05', '1995', now() + interval '5 minutes', 'app')",
    )
    .bind(Uuid::now_v7())
    .bind(acct)
    .execute(&db.pool)
    .await;
    assert!(
        neg_spread_quote.is_err(),
        "fx_quotes.spread < 0 must be rejected"
    );

    let bad_withholding = sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', '0.03', '1.25', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await;
    assert!(
        bad_withholding.is_err(),
        "interest_terms.withholding_rate outside [0, 1] must be rejected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_same_millisecond_account_openings_never_collide_on_identifier() {
    let db = TestDb::with_max_connections(16).await;
    db.seed_product("CURRENT", &["GBP"], false).await;

    const N: usize = 12;
    let barrier = Arc::new(Barrier::new(N));
    let mut handles = Vec::with_capacity(N);

    for _ in 0..N {
        let pool = db.pool.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            accounts::open_account(
                &pool,
                OpenAccountRequest {
                    product_code: "CURRENT".into(),
                    legal_owner: Uuid::now_v7(),
                    beneficial_owners: vec![],
                    initial_funding: None,
                    opened_on: date("2026-01-01"),
                    actor: "onboarding".into(),
                },
            )
            .await
        }));
    }

    let mut identifiers = HashSet::with_capacity(N);
    for h in handles {
        let opened = h
            .await
            .unwrap()
            .expect("concurrent open_account in same millisecond must not collide on identifier");
        assert!(identifiers.insert(opened.identifier));
    }
    assert_eq!(identifiers.len(), N);
}

#[tokio::test]
async fn open_account_rejects_zero_initial_funding_and_duplicate_beneficial_owners_cleanly() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;

    let zero_res = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: Some(Money::new(d("0.00"), Currency::Gbp).unwrap()),
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await;
    assert!(
        !matches!(zero_res, Err(Error::Db(_))),
        "zero initial_funding must not leak a raw Error::Db constraint crash: {zero_res:?}"
    );

    let dup_ben = Uuid::now_v7();
    let dup_res = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![dup_ben, dup_ben],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await;
    assert!(
        !matches!(dup_res, Err(Error::Db(_))),
        "duplicate beneficial_owners must be validated or deduplicated, not leak Error::Db: {dup_res:?}"
    );
}
