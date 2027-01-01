use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::IntoResponse as _;
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::api::error::ApiError;
use crate::api::routes::AppState;

type HmacSha256 = Hmac<Sha256>;

/// Minimum length in bytes for `AUTH_HMAC_SECRET` in non-dev deployments (C-1).
pub const MIN_AUTH_SECRET_LEN: usize = 32;

/// Maximum accepted clock skew in seconds for `x-auth-timestamp` (C-1).
pub const MAX_AUTH_CLOCK_SKEW_SECS: i64 = 60;

/// Maximum number of nonces retained in the in-memory replay cache
/// (16 shards x 16,000 entries = 256,000, so the 10,000 per-tenant cap is reachable
/// without a single tenant starving sibling tenants in the same bucket).
const MAX_REPLAY_CACHE_ENTRIES: usize = 256_000;

/// Number of lock-sharded buckets inside `ReplayCache` (P1-1).
const REPLAY_CACHE_SHARDS: usize = 16;

/// Maximum nonces retained per shard bucket.
const MAX_REPLAY_ENTRIES_PER_SHARD: usize = MAX_REPLAY_CACHE_ENTRIES / REPLAY_CACHE_SHARDS;

/// M-1: maximum active replay entries allowed per tenant prefix so one
/// high-volume tenant cannot starve other tenants out of the shared cache.
const MAX_REPLAY_ENTRIES_PER_TENANT: usize = 10_000;

/// M-2: maximum byte length accepted for identity, nonce, and idempotency headers.
pub const MAX_AUTH_HEADER_LEN: usize = 256;

/// P2-2: pluggable nonce replay-protection backend (in-memory for single-pod
/// deployments; Redis `SET ... EX ... NX` for multi-pod Kubernetes clusters).
pub trait ReplayStore: Send + Sync {
    fn check_and_insert(&self, nonce: &str, now: i64, ttl_secs: i64) -> bool;

    fn check_and_insert_async<'a>(
        &'a self,
        nonce: &'a str,
        now: i64,
        ttl_secs: i64,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.check_and_insert(nonce, now, ttl_secs) })
    }
}

#[derive(Debug, Default)]
struct ReplayBucket {
    seen: HashMap<String, i64>,
    tenant_counts: HashMap<String, usize>,
}

impl ReplayBucket {
    fn prune_expired(&mut self, now: i64) {
        let tenant_counts = &mut self.tenant_counts;
        self.seen.retain(|k, exp| {
            if *exp < now {
                if let Some((tenant, _)) = k.split_once('\u{1f}')
                    && let Some(cnt) = tenant_counts.get_mut(tenant)
                {
                    if *cnt <= 1 {
                        tenant_counts.remove(tenant);
                    } else {
                        *cnt -= 1;
                    }
                }
                false
            } else {
                true
            }
        });
    }
}

fn fnv1a_hash(bytes: &[u8]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h as usize
}

/// P1-1 / M-1: lock-sharded, bounded in-memory replay cache with O(1)
/// per-tenant quota tracking. Shards by tenant prefix (when present) so
/// each tenant's counter stays exact inside a single bucket lock.
#[derive(Debug, Clone)]
pub struct ReplayCache {
    buckets: Arc<Vec<Mutex<ReplayBucket>>>,
}

impl Default for ReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayCache {
    pub fn new() -> Self {
        let buckets = (0..REPLAY_CACHE_SHARDS)
            .map(|_| Mutex::new(ReplayBucket::default()))
            .collect();
        Self {
            buckets: Arc::new(buckets),
        }
    }

    /// Record `nonce` until `now + ttl_secs`. Returns `false` if already seen
    /// and unexpired (replay), or if the shard or tenant quota is saturated.
    pub fn check_and_insert(&self, nonce: &str, now: i64, ttl_secs: i64) -> bool {
        let tenant_opt = nonce.split_once('\u{1f}').map(|(t, _)| t);
        let shard_key = tenant_opt.unwrap_or(nonce);
        let idx = fnv1a_hash(shard_key.as_bytes()) % self.buckets.len();
        let Ok(mut bucket) = self.buckets[idx].lock() else {
            return false;
        };

        // L-5: opportunistically prune expired nonces once past 80% capacity
        // to avoid sudden sweep spikes right at the hard cap.
        if bucket.seen.len() >= (MAX_REPLAY_ENTRIES_PER_SHARD * 4) / 5 {
            bucket.prune_expired(now);
            if bucket.seen.len() >= MAX_REPLAY_ENTRIES_PER_SHARD {
                return false;
            }
        }

        if let Some(&exp) = bucket.seen.get(nonce) {
            if exp >= now {
                return false;
            }
            // Expired entry for the exact same key: refresh expiry in place
            // without changing the tenant count.
            bucket.seen.insert(nonce.to_string(), now + ttl_secs);
            return true;
        }

        if let Some(tenant) = tenant_opt {
            let current = bucket.tenant_counts.get(tenant).copied().unwrap_or(0);
            if current >= MAX_REPLAY_ENTRIES_PER_TENANT {
                // Prune before rejecting so expired nonces release quota immediately.
                bucket.prune_expired(now);
                let after = bucket.tenant_counts.get(tenant).copied().unwrap_or(0);
                if after >= MAX_REPLAY_ENTRIES_PER_TENANT {
                    return false;
                }
            }
            *bucket.tenant_counts.entry(tenant.to_string()).or_insert(0) += 1;
        }

        bucket.seen.insert(nonce.to_string(), now + ttl_secs);
        true
    }
}

