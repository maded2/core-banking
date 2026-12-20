use axum::extract::FromRequestParts;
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

        if let Some(secret) = &state.auth_hmac_secret {
            let ts_str = parts
                .headers
                .get("x-auth-timestamp")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .ok_or_else(|| ApiError::unauthorized("missing x-auth-timestamp header"))?;
            let ts: i64 = ts_str
                .parse()
                .map_err(|_| ApiError::unauthorized("invalid x-auth-timestamp"))?;
            let now = Utc::now().timestamp();
            if (now - ts).abs() > 300 {
                return Err(ApiError::unauthorized("expired x-auth-timestamp"));
            }

            let sig_hex = parts
                .headers
                .get("x-auth-signature")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .ok_or_else(|| ApiError::unauthorized("missing x-auth-signature header"))?;
            let sig_bytes = decode_hex(sig_hex)
                .ok_or_else(|| ApiError::unauthorized("malformed x-auth-signature"))?;

            let mut mac = HmacSha256::new_from_slice(secret)
                .map_err(|_| ApiError::unauthorized("invalid server hmac configuration"))?;
            mac.update(format!("{principal}|{tenant_key}|{step_up}|{ts}").as_bytes());
            mac.verify_slice(&sig_bytes)
                .map_err(|_| ApiError::unauthorized("invalid x-auth-signature"))?;
        }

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

/// Compute hex HMAC-SHA256 signature for gateway/test callers.
pub fn compute_auth_signature(
    secret: &[u8],
    principal: &str,
    tenant_key: &str,
    step_up: bool,
    timestamp: i64,
) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(format!("{principal}|{tenant_key}|{step_up}|{timestamp}").as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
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
