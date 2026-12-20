//! Acceptance tests for US-804 — Prove the migration before committing
//! to it.
//!
//! Story criteria (user-stories.md):
//!  * A dry run per tenant produces a difference report before
//!    commitment (FR-1115).
//!  * Every migration reconciles to source control totals per currency,
//!    per account and in aggregate (FR-1111).
//!  * A parallel-run tolerance exists for balances, accruals and fees;
//!    differences outside it are explained before cut-over is complete
//!    (FR-1107).
//!  * An unmapped or ambiguous field fails the migration — no default
//!    currency, no implicit zero (FR-1112).
//!  * Mapping definitions are versioned, retained and attributable
//!    (FR-1113).
//!
//! Definition of done: top risk R-08 — under replacement mode, "the
//! feature works" is no longer the acceptance bar; migration parity is.
//! This story is where that bar is set: a book commits only when it
//! reconciles to the source's own control totals, or every difference
//! beyond tolerance is explained on the record.
//!
//! Assumption A-14: sources can supply per-currency balances and control
//! totals; if a source cannot, that tenant's migration is bounded
//! accordingly (declared exception), not silently absorbed. Implemented:
//! a declared 'control_totals' exception bounds the reconciliation and
//! the seam discloses it; a book with no totals and no exception is
//! refused — parity or an explicit A-14 exception scopes the cut-over
//! (FR-1111, WS 2.5 item 5).
//!
//! Defined mechanics (documented):
//!  * Control totals come in three scopes: per (source account,
//!    currency) balance, per-currency balance, and per-currency accrued
//!    interest. The aggregate is the report's roll-up: per-account
//!    results, per-currency results, and the overall blocking count.
//!  * Tolerances are parameters (balance/accrual/fee), default zero —
//!    a difference outside tolerance blocks the commit unless explained
//!    on the record. The fee tolerance is a declared parameter; fee-
//!    level parallel-run reconciliation is a documented boundary.
//!  * The dry run requires a staged book — it precedes commitment.
//!  * FR-1112 carries over: a control total for an account the book
//!    does not carry fails the stage.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::service::migration::{
    self, CommitResult, ControlTotalScope, DiffReport, ReceiveBookRequest,
    StageControlTotalRequest, StageOpeningRequest,
};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'SAVINGS', 'SAVINGS', true, ARRAY['GBP','EUR','USD'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn book(db: &TestDb, mapping: &str) -> Uuid {
    migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "legacy-bank".into(),
            cutover_date: date("2026-03-01"),
            mapping_version: mapping.into(),
            actor: "migration-lead".into(),
        },
    )
    .await
    .unwrap()
}

async fn opening(
    db: &TestDb,
    batch: Uuid,
    source: &str,
    ccy: &str,
    balance: &str,
    accrued: Option<&str>,
) {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source.into(),
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            currency: ccy.into(),
            opening_balance: d(balance),
            opening_accrued: accrued.map(d),
            accrued_disclosure: accrued.map(|_| "source-stated monthly simple".into()),
        },
    )
    .await
    .unwrap();
}

async fn total(
    db: &TestDb,
    batch: Uuid,
    scope: ControlTotalScope,
    source: Option<&str>,
    ccy: &str,
    amount: &str,
) -> Result<(), Error> {
    migration::stage_control_total(
        &db.pool,
        StageControlTotalRequest {
            batch_id: batch,
            scope,
            source_account_id: source.map(str::to_string),
            currency: ccy.into(),
            amount: d(amount),
            actor: "source-feed".into(),
        },
    )
    .await
}

async fn dry(db: &TestDb, batch: Uuid) -> Result<DiffReport, Error> {
    migration::dry_run(&db.pool, batch).await
}

async fn commit_res(db: &TestDb, batch: Uuid) -> Result<CommitResult, Error> {
    migration::commit_batch(&db.pool, batch, "migration-lead").await
}

// ---------------------------------------------------------------------------
// FR-1115/FR-1111: the dry run produces the difference report before
// commitment — per account, per currency, in aggregate.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dry_run_reports_differences_before_commitment() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "v7").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", None).await;

    // The source's own totals: the account matches; the currency total
    // does not; an accrued figure is declared for a currency not carried.
    total(
        &db,
        batch,
        ControlTotalScope::Account,
        Some("SRC-1"),
        "GBP",
        "1000.00",
    )
    .await
    .unwrap();
    total(
        &db,
        batch,
        ControlTotalScope::Currency,
        None,
        "GBP",
        "900.00",
    )
    .await
    .unwrap();
    total(&db, batch, ControlTotalScope::Accrued, None, "EUR", "5.00")
        .await
        .unwrap();

    let report = dry(&db, batch).await.unwrap();
    assert_eq!(report.tenant, "platform");
    assert_eq!(report.source_name, "legacy-bank");
    assert_eq!(report.mapping_version, "v7");
    assert_eq!(report.cutover_date, date("2026-03-01"));
    assert!(report.control_totals_provided);

    let key = |k: &str| report.diffs.iter().find(|x| x.key == k).cloned();
    let matched = key("account:SRC-1:GBP").expect("the account total is checked");
    assert!(!matched.beyond_tolerance);
    let currency = key("currency:GBP").expect("the currency total is checked");
    assert!(currency.beyond_tolerance);
    assert_eq!(currency.declared, Some(d("900.00")));
    assert_eq!(currency.imported, Some(d("1000.00")));
    let accrued = key("accrued:EUR").expect("the accrual total is checked");
    assert!(accrued.beyond_tolerance);
    assert_eq!(accrued.class, "accrual");

    // The aggregate: blocking differences exist — not commit-ready.
    assert_eq!(report.blocking, 2);
    assert!(!report.commit_ready);

    // The dry run precedes commitment — the book is still staged.
    let status: String = sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
        .bind(batch)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "staged");
}