impl ReplayStore for ReplayCache {
    fn check_and_insert(&self, nonce: &str, now: i64, ttl_secs: i64) -> bool {
        ReplayCache::check_and_insert(self, nonce, now, ttl_secs)
    }
}

/// Maximum retired keys accepted in `AUTH_HMAC_RETIRED_KEYS` to bound worst-case
/// verification work when `x-auth-key-id` is omitted.
pub const MAX_RETIRED_AUTH_KEYS: usize = 8;

/// Maximum byte length for key identifiers (`AUTH_HMAC_KEY_ID` / `x-auth-key-id`).
pub const MAX_AUTH_KEY_ID_LEN: usize = 64;

fn validate_key_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("key_id must not be empty".to_string());
    }
    if trimmed.len() > MAX_AUTH_KEY_ID_LEN {
        return Err(format!(
            "key_id exceeds maximum length of {MAX_AUTH_KEY_ID_LEN} bytes"
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || b == b'|')
    {
        return Err("key_id must contain printable ASCII characters without spaces or '|'".into());
    }
    Ok(trimmed.to_string())
}

/// Key ring supporting zero-downtime `AUTH_HMAC_SECRET` rotation across API
/// replicas and Back Office / gateway clients.
#[derive(Debug, Clone)]
pub struct AuthKeyRing {
    active_key_id: String,
    active_key: Vec<u8>,
    retired_keys: BTreeMap<String, Vec<u8>>,
}

impl AuthKeyRing {
    pub fn single(key_id: impl Into<String>, secret: Vec<u8>) -> Self {
        Self {
            active_key_id: key_id.into(),
            active_key: secret,
            retired_keys: BTreeMap::new(),
        }
    }

    pub fn with_retired(
        active_key_id: impl Into<String>,
        active_key: Vec<u8>,
        retired: BTreeMap<String, Vec<u8>>,
    ) -> Result<Self, String> {
        let active_id = validate_key_id(&active_key_id.into())?;
        let mut cleaned = BTreeMap::new();
        for (k, v) in retired {
            let kid = validate_key_id(&k)?;
            if kid != active_id {
                cleaned.insert(kid, v);
            }
        }
        if cleaned.len() > MAX_RETIRED_AUTH_KEYS {
            return Err(format!(
                "AUTH_HMAC_RETIRED_KEYS contains {} keys; maximum allowed is {MAX_RETIRED_AUTH_KEYS}",
                cleaned.len()
            ));
        }
        Ok(Self {
            active_key_id: active_id,
            active_key,
            retired_keys: cleaned,
        })
    }

    pub fn active_key_id(&self) -> &str {
        &self.active_key_id
    }

    pub fn active_key(&self) -> &[u8] {
        &self.active_key
    }

    /// Constant-time HMAC verification against a specific `key_id` (when supplied
    /// via `x-auth-key-id`) or against the active key followed by retired keys
    /// for backwards compatibility with unversioned clients.
    pub fn verify(&self, key_id_hint: Option<&str>, payload: &[u8], sig_bytes: &[u8]) -> bool {
        let verify_with = |secret: &[u8]| -> bool {
            let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
            mac.update(payload);
            mac.verify_slice(sig_bytes).is_ok()
        };
        if let Some(kid) = key_id_hint {
            if kid == self.active_key_id {
                return verify_with(&self.active_key);
            }
            return self
                .retired_keys
                .get(kid)
                .is_some_and(|secret| verify_with(secret));
        }
        if verify_with(&self.active_key) {
            return true;
        }
        self.retired_keys.values().any(|secret| verify_with(secret))
    }
}

/// Build an [`AuthKeyRing`] from `AUTH_HMAC_SECRET`, optional `AUTH_HMAC_KEY_ID`
/// (default `"1"`), and optional `AUTH_HMAC_RETIRED_KEYS` JSON object.
pub fn auth_keyring_from_env(
    listen_addr: std::net::SocketAddr,
) -> Result<Option<AuthKeyRing>, String> {
    let allow_insecure_dev = crate::db::allow_insecure_dev_auth();
    let secret = std::env::var("AUTH_HMAC_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(String::into_bytes);
    let key_id = std::env::var("AUTH_HMAC_KEY_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let retired_json = std::env::var("AUTH_HMAC_RETIRED_KEYS")
        .ok()
        .filter(|s| !s.trim().is_empty());
    build_auth_keyring(
        listen_addr,
        secret,
        key_id.as_deref(),
        retired_json.as_deref(),
        allow_insecure_dev,
    )
}

pub fn build_auth_keyring(
    listen_addr: std::net::SocketAddr,
    auth_secret: Option<Vec<u8>>,
    key_id: Option<&str>,
    retired_json: Option<&str>,
    allow_insecure_dev: bool,
) -> Result<Option<AuthKeyRing>, String> {
    require_secure_listen_or_secret_with_flag(
        listen_addr,
        auth_secret.as_deref(),
        allow_insecure_dev,
    )?;
    let Some(active_secret) = auth_secret.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let active_id = validate_key_id(key_id.unwrap_or("1"))?;
    let mut retired = BTreeMap::new();
    if let Some(raw) = retired_json {
        let parsed: BTreeMap<String, String> = serde_json::from_str(raw)
            .map_err(|e| format!("invalid AUTH_HMAC_RETIRED_KEYS JSON: {e}"))?;
        for (k, v) in parsed {
            let kid = validate_key_id(&k)?;
            if v.is_empty() {
                return Err(format!(
                    "retired auth key '{kid}' in AUTH_HMAC_RETIRED_KEYS must not be empty"
                ));
            }
            if !allow_insecure_dev && v.len() < MIN_AUTH_SECRET_LEN {
                return Err(format!(
                    "retired auth key '{kid}' is too short ({} bytes); minimum required is {MIN_AUTH_SECRET_LEN} bytes",
                    v.len()
                ));
            }
            retired.insert(kid, v.into_bytes());
        }
    }
    AuthKeyRing::with_retired(active_id, active_secret, retired).map(Some)
}

/// Distributed Redis RESP2 [`ReplayStore`] using atomic `SET key 1 EX ttl NX`
/// across multi-replica pods without external crate dependencies.
#[derive(Debug, Clone)]
pub struct RedisReplayStore {
    addr: String,
    username: Option<String>,
    password: Option<String>,
    db: u32,
    key_prefix: String,
    timeout: Duration,
}

impl RedisReplayStore {
    pub fn from_url(url: &str) -> Result<Self, String> {
        let trimmed = url.trim();
        let rest = trimmed.strip_prefix("redis://").ok_or_else(|| {
            "REDIS_URL must start with redis:// (use a local TLS tunnel/sidecar for encrypted transport)".to_string()
        })?;
        let (authority, path_part) = match rest.split_once('/') {
            Some((a, p)) => (a, p),
            None => (rest, ""),
        };
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((u, hp)) => (Some(u), hp),
            None => (None, authority),
        };
        let (username, password) = match userinfo {
            None => (None, None),
            Some(u) => match u.split_once(':') {
                Some(("", pass)) => (None, Some(pass.to_string()).filter(|s| !s.is_empty())),
                Some((user, pass)) => (
                    Some(user.to_string()).filter(|s| !s.is_empty()),
                    Some(pass.to_string()),
                ),
                None if !u.is_empty() => (None, Some(u.to_string())),
                None => (None, None),
            },
        };
        let host_port = host_port.trim();
        if host_port.is_empty() {
            return Err("REDIS_URL is missing host".to_string());
        }
        let addr = if host_port.starts_with('[') {
            if host_port.contains("]:") {
                host_port.to_string()
            } else {
                format!("{host_port}:6379")
            }
        } else if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:6379")
        };
        let db_str = path_part.split(['?', '#']).next().unwrap_or("").trim();
        let db: u32 = if db_str.is_empty() {
            0
        } else {
            db_str
                .parse()
                .map_err(|_| format!("invalid Redis database index '{db_str}' in REDIS_URL"))?
        };
        Ok(Self {
            addr,
            username,
            password,
            db,
            key_prefix: "cb:nonce:".to_string(),
            timeout: Duration::from_secs(2),
        })
    }

    fn encode_resp_cmd(args: &[&str]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
        for arg in args {
            buf.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
            buf.extend_from_slice(arg.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        buf
    }

    async fn read_resp_line(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<String> {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }

    async fn set_nx_ex(&self, nonce: &str, ttl_secs: i64) -> bool {
        let ttl_str = ttl_secs.max(1).to_string();
        let key = format!("{}{}", self.key_prefix, sha256_hex(nonce.as_bytes()));
        let fut = async {
            let stream = TcpStream::connect(&self.addr).await.ok()?;
            let _ = stream.set_nodelay(true);
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);

            if let Some(ref pass) = self.password {
                let auth_cmd = match self.username.as_deref() {
                    Some(user) => Self::encode_resp_cmd(&["AUTH", user, pass]),
                    None => Self::encode_resp_cmd(&["AUTH", pass]),
                };
                write_half.write_all(&auth_cmd).await.ok()?;
                let resp = Self::read_resp_line(&mut reader).await?;
                if !resp.starts_with("+OK") {
                    return Some(false);
                }
            }
            if self.db > 0 {
                let db_str = self.db.to_string();
                let sel_cmd = Self::encode_resp_cmd(&["SELECT", &db_str]);
                write_half.write_all(&sel_cmd).await.ok()?;
                let resp = Self::read_resp_line(&mut reader).await?;
                if !resp.starts_with("+OK") {
                    return Some(false);
                }
            }

            let set_cmd = Self::encode_resp_cmd(&["SET", &key, "1", "EX", &ttl_str, "NX"]);
            write_half.write_all(&set_cmd).await.ok()?;
            let resp = Self::read_resp_line(&mut reader).await?;
            Some(resp.starts_with("+OK"))
        };

        tokio::time::timeout(self.timeout, fut)
            .await
            .ok()
            .flatten()
            .unwrap_or(false)
    }
}

impl ReplayStore for RedisReplayStore {
    fn check_and_insert(&self, _nonce: &str, _now: i64, _ttl_secs: i64) -> bool {
        // Fail closed if invoked synchronously; async HTTP middleware calls
        // `check_and_insert_async`.
        false
    }

    fn check_and_insert_async<'a>(
        &'a self,
        nonce: &'a str,
        _now: i64,
        ttl_secs: i64,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.set_nx_ex(nonce, ttl_secs).await })
    }
}

