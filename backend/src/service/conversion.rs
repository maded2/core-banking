//! Balance conversion (US-103, Epic 1).
//!
//! Realises: FR-205 (rate, timestamp, spread, rounding and both resulting
//! amounts disclosed *before* commitment), FR-207 (expired quotes refused
//! at execution with a defined, disclosed behaviour), FR-206/DR-16
//! (rounding to the currency minor unit, including zero-decimal JPY),
//! FR-217 (refusals distinguish "not convertible" from "insufficient
//! funds"), FR-901 (conversion audited).
//!
//! The rate *policy* (where the rate comes from, how spread is set) is
//! Q-09 — negotiable. What is not negotiable at this layer: every
//! disclosure component is recorded with the quote, execution moves
//! exactly what was disclosed, and an expired quote never executes.

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::{authority, balance, deposits, limits, outbox, tenancy, transfers};

pub struct QuoteRequest {
    pub account_id: Uuid,
    pub from_currency: Currency,
    pub to_currency: Currency,
    pub amount_from: Decimal,
    /// Quote validity window in seconds (FR-207).
    pub ttl_seconds: i64,
    /// Spread disclosure component (FR-205).
    pub spread: Decimal,
    pub actor: String,
}

/// A conversion quote: everything the customer must see *before* committing
/// (FR-205).
#[derive(Debug)]
pub struct Quote {
    pub id: Uuid,
    pub from_currency: Currency,
    pub to_currency: Currency,
    pub amount_from: Decimal,
    pub rate: Decimal,
    pub spread: Decimal,
    pub amount_to: Decimal,
    pub quoted_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub struct ExecuteRequest {
    pub quote_id: Uuid,
    /// FR-411 / TR-14: the command's idempotency key, scoped to the
    /// quote account's tenant — a replay returns the original outcome.
    pub idempotency_key: String,
    pub actor: String,
}

#[derive(Debug)]
pub struct ConversionResult {
    pub debit_movement_id: Uuid,
    pub credit_movement_id: Uuid,
    pub amount_from: Decimal,
    pub amount_to: Decimal,
    /// True when this call was a resubmission returning the original
    /// outcome (FR-411 / TR-14).
    pub duplicated: bool,
}

/// R10: set (or update) a tenant's FX pricing bounds, audited, in one tx.
pub async fn set_fx_pricing_policy(
    pool: &PgPool,
    tenant_key: &str,
    min_spread: Decimal,
    max_ttl_seconds: i64,
    actor: &str,
) -> Result<()> {
    if min_spread < Decimal::ZERO {
        return Err(Error::validation("min_spread must not be negative (R10)"));
    }
    if max_ttl_seconds <= 0 {
        return Err(Error::validation("max_ttl_seconds must be positive (R10)"));
    }
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    tenancy::require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query(
        "INSERT INTO fx_pricing_policies (tenant_key, min_spread, max_ttl_seconds, actor, updated_at) \
         VALUES ($1, $2, $3, $4, now()) \
         ON CONFLICT (tenant_key) DO UPDATE \
         SET min_spread = $2, max_ttl_seconds = $3, actor = $4, updated_at = now()",
    )
    .bind(tenant_key)
    .bind(min_spread)
    .bind(max_ttl_seconds)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    crate::service::audit::record(
        &mut *tx,
        actor,
        "fx_pricing_policy_set",
        "fx_pricing_policy",
        tenant_key,
        None,
        Some(tenant_key),
        serde_json::json!({
            "min_spread": min_spread.to_string(),
            "max_ttl_seconds": max_ttl_seconds,
        }),
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// M-4: safe global ceiling for quote validity when a tenant has not yet
/// configured an explicit row in `fx_pricing_policies`.
pub const MAX_DEFAULT_FX_QUOTE_TTL_SECS: i64 = 3600;

/// R10 / M-4: apply the tenant's FX pricing bounds when a policy row exists,
/// or enforce a safe global default ceiling on quote TTL when absent.
async fn enforce_fx_policy(
    pool: &PgPool,
    tenant_key: &str,
    spread: Decimal,
    ttl_seconds: i64,
) -> Result<()> {
    let row: Option<(Decimal, i64)> = sqlx::query_as(
        "SELECT min_spread, max_ttl_seconds FROM fx_pricing_policies WHERE tenant_key = $1",
    )
    .bind(tenant_key)
    .fetch_optional(pool)
    .await?;
    if let Some((min_spread, max_ttl)) = row {
        if spread < min_spread {
            return Err(Error::refused(format!(
                "the requested conversion spread {spread} is below the tenant minimum {min_spread} — \
                 a quote cannot be priced below the configured margin"
            )));
        }
        if ttl_seconds > max_ttl {
            return Err(Error::refused(format!(
                "the requested quote validity {ttl_seconds}s exceeds the tenant maximum {max_ttl}s"
            )));
        }
    } else if ttl_seconds > MAX_DEFAULT_FX_QUOTE_TTL_SECS {
        return Err(Error::refused(format!(
            "the requested quote validity {ttl_seconds}s exceeds the default maximum {MAX_DEFAULT_FX_QUOTE_TTL_SECS}s — \
             configure an fx_pricing_policies row to override"
        )));
    }
    Ok(())
}

/// Quote a conversion: disclose everything (FR-205), commit nothing.
/// Refusals distinguish "not convertible" from "insufficient funds"
/// (FR-217) — different reasons, never one generic error.
pub async fn quote_conversion(pool: &PgPool, req: QuoteRequest) -> Result<Quote> {
    if req.amount_from <= Decimal::ZERO {
        return Err(Error::validation("conversion amount must be positive"));
    }
    Money::new(req.amount_from, req.from_currency)?;
    if req.ttl_seconds <= 0 {
        return Err(Error::validation("quote ttl_seconds must be positive"));
    }
    if req.spread < Decimal::ZERO {
        return Err(Error::validation("conversion spread cannot be negative"));
    }
    let tenant = tenancy::require_active_account_tenant(pool, req.account_id).await?;
    enforce_fx_policy(pool, &tenant, req.spread, req.ttl_seconds).await?;
    // FR-217: "not convertible" — no rate exists for this pair.
    let rate = sqlx::query_scalar::<_, Decimal>(
        "SELECT rate FROM fx_rates WHERE tenant_key = $1 AND from_ccy = $2 AND to_ccy = $3",
    )
    .bind(&tenant)
    .bind(req.from_currency.code())
    .bind(req.to_currency.code())
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "{} is not convertible to {}: no conversion rate is available for this pair",
            req.from_currency, req.to_currency
        ))
    })?;

    // FR-217: "insufficient funds" — distinct reason, distinct message.
    let view = deposits::balance_view(pool, req.account_id, req.from_currency).await?;
    if req.amount_from > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            req.from_currency, view.available, req.amount_from
        )));
    }

    let effective = rate - req.spread;
    if effective <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "conversion is not available: rate {rate} minus spread {} leaves no positive value",
            req.spread
        )));
    }

    // FR-206 / DR-16: rounding to the target currency's minor unit —
    // zero-decimal JPY included.
    let amount_to = (req.amount_from * effective).round_dp(req.to_currency.exponent());
    if amount_to <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "conversion amount {} {} rounds to zero {} — amount is too small to convert",
            req.amount_from, req.from_currency, req.to_currency
        )));
    }

    let id = Uuid::now_v7();
    let quoted_at = Utc::now();
    let expires_at = quoted_at + Duration::seconds(req.ttl_seconds);

    // Persist the quote so execution can be checked against exactly what
    // the customer saw (FR-205, FR-207).
    sqlx::query(
        "INSERT INTO fx_quotes (id, account_id, from_ccy, to_ccy, amount_from, \
         rate, spread, amount_to, quoted_at, expires_at, status, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'open', $11)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.from_currency.code())
    .bind(req.to_currency.code())
    .bind(req.amount_from)
    .bind(rate)
    .bind(req.spread)
    .bind(amount_to)
    .bind(quoted_at)
    .bind(expires_at)
    .bind(&req.actor)
    .execute(pool)
    .await?;

    Ok(Quote {
        id,
        from_currency: req.from_currency,
        to_currency: req.to_currency,
        amount_from: req.amount_from,
        rate,
        spread: req.spread,
        amount_to,
        quoted_at,
        expires_at,
    })
}

