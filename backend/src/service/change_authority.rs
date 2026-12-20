//! Change authority over configuration (US-902, Epic 9).
//!
//! Q-31 (negotiable) — who may change rates, fees and limits, per
//! tenant, with what approval: the tenant chooses among automatic
//! passthrough, single approver, maker-checker, or committee quorum.
//! Until a tenant chooses, changes pass through automatically — audited,
//! never silent.
//!
//! NFR-15: changes are effective-dated and reversible without corrupting
//! history — a correction is a new row, never an edit, so no change is
//! retroactive to calculated interest, fees or issued statements
//! (FR-1002). FR-901: every step is recorded who/what/when/why.
//!
//! Change classes are the story's scope — "rates, limits and
//! disclosures": interest_terms, customer_limit, disclosure. Each
//! applies as its effective-dated configuration row through the existing
//! configuration surfaces, so every validation they carry applies here.
//!
//! Definition of done (Q-29 — negotiable): the jurisdictional scope is
//! configurable per tenant and tenant-isolated; its composition
//! semantics and the tax/dormancy overlay land with Q-29's answer
//! (R-09 — jurisdictions unconfirmed, multiplied by tenants).

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::limits;

// ---------------------------------------------------------------------------
// Payload helpers — a malformed field fails the submission (FR-1112's
// rule, carried here)
// ---------------------------------------------------------------------------

fn payload_str(payload: &serde_json::Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Error::validation(format!("the change payload must carry '{field}' (FR-1112)"))
        })
}