/// Resolve the runtime [`ReplayStore`] from `REDIS_URL` and enforce
/// `REQUIRE_DISTRIBUTED_REPLAY_STORE=true` for multi-replica deployments.
pub fn replay_store_from_env() -> Result<Arc<dyn ReplayStore>, String> {
    let require_distributed = std::env::var("REQUIRE_DISTRIBUTED_REPLAY_STORE")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    let redis_url = std::env::var("REDIS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    build_replay_store(redis_url.as_deref(), require_distributed)
}

pub fn build_replay_store(
    redis_url: Option<&str>,
    require_distributed: bool,
) -> Result<Arc<dyn ReplayStore>, String> {
    if let Some(url) = redis_url {
        let store = RedisReplayStore::from_url(url)?;
        return Ok(Arc::new(store));
    }
    if require_distributed {
        return Err(
            "refusing to start with REQUIRE_DISTRIBUTED_REPLAY_STORE=true when REDIS_URL is unset: \
             multi-replica deployments require a shared ReplayStore to block cross-pod nonce replay"
                .to_string(),
        );
    }
    Ok(Arc::new(ReplayCache::new()))
}

const RATE_LIMIT_SHARDS: usize = 16;
const MAX_RATE_BUCKETS_PER_SHARD: usize = 4_096;

#[derive(Debug, Clone, Copy)]
struct RateWindow {
    window_start: i64,
    count: u32,
}

/// Lock-sharded fixed-window per-principal HTTP rate limiter protecting `/v1/**`
/// against application-layer DoS bursts.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    max_requests: u32,
    window_secs: i64,
    shards: Arc<Vec<Mutex<HashMap<String, RateWindow>>>>,
}

