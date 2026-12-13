//! Deposits — money in (US-002, Epic 0).
//!
//! Realises: FR-301 (channel/counterparty/value date), FR-302 (received /
//! cleared / available / held), FR-303 + FR-211 (reversal beyond available
//! balance disclosed as debt), FR-304 (holds with reason), FR-307 (refusal
//! with reason), FR-308 (source of funds), FR-901 (audit), BR-02
//! (movements reconcile to booked).
//!
//! Append-only (TR-13, FR-902): a reversal is a *new* linked debit
//! movement; the original is never edited. Status transitions
//! (received → cleared → held) are lifecycle events the database permits;
//! money-bearing fields are frozen.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::authority;
use crate::service::balance;
use crate::service::fraud;
use crate::service::outbox;
use crate::service::tenancy;
use crate::model::{Direction, Movement, MovementStatus};
use crate::money::{Currency, Money};

pub struct DepositRequest {
    pub account_id: Uuid,
    pub money: Money,
    pub channel: String,
    pub counterparty: Option<String>,
    pub value_date: NaiveDate,
    pub booking_date: NaiveDate,
    pub source_of_funds: Option<String>,
    /// FR-411 / TR-14: the command's idempotency key, scoped to the
    /// account's tenant — a replay returns the original movement.
    pub idempotency_key: String,
    pub actor: String,
}

pub struct ReverseRequest {
    pub movement_id: Uuid,
    /// Amount to reverse — may differ from the original (FR-303: the
    /// reversal can exceed what is available).
    pub amount: Money,
    pub reason: String,
    pub value_date: NaiveDate,
    pub actor: String,
}

/// What the customer can distinguish (FR-302, FR-701): booked includes everything
/// that counts; available is spendable now; held, pending credits and pending
/// debits are excluded. (Accrued-not-posted arrives with interest, Epic 4.)
#[derive(Debug)]
pub struct BalanceView {
    pub currency: Currency,
    pub booked: Decimal,
    pub available: Decimal,
    pub held: Decimal,
    pub pending: Decimal,
    /// FR-701: pending debits — money committed out but not yet final.
    pub pending_debits: Decimal,
    /// FR-211 / FR-303: a transient negative balance is disclosed as a debt.
    pub negative_debt: Option<String>,
}

pub(crate) fn fetch_movement(row: &sqlx::postgres::PgRow) -> Result<Movement> {
    Ok(Movement {
        id: row.try_get("id")?,
        account_id: row.try_get("account_id")?,
        currency: Currency::parse(&row.try_get::<String, _>("currency")?)?,
        amount: row.try_get("amount")?,
        direction: Direction::parse(&row.try_get::<String, _>("direction")?)
            .ok_or_else(|| Error::validation("unknown movement direction"))?,
        value_date: row.try_get("value_date")?,
        booking_date: row.try_get("booking_date")?,
        channel: row.try_get("channel")?,
        counterparty: row.try_get("counterparty")?,
        status: MovementStatus::parse(&row.try_get::<String, _>("status")?)
            .ok_or_else(|| Error::validation("unknown movement status"))?,
        reason: row.try_get("reason")?,
        counterpart_movement_id: row.try_get("counterpart_movement_id")?,
        reference: row.try_get("reference")?,
        source_of_funds: row.try_get("source_of_funds")?,
        recorded_at: row.try_get("recorded_at")?,
    })
}

pub(crate) const MOVEMENT_COLS: &str = "id, account_id, currency, amount, direction, value_date, \
    booking_date, channel, counterparty, status, reason, counterpart_movement_id, \
    reference, source_of_funds, recorded_at";

