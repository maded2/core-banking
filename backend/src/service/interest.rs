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

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::balance;
use crate::service::outbox;

/// T3: the interest-terms write, shared by the governance path
/// (`change_authority::apply_change`) and any future direct setter, so one
/// rule set applies wherever terms are configured. The submit-time
/// `validate_payload` already enforces currency, rate, date order and
/// product-existence; this helper is the single insert.
#[derive(Debug)]
pub struct TermsRequest {
    pub tenant_key: String,
    pub product_code: String,
    pub currency: Currency,
    pub annual_rate: Decimal,
    pub effective_from: NaiveDate,
    pub effective_to: Option<NaiveDate>,
}

pub(crate) async fn insert_terms_tx(
    tx: &mut sqlx::postgres::PgConnection,
    req: &TermsRequest,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO interest_terms (id, tenant_key, product_code, currency, \
         annual_rate, day_count_basis, effective_from, effective_to) \
         VALUES ($1, $2, $3, $4, $5, 'act_365_fixed', $6, $7)",
    )
    .bind(Uuid::now_v7())
    .bind(&req.tenant_key)
    .bind(&req.product_code)
    .bind(req.currency.code())
    .bind(req.annual_rate)
    .bind(req.effective_from)
    .bind(req.effective_to)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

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
    /// FR-606: why nothing accrued despite a positive balance, when the
    /// minimum-balance condition suppressed it.
    pub suppressed: Option<String>,
    /// FR-602 reproducibility for tiered accruals: the mode and the
    /// bands/portions actually applied.
    pub tier_detail: serde_json::Value,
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
        "SELECT p.code AS product_code, p.pays_interest, p.tenant_key AS product_tenant \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    let pays_interest: bool = acct.try_get("pays_interest")?;
    let product_code: String = acct.try_get("product_code")?;
    let product_tenant: String = acct.try_get("product_tenant")?;
    if !pays_interest {
        return Err(Error::refused(format!(
            "the {product_code} account type does not pay interest (FR-102)"
        )));
    }

    // FR-616 / FR-1002: terms are effective-dated parameters; the accrual
    // uses the terms in effect on the value date.
    let terms = sqlx::query(
        "SELECT id, annual_rate, day_count_basis, tier_mode, tiers, min_balance FROM interest_terms \
         WHERE product_code = $1 AND tenant_key = $2 AND currency = $3 \
           AND effective_from <= $4 \
           AND (effective_to IS NULL OR $4 <= effective_to) \
         ORDER BY effective_from DESC, id DESC LIMIT 1",
    )
    .bind(&product_code)
    .bind(&product_tenant)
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
    let tier_mode: String = terms.try_get("tier_mode")?;
    let tiers: serde_json::Value = terms.try_get("tiers")?;
    let min_balance: Option<Decimal> = terms.try_get("min_balance")?;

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
    // same canonical basis the statements use (WS 2.1: service::balance).
    // DOM-04 / DR-13 Rule 4: on the capitalisation day, newly capitalised
    // interest does not earn that day's interest — it starts earning the next day.
    let raw_booked =
        balance::compute_balance_snapshot(pool, req.account_id, req.currency, Some(req.on_date))
            .await?
            .booked;
    let same_day_cap: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0) FROM movements \
         WHERE account_id = $1 AND currency = $2 AND value_date = $3 \
           AND direction = 'credit' AND status = 'cleared' \
           AND channel = 'interest-capitalisation'",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.on_date)
    .fetch_one(pool)
    .await?;
    let booked = raw_booked - same_day_cap;

    // FR-606: the minimum-balance condition, tested on the same basis as
    // accrual (FR-601). Suppression is recorded, never silent.
    let suppression = min_balance.filter(|min| booked < *min).map(|min| {
        format!(
            "closing booked balance {booked} {} is below the \
                 minimum-balance condition {min} for this currency — no \
                 interest accrued",
            req.currency
        )
    });

    // FR-605 / DR-15: Act/365 FIXED — the divisor is 365 in every year,
    // leap years included. Tiered rates (marginal vs whole-balance) or
    // the flat rate. FR-612 launch boundary: no negative interest until
    // a product requires it — a non-positive balance accrues nothing.
    let basis_amount = if booked > Decimal::ZERO {
        booked
    } else {
        Decimal::ZERO
    };
    let (accrued, tier_detail, stored_rate) = if suppression.is_some() {
        (Decimal::ZERO, serde_json::json!({}), annual_rate)
    } else {
        match tier_mode.as_str() {
            "flat" => (
                basis_amount * annual_rate / Decimal::from(365u32),
                serde_json::json!({}),
                annual_rate,
            ),
            "marginal" | "whole_balance" => {
                let bands = parse_tiers(&tiers)?;
                let (base, detail) = tier_base(&tier_mode, &bands, basis_amount)?;
                let weighted = if basis_amount > Decimal::ZERO {
                    base / basis_amount
                } else {
                    Decimal::ZERO
                };
                (base / Decimal::from(365u32), detail, weighted)
            }
            other => {
                return Err(Error::refused(format!(
                    "tier mode '{other}' is not implemented"
                )));
            }
        }
    };

    // The rail: one accrual per (account, currency, day).
    let id = Uuid::now_v7();
    let res = sqlx::query(
        "INSERT INTO interest_accruals (id, account_id, currency, accrual_date, \
         booked_balance, annual_rate, day_count_basis, accrued_amount, \
         suppression, tier_detail, terms_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (account_id, currency, accrual_date) DO NOTHING",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.on_date)
    .bind(booked)
    .bind(stored_rate)
    .bind(&basis)
    .bind(accrued)
    .bind(&suppression)
    .bind(&tier_detail)
    .bind(terms_id)
    .execute(pool)
    .await?;
    let created = res.rows_affected() == 1;

    // Read the row back: stored precision, and the existing record when the
    // day was already accrued.
    let row = sqlx::query(
        "SELECT id, booked_balance, annual_rate, day_count_basis, accrued_amount, \
         suppression, tier_detail, terms_id FROM interest_accruals \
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
        suppressed: row.try_get("suppression")?,
        tier_detail: row.try_get("tier_detail")?,
        terms_id: row.try_get("terms_id")?,
        created,
    })
}