impl RateLimiter {
    pub fn new(max_requests: u32, window_secs: i64) -> Self {
        let shards = (0..RATE_LIMIT_SHARDS)
            .map(|_| Mutex::new(HashMap::new()))
            .collect();
        Self {
            max_requests: max_requests.max(1),
            window_secs: window_secs.max(1),
            shards: Arc::new(shards),
        }
    }

    pub fn from_env() -> Result<Option<Self>, String> {
        let Some(raw) = std::env::var("API_RATE_LIMIT_PER_MIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(None);
        };
        let limit: u32 = raw
            .trim()
            .parse()
            .map_err(|_| format!("API_RATE_LIMIT_PER_MIN must be a non-negative integer, got '{raw}'"))?;
        if limit == 0 {
            return Ok(None);
        }
        Ok(Some(Self::new(limit, 60)))
    }

    /// Check whether `key` is within its rate budget at `now` (Unix seconds).
    /// Returns `Ok(())` when allowed or `Err(retry_after_secs)` when throttled.
    pub fn check(&self, key: &str, now: i64) -> Result<(), u64> {
        let idx = fnv1a_hash(key.as_bytes()) % self.shards.len();
        let Ok(mut map) = self.shards[idx].lock() else {
            return Err(1);
        };
        let window_secs = self.window_secs;
        let current_window = now - now.rem_euclid(window_secs);
        if map.len() >= (MAX_RATE_BUCKETS_PER_SHARD * 4) / 5 {
            map.retain(|_, w| w.window_start >= current_window);
            if map.len() >= MAX_RATE_BUCKETS_PER_SHARD && !map.contains_key(key) {
                let retry = (current_window + window_secs - now).max(1) as u64;
                return Err(retry);
            }
        }
        let entry = map.entry(key.to_string()).or_insert(RateWindow {
            window_start: current_window,
            count: 0,
        });
        if entry.window_start != current_window {
            entry.window_start = current_window;
            entry.count = 0;
        }
        if entry.count >= self.max_requests {
            let retry = (current_window + window_secs - now).max(1) as u64;
            return Err(retry);
        }
        entry.count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_cache_enforces_replay_per_tenant_quota_and_expiry_cleanup() {
        let cache = ReplayCache::new();
        let now = 1_700_000_000;
        let k1 = "t1\u{1f}user\u{1f}n1";
        assert!(cache.check_and_insert(k1, now, 60));
        assert!(!cache.check_and_insert(k1, now + 10, 60));
        // After expiry, the same nonce is accepted again.
        assert!(cache.check_and_insert(k1, now + 61, 60));

        // Fill a tenant up to the shard cap (note: shard cap may be < tenant cap).
        let cap = MAX_REPLAY_ENTRIES_PER_SHARD.min(MAX_REPLAY_ENTRIES_PER_TENANT);
        let mut accepted = 0usize;
        for i in 0..(cap + 5) {
            let key = format!("flood\u{1f}u\u{1f}n-{i}");
            if cache.check_and_insert(&key, now, 60) {
                accepted += 1;
            }
        }
        assert!(accepted <= cap);
        assert!(accepted > 0);
        // After TTL expires, pruning releases the tenant quota.
        assert!(cache.check_and_insert("flood\u{1f}u\u{1f}fresh", now + 61, 60));
    }

    #[test]
    fn role_parse_accepts_known_roles_and_rejects_unknown() {
        assert_eq!(Role::parse("").unwrap(), Role::Customer);
        assert_eq!(Role::parse("customer").unwrap(), Role::Customer);
        assert_eq!(Role::parse("OPS_AGENT").unwrap(), Role::OpsAgent);
        assert_eq!(Role::parse("ops_approver").unwrap(), Role::OpsApprover);
        assert_eq!(Role::parse("scheme_webhook").unwrap(), Role::SchemeWebhook);
        assert_eq!(
            Role::parse("migration_admin").unwrap(),
            Role::MigrationAdmin
        );
        assert_eq!(Role::parse("platform_admin").unwrap(), Role::PlatformAdmin);
        assert_eq!(Role::parse("aml_analyst").unwrap(), Role::AmlAnalyst);
        assert_eq!(Role::parse("fraud_analyst").unwrap(), Role::FraudAnalyst);
        assert_eq!(
            Role::parse("reconciliation_analyst").unwrap(),
            Role::ReconciliationAnalyst
        );
        assert_eq!(
            Role::parse("compliance_officer").unwrap(),
            Role::ComplianceOfficer
        );
        assert_eq!(Role::parse("AUDITOR").unwrap(), Role::Auditor);
        assert!(Role::parse("superadmin").is_err());
    }

    #[test]
    fn validate_identity_header_bounds_length_and_blocks_delimiters_and_ctrl_chars() {
        assert_eq!(
            validate_identity_header("x-principal", " alice ").unwrap(),
            "alice"
        );
        assert!(validate_identity_header("x-principal", "").is_err());
        assert!(validate_identity_header("x-principal", "   ").is_err());
        assert!(validate_identity_header("x-principal", "a|b").is_err());
        assert!(validate_identity_header("x-principal", "a\nb").is_err());
        assert!(validate_identity_header("x-principal", "a\x7fb").is_err());
        let too_long = "x".repeat(MAX_AUTH_HEADER_LEN + 1);
        assert!(validate_identity_header("x-principal", &too_long).is_err());
        let exact = "x".repeat(MAX_AUTH_HEADER_LEN);
        assert!(validate_identity_header("x-principal", &exact).is_ok());
    }

    #[test]
    fn canonical_signature_prevents_field_boundary_ambiguity() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let s1 = compute_auth_signature_for(
            secret, "ab", "c", "customer", false, 1, "n", "GET", "/v1/a", "", b"",
        );
        let s2 = compute_auth_signature_for(
            secret, "a", "bc", "customer", false, 1, "n", "GET", "/v1/a", "", b"",
        );
        assert_ne!(s1, s2);
    }
}

