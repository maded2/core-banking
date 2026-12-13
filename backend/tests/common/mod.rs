//! Acceptance-test harness.
//!
//! Every test gets its own isolated Postgres schema on the shared ledger
//! database (localemu RDS), applies `backend/schema.sql` to it, and drops
//! the schema afterwards. Tests never see each other's data and can run
//! in parallel.
//!
//! Set `DATABASE_URL` to override the default (localemu RDS endpoint).

use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::{PgConnection, PgPool, PgPoolOptions};
use sqlx::{Connection, Executor};

use corebank_backend::db;

static SCHEMA_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TestDb {
    pub pool: PgPool,
    schema: String,
}

impl TestDb {
    /// Create an isolated schema, apply the schema DDL, return a pool that
    /// is pinned to that schema via `search_path`.
    pub async fn new() -> Self {
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://corebank:corebank_dev@localhost:33449/corebank".into()
        });
        let n = SCHEMA_COUNTER.fetch_add(1, Ordering::SeqCst);
        let schema = format!("acct_{:x}_{}", std::process::id(), n);

        let mut conn = PgConnection::connect(&url).await.expect("connect to ledger db");
        // The schema name is pid+counter, so it can only collide with a
        // remnant of a *dead* process whose pid was reused (a killed run
        // never reaches Drop). Dropping first makes the harness
        // self-healing; it can never touch a live test's schema, because
        // pids are unique among live processes.
        conn.execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
            .await
            .expect("drop leaked test schema");
        conn.execute(format!("CREATE SCHEMA {schema}").as_str())
            .await
            .expect("create test schema");
        conn.execute(format!("SET search_path TO {schema}").as_str())
            .await
            .expect("set search_path");
        conn.execute(db::SCHEMA_SQL).await.expect("apply schema.sql");
        conn.close().await.ok();

        // Pin every pooled connection to the isolated schema via the
        // Postgres `options` startup parameter.
        let url_pinned = format!("{url}?options=-c%20search_path%3D{schema}");
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(&url_pinned)
            .await
            .expect("pool connect");

        TestDb { pool, schema }
    }

    pub fn url(&self) -> String {
        std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://corebank:corebank_dev@localhost:33449/corebank".into()
        })
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Best-effort cleanup. A killed process never reaches Drop, so
        // its schemas can leak; TestDb::new drops-if-exists before
        // creating, which makes any such leak harmless.
        let schema = self.schema.clone();
        let url = self.url();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                if let Ok(mut conn) = PgConnection::connect(&url).await {
                    let _ = conn
                        .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
                        .await;
                }
            });
        });
    }
}
