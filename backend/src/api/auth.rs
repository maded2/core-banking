use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use sqlx::PgPool;
use uuid::Uuid;

use crate::api::error::ApiError;
use crate::api::routes::AppState;
use crate::service::tenancy;

type HmacSha256 = Hmac<Sha256>;

/// Authenticated caller context extracted from request headers.
///
/// When `AUTH_HMAC_SECRET` is configured in `AppState`, `x-auth-timestamp` and
/// `x-auth-signature` (hex HMAC-SHA256 over `principal|tenant_key|step_up|ts`)
/// are verified to prevent header spoofing.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub principal: String,
    pub tenant_key: String,
    pub step_up: bool,
}

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let principal = parts
            .headers
            .get("x-principal")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::unauthorized("missing or empty x-principal header"))?
            .to_string();

        let tenant_key = parts
            .headers
            .get("x-tenant-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::unauthorized("missing or empty x-tenant-key header"))?
            .to_string();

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

        // R5: signature verification is request-bound and runs in the
        // middleware `verify_signed_request` (it needs the body). Here we
        // only extract the authenticated context. When no secret is
        // configured the middleware refuses non-loopback deployments.
        let _ = state;
        Ok(Self {
            principal,
            tenant_key,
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
}

/// Compute hex HMAC-SHA256 signature for gateway/test callers (legacy form,
/// not request-bound — kept for existing tests).
pub fn compute_auth_signature(
    secret: &[u8],
    principal: &str,
    tenant_key: &str,
    step_up: bool,
    timestamp: i64,
) -> String {
    hmac_hex(
        secret,
        format!("{principal}|{tenant_key}|{step_up}|{timestamp}").as_bytes(),
    )
}

/// R5: request-bound signature — binds the signed payload to the HTTP method,
/// path and a SHA-256 of the body, so a captured signature cannot be replayed
/// against another endpoint or with a doctored body.
#[allow(clippy::too_many_arguments)]
pub fn compute_auth_signature_for(
    secret: &[u8],
    principal: &str,
    tenant_key: &str,
    step_up: bool,
    timestamp: i64,
    method: &str,
    path: &str,
    body: &[u8],
) -> String {
    let body_hash = sha256_hex(body);
    hmac_hex(
        secret,
        format!("{principal}|{tenant_key}|{step_up}|{timestamp}|{method}|{path}|{body_hash}")
            .as_bytes(),
    )
}

fn hmac_hex(secret: &[u8], payload: &[u8]) -> String {
    use sha2::Digest;
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    let _ = <Sha256 as Digest>::digest(b"");
    out
}

fn sha256_hex(body: &[u8]) -> String {
    use sha2::Digest;
    let d = Sha256::digest(body);
    let mut out = String::with_capacity(d.len() * 2);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Verify that `account_id` belongs to the caller's authenticated `tenant_key`.
pub async fn verify_account_tenant(
    pool: &PgPool,
    auth: &AuthContext,
    account_id: Uuid,
) -> Result<(), ApiError> {
    let owner_tenant = tenancy::tenant_of_account(pool, account_id).await?;
    if owner_tenant != auth.tenant_key {
        return Err(ApiError::forbidden(format!(
            "account {account_id} does not belong to tenant '{}'",
            auth.tenant_key
        )));
    }
    Ok(())
}

/// R5: request-bound HMAC verification middleware.
///
/// Runs after routing so `req.uri().path()` is the matched path. Reads the
/// body, verifies `x-auth-signature` over
/// `principal|tenant|step_up|ts|METHOD|path|sha256(body)` when a secret is
/// configured, and re-injects the body unchanged for the handler.
pub async fn verify_signed_request(
    State(state): State<crate::api::routes::AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Observability and health endpoints are unauthenticated: they are
    // served on the internal listener and must stay scrapeable without
    // credentials. Every /v1 route is authenticated.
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
        Some(v) => v.trim().to_string(),
        None => {
            return ApiError::unauthorized("missing or empty x-principal header").into_response();
        }
    };
    let tenant_key = match parts
        .headers
        .get("x-tenant-key")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) => v.trim().to_string(),
        None => {
            return ApiError::unauthorized("missing or empty x-tenant-key header").into_response();
        }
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
    if (now - ts).abs() > 300 {
        return ApiError::unauthorized("expired x-auth-timestamp").into_response();
    }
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
    let body_bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return ApiError::unauthorized("unreadable request body").into_response(),
    };
    let mut mac = HmacSha256::new_from_slice(&secret).expect("HMAC accepts any key size");
    mac.update(
        format!(
            "{principal}|{tenant_key}|{step_up}|{ts}|{}|{}|{}",
            parts.method.as_str(),
            parts.uri.path(),
            sha256_hex(&body_bytes)
        )
        .as_bytes(),
    );
    if mac.verify_slice(&sig_bytes).is_err() {
        return ApiError::unauthorized("invalid x-auth-signature").into_response();
    }
    let rebuilt = axum::http::Request::from_parts(parts, axum::body::Body::from(body_bytes));
    next.run(rebuilt).await
}

// keep unused imports honest
use axum::response::IntoResponse as _;

/// R5: fail-closed startup guard. Returns an error when the API would listen
/// on a non-loopback address without an HMAC secret — spoofing any principal
/// and tenant would otherwise be one header away.
pub fn require_secure_listen_or_secret(
    listen_addr: std::net::SocketAddr,
    auth_secret: Option<&[u8]>,
) -> Result<(), String> {
    let is_loopback = listen_addr.ip().is_loopback();
    if !is_loopback && auth_secret.map(|s| s.is_empty()).unwrap_or(true) {
        return Err(format!(
            "refusing to listen on {listen_addr} without AUTH_HMAC_SECRET: \
             any caller could spoof x-principal/x-tenant-key. Set AUTH_HMAC_SECRET, \
             or bind to a loopback address for local development."
        ));
    }
    Ok(())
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