/// Reject identity header values that are empty, exceed `MAX_AUTH_HEADER_LEN`,
/// or contain delimiters or ASCII control characters.
fn validate_identity_header(name: &str, raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::unauthorized(format!(
            "missing or empty {name} header"
        )));
    }
    if trimmed.len() > MAX_AUTH_HEADER_LEN {
        return Err(ApiError::unauthorized(format!(
            "{name} header exceeds maximum length of {MAX_AUTH_HEADER_LEN} bytes"
        )));
    }
    if trimmed.contains('|') || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ApiError::unauthorized(format!(
            "invalid characters in {name} header"
        )));
    }
    Ok(trimmed.to_string())
}

/// C-2: caller role extracted from signed `x-role` header.
/// Defaults to `Customer` (least privilege) when omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Customer,
    OpsAgent,
    OpsApprover,
    SchemeWebhook,
    MigrationAdmin,
    PlatformAdmin,
    AmlAnalyst,
    FraudAnalyst,
    ReconciliationAnalyst,
    ComplianceOfficer,
    Auditor,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Customer => "customer",
            Role::OpsAgent => "ops_agent",
            Role::OpsApprover => "ops_approver",
            Role::SchemeWebhook => "scheme_webhook",
            Role::MigrationAdmin => "migration_admin",
            Role::PlatformAdmin => "platform_admin",
            Role::AmlAnalyst => "aml_analyst",
            Role::FraudAnalyst => "fraud_analyst",
            Role::ReconciliationAnalyst => "reconciliation_analyst",
            Role::ComplianceOfficer => "compliance_officer",
            Role::Auditor => "auditor",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "customer" => Ok(Role::Customer),
            "ops_agent" => Ok(Role::OpsAgent),
            "ops_approver" => Ok(Role::OpsApprover),
            "scheme_webhook" => Ok(Role::SchemeWebhook),
            "migration_admin" => Ok(Role::MigrationAdmin),
            "platform_admin" => Ok(Role::PlatformAdmin),
            "aml_analyst" => Ok(Role::AmlAnalyst),
            "fraud_analyst" => Ok(Role::FraudAnalyst),
            "reconciliation_analyst" => Ok(Role::ReconciliationAnalyst),
            "compliance_officer" => Ok(Role::ComplianceOfficer),
            "auditor" => Ok(Role::Auditor),
            other => Err(ApiError::unauthorized(format!(
                "invalid x-role header '{other}'"
            ))),
        }
    }
}

/// Authenticated caller context extracted from request headers.
///
/// When `AUTH_HMAC_SECRET` is configured in `AppState`, `x-auth-timestamp`,
/// `x-auth-nonce`, and `x-auth-signature` (length-prefixed HMAC-SHA256 over
/// principal, tenant, role, step_up, ts, nonce, method, path_and_query,
/// idempotency_key, sha256(body)) are verified to prevent spoofing and replay.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub principal: String,
    pub tenant_key: String,
    pub role: Role,
    pub step_up: bool,
}

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let principal_raw = parts
            .headers
            .get("x-principal")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::unauthorized("missing or empty x-principal header"))?;
        let principal = validate_identity_header("x-principal", principal_raw)?;

        let tenant_raw = parts
            .headers
            .get("x-tenant-key")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::unauthorized("missing or empty x-tenant-key header"))?;
        let tenant_key = validate_identity_header("x-tenant-key", tenant_raw)?;

        let role = match parts.headers.get("x-role").and_then(|v| v.to_str().ok()) {
            Some(v) => Role::parse(v)?,
            None => Role::Customer,
        };

        let step_up = parts
            .headers
            .get("x-step-up")
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "true" | "verified" | "1"
                )
            })
            .unwrap_or(false);

        // R5 / C-1: signature verification is request-bound and runs in the
        // middleware `verify_signed_request` (it needs the body). Here we
        // only extract the authenticated context.
        let _ = state;
        Ok(Self {
            principal,
            tenant_key,
            role,
            step_up,
        })
    }
}

impl AuthContext {
    pub fn require_step_up(&self, action: &str) -> Result<(), ApiError> {
        if !self.step_up {
            return Err(ApiError::forbidden(format!(
                "step-up authentication (x-step-up: verified) is required for {action}"
            )));
        }
        Ok(())
    }

