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

pub async fn trail(pool: &PgPool, req: TrailRequest) -> Result<Vec<TrailEntry>> {
    // Period bounds apply to the recording date (when the change happened),
    // not the value date (which business day it affects).
    let base = "SELECT occurred_at, actor, action, entity_type, entity_id, detail, reason \
                FROM audit_log \
                WHERE ((entity_type = 'account' AND entity_id = $1) \
                   OR (account_id = $1::uuid) \
                   OR (entity_type = 'movement' AND entity_id IN \
                       (SELECT id::text FROM movements WHERE account_id = $1::uuid)) \
                   OR (entity_type = 'payment' AND entity_id IN \
                       (SELECT id::text FROM payments WHERE account_id = $1::uuid)) \
                   OR (entity_type = 'dispute' AND entity_id IN \
                       (SELECT id::text FROM disputes WHERE account_id = $1::uuid)) \
                   OR (detail->>'account_id' = $1))";
    let mut sql = base.to_string();
    let mut next = 2;
    if req.from.is_some() {
        sql.push_str(&format!(" AND occurred_at::date >= ${next}"));
        next += 1;
    }
    if req.to.is_some() {
        sql.push_str(&format!(" AND occurred_at::date <= ${next}"));
    }

    sql.push_str(" ORDER BY occurred_at ASC, id ASC");

    // Binds are positional: $1 account, then from, then to.
    let mut q = sqlx::query(&sql).bind(req.account_id.to_string());
    if let Some(from) = req.from {
        q = q.bind(from);
    }
    if let Some(to) = req.to {
        q = q.bind(to);
    }

    let rows = q.fetch_all(pool).await?;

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
