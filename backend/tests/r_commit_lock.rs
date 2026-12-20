//! S2 — Lock `commit_batch` before parity gate (ATDD RED phase).
//!
//! User story: "As a migrator, I want concurrent commit attempts to serialise
//! on the batch row so the parity gate and account-opening work are not
//! duplicated and rolled back."
//!
//! Acceptance criteria:
//!  1. Two concurrent `commit_batch` calls for the same batch: only one
//!     succeeds; the other blocks on the row lock and then refuses cleanly.
//!  2. The parity gate runs inside the transaction, not on the pool.

mod common;

use std::sync::Arc;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::service::migration::{self, ReceiveBookRequest, StageOpeningRequest};
use uuid::Uuid;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_batch(db: &TestDb) -> Uuid {
    db.seed_product("CURRENT", &["GBP"], false).await;
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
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
        StageOpeningRequest {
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

    // Stage a control total so the parity gate has something to check.
    migration::stage_control_total(
        &db.pool,
        migration::StageControlTotalRequest {
            batch_id: batch,
            scope: migration::ControlTotalScope::Currency,
            source_account_id: None,
            currency: "GBP".into(),
            amount: common::d("1000.00"),
            actor: "migrator".into(),
        },
    )
    .await
    .unwrap();

    batch
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commit_serialises_on_batch_row() {
    let db = TestDb::with_max_connections(12).await;
    let batch = seed_batch(&db).await;

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            migration::commit_batch(&pool, batch, "migrator").await
        }));
    }

    let mut successes = 0;
    let mut refusals = 0;
    for h in tasks {
        match h.await.unwrap() {
            Ok(_) => successes += 1,
            Err(e) => {
                refusals += 1;
                // The loser must get a clean refusal, not a Db error.
                assert!(
                    !matches!(e, corebank_backend::error::Error::Db(_)),
                    "concurrent commit must refuse cleanly, not surface a Db error: {e:?}"
                );
            }
        }
    }

    assert_eq!(successes, 1, "exactly one commit must succeed");
    assert_eq!(refusals, 1, "exactly one commit must refuse");

    // The batch must be committed.
    let status: String = sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
        .bind(batch)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "committed");
}