/// Parse a stored conversion outcome into the public result. Used by both
/// the fast replay check and the in-transaction replay after the idempotency
/// lock (WS / R1).
fn parse_stored_conversion(stored: &serde_json::Value) -> Result<ConversionResult> {
    let malformed =
        |field: &str| Error::validation(format!("stored conversion result is malformed: {field}"));
    let parse_uuid = |field: &str| {
        stored[field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| malformed(field))
    };
    let parse_amount = |field: &str| {
        stored[field]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| malformed(field))
    };
    Ok(ConversionResult {
        debit_movement_id: parse_uuid("debit_movement_id")?,
        credit_movement_id: parse_uuid("credit_movement_id")?,
        amount_from: parse_amount("amount_from")?,
        amount_to: parse_amount("amount_to")?,
        duplicated: true,
    })
}

/// Execute a quote. FR-207: an expired quote is refused with a disclosed
/// reason and moves nothing. FR-205: the money moves exactly as disclosed.
#[tracing::instrument(skip(pool, req), fields(quote_id = %req.quote_id, idempotency_key = %req.idempotency_key))]
pub async fn execute_conversion(pool: &PgPool, req: ExecuteRequest) -> Result<ConversionResult> {
    let row = sqlx::query(
        "SELECT account_id, credit_account, from_ccy, to_ccy, amount_from, rate, spread, \
         amount_to, expires_at, status FROM fx_quotes WHERE id = $1",
    )
    .bind(req.quote_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("quote {}", req.quote_id)))?;

    let account_id: Uuid = row.try_get("account_id")?;
    let credit_account: Option<Uuid> = row.try_get("credit_account")?;
    if credit_account.is_some() {
        return Err(Error::refused(
            "this quote is for a cross-currency transfer and cannot be executed as a single-account conversion",
        ));
    }
    let from_currency = Currency::parse(&row.try_get::<String, _>("from_ccy")?)?;
    let to_currency = Currency::parse(&row.try_get::<String, _>("to_ccy")?)?;
    let amount_from: Decimal = row.try_get("amount_from")?;
    let amount_to: Decimal = row.try_get("amount_to")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let status: String = row.try_get("status")?;

    // H-4: validate account_id and request_hash on conversion replay.
    let request_hash = format!("conversion|{}|{}", req.quote_id, account_id);
    let tenant = tenancy::require_active_account_tenant(pool, account_id).await?;
    if let Some(stored) = tenancy::operation_result(pool, &tenant, &req.idempotency_key).await? {
        if let Some(acct) = stored["account_id"].as_str()
            && acct != account_id.to_string()
        {
            return Err(Error::refused(
                "this idempotency key was used for a different account (TR-14)",
            ));
        }
        if let Some(h) = stored["request_hash"].as_str()
            && h != request_hash
        {
            return Err(Error::refused(
                "this idempotency key was used for a different conversion quote (TR-14)",
            ));
        }
        return parse_stored_conversion(&stored);
    }

    if status != "open" {
        return Err(Error::refused(format!(
            "quote {} is {status}; it can no longer be executed",
            req.quote_id
        )));
    }

    // FR-207: the quote is no longer valid at execution — defined and
    // disclosed behaviour: refuse, mark expired, move nothing.
    if Utc::now() > expires_at {
        sqlx::query("UPDATE fx_quotes SET status = 'expired' WHERE id = $1 AND status = 'open'")
            .bind(req.quote_id)
            .execute(pool)
            .await?;
        return Err(Error::refused(format!(
            "the conversion quote expired at {expires_at} and is no longer valid; \
             request a new quote to convert at the current rate"
        )));
    }

    let today = Utc::now().date_naive();
    // FR-107 / FR-104 / FR-105: lifecycle and initiate mandate at execution.
    authority::require_initiate(
        pool,
        account_id,
        &req.actor,
        from_currency.code(),
        amount_from,
        today,
    )
    .await?;

    // WS 2.4 / FR-106: joint-account operating instructions gate the
    // conversion at the moment of execution — the approval rail covers
    // transfers, so a conversion refuses directly.
    let instructions: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(pool)
            .await?;
    if instructions.as_deref() == Some("all") {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a conversion cannot move directly (FR-106)",
        ));
    }

    // WS 2.4 / FR-204: the account's product must offer the target currency —
    // the credit lands where it is offered.
    let eligible: Vec<String> = sqlx::query_scalar(
        "SELECT p.eligible_currencies FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    if !eligible.iter().any(|c| c == to_currency.code()) {
        return Err(Error::refused(format!(
            "{} is not offered by this account's product; accepted currencies: {}",
            to_currency,
            eligible.join(", ")
        )));
    }

    // Re-check funds at execution — the balance may have moved since the
    // quote was issued.
    let view = deposits::balance_view(pool, account_id, from_currency).await?;
    if amount_from > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            from_currency, view.available, amount_from
        )));
    }

    // WS 2.4 / FR-803: the conversion's debit side is an outflow like any
    // other — the customer's limits apply. Fast path here; the
    // authoritative re-check runs in the transaction under the owner lock.
    let outflow_customer = limits::legal_owner(pool, account_id).await?;
    if let Some(customer) = outflow_customer {
        limits::check_outflow(pool, customer, from_currency, amount_from, today, &tenant).await?;
    }

    let debit_id = Uuid::now_v7();
    let credit_id = Uuid::now_v7();

    let mut tx = crate::db::begin_tenant_tx(pool, &tenant).await?;

    // WS / R1: serialize concurrent executions sharing one idempotency key
    // before claiming the quote. The loser replays the stored outcome
    // instead of failing on an already-executed quote.
    tenancy::lock_idempotency_key(&mut *tx, &tenant, &req.idempotency_key).await?;
    if let Some(stored) = tenancy::operation_result(&mut *tx, &tenant, &req.idempotency_key).await?
    {
        tx.rollback().await?;
        if let Some(acct) = stored["account_id"].as_str()
            && acct != account_id.to_string()
        {
            return Err(Error::refused(
                "this idempotency key was used for a different account (TR-14)",
            ));
        }
        if let Some(h) = stored["request_hash"].as_str()
            && h != request_hash
        {
            return Err(Error::refused(
                "this idempotency key was used for a different conversion quote (TR-14)",
            ));
        }
        return parse_stored_conversion(&stored);
    }

    // WS 2.3 / H-5: atomic quote claim including expiry check — only one
    // executor can flip an unexpired 'open' quote to 'executed'.
    let claimed = sqlx::query(
        "UPDATE fx_quotes SET status = 'executed' \
         WHERE id = $1 AND status = 'open' AND expires_at >= now()",
    )
    .bind(req.quote_id)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        let current: String = sqlx::query_scalar("SELECT status FROM fx_quotes WHERE id = $1")
            .bind(req.quote_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(Error::refused(format!(
            "quote {} is {current}; it can no longer be executed",
            req.quote_id
        )));
    }

    // WS 2.6 (TR-08): the quote's disclosed rate and spread ride with
    // the legs — the GL derives its FX position from the event, not a join.
    let (rate, spread): (Decimal, Decimal) =
        sqlx::query_as("SELECT rate, spread FROM fx_quotes WHERE id = $1")
            .bind(req.quote_id)
            .fetch_one(&mut *tx)
            .await?;

    // WS 2.3 / M-1: lock account FOR SHARE and re-verify lifecycle and
    // operating instructions inside the transaction.
    let acct_row =
        sqlx::query("SELECT status, operating_instructions FROM accounts WHERE id = $1 FOR SHARE")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("account {account_id}")))?;
    let acct_status: String = acct_row.try_get("status")?;
    authority::check_lifecycle(&acct_status, authority::Operation::Outbound, "account")?;
    let acct_instr: String = acct_row.try_get("operating_instructions")?;
    if acct_instr == "all" {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a conversion cannot move directly (FR-106)",
        ));
    }

    // WS 2.3: the funds re-check is authoritative under the row lock — the
    // balance may have moved since the pool-level check above.
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(account_id)
    .bind(from_currency.code())
    .fetch_optional(&mut *tx)
    .await?;
    let figs = balance::compute_balance_snapshot(&mut *tx, account_id, from_currency, None).await?;
    if amount_from > figs.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            from_currency, figs.available, amount_from
        )));
    }

    // WS 2.3 / FR-803: owner-scoped serialisation — concurrent outflows for
    // the same customer re-read committed daily_out usage instead of
    // racing on it. Lock order is the quote row, then the balance row, then
    // the owner rows — consistently ordered, so deadlocks stay impossible.
    if let Some(customer) = outflow_customer {
        limits::lock_owner_rows(&mut tx, customer).await?;
        limits::recheck_outflow(
            &mut tx,
            customer,
            &tenant,
            from_currency,
            amount_from,
            today,
        )
        .await?;
    }

    // WS 2.4 / DR-04: the landing balance exists before the credit lands.
    sqlx::query(
        "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
         VALUES ($1, $2, 'auto_created', $3, $4) \
         ON CONFLICT (account_id, currency) DO NOTHING",
    )
    .bind(account_id)
    .bind(to_currency.code())
    .bind(today)
    .bind(crate::service::accounts::market_marker(to_currency))
    .execute(&mut *tx)
    .await?;

    // One atomic conversion: debit and credit move together, exactly the
    // amounts disclosed in the quote (FR-205).
    let (debit_seq, debit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        debit_id,
        account_id,
        from_currency.code(),
        amount_from,
        "debit",
        today,
        today,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'conversion', $6, $7, $8, $9, $10)",
    )
    .bind(debit_id)
    .bind(account_id)
    .bind(from_currency.code())
    .bind(amount_from)
    .bind(today)
    .bind(credit_id)
    .bind(req.quote_id.to_string())
    .bind(&req.actor)
    .bind(debit_seq)
    .bind(debit_mac)
    .execute(&mut *tx)
    .await?;

    let (credit_seq, credit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        credit_id,
        account_id,
        to_currency.code(),
        amount_to,
        "credit",
        today,
        today,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'conversion', $6, $7, $8, $9, $10)",
    )
    .bind(credit_id)
    .bind(account_id)
    .bind(to_currency.code())
    .bind(amount_to)
    .bind(today)
    .bind(debit_id)
    .bind(req.quote_id.to_string())
    .bind(&req.actor)
    .bind(credit_seq)
    .bind(credit_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): both legs ride the stream with the quote's
    // disclosure — linked to each other for double-entry derivation.
    outbox::record(
        &mut *tx,
        debit_id,
        "conversion",
        serde_json::json!({
            "fx_quote_id": req.quote_id.to_string(),
            "rate": rate.to_string(),
            "spread": spread.to_string(),
            "counterpart_movement_id": credit_id,
        }),
    )
    .await?;
    outbox::record(
        &mut *tx,
        credit_id,
        "conversion",
        serde_json::json!({
            "fx_quote_id": req.quote_id.to_string(),
            "rate": rate.to_string(),
            "spread": spread.to_string(),
            "counterpart_movement_id": debit_id,
        }),
    )
    .await?;

    // FR-901: who converted, what, when.
    crate::service::audit::record(
        &mut *tx,
        &req.actor,
        "conversion_executed",
        "movement",
        &debit_id.to_string(),
        Some(account_id),
        Some(&tenant),
        serde_json::json!({
            "quote_id": req.quote_id.to_string(),
            "from": {"currency": from_currency.code(), "amount": amount_from.to_string()},
            "to": {"currency": to_currency.code(), "amount": amount_to.to_string()},
        }),
        None,
    )
    .await?;

    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key, in the same transaction as the claim, the legs and
    // the record — a committed conversion can never be replayed.
    tenancy::record_operation(
        &mut *tx,
        &tenant,
        &req.idempotency_key,
        "conversion",
        serde_json::json!({
            "debit_movement_id": debit_id.to_string(),
            "credit_movement_id": credit_id.to_string(),
            "amount_from": amount_from.to_string(),
            "amount_to": amount_to.to_string(),
            "account_id": account_id.to_string(),
            "request_hash": request_hash,
        }),
    )
    .await?;

    tx.commit().await?;

    Ok(ConversionResult {
        debit_movement_id: debit_id,
        credit_movement_id: credit_id,
        amount_from,
        amount_to,
        duplicated: false,
    })
}

