//! Interest engine (US-401, Epic 4).
//!
//! Realises: FR-601 (daily accrual on the closing booked balance, per
//! currency), DR-12/DR-15 (value-dated; Act/365 FIXED — divisor 365 in
//! every year, leap years included), FR-609 (per currency independently,
//! never netted), FR-206a/FR-607 (accrued unrounded and distinct from
//! booked), FR-602 (reproducible: the record stores its own inputs),
//! FR-102 (interest behaviour is a property of the account type),
//! FR-616 (day-count basis is a parameter — the engine implements the
//! decided basis and refuses anything else loudly), FR-612 launch
//! boundary (no negative interest: a non-positive balance accrues
//! nothing).
//!
//! The (account, currency, date) unique key is the rail: re-running a day
//! can never double-accrue.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;

pub struct AccrualRequest {
    pub account_id: Uuid,
    pub currency: Currency,
    /// The value date the accrual is attributed to (DR-12).
    pub on_date: NaiveDate,
}

/// One day's accrual record — the inputs are stored so the figure is
/// reproducible (FR-602), and the amount is unrounded (FR-206a).
#[derive(Debug)]
pub struct Accrual {
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: Currency,
    pub accrual_date: NaiveDate,
    pub booked_balance: Decimal,
    pub annual_rate: Decimal,
    pub day_count_basis: String,
    pub accrued_amount: Decimal,
    pub terms_id: Uuid,
    /// False when an accrual already existed for this day — the unique
    /// (account, currency, date) key is the rail: re-running a day can
    /// never double-accrue.
    pub created: bool,
}

/// Accrue one day's interest. Idempotent per (account, currency, date).
pub async fn accrue_day(pool: &PgPool, req: AccrualRequest) -> Result<Accrual> {
    // FR-102: interest behaviour is a property of the account type.
    let acct = sqlx::query(
        "SELECT p.code AS product_code, p.pays_interest \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    let pays_interest: bool = acct.try_get("pays_interest")?;
    let product_code: String = acct.try_get("product_code")?;
    if !pays_interest {
        return Err(Error::refused(format!(
            "the {product_code} account type does not pay interest (FR-102)"
        )));
    }

    // FR-616 / FR-1002: terms are effective-dated parameters; the accrual
    // uses the terms in effect on the value date.
    let terms = sqlx::query(
        "SELECT id, annual_rate, day_count_basis FROM interest_terms \
         WHERE product_code = $1 AND currency = $2 \
           AND effective_from <= $3 \
           AND (effective_to IS NULL OR $3 <= effective_to) \
         ORDER BY effective_from DESC LIMIT 1",
    )
    .bind(&product_code)
    .bind(req.currency.code())
    .bind(req.on_date)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "no interest terms are in effect for {product_code} {} on {}",
            req.currency, req.on_date
        ))
    })?;
    let terms_id: Uuid = terms.try_get("id")?;
    let annual_rate: Decimal = terms.try_get("annual_rate")?;
    let basis: String = terms.try_get("day_count_basis")?;

    // FR-616: the day-count basis is a parameter; DR-15 decides the launch
    // value. The engine implements the decided basis and refuses anything
    // else loudly — never silently guesses a divisor.
    if basis != "act_365_fixed" {
        return Err(Error::refused(format!(
            "day-count basis '{basis}' is not implemented; \
             the engine supports 'act_365_fixed' (DR-15)"
        )));
    }

    // FR-601 / DR-12: the closing booked balance on the value date — the
    // same basis statements use (value_date <= day; failed/cancelled out).
    let booked: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements \
         WHERE account_id = $1 AND currency = $2 AND value_date <= $3 \
           AND status NOT IN ('failed','cancelled')",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.on_date)
    .fetch_one(pool)
    .await?;

    // DR-15: Act/365 FIXED — the divisor is 365 in every year, leap years
    // included. FR-612 launch boundary: no negative interest until a
    // product requires it — a non-positive balance accrues nothing.
    let basis_amount = if booked > Decimal::ZERO { booked } else { Decimal::ZERO };
    let accrued = basis_amount * annual_rate / Decimal::from(365u32);

    // The rail: one accrual per (account, currency, day).
    let id = Uuid::now_v7();
    let res = sqlx::query(
        "INSERT INTO interest_accruals (id, account_id, currency, accrual_date, \
         booked_balance, annual_rate, day_count_basis, accrued_amount, terms_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (account_id, currency, accrual_date) DO NOTHING",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.on_date)
    .bind(booked)
    .bind(annual_rate)
    .bind(&basis)
    .bind(accrued)
    .bind(terms_id)
    .execute(pool)
    .await?;
    let created = res.rows_affected() == 1;

    // Read the row back: stored precision, and the existing record when the
    // day was already accrued.
    let row = sqlx::query(
        "SELECT id, booked_balance, annual_rate, day_count_basis, accrued_amount, terms_id \
         FROM interest_accruals \
         WHERE account_id = $1 AND currency = $2 AND accrual_date = $3",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.on_date)
    .fetch_one(pool)
    .await?;

    Ok(Accrual {
        id: row.try_get("id")?,
        account_id: req.account_id,
        currency: req.currency,
        accrual_date: req.on_date,
        booked_balance: row.try_get("booked_balance")?,
        annual_rate: row.try_get("annual_rate")?,
        day_count_basis: row.try_get("day_count_basis")?,
        accrued_amount: row.try_get("accrued_amount")?,
        terms_id: row.try_get("terms_id")?,
        created,
    })
}

/// Accrued-but-not-capitalised interest as of a date, unrounded (FR-607).
/// Per currency independently, never netted (FR-609).
pub async fn accrued_interest(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
    as_of: NaiveDate,
) -> Result<Decimal> {
    let total: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(accrued_amount), 0) FROM interest_accruals \
         WHERE account_id = $1 AND currency = $2 AND accrual_date <= $3",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(as_of)
    .fetch_one(pool)
    .await?;
    Ok(total)
}
