//! Acceptance tests for US-205 — Pay in bulk with per-item results.
//!
//! Story criteria (user-stories.md):
//!  * Bulk submission reports per-item results and a batch total that
//!    reconciles (FR-409).
//!  * I am told which item failed and why (FR-806 in user terms; limit
//!    composition itself is Q-27/Epic 5).
//!  * Batch restart after failure has no double effect (FR-411).
//!
//! Scope note: batches are single-currency here. Cross-currency payment
//! disclosure (FR-413) rides on the conversion service (US-103) and is
//! tracked as an open follow-up within Epic 2, not silently skipped.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::batches::{self, BatchItemRequest, SubmitBatchRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Funded GBP account (1000) with GBP config (fee 10) and three
/// beneficiaries: Acme, Globex, and Blocked (screened).
async fn setup(db: &TestDb) -> (Uuid, Vec<Uuid>) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP'], '{}', '{}')",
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

    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let mut beneficiaries = Vec::new();
    for name in [
        "Acme Supplies Ltd",
        "Globex Corporation",
        "Blocked Trader Ltd",
    ] {
        let b = payments::add_beneficiary(
            &db.pool,
            AddBeneficiaryRequest {
                account_id: account,
                name: name.into(),
                currency: "GBP".into(),
                scheme_details: serde_json::json!({}),
                actor: "customer-app".into(),
            },
        )
        .await
        .unwrap();
        beneficiaries.push(b.id);
    }

    (account, beneficiaries)
}

fn item(beneficiary: Uuid, amount: &str, reference: &str) -> BatchItemRequest {
    BatchItemRequest {
        beneficiary_id: beneficiary,
        amount: d(amount),
        reference: Some(reference.into()),
    }
}

// ---------------------------------------------------------------------------
// FR-409: per-item results and a batch total that reconciles.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn batch_reports_per_item_results_and_a_reconciling_total() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    let result = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: account,
            currency: "GBP".into(),
            idempotency_key: "batch-1".into(),
            items: vec![
                item(ben[0], "100.00", "INV-1"),
                item(ben[1], "50.00", "INV-2"),
                item(ben[2], "25.00", "INV-3"),
            ],
            actor: "corporate-app".into(),
        },
    )
    .await
    .unwrap();

    assert!(!result.duplicated);
    assert_eq!(result.item_count, 3);
    assert_eq!(result.submitted_count, 3);
    assert_eq!(result.rejected_count, 0);

    // The total reconciles: 175 + 3 × 10 fee = 205.
    assert_eq!(result.total_amount, d("175.00"));
    assert_eq!(result.total_fees, d("30.00"));
    assert_eq!(result.total_cost, d("205.00"));

    // Every item carries its payment id and its own reference.
    for outcome in &result.items {
        assert!(outcome.submitted);
        assert!(outcome.payment_id.is_some());
    }

    // And the account's money actually moved as the batch said.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("795.00")); // 1000 - 205 reserved

    // The stored batch row agrees with the reported result (FR-409).
    let row = sqlx::query(
        "SELECT status, total_amount, total_fee, item_count FROM payment_batches WHERE id = $1",
    )
    .bind(result.batch_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "closed");
    assert_eq!(
        row.try_get::<Decimal, _>("total_amount").unwrap(),
        d("175.00")
    );
    assert_eq!(row.try_get::<Decimal, _>("total_fee").unwrap(), d("30.00"));
    assert_eq!(row.try_get::<i32, _>("item_count").unwrap(), 3);
}

// ---------------------------------------------------------------------------
// FR-806 in user terms: one failed item never hides the others — the
// failure is reported per item with a plain reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_failed_item_is_reported_per_item_with_a_reason() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    // Block the third beneficiary through screening.
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, $3, 'block', 'OUR-SANCTIONS', 'name matches a sanctions list')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(ben[2])
    .execute(&db.pool)
    .await
    .unwrap();

    let result = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: account,
            currency: "GBP".into(),
            idempotency_key: "batch-2".into(),
            items: vec![
                item(ben[0], "100.00", "INV-1"),
                item(ben[2], "25.00", "INV-3"), // screened
                item(ben[1], "50.00", "INV-2"),
            ],
            actor: "corporate-app".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(result.submitted_count, 2);
    assert_eq!(result.rejected_count, 1);

    // Item order is preserved: seq 1 (Acme) submitted, seq 1 of Blocked
    // rejected with the reason, seq 2 (Globex) submitted.
    let blocked = result.items.iter().find(|i| !i.submitted).unwrap();
    assert_eq!(blocked.seq, 1, "the blocked item is the second in order");
    let reason = blocked.reason.clone().unwrap();
    assert!(
        reason.to_lowercase().contains("sanctions") || reason.to_lowercase().contains("screening"),
        "the per-item reason must be actionable: {reason}"
    );

    // The batch total reconciles over what actually went out: 150 + 2 × 10.
    assert_eq!(result.total_amount, d("150.00"));
    assert_eq!(result.total_fees, d("20.00"));
    assert_eq!(result.total_cost, d("170.00"));

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("830.00"));

    // Only two payments exist — the rejected item moved nothing.
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 2);
}

