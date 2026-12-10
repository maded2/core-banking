//! Inbound credits (US-102, Epic 1).
//!
//! Realises: FR-207b / DR-04 (an eligible credit in a currency the account
//! does not hold creates the balance and applies it), FR-201c (creation is
//! a recorded, notified event), FR-312 (eligible credit on a non-open
//! account goes to suspense; unroutable value waits with a reason),
//! FR-215 (fee treatment disclosed at creation), FR-216 (a zero balance
//! left by a reversal is kept, so statement continuity holds — the credit
//! path never deletes balances).
//!
//! FR-207b: silent conversion is prohibited — money in a currency the
//! product does not offer waits in suspense in its own currency.

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Money;
use crate::service::deposits::{self, DepositRequest};

pub struct CreditRequest {
    pub account_id: Uuid,
    /// The currency comes from the message (FR-201a, DR-03) — never
    /// defaulted, never converted silently (FR-207b).
    pub money: Money,
    pub channel: String,
    pub counterparty: Option<String>,
    pub value_date: chrono::NaiveDate,
    pub booking_date: chrono::NaiveDate,
    pub reference: Option<String>,
    pub actor: String,
}

/// What happened to an inbound credit (FR-207b, FR-215, FR-312).
#[derive(Debug)]
pub enum CreditOutcome {
    /// Applied to the account; `balance_created` is true when the credit
    /// auto-created a balance (DR-04, FR-201c). `fee_treatment` is the
    /// disclosure shown at creation (FR-215).
    Applied {
        movement_id: Uuid,
        balance_created: bool,
        fee_treatment: String,
    },
    /// Routed to suspense with a reason — eligible currency on a
    /// non-open account, or a currency the product does not offer
    /// (FR-312, FR-207b). Never silently converted.
    Suspended { suspense_id: Uuid, reason: String },
}

/// Route an inbound credit: apply it (creating the balance when eligible,
/// DR-04) or park it in suspense with a stated reason (FR-312).
pub async fn credit(pool: &PgPool, req: CreditRequest) -> Result<CreditOutcome> {
    // Account + product context.
    let row = sqlx::query(
        "SELECT a.status, p.eligible_currencies, p.fee_schedule \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;

    let status: String = row.try_get("status")?;
    let eligible: Vec<String> = row.try_get("eligible_currencies")?;
    let fee_schedule: serde_json::Value = row.try_get("fee_schedule")?;

    let is_eligible = eligible.iter().any(|c| c == req.money.currency.code());

    // FR-312: a non-open account does not take credits — eligible money
    // waits in suspense with the reason stated, never forced in.
    if status != "open" {
        return suspend(
            pool,
            &req,
            format!(
                "account is {status}; the credit waits in suspense until the \
                 account is open again"
            ),
            &req.actor,
        )
        .await;
    }

    // FR-207b: a currency the product does not offer is never converted
    // and never defaulted — it waits in suspense in its own currency.
    if !is_eligible {
        return suspend(
            pool,
            &req,
            format!(
                "{} is not offered by this account's product; the credit waits \
                 in suspense in its own currency (accepted: {})",
                req.money.currency,
                eligible.join(", ")
            ),
            &req.actor,
        )
        .await;
    }

    // DR-04 / FR-207b: eligible credit — the balance exists or is created
    // *before* the credit applies (FR-312).
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT origin FROM balances WHERE account_id = $1 AND currency = $2",
    )
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .fetch_optional(pool)
    .await?;

    let balance_created = existing.is_none();
    if balance_created {
        // FR-214 / DR-11: an auto-created CNY balance carries the CNH
        // market marker internally; display remains CNY.
        sqlx::query(
            "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
             VALUES ($1, $2, 'auto_created', $3, $4)",
        )
        .bind(req.account_id)
        .bind(req.money.currency.code())
        .bind(req.value_date)
        .bind(crate::service::accounts::market_marker(req.money.currency))
        .execute(pool)
        .await?;

        // FR-201c: a recorded, notified creation event.
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
             VALUES ($1, 'balance_auto_created', 'account', $2, $3, $4)",
        )
        .bind(&req.actor)
        .bind(req.account_id.to_string())
        .bind(serde_json::json!({
            "currency": req.money.currency.code(),
            "created_by_credit": true,
        }))
        .bind(Option::<&str>::None)
        .execute(pool)
        .await?;
    }

    // Apply the credit as a movement through the deposit path — one rule,
    // one implementation (received → cleared lifecycle, FR-302).
    let movement = deposits::deposit(
        pool,
        DepositRequest {
            account_id: req.account_id,
            money: req.money,
            channel: req.channel,
            counterparty: req.counterparty,
            value_date: req.value_date,
            booking_date: req.booking_date,
            source_of_funds: None,
            actor: req.actor.clone(),
        },
    )
    .await?;

    // FR-215: fee treatment of the new balance, disclosed at creation.
    let fee_treatment = if balance_created {
        format!(
            "auto-created {currency} balance — fee treatment per product terms: {fee_schedule}",
            currency = req.money.currency
        )
    } else {
        format!("existing balance — fee treatment per product terms: {fee_schedule}")
    };

    Ok(CreditOutcome::Applied {
        movement_id: movement.id,
        balance_created,
        fee_treatment,
    })
}

/// Park value in suspense with a stated reason (FR-306, FR-312) and record
/// the event (FR-901).
async fn suspend(
    pool: &PgPool,
    req: &CreditRequest,
    reason: String,
    actor: &str,
) -> Result<CreditOutcome> {
    let suspense_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO suspense (id, account_id, currency, amount, value_date, reason) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(suspense_id)
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'credit_suspended', 'suspense', $2, $3, $4)",
    )
    .bind(actor)
    .bind(suspense_id.to_string())
    .bind(serde_json::json!({
        "account_id": req.account_id.to_string(),
        "currency": req.money.currency.code(),
        "amount": req.money.amount.to_string(),
    }))
    .bind(&reason)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(CreditOutcome::Suspended {
        suspense_id,
        reason,
    })
}
