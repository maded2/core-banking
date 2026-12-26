//! Back office read, queue, reconciliation, and operations endpoints (Phase 1).
//!
//! Implements the Phase 1 endpoints defined in `docs/back-office-openapi.yaml`:
//! - `GET  /v1/accounts`
//! - `GET  /v1/accounts/{id}`
//! - `GET  /v1/accounts/{id}/movements`
//! - `GET  /v1/accounts/{id}/holds`
//! - `GET  /v1/accounts/{id}/freezes`
//! - `POST /v1/accounts/{id}/unfreeze`
//! - `GET  /v1/payments`
//! - `GET  /v1/reconciliation/breaks`
//! - `GET  /v1/funding/positions`
//! - `GET  /v1/audit-trail`
//!
//! Every handler enforces:
//! - RBAC via `auth.require_role(...)`
//! - Tenant scoping via `auth.tenant_key` (uniform `404 NotFound` on cross-tenant access)
//! - Bounded cursor pagination (`limit` clamped to `1..=200`, default `50`)
//! - Exact decimal serialization (strings, never JSON floats)

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::api::auth::{AuthContext, Role, verify_account_tenant};
use crate::api::error::ApiError;
use crate::api::routes::AppState;
use crate::service::{fraud, reconciliation};

const DEFAULT_PAGE_LIMIT: i64 = 50;
const MAX_PAGE_LIMIT: i64 = 200;
const MAX_REASON_LEN: usize = 512;

const BACKOFFICE_READ_ROLES: &[Role] = &[
    Role::OpsAgent,
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ReconciliationAnalyst,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
    Role::MigrationAdmin,
];

const PAYMENT_READ_ROLES: &[Role] = &[
    Role::OpsAgent,
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ReconciliationAnalyst,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
];

const AUDIT_READ_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
];

/// SEC-01: aligned with `ROLE_PERMISSIONS.actions.integrity_verify` in BFF/UI.
const INTEGRITY_VERIFY_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
];

const UNFREEZE_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::PlatformAdmin,
];

fn clamp_limit(limit: Option<i64>) -> Result<i64, ApiError> {
    match limit {
        None => Ok(DEFAULT_PAGE_LIMIT),
        Some(n) if (1..=MAX_PAGE_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::bad_request(format!(
            "limit must be between 1 and {MAX_PAGE_LIMIT}"
        ))),
    }
}

/// Encode a composite cursor as `"{ts_micros}:{id}"` without extra deps.
fn encode_uuid_cursor(id: Uuid) -> String {
    id.to_string()
}

fn decode_uuid_cursor(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| ApiError::bad_request("invalid cursor: expected UUID"))
}

fn encode_i64_cursor(id: i64) -> String {
    id.to_string()
}

fn decode_i64_cursor(raw: &str) -> Result<i64, ApiError> {
    raw.trim()
        .parse::<i64>()
        .map_err(|_| ApiError::bad_request("invalid cursor: expected integer id"))
}

#[derive(Debug, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