    pub fn require_role(&self, allowed: &[Role], action: &str) -> Result<(), ApiError> {
        if !allowed.contains(&self.role) {
            return Err(ApiError::forbidden(format!(
                "role '{}' is not permitted for {action}",
                self.role.as_str()
            )));
        }
        Ok(())
    }
}

fn append_length_prefixed(out: &mut Vec<u8>, field: &str) {
    out.extend_from_slice(&(field.len() as u64).to_be_bytes());
    out.extend_from_slice(field.as_bytes());
}

#[allow(clippy::too_many_arguments)]
fn canonical_auth_payload(
    principal: &str,
    tenant_key: &str,
    role: &str,
    step_up: bool,
    timestamp: i64,
    nonce: &str,
    method: &str,
    path_and_query: &str,
    idempotency_key: &str,
    body: &[u8],
) -> Vec<u8> {
    let body_hash = sha256_hex(body);
    let step_up_str = if step_up { "true" } else { "false" };
    let ts_str = timestamp.to_string();
    let mut payload = Vec::with_capacity(
        principal.len()
            + tenant_key.len()
            + role.len()
            + nonce.len()
            + method.len()
            + path_and_query.len()
            + idempotency_key.len()
            + body_hash.len()
            + 104,
    );
    append_length_prefixed(&mut payload, principal);
    append_length_prefixed(&mut payload, tenant_key);
    append_length_prefixed(&mut payload, role);
    append_length_prefixed(&mut payload, step_up_str);
    append_length_prefixed(&mut payload, &ts_str);
    append_length_prefixed(&mut payload, nonce);
    append_length_prefixed(&mut payload, method);
    append_length_prefixed(&mut payload, path_and_query);
    append_length_prefixed(&mut payload, idempotency_key);
    append_length_prefixed(&mut payload, &body_hash);
    payload
}

/// R5 / C-1 / C-2: request-bound signature — length-prefixed HMAC-SHA256
/// binding principal, tenant, role, step-up, timestamp, nonce, HTTP method,
/// path+query, `Idempotency-Key`, and SHA-256 of the body.
#[allow(clippy::too_many_arguments)]
pub fn compute_auth_signature_for(
    secret: &[u8],
    principal: &str,
    tenant_key: &str,
    role: &str,
    step_up: bool,
    timestamp: i64,
    nonce: &str,
    method: &str,
    path_and_query: &str,
    idempotency_key: &str,
    body: &[u8],
) -> String {
    let payload = canonical_auth_payload(
        principal,
        tenant_key,
        role,
        step_up,
        timestamp,
        nonce,
        method,
        path_and_query,
        idempotency_key,
        body,
    );
    hmac_hex(secret, &payload)
}

fn hmac_hex(secret: &[u8], payload: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_hex(body: &[u8]) -> String {
    let d = Sha256::digest(body);
    let mut out = String::with_capacity(d.len() * 2);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Verify that `account_id` belongs to the caller's authenticated `tenant_key`.
/// Runs inside a tenant-scoped transaction (`app.tenant_key`) so fail-closed RLS
/// works seamlessly under least-privilege `corebank_app` (SEC-09).
pub async fn verify_account_tenant(
    pool: &PgPool,
    auth: &AuthContext,
    account_id: Uuid,
) -> Result<(), ApiError> {
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let owner_tenant: Option<String> = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    let Some(owner_tenant) = owner_tenant else {
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "account {account_id}"
        ))));
    };
    if owner_tenant != auth.tenant_key {
        // S7: return 404 instead of 403 to avoid disclosing the existence
        // of resources owned by other tenants.
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "account {account_id}"
        ))));
    }
    Ok(())
}

/// C-2 / SEC-09: verify tenant isolation AND (for `Role::Customer`) that
/// `auth.principal` is either an owner or holds an active mandate on
/// `account_id`. Internal ops/admin/webhook roles are scoped by tenant.
pub async fn verify_account_access(
    pool: &PgPool,
    auth: &AuthContext,
    account_id: Uuid,
) -> Result<(), ApiError> {
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let owner_tenant: Option<String> = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    if owner_tenant.as_deref() != Some(auth.tenant_key.as_str()) {
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "account {account_id}"
        ))));
    }
    if auth.role != Role::Customer {
        return Ok(());
    }
    let has_access: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT 1 FROM account_owners \
           WHERE account_id = $1 AND party_id::text = $2 \
         ) OR EXISTS ( \
           SELECT 1 FROM account_mandates \
           WHERE account_id = $1 AND principal = $2 \
             AND (revoked_on IS NULL OR revoked_on > current_date) \
         )",
    )
    .bind(account_id)
    .bind(&auth.principal)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    if !has_access {
        return Err(ApiError::Domain(crate::error::Error::NotFound(format!(
            "account {account_id}"
        ))));
    }
    Ok(())
}

