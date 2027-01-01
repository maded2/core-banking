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
use crate::model::{Direction, Movement, MovementStatus};
use crate::money::{Currency, Money};
use crate::service::authority;
use crate::service::balance;
use crate::service::fraud;
use crate::service::outbox;
use crate::service::tenancy;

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
    /// DR-14 Rule 1: per-currency debit policy ('transient_only' at launch).
    pub debit_policy: String,
    /// DR-14 Rule 2: cause of an active transient negative balance, if any.
    pub negative_cause: Option<String>,
    /// DR-14 Rule 2: timestamp since which the balance has been negative, if any.
    pub negative_since: Option<chrono::DateTime<chrono::Utc>>,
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
    deposit_with_reference(pool, req, None).await
}

#[tracing::instrument(skip(pool, req, reference), fields(account_id = %req.account_id, idempotency_key = %req.idempotency_key))]
pub(crate) async fn deposit_with_reference(
    pool: &PgPool,
    req: DepositRequest,
    reference: Option<&str>,
) -> Result<Movement> {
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
    let request_hash = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        req.account_id,
        req.money.currency.code(),
        req.money.amount.normalize(),
        req.channel,
        req.value_date,
        req.booking_date,
        reference.unwrap_or(""),
        req.counterparty.as_deref().unwrap_or(""),
        req.source_of_funds.as_deref().unwrap_or("")
    );
    if let Some(stored) = tenancy::operation_result(pool, &tenant, &req.idempotency_key).await? {
        return replay_deposit(pool, &stored, &req, &request_hash).await;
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
    let mut tx = crate::db::begin_tenant_tx(pool, &tenant).await?;

    // TR-14: concurrent duplicates serialise here; the loser replays.
    tenancy::lock_idempotency_key(&mut *tx, &tenant, &req.idempotency_key).await?;
    if let Some(stored) = tenancy::operation_result(&mut *tx, &tenant, &req.idempotency_key).await?
    {
        drop(tx);
        return replay_deposit(pool, &stored, &req, &request_hash).await;
    }

    // Re-check account lifecycle under FOR SHARE and ensure balances row exists.
    let acct_status: String =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR SHARE")
            .bind(req.account_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    authority::check_lifecycle(&acct_status, authority::Operation::Inbound, "account")?;

    sqlx::query(
        "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
         VALUES ($1, $2, 'auto_created', $3, $4) \
         ON CONFLICT (account_id, currency) DO NOTHING",
    )
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .bind(req.value_date)
    .bind(crate::service::accounts::market_marker(req.money.currency))
    .execute(&mut *tx)
    .await?;

    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        movement_id,
        req.account_id,
        req.money.currency.code(),
        req.money.amount,
        "credit",
        req.value_date,
        req.booking_date,
    )
    .await?;

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, channel, counterparty, status, \
         source_of_funds, reference, initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $6, $7, $8, 'received', $9, $10, $11, $12, $13)",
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
    .bind(reference)
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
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

    // FR-901: who put money in, and when (R3: first-class columns).
    crate::service::audit::record(
        &mut *tx,
        &req.actor,
        "deposit_recorded",
        "movement",
        &movement_id.to_string(),
        Some(req.account_id),
        Some(&tenant),
        serde_json::json!({
            "account_id": req.account_id.to_string(),
            "currency": req.money.currency.code(),
            "amount": req.money.amount.to_string(),
            "channel": req.channel,
            "value_date": req.value_date.to_string(),
        }),
        None,
    )
    .await?;

    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key, in the same transaction as the movement — a
    // committed deposit can never be replayed.
    tenancy::record_operation(
        &mut *tx,
        &tenant,
        &req.idempotency_key,
        "deposit",
        serde_json::json!({
            "movement_id": movement_id.to_string(),
            "account_id": req.account_id.to_string(),
            "request_hash": request_hash,
        }),
    )
    .await?;

    tx.commit().await?;

    let row = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"
    ))
    .bind(movement_id)
    .fetch_one(pool)
    .await?;
    fetch_movement(&row)
}

/// TR-14: a replay returns the original movement only when it is the same
/// command — same account and same payload. A key reused for anything else
/// is refused, never answered with someone else's movement.
async fn replay_deposit(
    pool: &PgPool,
    stored: &serde_json::Value,
    req: &DepositRequest,
    request_hash: &str,
) -> Result<Movement> {
    if let Some(acct) = stored["account_id"].as_str()
        && acct != req.account_id.to_string()
    {
        return Err(Error::refused(
            "this idempotency key was used for a different account (TR-14)",
        ));
    }
    if let Some(h) = stored["request_hash"].as_str()
        && h != request_hash
    {
        return Err(Error::refused(
            "this idempotency key was used with a different request payload (TR-14)",
        ));
    }
    let movement_id: Uuid = stored["movement_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Error::validation("stored deposit result is malformed"))?;
    let row = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"
    ))
    .bind(movement_id)
    .fetch_one(pool)
    .await?;
    fetch_movement(&row)
}

