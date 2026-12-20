//! R12 — integrity guards (ATDD RED phase).
//!
//! Acceptance criteria:
//!  1. Concurrent duplicate hold staging for the same (batch, source account,
//!     currency) can only insert one row — the DB enforces it, not just the
//!     in-Rust pre-check.
//!  2. A schema test asserts the (account_id, currency, value_date) index
//!     exists (movements_account_currency_idx).
//!  3. Reverse transfer: the movements_single_reversal_idx blocks a second
//!     reversal of the same leg (verify the DB constraint is the backstop).

mod common;

use std::sync::Arc;

use common::{TestDb, date};
use corebank_backend::service::migration;
use corebank_backend::service::migration::OpenItemKind;
use uuid::Uuid;

async fn seed_batch(db: &TestDb) -> (Uuid, Uuid) {
    db.seed_product("CURRENT", &["GBP"], false).await;
    let tenant = "platform";
    let batch = migration::receive_book(
        &db.pool,
        migration::ReceiveBookRequest {
            tenant: tenant.into(),
            source_name: "legacy".into(),
            cutover_date: date("2026-01-01"),
            mapping_version: "v1".into(),
            actor: "migrator".into(),
        },
    )
    .await
    .unwrap();
    let account = db.open_account("CURRENT").await;
    migration::stage_account_opening(
        &db.pool,
        migration::StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-1".into(),
            product_code: "CURRENT".into(),
            legal_owner: account,
            currency: "GBP".into(),
            opening_balance: common::d("1000.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
    (batch, account)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_hold_staging_inserts_once() {
    let db = TestDb::with_max_connections(12).await;
    let (batch, _acct) = seed_batch(&db).await;

    let payload = serde_json::json!({
        "currency": "GBP",
        "amount": "100.00",
        "reason": "carried hold",
        "expiry_days": 10
    });

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        let payload = payload.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            migration::stage_open_item(
                &pool,
                migration::StageOpenItemRequest {
                    batch_id: batch,
                    kind: OpenItemKind::Hold,
                    source_account_id: "SRC-1".into(),
                    payload,
                },
            )
            .await
        }));
    }
    let mut oks = 0;
    let mut errs = 0;
    for h in tasks {
        match h.await.unwrap() {
            Ok(_) => oks += 1,
            Err(e) => {
                errs += 1;
                assert!(
                    !matches!(e, corebank_backend::error::Error::Db(_)),
                    "duplicate staging must refuse cleanly, not surface 500-class Db error: {e:?}"
                );
            }
        }
    }
    assert_eq!(oks, 1, "exactly one hold staging may succeed; errs={errs}");

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM migration_open_items \
         WHERE batch_id = $1 AND kind = 'hold' AND source_account_id = 'SRC-1'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rows, 1,
        "only one hold row may exist for the same account+currency"
    );
}

#[tokio::test]
async fn movements_cover_index_exists() {
    let db = TestDb::new().await;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() \
         AND tablename = 'movements' AND indexdef ILIKE '%account_id%' \
         AND indexdef ILIKE '%currency%' AND indexdef ILIKE '%value_date%')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        exists,
        "movements (account_id, currency, value_date) index must exist"
    );
}

#[tokio::test]
async fn db_rejects_a_duplicate_hold_row_even_when_the_precheck_is_bypassed() {
    let db = TestDb::new().await;
    let (batch, _acct) = seed_batch(&db).await;
    // First hold staged normally.
    migration::stage_open_item(
        &db.pool,
        migration::StageOpenItemRequest {
            batch_id: batch,
            kind: OpenItemKind::Hold,
            source_account_id: "SRC-1".into(),
            payload: serde_json::json!({
                "currency": "GBP", "amount": "100.00", "reason": "h", "expiry_days": 10
            }),
        },
    )
    .await
    .unwrap();
    // A concurrent racer that already passed the in-Rust pre-check would
    // INSERT directly — the database must refuse the duplicate.
    let direct = sqlx::query(
        "INSERT INTO migration_open_items (id, batch_id, kind, source_account_id, payload) \
         VALUES ($1, $2, 'hold', 'SRC-1', $3)",
    )
    .bind(Uuid::now_v7())
    .bind(batch)
    .bind(serde_json::json!({
        "currency": "GBP", "amount": "999.00", "reason": "racer", "expiry_days": 10
    }))
    .execute(&db.pool)
    .await;
    assert!(
        direct.is_err(),
        "the database must enforce one hold per (batch, source account, currency)"
    );
}