// ---------------------------------------------------------------------------
// GET /v1/accounts
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListAccountsQuery {
    pub status: Option<String>,
    pub product_code: Option<String>,
    pub identifier: Option<String>,
    pub legal_owner: Option<Uuid>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AccountSummary {
    pub account_id: Uuid,
    pub identifier: String,
    pub product_code: String,
    pub status: String,
    pub dormant_since: Option<NaiveDate>,
    pub legal_owner: Option<Uuid>,
    pub opened_on: NaiveDate,
    pub active_holds_count: i64,
    pub is_frozen: bool,
}

pub async fn list_accounts(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListAccountsQuery>,
) -> Result<Json<Page<AccountSummary>>, ApiError> {
    auth.require_role(BACKOFFICE_READ_ROLES, "listing accounts")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref st) = q.status
        && !matches!(st.as_str(), "open" | "frozen" | "dormant" | "closed")
    {
        return Err(ApiError::bad_request(
            "status must be one of: open, frozen, dormant, closed",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT a.id, a.identifier, p.code AS product_code, a.status, a.dormant_since, a.opened_on, \
                (SELECT ao.party_id FROM account_owners ao \
                 WHERE ao.account_id = a.id AND ao.role = 'legal_owner' \
                 LIMIT 1) AS legal_owner, \
                (SELECT count(*)::bigint FROM hold_details h \
                 WHERE h.account_id = a.id AND h.status = 'active' AND h.expires_at > now()) AS active_holds_count \
         FROM accounts a \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(ref status) = q.status {
        qb.push(" AND a.status = ").push_bind(status);
    }
    if let Some(ref code) = q.product_code {
        qb.push(" AND p.code = ").push_bind(code);
    }
    if let Some(ref ident) = q.identifier {
        qb.push(" AND a.identifier = ").push_bind(ident);
    }
    if let Some(owner) = q.legal_owner {
        qb.push(
            " AND EXISTS (SELECT 1 FROM account_owners ao \
              WHERE ao.account_id = a.id AND ao.role = 'legal_owner' AND ao.party_id = ",
        )
        .push_bind(owner)
        .push(")");
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND a.id < ").push_bind(cid);
    }

    qb.push(" ORDER BY a.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for row in &rows[..take] {
        let status: String = row.try_get("status").map_err(crate::error::Error::from)?;
        items.push(AccountSummary {
            account_id: row.try_get("id").map_err(crate::error::Error::from)?,
            identifier: row
                .try_get("identifier")
                .map_err(crate::error::Error::from)?,
            product_code: row
                .try_get("product_code")
                .map_err(crate::error::Error::from)?,
            is_frozen: status == "frozen",
            status,
            dormant_since: row
                .try_get("dormant_since")
                .map_err(crate::error::Error::from)?,
            legal_owner: row
                .try_get("legal_owner")
                .map_err(crate::error::Error::from)?,
            opened_on: row
                .try_get("opened_on")
                .map_err(crate::error::Error::from)?,
            active_holds_count: row
                .try_get("active_holds_count")
                .map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|a| encode_uuid_cursor(a.account_id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct AccountOwnerView {
    pub party_id: Uuid,
    pub role: String,
}

#[derive(Debug, Serialize)]
pub struct AccountMandateView {
    pub id: Uuid,
    pub principal: String,
    pub role: String,
    pub limits: serde_json::Value,
    pub granted_on: NaiveDate,
    pub granted_by: Option<String>,
    pub revoked_on: Option<NaiveDate>,
}

#[derive(Debug, Serialize)]
pub struct AccountDetail {
    pub account_id: Uuid,
    pub identifier: String,
    pub product_code: String,
    pub status: String,
    pub is_frozen: bool,
    pub dormant_since: Option<NaiveDate>,
    pub reactivated_on: Option<NaiveDate>,
    pub operating_instructions: String,
    pub opened_on: NaiveDate,
    pub active_holds_count: i64,
    pub owners: Vec<AccountOwnerView>,
    pub mandates: Vec<AccountMandateView>,
}

pub async fn get_account_detail(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
) -> Result<Json<AccountDetail>, ApiError> {
    auth.require_role(BACKOFFICE_READ_ROLES, "viewing account detail")?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let row = sqlx::query(
        "SELECT a.id, a.identifier, p.code AS product_code, a.status, a.dormant_since, \
                a.reactivated_on, a.operating_instructions, a.opened_on, \
                (SELECT count(*)::bigint FROM hold_details h \
                 WHERE h.account_id = a.id AND h.status = 'active' AND h.expires_at > now()) AS active_holds_count \
         FROM accounts a \
         JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1 AND p.tenant_key = $2",
    )
    .bind(account_id)
    .bind(&auth.tenant_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?
    .ok_or_else(|| crate::error::Error::NotFound(format!("account {account_id}")))?;

    let owner_rows = sqlx::query(
        "SELECT party_id, role FROM account_owners WHERE account_id = $1 ORDER BY role, party_id",
    )
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    let mut owners = Vec::with_capacity(owner_rows.len());
    for r in owner_rows {
        owners.push(AccountOwnerView {
            party_id: r.try_get("party_id").map_err(crate::error::Error::from)?,
            role: r.try_get("role").map_err(crate::error::Error::from)?,
        });
    }

    let mandate_rows = sqlx::query(
        "SELECT id, principal, role, limits, granted_on, granted_by, revoked_on \
         FROM account_mandates WHERE account_id = $1 ORDER BY granted_on DESC, id DESC",
    )
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    let mut mandates = Vec::with_capacity(mandate_rows.len());
    for r in mandate_rows {
        mandates.push(AccountMandateView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            principal: r.try_get("principal").map_err(crate::error::Error::from)?,
            role: r.try_get("role").map_err(crate::error::Error::from)?,
            limits: r.try_get("limits").map_err(crate::error::Error::from)?,
            granted_on: r.try_get("granted_on").map_err(crate::error::Error::from)?,
            granted_by: r.try_get("granted_by").map_err(crate::error::Error::from)?,
            revoked_on: r.try_get("revoked_on").map_err(crate::error::Error::from)?,
        });
    }

    let status: String = row.try_get("status").map_err(crate::error::Error::from)?;
    Ok(Json(AccountDetail {
        account_id: row.try_get("id").map_err(crate::error::Error::from)?,
        identifier: row
            .try_get("identifier")
            .map_err(crate::error::Error::from)?,
        product_code: row
            .try_get("product_code")
            .map_err(crate::error::Error::from)?,
        is_frozen: status == "frozen",
        status,
        dormant_since: row
            .try_get("dormant_since")
            .map_err(crate::error::Error::from)?,
        reactivated_on: row
            .try_get("reactivated_on")
            .map_err(crate::error::Error::from)?,
        operating_instructions: row
            .try_get("operating_instructions")
            .map_err(crate::error::Error::from)?,
        opened_on: row
            .try_get("opened_on")
            .map_err(crate::error::Error::from)?,
        active_holds_count: row
            .try_get("active_holds_count")
            .map_err(crate::error::Error::from)?,
        owners,
        mandates,
    }))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}/movements
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListMovementsQuery {
    pub currency: Option<String>,
    pub status: Option<String>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct MovementView {
    pub id: Uuid,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub direction: String,
    pub status: String,
    pub value_date: NaiveDate,
    pub booking_date: NaiveDate,
    pub channel: Option<String>,
    pub reference: Option<String>,
    pub reason: Option<String>,
    pub initiated_by: Option<String>,
    pub approved_by: Option<String>,
    pub chain_seq: Option<i64>,
    pub recorded_at: DateTime<Utc>,
}

pub async fn list_account_movements(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<ListMovementsQuery>,
) -> Result<Json<Page<MovementView>>, ApiError> {
    auth.require_role(BACKOFFICE_READ_ROLES, "listing account movements")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref st) = q.status
        && !matches!(
            st.as_str(),
            "received" | "held" | "cleared" | "failed" | "cancelled" | "reversed"
        )
    {
        return Err(ApiError::bad_request(
            "status must be one of: received, held, cleared, failed, cancelled, reversed",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, currency, amount, direction, status, value_date, booking_date, \
                channel, reference, reason, initiated_by, approved_by, chain_seq, recorded_at \
         FROM movements WHERE account_id = ",
    );
    qb.push_bind(account_id);

    if let Some(ref ccy) = q.currency {
        qb.push(" AND currency = ")
            .push_bind(ccy.to_ascii_uppercase());
    }
    if let Some(ref status) = q.status {
        qb.push(" AND status = ").push_bind(status);
    }
    if let Some(from) = q.from {
        qb.push(" AND booking_date >= ").push_bind(from);
    }
    if let Some(to) = q.to {
        qb.push(" AND booking_date <= ").push_bind(to);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for row in &rows[..take] {
        items.push(MovementView {
            id: row.try_get("id").map_err(crate::error::Error::from)?,
            currency: row.try_get("currency").map_err(crate::error::Error::from)?,
            amount: row.try_get("amount").map_err(crate::error::Error::from)?,
            direction: row
                .try_get("direction")
                .map_err(crate::error::Error::from)?,
            status: row.try_get("status").map_err(crate::error::Error::from)?,
            value_date: row
                .try_get("value_date")
                .map_err(crate::error::Error::from)?,
            booking_date: row
                .try_get("booking_date")
                .map_err(crate::error::Error::from)?,
            channel: row.try_get("channel").map_err(crate::error::Error::from)?,
            reference: row
                .try_get("reference")
                .map_err(crate::error::Error::from)?,
            reason: row.try_get("reason").map_err(crate::error::Error::from)?,
            initiated_by: row
                .try_get("initiated_by")
                .map_err(crate::error::Error::from)?,
            approved_by: row
                .try_get("approved_by")
                .map_err(crate::error::Error::from)?,
            chain_seq: row
                .try_get("chain_seq")
                .map_err(crate::error::Error::from)?,
            recorded_at: row
                .try_get("recorded_at")
                .map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|m| encode_uuid_cursor(m.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}/holds
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListAccountHoldsQuery {
    pub status: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HoldView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub payment_id: Option<Uuid>,
    pub movement_id: Option<Uuid>,
    pub kind: String,
    pub reason: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub currency: String,
    pub status: String,
    pub expires_at: DateTime<Utc>,
    pub authorising_party: String,
    pub released_by: Option<String>,
    pub released_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ItemsResponse<T> {
    pub items: Vec<T>,
}

pub async fn list_account_holds(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<ListAccountHoldsQuery>,
) -> Result<Json<ItemsResponse<HoldView>>, ApiError> {
    auth.require_role(BACKOFFICE_READ_ROLES, "listing account holds")?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, account_id, payment_id, movement_id, kind, reason, amount, currency, \
                status, expires_at, authorising_party, released_by, released_at, created_at \
         FROM hold_details WHERE account_id = ",
    );
    qb.push_bind(account_id);
    if let Some(ref status) = q.status {
        if !matches!(
            status.as_str(),
            "active" | "released" | "expired" | "cancelled"
        ) {
            return Err(ApiError::bad_request(
                "status must be one of: active, released, expired, cancelled",
            ));
        }
        qb.push(" AND status = ").push_bind(status);
    }
    qb.push(" ORDER BY created_at DESC, id DESC LIMIT 200");

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        items.push(HoldView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            payment_id: r.try_get("payment_id").map_err(crate::error::Error::from)?,
            movement_id: r
                .try_get("movement_id")
                .map_err(crate::error::Error::from)?,
            kind: r.try_get("kind").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            amount: r.try_get("amount").map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            expires_at: r.try_get("expires_at").map_err(crate::error::Error::from)?,
            authorising_party: r
                .try_get("authorising_party")
                .map_err(crate::error::Error::from)?,
            released_by: r
                .try_get("released_by")
                .map_err(crate::error::Error::from)?,
            released_at: r
                .try_get("released_at")
                .map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
        });
    }
    Ok(Json(ItemsResponse { items }))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}/freezes
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct FreezeView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub reason: String,
    pub scope: String,
    pub requested_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
}

pub async fn list_account_freezes(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
) -> Result<Json<ItemsResponse<FreezeView>>, ApiError> {
    auth.require_role(BACKOFFICE_READ_ROLES, "listing account freezes")?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let rows = sqlx::query(
        "SELECT id, account_id, reason, scope, requested_by, created_at, expires_at, ended_at, end_reason \
         FROM account_freezes WHERE account_id = $1 ORDER BY created_at DESC, id DESC LIMIT 200",
    )
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        items.push(FreezeView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            scope: r.try_get("scope").map_err(crate::error::Error::from)?,
            requested_by: r
                .try_get("requested_by")
                .map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            expires_at: r.try_get("expires_at").map_err(crate::error::Error::from)?,
            ended_at: r.try_get("ended_at").map_err(crate::error::Error::from)?,
            end_reason: r.try_get("end_reason").map_err(crate::error::Error::from)?,
        });
    }
    Ok(Json(ItemsResponse { items }))
}

// ---------------------------------------------------------------------------
// POST /v1/accounts/{id}/unfreeze
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct UnfreezePayload {
    pub reason: String,
}

pub async fn unfreeze_account(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<UnfreezePayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(UNFREEZE_ROLES, "unfreezing account")?;
    auth.require_step_up("unfreezing account")?;
    if body.reason.len() > MAX_REASON_LEN {
        return Err(ApiError::bad_request(format!(
            "reason exceeds maximum length of {MAX_REASON_LEN} bytes"
        )));
    }
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    fraud::unfreeze_account(pool, account_id, &auth.principal, &body.reason).await?;
    Ok(Json(serde_json::json!({
        "account_id": account_id,
        "status": "open",
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/payments
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListPaymentsQuery {
    pub status: Option<String>,
    pub currency: Option<String>,
    pub account_id: Option<Uuid>,
    pub overdue_only: Option<bool>,
    pub held_only: Option<bool>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct PaymentSummary {
    pub id: Uuid,
    pub account_id: Uuid,
    pub beneficiary_id: Uuid,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub status: String,
    pub instant_requested: bool,
    pub expected_by: Option<DateTime<Utc>>,
    pub submitted_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
    pub has_active_hold: bool,
}

pub async fn list_payments(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListPaymentsQuery>,
) -> Result<Json<Page<PaymentSummary>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "listing payments")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref st) = q.status
        && !matches!(st.as_str(), "pending" | "completed" | "failed")
    {
        return Err(ApiError::bad_request(
            "status must be one of: pending, completed, failed",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT pm.id, pm.account_id, pm.beneficiary_id, pm.currency, pm.amount, pm.status, \
                pm.instant, pm.expected_by, pm.submitted_at, pm.completed_at, pm.failed_at, \
                EXISTS (SELECT 1 FROM hold_details h \
                        WHERE h.payment_id = pm.id AND h.status = 'active' AND h.expires_at > now()) AS has_active_hold \
         FROM payments pm \
         JOIN accounts a ON a.id = pm.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(ref status) = q.status {
        qb.push(" AND pm.status = ").push_bind(status);
    }
    if let Some(ref ccy) = q.currency {
        qb.push(" AND pm.currency = ")
            .push_bind(ccy.to_ascii_uppercase());
    }
    if let Some(aid) = q.account_id {
        qb.push(" AND pm.account_id = ").push_bind(aid);
    }
    if q.overdue_only == Some(true) {
        qb.push(
            " AND pm.status = 'pending' AND pm.expected_by IS NOT NULL AND pm.expected_by < now()",
        );
    }
    if q.held_only == Some(true) {
        qb.push(
            " AND EXISTS (SELECT 1 FROM hold_details h \
              WHERE h.payment_id = pm.id AND h.status = 'active' AND h.expires_at > now())",
        );
    }
    if let Some(from) = q.from {
        qb.push(" AND pm.submitted_at >= ").push_bind(from);
    }
    if let Some(to) = q.to {
        qb.push(" AND pm.submitted_at <= ").push_bind(to);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND pm.id < ").push_bind(cid);
    }
    qb.push(" ORDER BY pm.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(PaymentSummary {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            beneficiary_id: r
                .try_get("beneficiary_id")
                .map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            amount: r.try_get("amount").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            instant_requested: r.try_get("instant").map_err(crate::error::Error::from)?,
            expected_by: r
                .try_get("expected_by")
                .map_err(crate::error::Error::from)?,
            submitted_at: r
                .try_get("submitted_at")
                .map_err(crate::error::Error::from)?,
            completed_at: r
                .try_get("completed_at")
                .map_err(crate::error::Error::from)?,
            failed_at: r.try_get("failed_at").map_err(crate::error::Error::from)?,
            has_active_hold: r
                .try_get("has_active_hold")
                .map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|p| encode_uuid_cursor(p.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/reconciliation/breaks
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ReconciliationQuery {
    pub as_of: Option<DateTime<Utc>>,
    pub kind: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ReconciliationBreakView {
    pub payment_id: Uuid,
    pub kind: String,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub context: String,
}

#[derive(Debug, Serialize)]
pub struct ReconciliationResponse {
    pub as_of: DateTime<Utc>,
    pub items: Vec<ReconciliationBreakView>,
}

pub async fn list_reconciliation_breaks(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ReconciliationQuery>,
) -> Result<Json<ReconciliationResponse>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "viewing reconciliation breaks")?;
    let as_of = q.as_of.unwrap_or_else(Utc::now);
    let pool = state.pool_for(&auth.tenant_key);

    if let Some(ref k) = q.kind
        && !matches!(
            k.as_str(),
            "reservation_not_captured" | "reservation_not_released" | "overdue_pending"
        )
    {
        return Err(ApiError::bad_request(
            "kind must be one of: reservation_not_captured, reservation_not_released, overdue_pending",
        ));
    }

    let breaks = reconciliation::reconcile_in_tenant(pool, &auth.tenant_key, as_of).await?;

    let items = breaks
        .into_iter()
        .filter(|b| q.kind.as_deref().is_none_or(|k| k == b.kind))
        .map(|b| ReconciliationBreakView {
            payment_id: b.payment_id,
            kind: b.kind,
            currency: b.currency,
            amount: b.amount,
            context: b.context,
        })
        .collect();

    Ok(Json(ReconciliationResponse { as_of, items }))
}

// ---------------------------------------------------------------------------
// GET /v1/funding/positions
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct FundingPositionView {
    pub currency: String,
    pub route_confirmed: bool,
    pub partner: Option<String>,
    #[serde(with = "rust_decimal::serde::str")]
    pub available: Decimal,
    pub fallback_currency: Option<String>,
    pub updated_at: DateTime<Utc>,
}

pub async fn list_funding_positions(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<ItemsResponse<FundingPositionView>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "viewing funding positions")?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let rows = sqlx::query(
        "SELECT currency, route_confirmed, partner, available, fallback_currency, updated_at \
         FROM funding_positions WHERE tenant_key = $1 ORDER BY currency ASC",
    )
    .bind(&auth.tenant_key)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        items.push(FundingPositionView {
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            route_confirmed: r
                .try_get("route_confirmed")
                .map_err(crate::error::Error::from)?,
            partner: r.try_get("partner").map_err(crate::error::Error::from)?,
            available: r.try_get("available").map_err(crate::error::Error::from)?,
            fallback_currency: r
                .try_get("fallback_currency")
                .map_err(crate::error::Error::from)?,
            updated_at: r.try_get("updated_at").map_err(crate::error::Error::from)?,
        });
    }
    Ok(Json(ItemsResponse { items }))
}

// ---------------------------------------------------------------------------
// GET /v1/audit-trail
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SearchAuditQuery {
    pub account_id: Option<Uuid>,
    pub actor: Option<String>,
    pub action: Option<String>,
    pub entity_type: Option<String>,
    pub entity_id: Option<String>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AuditEntryView {
    pub id: i64,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub entity_type: String,
    pub entity_id: String,
    pub account_id: Option<Uuid>,
    pub detail: serde_json::Value,
    pub reason: Option<String>,
}

pub async fn search_audit_trail(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<SearchAuditQuery>,
) -> Result<Json<Page<AuditEntryView>>, ApiError> {
    auth.require_role(AUDIT_READ_ROLES, "searching tenant audit trail")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_i64_cursor).transpose()?;

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, occurred_at, actor, action, entity_type, entity_id, account_id, detail, reason \
         FROM audit_log WHERE tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(aid) = q.account_id {
        qb.push(" AND account_id = ").push_bind(aid);
    }
    if let Some(ref actor) = q.actor {
        qb.push(" AND actor = ").push_bind(actor);
    }
    if let Some(ref action) = q.action {
        qb.push(" AND action = ").push_bind(action);
    }
    if let Some(ref et) = q.entity_type {
        qb.push(" AND entity_type = ").push_bind(et);
    }
    if let Some(ref eid) = q.entity_id {
        qb.push(" AND entity_id = ").push_bind(eid);
    }
    if let Some(from) = q.from {
        qb.push(" AND occurred_at::date >= ").push_bind(from);
    }
    if let Some(to) = q.to {
        qb.push(" AND occurred_at::date <= ").push_bind(to);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(AuditEntryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            occurred_at: r
                .try_get("occurred_at")
                .map_err(crate::error::Error::from)?,
            actor: r.try_get("actor").map_err(crate::error::Error::from)?,
            action: r.try_get("action").map_err(crate::error::Error::from)?,
            entity_type: r
                .try_get("entity_type")
                .map_err(crate::error::Error::from)?,
            entity_id: r.try_get("entity_id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            detail: r.try_get("detail").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|e| encode_i64_cursor(e.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ===========================================================================
// Phase 2 — AML, Fraud Controls & Governance (BE-201 .. BE-206)
// ===========================================================================

const AML_READ_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ComplianceOfficer,
    Role::Auditor,
    Role::PlatformAdmin,
];

const AML_OVERRIDE_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::ComplianceOfficer,
    Role::PlatformAdmin,
];

const FRAUD_SETTINGS_WRITE_ROLES: &[Role] = &[
    Role::OpsApprover,
    Role::AmlAnalyst,
    Role::FraudAnalyst,
    Role::ComplianceOfficer,
    Role::PlatformAdmin,
];

const ALLOWED_FRAUD_SETTINGS: &[&str] = &[
    "first_time_beneficiary_hold",
    "velocity_max_payments_per_day",
    "unusual_amount_thresholds",
    "hold_expiry_hours",
];

// ---------------------------------------------------------------------------
// GET /v1/aml/screening-decisions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListScreeningQuery {
    pub decision: Option<String>,
    pub origin: Option<String>,
    pub account_id: Option<Uuid>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ScreeningDecisionView {
    pub id: Uuid,
    pub origin: String,
    pub account_id: Option<Uuid>,
    pub beneficiary_id: Option<Uuid>,
    pub currency: Option<String>,
    pub decision: String,
    pub reason_code: String,
    pub reason: Option<String>,
    pub overridable: bool,
    pub created_at: DateTime<Utc>,
    pub overridden_by: Option<String>,
    pub override_reason: Option<String>,
}

pub async fn list_screening_decisions(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListScreeningQuery>,
) -> Result<Json<Page<ScreeningDecisionView>>, ApiError> {
    auth.require_role(AML_READ_ROLES, "listing AML screening decisions")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref d) = q.decision
        && !matches!(d.as_str(), "block" | "allow")
    {
        return Err(ApiError::bad_request("decision must be 'block' or 'allow'"));
    }
    if let Some(ref o) = q.origin
        && !matches!(o.as_str(), "ours" | "funding_partner" | "scheme")
    {
        return Err(ApiError::bad_request(
            "origin must be one of: ours, funding_partner, scheme",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT sd.id, sd.origin, sd.account_id, sd.beneficiary_id, sd.currency, \
                sd.decision, sd.reason_code, sd.reason, sd.created_at, \
                so.overridden_by, so.reason AS override_reason \
         FROM screening_decisions sd \
         LEFT JOIN accounts a ON a.id = sd.account_id \
         LEFT JOIN products p ON p.id = a.product_id \
         LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id \
         LEFT JOIN accounts ab ON ab.id = b.account_id \
         LEFT JOIN products pb ON pb.id = ab.product_id \
         LEFT JOIN LATERAL ( \
             SELECT overridden_by, reason FROM screening_overrides \
             WHERE decision_id = sd.id ORDER BY created_at DESC LIMIT 1 \
         ) so ON true \
         WHERE COALESCE(p.tenant_key, pb.tenant_key) = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(ref d) = q.decision {
        qb.push(" AND sd.decision = ").push_bind(d);
    }
    if let Some(ref o) = q.origin {
        qb.push(" AND sd.origin = ").push_bind(o);
    }
    if let Some(aid) = q.account_id {
        qb.push(" AND sd.account_id = ").push_bind(aid);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND sd.id < ").push_bind(cid);
    }
    qb.push(" ORDER BY sd.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        let origin: String = r.try_get("origin").map_err(crate::error::Error::from)?;
        let decision: String = r.try_get("decision").map_err(crate::error::Error::from)?;
        items.push(ScreeningDecisionView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            overridable: decision == "block" && origin != "funding_partner",
            origin,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            beneficiary_id: r
                .try_get("beneficiary_id")
                .map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            decision,
            reason_code: r
                .try_get("reason_code")
                .map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            overridden_by: r
                .try_get("overridden_by")
                .map_err(crate::error::Error::from)?,
            override_reason: r
                .try_get("override_reason")
                .map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|d| encode_uuid_cursor(d.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// POST /v1/aml/screening-decisions/{id}/override
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct OverrideScreeningPayload {
    pub reason: String,
}

pub async fn override_screening_block(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(decision_id): Path<Uuid>,
    Json(body): Json<OverrideScreeningPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(AML_OVERRIDE_ROLES, "overriding screening block")?;
    auth.require_step_up("overriding screening block")?;
    if body.reason.len() > MAX_REASON_LEN {
        return Err(ApiError::bad_request(format!(
            "reason exceeds maximum length of {MAX_REASON_LEN} bytes"
        )));
    }
    let pool = state.pool_for(&auth.tenant_key);

    // SEC-08 / SEC-09: resolve tenant ownership inside tenant-scoped tx.
    let target: Option<(Option<Uuid>, Option<Uuid>)> = {
        let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
        sqlx::query_as(
            "SELECT sd.account_id, b.account_id AS benef_account_id \
             FROM screening_decisions sd \
             LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id \
             WHERE sd.id = $1",
        )
        .bind(decision_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?
    };
    match target {
        None => {
            return Err(
                crate::error::Error::NotFound(format!("screening decision {decision_id}")).into(),
            );
        }
        Some((Some(account_id), _)) | Some((None, Some(account_id))) => {
            verify_account_tenant(pool, &auth, account_id).await?;
        }
        Some((None, None)) => {
            return Err(
                crate::error::Error::NotFound(format!("screening decision {decision_id}")).into(),
            );
        }
    }

    fraud::clear_screening_block(pool, decision_id, &auth.principal, &body.reason).await?;
    Ok(Json(serde_json::json!({
        "decision_id": decision_id,
        "overridden": true,
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/fraud/holds
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListFraudHoldsQuery {
    pub status: Option<String>,
    pub kind: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

pub async fn list_fraud_holds(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListFraudHoldsQuery>,
) -> Result<Json<Page<HoldView>>, ApiError> {
    auth.require_role(AML_READ_ROLES, "listing fraud holds")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref st) = q.status
        && !matches!(st.as_str(), "active" | "released" | "expired" | "cancelled")
    {
        return Err(ApiError::bad_request(
            "status must be one of: active, released, expired, cancelled",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT h.id, h.account_id, h.payment_id, h.movement_id, h.kind, h.reason, \
                h.amount, h.currency, h.status, h.expires_at, h.authorising_party, \
                h.released_by, h.released_at, h.created_at \
         FROM hold_details h \
         JOIN accounts a ON a.id = h.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(ref st) = q.status {
        qb.push(" AND h.status = ").push_bind(st);
    }
    if let Some(ref kind) = q.kind {
        qb.push(" AND h.kind = ").push_bind(kind);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND h.id < ").push_bind(cid);
    }
    qb.push(" ORDER BY h.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(HoldView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            payment_id: r.try_get("payment_id").map_err(crate::error::Error::from)?,
            movement_id: r
                .try_get("movement_id")
                .map_err(crate::error::Error::from)?,
            kind: r.try_get("kind").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            amount: r.try_get("amount").map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            expires_at: r.try_get("expires_at").map_err(crate::error::Error::from)?,
            authorising_party: r
                .try_get("authorising_party")
                .map_err(crate::error::Error::from)?,
            released_by: r
                .try_get("released_by")
                .map_err(crate::error::Error::from)?,
            released_at: r
                .try_get("released_at")
                .map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|h| encode_uuid_cursor(h.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/fraud/freezes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListFraudFreezesQuery {
    pub active_only: Option<bool>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

pub async fn list_fraud_freezes(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListFraudFreezesQuery>,
) -> Result<Json<Page<FreezeView>>, ApiError> {
    auth.require_role(AML_READ_ROLES, "listing account freezes")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT f.id, f.account_id, f.reason, f.scope, f.requested_by, \
                f.created_at, f.expires_at, f.ended_at, f.end_reason \
         FROM account_freezes f \
         JOIN accounts a ON a.id = f.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if q.active_only.unwrap_or(true) {
        qb.push(" AND f.ended_at IS NULL");
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND f.id < ").push_bind(cid);
    }
    qb.push(" ORDER BY f.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(FreezeView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            scope: r.try_get("scope").map_err(crate::error::Error::from)?,
            requested_by: r
                .try_get("requested_by")
                .map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            expires_at: r.try_get("expires_at").map_err(crate::error::Error::from)?,
            ended_at: r.try_get("ended_at").map_err(crate::error::Error::from)?,
            end_reason: r.try_get("end_reason").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|f| encode_uuid_cursor(f.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/fraud/settings & PUT /v1/fraud/settings/{setting}
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct FraudSettingView {
    pub setting: String,
    pub value: serde_json::Value,
    pub updated_at: DateTime<Utc>,
    pub actor: Option<String>,
}

pub async fn get_fraud_settings(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<ItemsResponse<FraudSettingView>>, ApiError> {
    auth.require_role(AML_READ_ROLES, "viewing fraud control settings")?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let rows = sqlx::query(
        "SELECT setting, value, updated_at, actor FROM fraud_control_settings \
         WHERE tenant_key = $1 ORDER BY setting ASC",
    )
    .bind(&auth.tenant_key)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        items.push(FraudSettingView {
            setting: r.try_get("setting").map_err(crate::error::Error::from)?,
            value: r.try_get("value").map_err(crate::error::Error::from)?,
            updated_at: r.try_get("updated_at").map_err(crate::error::Error::from)?,
            actor: r.try_get("actor").map_err(crate::error::Error::from)?,
        });
    }
    Ok(Json(ItemsResponse { items }))
}

#[derive(Debug, Deserialize)]
pub struct UpdateFraudSettingPayload {
    pub value: serde_json::Value,
}

pub async fn update_fraud_setting(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(setting): Path<String>,
    Json(body): Json<UpdateFraudSettingPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        FRAUD_SETTINGS_WRITE_ROLES,
        "updating fraud control settings",
    )?;
    auth.require_step_up("updating fraud control settings")?;
    if !ALLOWED_FRAUD_SETTINGS.contains(&setting.as_str()) {
        return Err(ApiError::bad_request(format!(
            "unsupported fraud setting '{setting}'"
        )));
    }
    let pool = state.pool_for(&auth.tenant_key);
    fraud::set_fraud_setting_in_tenant(
        pool,
        &auth.tenant_key,
        &setting,
        body.value.clone(),
        &auth.principal,
    )
    .await?;
    Ok(Json(serde_json::json!({
        "setting": setting,
        "value": body.value,
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/change-authority/requests
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListChangeRequestsQuery {
    pub status: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ChangeRequestSummary {
    pub id: Uuid,
    pub change_class: String,
    pub payload: serde_json::Value,
    pub maker: String,
    pub why: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    pub reject_reason: Option<String>,
    pub applied_at: Option<DateTime<Utc>>,
}

pub async fn list_change_requests(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListChangeRequestsQuery>,
) -> Result<Json<Page<ChangeRequestSummary>>, ApiError> {
    auth.require_role(AUDIT_READ_ROLES, "listing change authority requests")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;

    if let Some(ref st) = q.status
        && !matches!(st.as_str(), "pending" | "applied" | "rejected")
    {
        return Err(ApiError::bad_request(
            "status must be one of: pending, applied, rejected",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, change_class, payload, maker, why, status, created_at, \
                decided_at, decided_by, reject_reason, applied_at \
         FROM tenant_change_requests WHERE tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);

    if let Some(ref st) = q.status {
        qb.push(" AND status = ").push_bind(st);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(ChangeRequestSummary {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            change_class: r
                .try_get("change_class")
                .map_err(crate::error::Error::from)?,
            payload: r.try_get("payload").map_err(crate::error::Error::from)?,
            maker: r.try_get("maker").map_err(crate::error::Error::from)?,
            why: r.try_get("why").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            decided_at: r.try_get("decided_at").map_err(crate::error::Error::from)?,
            decided_by: r.try_get("decided_by").map_err(crate::error::Error::from)?,
            reject_reason: r
                .try_get("reject_reason")
                .map_err(crate::error::Error::from)?,
            applied_at: r.try_get("applied_at").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|c| encode_uuid_cursor(c.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ===========================================================================
// Phase 3 — Advanced Ops, Integrity, Export & Queues (BE-301 .. BE-306)
// ===========================================================================

// ---------------------------------------------------------------------------
// POST /v1/payments/{id}/recall
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RecallPaymentPayload {
    pub reason: String,
}

pub async fn recall_payment(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(payment_id): Path<Uuid>,
    Json(body): Json<RecallPaymentPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::OpsApprover, Role::PlatformAdmin],
        "requesting payment recall",
    )?;
    auth.require_step_up("requesting payment recall")?;
    if body.reason.trim().is_empty() || body.reason.len() > MAX_REASON_LEN {
        return Err(ApiError::bad_request(format!(
            "reason must be non-empty and at most {MAX_REASON_LEN} bytes"
        )));
    }
    let pool = state.pool_for(&auth.tenant_key);
    let account_id: Option<Uuid> = {
        let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
        sqlx::query_scalar("SELECT account_id FROM payments WHERE id = $1")
            .bind(payment_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::Error::from)?
    };
    let account_id =
        account_id.ok_or_else(|| crate::error::Error::NotFound(format!("payment {payment_id}")))?;
    verify_account_tenant(pool, &auth, account_id).await?;

    let event_id = crate::service::payments::request_recall_with_reason(
        pool,
        crate::service::payments::RecallRequest {
            payment_id,
            occurred_at: Utc::now(),
            actor: auth.principal,
        },
        Some(body.reason.trim()),
    )
    .await?;
    Ok(Json(serde_json::json!({
        "payment_id": payment_id,
        "event_id": event_id,
        "status": "recall_requested",
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}/batches & GET /v1/batches/{id}
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListBatchesQuery {
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct BatchSummaryView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: String,
    pub status: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub total_amount: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub total_fee: Decimal,
    pub item_count: i32,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

#[derive(Debug, Serialize)]
pub struct BatchItemView {
    pub id: Uuid,
    pub seq: i32,
    pub beneficiary_id: Uuid,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub reference: Option<String>,
    pub outcome: String,
    pub rejection_reason: Option<String>,
    pub payment_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct BatchDetailView {
    pub batch: BatchSummaryView,
    pub items: Vec<BatchItemView>,
}

pub async fn list_account_batches(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Query(q): Query<ListBatchesQuery>,
) -> Result<Json<Page<BatchSummaryView>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "listing payment batches")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, account_id, currency, status, total_amount, total_fee, item_count, \
                created_at, created_by \
         FROM payment_batches WHERE account_id = ",
    );
    qb.push_bind(account_id);
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(BatchSummaryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            total_amount: r
                .try_get("total_amount")
                .map_err(crate::error::Error::from)?,
            total_fee: r.try_get("total_fee").map_err(crate::error::Error::from)?,
            item_count: r.try_get("item_count").map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            created_by: r.try_get("created_by").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|b| encode_uuid_cursor(b.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

pub async fn get_batch_detail(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(batch_id): Path<Uuid>,
) -> Result<Json<BatchDetailView>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "viewing payment batch detail")?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let r = sqlx::query(
        "SELECT id, account_id, currency, status, total_amount, total_fee, item_count, \
                created_at, created_by \
         FROM payment_batches WHERE id = $1",
    )
    .bind(batch_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?
    .ok_or_else(|| crate::error::Error::NotFound(format!("batch {batch_id}")))?;
    let account_id: Uuid = r.try_get("account_id").map_err(crate::error::Error::from)?;
    verify_account_tenant(pool, &auth, account_id).await?;

    let batch = BatchSummaryView {
        id: r.try_get("id").map_err(crate::error::Error::from)?,
        account_id,
        currency: r.try_get("currency").map_err(crate::error::Error::from)?,
        status: r.try_get("status").map_err(crate::error::Error::from)?,
        total_amount: r
            .try_get("total_amount")
            .map_err(crate::error::Error::from)?,
        total_fee: r.try_get("total_fee").map_err(crate::error::Error::from)?,
        item_count: r.try_get("item_count").map_err(crate::error::Error::from)?,
        created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
        created_by: r.try_get("created_by").map_err(crate::error::Error::from)?,
    };

    let item_rows = sqlx::query(
        "SELECT id, seq, beneficiary_id, amount, reference, outcome, rejection_reason, payment_id \
         FROM payment_batch_items WHERE batch_id = $1 ORDER BY seq ASC",
    )
    .bind(batch_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;
    let mut items = Vec::with_capacity(item_rows.len());
    for ir in item_rows {
        items.push(BatchItemView {
            id: ir.try_get("id").map_err(crate::error::Error::from)?,
            seq: ir.try_get("seq").map_err(crate::error::Error::from)?,
            beneficiary_id: ir
                .try_get("beneficiary_id")
                .map_err(crate::error::Error::from)?,
            amount: ir.try_get("amount").map_err(crate::error::Error::from)?,
            reference: ir.try_get("reference").map_err(crate::error::Error::from)?,
            outcome: ir.try_get("outcome").map_err(crate::error::Error::from)?,
            rejection_reason: ir
                .try_get("rejection_reason")
                .map_err(crate::error::Error::from)?,
            payment_id: ir
                .try_get("payment_id")
                .map_err(crate::error::Error::from)?,
        });
    }

    Ok(Json(BatchDetailView { batch, items }))
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}/schedules & PATCH /v1/schedules/{id}
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ScheduleSummaryView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub kind: String,
    pub beneficiary_id: Option<Uuid>,
    pub to_account: Option<Uuid>,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub frequency: String,
    pub reference: Option<String>,
    pub next_run_date: NaiveDate,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

pub async fn list_account_schedules(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
) -> Result<Json<ItemsResponse<ScheduleSummaryView>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "listing payment schedules")?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let rows = sqlx::query(
        "SELECT id, account_id, kind, beneficiary_id, to_account, currency, amount, \
                frequency, reference, next_run_date, status, created_at, created_by \
         FROM payment_schedules WHERE account_id = $1 ORDER BY next_run_date ASC, id DESC",
    )
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        items.push(ScheduleSummaryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            kind: r.try_get("kind").map_err(crate::error::Error::from)?,
            beneficiary_id: r
                .try_get("beneficiary_id")
                .map_err(crate::error::Error::from)?,
            to_account: r.try_get("to_account").map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            amount: r.try_get("amount").map_err(crate::error::Error::from)?,
            frequency: r.try_get("frequency").map_err(crate::error::Error::from)?,
            reference: r.try_get("reference").map_err(crate::error::Error::from)?,
            next_run_date: r
                .try_get("next_run_date")
                .map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            created_by: r.try_get("created_by").map_err(crate::error::Error::from)?,
        });
    }
    Ok(Json(ItemsResponse { items }))
}

#[derive(Debug, Deserialize)]
pub struct UpdateSchedulePayload {
    pub action: String,
    pub amount: Option<Decimal>,
    pub reference: Option<String>,
    pub next_run_date: Option<NaiveDate>,
}

pub async fn update_schedule(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(schedule_id): Path<Uuid>,
    Json(body): Json<UpdateSchedulePayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::OpsAgent, Role::OpsApprover, Role::PlatformAdmin],
        "updating payment schedule",
    )?;
    let pool = state.pool_for(&auth.tenant_key);
    let account_id: Option<Uuid> = {
        let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
        sqlx::query_scalar("SELECT account_id FROM payment_schedules WHERE id = $1")
            .bind(schedule_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::Error::from)?
    };
    let account_id = account_id
        .ok_or_else(|| crate::error::Error::NotFound(format!("schedule {schedule_id}")))?;
    verify_account_tenant(pool, &auth, account_id).await?;

    let updated = match body.action.as_str() {
        "skip_next" => {
            crate::service::payments::skip_next_occurrence(pool, schedule_id, &auth.principal)
                .await?
        }
        "cancel" => {
            crate::service::payments::cancel_schedule(pool, schedule_id, &auth.principal).await?
        }
        "amend" => {
            crate::service::payments::amend_schedule(
                pool,
                crate::service::payments::AmendScheduleRequest {
                    schedule_id,
                    amount: body.amount,
                    reference: body.reference,
                    next_run_date: body.next_run_date,
                    actor: auth.principal,
                },
            )
            .await?
        }
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid schedule action '{other}'; expected amend, skip_next, or cancel"
            )));
        }
    };

    Ok(Json(serde_json::json!({
        "id": updated.id,
        "status": updated.status,
        "next_run_date": updated.next_run_date,
        "amount": updated.amount.to_string(),
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/audit-trail/export
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ExportAuditQuery {
    pub format: Option<String>,
    pub account_id: Option<Uuid>,
    pub from: NaiveDate,
    pub to: NaiveDate,
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub async fn export_audit_trail(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ExportAuditQuery>,
) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;
    use sha2::{Digest, Sha256};

    auth.require_role(
        &[Role::Auditor, Role::ComplianceOfficer, Role::PlatformAdmin],
        "exporting audit trail",
    )?;
    if (q.to - q.from).num_days() < 0 || (q.to - q.from).num_days() > 366 {
        return Err(ApiError::bad_request(
            "export date range must be between 0 and 366 days",
        ));
    }
    let fmt = q.format.as_deref().unwrap_or("csv");
    if !matches!(fmt, "csv" | "json") {
        return Err(ApiError::bad_request("format must be 'csv' or 'json'"));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, occurred_at, actor, action, entity_type, entity_id, account_id, detail, reason \
         FROM audit_log WHERE tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);
    if let Some(aid) = q.account_id {
        qb.push(" AND account_id = ").push_bind(aid);
    }
    qb.push(" AND occurred_at::date >= ")
        .push_bind(q.from)
        .push(" AND occurred_at::date <= ")
        .push_bind(q.to)
        .push(" ORDER BY id ASC LIMIT 10000");

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let mut entries = Vec::with_capacity(rows.len());
    for r in rows {
        entries.push(AuditEntryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            occurred_at: r
                .try_get("occurred_at")
                .map_err(crate::error::Error::from)?,
            actor: r.try_get("actor").map_err(crate::error::Error::from)?,
            action: r.try_get("action").map_err(crate::error::Error::from)?,
            entity_type: r
                .try_get("entity_type")
                .map_err(crate::error::Error::from)?,
            entity_id: r.try_get("entity_id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            detail: r.try_get("detail").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
        });
    }

    let (content_type, body) = if fmt == "json" {
        let json = serde_json::to_string(&entries)
            .map_err(|_| ApiError::service_unavailable("failed to serialize audit export"))?;
        ("application/json", json)
    } else {
        let mut csv = String::from(
            "id,occurred_at,actor,action,entity_type,entity_id,account_id,reason,detail\n",
        );
        for e in &entries {
            let aid = e.account_id.map(|u| u.to_string()).unwrap_or_default();
            let reason = e.reason.as_deref().unwrap_or("");
            let detail = e.detail.to_string();
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{}\n",
                e.id,
                e.occurred_at.to_rfc3339(),
                csv_escape(&e.actor),
                csv_escape(&e.action),
                csv_escape(&e.entity_type),
                csv_escape(&e.entity_id),
                aid,
                csv_escape(reason),
                csv_escape(&detail),
            ));
        }
        ("text/csv; charset=utf-8", csv)
    };

    let digest = Sha256::digest(body.as_bytes());
    let sha_hex = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();

    // Record the export itself in the append-only audit log inside the tenant tx.
    crate::service::audit::record(
        &mut *tx,
        &auth.principal,
        "audit_log_exported",
        "audit_export",
        &sha_hex,
        q.account_id,
        Some(&auth.tenant_key),
        serde_json::json!({
            "format": fmt,
            "from": q.from,
            "to": q.to,
            "row_count": entries.len(),
            "sha256": sha_hex,
        }),
        None,
    )
    .await?;
    tx.commit().await.map_err(crate::error::Error::from)?;

    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::HeaderName::from_static("x-content-sha256"), sha_hex),
        ],
        body,
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// POST /v1/accounts/{id}/integrity/verify
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct VerifyIntegrityPayload {
    pub currency: String,
}

pub async fn verify_account_integrity(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(account_id): Path<Uuid>,
    Json(body): Json<VerifyIntegrityPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        INTEGRITY_VERIFY_ROLES,
        "verifying ledger hash chain integrity",
    )?;
    let ccy = crate::money::Currency::parse(&body.currency)?;
    let pool = state.pool_for(&auth.tenant_key);
    verify_account_tenant(pool, &auth, account_id).await?;

    let keyring = crate::service::integrity::active_keyring();
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let report = crate::service::integrity::verify_account_chain_with_keyring_conn(
        &mut tx,
        account_id,
        ccy.code(),
        &keyring,
    )
    .await?;

    let verified = report.violations.is_empty();
    let first_violation = report.violations.first().map(|v| format!("{:?}", v.kind));
    let (broken_movement_id, broken_chain_seq) = match report.violations.first().map(|v| &v.kind) {
        Some(crate::service::integrity::TamperKind::InvalidMac {
            movement_id,
            chain_seq,
        }) => (Some(*movement_id), Some(*chain_seq)),
        Some(crate::service::integrity::TamperKind::UnsignedMovement { movement_id }) => {
            (Some(*movement_id), None)
        }
        Some(crate::service::integrity::TamperKind::MissingChainSeq { expected_seq }) => {
            (None, Some(*expected_seq))
        }
        Some(crate::service::integrity::TamperKind::TailMismatch {
            expected_last_seq, ..
        }) => (None, Some(*expected_last_seq)),
        None => (None, None),
    };

    Ok(Json(serde_json::json!({
        "account_id": report.account_id,
        "currency": report.currency,
        "verified": verified,
        "checked_movements": report.verified_rows,
        "tip_seq": report.last_seq,
        "key_id": report.key_id,
        "broken_movement_id": broken_movement_id,
        "broken_chain_seq": broken_chain_seq,
        "violation_count": report.violations.len(),
        "failure_reason": first_violation,
        "verified_at": Utc::now(),
    })))
}

// ---------------------------------------------------------------------------
// GET /v1/disputes & GET /v1/reimbursement/claims
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListQueueQuery {
    pub status: Option<String>,
    pub account_id: Option<Uuid>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct DisputeSummaryView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub movement_id: Uuid,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    pub raised_by: String,
    pub reason: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
}

pub async fn list_disputes(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListQueueQuery>,
) -> Result<Json<Page<DisputeSummaryView>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "listing disputes")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT d.id, d.account_id, d.movement_id, d.currency, d.amount, \
                d.raised_by, d.reason, d.status, d.created_at, d.resolved_at \
         FROM disputes d \
         JOIN accounts a ON a.id = d.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);
    if let Some(ref st) = q.status {
        qb.push(" AND d.status = ").push_bind(st);
    }
    if let Some(aid) = q.account_id {
        qb.push(" AND d.account_id = ").push_bind(aid);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND d.id < ").push_bind(cid);
    }
    qb.push(" ORDER BY d.id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(DisputeSummaryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            movement_id: r
                .try_get("movement_id")
                .map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            amount: r.try_get("amount").map_err(crate::error::Error::from)?,
            raised_by: r.try_get("raised_by").map_err(crate::error::Error::from)?,
            reason: r.try_get("reason").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
            resolved_at: r
                .try_get("resolved_at")
                .map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|d| encode_uuid_cursor(d.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

#[derive(Debug, Serialize)]
pub struct ReimbursementClaimSummaryView {
    pub id: Uuid,
    pub market: String,
    pub account_id: Uuid,
    pub payment_id: Uuid,
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount_claimed: Decimal,
    pub raised_by: String,
    pub status: String,
    pub deadline: NaiveDate,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub paid_movement_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

pub async fn list_reimbursement_claims(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListQueueQuery>,
) -> Result<Json<Page<ReimbursementClaimSummaryView>>, ApiError> {
    auth.require_role(PAYMENT_READ_ROLES, "listing reimbursement claims")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;
    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, market, account_id, payment_id, currency, amount_claimed, raised_by, \
                status, deadline, decided_by, decided_at, paid_movement_id, created_at \
         FROM reimbursement_claims WHERE tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);
    if let Some(ref st) = q.status {
        qb.push(" AND status = ").push_bind(st);
    }
    if let Some(aid) = q.account_id {
        qb.push(" AND account_id = ").push_bind(aid);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        items.push(ReimbursementClaimSummaryView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            market: r.try_get("market").map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            payment_id: r.try_get("payment_id").map_err(crate::error::Error::from)?,
            currency: r.try_get("currency").map_err(crate::error::Error::from)?,
            amount_claimed: r
                .try_get("amount_claimed")
                .map_err(crate::error::Error::from)?,
            raised_by: r.try_get("raised_by").map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            deadline: r.try_get("deadline").map_err(crate::error::Error::from)?,
            decided_by: r.try_get("decided_by").map_err(crate::error::Error::from)?,
            decided_at: r.try_get("decided_at").map_err(crate::error::Error::from)?,
            paid_movement_id: r
                .try_get("paid_movement_id")
                .map_err(crate::error::Error::from)?,
            created_at: r.try_get("created_at").map_err(crate::error::Error::from)?,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|c| encode_uuid_cursor(c.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

// ---------------------------------------------------------------------------
// GET /v1/ops/dead-letters & POST /v1/ops/dead-letters/{id}/resolve (TR-24)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListDeadLettersQuery {
    pub status: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct DeadLetterView {
    pub id: Uuid,
    pub tenant_key: String,
    pub topic: String,
    pub command_id: Uuid,
    pub idempotency_key: String,
    pub command_type: String,
    pub account_id: Option<Uuid>,
    pub payload: serde_json::Value,
    pub error_reason: String,
    pub retry_count: i32,
    pub status: String,
    pub owner: Option<String>,
    pub resolution_note: Option<String>,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub age_seconds: i64,
}

pub async fn list_dead_letters(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(q): Query<ListDeadLettersQuery>,
) -> Result<Json<Page<DeadLetterView>>, ApiError> {
    auth.require_role(AUDIT_READ_ROLES, "listing command dead letters")?;
    let limit = clamp_limit(q.limit)?;
    let cursor_id = q.cursor.as_deref().map(decode_uuid_cursor).transpose()?;
    if let Some(ref st) = q.status
        && !matches!(st.as_str(), "open" | "acknowledged" | "resolved")
    {
        return Err(ApiError::bad_request(
            "status must be 'open', 'acknowledged', or 'resolved'",
        ));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, tenant_key, topic, command_id, idempotency_key, command_type, \
                account_id, payload, error_reason, retry_count, status, owner, \
                resolution_note, resolved_by, resolved_at, created_at, updated_at \
         FROM command_dead_letters WHERE tenant_key = ",
    );
    qb.push_bind(&auth.tenant_key);
    if let Some(ref st) = q.status {
        qb.push(" AND status = ").push_bind(st);
    }
    if let Some(cid) = cursor_id {
        qb.push(" AND id < ").push_bind(cid);
    }
    qb.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);

    let rows = qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    let has_more = rows.len() > limit as usize;
    let take = rows.len().min(limit as usize);
    let now = Utc::now();

    let mut items = Vec::with_capacity(take);
    for r in &rows[..take] {
        let created_at: DateTime<Utc> =
            r.try_get("created_at").map_err(crate::error::Error::from)?;
        items.push(DeadLetterView {
            id: r.try_get("id").map_err(crate::error::Error::from)?,
            tenant_key: r.try_get("tenant_key").map_err(crate::error::Error::from)?,
            topic: r.try_get("topic").map_err(crate::error::Error::from)?,
            command_id: r.try_get("command_id").map_err(crate::error::Error::from)?,
            idempotency_key: r
                .try_get("idempotency_key")
                .map_err(crate::error::Error::from)?,
            command_type: r
                .try_get("command_type")
                .map_err(crate::error::Error::from)?,
            account_id: r.try_get("account_id").map_err(crate::error::Error::from)?,
            payload: r.try_get("payload").map_err(crate::error::Error::from)?,
            error_reason: r
                .try_get("error_reason")
                .map_err(crate::error::Error::from)?,
            retry_count: r
                .try_get("retry_count")
                .map_err(crate::error::Error::from)?,
            status: r.try_get("status").map_err(crate::error::Error::from)?,
            owner: r.try_get("owner").map_err(crate::error::Error::from)?,
            resolution_note: r
                .try_get("resolution_note")
                .map_err(crate::error::Error::from)?,
            resolved_by: r
                .try_get("resolved_by")
                .map_err(crate::error::Error::from)?,
            resolved_at: r
                .try_get("resolved_at")
                .map_err(crate::error::Error::from)?,
            created_at,
            updated_at: r.try_get("updated_at").map_err(crate::error::Error::from)?,
            age_seconds: (now - created_at).num_seconds().max(0),
        });
    }
    let next_cursor = if has_more {
        items.last().map(|d| encode_uuid_cursor(d.id))
    } else {
        None
    };

    Ok(Json(Page { items, next_cursor }))
}

#[derive(Debug, Deserialize)]
pub struct ResolveDeadLetterPayload {
    pub action: String,
    pub owner: Option<String>,
    pub note: Option<String>,
}

pub async fn resolve_dead_letter(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(dlq_id): Path<Uuid>,
    Json(body): Json<ResolveDeadLetterPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    auth.require_role(
        &[Role::OpsApprover, Role::PlatformAdmin],
        "resolving command dead letter",
    )?;
    auth.require_step_up("resolving command dead letter")?;
    let next_status = match body.action.as_str() {
        "acknowledge" => "acknowledged",
        "resolve" => "resolved",
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid dead-letter action '{other}'; expected 'acknowledge' or 'resolve'"
            )));
        }
    };
    if let Some(ref note) = body.note
        && note.len() > MAX_REASON_LEN
    {
        return Err(ApiError::bad_request(format!(
            "note exceeds maximum length of {MAX_REASON_LEN}"
        )));
    }

    let pool = state.pool_for(&auth.tenant_key);
    let mut tx = crate::db::begin_tenant_tx(pool, &auth.tenant_key).await?;
    let row = sqlx::query(
        "SELECT account_id, status, command_id, command_type \
         FROM command_dead_letters WHERE id = $1 AND tenant_key = $2 FOR UPDATE",
    )
    .bind(dlq_id)
    .bind(&auth.tenant_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::Error::from)?
    .ok_or_else(|| crate::error::Error::NotFound(format!("dead letter {dlq_id}")))?;
    let account_id: Option<Uuid> = row
        .try_get("account_id")
        .map_err(crate::error::Error::from)?;
    let command_id: Uuid = row
        .try_get("command_id")
        .map_err(crate::error::Error::from)?;
    let command_type: String = row
        .try_get("command_type")
        .map_err(crate::error::Error::from)?;

    let owner = body
        .owner
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&auth.principal);

    if next_status == "resolved" {
        sqlx::query(
            "UPDATE command_dead_letters \
             SET status = 'resolved', owner = $3, resolution_note = coalesce($4, resolution_note), \
                 resolved_by = $5, resolved_at = now(), updated_at = now() \
             WHERE id = $1 AND tenant_key = $2",
        )
        .bind(dlq_id)
        .bind(&auth.tenant_key)
        .bind(owner)
        .bind(body.note.as_deref())
        .bind(&auth.principal)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    } else {
        sqlx::query(
            "UPDATE command_dead_letters \
             SET status = 'acknowledged', owner = $3, resolution_note = coalesce($4, resolution_note), \
                 updated_at = now() \
             WHERE id = $1 AND tenant_key = $2",
        )
        .bind(dlq_id)
        .bind(&auth.tenant_key)
        .bind(owner)
        .bind(body.note.as_deref())
        .execute(&mut *tx)
        .await
        .map_err(crate::error::Error::from)?;
    }

    crate::service::audit::record(
        &mut *tx,
        &auth.principal,
        if next_status == "resolved" {
            "command_dead_letter_resolved"
        } else {
            "command_dead_letter_acknowledged"
        },
        "command_dead_letter",
        &dlq_id.to_string(),
        account_id,
        Some(&auth.tenant_key),
        serde_json::json!({
            "command_id": command_id.to_string(),
            "command_type": command_type,
            "owner": owner,
            "status": next_status,
            "note": body.note,
        }),
        body.note.as_deref(),
    )
    .await?;

    tx.commit().await.map_err(crate::error::Error::from)?;
    Ok(Json(serde_json::json!({
        "id": dlq_id,
        "status": next_status,
        "owner": owner,
    })))
}