/// FR-605: parses the tier bands of a tiered rate. Bands are
/// `{"up_to": "10000.00", "rate": "0.03650000"}` — `up_to` null is the
/// unbounded top band, which must come last. Malformed configuration is
/// refused loudly (FR-616), never silently guessed.
fn parse_tiers(tiers: &serde_json::Value) -> Result<Vec<(Option<Decimal>, Decimal)>> {
    let arr = tiers
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::validation("tiered rates require a non-empty list of bands"))?;
    let mut bands: Vec<(Option<Decimal>, Decimal)> = Vec::new();
    let mut prev: Option<Decimal> = None;
    let mut unbounded_seen = false;
    for band in arr {
        let up_to = match band.get("up_to") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                Some(Decimal::from_str_exact(s).map_err(|_| {
                    Error::validation("tier band 'up_to' must be an amount or null")
                })?)
            }
            Some(_) => {
                return Err(Error::validation(
                    "tier band 'up_to' must be an amount or null",
                ));
            }
        };
        let rate = band
            .get("rate")
            .and_then(|v| v.as_str())
            .and_then(|s| Decimal::from_str_exact(s).ok())
            .filter(|r| *r >= Decimal::ZERO)
            .ok_or_else(|| Error::validation("tier band 'rate' must be a non-negative amount"))?;
        // WS 2.2: the ascending rail is live — `prev` is assigned on every
        // bounded band (the old assignment sat inside the branch that
        // required it to already be set, so it never fired), and an
        // unbounded band must be the only and last one: nothing after it
        // can ever be reached.
        if unbounded_seen {
            return Err(Error::validation(
                "an unbounded tier band must be the last band",
            ));
        }
        match up_to {
            None => unbounded_seen = true,
            Some(u) => {
                if u <= Decimal::ZERO {
                    return Err(Error::validation("tier band 'up_to' must be positive"));
                }
                if let Some(p) = prev
                    && u <= p
                {
                    return Err(Error::validation("tier bands must ascend by threshold"));
                }
                prev = Some(u);
            }
        }
        bands.push((up_to, rate));
    }
    // The top band must be unbounded: a bounded top leaves high balances
    // with no rate to apply.
    if !bands.last().is_some_and(|(u, _)| u.is_none()) {
        return Err(Error::validation(
            "the last tier band must be unbounded (up_to null)",
        ));
    }
    Ok(bands)
}

