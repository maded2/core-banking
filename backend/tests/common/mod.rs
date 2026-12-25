//! Acceptance-test harness.
//!
//! Every test gets its own isolated Postgres schema on the shared ledger
//! database (the `make up` postgres:16 on port 5432), applies the
//! versioned migrations (`backend/migrations/`) to it, and drops the
//! schema afterwards. Tests never see each other's data and can run in
//! parallel.
//!
//! Set `DATABASE_URL` to override the default.

#![allow(dead_code)]

pub mod authority_helpers;
pub mod outbox_helpers;

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::postgres::{PgConnection, PgPool, PgPoolOptions};
use sqlx::{Connection, Executor};
use uuid::Uuid;

use corebank_backend::db;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};

static SCHEMA_COUNTER: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_DATABASE_URL: &str = "postgres://corebank:corebank_dev@localhost:5432/corebank";

/// Append `-c search_path=<schema>` to a PostgreSQL connection URL,
/// preserving any existing query parameters (e.g. `?sslmode=prefer`) and
/// URL fragments.
pub fn pin_search_path_url(url: &str, schema: &str) -> String {
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let sep = if base.contains('?') { '&' } else { '?' };
    match fragment {
        Some(f) => format!("{base}{sep}options=-c%20search_path%3D{schema}#{f}"),
        None => format!("{base}{sep}options=-c%20search_path%3D{schema}"),
    }
}

pub struct TestDb {
    pub pool: PgPool,
    schema: String,
    url: String,
}

impl TestDb {
    /// Create an isolated schema, apply the schema DDL, return a pool that
    /// is pinned to that schema via `search_path`.
    pub async fn new() -> Self {
        Self::with_max_connections(5).await
    }

    /// Create an isolated schema with an explicit pool size (for high-actor
    /// concurrency suites so pool contention does not serialize racers).
    pub async fn with_max_connections(max_connections: u32) -> Self {
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| DEFAULT_DATABASE_URL.into());
        Self::from_url_with_max_connections(&url, max_connections).await
    }

    pub async fn from_url_with_max_connections(url: &str, max_connections: u32) -> Self {
        let n = SCHEMA_COUNTER.fetch_add(1, Ordering::SeqCst);
        let schema = format!("acct_{:x}_{}", std::process::id(), n);

        let mut conn = PgConnection::connect(url)
            .await
            .expect("connect to ledger db");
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
        db::apply_schema(&mut conn).await.expect("apply migrations");
        conn.close().await.ok();

        // Pin every pooled connection to the isolated schema via the
        // Postgres `options` startup parameter.
        let url_pinned = pin_search_path_url(url, &schema);
        let pool = PgPoolOptions::new()
            .min_connections(0)
            .max_connections(max_connections)
            .connect(&url_pinned)
            .await
            .expect("pool connect");

        TestDb {
            pool,
            schema,
            url: url.to_string(),
        }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn schema_name(&self) -> &str {
        &self.schema
    }

    /// Pre-open `count` pooled connections concurrently so subsequent
    /// `Barrier`-synchronized race tasks hit hot idle connections simultaneously
    /// instead of staggering on TCP/startup handshakes.
    pub async fn warm_connections(&self, count: usize) {
        let mut conns = Vec::with_capacity(count);
        for _ in 0..count {
            conns.push(self.pool.acquire().await.expect("warm pool acquire"));
        }
        drop(conns);
    }

    pub async fn seed_product(&self, code: &str, currencies: &[&str], pays_interest: bool) {
        self.seed_tenant_product("platform", code, currencies, pays_interest)
            .await;
    }

    pub async fn seed_tenant_product(
        &self,
        tenant_key: &str,
        code: &str,
        currencies: &[&str],
        pays_interest: bool,
    ) {
        let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
        sqlx::query(
            "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
             eligible_currencies, fee_schedule, min_balance) \
             VALUES ($1, $2, $3, $3, $4, $5, '{}', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(tenant_key)
        .bind(code)
        .bind(pays_interest)
        .bind(&eligible)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn open_account(&self, product: &str) -> Uuid {
        accounts::open_account(
            &self.pool,
            OpenAccountRequest {
                product_code: product.into(),
                legal_owner: Uuid::now_v7(),
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: date("2026-01-01"),
                actor: "test".into(),
            },
        )
        .await
        .unwrap()
        .account
        .id
    }

    pub async fn fund_cleared(&self, account: Uuid, ccy: Currency, amount: &str) -> Uuid {
        let m = deposits::deposit(
            &self.pool,
            DepositRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: account,
                money: Money::new(d(amount), ccy).unwrap(),
                channel: "opening".into(),
                counterparty: None,
                value_date: date("2026-01-01"),
                booking_date: date("2026-01-01"),
                source_of_funds: None,
                actor: "test".into(),
            },
        )
        .await
        .unwrap();
        deposits::clear_deposit(&self.pool, m.id, "sys")
            .await
            .unwrap();
        m.id
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Best-effort non-blocking cleanup: do NOT `.join()` here, because
        // `self.pool` is dropped *after* `Drop::drop` returns and any
        // queued `sqlx` ROLLBACK tasks need the test's tokio runtime to keep
        // running so they release locks before `DROP SCHEMA CASCADE` runs.
        let schema = self.schema.clone();
        let url = self.url.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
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

pub fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

pub fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

pub fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}
