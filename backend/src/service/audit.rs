//! Audit trail (US-005, Epic 0).
//!
//! Realises: FR-901 (every state change affecting money or entitlement is
//! permanently recorded with who/what/when/why), FR-902 (corrections are
//! new records — the trail is append-only, enforced by database triggers),
//! and the auditor DoD: take any period and reproduce the complete
//! population of changes to an account.
//!
//! The trail is assembled from two sources of entries about one account:
//! entries about the account itself, and entries about any movement on it
//! (deposits, holds, reversals, transfers). Both were written by the
//! services at the moment of the change; this module only reads them back.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::Result;

#[derive(Debug)]
pub struct TrailRequest {
    pub account_id: Uuid,
    /// Inclusive period bounds (on the recording date); None = unbounded.
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
}

/// One audited state change: who / what / when / why (FR-901).
#[derive(Debug)]
pub struct TrailEntry {
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub entity_type: String,
    pub entity_id: String,
    pub detail: serde_json::Value,
    pub reason: Option<String>,
}

/// R3: record one audit row with first-class tenant/account columns, so an
/// account's complete population is reachable from the indexed columns
/// rather than a JSONB scan. Accepts any SQLx executor (pool or tx).
#[allow(clippy::too_many_arguments)]
pub async fn record<'e, E>(
    exec: E,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    account_id: Option<Uuid>,
    tenant_key: Option<&str>,
    detail: serde_json::Value,
    reason: Option<&str>,
) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, account_id, tenant_key, detail, reason) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(account_id)
    .bind(tenant_key)
    .bind(detail)
    .bind(reason)
    .execute(exec)
    .await?;
    Ok(())
}

pub async fn trail(pool: &PgPool, req: TrailRequest) -> Result<Vec<TrailEntry>> {
    // H-2: resolve the account's owning tenant and constrain audit_log reads
    // so cross-tenant rows can never leak via `detail->>'account_id'` or
    // `entity_id` matches.
    let tenant_key: String = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| crate::error::Error::NotFound(format!("account {}", req.account_id)))?;

    trail_in_tenant(pool, &tenant_key, req).await
}

/// SEC-09: read an account's audit trail inside a tenant-scoped transaction
/// (`app.tenant_key`) so fail-closed RLS applies cleanly under `corebank_app`.
pub async fn trail_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    req: TrailRequest,
) -> Result<Vec<TrailEntry>> {
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    let owner_tenant: Option<String> = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(&mut *tx)
    .await?;
    if owner_tenant.as_deref() != Some(tenant_key) {
        return Err(crate::error::Error::NotFound(format!(
            "account {}",
            req.account_id
        )));
    }

    // Period bounds apply to the recording date (when the change happened),
    // not the value date (which business day it affects).
    let base = "SELECT occurred_at, actor, action, entity_type, entity_id, detail, reason \
                FROM audit_log \
                WHERE (tenant_key IS NULL OR tenant_key = $2) \
                  AND ((entity_type = 'account' AND entity_id = $1) \
                   OR (account_id = $1::uuid) \
                   OR (entity_type = 'movement' AND entity_id IN \
                       (SELECT id::text FROM movements WHERE account_id = $1::uuid)) \
                   OR (entity_type = 'payment' AND entity_id IN \
                       (SELECT id::text FROM payments WHERE account_id = $1::uuid)) \
                   OR (entity_type = 'dispute' AND entity_id IN \
                       (SELECT id::text FROM disputes WHERE account_id = $1::uuid)) \
                   OR (detail->>'account_id' = $1))";
    let mut sql = base.to_string();
    let mut next = 3;
    if req.from.is_some() {
        sql.push_str(&format!(" AND occurred_at::date >= ${next}"));
        next += 1;
    }
    if req.to.is_some() {
        sql.push_str(&format!(" AND occurred_at::date <= ${next}"));
    }

    // R9: bounded reads — support pages by date range; cap a single
    // unpaginated fetch so a huge period cannot OOM the response.
    sql.push_str(" ORDER BY occurred_at ASC, id ASC LIMIT 1000");

    // Binds are positional: $1 account, $2 tenant_key, then from, then to.
    let mut q = sqlx::query(&sql)
        .bind(req.account_id.to_string())
        .bind(tenant_key);
    if let Some(from) = req.from {
        q = q.bind(from);
    }
    if let Some(to) = req.to {
        q = q.bind(to);
    }

    let rows = q.fetch_all(&mut *tx).await?;

    let mut entries: Vec<TrailEntry> = rows
        .iter()
        .map(|row| {
            Ok(TrailEntry {
                occurred_at: row.try_get("occurred_at")?,
                actor: row.try_get("actor")?,
                action: row.try_get("action")?,
                entity_type: row.try_get("entity_type")?,
                entity_id: row.try_get("entity_id")?,
                detail: row.try_get("detail")?,
                reason: row.try_get("reason")?,
            })
        })
        .collect::<Result<_>>()?;

    // Chronological, then by insertion order — stable for auditors.
    entries.sort_by(|a, b| a.occurred_at.cmp(&b.occurred_at));
    Ok(entries)
}