/// received → cleared: the money becomes usable (FR-302).
pub async fn clear_deposit(pool: &PgPool, movement_id: Uuid, actor: &str) -> Result<()> {
    transition(
        pool,
        movement_id,
        &["received"],
        "cleared",
        None,
        actor,
        "deposit_cleared",
        None,
    )
    .await
}

/// cleared/received → held: excluded from availability with a reason
/// (FR-304, FR-704).
pub async fn hold_deposit(
    pool: &PgPool,
    movement_id: Uuid,
    reason: &str,
    actor: &str,
) -> Result<()> {
    let tenant: Option<String> = sqlx::query_scalar(
        "SELECT p.tenant_key FROM movements m \
         JOIN accounts a ON a.id = m.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE m.id = $1",
    )
    .bind(movement_id)
    .fetch_optional(pool)
    .await?;
    let expiry_hours = match tenant.as_deref() {
        Some(t) => fraud::hold_expiry_hours_in_tenant(pool, t).await?,
        None => fraud::hold_expiry_hours(pool).await?,
    };
    transition(
        pool,
        movement_id,
        &["received", "cleared"],
        "held",
        Some(reason),
        actor,
        "deposit_held",
        Some(expiry_hours),
    )
    .await
}

/// held → cleared: availability restored.
pub async fn release_hold(pool: &PgPool, movement_id: Uuid, actor: &str) -> Result<()> {
    transition(
        pool,
        movement_id,
        &["held"],
        "cleared",
        None,
        actor,
        "hold_released",
        None,
    )
    .await
}