fn payload_opt_str(payload: &serde_json::Value, field: &str) -> Result<Option<String>> {
    Ok(payload
        .get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

fn payload_decimal(payload: &serde_json::Value, field: &str, positive: bool) -> Result<Decimal> {
    let s = payload_str(payload, field)?;
    let value = Decimal::from_str_exact(&s)
        .map_err(|_| Error::validation(format!("'{field}' must be an amount (FR-1112)")))?;
    if (positive && value <= Decimal::ZERO) || (!positive && value < Decimal::ZERO) {
        return Err(Error::validation(format!(
            "'{field}' must be {} (FR-1112)",
            if positive { "positive" } else { "not negative" }
        )));
    }
    Ok(value)
}

fn payload_date(payload: &serde_json::Value, field: &str) -> Result<NaiveDate> {
    let s = payload_str(payload, field)?;
    NaiveDate::parse_from_str(&s, "%Y-%m-%d")
        .map_err(|_| Error::validation(format!("'{field}' must be a date (FR-1112)")))
}

fn payload_opt_date(payload: &serde_json::Value, field: &str) -> Result<Option<NaiveDate>> {
    match payload_opt_str(payload, field) {
        Ok(Some(s)) => Ok(Some(NaiveDate::parse_from_str(&s, "%Y-%m-%d").map_err(
            |_| Error::validation(format!("'{field}' must be a date (FR-1112)")),
        )?)),
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    }
}

fn payload_uuid(payload: &serde_json::Value, field: &str) -> Result<Uuid> {
    let s = payload_str(payload, field)?;
    Uuid::parse_str(&s)
        .map_err(|_| Error::validation(format!("'{field}' must be an identifier (FR-1112)")))
}

fn payload_i32(payload: &serde_json::Value, field: &str, positive: bool) -> Result<i32> {
    let v = payload
        .get(field)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| Error::validation(format!("'{field}' must be a whole number (FR-1112)")))?;
    let i = i32::try_from(v)
        .map_err(|_| Error::validation(format!("'{field}' is out of range (FR-1112)")))?;
    if positive && i <= 0 {
        return Err(Error::validation(format!(
            "'{field}' must be positive (FR-1112)"
        )));
    }
    Ok(i)
}

// ---------------------------------------------------------------------------
// The tenant's chosen authority
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SetAuthorityRequest {
    pub tenant_key: String,
    /// 'automatic' | 'single' | 'maker_checker' | 'committee' (Q-31).
    pub mode: String,
    /// rules: {"approvers": [...], "quorum": n} as the mode requires.
    pub rules: serde_json::Value,
    pub actor: String,
}

pub async fn set_change_authority(pool: &PgPool, req: &SetAuthorityRequest) -> Result<()> {
    crate::service::tenancy::require_active_tenant(pool, &req.tenant_key).await?;
    if !matches!(
        req.mode.as_str(),
        "automatic" | "single" | "maker_checker" | "committee"
    ) {
        return Err(Error::validation(
            "change authority is 'automatic', 'single', 'maker_checker' or \
             'committee' (Q-31)",
        ));
    }
    if req.mode == "committee" {
        let quorum = req.rules.get("quorum").and_then(|v| v.as_i64());
        match quorum {
            Some(q) if q >= 1 => {}
            _ => {
                return Err(Error::validation(
                    "a committee needs a quorum of at least one (Q-31)",
                ));
            }
        }
    }
    if let Some(approvers) = req.rules.get("approvers") {
        let arr = approvers
            .as_array()
            .ok_or_else(|| Error::validation("rules.approvers must be a list of names (Q-31)"))?;
        for a in arr {
            a.as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| Error::validation("approvers must be named (Q-31)"))?;
        }
    }
    let tenant_exists: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenants WHERE tenant_key = $1")
            .bind(&req.tenant_key)
            .fetch_optional(pool)
            .await?;
    if tenant_exists.is_none() {
        return Err(Error::refused(format!(
            "tenant '{}' is not registered (FR-1008)",
            req.tenant_key
        )));
    }
    // WS 2.3: the configuration change and its record commit together.
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO tenant_change_authority (tenant_key, mode, rules, actor, updated_at) \
         VALUES ($1, $2, $3, $4, now()) \
         ON CONFLICT (tenant_key) DO UPDATE \
         SET mode = $2, rules = $3, actor = $4, updated_at = now()",
    )
    .bind(&req.tenant_key)
    .bind(&req.mode)
    .bind(&req.rules)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("change_authority_set")
    .bind("tenant")
    .bind(&req.tenant_key)
    .bind(serde_json::json!({ "mode": req.mode, "rules": req.rules }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn load_authority(pool: &PgPool, tenant_key: &str) -> Result<(String, serde_json::Value)> {
    let row = sqlx::query("SELECT mode, rules FROM tenant_change_authority WHERE tenant_key = $1")
        .bind(tenant_key)
        .fetch_optional(pool)
        .await?;
    Ok(match row {
        Some(r) => (r.try_get("mode")?, r.try_get("rules")?),
        // Until a tenant chooses, changes pass through automatically —
        // audited, never silent (documented default).
        None => ("automatic".to_string(), serde_json::json!({})),
    })
}

// ---------------------------------------------------------------------------
// Submitting a change
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SubmitChangeRequest {
    pub tenant_key: String,
    /// 'interest_terms' | 'customer_limit' | 'disclosure'
    pub change_class: String,
    pub payload: serde_json::Value,
    pub maker: String,
    /// FR-901: every change records why.
    pub why: String,
}

/// Validate and normalize the payload, returning the stored form.
async fn validate_payload(
    pool: &PgPool,
    tenant_key: &str,
    change_class: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value> {
    match change_class {
        "interest_terms" => {
            let product_code = payload_str(payload, "product_code")?;
            let currency = payload_str(payload, "currency")?;
            Currency::parse(&currency).map_err(|_| {
                Error::validation(format!("unknown currency '{currency}' (FR-1112)"))
            })?;
            let annual_rate = payload_decimal(payload, "annual_rate", false)?;
            let effective_from = payload_date(payload, "effective_from")?;
            let effective_to = payload_opt_date(payload, "effective_to")?;
            if let Some(to) = effective_to
                && to < effective_from
            {
                return Err(Error::validation(
                    "effective_to must not precede effective_from",
                ));
            }
            // FR-1112: the product must exist within the tenant.
            let product_exists: Option<String> =
                sqlx::query_scalar("SELECT code FROM products WHERE code = $1 AND tenant_key = $2")
                    .bind(&product_code)
                    .bind(tenant_key)
                    .fetch_optional(pool)
                    .await?;
            if product_exists.is_none() {
                return Err(Error::refused(format!(
                    "product '{product_code}' is not offered by tenant '{tenant_key}' \
                     — the field is unmapped (FR-1112)"
                )));
            }
            Ok(serde_json::json!({
                "product_code": product_code,
                "currency": currency,
                "annual_rate": annual_rate.to_string(),
                "effective_from": effective_from.to_string(),
                "effective_to": effective_to.map(|t| t.to_string()),
            }))
        }
        "customer_limit" => {
            let customer_id = payload_uuid(payload, "customer_id")?;
            let scope = payload_str(payload, "scope")?;
            if !matches!(scope.as_str(), "per_transaction" | "daily_out") {
                return Err(Error::validation(
                    "a limit scope is 'per_transaction' or 'daily_out' (FR-803)",
                ));
            }
            let currency = payload_str(payload, "reference_currency")?;
            Currency::parse(&currency).map_err(|_| {
                Error::validation(format!("unknown currency '{currency}' (FR-1112)"))
            })?;
            let limit_amount = payload_decimal(payload, "limit_amount", true)?;
            let effective_from = payload_date(payload, "effective_from")?;
            let effective_to = payload_opt_date(payload, "effective_to")?;
            if let Some(to) = effective_to
                && to < effective_from
            {
                return Err(Error::validation(
                    "effective_to must not precede effective_from",
                ));
            }
            Ok(serde_json::json!({
                "customer_id": customer_id.to_string(),
                "scope": scope,
                "reference_currency": currency,
                "limit_amount": limit_amount.to_string(),
                "effective_from": effective_from.to_string(),
                "effective_to": effective_to.map(|t| t.to_string()),
            }))
        }
        "disclosure" => {
            let doc_type = payload_str(payload, "doc_type")?;
            let product_code = payload_opt_str(payload, "product_code")?;
            let jurisdiction = payload_opt_str(payload, "jurisdiction")?;
            let version = payload_i32(payload, "version", true)?;
            let text = payload_str(payload, "text")?;
            let effective_from = payload_date(payload, "effective_from")?;
            let effective_to = payload_opt_date(payload, "effective_to")?;
            if let Some(to) = effective_to
                && to < effective_from
            {
                return Err(Error::validation(
                    "effective_to must not precede effective_from",
                ));
            }
            Ok(serde_json::json!({
                "doc_type": doc_type,
                "product_code": product_code,
                "jurisdiction": jurisdiction,
                "version": version,
                "text": text,
                "effective_from": effective_from.to_string(),
                "effective_to": effective_to.map(|t| t.to_string()),
            }))
        }
        other => Err(Error::validation(format!(
            "change classes are 'interest_terms', 'customer_limit' or \
             'disclosure', got '{other}' (Q-31)"
        ))),
    }
}

/// Apply the change as its effective-dated configuration row — the
/// existing configuration surfaces carry their own validations, and
/// nothing is ever retroactive (FR-1002, NFR-15).
/// WS 2.3: the change is applied on the caller's transaction, so the
/// request, the change and their records commit atomically. The limit and
/// disclosure writes are inlined here — `limits::set_limit` and
/// `tenancy::set_disclosure` remain the pool-level APIs for direct
/// callers, and the tenant is already registered (validated at
/// submission/approval entry).
async fn apply_change(
    tx: &mut sqlx::postgres::PgConnection,
    tenant_key: &str,
    change_class: &str,
    payload: &serde_json::Value,
    actor: &str,
) -> Result<()> {
    match change_class {
        "interest_terms" => {
            let product_code = payload_str(payload, "product_code")?;
            let currency = payload_str(payload, "currency")?;
            let annual_rate = Decimal::from_str_exact(&payload_str(payload, "annual_rate")?)
                .map_err(|_| Error::validation("stored rate is malformed (FR-1112)"))?;
            let effective_from =
                NaiveDate::parse_from_str(&payload_str(payload, "effective_from")?, "%Y-%m-%d")
                    .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?;
            let effective_to = match payload_opt_str(payload, "effective_to") {
                Ok(Some(s)) => Some(
                    NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                        .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?,
                ),
                Ok(None) => None,
                Err(e) => return Err(e),
            };
            sqlx::query(
                "INSERT INTO interest_terms (id, tenant_key, product_code, currency, \
                 annual_rate, day_count_basis, effective_from, effective_to) \
                 VALUES ($1, $2, $3, $4, $5, 'act_365_fixed', $6, $7)",
            )
            .bind(Uuid::now_v7())
            .bind(tenant_key)
            .bind(&product_code)
            .bind(&currency)
            .bind(annual_rate)
            .bind(effective_from)
            .bind(effective_to)
            .execute(&mut *tx)
            .await?;
        }
        "customer_limit" => {
            let scope = match payload_str(payload, "scope")?.as_str() {
                "per_transaction" => limits::LimitScope::PerTransaction,
                _ => limits::LimitScope::DailyOut,
            };
            let customer_id = payload_uuid(payload, "customer_id")?;
            let reference_ccy = Currency::parse(&payload_str(payload, "reference_currency")?)
                .map_err(|_| Error::validation("stored currency is malformed (FR-1112)"))?;
            let limit_amount = Decimal::from_str_exact(&payload_str(payload, "limit_amount")?)
                .map_err(|_| Error::validation("stored amount is malformed (FR-1112)"))?;
            let effective_from =
                NaiveDate::parse_from_str(&payload_str(payload, "effective_from")?, "%Y-%m-%d")
                    .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?;
            let effective_to = match payload_opt_str(payload, "effective_to") {
                Ok(Some(s)) => Some(
                    NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                        .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?,
                ),
                Ok(None) => None,
                Err(e) => return Err(e),
            };
            if limit_amount <= Decimal::ZERO {
                return Err(Error::validation("limit amount must be positive"));
            }
            if let Some(to) = effective_to
                && to < effective_from
            {
                return Err(Error::validation(
                    "effective_to must not precede effective_from",
                ));
            }
            sqlx::query(
                "INSERT INTO customer_limits (id, tenant_key, customer_id, scope, reference_currency, \
                 limit_amount, conversion_basis, effective_from, effective_to, actor) \
                 VALUES ($1, $2, $3, $4, $5, $6, 'fx_rates', $7, $8, $9)",
            )
            .bind(Uuid::now_v7())
            .bind(tenant_key)
            .bind(customer_id)
            .bind(scope.as_str())
            .bind(reference_ccy.code())
            .bind(limit_amount)
            .bind(effective_from)
            .bind(effective_to)
            .bind(actor)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(actor)
            .bind("customer_limit_set")
            .bind("customer")
            .bind(customer_id.to_string())
            .bind(serde_json::json!({
                "scope": scope.as_str(),
                "reference_currency": reference_ccy.code(),
                "limit_amount": limit_amount.to_string(),
                "effective_from": effective_from.to_string(),
                "effective_to": effective_to.map(|t| t.to_string()),
            }))
            .execute(&mut *tx)
            .await?;
        }
        "disclosure" => {
            let product_code = payload_opt_str(payload, "product_code")?;
            let doc_type = payload_str(payload, "doc_type")?;
            let jurisdiction = payload_opt_str(payload, "jurisdiction")?;
            let version = payload_i32(payload, "version", true)?;
            let text = payload_str(payload, "text")?;
            let effective_from =
                NaiveDate::parse_from_str(&payload_str(payload, "effective_from")?, "%Y-%m-%d")
                    .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?;
            let effective_to = match payload_opt_str(payload, "effective_to") {
                Ok(Some(s)) => Some(
                    NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                        .map_err(|_| Error::validation("stored date is malformed (FR-1112)"))?,
                ),
                Ok(None) => None,
                Err(e) => return Err(e),
            };
            if doc_type.trim().is_empty() {
                return Err(Error::validation(
                    "a disclosure names its document type (FR-1009)",
                ));
            }
            if text.trim().is_empty() {
                return Err(Error::validation("a disclosure carries its text (FR-1009)"));
            }
            if version <= 0 {
                return Err(Error::validation(
                    "a disclosure version is positive (FR-1009)",
                ));
            }
            if let Some(to) = effective_to
                && to < effective_from
            {
                return Err(Error::validation(
                    "effective_to must not precede effective_from",
                ));
            }
            // WS 2.3: the disclosure write is inlined on the request's
            // transaction — `tenancy::set_disclosure` remains the
            // pool-level API for direct callers.
            let product = product_code
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let res = sqlx::query(
                "INSERT INTO tenant_disclosures (id, tenant_key, product_code, doc_type, \
                 jurisdiction, version, text, effective_from, effective_to, actor) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
                 ON CONFLICT (tenant_key, doc_type, (coalesce(product_code, '')), \
                 (coalesce(jurisdiction, '')), version) DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(tenant_key)
            .bind(product)
            .bind(doc_type.trim())
            .bind(jurisdiction.as_deref().map(str::trim))
            .bind(version)
            .bind(text.trim())
            .bind(effective_from)
            .bind(effective_to)
            .bind(actor)
            .execute(&mut *tx)
            .await?;
            if res.rows_affected() == 0 {
                return Err(Error::refused(format!(
                    "version {} of '{}' is already set for this tenant (FR-1009)",
                    version,
                    doc_type.trim()
                )));
            }
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(actor)
            .bind("disclosure_set")
            .bind("tenant")
            .bind(tenant_key)
            .bind(serde_json::json!({
                "product_code": product,
                "doc_type": doc_type.trim(),
                "jurisdiction": jurisdiction,
                "version": version,
                "effective_from": effective_from.to_string(),
                "effective_to": effective_to.map(|t| t.to_string()),
            }))
            .execute(&mut *tx)
            .await?;
        }
        other => {
            return Err(Error::validation(format!(
                "unknown change class '{other}' (Q-31)"
            )));
        }
    }
    Ok(())
}

pub async fn submit_change(pool: &PgPool, req: &SubmitChangeRequest) -> Result<Uuid> {
    crate::service::tenancy::require_active_tenant(pool, &req.tenant_key).await?;
    if req.maker.trim().is_empty() {
        return Err(Error::validation("a change names its maker (FR-901)"));
    }
    if req.why.trim().is_empty() {
        return Err(Error::validation("a change carries its why (FR-901)"));
    }
    let tenant_exists: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenants WHERE tenant_key = $1")
            .bind(&req.tenant_key)
            .fetch_optional(pool)
            .await?;
    if tenant_exists.is_none() {
        return Err(Error::refused(format!(
            "tenant '{}' is not registered (FR-1008)",
            req.tenant_key
        )));
    }
    let normalized =
        validate_payload(pool, &req.tenant_key, &req.change_class, &req.payload).await?;
    // WS 2.3: the authority mode is read before the transaction opens —
    // request, change and record commit together.
    let (mode, _) = load_authority(pool, &req.tenant_key).await?;

    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO tenant_change_requests (id, tenant_key, change_class, payload, maker, why) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(&req.tenant_key)
    .bind(&req.change_class)
    .bind(&normalized)
    .bind(req.maker.trim())
    .bind(req.why.trim())
    .execute(&mut *tx)
    .await?;

    if mode == "automatic" {
        apply_change(
            &mut tx,
            &req.tenant_key,
            &req.change_class,
            &normalized,
            req.maker.trim(),
        )
        .await?;
        sqlx::query(
            "UPDATE tenant_change_requests \
             SET status = 'applied', decided_at = now(), decided_by = $2, applied_at = now() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(req.maker.trim())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(req.maker.trim())
        .bind("change_applied")
        .bind("change_request")
        .bind(id.to_string())
        .bind(serde_json::json!({
            "request_id": id.to_string(),
            "change_class": req.change_class,
            "maker": req.maker.trim(),
            "why": req.why.trim(),
            "payload": normalized,
            "applied_by": req.maker.trim(),
            "automatic": true,
        }))
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(req.maker.trim())
        .bind("change_submitted")
        .bind("change_request")
        .bind(id.to_string())
        .bind(serde_json::json!({
            "request_id": id.to_string(),
            "change_class": req.change_class,
            "maker": req.maker.trim(),
            "why": req.why.trim(),
            "payload": normalized,
        }))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// Approving and rejecting
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApproveChangeRequest {
    pub request_id: Uuid,
    pub approver: String,
}

pub async fn approve_change(pool: &PgPool, req: &ApproveChangeRequest) -> Result<()> {
    let approver = req.approver.trim();
    if approver.is_empty() {
        return Err(Error::validation("approver must not be empty (Q-31)"));
    }

    // Lock the change request FOR UPDATE at the start of the transaction so
    // concurrent committee quorum completions and rejections serialize cleanly.
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT tenant_key, change_class, payload, maker, why, status \
         FROM tenant_change_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(req.request_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("change request {}", req.request_id)))?;
    let tenant_key: String = row.try_get("tenant_key")?;
    let change_class: String = row.try_get("change_class")?;
    let payload: serde_json::Value = row.try_get("payload")?;
    let maker: String = row.try_get("maker")?;
    let why: String = row.try_get("why")?;
    let status: String = row.try_get("status")?;
    if status != "pending" {
        return Err(Error::refused(format!(
            "the request is already {status} — decided requests are not approved \
             again (Q-31)"
        )));
    }
    if approver == maker.trim() {
        return Err(Error::refused(
            "the maker cannot approve their own change (Q-31)",
        ));
    }

    let (mode, rules) = load_authority(pool, &tenant_key).await?;
    if mode != "automatic"
        && let Some(approvers) = rules.get("approvers").and_then(|v| v.as_array())
        && !approvers.is_empty()
    {
        let authorized = approvers
            .iter()
            .filter_map(|v| v.as_str())
            .any(|a| a.trim() == approver);
        if !authorized {
            return Err(Error::refused(format!(
                "'{approver}' is not an approved approver for this tenant (Q-31)"
            )));
        }
    }

    let res = sqlx::query(
        "INSERT INTO tenant_change_approvals (id, request_id, approver) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (request_id, approver) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(req.request_id)
    .bind(approver)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(Error::refused(
            "this approver has already approved the request (Q-31)",
        ));
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(approver)
    .bind("change_approved")
    .bind("change_request")
    .bind(req.request_id.to_string())
    .bind(serde_json::json!({
        "request_id": req.request_id.to_string(),
        "approver": approver,
        "maker": maker,
        "why": why,
    }))
    .execute(&mut *tx)
    .await?;

    let threshold = match mode.as_str() {
        "committee" => rules.get("quorum").and_then(|v| v.as_i64()).unwrap_or(2),
        _ => 1,
    };
    let approvals: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tenant_change_approvals WHERE request_id = $1")
            .bind(req.request_id)
            .fetch_one(&mut *tx)
            .await?;
    if approvals >= threshold {
        let updated = sqlx::query(
            "UPDATE tenant_change_requests \
             SET status = 'applied', decided_at = now(), decided_by = $2, applied_at = now() \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(req.request_id)
        .bind(approver)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() > 0 {
            apply_change(&mut tx, &tenant_key, &change_class, &payload, &maker).await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(approver)
            .bind("change_applied")
            .bind("change_request")
            .bind(req.request_id.to_string())
            .bind(serde_json::json!({
                "request_id": req.request_id.to_string(),
                "change_class": change_class,
                "maker": maker,
                "why": why,
                "payload": payload,
                "applied_by": approver,
                "approvals": approvals,
            }))
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn reject_change(
    pool: &PgPool,
    request_id: Uuid,
    rejector: &str,
    reason: &str,
) -> Result<()> {
    let rejector = rejector.trim();
    if rejector.is_empty() {
        return Err(Error::validation("rejector must not be empty (Q-31)"));
    }
    if reason.trim().is_empty() {
        return Err(Error::validation("a rejection carries its reason (FR-901)"));
    }

    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT tenant_key, maker, why, status FROM tenant_change_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("change request {request_id}")))?;
    let tenant_key: String = row.try_get("tenant_key")?;
    let maker: String = row.try_get("maker")?;
    let why: String = row.try_get("why")?;
    let status: String = row.try_get("status")?;
    if status != "pending" {
        return Err(Error::refused(format!(
            "the request is already {status} (Q-31)"
        )));
    }
    if rejector == maker.trim() {
        return Err(Error::refused(
            "the maker cannot reject their own request (Q-31)",
        ));
    }

    let (mode, rules) = load_authority(pool, &tenant_key).await?;
    if mode != "automatic"
        && let Some(approvers) = rules.get("approvers").and_then(|v| v.as_array())
        && !approvers.is_empty()
    {
        let authorized = approvers
            .iter()
            .filter_map(|v| v.as_str())
            .any(|a| a.trim() == rejector);
        if !authorized {
            return Err(Error::refused(format!(
                "'{rejector}' is not an approved approver for this tenant (Q-31)"
            )));
        }
    }

    let updated = sqlx::query(
        "UPDATE tenant_change_requests \
         SET status = 'rejected', decided_at = now(), decided_by = $2, reject_reason = $3 \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(request_id)
    .bind(rejector)
    .bind(reason.trim())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        let current: String =
            sqlx::query_scalar("SELECT status FROM tenant_change_requests WHERE id = $1")
                .bind(request_id)
                .fetch_one(&mut *tx)
                .await?;
        return Err(Error::refused(format!(
            "the request is already {current} (Q-31)"
        )));
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(rejector)
    .bind("change_rejected")
    .bind("change_request")
    .bind(request_id.to_string())
    .bind(serde_json::json!({
        "request_id": request_id.to_string(),
        "rejector": rejector,
        "reason": reason.trim(),
        "maker": maker,
        "why": why,
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Definition of done (Q-29 — negotiable): the jurisdictional scope,
// configurable per tenant
// ---------------------------------------------------------------------------

pub async fn set_tenant_jurisdiction_scope(
    pool: &PgPool,
    tenant_key: &str,
    scopes: Vec<String>,
    actor: &str,
) -> Result<()> {
    let cleaned: Vec<String> = scopes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if cleaned.len() != scopes.len() {
        return Err(Error::validation(
            "a jurisdiction scope entry must be named (Q-29)",
        ));
    }
    // WS 2.3: the scope change and its record commit together.
    let mut tx = pool.begin().await?;
    let res = sqlx::query("UPDATE tenants SET jurisdiction_scope = $2 WHERE tenant_key = $1")
        .bind(tenant_key)
        .bind(serde_json::json!(cleaned))
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Err(Error::NotFound(format!("tenant {tenant_key}")));
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind("tenant_jurisdiction_scope_set")
    .bind("tenant")
    .bind(tenant_key)
    .bind(serde_json::json!({ "scopes": cleaned }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
