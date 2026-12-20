//! ATDD Red Suite — Phase 2 / WS 2.4: Migration engine parity gate bypasses,
//! DR-14 zero/negative control totals, minor-unit & non-interest product
//! validation, and concurrent shadow-settlement TOCTOU races.

mod common;

use std::sync::Arc;

use common::{TestDb, d, date};
use corebank_backend::service::migration::{
    self, ControlTotalScope, OpenItemKind, ReceiveBookRequest, StageControlTotalRequest,
    StageOpenItemRequest, StageOpeningRequest,
};
use tokio::sync::Barrier;
use uuid::Uuid;

#[tokio::test]
async fn a14_exception_cannot_bypass_failing_staged_control_totals_and_partial_currency_totals_fail()
 {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP", "EUR"], false).await;

    // 1. Staged control totals disagree (1000 vs 5000): declaring an A-14
    // `control_totals` exception must NOT allow `commit_batch` to skip
    // reconciliation (matching `dry_run().commit_ready == false`).
    let b1 = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy A".into(),
            cutover_date: date("2026-01-31"),
            mapping_version: "v1".into(),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: b1,
            source_account_id: "SRC-1".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d("1000.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();

    migration::stage_control_total(
        &db.pool,
        StageControlTotalRequest {
            batch_id: b1,
            scope: ControlTotalScope::Currency,
            source_account_id: None,
            currency: "GBP".into(),
            amount: d("5000.00"),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    migration::declare_migration_exception(
        &db.pool,
        b1,
        "control_totals",
        "attempting to bypass failing control total",
        "mig-lead",
    )
    .await
    .unwrap();

    let report = migration::dry_run(&db.pool, b1).await.unwrap();
    assert!(!report.commit_ready, "dry_run already knows parity failed");

    let bypass_commit = migration::commit_batch(&db.pool, b1, "mig-lead").await;
    assert!(
        bypass_commit.is_err(),
        "FR-1111: A-14 control_totals exception cannot bypass failing staged control totals"
    );

    // 2. Partial currency control totals (GBP reconciled, EUR omitted) must not commit EUR unreconciled.
    let b2 = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy B".into(),
            cutover_date: date("2026-01-31"),
            mapping_version: "v1".into(),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    let owner = Uuid::now_v7();
    for (ccy, amt) in [("GBP", "1000.00"), ("EUR", "2000.00")] {
        migration::stage_account_opening(
            &db.pool,
            StageOpeningRequest {
                batch_id: b2,
                source_account_id: "SRC-MULTI".into(),
                product_code: "CURRENT".into(),
                legal_owner: owner,
                currency: ccy.into(),
                opening_balance: d(amt),
                opening_accrued: None,
                accrued_disclosure: None,
            },
        )
        .await
        .unwrap();
    }

    // Only GBP control total is staged; EUR is completely uncovered.
    migration::stage_control_total(
        &db.pool,
        StageControlTotalRequest {
            batch_id: b2,
            scope: ControlTotalScope::Currency,
            source_account_id: None,
            currency: "GBP".into(),
            amount: d("1000.00"),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    let partial_commit = migration::commit_batch(&db.pool, b2, "mig-lead").await;
    assert!(
        partial_commit.is_err(),
        "FR-1111: staging currency control totals for only 1 of 2 staged currencies must fail parity"
    );
}

#[tokio::test]
async fn dr14_zero_and_negative_opening_balances_can_stage_matching_control_totals() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP", "EUR"], false).await;

    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy Overdrawn".into(),
            cutover_date: date("2026-01-31"),
            mapping_version: "v1".into(),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    let owner = Uuid::now_v7();
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-DR14".into(),
            product_code: "CURRENT".into(),
            legal_owner: owner,
            currency: "GBP".into(),
            opening_balance: d("-150.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-DR14".into(),
            product_code: "CURRENT".into(),
            legal_owner: owner,
            currency: "EUR".into(),
            opening_balance: d("0.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();

    migration::stage_control_total(
        &db.pool,
        StageControlTotalRequest {
            batch_id: batch,
            scope: ControlTotalScope::Account,
            source_account_id: Some("SRC-DR14".into()),
            currency: "GBP".into(),
            amount: d("-150.00"),
            actor: "mig-lead".into(),
        },
    )
    .await
    .expect("DR-14: stage_control_total must accept negative opening control totals");

    migration::stage_control_total(
        &db.pool,
        StageControlTotalRequest {
            batch_id: batch,
            scope: ControlTotalScope::Account,
            source_account_id: Some("SRC-DR14".into()),
            currency: "EUR".into(),
            amount: d("0.00"),
            actor: "mig-lead".into(),
        },
    )
    .await
    .expect("DR-14: stage_control_total must accept zero opening control totals");

    migration::commit_batch(&db.pool, batch, "mig-lead")
        .await
        .expect("reconciled DR-14 book must commit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staging_rejects_fractional_jpy_and_non_interest_accrual_and_shadow_settles_once() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP", "JPY"], false).await;

    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy Core".into(),
            cutover_date: date("2026-01-31"),
            mapping_version: "v1".into(),
            actor: "mig-lead".into(),
        },
    )
    .await
    .unwrap();

    // 1. Fractional JPY opening balance violates FR-206 / BR-01.
    let frac_jpy = migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-JPY".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "JPY".into(),
            opening_balance: d("1000.5"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await;
    assert!(
        frac_jpy.is_err(),
        "FR-206: stage_account_opening must reject fractional JPY balances"
    );

    // 2. Non-interest product ('CURRENT') cannot carry positive `opening_accrued`.
    let bad_accrued = migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-NOINT".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d("500.00"),
            opening_accrued: Some(d("12.34")),
            accrued_disclosure: Some("legacy 3%".into()),
        },
    )
    .await;
    assert!(
        bad_accrued.is_err(),
        "FR-102: non-interest product must reject non-zero opening_accrued"
    );

    // 3. Concurrent `record_shadow_settlement` on the same shadow must succeed once
    // and write exactly one audit record.
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-SHAD".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d("1000.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
    migration::stage_open_item(
        &db.pool,
        StageOpenItemRequest {
            batch_id: batch,
            kind: OpenItemKind::InflightPayment,
            source_account_id: "SRC-SHAD".into(),
            payload: serde_json::json!({
                "source_payment_ref": "PAY-99",
                "currency": "GBP",
                "amount": "200.00",
                "in_flight_at": "scheme",
            }),
        },
    )
    .await
    .unwrap();
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "no totals",
        "mig-lead",
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "mig-lead")
        .await
        .unwrap();

    let shadow_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM migration_shadows WHERE batch_id = $1 AND source_payment_ref = 'PAY-99'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    db.warm_connections(4).await;
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (outcome, actor) in [("completed", "scheme-feed-1"), ("failed", "scheme-feed-2")] {
        let pool = db.pool.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            migration::record_shadow_settlement(
                &pool,
                shadow_id,
                outcome,
                Some("settlement callback"),
                actor,
            )
            .await
        }));
    }

    let mut oks = 0;
    for h in handles {
        if h.await.unwrap().is_ok() {
            oks += 1;
        }
    }
    assert_eq!(oks, 1, "only one concurrent shadow settlement may succeed");
}
