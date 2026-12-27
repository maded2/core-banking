use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::IntoResponse as _;
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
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
/// deployments; Redis `SET ... NX EX` for multi-pod Kubernetes clusters).
pub trait ReplayStore: Send + Sync {
    fn check_and_insert(&self, nonce: &str, now: i64, ttl_secs: i64) -> bool;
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
/// `state.replay_cache`, and re-injects the body unchanged for the handler.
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
    let Some(secret) = state.auth_hmac_secret.clone() else {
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
    let mut mac = HmacSha256::new_from_slice(&secret).expect("HMAC accepts any key size");
    mac.update(&payload);
    if mac.verify_slice(&sig_bytes).is_err() {
        return ApiError::unauthorized("invalid x-auth-signature").into_response();
    }
    let replay_key = format!("{tenant_key}\u{1f}{principal}\u{1f}{nonce}");
    if !state
        .replay_cache
        .check_and_insert(&replay_key, now, MAX_AUTH_CLOCK_SKEW_SECS * 2)
    {
        return ApiError::unauthorized("replayed x-auth-nonce").into_response();
    }
    let rebuilt = axum::http::Request::from_parts(parts, axum::body::Body::from(body_bytes));
    next.run(rebuilt).await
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