/// R5 / C-1: request-bound HMAC verification middleware.
///
/// Runs after routing. Reads the body, verifies `x-auth-signature` over the
/// unambiguous length-prefixed canonical payload (including `Idempotency-Key`,
/// `path_and_query`, and single-use `x-auth-nonce`), rejects replays via
/// `state.replay_store`, and re-injects the body unchanged for the handler.
pub async fn verify_signed_request(
    State(state): State<crate::api::routes::AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Observability and health endpoints stay unauthenticated for internal
    // scraping. Every /v1 route is authenticated.
    if !request.uri().path().starts_with("/v1") {
        return next.run(request).await;
    }
    if let Some(ref limiter) = state.rate_limiter {
        let tenant_part = request
            .headers()
            .get("x-tenant-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_AUTH_HEADER_LEN)
            .unwrap_or("anon");
        let principal_part = request
            .headers()
            .get("x-principal")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_AUTH_HEADER_LEN)
            .unwrap_or("anon");
        let rate_key = format!("{tenant_part}\u{1f}{principal_part}");
        if let Err(retry_after) = limiter.check(&rate_key, Utc::now().timestamp()) {
            return ApiError::too_many_requests(
                "rate limit exceeded; retry after the indicated window",
                retry_after,
            )
            .into_response();
        }
    }
    let Some(keyring) = state.auth_keyring.clone() else {
        if let Some(t_raw) = request
            .headers()
            .get("x-tenant-key")
            .and_then(|v| v.to_str().ok())
            && let Ok(tenant_key) = validate_identity_header("x-tenant-key", t_raw)
        {
            return crate::db::with_tenant_scope(tenant_key, next.run(request)).await;
        }
        return next.run(request).await;
    };
    let (parts, body) = request.into_parts();
    let principal = match parts
        .headers
        .get("x-principal")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) => match validate_identity_header("x-principal", v) {
            Ok(p) => p,
            Err(e) => return e.into_response(),
        },
        None => {
            return ApiError::unauthorized("missing or empty x-principal header").into_response();
        }
    };
    let tenant_key = match parts
        .headers
        .get("x-tenant-key")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) => match validate_identity_header("x-tenant-key", v) {
            Ok(t) => t,
            Err(e) => return e.into_response(),
        },
        None => {
            return ApiError::unauthorized("missing or empty x-tenant-key header").into_response();
        }
    };
    let role = match parts.headers.get("x-role").and_then(|v| v.to_str().ok()) {
        Some(v) => match Role::parse(v) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        },
        None => Role::Customer,
    };
    let step_up = parts
        .headers
        .get("x-step-up")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "true" | "verified" | "1"
            )
        })
        .unwrap_or(false);
    let ts_str = match parts
        .headers
        .get("x-auth-timestamp")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        Some(v) => v.to_string(),
        None => return ApiError::unauthorized("missing x-auth-timestamp header").into_response(),
    };
    let ts: i64 = match ts_str.parse() {
        Ok(v) => v,
        Err(_) => return ApiError::unauthorized("invalid x-auth-timestamp").into_response(),
    };
    let now = Utc::now().timestamp();
    if (now - ts).abs() > MAX_AUTH_CLOCK_SKEW_SECS {
        return ApiError::unauthorized("expired x-auth-timestamp").into_response();
    }
    let nonce = match parts
        .headers
        .get("x-auth-nonce")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) => match validate_identity_header("x-auth-nonce", v) {
            Ok(n) => n,
            Err(e) => return e.into_response(),
        },
        None => return ApiError::unauthorized("missing x-auth-nonce header").into_response(),
    };
    let idempotency_key = match parts
        .headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) => {
            let trimmed = v.trim();
            if trimmed.len() > MAX_AUTH_HEADER_LEN || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return ApiError::bad_request("invalid idempotency-key header").into_response();
            }
            trimmed.to_string()
        }
        None => String::new(),
    };
    let key_id_hint = match parts.headers.get("x-auth-key-id") {
        Some(raw) => {
            let Ok(s) = raw.to_str() else {
                return ApiError::unauthorized("malformed x-auth-key-id header").into_response();
            };
            match validate_key_id(s) {
                Ok(kid) => Some(kid),
                Err(_) => {
                    return ApiError::unauthorized("invalid x-auth-key-id header").into_response();
                }
            }
        }
        None => None,
    };
    let sig_hex = match parts
        .headers
        .get("x-auth-signature")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        Some(v) => v.to_string(),
        None => return ApiError::unauthorized("missing x-auth-signature header").into_response(),
    };
    let sig_bytes = match decode_hex(&sig_hex) {
        Some(b) => b,
        None => return ApiError::unauthorized("malformed x-auth-signature").into_response(),
    };
    // S12: align with RequestBodyLimitLayer (1 MiB) — the limit layer is
    // outer, so this cap is belt-and-braces.
    let body_bytes = match axum::body::to_bytes(body, 1024 * 1024 + 1).await {
        Ok(b) => b,
        Err(_) => return ApiError::unauthorized("unreadable request body").into_response(),
    };
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let payload = canonical_auth_payload(
        &principal,
        &tenant_key,
        role.as_str(),
        step_up,
        ts,
        &nonce,
        parts.method.as_str(),
        path_and_query,
        &idempotency_key,
        &body_bytes,
    );
    if !keyring.verify(key_id_hint.as_deref(), &payload, &sig_bytes) {
        return ApiError::unauthorized("invalid x-auth-signature").into_response();
    }
    let replay_key = format!("{tenant_key}\u{1f}{principal}\u{1f}{nonce}");
    if !state
        .replay_store
        .check_and_insert_async(&replay_key, now, MAX_AUTH_CLOCK_SKEW_SECS * 2)
        .await
    {
        return ApiError::unauthorized("replayed x-auth-nonce").into_response();
    }
    let rebuilt = axum::http::Request::from_parts(parts, axum::body::Body::from(body_bytes));
    crate::db::with_tenant_scope(tenant_key, next.run(rebuilt)).await
}

