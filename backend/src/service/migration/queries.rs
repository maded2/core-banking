use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;

#[derive(Debug)]
pub struct BatchView {
    pub id: Uuid,
    pub tenant: String,
    pub source_name: String,
    pub cutover_date: NaiveDate,
    pub mapping_version: String,
    pub status: String,
    pub actor: String,
    pub created_at: DateTime<Utc>,
    pub committed_at: Option<DateTime<Utc>>,
}

pub async fn list_batches(pool: &PgPool, tenant: &str) -> Result<Vec<BatchView>> {
    let rows = sqlx::query(
        "SELECT id, tenant, source_name, cutover_date, mapping_version, status, \
         actor, created_at, committed_at \
         FROM migration_batches WHERE tenant = $1 ORDER BY created_at, id LIMIT 500",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(BatchView {
                id: row.try_get("id")?,
                tenant: row.try_get("tenant")?,
                source_name: row.try_get("source_name")?,
                cutover_date: row.try_get("cutover_date")?,
                mapping_version: row.try_get("mapping_version")?,
                status: row.try_get("status")?,
                actor: row.try_get("actor")?,
                created_at: row.try_get("created_at")?,
                committed_at: row.try_get("committed_at")?,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// FR-1106 / DR-17: the shadow's settlement — reconciled once, audited

#[derive(Debug)]
pub struct HistoryRecord {
    pub currency: Currency,
    pub direction: String,
    pub amount: Decimal,
    pub value_date: NaiveDate,
    pub booking_date: Option<NaiveDate>,
    pub status: String,
    pub channel: Option<String>,
    pub counterparty: Option<String>,
    pub reference: Option<String>,
    pub reason: Option<String>,
}

/// The carried history of a committed account, exactly as issued, in
/// date order — the stated depth is whatever the book carried (the seam
/// disclosure reports the range and count).
pub async fn migration_history_for(pool: &PgPool, account_id: Uuid) -> Result<Vec<HistoryRecord>> {
    let rows = sqlx::query(
        "SELECT h.currency, h.direction, h.amount, h.value_date, h.booking_date, \
         h.status, h.channel, h.counterparty, h.reference, h.reason \
         FROM migration_history h \
         WHERE EXISTS (SELECT 1 FROM migration_openings o \
                       WHERE o.batch_id = h.batch_id \
                         AND o.source_account_id = h.source_account_id \
                         AND o.account_id = $1) \
         ORDER BY h.value_date, h.id LIMIT 1000",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(HistoryRecord {
                currency: row.try_get::<String, _>("currency")?.parse()?,
                direction: row.try_get("direction")?,
                amount: row.try_get("amount")?,
                value_date: row.try_get("value_date")?,
                booking_date: row.try_get("booking_date")?,
                status: row.try_get("status")?,
                channel: row.try_get("channel")?,
                counterparty: row.try_get("counterparty")?,
                reference: row.try_get("reference")?,
                reason: row.try_get("reason")?,
            })
        })
        .collect()
}

#[derive(Debug)]
pub struct DocumentRecord {
    pub doc_type: String,
    pub title: String,
    pub issued_on: Option<NaiveDate>,
    pub content: serde_json::Value,
}

/// The documents an account carries, as issued (FR-907: retained and
/// retrievable — never edited, never purged here).
pub async fn documents_for(pool: &PgPool, account_id: Uuid) -> Result<Vec<DocumentRecord>> {
    let rows = sqlx::query(
        "SELECT d.doc_type, d.title, d.issued_on, d.content \
         FROM migration_documents d \
         WHERE d.source_account_id IS NOT NULL AND d.doc_type <> 'seam_disclosure' \
           AND EXISTS (SELECT 1 FROM migration_openings o \
                       WHERE o.batch_id = d.batch_id \
                         AND o.source_account_id = d.source_account_id \
                         AND o.account_id = $1) \
         ORDER BY d.issued_on NULLS LAST, d.title LIMIT 500",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(DocumentRecord {
                doc_type: row.try_get("doc_type")?,
                title: row.try_get("title")?,
                issued_on: row.try_get("issued_on")?,
                content: row.try_get("content")?,
            })
        })
        .collect()
}

/// FR-1108: the retained seam disclosure — what the opening balances
/// include, how pre-migration interest was calculated, and the depth of
/// the carried history.
pub async fn seam_disclosure(pool: &PgPool, batch_id: Uuid) -> Result<serde_json::Value> {
    sqlx::query_scalar(
        "SELECT content FROM migration_documents \
         WHERE batch_id = $1 AND doc_type = 'seam_disclosure'",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("seam disclosure for batch {batch_id}")))
}

// ---------------------------------------------------------------------------
// FR-1111/FR-1107/A-14: the parity proof — control totals, tolerances,
// explanations, dry runs
// ---------------------------------------------------------------------------
