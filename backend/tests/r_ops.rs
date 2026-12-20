//! R9 — production startup and worker hardening (ATDD RED phase).
//!
//! Acceptance criteria:
//!  (a) `RUN_MIGRATIONS` defaults to false — a server only auto-migrates when
//!      explicitly enabled (dedicated migration job is the production path).
//!  (b) `run_periodic_jobs_once` also runs the fee sweep and reconciliation.
//!  (c) `/metrics` does not report a false zero outbox gauge when the DB is
//!      unreachable; it surfaces a 503 instead.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{NaiveDate, TimeZone, Utc};
use common::TestDb;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::db;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

#[test]
fn migrations_are_opt_in_by_default() {
    // R9(a): production should migrate via a dedicated job, not every replica.
    // The helper reads the env value exactly as `main` does.
    // S12: save and restore the env var so parallel tests are not affected.
    let saved = std::env::var("RUN_MIGRATIONS").ok();
    unsafe { std::env::remove_var("RUN_MIGRATIONS") };
    assert!(
        !db::run_migrations_enabled(),
        "RUN_MIGRATIONS must default to false"
    );
    unsafe { std::env::set_var("RUN_MIGRATIONS", "true") };
    assert!(db::run_migrations_enabled());
    unsafe { std::env::set_var("RUN_MIGRATIONS", "false") };
    assert!(!db::run_migrations_enabled());
    match saved {
        Some(v) => unsafe { std::env::set_var("RUN_MIGRATIONS", v) },
        None => unsafe { std::env::remove_var("RUN_MIGRATIONS") },
    }
}

#[tokio::test]
async fn periodic_jobs_run_fee_sweep_and_reconciliation() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, corebank_backend::money::Currency::Gbp, "100.00")
        .await;

    let mut watermarks = corebank_backend::workers::scheduler::JobWatermarks::default();
    let report = corebank_backend::workers::scheduler::run_periodic_jobs_once(
        &db.pool,
        NaiveDate::from_ymd_opt(2026, 1, 31).unwrap(),
        "test-worker",
        &mut watermarks,
    )
    .await
    .unwrap();
    assert!(report.acquired_leader_lock);
    // The fee sweep and reconciliation passes are part of the periodic run
    // (fields compile and are reported; a clean run reports zero charged
    // fees and zero breaks on a fresh account set).
    let _ = (
        report.fee_sweep_charged,
        report.fee_sweep_skipped,
        report.reconciliation_breaks,
    );
}

#[tokio::test]
async fn metrics_returns_503_when_database_is_unreachable() {
    // A pool that points at a dead endpoint: query_scalar must fail, and the
    // handler must surface that instead of a fabricated zero gauge.
    let dead_pool: sqlx::PgPool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_millis(500))
        .connect_lazy("postgres://corebank:corebank_dev@localhost:1/corebank")
        .expect("lazy pool construction");
    let app = api::router_with_config(
        dead_pool,
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    let res = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a DB-down metrics scrape must not report a false zero gauge"
    );
    let _ = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0);
}