/// Shared status-transition path with row locking, direction/channel guards,
/// atomic hold_details sync, outbox emission, and audit logging.
#[allow(clippy::too_many_arguments)]
async fn transition(
    pool: &PgPool,
    movement_id: Uuid,
    from: &[&str],
    to: &'static str,
    reason: Option<&str>,
    actor: &str,
    action: &'static str,
    create_hold_expiry_hours: Option<i64>,
) -> Result<()> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    let row = sqlx::query(
        "SELECT status, direction, channel, account_id, currency, amount \
         FROM movements WHERE id = $1 FOR UPDATE",
    )
    .bind(movement_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("movement {movement_id}")))?;
    let current_status: String = row.try_get("status")?;
    let direction: String = row.try_get("direction")?;
    let channel: Option<String> = row.try_get("channel")?;
    let account_id: Uuid = row.try_get("account_id")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;

    if direction != "credit"
        || matches!(
            channel.as_deref(),
            Some(
                "payment-reservation"
                    | "migration-hold"
                    | "transfer"
                    | "transfer-reversal"
                    | "conversion"
                    | "cross-currency-transfer"
            )
        )
    {
        return Err(Error::refused(format!(
            "deposit lifecycle transition applies only to deposit credits (movement {movement_id} is {direction})"
        )));
    }
    if !from.contains(&current_status.as_str()) {
        return Err(Error::refused(format!(
            "cannot move a {} movement to {to}",
            current_status
        )));
    }

    let upd = sqlx::query(
        "UPDATE movements SET status = $2, reason = coalesce($3, reason) \
         WHERE id = $1 AND status = $4",
    )
    .bind(movement_id)
    .bind(to)
    .bind(reason)
    .bind(&current_status)
    .execute(&mut *tx)
    .await?;
    if upd.rows_affected() != 1 {
        return Err(Error::refused(
            "movement status changed concurrently; transition aborted",
        ));
    }

    if let Some(expiry_hours) = create_hold_expiry_hours {
        fraud::insert_hold_tx(
            &mut tx,
            &fraud::NewHold {
                payment_id: None,
                movement_id: Some(movement_id),
                account_id,
                kind: "deposit_hold",
                reason: reason.unwrap_or("deposit held"),
                amount,
                currency: &currency,
                authorising_party: actor,
                expiry_hours,
            },
        )
        .await?;
    } else if action == "hold_released" {
        sqlx::query(
            "UPDATE hold_details SET status = 'released', released_by = $2, released_at = now() \
             WHERE movement_id = $1 AND status = 'active'",
        )
        .bind(movement_id)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
    }

    // DR-14: clearing a deposit or releasing a hold may bring a transient
    // negative balance back to >= 0; sync negative_cause / negative_since.
    if to == "cleared" {
        let ccy = Currency::parse(&currency)?;
        balance::sync_negative_balance_tracking(&mut tx, account_id, ccy, "deposit_cleared")
            .await?;
    }

    // WS 2.6 (TR-08): the state flip rides the stream too — the GL sees
    // the movement's lifecycle, not just its creation.
    outbox::record(&mut *tx, movement_id, "movement", serde_json::json!({})).await?;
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
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a deposit reversal must carry a plain-language reason",
        ));
    }

    let reversal_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Lock the original movement first so concurrent reversals serialize on the row.
    let orig_row = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS}, ownership_class FROM movements WHERE id = $1 FOR UPDATE"
    ))
    .bind(req.movement_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("movement {}", req.movement_id)))?;
    let ownership_class: Option<String> = orig_row.try_get("ownership_class")?;
    let original = fetch_movement(&orig_row)?;

    if original.direction != Direction::Credit {
        return Err(Error::refused(format!(
            "only credits can be reversed; movement {} is a {}",
            original.id,
            original.direction.as_str()
        )));
    }
    if !matches!(
        original.status,
        MovementStatus::Cleared | MovementStatus::Received
    ) {
        return Err(Error::refused(format!(
            "only received or cleared deposits can be reversed; movement {} is {}",
            original.id,
            original.status.as_str()
        )));
    }
    if ownership_class.is_some()
        || matches!(
            original.channel.as_deref(),
            Some(
                "transfer"
                    | "transfer-reversal"
                    | "conversion"
                    | "cross-currency-transfer"
                    | "dispute-provisional-credit"
            )
        )
    {
        return Err(Error::refused(
            "transfer, conversion, or provisional credit legs cannot be reversed via deposit reversal",
        ));
    }
    if req.amount.currency != original.currency {
        return Err(Error::refused(format!(
            "reversal currency {} does not match the original {}",
            req.amount.currency, original.currency
        )));
    }

    let reversed_before: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements \
         WHERE counterpart_movement_id = $1 AND channel = 'deposit-reversal' \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(req.movement_id)
    .fetch_one(&mut *tx)
    .await?;
    if reversed_before > 0 {
        return Err(Error::refused("this movement has already been reversed"));
    }

    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        reversal_id,
        original.account_id,
        original.currency.code(),
        req.amount.amount,
        "debit",
        req.value_date,
        req.value_date,
    )
    .await?;

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, counterpart_movement_id, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'deposit-reversal', $6, $7, $8, $9, $10)",
    )
    .bind(reversal_id)
    .bind(original.account_id)
    .bind(original.currency.code())
    .bind(req.amount.amount)
    .bind(req.value_date)
    .bind(&req.reason)
    .bind(original.id)
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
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

    // DOM-05 (DR-14): update negative balance cause & age on reversal.
    balance::sync_negative_balance_tracking(
        &mut tx,
        original.account_id,
        original.currency,
        "deposit_reversal",
    )
    .await?;

    tx.commit().await?;

    let row = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS} FROM movements WHERE id = $1"
    ))
    .bind(reversal_id)
    .fetch_one(pool)
    .await?;
    fetch_movement(&row)
}

/// FR-302 / FR-701 / DR-14: what the customer can distinguish — booked,
/// available, held, pending, debit_policy, negative cause & age — plus the
/// FR-211 debt disclosure when booked goes negative.
pub async fn balance_view(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
) -> Result<BalanceView> {
    // WS 2.1: one truth — the shared canonical formula (service::balance).
    let figs = balance::compute_balance_snapshot(pool, account_id, currency, None).await?;
    let held = figs.held;
    let pending = figs.pending;
    let pending_debits = figs.pending_debits;

    let booked = figs.booked.normalize();
    let available = figs.available.normalize();

    let meta: Option<(
        String,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
    )> = sqlx::query_as(
        "SELECT debit_policy, negative_cause, negative_since \
             FROM balances WHERE account_id = $1 AND currency = $2",
    )
    .bind(account_id)
    .bind(currency.code())
    .fetch_optional(pool)
    .await?;
    let (debit_policy, negative_cause, negative_since) = match meta {
        Some((p, c, s)) => (p, c, s),
        None => ("transient_only".to_string(), None, None),
    };

    let negative_debt = (booked < Decimal::ZERO).then(|| match (&negative_cause, negative_since) {
        (Some(cause), Some(since)) => format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance \
             (cause: {cause}, since: {})",
            since.to_rfc3339()
        ),
        (Some(cause), None) => format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance \
             (cause: {cause})"
        ),
        _ => format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance"
        ),
    });

    Ok(BalanceView {
        currency,
        booked,
        available,
        held,
        pending,
        pending_debits,
        debit_policy,
        negative_cause,
        negative_since,
        negative_debt,
    })
}