/// Record a deposit. A fresh deposit is `received`: it counts toward the
/// booked balance but is not available until cleared (FR-302).
pub async fn deposit(pool: &PgPool, req: DepositRequest) -> Result<Movement> {
    // FR-307: refusals carry a plain-language reason. A closed (or
    // non-open) account accepts nothing.
    let row = sqlx::query(
        "SELECT a.status, p.eligible_currencies, p.tenant_key \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    let status: String = row.try_get("status")?;
    let eligible: Vec<String> = row.try_get("eligible_currencies")?;
    let tenant: String = row.try_get("tenant_key")?;

    // FR-411 / TR-14: a replayed deposit returns the original movement —
    // money that has moved never moves twice, and the replay never
    // re-asks the lifecycle (the command is past irrevocability).
    if let Some(stored) =
        tenancy::operation_result(pool, &tenant, &req.idempotency_key).await?
    {
        let movement_id: Uuid = stored["movement_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| Error::validation("stored deposit result is malformed"))?;
        let row = sqlx::query(&format!("SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"))
            .bind(movement_id)
            .fetch_one(pool)
            .await?;
        return fetch_movement(&row);
    }

    // FR-107: the lifecycle matrix decides — a dormant account still
    // accepts inbound value; frozen and closed accept nothing.
    authority::check_lifecycle(&status, authority::Operation::Inbound, "account")?;

    // FR-204 / FR-201a: the currency must be one the product offers. The
    // currency comes from the message — never defaulted, never guessed
    // into another balance (DR-03).
    if !eligible.iter().any(|c| c == req.money.currency.code()) {
        return Err(Error::refused(format!(
            "{} is not offered by this account's product; accepted currencies: {}",
            req.money.currency,
            eligible.join(", ")
        )));
    }

    let movement_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, channel, counterparty, status, \
         source_of_funds, initiated_by) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $6, $7, $8, 'received', $9, $10)",
    )
    .bind(movement_id)
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(req.booking_date)
    .bind(&req.channel)
    .bind(&req.counterparty)
    .bind(&req.source_of_funds)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the creation rides the event stream in this
    // transaction — the downstream GL derives its posting from it.
    outbox::record(
        &mut *tx,
        movement_id,
        &req.channel,
        serde_json::json!({
            "source_of_funds": req.source_of_funds,
            "counterparty": req.counterparty,
        }),
    )
    .await?;

    // FR-901: who put money in, and when.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'deposit_recorded', 'movement', $2, $3, NULL)",
    )
    .bind(&req.actor)
    .bind(movement_id.to_string())
    .bind(serde_json::json!({
        "account_id": req.account_id.to_string(),
        "currency": req.money.currency.code(),
        "amount": req.money.amount.to_string(),
        "channel": req.channel,
        "value_date": req.value_date.to_string(),
    }))
    .execute(&mut *tx)
    .await?;

    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key, in the same transaction as the movement — a
    // committed deposit can never be replayed.
    tenancy::record_operation(
        &mut *tx,
        &tenant,
        &req.idempotency_key,
        "deposit",
        serde_json::json!({ "movement_id": movement_id.to_string() }),
    )
    .await?;

    tx.commit().await?;

    let row = sqlx::query(&format!("SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"))
        .bind(movement_id)
        .fetch_one(pool)
        .await?;
    fetch_movement(&row)
}

/// received → cleared: the money becomes usable (FR-302).
pub async fn clear_deposit(pool: &PgPool, movement_id: Uuid, actor: &str) -> Result<()> {
    transition(pool, movement_id, &["received"], "cleared", None, actor, "deposit_cleared").await
}

/// cleared/received → held: excluded from availability with a reason
/// (FR-304, FR-704).
pub async fn hold_deposit(pool: &PgPool, movement_id: Uuid, reason: &str, actor: &str) -> Result<()> {
    transition(
        pool,
        movement_id,
        &["received", "cleared"],
        "held",
        Some(reason),
        actor,
        "deposit_held",
    )
    .await?;
    // FR-304: the hold now carries its own record — reason, amount,
    // currency, expiry and authorising party — not just a status.
    let row = sqlx::query(
        "SELECT account_id, currency, amount FROM movements WHERE id = $1",
    )
    .bind(movement_id)
    .fetch_one(pool)
    .await?;
    let account_id: Uuid = row.try_get("account_id")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;
    let expiry_hours = fraud::hold_expiry_hours(pool).await?;
    fraud::insert_hold(
        pool,
        &fraud::NewHold {
            payment_id: None,
            movement_id: Some(movement_id),
            account_id,
            kind: "deposit_hold",
            reason,
            amount,
            currency: &currency,
            authorising_party: actor,
            expiry_hours,
        },
    )
    .await?;
    Ok(())
}

/// held → cleared: availability restored.
pub async fn release_hold(pool: &PgPool, movement_id: Uuid, actor: &str) -> Result<()> {
    transition(pool, movement_id, &["held"], "cleared", None, actor, "hold_released").await?;
    // The hold's own record follows the movement (FR-304).
    sqlx::query(
        "UPDATE hold_details SET status = 'released', released_by = $2, released_at = now() \
         WHERE movement_id = $1 AND status = 'active'",
    )
    .bind(movement_id)
    .bind(actor)
    .execute(pool)
    .await?;
    Ok(())
}

