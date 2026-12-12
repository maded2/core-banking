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
//!  * Open items (US-802) commit after the openings — beneficiaries,
//!    then schedules, holds, shadows, in staging order. A carried hold
//!    is a held debit in the ledger's own reservation semantics (TR-22,
//!    FR-704): the carried balance stays booked and availability drops
//!    by exactly the hold; one hold per source account and currency,
//!    expiry = cutover + expiry_days. Release/capture of carried holds
//!    and expiry enforcement are documented boundaries beyond this story.
//!  * An in-flight source payment is imported as a shadow — never a
//!    payment of ours, never re-sent. Settlement records the outcome and
//!    reconciles in the audit (FR-1106, DR-17); balance effects against
//!    the source's control totals are US-804's reconciliation job.
//!  * History and documents (US-803) carry over as issued — exact dates,
//!    amounts, statuses and references, retained append-only and bound
//!    to the committed openings. The ledger's movements still carry the
//!    balances (FR-1110 model independence); the seam disclosure
//!    (FR-1108) is generated at commit, retained as a document, and
//!    states what the opening balances include and how pre-migration
//!    interest was calculated.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::accounts::{self, OpenAccountRequest};
use crate::service::payments::{self, AddBeneficiaryRequest};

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
// FR-1103: open items — holds, in-flight payments, schedules, beneficiaries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenItemKind {
    Beneficiary,
    Schedule,
    Hold,
    InflightPayment,
}

impl OpenItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Beneficiary => "beneficiary",
            Self::Schedule => "schedule",
            Self::Hold => "hold",
            Self::InflightPayment => "inflight_payment",
        }
    }
}

#[derive(Debug)]
pub struct StageOpenItemRequest {
    pub batch_id: Uuid,
    pub kind: OpenItemKind,
    pub source_account_id: String,
    /// The source's own data as issued — FR-1105 keeps the dates exact.
    pub payload: serde_json::Value,
}

fn payload_str(payload: &serde_json::Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Error::validation(format!(
                "the open item payload must carry '{field}' (FR-1112)"
            ))
        })
}

fn payload_currency(payload: &serde_json::Value, field: &str) -> Result<Currency> {
    let s = payload_str(payload, field)?;
    Currency::parse(&s).map_err(|_| {
        Error::validation(format!("unknown currency '{s}' in the open item (FR-1112)"))
    })
}

fn payload_decimal(payload: &serde_json::Value, field: &str, positive: bool) -> Result<Decimal> {
    let s = payload_str(payload, field)?;
    let value = Decimal::from_str_exact(&s)
        .map_err(|_| Error::validation(format!("'{field}' must be an amount (FR-1112")))?;
    if positive && value <= Decimal::ZERO {
        return Err(Error::validation(format!(
            "'{field}' must be positive (FR-1112)"
        )));
    }
    Ok(value)
}

fn payload_i64(payload: &serde_json::Value, field: &str) -> Result<i64> {
    payload.get(field).and_then(|v| v.as_i64()).ok_or_else(|| {
        Error::validation(format!("'{field}' must be a whole number (FR-1112)"))
    })
}

