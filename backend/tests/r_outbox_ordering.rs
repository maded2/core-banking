//! R2 — outbox relay ordering under partial failure (ATDD RED phase).
//!
//! User story: "As a GL consumer, I want the outbox stream to stay strictly
//! ordered per account even when one publish fails, so my ledger projections
//! never observe an event out of order."
//!
//! Acceptance criteria:
//!  1. GIVEN unpublished rows seq 1..5 and a publisher that fails on the third,
//!     WHEN `drain_outbox_once` runs,
//!     THEN rows 1..2 are marked published before the error returns.
//!  2. On the next pass, 3..5 publish in seq order; no row is ever republished.
//!  3. A failed row is never overtaken by a later row for the same account.

mod common;

use std::future::Future;
use std::pin::Pin;

use common::TestDb;
use corebank_backend::error::{Error, Result};
use corebank_backend::service::outbox::{self, OutboxEvent};
use corebank_backend::workers::outbox_relay::{AsyncEventPublisher, drain_outbox_once};

#[derive(Default)]
struct FailOnSeqPublisher {
    fail_on_seq: Option<i64>,
    published: Vec<i64>,
}

impl AsyncEventPublisher for FailOnSeqPublisher {
    fn publish<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if self.fail_on_seq == Some(event.seq) {
                return Err(Error::refused("simulated publish failure"));
            }
            self.published.push(event.seq);
            Ok(())
        })
    }
}

async fn seed_outbox_rows(db: &TestDb, n: usize) -> Vec<i64> {
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, currency(), "1000.00").await;
    // The funding deposit wrote one outbox row; clear it so we control the input.
    sqlx::query("UPDATE event_outbox SET published_at = now() WHERE published_at IS NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut seqs = Vec::new();
    let mut mvs = Vec::new();
    for _ in 0..n {
        let mv = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO movements (id, account_id, currency, amount, direction, \
             value_date, booking_date, status, channel, initiated_by) \
             VALUES ($1, $2, 'GBP', 1.00, 'credit', '2026-01-10', '2026-01-10', 'cleared', 'test', 't')",
        )
        .bind(mv)
        .bind(acct)
        .execute(&db.pool)
        .await
        .unwrap();
        outbox::record(&db.pool, mv, "test", serde_json::json!({}))
            .await
            .unwrap();
        mvs.push(mv);
    }
    let rows: Vec<i64> =
        sqlx::query_scalar("SELECT seq FROM event_outbox WHERE published_at IS NULL ORDER BY seq")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), n);
    seqs.extend(rows);
    seqs
}

fn currency() -> corebank_backend::money::Currency {
    corebank_backend::money::Currency::Gbp
}

#[tokio::test]
async fn failed_publish_flushes_published_prefix_and_preserves_per_account_order() {
    let db = TestDb::new().await;
    let seqs = seed_outbox_rows(&db, 5).await;
    let fail_seq = seqs[2];

    let mut publisher = FailOnSeqPublisher {
        fail_on_seq: Some(fail_seq),
        published: Vec::new(),
    };
    let res = drain_outbox_once(&db.pool, &mut publisher, 50).await;
    assert!(res.is_err(), "the simulated failure must surface");
    assert_eq!(
        publisher.published,
        seqs[..2].to_vec(),
        "the two rows before the failure were published"
    );
    let published: Vec<i64> = sqlx::query_scalar(
        "SELECT seq FROM event_outbox WHERE published_at IS NOT NULL AND seq = ANY($1) ORDER BY seq",
    )
    .bind(&seqs)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        published,
        seqs[..2].to_vec(),
        "rows published before the failure must be marked published — \
         otherwise they are replayed on the next pass"
    );

    // Next pass succeeds: 3..5 in order, no row repeated.
    publisher.fail_on_seq = None;
    let drained = drain_outbox_once(&db.pool, &mut publisher, 50)
        .await
        .unwrap();
    assert_eq!(drained, 3);
    assert_eq!(
        publisher.published, seqs,
        "each row published exactly once, in seq order"
    );
}
