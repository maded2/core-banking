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
        }),
    )
    .await?;
    Ok(CommitResult {
        batch_id,
        accounts_created,
        openings_committed,
        open_items_committed,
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