pub async fn stage_open_item(pool: &PgPool, req: StageOpenItemRequest) -> Result<()> {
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
            "the book is already {status}; open items are staged only while staged (FR-1103)"
        )));
    }
    if req.source_account_id.trim().is_empty() {
        return Err(Error::validation(
            "the open item must name its source account (FR-1103)",
        ));
    }
    // FR-1103/FR-1112: the item belongs to an account the book carries.
    let carried: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_openings WHERE batch_id = $1 AND source_account_id = $2",
    )
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .fetch_one(pool)
    .await?;
    if carried == 0 {
        return Err(Error::refused(format!(
            "the '{}' item names source account '{}' — the book does not carry \
             it (FR-1103)",
            req.kind.as_str(),
            req.source_account_id
        )));
    }

    match req.kind {
        OpenItemKind::Beneficiary => {
            let _sb = payload_str(&req.payload, "source_beneficiary_id")?;
            let _name = payload_str(&req.payload, "name")?;
            let ccy = payload_currency(&req.payload, "currency")?;
            if req.payload.get("scheme_details").is_none() {
                return Err(Error::validation(
                    "the beneficiary payload must carry scheme_details (FR-1103)",
                ));
            }
            // FR-1112: the carried product must offer the currency.
            let product: String = sqlx::query_scalar(
                "SELECT product_code FROM migration_openings \
                 WHERE batch_id = $1 AND source_account_id = $2 LIMIT 1",
            )
            .bind(req.batch_id)
            .bind(req.source_account_id.trim())
            .fetch_one(pool)
            .await?;
            let eligible: Vec<String> = sqlx::query_scalar(
                "SELECT eligible_currencies FROM products WHERE code = $1",
            )
            .bind(&product)
            .fetch_one(pool)
            .await?;
            if !eligible.iter().any(|c| c == ccy.code()) {
                return Err(Error::refused(format!(
                    "the carried product does not offer {ccy} — the field is \
                     unmapped (FR-1112)"
                )));
            }
        }
        OpenItemKind::Schedule => {
            let schedule_kind = payload_str(&req.payload, "schedule_kind")?;
            if !matches!(schedule_kind.as_str(), "payment" | "transfer") {
                return Err(Error::validation(
                    "a schedule is a 'payment' or a 'transfer' (FR-1103)",
                ));
            }
            let _ccy = payload_currency(&req.payload, "currency")?;
            let _amount = payload_decimal(&req.payload, "amount", true)?;
            let frequency = payload_str(&req.payload, "frequency")?;
            if !matches!(frequency.as_str(), "daily" | "weekly" | "monthly") {
                return Err(Error::validation(format!(
                    "frequency '{frequency}' is not daily, weekly or monthly (FR-1103)"
                )));
            }
            NaiveDate::parse_from_str(&payload_str(&req.payload, "next_run_date")?, "%Y-%m-%d")
                .map_err(|_| {
                    Error::validation(
                        "the schedule's run date must be a date (FR-1105)",
                    )
                })?;
            if schedule_kind == "payment" {
                let sb_ref = payload_str(&req.payload, "beneficiary_ref")?;
                let resolved: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM migration_open_items \
                     WHERE batch_id = $1 AND kind = 'beneficiary' \
                       AND source_account_id = $2 \
                       AND payload->>'source_beneficiary_id' = $3",
                )
                .bind(req.batch_id)
                .bind(req.source_account_id.trim())
                .bind(&sb_ref)
                .fetch_one(pool)
                .await?;
                if resolved == 0 {
                    return Err(Error::refused(format!(
                        "the schedule references beneficiary '{sb_ref}' — stage \
                         the beneficiary first (FR-1112)"
                    )));
                }
            } else {
                let to_ref = payload_str(&req.payload, "to_account_ref")?;
                let carried_to: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM migration_openings WHERE batch_id = $1 \
                     AND source_account_id = $2",
                )
                .bind(req.batch_id)
                .bind(&to_ref)
                .fetch_one(pool)
                .await?;
                if carried_to == 0 {
                    return Err(Error::refused(format!(
                        "the schedule transfers to source account '{to_ref}' — the \
                         book does not carry it (FR-1112)"
                    )));
                }
            }
        }
        OpenItemKind::Hold => {
            let ccy = payload_currency(&req.payload, "currency")?;
            let amount = payload_decimal(&req.payload, "amount", true)?;
            let _reason = payload_str(&req.payload, "reason")?;
            let expiry_days = payload_i64(&req.payload, "expiry_days")?;
            if expiry_days <= 0 {
                return Err(Error::validation(
                    "the hold's expiry must be a positive number of days (FR-304)",
                ));
            }
            // The carried balance for this currency.
            let row = sqlx::query(
                "SELECT opening_balance FROM migration_openings \
                 WHERE batch_id = $1 AND source_account_id = $2 AND currency = $3",
            )
            .bind(req.batch_id)
            .bind(req.source_account_id.trim())
            .bind(ccy.code())
            .fetch_optional(pool)
            .await?;
            let Some(row) = row else {
                return Err(Error::refused(format!(
                    "the hold names {ccy} — a currency the book does not carry \
                     for this account (FR-1103)"
                )));
            };
            let balance: Decimal = row.try_get("opening_balance")?;
            if amount > balance {
                return Err(Error::refused(format!(
                    "the hold of {amount} {ccy} exceeds the carried balance {balance} \
                     (FR-1103)"
                )));
            }
            // One hold per source account and currency.
            let existing: Vec<serde_json::Value> = sqlx::query_scalar(
                "SELECT payload FROM migration_open_items \
                 WHERE batch_id = $1 AND kind = 'hold' AND source_account_id = $2",
            )
            .bind(req.batch_id)
            .bind(req.source_account_id.trim())
            .fetch_all(pool)
            .await?;
            if existing
                .iter()
                .any(|p| p.get("currency").and_then(|v| v.as_str()) == Some(ccy.code()))
            {
                return Err(Error::refused(format!(
                    "the book already carries a hold on {ccy} for this account (FR-1103)"
                )));
            }
        }
        OpenItemKind::InflightPayment => {
            let _source_ref = payload_str(&req.payload, "source_payment_ref")?;
            let _ccy = payload_currency(&req.payload, "currency")?;
            let _amount = payload_decimal(&req.payload, "amount", true)?;
            let at = payload_str(&req.payload, "in_flight_at")?;
            if !matches!(at.as_str(), "scheme" | "correspondent") {
                return Err(Error::validation(
                    "an in-flight item is at a 'scheme' or a 'correspondent' (FR-1106)",
                ));
            }
        }
    }

    sqlx::query(
        "INSERT INTO migration_open_items (id, batch_id, kind, source_account_id, payload) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(req.kind.as_str())
    .bind(req.source_account_id.trim())
    .bind(&req.payload)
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
    pub open_items_committed: usize,
    pub history_committed: usize,
    pub documents_committed: usize,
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
        "SELECT tenant, source_name, cutover_date, mapping_version, status \
         FROM migration_batches WHERE id = $1",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("migration batch {batch_id}")))?;
    let tenant: String = batch.try_get("tenant")?;
    let source_name: String = batch.try_get("source_name")?;
    let cutover: NaiveDate = batch.try_get("cutover_date")?;
    let mapping_version: String = batch.try_get("mapping_version")?;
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
    let mut account_map: std::collections::HashMap<String, Uuid> =
        std::collections::HashMap::new();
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
        account_map.insert(source.clone(), account_id);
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

    // FR-1103: open items continue across the seam — beneficiaries, then
    // schedules, holds, shadows, in staging order.
    let items = sqlx::query(
        "SELECT kind, source_account_id, payload FROM migration_open_items \
         WHERE batch_id = $1 ORDER BY created_at, id",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;

    let mut beneficiary_map: std::collections::HashMap<String, Uuid> =
        std::collections::HashMap::new();
    let mut open_items_committed = 0usize;
    for irow in &items {
        let kind: String = irow.try_get("kind")?;
        let source: String = irow.try_get("source_account_id")?;
        let payload: serde_json::Value = irow.try_get("payload")?;
        let Some(account_id) = account_map.get(&source).copied() else {
            return Err(Error::refused(format!(
                "the '{kind}' item names source account '{source}' — the book did \
                 not carry it (FR-1103)"
            )));
        };
        match kind.as_str() {
            "beneficiary" => {
                let sb_id = payload_str(&payload, "source_beneficiary_id")?;
                let name = payload_str(&payload, "name")?;
                let ccy = payload_currency(&payload, "currency")?;
                let details = payload
                    .get("scheme_details")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                let view = payments::add_beneficiary(
                    pool,
                    AddBeneficiaryRequest {
                        account_id,
                        name,
                        currency: ccy.code().to_string(),
                        scheme_details: details,
                        actor: actor.to_string(),
                    },
                )
                .await?;
                beneficiary_map.insert(sb_id, view.id);
            }
            "schedule" => {
                let schedule_kind = payload_str(&payload, "schedule_kind")?;
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let frequency = payload_str(&payload, "frequency")?;
                let next_run =
                    NaiveDate::parse_from_str(&payload_str(&payload, "next_run_date")?, "%Y-%m-%d")
                        .map_err(|_| {
                            Error::validation(
                                "the schedule's run date must be a date (FR-1105)",
                            )
                        })?;
                let reference = payload
                    .get("reference")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let (beneficiary_id, to_account) = if schedule_kind == "payment" {
                    let sb_ref = payload_str(&payload, "beneficiary_ref")?;
                    let Some(bid) = beneficiary_map.get(&sb_ref).copied() else {
                        return Err(Error::refused(format!(
                            "the schedule references beneficiary '{sb_ref}' — not \
                             carried by the book (FR-1112)"
                        )));
                    };
                    (Some(bid), None)
                } else if schedule_kind == "transfer" {
                    let to_ref = payload_str(&payload, "to_account_ref")?;
                    let Some(tid) = account_map.get(&to_ref).copied() else {
                        return Err(Error::refused(format!(
                            "the schedule transfers to source account '{to_ref}' — \
                             the book did not carry it (FR-1112)"
                        )));
                    };
                    (None, Some(tid))
                } else {
                    return Err(Error::validation(format!(
                        "schedule kind '{schedule_kind}' is not payment or transfer (FR-1103)"
                    )));
                };
                sqlx::query(
                    "INSERT INTO payment_schedules (id, account_id, kind, beneficiary_id, \
                     to_account, currency, amount, frequency, reference, next_run_date, \
                     status, created_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'active', $11)",
                )
                .bind(Uuid::now_v7())
                .bind(account_id)
                .bind(&schedule_kind)
                .bind(beneficiary_id)
                .bind(to_account)
                .bind(ccy.code())
                .bind(amount)
                .bind(&frequency)
                .bind(&reference)
                .bind(next_run)
                .bind(actor)
                .execute(pool)
                .await?;
            }
            "hold" => {
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let reason = payload_str(&payload, "reason")?;
                let expiry_days = payload_i64(&payload, "expiry_days")?;
                if expiry_days <= 0 {
                    return Err(Error::validation(
                        "the hold's expiry must be a positive number of days (FR-304)",
                    ));
                }
                // FR-1105: the expiry is exact — cutover + expiry_days.
                let expiry = cutover + chrono::Duration::days(expiry_days);
                // FR-704: the hold is visible in the amount it reduces
                // availability — a held debit in the ledger's own
                // reservation semantics (TR-22): the carried balance stays
                // booked, availability drops by exactly the hold.
                let carried: Option<Decimal> = sqlx::query_scalar(
                    "SELECT amount FROM movements \
                     WHERE account_id = $1 AND currency = $2 \
                       AND channel = 'migration-opening'",
                )
                .bind(account_id)
                .bind(ccy.code())
                .fetch_optional(pool)
                .await?;
                let carried = carried.ok_or_else(|| {
                    Error::refused(format!(
                        "the hold names {ccy} — a currency the book did not carry \
                         for this account (FR-1103)"
                    ))
                })?;
                if amount > carried {
                    return Err(Error::refused(format!(
                        "the hold of {amount} {ccy} exceeds the carried balance \
                         {carried} (FR-1103)"
                    )));
                }
                let movement_id = Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO movements (id, account_id, currency, amount, direction, \
                     value_date, booking_date, status, channel, reason, reference, \
                     initiated_by) \
                     VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'held', 'migration-hold', \
                             $6, $7, $8)",
                )
                .bind(movement_id)
                .bind(account_id)
                .bind(ccy.code())
                .bind(amount)
                .bind(cutover)
                .bind(format!("migration hold carried from source: {reason}"))
                .bind(format!(
                    "migration book {batch_id} source {source} {ccy} hold"
                ))
                .bind(actor)
                .execute(pool)
                .await?;
                sqlx::query(
                    "INSERT INTO hold_details (id, movement_id, account_id, kind, reason, \
                     amount, currency, expires_at, authorising_party) \
                     VALUES ($1, $2, $3, 'migration_hold', $4, $5, $6, $7, $8)",
                )
                .bind(Uuid::now_v7())
                .bind(movement_id)
                .bind(account_id)
                .bind(&reason)
                .bind(amount)
                .bind(ccy.code())
                .bind(expiry.and_time(chrono::NaiveTime::MIN).and_utc())
                .bind(actor)
                .execute(pool)
                .await?;
            }
            "inflight_payment" => {
                let source_ref = payload_str(&payload, "source_payment_ref")?;
                let ccy = payload_currency(&payload, "currency")?;
                let amount = payload_decimal(&payload, "amount", true)?;
                let at = payload_str(&payload, "in_flight_at")?;
                if !matches!(at.as_str(), "scheme" | "correspondent") {
                    return Err(Error::validation(
                        "an in-flight item is at a 'scheme' or a 'correspondent' (FR-1106)",
                    ));
                }
                // FR-1106/DR-17: shadowed — never a payment of ours, never
                // re-sent; settled once, reconciled in the audit.
                sqlx::query(
                    "INSERT INTO migration_shadows (id, batch_id, account_id, \
                     source_payment_ref, currency, amount, in_flight_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(Uuid::now_v7())
                .bind(batch_id)
                .bind(account_id)
                .bind(&source_ref)
                .bind(ccy.code())
                .bind(amount)
                .bind(&at)
                .execute(pool)
                .await?;
            }
            other => {
                return Err(Error::refused(format!(
                    "unknown open item kind '{other}' (FR-1103)"
                )));
            }
        }
        open_items_committed += 1;
    }

    // FR-1104: history and documents carry over as issued — bound to the
    // committed openings, they become retrievable through the mapped
    // accounts. They are never re-posted as movements: the ledger's own
    // model carries the balances forward (FR-1110).
    let history_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_history WHERE batch_id = $1",
    )
    .bind(batch_id)
    .fetch_one(pool)
    .await?;
    let history_committed = history_rows as usize;
    let document_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_documents \
         WHERE batch_id = $1 AND doc_type <> 'seam_disclosure'",
    )
    .bind(batch_id)
    .fetch_one(pool)
    .await?;
    let documents_committed = document_rows as usize;

    // FR-1108: the seam is disclosed — generated at commit, retained as
    // a document, and retrievable through the same surface.
    let opening_rows = sqlx::query(
        "SELECT currency, opening_balance, opening_accrued, accrued_disclosure \
         FROM migration_openings WHERE batch_id = $1 \
         ORDER BY currency, source_account_id",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    let mut per_currency = Vec::new();
    for orow in opening_rows {
        let currency: String = orow.try_get("currency")?;
        let opening_balance: Decimal = orow.try_get("opening_balance")?;
        let opening_accrued: Decimal = orow.try_get("opening_accrued")?;
        let disclosure: Option<String> = orow.try_get("accrued_disclosure")?;
        let accrued_basis = match disclosure {
            Some(text) => format!("{opening_accrued} — {text}"),
            None if opening_accrued == Decimal::ZERO => {
                "zero — the source supplied no accrued interest (FR-1114, A-15)".to_string()
            }
            None => format!("{opening_accrued}"),
        };
        per_currency.push(serde_json::json!({
            "currency": currency,
            "opening_balance": opening_balance.to_string(),
            "opening_accrued": opening_accrued.to_string(),
            "accrued_basis": accrued_basis,
        }));
    }
    let (min_d, max_d, hist_count): (Option<NaiveDate>, Option<NaiveDate>, i64) =
        sqlx::query_as(
            "SELECT min(value_date), max(value_date), count(*) FROM migration_history \
             WHERE batch_id = $1",
        )
        .bind(batch_id)
        .fetch_one(pool)
        .await?;
    let history_depth = match (min_d, max_d) {
        (Some(from), Some(to)) => Some(serde_json::json!({
            "from": from.to_string(),
            "to": to.to_string(),
            "count": hist_count,
        })),
        _ => None,
    };
    let disclosure_content = serde_json::json!({
        "cutover_date": cutover.to_string(),
        "source_name": source_name,
        "mapping_version": mapping_version,
        "per_currency": per_currency,
        "history_depth": history_depth,
        "documents_carried": documents_committed,
        "what_openings_include": format!(
            "opening balances are the declared balances at cutover {cutover}; \
             pre-migration interest is the declared opening figure, never \
             recomputed under the new convention (FR-1102)"
        ),
    });
    sqlx::query(
        "INSERT INTO migration_documents (id, batch_id, source_account_id, doc_type, \
         title, issued_on, content) \
         VALUES ($1, $2, NULL, 'seam_disclosure', $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(format!("seam disclosure — {source_name} cutover {cutover}"))
    .bind(cutover)
    .bind(&disclosure_content)
    .execute(pool)
    .await?;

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
            "open_items_committed": open_items_committed,
            "history_committed": history_committed,
            "documents_committed": documents_committed,
        }),
    )
    .await?;
    Ok(CommitResult {
        batch_id,
        accounts_created,
        openings_committed,
        open_items_committed,
        history_committed,
        documents_committed,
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

// ---------------------------------------------------------------------------
// FR-1106 / DR-17: the shadow's settlement — reconciled once, audited
// ---------------------------------------------------------------------------

pub async fn record_shadow_settlement(
    pool: &PgPool,
    shadow_id: Uuid,
    outcome: &str,
    detail: Option<&str>,
    actor: &str,
) -> Result<()> {
    if !matches!(outcome, "completed" | "failed") {
        return Err(Error::validation(
            "a settlement outcome is 'completed' or 'failed' (FR-1106)",
        ));
    }
    let row = sqlx::query(
        "SELECT state, source_payment_ref, currency, amount \
         FROM migration_shadows WHERE id = $1",
    )
    .bind(shadow_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("shadow {shadow_id}")))?;
    let state: String = row.try_get("state")?;
    let source_ref: String = row.try_get("source_payment_ref")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;
    if state != "shadowed" {
        return Err(Error::refused(format!(
            "the shadow is already {state} — reconciliation happens once (FR-1106)"
        )));
    }
    sqlx::query(
        "UPDATE migration_shadows SET state = $2, settled_at = now(), settlement_detail = $3 \
         WHERE id = $1 AND state = 'shadowed'",
    )
    .bind(shadow_id)
    .bind(if outcome == "completed" {
        "settled_completed"
    } else {
        "settled_failed"
    })
    .bind(detail)
    .execute(pool)
    .await?;
    audit(
        pool,
        actor,
        "migration_shadow_settled",
        "migration_shadow",
        &shadow_id.to_string(),
        serde_json::json!({
            "outcome": outcome,
            "detail": detail,
            "source_payment_ref": source_ref,
            "currency": currency,
            "amount": amount.to_string(),
        }),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1104: history and documents — carried as issued, retained
// append-only, bound to the committed openings
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct StageHistoryRequest {
    pub batch_id: Uuid,
    pub source_account_id: String,
    pub currency: String,
    pub direction: String,
    pub amount: Decimal,
    pub value_date: NaiveDate,
    pub booking_date: Option<NaiveDate>,
    pub status: Option<String>,
    pub channel: Option<String>,
    pub counterparty: Option<String>,
    pub reference: Option<String>,
    pub reason: Option<String>,
}

pub async fn stage_history(pool: &PgPool, req: StageHistoryRequest) -> Result<()> {
    let batch_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(batch_status) = batch_status else {
        return Err(Error::NotFound(format!("migration batch {}", req.batch_id)));
    };
    if batch_status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {batch_status}; history is staged only while \
             staged (FR-1104)"
        )));
    }
    if req.source_account_id.trim().is_empty() {
        return Err(Error::validation(
            "history names its source account (FR-1104)",
        ));
    }
    // FR-1103/FR-1112: the record belongs to an account the book carries.
    let carried: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_openings WHERE batch_id = $1 AND source_account_id = $2",
    )
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .fetch_one(pool)
    .await?;
    if carried == 0 {
        return Err(Error::refused(format!(
            "the history names source account '{}' — the book does not carry \
             it (FR-1103)",
            req.source_account_id
        )));
    }
    let ccy = Currency::parse(&req.currency).map_err(|_| {
        Error::validation(format!(
            "unknown currency '{}' in history (FR-1112)",
            req.currency
        ))
    })?;
    if req.amount <= Decimal::ZERO {
        return Err(Error::validation(
            "history amounts are positive — the direction carries the sign (FR-1104)",
        ));
    }
    if !matches!(req.direction.as_str(), "credit" | "debit") {
        return Err(Error::validation(
            "a history direction is a 'credit' or a 'debit' (FR-1104)",
        ));
    }
    if let Some(s) = req.status.as_deref()
        && !matches!(
            s,
            "received" | "cleared" | "held" | "failed" | "reversed" | "cancelled"
        )
    {
        return Err(Error::validation(format!(
            "unknown history status '{s}' (FR-1112)"
        )));
    }
    sqlx::query(
        "INSERT INTO migration_history (id, batch_id, source_account_id, currency, \
         direction, amount, value_date, booking_date, status, channel, counterparty, \
         reference, reason) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, coalesce($9, 'cleared'), $10, $11, $12, $13)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(req.source_account_id.trim())
    .bind(ccy.code())
    .bind(req.direction.trim())
    .bind(req.amount)
    .bind(req.value_date)
    .bind(req.booking_date)
    .bind(req.status.as_deref().map(str::trim))
    .bind(req.channel.as_deref())
    .bind(req.counterparty.as_deref())
    .bind(req.reference.as_deref())
    .bind(req.reason.as_deref())
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug)]
pub struct StageDocumentRequest {
    pub batch_id: Uuid,
    pub source_account_id: Option<String>,
    pub doc_type: String,
    pub title: String,
    pub issued_on: Option<NaiveDate>,
    pub content: serde_json::Value,
}