// ---------------------------------------------------------------------------
// Cross-currency own-account transfers (US-302, FR-504 → FR-205/206/207)
// ---------------------------------------------------------------------------

pub struct CrossCurrencyTransferRequest {
    pub from_account: Uuid,
    pub to_account: Uuid,
    pub from_currency: Currency,
    pub to_currency: Currency,
    pub amount_from: Decimal,
    pub ttl_seconds: i64,
    pub spread: Decimal,
    pub actor: String,
}

#[derive(Debug)]
pub struct CrossCurrencyQuote {
    pub quote_id: Uuid,
    pub rate: Decimal,
    pub spread: Decimal,
    pub amount_from: Decimal,
    pub amount_to: Decimal,
    pub quoted_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct CrossCurrencyTransferResult {
    pub debit_movement_id: Uuid,
    pub credit_movement_id: Uuid,
    pub amount_from: Decimal,
    pub amount_to: Decimal,
}

pub async fn quote_cross_currency_transfer(
    pool: &PgPool,
    req: CrossCurrencyTransferRequest,
) -> Result<CrossCurrencyQuote> {
    if req.amount_from <= Decimal::ZERO {
        return Err(Error::validation("conversion amount must be positive"));
    }
    Money::new(req.amount_from, req.from_currency)?;
    if req.ttl_seconds <= 0 {
        return Err(Error::validation("quote ttl_seconds must be positive"));
    }
    if req.spread < Decimal::ZERO {
        return Err(Error::validation("conversion spread cannot be negative"));
    }
    let from_tenant = tenancy::require_active_account_tenant(pool, req.from_account).await?;
    enforce_fx_policy(pool, &from_tenant, req.spread, req.ttl_seconds).await?;
    let to_tenant = tenancy::require_active_account_tenant(pool, req.to_account).await?;
    if from_tenant != to_tenant {
        return Err(Error::refused(
            "cross-tenant cross-currency transfers are not permitted (FR-1008)",
        ));
    }
    // FR-504: cross-currency transfers are own-account only.
    if transfers::classify_ownership(pool, req.from_account, req.to_account, Utc::now()).await?
        != transfers::OwnershipClass::SameOwner
    {
        return Err(Error::refused(
            "cross-currency transfers are permitted only between own accounts with the same legal owner (FR-504)",
        ));
    }
    // FR-217 style: "not convertible" — no rate exists for this pair.
    let rate = sqlx::query_scalar::<_, Decimal>(
        "SELECT rate FROM fx_rates WHERE tenant_key = $1 AND from_ccy = $2 AND to_ccy = $3",
    )
    .bind(&from_tenant)
    .bind(req.from_currency.code())
    .bind(req.to_currency.code())
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "{} is not convertible to {}: no conversion rate is available for this pair",
            req.from_currency, req.to_currency
        ))
    })?;

    // "Insufficient funds" — a distinct reason (FR-217).
    let view = deposits::balance_view(pool, req.from_account, req.from_currency).await?;
    if req.amount_from > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            req.from_currency, view.available, req.amount_from
        )));
    }

    let effective = rate - req.spread;
    if effective <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "conversion is not available: rate {rate} minus spread {} leaves no positive value",
            req.spread
        )));
    }

    // FR-206 / DR-16: rounding to the target currency's minor unit.
    let amount_to = (req.amount_from * effective).round_dp(req.to_currency.exponent());
    if amount_to <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "conversion amount {} {} rounds to zero {} — amount is too small to convert",
            req.amount_from, req.from_currency, req.to_currency
        )));
    }

    let quote_id = Uuid::now_v7();
    let quoted_at = Utc::now();
    let expires_at = quoted_at + Duration::seconds(req.ttl_seconds);

    sqlx::query(
        "INSERT INTO fx_quotes (id, account_id, credit_account, from_ccy, to_ccy, \
         amount_from, rate, spread, amount_to, quoted_at, expires_at, status, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'open', $12)",
    )
    .bind(quote_id)
    .bind(req.from_account)
    .bind(req.to_account)
    .bind(req.from_currency.code())
    .bind(req.to_currency.code())
    .bind(req.amount_from)
    .bind(rate)
    .bind(req.spread)
    .bind(amount_to)
    .bind(quoted_at)
    .bind(expires_at)
    .bind(&req.actor)
    .execute(pool)
    .await?;

    Ok(CrossCurrencyQuote {
        quote_id,
        rate,
        spread: req.spread,
        amount_from: req.amount_from,
        amount_to,
        quoted_at,
        expires_at,
    })
}

