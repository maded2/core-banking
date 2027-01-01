use std::collections::{BTreeMap, HashMap};
use std::env;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use sqlx::PgConnection;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use uuid::Uuid;

use crate::error::{Error, Result};

/// The canonical migration set. `sqlx::migrate!` reads `./migrations` at
/// compile time, but Cargo does not track that directory for incremental
/// builds — after adding a migration *file* without touching crate source,
/// the macro can keep the previously-embedded set until the library is
/// recompiled (e.g. `touch src/db.rs`). Clean/CI builds are unaffected.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// L-2: canonical parser for `ALLOW_INSECURE_DEV_AUTH` so startup and runtime
/// fail-closed guards share one definition.
pub fn allow_insecure_dev_auth() -> bool {
    env::var("ALLOW_INSECURE_DEV_AUTH")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

tokio::task_local! {
    static ACTIVE_TENANT_KEY: String;
}

static TENANT_SCOPE_EVER_USED: AtomicBool = AtomicBool::new(false);

/// Bind `tenant_key` to the current async task scope so every PostgreSQL
/// connection acquired from a [`PgPool`] (via `pool.acquire()`,
/// [`begin_scoped_tx`], or direct query execution) binds `app.tenant_key`
/// under fail-closed RLS (`corebank_app`), and unscoped checkouts reset
/// `app.tenant_key` to `""`.
pub async fn with_tenant_scope<F>(tenant_key: impl Into<String>, fut: F) -> F::Output
where
    F: std::future::Future,
{
    TENANT_SCOPE_EVER_USED.store(true, Ordering::Release);
    ACTIVE_TENANT_KEY.scope(tenant_key.into(), fut).await
}

/// Return the tenant key bound to the current async task scope, if any.
pub fn current_tenant_scope() -> Option<String> {
    ACTIVE_TENANT_KEY.try_with(Clone::clone).ok()
}

/// H-2: bind the current PostgreSQL transaction to `tenant_key` using
/// transaction-local `app.tenant_key` so Row-Level Security (RLS) policies
/// enforce tenant isolation at the database layer.
///
/// Uses parameterized `set_config(..., true)` (equivalent to `SET LOCAL`)
/// to avoid string interpolation and ensure the setting resets automatically
/// when the transaction commits or rolls back.
pub async fn set_tenant_context(conn: &mut PgConnection, tenant_key: &str) -> Result<()> {
    sqlx::query("SELECT set_config('app.tenant_key', $1, true)")
        .bind(tenant_key)
        .execute(conn)
        .await?;
    Ok(())
}

/// H-1: open a PostgreSQL transaction and immediately bind `app.tenant_key`
/// so fail-closed RLS policies apply for the lifetime of the transaction.
pub async fn begin_tenant_tx<'a>(
    pool: &'a PgPool,
    tenant_key: &str,
) -> Result<sqlx::Transaction<'a, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    set_tenant_context(&mut tx, tenant_key).await?;
    Ok(tx)
}

/// Open a PostgreSQL transaction and, when a task-local tenant scope is active,
/// bind transaction-local `app.tenant_key` (`SET LOCAL`) so fail-closed RLS
/// works identically under direct pools and PgBouncer transaction pooling.
pub async fn begin_scoped_tx(pool: &PgPool) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    if let Some(tenant_key) = current_tenant_scope() {
        set_tenant_context(&mut tx, &tenant_key).await?;
    }
    Ok(tx)
}