// ---------------------------------------------------------------------------
// FR-1107/FR-1111 + R-08: the commit gate — differences beyond tolerance
// block the cut-over until each is explained on the record. Parity is
// demonstrated, not hoped for.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn commit_gate_blocks_unexplained_then_explained_passes() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", None).await;
    total(
        &db,
        batch,
        ControlTotalScope::Account,
        Some("SRC-1"),
        "GBP",
        "1000.00",
    )
    .await
    .unwrap();
    total(
        &db,
        batch,
        ControlTotalScope::Currency,
        None,
        "GBP",
        "900.00",
    )
    .await
    .unwrap();

    // The gate: an unexplained difference beyond tolerance blocks...
    let err = commit_res(&db, batch).await.unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("tolerance")
            || format!("{err}").to_lowercase().contains("unexplained"),
        "the refusal explains the gate: {err}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
        .bind(batch)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "staged", "the book did not commit");

    // ...an unknown difference key is not explainable.
    assert!(
        migration::explain_difference(&db.pool, batch, "currency:EUR", "nonsense", "ops",)
            .await
            .is_err()
    );

    // ...and an explained difference lets the cut-over through — the
    // explanation is on the record (FR-1107).
    migration::explain_difference(
        &db.pool,
        batch,
        "currency:GBP",
        "parallel-run snapshot timing — the source total predates the 15th",
        "ops",
    )
    .await
    .unwrap();
    let result = commit_res(&db, batch).await.unwrap();
    assert_eq!(result.accounts_created, 1);

    // The seam discloses the reconciliation.
    let disc = migration::seam_disclosure(&db.pool, batch).await.unwrap();
    let ct = &disc["control_totals"];
    assert_eq!(ct["reconciled"], serde_json::json!(true));
    assert_eq!(ct["explained"], serde_json::json!(1));
    assert_eq!(ct["blocking"], serde_json::json!(0));

    // The explanation is retained and attributable.
    let explained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_exceptions \
         WHERE batch_id = $1 AND kind = 'difference_explanation'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(explained, 1);
    assert!(
        sqlx::query("UPDATE migration_exceptions SET reason = 'x'")
            .execute(&db.pool)
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1107: the parallel-run tolerance — small differences are admitted,
// differences outside it block until explained.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tolerances_admit_small_differences() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    migration::set_reconciliation_tolerance(&db.pool, "balance", d("0.01"), "risk")
        .await
        .unwrap();

    // 0.005 apart — inside the tolerance: commit-ready.
    let batch = book(&db, "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", None).await;
    total(
        &db,
        batch,
        ControlTotalScope::Currency,
        None,
        "GBP",
        "1000.005000",
    )
    .await
    .unwrap();
    let report = dry(&db, batch).await.unwrap();
    assert!(report.diffs.iter().all(|x| !x.beyond_tolerance));
    assert!(report.commit_ready);
    commit_res(&db, batch).await.unwrap();

    // 0.02 apart — outside: blocking until explained.
    let batch2 = book(&db, "v2").await;
    opening(&db, batch2, "SRC-1", "GBP", "1000.00", None).await;
    total(
        &db,
        batch2,
        ControlTotalScope::Currency,
        None,
        "GBP",
        "1000.02",
    )
    .await
    .unwrap();
    let report2 = dry(&db, batch2).await.unwrap();
    assert!(!report2.commit_ready);
    assert!(commit_res(&db, batch2).await.is_err());

    // The fee tolerance is a declared parameter — fee-level parallel-run
    // reconciliation itself is a documented boundary.
    migration::set_reconciliation_tolerance(&db.pool, "fee", d("1.00"), "risk")
        .await
        .unwrap();
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'migration_tolerance_set'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(audited >= 2);
    assert!(
        migration::set_reconciliation_tolerance(&db.pool, "balance", d("-1.00"), "risk")
            .await
            .is_err()
    );
    assert!(
        migration::set_reconciliation_tolerance(&db.pool, "vibes", d("1.00"), "risk")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1107/FR-1111: accruals reconcile with their own tolerance — and
// coverage only bites when the source declared account-level totals.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn accruals_reconcile_with_their_tolerance() {
    let db = TestDb::new().await;
    seed_product(&db).await;

    // Exact: the carried accrual matches the declared figure.
    let batch = book(&db, "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", Some("2.25")).await;
    total(
        &db,
        batch,
        ControlTotalScope::Account,
        Some("SRC-1"),
        "GBP",
        "1000.00",
    )
    .await
    .unwrap();
    total(&db, batch, ControlTotalScope::Accrued, None, "GBP", "2.25")
        .await
        .unwrap();
    let report = dry(&db, batch).await.unwrap();
    assert_eq!(report.blocking, 0);
    assert!(report.commit_ready);
    commit_res(&db, batch).await.unwrap();

    // 0.05 apart, no accrual tolerance yet: blocking.
    let batch2 = book(&db, "v2").await;
    opening(&db, batch2, "SRC-2", "GBP", "500.00", Some("3.00")).await;
    total(&db, batch2, ControlTotalScope::Accrued, None, "GBP", "3.05")
        .await
        .unwrap();
    let r1 = dry(&db, batch2).await.unwrap();
    assert!(!r1.commit_ready);
    assert!(commit_res(&db, batch2).await.is_err());

    // With the accrual tolerance set, the same difference is admitted —
    // and no account-level totals were declared, so coverage is silent.
    migration::set_reconciliation_tolerance(&db.pool, "accrual", d("0.10"), "risk")
        .await
        .unwrap();
    let r2 = dry(&db, batch2).await.unwrap();
    assert!(r2.diffs.iter().all(|x| !x.beyond_tolerance));
    assert!(r2.commit_ready);
    commit_res(&db, batch2).await.unwrap();
}

// ---------------------------------------------------------------------------
// A-14: a source that cannot supply control totals bounds the migration
// by declared exception — never silently absorbed; the seam discloses.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a14_declared_exception_bounds_the_migration() {
    let db = TestDb::new().await;
    seed_product(&db).await;

    // A book with no totals and a declared exception.
    let batch = book(&db, "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", None).await;
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source could not supply control totals",
        "migration-lead",
    )
    .await
    .unwrap();
    let report = dry(&db, batch).await.unwrap();
    assert!(!report.control_totals_provided);
    assert!(
        report.note.as_deref().unwrap_or("").contains("A-14"),
        "the report states the bounding: {:?}",
        report.note
    );
    assert!(report.commit_ready);
    commit_res(&db, batch).await.unwrap();
    let disc = migration::seam_disclosure(&db.pool, batch).await.unwrap();
    assert_eq!(
        disc["control_totals"]["declared_exception"],
        serde_json::json!(true)
    );
    assert_eq!(
        disc["control_totals"]["reconciled"],
        serde_json::json!(false)
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'migration_exception_declared'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(audited >= 1);

    // Nonsense scopes and reasonless exceptions are refused.
    let batch2 = book(&db, "v2").await;
    assert!(
        migration::declare_migration_exception(&db.pool, batch2, "vibes", "r", "a")
            .await
            .is_err()
    );
    assert!(
        migration::declare_migration_exception(&db.pool, batch2, "control_totals", "   ", "a")
            .await
            .is_err()
    );

    // A book with no totals and no exception is refused (FR-1111,
    // WS 2.5 item 5) — disclosure alone no longer carries the scoping;
    // parity or an explicit A-14 exception is required before cut-over.
    let batch3 = book(&db, "v3").await;
    opening(&db, batch3, "SRC-1", "GBP", "10.00", None).await;
    let err = commit_res(&db, batch3).await.unwrap_err().to_string();
    assert!(
        err.to_lowercase().contains("control totals"),
        "the refusal is actionable: {err}"
    );
}