/// FR-605: computes the tiered base amount and the reproducibility
/// record (FR-602). `marginal` applies each band's rate to the portion
/// of the balance within that band; `whole_balance` applies the matched
/// band's rate to the entire balance.
fn tier_base(
    mode: &str,
    bands: &[(Option<Decimal>, Decimal)],
    balance: Decimal,
) -> Result<(Decimal, serde_json::Value)> {
    if mode == "marginal" {
        let mut base = Decimal::ZERO;
        let mut applied: Vec<serde_json::Value> = Vec::new();
        let mut lower = Decimal::ZERO;
        for &(up_to, rate) in bands {
            let upper = up_to.unwrap_or(balance);
            let portion = (upper.min(balance) - lower).max(Decimal::ZERO);
            if portion > Decimal::ZERO {
                base += portion * rate;
                applied.push(serde_json::json!({
                    "portion": portion.to_string(),
                    "rate": rate.to_string(),
                }));
            }
            lower = upper;
            if lower >= balance {
                break;
            }
        }
        return Ok((
            base,
            serde_json::json!({"mode": "marginal", "bands": applied}),
        ));
    }
    // whole_balance: the matched band's rate applies to everything.
    let matched = bands
        .iter()
        .find(|&&(up_to, _)| up_to.is_none_or(|u| balance <= u))
        .ok_or_else(|| Error::validation("no tier band covers this balance"))?;
    Ok((
        balance * matched.1,
        serde_json::json!({
            "mode": "whole_balance",
            "band_up_to": matched.0.map(|u| u.to_string()),
            "band_rate": matched.1.to_string(),
        }),
    ))
}

/// Accrued-but-not-capitalised interest as of a date, unrounded (FR-607).
/// Per currency independently, never netted (FR-609). Restatement
/// adjustments (FR-603) are part of the figure — one truth everywhere.
/// Migration opening figures (FR-1102) are part of it from the seam —
/// declared by the source, never recomputed under the new convention.
/// Accruals covered by a posted period are principal: the figure resets
/// cleanly after capitalisation (WS 2.2), while a back-dated view still
/// shows them — as of that date the capitalisation had not happened.
pub async fn accrued_interest(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
    as_of: NaiveDate,
) -> Result<Decimal> {
    // WS 2.2: the watermark — the latest posted period_end at or before the
    // view date. Accruals up to the watermark are principal already.
    let total: Decimal = sqlx::query_scalar(
        "WITH watermark AS ( \
           SELECT coalesce(max(period_end), date '1900-01-01') AS covered \
           FROM interest_postings \
           WHERE account_id = $1 AND currency = $2 AND period_end <= $3 \
         ) \
         SELECT coalesce(sum(amt), 0) FROM ( \
           SELECT accrued_amount AS amt FROM interest_accruals \
           WHERE account_id = $1 AND currency = $2 AND accrual_date <= $3 \
             AND accrual_date > (SELECT covered FROM watermark) \
           UNION ALL \
           SELECT delta AS amt FROM interest_adjustments \
           WHERE account_id = $1 AND currency = $2 \
             AND kind = 'accrual_restatement' AND effective_date <= $3 \
             AND effective_date > (SELECT covered FROM watermark) \
           UNION ALL \
           SELECT mo.opening_accrued AS amt FROM migration_openings mo \
           JOIN migration_batches b ON b.id = mo.batch_id \
           WHERE mo.account_id = $1 AND mo.currency = $2 \
             AND b.status = 'committed' AND b.cutover_date <= $3 \
             AND b.cutover_date > (SELECT covered FROM watermark) \
         ) windowed",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(as_of)
    .fetch_one(pool)
    .await?;
    Ok(total)
}

// ---------------------------------------------------------------------------
// Monthly capitalisation (US-402, FR-608/DR-13, FR-610, FR-608a)
// ---------------------------------------------------------------------------

pub struct CapitaliseRequest {
    pub account_id: Uuid,
    pub currency: Currency,
    /// Must be the last calendar day of the month (FR-608).
    pub period_end: NaiveDate,
    pub actor: String,
}

pub struct SettleRequest {
    pub account_id: Uuid,
    pub currency: Currency,
    /// The closure date — mid-month is fine (FR-608, FR-611).
    pub on_date: NaiveDate,
    pub actor: String,
}

/// One capitalisation posting: the unrounded total, the once-rounded
/// figure (DR-16), the withholding breakdown (FR-610) and the movement
/// that paid it into the balance.
#[derive(Debug)]
pub struct Posting {
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: Currency,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub accrued_total: Decimal,
    pub gross: Decimal,
    pub withholding_rate: Decimal,
    pub withholding: Decimal,
    pub net: Decimal,
    pub movement_id: Option<Uuid>,
    /// False when this period was already posted — the unique
    /// (account, currency, period_end) key is the rail.
    pub created: bool,
}

/// Capitalise accrued interest monthly, on the last calendar day (FR-608,
/// DR-13): paid into the balance as principal, rounded exactly once
/// (DR-16), withholding computed and reported (FR-610).
pub async fn capitalise_month(pool: &PgPool, req: CapitaliseRequest) -> Result<Option<Posting>> {
    post_accrued(
        pool,
        req.account_id,
        req.currency,
        req.period_end,
        PostingMode {
            enforce_month_end: true,
            channel: "interest-capitalisation",
            audit_action: "interest_capitalised",
        },
        &req.actor,
    )
    .await
}

/// Closing before capitalisation pays accrued interest (FR-608): the same
/// mechanics, mid-month, for the unposted accruals up to the closure date.
pub async fn settle_accrued_on_closure(
    pool: &PgPool,
    req: SettleRequest,
) -> Result<Option<Posting>> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let out = settle_accrued_on_closure_tx(&mut tx, req).await?;
    tx.commit().await?;
    Ok(out)
}