/// Attach `after_connect` and `before_acquire` hooks to synchronize session
/// `app.tenant_key` with [`current_tenant_scope`] whenever task-scoped tenancy
/// has been activated in this process, preventing cross-request leakage and
/// allowing standalone `PgPool` queries under `corebank_app` fail-closed RLS.
pub fn configure_tenant_pool_options(builder: PgPoolOptions) -> PgPoolOptions {
    builder
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                if TENANT_SCOPE_EVER_USED.load(Ordering::Acquire) {
                    let tenant = current_tenant_scope().unwrap_or_default();
                    sqlx::query("SELECT set_config('app.tenant_key', $1, false)")
                        .bind(tenant)
                        .execute(conn)
                        .await?;
                }
                Ok(())
            })
        })
        .before_acquire(|conn, _meta| {
            Box::pin(async move {
                if TENANT_SCOPE_EVER_USED.load(Ordering::Acquire) {
                    let tenant = current_tenant_scope().unwrap_or_default();
                    if sqlx::query("SELECT set_config('app.tenant_key', $1, false)")
                        .bind(tenant)
                        .execute(conn)
                        .await
                        .is_err()
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
        })
}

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
/// Uses `rsplit_once('@')` on the authority component so passwords containing `@`
/// are never leaked (M-5).
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path_part) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let Some((_userinfo, host_part)) = authority.rsplit_once('@') else {
        return url.to_string();
    };
    format!("{scheme}://***:***@{host_part}{path_part}")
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
    let opts = PgConnectOptions::from_str(database_url)?.ssl_mode(cfg.ssl_mode);
    let mut builder = configure_tenant_pool_options(PgPoolOptions::new())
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

/// Deterministic FNV-1a 64-bit hash for consistent tenant-to-shard routing
/// when no explicit `TENANT_SHARDS` override is configured.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Multi-shard PostgreSQL pool router keyed by `tenant_key` (`DR-20`, `TR-15`).
///
/// Each shard is an independent `PgPool` (which internally uses PostgreSQL
/// declarative partitioning on high-volume tables). When only a single database
/// is configured, `ShardRouter::single(pool)` wraps it as `"default"` so all
/// callers and tests work uniformly.
#[derive(Clone, Debug)]
pub struct ShardRouter {
    shards: BTreeMap<String, PgPool>,
    shard_ids: Vec<String>,
    default_shard: String,
    tenant_overrides: BTreeMap<String, String>,
    account_cache: Arc<RwLock<HashMap<Uuid, String>>>,
}

impl ShardRouter {
    /// Wrap a single `PgPool` as a one-shard router (`"default"`).
    pub fn single(pool: PgPool) -> Self {
        let mut shards = BTreeMap::new();
        shards.insert("default".to_string(), pool);
        Self {
            shards,
            shard_ids: vec!["default".to_string()],
            default_shard: "default".to_string(),
            tenant_overrides: BTreeMap::new(),
            account_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Construct a router from explicit shard pools and optional `tenant_key -> shard_id` overrides.
    pub fn from_shards(
        shards: BTreeMap<String, PgPool>,
        default_shard: impl Into<String>,
        tenant_overrides: BTreeMap<String, String>,
    ) -> Result<Self> {
        if shards.is_empty() {
            return Err(Error::validation("ShardRouter requires at least one shard"));
        }
        let default_shard = default_shard.into();
        if !shards.contains_key(&default_shard) {
            return Err(Error::validation(format!(
                "default shard '{default_shard}' is not present in shard map"
            )));
        }
        for (tenant, shard_id) in &tenant_overrides {
            if !shards.contains_key(shard_id) {
                return Err(Error::validation(format!(
                    "tenant '{tenant}' mapped to unknown shard '{shard_id}'"
                )));
            }
        }
        let shard_ids = shards.keys().cloned().collect();
        Ok(Self {
            shards,
            shard_ids,
            default_shard,
            tenant_overrides,
            account_cache: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Build a `ShardRouter` from `SHARD_URLS` (JSON `{"shard_id": "postgres://..."}`)
    /// and `TENANT_SHARDS` (JSON `{"tenant_key": "shard_id"}`), falling back to
    /// `default_database_url` as `"default"` when `SHARD_URLS` is unset or empty.
    pub async fn from_env(default_database_url: &str, cfg: DatabaseConfig) -> Result<Self> {
        let shard_urls_raw = env::var("SHARD_URLS").ok().filter(|s| !s.trim().is_empty());
        let mut url_map: BTreeMap<String, String> = match shard_urls_raw {
            Some(raw) => serde_json::from_str(&raw)
                .map_err(|e| Error::validation(format!("invalid SHARD_URLS JSON: {e}")))?,
            None => {
                let mut m = BTreeMap::new();
                m.insert("default".to_string(), default_database_url.to_string());
                m
            }
        };
        if url_map.is_empty() {
            url_map.insert("default".to_string(), default_database_url.to_string());
        }

        let tenant_overrides: BTreeMap<String, String> = match env::var("TENANT_SHARDS")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            Some(raw) => serde_json::from_str(&raw)
                .map_err(|e| Error::validation(format!("invalid TENANT_SHARDS JSON: {e}")))?,
            None => BTreeMap::new(),
        };

        let mut shards = BTreeMap::new();
        for (shard_id, url) in &url_map {
            let pool = connect_with_config(url, cfg.clone()).await?;
            shards.insert(shard_id.clone(), pool);
        }

        let default_shard = if shards.contains_key("default") {
            "default".to_string()
        } else {
            shards.keys().next().cloned().expect("non-empty shards")
        };

        Self::from_shards(shards, default_shard, tenant_overrides)
    }

    /// Resolve the shard ID for `tenant_key`.
    pub fn shard_id_for_tenant(&self, tenant_key: &str) -> &str {
        if let Some(id) = self.tenant_overrides.get(tenant_key) {
            return id.as_str();
        }
        if self.shard_ids.len() == 1 {
            return self.default_shard.as_str();
        }
        let idx = (fnv1a_64(tenant_key.as_bytes()) as usize) % self.shard_ids.len();
        self.shard_ids[idx].as_str()
    }

    /// Return the `PgPool` owning `tenant_key`.
    pub fn pool_for_tenant(&self, tenant_key: &str) -> &PgPool {
        let shard_id = self.shard_id_for_tenant(tenant_key);
        &self.shards[shard_id]
    }

    /// Return the default/primary shard `PgPool`.
    pub fn default_pool(&self) -> &PgPool {
        &self.shards[&self.default_shard]
    }

    /// Iterate over all `(shard_id, pool)` pairs in deterministic order.
    pub fn all_shards(&self) -> impl Iterator<Item = (&str, &PgPool)> {
        self.shards.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Number of configured physical shards.
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Maximum number of entries cached in `account_cache` (M-4).
    const MAX_ACCOUNT_CACHE_ENTRIES: usize = 50_000;

    /// Record an `account_id -> shard_id` mapping in the bounded in-memory cache.
    pub fn cache_account_shard(&self, account_id: Uuid, shard_id: impl Into<String>) {
        if let Ok(mut guard) = self.account_cache.write() {
            if guard.len() >= Self::MAX_ACCOUNT_CACHE_ENTRIES && !guard.contains_key(&account_id) {
                // Evict half the map to bound memory deterministically without
                // introducing an external LRU dependency.
                let to_drop: Vec<Uuid> = guard
                    .keys()
                    .take(Self::MAX_ACCOUNT_CACHE_ENTRIES / 2)
                    .copied()
                    .collect();
                for key in to_drop {
                    guard.remove(&key);
                }
            }
            guard.insert(account_id, shard_id.into());
        }
    }

    /// Resolve the `PgPool` owning `account_id`, using the cache or probing shards.
    pub async fn pool_for_account(&self, account_id: Uuid) -> Result<&PgPool> {
        if self.shards.len() == 1 {
            return Ok(self.default_pool());
        }
        if let Ok(guard) = self.account_cache.read()
            && let Some(shard_id) = guard.get(&account_id)
            && let Some(pool) = self.shards.get(shard_id)
        {
            return Ok(pool);
        }
        for (shard_id, pool) in &self.shards {
            let exists: Option<i32> =
                sqlx::query_scalar("SELECT 1 FROM accounts WHERE id = $1 LIMIT 1")
                    .bind(account_id)
                    .fetch_optional(pool)
                    .await?;
            if exists.is_some() {
                self.cache_account_shard(account_id, shard_id.clone());
                return Ok(pool);
            }
        }
        Err(Error::NotFound(format!("account {account_id}")))
    }

    /// Apply versioned migrations to every shard in the router.
    pub async fn apply_schema_all(&self) -> Result<()> {
        for pool in self.shards.values() {
            apply_schema_pool(pool).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::redact_url;

    #[test]
    fn redact_url_masks_passwords_including_at_signs() {
        assert_eq!(
            redact_url("postgres://app:s3cr@t@db.internal:5432/corebank"),
            "postgres://***:***@db.internal:5432/corebank"
        );
        assert_eq!(
            redact_url("http://localhost:8080/healthz"),
            "http://localhost:8080/healthz"
        );
    }
}
