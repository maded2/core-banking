use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;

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
    super::audit(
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
    let batch_row: Option<(String, String)> =
        sqlx::query_as("SELECT status, tenant FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some((status, tenant)) = batch_row else {
        return Err(Error::NotFound(format!("migration batch {}", req.batch_id)));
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

    // FR-1112 / FR-1109: the product is the batch tenant's — an unmapped
    // field fails the migration, and another tenant's product never leaks in.
    let prod = sqlx::query(
        "SELECT eligible_currencies, pays_interest FROM products \
         WHERE code = $1 AND tenant_key = $2",
    )
    .bind(&req.product_code)
    .bind(&tenant)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "the mapped product '{}' is not offered to tenant '{}' — an unmapped \
             field fails the migration rather than being defaulted (FR-1112)",
            req.product_code, tenant
        ))
    })?;
    let eligible: Vec<String> = prod.try_get("eligible_currencies")?;
    let pays_interest: bool = prod.try_get("pays_interest")?;
    let ccy = Currency::parse(&req.currency).map_err(|_| {
        Error::refused(format!(
            "unknown currency '{}' — an unmapped field fails the migration (FR-1112)",
            req.currency
        ))
    })?;
    // FR-206 / BR-01: balances fit the currency's minor unit.
    super::check_minor_units(req.opening_balance, ccy)?;
    if let Some(acc) = req.opening_accrued
        && acc != Decimal::ZERO
        && !pays_interest
    {
        return Err(Error::refused(
            "the mapped product pays no interest — it cannot carry an opening \
             accrued figure (FR-102)",
        ));
    }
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

pub(crate) fn payload_str(payload: &serde_json::Value, field: &str) -> Result<String> {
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

pub(crate) fn payload_currency(payload: &serde_json::Value, field: &str) -> Result<Currency> {
    let s = payload_str(payload, field)?;
    Currency::parse(&s).map_err(|_| {
        Error::validation(format!("unknown currency '{s}' in the open item (FR-1112)"))
    })
}

pub(crate) fn payload_decimal(
    payload: &serde_json::Value,
    field: &str,
    positive: bool,
) -> Result<Decimal> {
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

pub(crate) fn payload_i64(payload: &serde_json::Value, field: &str) -> Result<i64> {
    payload
        .get(field)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| Error::validation(format!("'{field}' must be a whole number (FR-1112)")))
}

pub async fn stage_open_item(pool: &PgPool, req: StageOpenItemRequest) -> Result<()> {
    let batch_row: Option<(String, String)> =
        sqlx::query_as("SELECT status, tenant FROM migration_batches WHERE id = $1")
            .bind(req.batch_id)
            .fetch_optional(pool)
            .await?;
    let Some((status, tenant)) = batch_row else {
        return Err(Error::NotFound(format!("migration batch {}", req.batch_id)));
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
            let eligible: Option<Vec<String>> = sqlx::query_scalar(
                "SELECT eligible_currencies FROM products WHERE code = $1 AND tenant_key = $2",
            )
            .bind(&product)
            .bind(&tenant)
            .fetch_optional(pool)
            .await?;
            let Some(eligible) = eligible else {
                return Err(Error::refused(format!(
                    "the carried product '{}' is not offered to tenant '{}' — the \
                     field is unmapped (FR-1112)",
                    product, tenant
                )));
            };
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
                    Error::validation("the schedule's run date must be a date (FR-1105)")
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

    // R12: the unique index is the authority for duplicate holds — a racer
    // that passed the pre-check above still loses on conflict and is refused
    // as a plain-language refusal, never a raw Db/23505 error.
    let res = sqlx::query(
        "INSERT INTO migration_open_items (id, batch_id, kind, source_account_id, payload) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(req.batch_id)
    .bind(req.kind.as_str())
    .bind(req.source_account_id.trim())
    .bind(&req.payload)
    .execute(pool)
    .await;
    if let Err(e) = res {
        if let sqlx::Error::Database(db) = &e
            && db.code().as_deref() == Some("23505")
        {
            return Err(Error::refused(
                "the book already carries this open item — a duplicate staging \
                 attempt lost the race and was refused (FR-1103)",
            ));
        }
        return Err(e.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1101: committing — the moment accounts and openings come into being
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
        return Err(Error::validation("a document names its type (FR-1104)"));
    }
    if req.title.trim().is_empty() {
        return Err(Error::validation("a document names itself (FR-1104)"));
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