pub(crate) async fn settle_accrued_on_closure_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: SettleRequest,
) -> Result<Option<Posting>> {
    post_accrued_tx(
        tx,
        req.account_id,
        req.currency,
        req.on_date,
        PostingMode {
            enforce_month_end: false,
            channel: "interest-settlement",
            audit_action: "interest_settled",
        },
        &req.actor,
    )
    .await
}

pub fn is_month_end(on: NaiveDate) -> bool {
    (on + chrono::Duration::days(1)).day() == 1
}

fn first_day_of_month(on: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(on.year(), on.month(), 1).unwrap_or(on)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// The shared capitalisation mechanics (FR-608/DR-13, DR-16, FR-610):
/// post the unposted accruals up to `period_end` — rounded exactly once,
/// withholding computed and disclosed, paid into the balance as principal.
/// The unique (account, currency, period_end) key is the rail: a replay
/// returns the existing posting, marked `created: false`, and the movement
/// rolls back with it.
/// Which capitalisation flavour: monthly (month-end enforced) or closure
/// settlement (mid-month allowed).
struct PostingMode {
    enforce_month_end: bool,
    channel: &'static str,
    audit_action: &'static str,
}

async fn post_accrued(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
    period_end: NaiveDate,
    mode: PostingMode,
    actor: &str,
) -> Result<Option<Posting>> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let out = post_accrued_tx(&mut tx, account_id, currency, period_end, mode, actor).await?;
    tx.commit().await?;
    Ok(out)
}