// ---------------------------------------------------------------------------
// FR-1113/FR-1112: the mapping is versioned, retained and attributable —
// and an unmapped control total fails the stage.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mapping_is_versioned_retained_attributable() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "v7-attributable").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00", None).await;
    total(
        &db,
        batch,
        ControlTotalScope::Account,
        Some("SRC-1"),
        "GBP",
        "1000.00",
    )
    .await
    .unwrap();

    let report = dry(&db, batch).await.unwrap();
    assert_eq!(report.mapping_version, "v7-attributable");

    // Retained on the batch, attributable to the receiver...
    let row: (String, String) =
        sqlx::query_as("SELECT mapping_version, actor FROM migration_batches WHERE id = $1")
            .bind(batch)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.0, "v7-attributable");
    assert_eq!(row.1, "migration-lead");
    // ...and in the reception audit.
    let audited: String = sqlx::query_scalar(
        "SELECT detail->>'mapping_version' FROM audit_log \
         WHERE action = 'migration_book_received' AND entity_id = $1",
    )
    .bind(batch.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, "v7-attributable");

    // FR-1112: a control total for an account the book does not carry fails.
    assert!(
        total(
            &db,
            batch,
            ControlTotalScope::Account,
            Some("SRC-9"),
            "GBP",
            "10.00"
        )
        .await
        .is_err()
    );

    // A book without a mapping version is not received.
    assert!(
        migration::receive_book(
            &db.pool,
            ReceiveBookRequest {
                tenant: "platform".into(),
                source_name: "legacy-bank".into(),
                cutover_date: date("2026-03-01"),
                mapping_version: "   ".into(),
                actor: "migration-lead".into(),
            },
        )
        .await
        .is_err()
    );
}
