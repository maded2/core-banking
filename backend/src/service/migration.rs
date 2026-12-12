//! Migration and cut-over: receiving a book (US-801, Epic 8).
//!
//! FR-1101: receiving a book of business is a repeatable operation, per
//! tenant, at any time — a batch is received (staged) and committed once.
//!
//! FR-1102: each currency balance is carried separately (one row per
//! source account and currency); the accrued-to-date is carried as an
//! opening figure — declared with its disclosure (FR-1108), or zero where
//! the source lacks accrual data (FR-1114, A-15) — and is never
//! recomputed under the new convention.
//!
//! FR-1110/DR-08: the ledger's own model carries the book — opening
//! movements on the exact cutover date (FR-1105), the source's labels in
//! the reference; the model never bends to the source.
//!
//! FR-1112's rule starts here: an unmapped field — unknown product,
//! currency the mapped product does not offer, split mapping, duplicate
//! currency — fails the stage. No default currency, no implicit zero.
//!
//! FR-1109 (DoD): every batch carries its tenant and every query is
//! tenant-scoped here; platform-level isolation guarantees land with
//! US-901.
//!
//! Defined mechanics (documented):
//!  * Committing is the moment accounts and opening movements come into
//!    being; the declared opening figure is carried by the batch, and the
//!    interest engine reports it from the seam (accrued_interest
//!    includes committed openings). Whether the first post-migration
//!    capitalisation pays the opening figure is a product decision beyond
//!    this story — the figure is declared, disclosed, never recomputed.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::accounts::{self, OpenAccountRequest};