async fn post_accrued_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    currency: Currency,
    period_end: NaiveDate,
    mode: PostingMode,
    actor: &str,
) -> Result<Option<Posting>> {
    // FR-608: capitalisation happens monthly — on the last calendar day.
    if mode.enforce_month_end && !is_month_end(period_end) {
        return Err(Error::refused(format!(
            "capitalisation happens monthly on the last calendar day \
             (FR-608, DR-13); {period_end} is not a month end"
        )));
    }

    // Serialize concurrent capitalisations / settlements on the balance row.
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(account_id)
    .bind(currency.code())
    .fetch_optional(&mut **tx)
    .await?;

    // The rail first: a replayed period returns the existing posting
    // marked `created: false` — never a second payment (FR-411 spirit,
    // consistent with the accrual and transfer rails).
    let existing = sqlx::query(
        "SELECT id, period_start, period_end, accrued_total, gross, withholding_rate, \
         withholding, net, movement_id FROM interest_postings \
         WHERE account_id = $1 AND currency = $2 AND period_end = $3",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(period_end)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(row) = existing {
        return Ok(Some(Posting {
            id: row.try_get("id")?,
            account_id,
            currency,
            period_start: row.try_get("period_start")?,
            period_end: row.try_get("period_end")?,
            accrued_total: row.try_get("accrued_total")?,
            gross: row.try_get("gross")?,
            withholding_rate: row.try_get("withholding_rate")?,
            withholding: row.try_get("withholding")?,
            net: row.try_get("net")?,
            movement_id: row.try_get("movement_id")?,
            created: false,
        }));
    }

    // What has already been posted for this account and currency?
    let covered_until: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT max(period_end) FROM interest_postings \
         WHERE account_id = $1 AND currency = $2",
    )
    .bind(account_id)
    .bind(currency.code())
    .fetch_one(&mut **tx)
    .await?;

    // The unposted accruals in the window — plus any restatement
    // adjustments attributed to them (FR-603): the period pays the
    // corrected figure, never the original one. The first posting also
    // pays a declared migration opening accrual exactly once (WS 2.2);
    // any later posting is barred by the covered watermark.
    let row = sqlx::query(
        "SELECT coalesce(sum(amt), 0) AS total, count(*) AS n FROM ( \
           SELECT accrued_amount AS amt FROM interest_accruals \
           WHERE account_id = $1 AND currency = $2 AND accrual_date <= $3 \
             AND ($4::date IS NULL OR accrual_date > $4) \
           UNION ALL \
           SELECT delta AS amt FROM interest_adjustments \
           WHERE account_id = $1 AND currency = $2 \
             AND kind = 'accrual_restatement' AND effective_date <= $3 \
             AND ($4::date IS NULL OR effective_date > $4) \
           UNION ALL \
           SELECT mo.opening_accrued AS amt FROM migration_openings mo \
             JOIN migration_batches b ON b.id = mo.batch_id \
             WHERE mo.account_id = $1 AND mo.currency = $2 \
               AND b.status = 'committed' AND b.cutover_date <= $3 \
               AND $4::date IS NULL \
         ) windowed",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(period_end)
    .bind(covered_until)
    .fetch_one(&mut **tx)
    .await?;
    let total: Decimal = row.try_get("total")?;
    let count: i64 = row.try_get("n")?;
    if count == 0 || total <= Decimal::ZERO {
        // Nothing accrued — the zero/negative-balance edges (FR-611,
        // FR-612 launch boundary): post nothing, no zero movements.
        return Ok(None);
    }

    // Withholding in force at the period end (FR-610), within the
    // account's product tenant (FR-1008).
    let (product_code, product_tenant): (String, String) = sqlx::query_as(
        "SELECT p.code, p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_one(&mut **tx)
    .await?;
    let withholding_rate: Decimal = sqlx::query_scalar(
        "SELECT withholding_rate FROM interest_terms \
         WHERE product_code = $1 AND tenant_key = $2 AND currency = $3 \
           AND effective_from <= $4 \
           AND (effective_to IS NULL OR $4 <= effective_to) \
         ORDER BY effective_from DESC, id DESC LIMIT 1",
    )
    .bind(&product_code)
    .bind(&product_tenant)
    .bind(currency.code())
    .bind(period_end)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(Decimal::ZERO);

    // DR-16 / FR-206 / BR-05: rounding happens exactly once — at capitalisation,
    // and the rounding residue (`gross - total`) is attributed to a named party,
    // never silently absorbed.
    let gross = total.round_dp(currency.exponent());
    if gross <= Decimal::ZERO {
        return Ok(None);
    }
    let rounding_residue = gross - total;
    let rounding_attributed_to = "bank_interest_rounding_account";
    let withholding = (gross * withholding_rate).round_dp(currency.exponent());
    let net = gross - withholding;

    let posting_id = Uuid::now_v7();
    let movement_id = (net > Decimal::ZERO).then(Uuid::now_v7);
    let period_start = covered_until
        .map(|c| c + chrono::Duration::days(1))
        .unwrap_or_else(|| first_day_of_month(period_end));

    // Paid into the balance as principal (FR-608).
    if let Some(mid) = movement_id {
        let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
            tx,
            mid,
            account_id,
            currency.code(),
            net,
            "credit",
            period_end,
            period_end,
        )
        .await?;
        sqlx::query(
            "INSERT INTO movements (id, account_id, currency, amount, direction, \
             value_date, booking_date, status, channel, reference, \
             initiated_by, chain_seq, row_mac) \
             VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', $6, $7, $8, $9, $10)",
        )
        .bind(mid)
        .bind(account_id)
        .bind(currency.code())
        .bind(net)
        .bind(period_end)
        .bind(mode.channel)
        .bind(format!("Interest {period_start}..{period_end}"))
        .bind(actor)
        .bind(chain_seq)
        .bind(row_mac)
        .execute(&mut **tx)
        .await?;

        // WS 2.6 (TR-08) / DOM-04 (DR-16): withholding tax and attributed
        // rounding residue ride the stream for downstream GL posting.
        outbox::record(
            &mut **tx,
            mid,
            "movement",
            serde_json::json!({
                "withholding_tax": withholding.to_string(),
                "rounding_residue": rounding_residue.to_string(),
                "rounding_attributed_to": rounding_attributed_to,
            }),
        )
        .await?;
    }

    // The rail: one posting per (account, currency, period_end).
    let res = sqlx::query(
        "INSERT INTO interest_postings (id, account_id, currency, period_start, period_end, \
         accrued_total, gross, withholding_rate, withholding, net, movement_id, \
         rounding_residue, rounding_attributed_to) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT (account_id, currency, period_end) DO NOTHING",
    )
    .bind(posting_id)
    .bind(account_id)
    .bind(currency.code())
    .bind(period_start)
    .bind(period_end)
    .bind(total)
    .bind(gross)
    .bind(withholding_rate)
    .bind(withholding)
    .bind(net)
    .bind(movement_id)
    .bind(rounding_residue)
    .bind(rounding_attributed_to)
    .execute(&mut **tx)
    .await?;

    // TR-08: a fully withheld posting has no principal movement, but the
    // GL still owes the tax liability — it rides the stream on its own event.
    if res.rows_affected() == 1 && movement_id.is_none() && withholding > Decimal::ZERO {
        sqlx::query(
            "INSERT INTO event_outbox (event_id, tenant_key, account_id, currency, \
             event_type, schema_version, payload) \
             SELECT $1, p.tenant_key, a.id, $3, 'interest-withholding', $4, $5 \
             FROM accounts a JOIN products p ON p.id = a.product_id WHERE a.id = $2",
        )
        .bind(Uuid::now_v7())
        .bind(account_id)
        .bind(currency.code())
        .bind(outbox::SCHEMA_VERSION)
        .bind(serde_json::json!({
            "posting_id": posting_id.to_string(),
            "currency": currency.code(),
            "gross": gross.to_string(),
            "net": net.to_string(),
            "withholding_tax": withholding.to_string(),
            "period_end": period_end.to_string(),
        }))
        .execute(&mut **tx)
        .await?;
    }

    if res.rows_affected() == 0 {
        // Already posted: return the existing posting marked as a replay
        // (balance row lock guarantees no concurrent insertion in this tx).
        let existing = sqlx::query(
            "SELECT id, period_start, period_end, accrued_total, gross, withholding_rate, \
             withholding, net, movement_id FROM interest_postings \
             WHERE account_id = $1 AND currency = $2 AND period_end = $3",
        )
        .bind(account_id)
        .bind(currency.code())
        .bind(period_end)
        .fetch_one(&mut **tx)
        .await?;
        return Ok(Some(Posting {
            id: existing.try_get("id")?,
            account_id,
            currency,
            period_start: existing.try_get("period_start")?,
            period_end: existing.try_get("period_end")?,
            accrued_total: existing.try_get("accrued_total")?,
            gross: existing.try_get("gross")?,
            withholding_rate: existing.try_get("withholding_rate")?,
            withholding: existing.try_get("withholding")?,
            net: existing.try_get("net")?,
            movement_id: existing.try_get("movement_id")?,
            created: false,
        }));
    }

    // FR-901 / FR-610: reported and disclosed — the breakdown is recorded.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, 'interest_posting', $3, $4)",
    )
    .bind(actor)
    .bind(mode.audit_action)
    .bind(posting_id.to_string())
    .bind(serde_json::json!({
        "period_start": period_start.to_string(),
        "period_end": period_end.to_string(),
        "accrued_total": total.to_string(),
        "gross": gross.to_string(),
        "withholding_rate": withholding_rate.to_string(),
        "withholding": withholding.to_string(),
        "net": net.to_string(),
        "movement_id": movement_id.map(|m| m.to_string()),
    }))
    .execute(&mut **tx)
    .await?;

    Ok(Some(Posting {
        id: posting_id,
        account_id,
        currency,
        period_start,
        period_end,
        accrued_total: total,
        gross,
        withholding_rate,
        withholding,
        net,
        movement_id,
        created: true,
    }))
}