/// Shared status-transition path with audit and guard rails.
async fn transition(
    pool: &PgPool,
    movement_id: Uuid,
    from: &[&str],
    to: &'static str,
    reason: Option<&str>,
    actor: &str,
    action: &'static str,
) -> Result<()> {
    let current: Option<(String,)> = sqlx::query_as("SELECT status FROM movements WHERE id = $1")
        .bind(movement_id)
        .fetch_optional(pool)
        .await?;
    let (current_status,) = current.ok_or_else(|| Error::NotFound(format!("movement {movement_id}")))?;
    if !from.contains(&current_status.as_str()) {
        return Err(Error::refused(format!(
            "cannot move a {} movement to {to}",
            current_status
        )));
    }

    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE movements SET status = $2, reason = coalesce($3, reason) WHERE id = $1",
    )
    .bind(movement_id)
    .bind(to)
    .bind(reason)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the state flip rides the stream too — the GL sees
    // the movement's lifecycle, not just its creation.
    outbox::record(&mut *tx, movement_id, "movement", serde_json::json!({}))
        .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, 'movement', $3, $4)",
    )
    .bind(actor)
    .bind(action)
    .bind(movement_id.to_string())
    .bind(serde_json::json!({ "from": current_status, "to": to, "reason": reason }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// FR-303 / FR-402a / FR-902: a reversal is a **new** debit movement
/// linked to the original. The original is never edited. A reversal may
/// exceed the original amount; the resulting negative balance is disclosed
/// as a debt (FR-211).
pub async fn reverse_deposit(pool: &PgPool, req: ReverseRequest) -> Result<Movement> {
    let original = sqlx::query(&format!("SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"))
        .bind(req.movement_id)
        .fetch_optional(pool)
        .await?
        .map(|r| fetch_movement(&r))
        .transpose()?
        .ok_or_else(|| Error::NotFound(format!("movement {}", req.movement_id)))?;

    if original.direction != Direction::Credit {
        return Err(Error::refused(format!(
            "only credits can be reversed; movement {} is a {}",
            original.id, original.direction.as_str()
        )));
    }
    if req.amount.currency != original.currency {
        return Err(Error::refused(format!(
            "reversal currency {} does not match the original {}",
            req.amount.currency, original.currency
        )));
    }

    let reversal_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    // WS 2.2: lock the original — concurrent reversals serialise on the row
    // lock — then read the state off the reversal record itself: the audit
    // row is what "was reversed" means. The original's frozen content is
    // never edited; the linked leg and the record are the trace (FR-402a).
    sqlx::query("SELECT id FROM movements WHERE id = $1 FOR UPDATE")
        .bind(req.movement_id)
        .fetch_one(&mut *tx)
        .await?;
    let reversed_before: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'deposit_reversed' \
           AND detail->>'original_movement' = $1",
    )
    .bind(req.movement_id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    if reversed_before > 0 {
        return Err(Error::refused("this movement has already been reversed"));
    }

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, counterpart_movement_id, \
         initiated_by) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'deposit-reversal', $6, $7, $8)",
    )
    .bind(reversal_id)
    .bind(original.account_id)
    .bind(original.currency.code())
    .bind(req.amount.amount)
    .bind(req.value_date)
    .bind(&req.reason)
    .bind(original.id)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the reversal leg rides the stream — linked to the
    // original, so the GL unwinds its posting from the same record.
    outbox::record(
        &mut *tx,
        reversal_id,
        "movement",
        serde_json::json!({"counterpart_movement_id": original.id}),
    )
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'deposit_reversed', 'movement', $2, $3, $4)",
    )
    .bind(&req.actor)
    .bind(reversal_id.to_string())
    .bind(serde_json::json!({
        "original_movement": original.id.to_string(),
        "amount": req.amount.amount.to_string(),
    }))
    .bind(&req.reason)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let row = sqlx::query(&format!("SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"))
        .bind(reversal_id)
        .fetch_one(pool)
        .await?;
    fetch_movement(&row)
}

/// FR-302 / FR-701: what the customer can distinguish — booked, available,
/// held, pending — plus the FR-211 debt disclosure when booked goes negative.
pub async fn balance_view(pool: &PgPool, account_id: Uuid, currency: Currency) -> Result<BalanceView> {
    // WS 2.1: one truth — the shared canonical formula (service::balance).
    let figs = balance::compute_balance_snapshot(pool, account_id, currency, None).await?;
    let held = figs.held;
    let pending = figs.pending;
    let pending_debits = figs.pending_debits;

    let booked = figs.booked.normalize();
    // Available: cleared money, minus what is held, minus what is still
    // pending — each bucket subtracted exactly once (the old inline SQL
    // double-counted held reservation debits against available).
    // Display values are normalised to the value's natural scale
    // (FR-206: computed unrounded, rounded for display) — whole yen for
    // JPY, for example.
    let available = figs.available.normalize();

    let negative_debt = (booked < Decimal::ZERO).then(|| {
        format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance"
        )
    });

    Ok(BalanceView {
        currency,
        booked,
        available,
        held,
        pending,
        pending_debits,
        negative_debt,
    })
}