async fn audit(
    pool: &PgPool,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1101: receiving a book — the repeatable, per-tenant operation
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ReceiveBookRequest {
    pub tenant: String,
    pub source_name: String,
    pub cutover_date: NaiveDate,
    /// FR-1113: mapping definitions are versioned, retained, attributable.
    pub mapping_version: String,
    pub actor: String,
}

pub async fn receive_book(pool: &PgPool, req: ReceiveBookRequest) -> Result<Uuid> {
    if req.tenant.trim().is_empty() {
        return Err(Error::validation(
            "a book is received for a tenant (FR-1101)",
        ));
    }
    if req.source_name.trim().is_empty() {
        return Err(Error::validation(
            "a book names its source system (FR-1110)",
        ));
    }
    if req.mapping_version.trim().is_empty() {
        return Err(Error::validation(
            "the mapping definition is versioned and attributable (FR-1113)",
        ));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO migration_batches (id, tenant, source_name, cutover_date, \
         mapping_version, actor) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(req.tenant.trim())
    .bind(req.source_name.trim())
    .bind(req.cutover_date)
    .bind(req.mapping_version.trim())
    .bind(&req.actor)
    .execute(pool)
    .await?;
    audit(
        pool,
        &req.actor,
        "migration_book_received",
        "migration_batch",
        &id.to_string(),
        serde_json::json!({
            "tenant": req.tenant.trim(),
            "source_name": req.source_name.trim(),
            "cutover_date": req.cutover_date.to_string(),
            "mapping_version": req.mapping_version.trim(),
        }),
    )
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// FR-1102 / FR-1114 / FR-1112: staging the openings
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct StageOpeningRequest {
    pub batch_id: Uuid,
    pub source_account_id: String,
    pub product_code: String,
    pub legal_owner: Uuid,
    pub currency: String,
    pub opening_balance: Decimal,
    /// Declared accrued-to-date; None means zero (FR-1114, A-15).
    pub opening_accrued: Option<Decimal>,
    /// FR-1108: how pre-migration interest was calculated — required
    /// whenever a figure is declared.
    pub accrued_disclosure: Option<String>,
}

pub async fn stage_account_opening(pool: &PgPool, req: StageOpeningRequest) -> Result<()> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(status) = status else {
        return Err(Error::NotFound(format!(
            "migration batch {}",
            req.batch_id
        )));
    };
    if status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {status}; openings are staged only while staged (FR-1101)"
        )));
    }
    if req.source_account_id.trim().is_empty() {
        return Err(Error::validation(
            "the source account must be identified (FR-1110)",
        ));
    }

    // FR-1112: an unmapped field fails the migration — no default currency.
    let prod = sqlx::query("SELECT eligible_currencies FROM products WHERE code = $1")
        .bind(&req.product_code)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| {
            Error::refused(format!(
                "the mapped product '{}' does not exist — an unmapped field fails \
                 the migration rather than being defaulted (FR-1112)",
                req.product_code
            ))
        })?;
    let eligible: Vec<String> = prod.try_get("eligible_currencies")?;
    let ccy = Currency::parse(&req.currency).map_err(|_| {
        Error::refused(format!(
            "unknown currency '{}' — an unmapped field fails the migration (FR-1112)",
            req.currency
        ))
    })?;
    if !eligible.iter().any(|c| c == ccy.code()) {
        return Err(Error::refused(format!(
            "the mapped product does not offer {ccy}; the field is unmapped — the \
             migration fails rather than defaulting (FR-1112)"
        )));
    }

    // One source account maps to exactly one product and owner — a split
    // mapping fails.
    let existing = sqlx::query(
        "SELECT product_code, legal_owner FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 LIMIT 1",
    )
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .fetch_optional(pool)
    .await?;
    if let Some(row) = existing {
        let product: String = row.try_get("product_code")?;
        let owner: Uuid = row.try_get("legal_owner")?;
        if product != req.product_code || owner != req.legal_owner {
            return Err(Error::refused(
                "the source account is already mapped to a different product or \
                 owner — a split mapping fails the migration (FR-1112)",
            ));
        }
    }

    // FR-1102: each currency separately — the same currency twice fails.
    let dup: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND currency = $3",
    )
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .bind(ccy.code())
    .fetch_one(pool)
    .await?;
    if dup > 0 {
        return Err(Error::refused(format!(
            "the source account already carries {ccy} in this book (FR-1102)"
        )));
    }

    // FR-1108 / FR-1114: a declared figure requires its disclosure; no
    // declaration means zero.
    let disclosure = req
        .accrued_disclosure
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let opening_accrued = match req.opening_accrued {
        Some(figure) => {
            if disclosure.is_none() {
                return Err(Error::refused(
                    "a declared opening figure requires its disclosure — how \
                     pre-migration interest was calculated (FR-1108, FR-1114)",
                ));
            }
            figure
        }
        None => Decimal::ZERO,
    };

    sqlx::query(
        "INSERT INTO migration_openings (id, batch_id, source_account_id, product_code, \
         legal_owner, currency, opening_balance, opening_accrued, accrued_disclosure) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .bind(&req.product_code)
    .bind(req.legal_owner)
    .bind(ccy.code())
    .bind(req.opening_balance)
    .bind(opening_accrued)
    .bind(disclosure)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1101: committing — the moment accounts and openings come into being
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CommitResult {
    pub batch_id: Uuid,
    pub accounts_created: usize,
    pub openings_committed: usize,
}

struct OpeningRow {
    id: Uuid,
    product_code: String,
    legal_owner: Uuid,
    currency: String,
    balance: Decimal,
}

pub async fn commit_batch(pool: &PgPool, batch_id: Uuid, actor: &str) -> Result<CommitResult> {
    let batch = sqlx::query(
        "SELECT tenant, source_name, cutover_date, status \
         FROM migration_batches WHERE id = $1",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("migration batch {batch_id}")))?;
    let tenant: String = batch.try_get("tenant")?;
    let source_name: String = batch.try_get("source_name")?;
    let cutover: NaiveDate = batch.try_get("cutover_date")?;
    let status: String = batch.try_get("status")?;
    if status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {status} — committing is once (FR-1101)"
        )));
    }

    let opening_rows = sqlx::query(
        "SELECT id, source_account_id, product_code, legal_owner, currency, opening_balance \
         FROM migration_openings WHERE batch_id = $1 \
         ORDER BY source_account_id, currency",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    if opening_rows.is_empty() {
        return Err(Error::refused(
            "a book with no openings does not commit (FR-1101)",
        ));
    }

    // Group by source account: one source account is one account of ours.
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<OpeningRow>> =
        std::collections::HashMap::new();
    for orow in opening_rows {
        let source: String = orow.try_get("source_account_id")?;
        if !groups.contains_key(&source) {
            order.push(source.clone());
        }
        groups.entry(source).or_default().push(OpeningRow {
            id: orow.try_get("id")?,
            product_code: orow.try_get("product_code")?,
            legal_owner: orow.try_get("legal_owner")?,
            currency: orow.try_get("currency")?,
            balance: orow.try_get("opening_balance")?,
        });
    }

    let mut accounts_created = 0usize;
    let mut openings_committed = 0usize;
    for source in &order {
        let rows = &groups[source];
        // FR-1110 / DR-08: the ledger's own model — opened as any account.
        let opened = accounts::open_account(
            pool,
            OpenAccountRequest {
                product_code: rows[0].product_code.clone(),
                legal_owner: rows[0].legal_owner,
                beneficial_owners: vec![],
                initial_funding: None,
                opened_on: cutover,
                actor: actor.to_string(),
            },
        )
        .await?;
        let account_id = opened.account.id;
        accounts_created += 1;

        for row in rows {
            // FR-1102 / FR-1105: the balance carried separately, on the
            // exact imported date, in the ledger's own movements.
            let movement_id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO movements (id, account_id, currency, amount, direction, \
                 value_date, booking_date, status, channel, reason, reference, initiated_by) \
                 VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'migration-opening', \
                         $6, $7, $8)",
            )
            .bind(movement_id)
            .bind(account_id)
            .bind(&row.currency)
            .bind(row.balance)
            .bind(cutover)
            .bind(format!(
                "opening balance carried from {source_name} (cutover {cutover})"
            ))
            .bind(format!(
                "migration book {batch_id} source {source} {}",
                row.currency
            ))
            .bind(actor)
            .execute(pool)
            .await?;
            sqlx::query("UPDATE migration_openings SET account_id = $2 WHERE id = $1")
                .bind(row.id)
                .bind(account_id)
                .execute(pool)
                .await?;
            openings_committed += 1;
        }
    }

    sqlx::query(
        "UPDATE migration_batches SET status = 'committed', committed_at = now() \
         WHERE id = $1 AND status = 'staged'",
    )
    .bind(batch_id)
    .execute(pool)
    .await?;
    audit(
        pool,
        actor,
        "migration_book_committed",
        "migration_batch",
        &batch_id.to_string(),
        serde_json::json!({
            "tenant": tenant,
            "source_name": source_name,
            "cutover_date": cutover.to_string(),
            "accounts_created": accounts_created,
            "openings_committed": openings_committed,
        }),
    )
    .await?;
    Ok(CommitResult {
        batch_id,
        accounts_created,
        openings_committed,
    })
}

// ---------------------------------------------------------------------------
// FR-1101 / FR-1109: the tenant-scoped batch view
// ---------------------------------------------------------------------------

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
         FROM migration_batches WHERE tenant = $1 ORDER BY created_at, id",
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