/// FR-608a: the advertised APY is derived from monthly capitalisation of
/// a daily accrual — Act/365 daily (DR-15), compounded monthly. Not the
/// nominal rate: for a constant balance the month with `d` days grows the
/// balance by (1 + r·d/365), and the APY is the product over the year.
pub fn advertised_apy(annual_rate: Decimal, year: i32) -> Decimal {
    let mut factor = Decimal::ONE;
    for month in 1..=12u32 {
        let days = Decimal::from(days_in_month(year, month));
        factor *= Decimal::ONE + annual_rate * days / Decimal::from(365u32);
    }
    factor - Decimal::ONE
}

// ---------------------------------------------------------------------------
// Corrections (US-403, FR-603/FR-613): explicit, auditable adjustments.
// The target record is never edited — history stands, the correction is a
// new record beside it.
// ---------------------------------------------------------------------------

pub struct RestateRequest {
    pub account_id: Uuid,
    pub currency: Currency,
    pub target_accrual_id: Uuid,
    /// Signed correction, unrounded (FR-603): added to the target
    /// accrual's figure and attributed to the accrual's business day.
    pub delta: Decimal,
    pub reason: String,
    pub actor: String,
}

pub struct ReversePostingRequest {
    pub posting_id: Uuid,
    pub value_date: NaiveDate,
    pub reason: String,
    pub actor: String,
}

