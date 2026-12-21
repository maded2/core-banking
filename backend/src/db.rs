use std::env;
use std::str::FromStr;
use std::time::Duration;

use sqlx::PgConnection;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};

use crate::error::{Error, Result};

/// The canonical migration set. `sqlx::migrate!` reads `./migrations` at
/// compile time, but Cargo does not track that directory for incremental
/// builds — after adding a migration *file* without touching crate source,
/// the macro can keep the previously-embedded set until the library is
/// recompiled (e.g. `touch src/db.rs`). Clean/CI builds are unaffected.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Runtime pool and TLS configuration for the ledger database (WS 4.1).
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub max_connections: u32,
    pub min_connections: u32,
    pub acquire_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub ssl_mode: PgSslMode,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            max_connections: 20,
            min_connections: 2,
            acquire_timeout: Duration::from_secs(10),
            idle_timeout: Some(Duration::from_secs(300)),
            ssl_mode: PgSslMode::Prefer,
        }
    }
}

impl DatabaseConfig {
    pub fn from_env() -> Result<Self> {
        let mut cfg = Self::default();
        if let Ok(v) = env::var("DB_MAX_CONNECTIONS") {
            cfg.max_connections = v
                .parse()
                .map_err(|_| Error::validation("DB_MAX_CONNECTIONS must be a positive integer"))?;
        }
        if let Ok(v) = env::var("DB_MIN_CONNECTIONS") {
            cfg.min_connections = v.parse().map_err(|_| {
                Error::validation("DB_MIN_CONNECTIONS must be a non-negative integer")
            })?;
        }
        if let Ok(v) = env::var("DB_ACQUIRE_TIMEOUT_SECS") {
            let secs: u64 = v
                .parse()
                .map_err(|_| Error::validation("DB_ACQUIRE_TIMEOUT_SECS must be an integer"))?;
            cfg.acquire_timeout = Duration::from_secs(secs);
        }
        if let Ok(v) = env::var("DB_IDLE_TIMEOUT_SECS") {
            let secs: u64 = v
                .parse()
                .map_err(|_| Error::validation("DB_IDLE_TIMEOUT_SECS must be an integer"))?;
            cfg.idle_timeout = Some(Duration::from_secs(secs));
        }
        if let Ok(v) = env::var("DB_SSL_MODE") {
            cfg.ssl_mode = PgSslMode::from_str(&v)
                .map_err(|_| Error::validation(format!("invalid DB_SSL_MODE '{v}'")))?;
        }
        Ok(cfg)
    }
}

/// Redact userinfo credentials from a PostgreSQL or Pulsar URL before logging.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let Some((_userinfo, host_part)) = rest.split_once('@') else {
        return url.to_string();
    };
    format!("{scheme}://***:***@{host_part}")
}

/// R9: migrations are opt-in at server start. Production deployments run
/// them as a dedicated migration job; replicas default to `false` so a
/// rolling deploy never races DDL. Set `RUN_MIGRATIONS=true` only on a
/// single bootstrap instance.
pub fn run_migrations_enabled() -> bool {
    std::env::var("RUN_MIGRATIONS")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

/// Connect to the ledger database (TR-05: PostgreSQL) with default pool settings.
pub async fn connect(database_url: &str) -> Result<PgPool> {
    connect_with_config(database_url, DatabaseConfig::default()).await
}

/// Connect to the ledger database with explicit pool and SSL configuration.
pub async fn connect_with_config(database_url: &str, cfg: DatabaseConfig) -> Result<PgPool> {
    let mut opts = PgConnectOptions::from_str(database_url)?;
    if env::var("DB_SSL_MODE").is_ok() {
        opts = opts.ssl_mode(cfg.ssl_mode);
    }
    let mut builder = PgPoolOptions::new()
        .max_connections(cfg.max_connections)
        .min_connections(cfg.min_connections)
        .acquire_timeout(cfg.acquire_timeout);
    if let Some(idle) = cfg.idle_timeout {
        builder = builder.idle_timeout(idle);
    }
    let pool = builder.connect_with(opts).await?;
    Ok(pool)
}

/// Apply versioned migrations to an existing connection (idempotent).
pub async fn apply_schema(conn: &mut PgConnection) -> Result<()> {
    MIGRATOR.run(conn).await?;
    Ok(())
}

/// Apply versioned migrations to a pool (idempotent).
pub async fn apply_schema_pool(pool: &PgPool) -> Result<()> {
    MIGRATOR.run(pool).await?;
    Ok(())
}
