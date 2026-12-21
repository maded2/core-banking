//! R3 — audit_log columnar tenant_key/account_id (ATDD RED phase).
//!
//! User story: "As an auditor, I want every audit row to carry its tenant and
//! account so I can reproduce the complete population of an account's changes
//! from the indexed columns."
//!
//! Acceptance criteria:
//!  1. After a deposit / payment / transfer / limit-set / freeze, the audit
//!     rows created for those operations carry `account_id` = the account and
//!     `tenant_key` = its tenant (not NULL).
//!  2. `audit::trail` returns them whether or not `detail` happened to embed
//!     the account id.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::service::audit::{self, TrailRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use uuid::Uuid;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

#[tokio::test]
async fn deposit_audit_row_carries_account_and_tenant_columns() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct,
            money: common::gbp("100.00"),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "audit-dep-1".into(),
            actor: "teller".into(),
        },
    )
    .await
    .unwrap();

    let (with_cols, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE account_id = $1 AND tenant_key = 'platform'), count(*) \
         FROM audit_log WHERE entity_type = 'movement'",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(total > 0);
    assert_eq!(
        with_cols, total,
        "every movement audit row must carry account_id and tenant_key"
    );
}

#[tokio::test]
async fn trail_returns_column_populated_rows_without_detail_account_id() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    // Seed an audit row that only carries the columns (no detail.account_id).
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, tenant_key, account_id, detail) \
         VALUES ('tester', 'columnar_only_probe', 'probe', $1, 'platform', $2, '{}'::jsonb)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();

    let entries = audit::trail(
        &db.pool,
        TrailRequest {
            account_id: acct,
            from: None,
            to: None,
        },
    )
    .await
    .unwrap();
    assert!(
        entries.iter().any(|e| e.action == "columnar_only_probe"),
        "trail must find rows via the account_id column alone"
    );
}

// ---------------------------------------------------------------------------
// T1 — the backfill trigger populates account_id/tenant_key for account-scoped
// audit rows written by services that still use a raw INSERT (no explicit
// columns). Freeze writes entity_type='account' / entity_id=<account>.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn freeze_audit_row_is_backfilled_with_account_and_tenant() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;

    corebank_backend::service::fraud::freeze_account(
        &db.pool,
        corebank_backend::service::fraud::FreezeRequest {
            account_id: acct,
            reason: "suspicious activity".into(),
            scope: "full".into(),
            duration_hours: 24,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();

    let (with_cols, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE account_id = $1 AND tenant_key IS NOT NULL), count(*) \
         FROM audit_log WHERE action = 'account_frozen'",
    )
    .bind(acct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(total, 1, "the freeze wrote one audit row");
    assert_eq!(
        with_cols, total,
        "T1: the backfill trigger must populate account_id and tenant_key \
         on account-scoped audit rows"
    );
}