#[derive(Debug)]
pub struct ReversalResult {
    pub adjustment_id: Uuid,
    pub movement_id: Uuid,
    pub amount: Decimal,
}

pub async fn restate_accrual(pool: &PgPool, req: RestateRequest) -> Result<Uuid> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a restatement must carry a reason — corrections are auditable by definition",
        ));
    }
    if req.delta == Decimal::ZERO {
        return Err(Error::validation(
            "a restatement must change something — a zero delta adjusts nothing",
        ));
    }

    // The target must exist and belong to this account and currency.
    let target = sqlx::query(
        "SELECT account_id, currency, accrual_date FROM interest_accruals WHERE id = $1",
    )
    .bind(req.target_accrual_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("accrual {}", req.target_accrual_id)))?;
    let t_account: Uuid = target.try_get("account_id")?;
    let t_currency: String = target.try_get("currency")?;
    if t_account != req.account_id || t_currency != req.currency.code() {
        return Err(Error::refused(
            "the accrual to restate belongs to a different account or currency",
        ));
    }
    // The correction is attributed to the accrual's business day.
    let effective_date: NaiveDate = target.try_get("accrual_date")?;

    let adjustment_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    // A restatement inside a month that has been capitalised would change
    // interest already paid: refuse until reverse_posting unwinds it.
    let capitalised: Vec<Uuid> = sqlx::query_scalar(
        "SELECT ip.id FROM interest_postings ip \
         WHERE ip.account_id = $1 AND ip.currency = $2 AND ip.period_end >= $3 \
           AND NOT EXISTS (SELECT 1 FROM interest_adjustments ia \
                           WHERE ia.kind = 'posting_reversal' AND ia.target_id = ip.id) \
         FOR UPDATE OF ip",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(effective_date)
    .fetch_all(&mut *tx)
    .await?;
    if !capitalised.is_empty() {
        return Err(Error::refused(
            "the accrual lies in an already-capitalised period; reverse the posting before \
             restating it (FR-613)",
        ));
    }
    sqlx::query(
        "INSERT INTO interest_adjustments (id, account_id, currency, kind, target_id, delta, \
         effective_date, reason, actor) \
         VALUES ($1, $2, $3, 'accrual_restatement', $4, $5, $6, $7, $8)",
    )
    .bind(adjustment_id)
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.target_accrual_id)
    .bind(req.delta)
    .bind(effective_date)
    .bind(req.reason.trim())
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'accrual_rested', 'interest_adjustment', $2, $3, $4)",
    )
    .bind(&req.actor)
    .bind(adjustment_id.to_string())
    .bind(serde_json::json!({
        "target_accrual_id": req.target_accrual_id.to_string(),
        "delta": req.delta.to_string(),
        "effective_date": effective_date.to_string(),
    }))
    .bind(req.reason.trim())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(adjustment_id)
}