pub async fn stage_document(pool: &PgPool, req: StageDocumentRequest) -> Result<()> {
    let batch_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some(batch_status) = batch_status else {
        return Err(Error::NotFound(format!("migration batch {}", req.batch_id)));
    };
    if batch_status != "staged" {
        return Err(Error::refused(format!(
            "the book is already {batch_status}; documents are staged only while \
             staged (FR-1104)"
        )));
    }
    if req.doc_type.trim().is_empty() {
        return Err(Error::validation(
            "a document names its type (FR-1104)",
        ));
    }
    if req.title.trim().is_empty() {
        return Err(Error::validation(
            "a document names itself (FR-1104)",
        ));
    }
    let source = req
        .source_account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(s) = source {
        // FR-1103/FR-1112: the document belongs to an account the book carries.
        let carried: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM migration_openings WHERE batch_id = $1 AND source_account_id = $2",
        )
        .bind(req.batch_id)
        .bind(s)
        .fetch_one(pool)
        .await?;
        if carried == 0 {
            return Err(Error::refused(format!(
                "the document names source account '{s}' — the book does not \
                 carry it (FR-1103)"
            )));
        }
    }
    sqlx::query(
        "INSERT INTO migration_documents (id, batch_id, source_account_id, doc_type, \
         title, issued_on, content) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(source)
    .bind(req.doc_type.trim())
    .bind(req.title.trim())
    .bind(req.issued_on)
    .bind(&req.content)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The retrieval surfaces — FR-1104 (a stated depth), FR-907 (retrievable)
// ---------------------------------------------------------------------------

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
         ORDER BY h.value_date, h.id",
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
         ORDER BY d.issued_on NULLS LAST, d.title",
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