/// R5 / C-1: fail-closed startup guard.
///
/// Refuses to start without a strong `AUTH_HMAC_SECRET` (`>= 32` bytes) on any
/// listener unless `ALLOW_INSECURE_DEV_AUTH=true` is explicitly set on a
/// loopback address.
pub fn require_secure_listen_or_secret(
    listen_addr: std::net::SocketAddr,
    auth_secret: Option<&[u8]>,
) -> Result<(), String> {
    let allow_insecure_dev = crate::db::allow_insecure_dev_auth();
    require_secure_listen_or_secret_with_flag(listen_addr, auth_secret, allow_insecure_dev)
}

/// Explicit flag variant of [`require_secure_listen_or_secret`] for testing.
pub fn require_secure_listen_or_secret_with_flag(
    listen_addr: std::net::SocketAddr,
    auth_secret: Option<&[u8]>,
    allow_insecure_dev: bool,
) -> Result<(), String> {
    let is_loopback = listen_addr.ip().is_loopback();
    match auth_secret.filter(|s| !s.is_empty()) {
        Some(secret) => {
            if secret.len() < MIN_AUTH_SECRET_LEN {
                return Err(format!(
                    "AUTH_HMAC_SECRET is too short ({} bytes); minimum required is {MIN_AUTH_SECRET_LEN} bytes",
                    secret.len()
                ));
            }
            Ok(())
        }
        None if is_loopback && allow_insecure_dev => Ok(()),
        None => Err(format!(
            "refusing to listen on {listen_addr} without AUTH_HMAC_SECRET (minimum {MIN_AUTH_SECRET_LEN} bytes): \
             any caller could spoof x-principal/x-tenant-key. Set AUTH_HMAC_SECRET, \
             or set ALLOW_INSECURE_DEV_AUTH=true on a loopback address for local development only."
        )),
    }
}

/// R11: client-supplied idempotency key from the `Idempotency-Key` header.
/// Empty/whitespace values are a 400. Handlers fall back to the body field
/// when the header is absent.
#[derive(Debug, Clone)]
pub struct IdempotencyKey(pub String);

impl FromRequestParts<AppState> for IdempotencyKey {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = parts
            .headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
        else {
            return Ok(Self(String::new()));
        };
        if raw.is_empty() {
            return Err(ApiError::bad_request(
                "Idempotency-Key header must not be empty",
            ));
        }
        if raw.len() > MAX_AUTH_HEADER_LEN || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(ApiError::bad_request("invalid Idempotency-Key header"));
        }
        Ok(Self(raw.to_string()))
    }
}

/// Resolve the effective idempotency key: header wins, body is the fallback.
/// An empty header is already rejected by the extractor.
pub fn resolve_idempotency_key(
    header: &IdempotencyKey,
    body: Option<String>,
) -> Result<String, ApiError> {
    if !header.0.is_empty() {
        return Ok(header.0.clone());
    }
    match body.filter(|s| !s.trim().is_empty()) {
        Some(k) => Ok(k),
        None => Err(ApiError::bad_request(
            "an idempotency key is required (Idempotency-Key header or body field)",
        )),
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_length_prefixed_framing_prevents_boundary_collisions() {
        let a_bytes: [u8; 2] = kani::any();
        let b_bytes: [u8; 2] = kani::any();
        let c_bytes: [u8; 2] = kani::any();
        let d_bytes: [u8; 2] = kani::any();
        // Keep to printable ASCII so `str::from_utf8` always succeeds.
        kani::assume(a_bytes.iter().all(|b| b.is_ascii_alphanumeric()));
        kani::assume(b_bytes.iter().all(|b| b.is_ascii_alphanumeric()));
        kani::assume(c_bytes.iter().all(|b| b.is_ascii_alphanumeric()));
        kani::assume(d_bytes.iter().all(|b| b.is_ascii_alphanumeric()));

        let a = std::str::from_utf8(&a_bytes).unwrap();
        let b = std::str::from_utf8(&b_bytes).unwrap();
        let c = std::str::from_utf8(&c_bytes).unwrap();
        let d = std::str::from_utf8(&d_bytes).unwrap();

        let split_a = kani::any::<usize>() % 3;
        let split_b = kani::any::<usize>() % 3;
        let (a1, b1) = (&a[..split_a], b);
        let (c1, d1) = (&c[..split_b], d);
        kani::assume((a1, b1) != (c1, d1));

        let mut f1 = Vec::new();
        append_length_prefixed(&mut f1, a1);
        append_length_prefixed(&mut f1, b1);

        let mut f2 = Vec::new();
        append_length_prefixed(&mut f2, c1);
        append_length_prefixed(&mut f2, d1);

        assert_ne!(f1, f2);
    }

    #[kani::proof]
    fn verify_rate_limiter_enforces_window_cap_and_positive_retry_after() {
        let max_req: u32 = kani::any();
        kani::assume((1..=5).contains(&max_req));
        let limiter = RateLimiter::new(max_req, 60);
        let now: i64 = kani::any();
        kani::assume((1_700_000_000..=1_700_000_059).contains(&now));

        for i in 0..max_req {
            assert!(
                limiter.check("t1\u{1f}u1", now).is_ok(),
                "request {i} within budget must succeed"
            );
        }
        let err = limiter.check("t1\u{1f}u1", now).unwrap_err();
        assert!(err >= 1 && err <= 60);
    }

    #[kani::proof]
    fn verify_role_parse_fails_closed_on_unknown_roles() {
        assert_eq!(Role::parse("").unwrap(), Role::Customer);
        assert_eq!(Role::parse("customer").unwrap(), Role::Customer);
        assert!(Role::parse("superadmin").is_err());
        assert!(Role::parse("root").is_err());
    }
}