/// FR-613: reverse a capitalisation posting through an auditable
/// adjustment. The posting and its movement are never edited — a new
/// movement pays the net back out and the reversal is recorded beside it.
/// The rail: one reversal per posting; a second would pay twice.
pub async fn reverse_posting(pool: &PgPool, req: ReversePostingRequest) -> Result<ReversalResult> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a reversal must carry a reason — corrections are auditable by definition",
        ));
    }

    let adjustment_id = Uuid::now_v7();
    let movement_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    let posting = sqlx::query(
        "SELECT account_id, currency, net, movement_id FROM interest_postings \
         WHERE id = $1 FOR UPDATE",
    )
    .bind(req.posting_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("posting {}", req.posting_id)))?;
    let account_id: Uuid = posting.try_get("account_id")?;
    let currency = Currency::parse(&posting.try_get::<String, _>("currency")?)?;
    let net: Decimal = posting.try_get("net")?;
    let orig_movement_id: Option<Uuid> = posting.try_get("movement_id")?;

    // WS 2.2: a posting that paid nothing net has nothing to reverse — a
    // clean refusal, never a CHECK (amount > 0) constraint violation.
    if net <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "this posting paid nothing net ({net}) — there is nothing to reverse"
        )));
    }

    let already: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM interest_adjustments \
         WHERE kind = 'posting_reversal' AND target_id = $1",
    )
    .bind(req.posting_id)
    .fetch_one(&mut *tx)
    .await?;
    if already > 0 {
        return Err(Error::refused(
            "this posting has already been reversed — a second reversal would pay twice",
        ));
    }

    // Pay back exactly what was paid in: a new debit movement.
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        movement_id,
        account_id,
        currency.code(),
        net,
        "debit",
        req.value_date,
        req.value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, counterpart_movement_id, \
         reference, initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'interest-reversal', $6, $7, $8, $9, $10, $11)",
    )
    .bind(movement_id)
    .bind(account_id)
    .bind(currency.code())
    .bind(net)
    .bind(req.value_date)
    .bind(req.reason.trim())
    .bind(orig_movement_id)
    .bind(format!("reversal of posting {}", req.posting_id))
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the reversal rides the stream — linked to the
    // posting it pays back.
    outbox::record(
        &mut *tx,
        movement_id,
        "interest-reversal",
        serde_json::json!({"reversed_posting_id": req.posting_id}),
    )
    .await?;

    sqlx::query(
        "INSERT INTO interest_adjustments (id, account_id, currency, kind, target_id, delta, \
         effective_date, reason, actor) \
         VALUES ($1, $2, $3, 'posting_reversal', $4, $5, $6, $7, $8)",
    )
    .bind(adjustment_id)
    .bind(account_id)
    .bind(currency.code())
    .bind(req.posting_id)
    .bind(-net)
    .bind(req.value_date)
    .bind(req.reason.trim())
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'interest_posting_reversed', 'interest_adjustment', $2, $3, $4)",
    )
    .bind(&req.actor)
    .bind(adjustment_id.to_string())
    .bind(serde_json::json!({
        "posting_id": req.posting_id.to_string(),
        "movement_id": movement_id.to_string(),
        "amount": net.to_string(),
    }))
    .bind(req.reason.trim())
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ReversalResult {
        adjustment_id,
        movement_id,
        amount: net,
    })
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_days_in_month_bounds_and_leap_years() {
        let year: i32 = kani::any();
        let month: u32 = kani::any();
        kani::assume((1900..=2200).contains(&year));
        kani::assume((1..=12).contains(&month));
        let days = days_in_month(year, month);
        assert!((28..=31).contains(&days));
        if month == 2 {
            let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            assert_eq!(days, if is_leap { 29 } else { 28 });
        }
    }

    #[kani::proof]
    fn verify_marginal_tier_base_non_negative_and_bounded() {
        let bal_minor: i64 = kani::any();
        let cap1_minor: i64 = kani::any();
        let r1_bps: i64 = kani::any();
        let r2_bps: i64 = kani::any();
        kani::assume((0..=1_000_000_00).contains(&bal_minor));
        kani::assume((0..=1_000_000_00).contains(&cap1_minor));
        kani::assume((0..=2_000).contains(&r1_bps));
        kani::assume((0..=2_000).contains(&r2_bps));

        let balance = Decimal::new(bal_minor, 2);
        let cap1 = Decimal::new(cap1_minor, 2);
        let r1 = Decimal::new(r1_bps, 4);
        let r2 = Decimal::new(r2_bps, 4);
        let bands = [(Some(cap1), r1), (None, r2)];

        let (base, _) = tier_base("marginal", &bands, balance).expect("valid marginal bands");
        let max_rate = if r1 > r2 { r1 } else { r2 };
        assert!(base >= Decimal::ZERO);
        assert!(base <= balance * max_rate);
    }
}