pub async fn execute_cross_currency_transfer(
    pool: &PgPool,
    quote_id: Uuid,
    actor: &str,
) -> Result<CrossCurrencyTransferResult> {
    let row = sqlx::query(
        "SELECT account_id, credit_account, from_ccy, to_ccy, amount_from, amount_to, \
         expires_at, status FROM fx_quotes WHERE id = $1",
    )
    .bind(quote_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("quote {quote_id}")))?;

    let from_account: Uuid = row.try_get("account_id")?;
    let to_account: Uuid = row
        .try_get::<Option<Uuid>, _>("credit_account")?
        .ok_or_else(|| Error::validation("quote has no destination account"))?;
    let from_currency = Currency::parse(&row.try_get::<String, _>("from_ccy")?)?;
    let to_currency = Currency::parse(&row.try_get::<String, _>("to_ccy")?)?;
    let amount_from: Decimal = row.try_get("amount_from")?;
    let amount_to: Decimal = row.try_get("amount_to")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let status: String = row.try_get("status")?;

    let from_tenant = tenancy::require_active_account_tenant(pool, from_account).await?;
    let to_tenant = tenancy::require_active_account_tenant(pool, to_account).await?;
    if from_tenant != to_tenant {
        return Err(Error::refused(
            "cross-tenant cross-currency transfers are not permitted (FR-1008)",
        ));
    }

    if status != "open" {
        return Err(Error::refused(format!(
            "quote {quote_id} is {status}; it can no longer be executed"
        )));
    }

    // FR-207: an expired quote is refused, marked, and moves nothing.
    if Utc::now() > expires_at {
        sqlx::query("UPDATE fx_quotes SET status = 'expired' WHERE id = $1 AND status = 'open'")
            .bind(quote_id)
            .execute(pool)
            .await?;
        return Err(Error::refused(format!(
            "the conversion quote expired at {expires_at} and is no longer valid; \
             request a new quote to transfer at the current rate"
        )));
    }

    let today = Utc::now().date_naive();
    // FR-107 / FR-104 / FR-105: lifecycle and initiate mandate at execution.
    authority::require_initiate(
        pool,
        from_account,
        actor,
        from_currency.code(),
        amount_from,
        today,
    )
    .await?;
    authority::require_lifecycle(
        pool,
        to_account,
        authority::Operation::Inbound,
        "destination account",
    )
    .await?;

    // FR-504: cross-currency transfers are own-account only.
    if transfers::classify_ownership(pool, from_account, to_account, Utc::now()).await?
        != transfers::OwnershipClass::SameOwner
    {
        return Err(Error::refused(
            "cross-currency transfers are permitted only between own accounts with the same legal owner (FR-504)",
        ));
    }

    // WS 2.4 / FR-106: joint-account operating instructions gate the
    // cross-currency transfer at the moment of execution — the approval
    // rail covers plain transfers, so this refuses directly.
    let instructions: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(from_account)
            .fetch_optional(pool)
            .await?;
    if instructions.as_deref() == Some("all") {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a cross-currency transfer cannot move directly (FR-106)",
        ));
    }

    // WS 2.4 / TR-17: a cross-currency transfer never crosses tenant
    // boundaries — the accounts' products place them in their tenants.
    let from_tenant = tenancy::require_active_account_tenant(pool, from_account).await?;
    let to_tenant = tenancy::require_active_account_tenant(pool, to_account).await?;
    if to_tenant != from_tenant {
        return Err(Error::refused(format!(
            "a cross-currency transfer cannot cross tenants ({from_tenant} → {to_tenant}) — \
             the source and destination accounts live in different tenants (TR-17)"
        )));
    }

    // WS 2.4 / FR-204: money never lands where it is not offered — the
    // destination product must offer the target currency.
    let dest_eligible: Vec<String> = sqlx::query_scalar(
        "SELECT p.eligible_currencies FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(to_account)
    .fetch_one(pool)
    .await?;
    if !dest_eligible.iter().any(|c| c == to_currency.code()) {
        return Err(Error::refused(format!(
            "{} is not offered by the destination account's product; accepted \
             currencies: {}",
            to_currency,
            dest_eligible.join(", ")
        )));
    }

    // Re-check funds at execution — the balance may have moved since the
    // quote was issued.
    let view = deposits::balance_view(pool, from_account, from_currency).await?;
    if amount_from > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            from_currency, view.available, amount_from
        )));
    }

    // WS 2.4 / FR-803: the debit side is an outflow like any other — the
    // customer's limits apply. Fast path here; the authoritative re-check
    // runs in the transaction under the owner lock.
    let outflow_customer = limits::legal_owner(pool, from_account).await?;
    if let Some(customer) = outflow_customer {
        limits::check_outflow(
            pool,
            customer,
            from_currency,
            amount_from,
            today,
            &from_tenant,
        )
        .await?;
    }

    let debit_id = Uuid::now_v7();
    let credit_id = Uuid::now_v7();

    let mut tx = crate::db::begin_tenant_tx(pool, &from_tenant).await?;

    // WS 2.3 / H-5: atomic quote claim including expiry check.
    let claimed = sqlx::query(
        "UPDATE fx_quotes SET status = 'executed' \
         WHERE id = $1 AND status = 'open' AND expires_at >= now()",
    )
    .bind(quote_id)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        let current: String = sqlx::query_scalar("SELECT status FROM fx_quotes WHERE id = $1")
            .bind(quote_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(Error::refused(format!(
            "quote {quote_id} is {current}; it can no longer be executed"
        )));
    }

    // WS 2.6 (TR-08): the quote's disclosed rate and spread ride with
    // the legs — the GL derives its FX position from the event, not a join.
    let (rate, spread): (Decimal, Decimal) =
        sqlx::query_as("SELECT rate, spread FROM fx_quotes WHERE id = $1")
            .bind(quote_id)
            .fetch_one(&mut *tx)
            .await?;

    // WS 2.3 / M-1: lock source account FOR SHARE and re-verify lifecycle and
    // operating instructions inside the transaction.
    let acct_row =
        sqlx::query("SELECT status, operating_instructions FROM accounts WHERE id = $1 FOR SHARE")
            .bind(from_account)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("account {from_account}")))?;
    let acct_status: String = acct_row.try_get("status")?;
    authority::check_lifecycle(&acct_status, authority::Operation::Outbound, "account")?;
    let acct_instr: String = acct_row.try_get("operating_instructions")?;
    if acct_instr == "all" {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a cross-currency transfer cannot move directly (FR-106)",
        ));
    }

    // WS 2.3: the funds re-check is authoritative under the row lock — the
    // balance may have moved since the pool-level check above.
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(from_account)
    .bind(from_currency.code())
    .fetch_optional(&mut *tx)
    .await?;
    let figs =
        balance::compute_balance_snapshot(&mut *tx, from_account, from_currency, None).await?;
    if amount_from > figs.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            from_currency, figs.available, amount_from
        )));
    }

    // WS 2.3 / FR-803: owner-scoped serialisation — concurrent outflows for
    // the same customer re-read committed daily_out usage instead of
    // racing on it. Lock order is the quote row, then the balance row, then
    // the owner rows — consistently ordered, so deadlocks stay impossible.
    if let Some(customer) = outflow_customer {
        limits::lock_owner_rows(&mut tx, customer).await?;
        limits::recheck_outflow(
            &mut tx,
            customer,
            &from_tenant,
            from_currency,
            amount_from,
            today,
        )
        .await?;
    }

    // WS 2.4 / DR-04: the landing balance exists before the credit lands.
    sqlx::query(
        "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
         VALUES ($1, $2, 'auto_created', $3, $4) \
         ON CONFLICT (account_id, currency) DO NOTHING",
    )
    .bind(to_account)
    .bind(to_currency.code())
    .bind(today)
    .bind(crate::service::accounts::market_marker(to_currency))
    .execute(&mut *tx)
    .await?;

    // FR-504 / FR-505: one atomic movement pair across the two accounts,
    // exactly the amounts disclosed in the quote (FR-205).
    let (debit_seq, debit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        debit_id,
        from_account,
        from_currency.code(),
        amount_from,
        "debit",
        today,
        today,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'cross-currency-transfer', $6, $7, $8, $9, $10)",
    )
    .bind(debit_id)
    .bind(from_account)
    .bind(from_currency.code())
    .bind(amount_from)
    .bind(today)
    .bind(credit_id)
    .bind(quote_id.to_string())
    .bind(actor)
    .bind(debit_seq)
    .bind(debit_mac)
    .execute(&mut *tx)
    .await?;

    let (credit_seq, credit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        credit_id,
        to_account,
        to_currency.code(),
        amount_to,
        "credit",
        today,
        today,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, counterpart_movement_id, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'cross-currency-transfer', $6, $7, $8, $9, $10)",
    )
    .bind(credit_id)
    .bind(to_account)
    .bind(to_currency.code())
    .bind(amount_to)
    .bind(today)
    .bind(debit_id)
    .bind(quote_id.to_string())
    .bind(actor)
    .bind(credit_seq)
    .bind(credit_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): both legs ride the stream with the quote's
    // disclosure — linked to each other for double-entry derivation.
    outbox::record(
        &mut *tx,
        debit_id,
        "cross-currency-transfer",
        serde_json::json!({
            "fx_quote_id": quote_id.to_string(),
            "rate": rate.to_string(),
            "spread": spread.to_string(),
            "counterpart_movement_id": credit_id,
        }),
    )
    .await?;
    outbox::record(
        &mut *tx,
        credit_id,
        "cross-currency-transfer",
        serde_json::json!({
            "fx_quote_id": quote_id.to_string(),
            "rate": rate.to_string(),
            "spread": spread.to_string(),
            "counterpart_movement_id": debit_id,
        }),
    )
    .await?;

    // FR-901: who transferred, what, when.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'cross_currency_transfer_executed', 'movement', $2, $3)",
    )
    .bind(actor)
    .bind(debit_id.to_string())
    .bind(serde_json::json!({
        "quote_id": quote_id.to_string(),
        "from_account": from_account.to_string(),
        "to_account": to_account.to_string(),
        "from": {"currency": from_currency.code(), "amount": amount_from.to_string()},
        "to": {"currency": to_currency.code(), "amount": amount_to.to_string()},
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(CrossCurrencyTransferResult {
        debit_movement_id: debit_id,
        credit_movement_id: credit_id,
        amount_from,
        amount_to,
    })
}