// ---------------------------------------------------------------------------
// FR-411: resubmission with the same batch key replays the original
// result and duplicates nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn batch_resubmission_with_same_key_duplicates_nothing() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    let req = || SubmitBatchRequest {
        account_id: account,
        currency: "GBP".into(),
        idempotency_key: "batch-3".into(),
        items: vec![
            item(ben[0], "100.00", "INV-1"),
            item(ben[1], "50.00", "INV-2"),
        ],
        actor: "corporate-app".into(),
    };

    let first = batches::submit_batch(&db.pool, req()).await.unwrap();
    let second = batches::submit_batch(&db.pool, req()).await.unwrap();

    assert!(second.duplicated, "the resubmission must be recognised");
    assert_eq!(second.batch_id, first.batch_id);
    assert_eq!(second.submitted_count, first.submitted_count);
    assert_eq!(second.total_cost, first.total_cost);
    for (a, b) in first.items.iter().zip(second.items.iter()) {
        assert_eq!(
            a.payment_id, b.payment_id,
            "the same payments, not new ones"
        );
    }

    // Two payments, not four.
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 2);

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("830.00"), "reserved exactly once");
}

// ---------------------------------------------------------------------------
// FR-411 with a partial failure: a restart after the batch went out (with
// one rejected item) replays the same per-item outcomes — the rejected
// item is not silently retried into a second attempt.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn restart_after_partial_failure_replays_the_same_outcomes() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, $3, 'block', 'OUR-FRAUD', 'velocity rule')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(ben[1])
    .execute(&db.pool)
    .await
    .unwrap();

    let req = || SubmitBatchRequest {
        account_id: account,
        currency: "GBP".into(),
        idempotency_key: "batch-4".into(),
        items: vec![
            item(ben[0], "100.00", "INV-1"),
            item(ben[1], "50.00", "INV-2"),
        ],
        actor: "corporate-app".into(),
    };

    let first = batches::submit_batch(&db.pool, req()).await.unwrap();
    assert_eq!(first.submitted_count, 1);
    assert_eq!(first.rejected_count, 1);

    // The customer's app lost the response and retries.
    let second = batches::submit_batch(&db.pool, req()).await.unwrap();
    assert!(second.duplicated);
    assert_eq!(second.submitted_count, 1);
    assert_eq!(second.rejected_count, 1);

    // Still exactly one payment — the retry moved nothing.
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 1);
}

// ---------------------------------------------------------------------------
// The batch as a whole is refused before commitment when the total cost
// cannot be covered — and nothing is reserved, item by item or otherwise.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn batch_beyond_available_balance_is_refused_and_reserves_nothing() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    // 15 × 100 + 15 × 10 fee = 1650 > 1000 available.
    let items: Vec<BatchItemRequest> = (0..15)
        .map(|i| item(ben[0], "100.00", &format!("INV-{i}")))
        .collect();

    let err = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: account,
            currency: "GBP".into(),
            idempotency_key: "batch-5".into(),
            items,
            actor: "corporate-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("insufficient") || msg.contains("available") || msg.contains("balance"),
        "the refusal should explain the funds problem: {msg}"
    );

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.available, d("1000.00"), "nothing reserved on refusal");
    let batches_count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM payment_batches")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(batches_count, 0);
}

// ---------------------------------------------------------------------------
// FR-901: the batch is audited — who submitted it and what went out.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn batch_submission_is_audited() {
    let db = TestDb::new().await;
    let (account, ben) = setup(&db).await;

    let result = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: account,
            currency: "GBP".into(),
            idempotency_key: "batch-6".into(),
            items: vec![item(ben[0], "100.00", "INV-1")],
            actor: "corporate-app-9".into(),
        },
    )
    .await
    .unwrap();

    let actor: String = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE action = 'payment_batch_submitted' AND entity_id = $1",
    )
    .bind(result.batch_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(actor, "corporate-app-9");
}
