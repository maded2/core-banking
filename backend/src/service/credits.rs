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
use crate::money::{Currency, Money};
use crate::service::deposits::{self, DepositRequest};
use crate::service::outbox;
use crate::service::tenancy;
use rust_decimal::Decimal;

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
    /// FR-411 / TR-14: the command's idempotency key, scoped to the
    /// account's tenant — a replay returns the original outcome.
    pub idempotency_key: String,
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
        "SELECT a.status, p.eligible_currencies, p.fee_schedule, p.tenant_key \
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
    let tenant: String = row.try_get("tenant_key")?;

    // FR-411 / TR-14: a replayed credit returns the original outcome —
    // the credit applied once, or the suspense entry exists once; the
    // replay never re-parks value and never re-asks the lifecycle.
    if let Some(stored) = tenancy::operation_result(pool, &tenant, &req.idempotency_key).await? {
        return parse_outcome(&stored);
    }

    let is_eligible = eligible.iter().any(|c| c == req.money.currency.code());

    // FR-312: a non-open account does not take credits — eligible money
    // waits in suspense with the reason stated, never forced in.
    if status != "open" {
        let outcome = suspend(
            pool,
            &req,
            format!(
                "account is {status}; the credit waits in suspense until the \
                 account is open again"
            ),
            &req.actor,
        )
        .await?;
        store_outcome(pool, &tenant, &req.idempotency_key, &outcome).await?;
        return Ok(outcome);
    }

    // FR-207b: a currency the product does not offer is never converted
    // and never defaulted — it waits in suspense in its own currency.
    if !is_eligible {
        let outcome = suspend(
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
        .await?;
        store_outcome(pool, &tenant, &req.idempotency_key, &outcome).await?;
        return Ok(outcome);
    }

    // DR-04 / FR-207b: eligible credit — ensure the balance exists
    // atomically (`ON CONFLICT DO NOTHING`) so concurrent credits never
    // collide on the primary key.
    let mut tx = crate::db::begin_tenant_tx(pool, &tenant).await?;
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
         VALUES ($1, $2, 'auto_created', $3, $4) \
         ON CONFLICT (account_id, currency) DO NOTHING \
         RETURNING account_id",
    )
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .bind(req.value_date)
    .bind(crate::service::accounts::market_marker(req.money.currency))
    .fetch_optional(&mut *tx)
    .await?;

    let balance_created = inserted.is_some();
    if balance_created {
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
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    // Apply the credit as a movement through the deposit path — one rule,
    // one implementation (received → cleared lifecycle, FR-302).
    let movement = deposits::deposit_with_reference(
        pool,
        DepositRequest {
            account_id: req.account_id,
            money: req.money,
            channel: req.channel,
            counterparty: req.counterparty,
            value_date: req.value_date,
            booking_date: req.booking_date,
            source_of_funds: None,
            // TR-14: the child key is derived from the credit's — the
            // credit's own rail gates re-entry, so this never collides.
            idempotency_key: format!("{}:deposit", req.idempotency_key),
            actor: req.actor.clone(),
        },
        req.reference.as_deref(),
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

    let outcome = CreditOutcome::Applied {
        movement_id: movement.id,
        balance_created,
        fee_treatment,
    };
    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key. The applied path spans the deposit transaction;
    // the record follows it — a crash in between replays through the
    // deposit's derived-key rail and re-records here.
    store_outcome(pool, &tenant, &req.idempotency_key, &outcome).await?;
    Ok(outcome)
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
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    sqlx::query(
        "INSERT INTO suspense (id, account_id, currency, amount, value_date, reason, reference) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(suspense_id)
    .bind(req.account_id)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&reason)
    .bind(&req.reference)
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

/// FR-411 / TR-14: reconstruct the stored outcome of a replayed credit.
fn parse_outcome(v: &serde_json::Value) -> Result<CreditOutcome> {
    let malformed =
        |field: &str| Error::validation(format!("stored credit result is malformed: {field}"));
    match v["kind"].as_str() {
        Some("applied") => Ok(CreditOutcome::Applied {
            movement_id: v["movement_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| malformed("movement_id"))?,
            balance_created: v["balance_created"]
                .as_bool()
                .ok_or_else(|| malformed("balance_created"))?,
            fee_treatment: v["fee_treatment"]
                .as_str()
                .ok_or_else(|| malformed("fee_treatment"))?
                .to_string(),
        }),
        Some("suspended") => Ok(CreditOutcome::Suspended {
            suspense_id: v["suspense_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| malformed("suspense_id"))?,
            reason: v["reason"]
                .as_str()
                .ok_or_else(|| malformed("reason"))?
                .to_string(),
        }),
        _ => Err(malformed("kind")),
    }
}

/// FR-411 / TR-14: record the credit's outcome against its tenant-scoped
/// idempotency key.
async fn store_outcome(
    pool: &PgPool,
    tenant: &str,
    key: &str,
    outcome: &CreditOutcome,
) -> Result<()> {
    let v = match outcome {
        CreditOutcome::Applied {
            movement_id,
            balance_created,
            fee_treatment,
        } => serde_json::json!({
            "kind": "applied",
            "movement_id": movement_id.to_string(),
            "balance_created": balance_created,
            "fee_treatment": fee_treatment,
        }),
        CreditOutcome::Suspended {
            suspense_id,
            reason,
        } => serde_json::json!({
            "kind": "suspended",
            "suspense_id": suspense_id.to_string(),
            "reason": reason,
        }),
    };
    tenancy::record_operation(pool, tenant, key, "credit", v).await
}

// ---------------------------------------------------------------------------
// FR-312: the defined path out of suspense — applied once the account is
// open again, or returned.
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ResolveSuspenseRequest {
    pub suspense_id: Uuid,
    pub actor: String,
    /// true — apply to the balance once the account is open;
    /// false — return it (the outbound leg is a documented boundary).
    pub apply: bool,
    pub on_date: chrono::NaiveDate,
}

#[derive(Debug)]
pub struct SuspenseResolution {
    pub suspense_id: Uuid,
    /// 'resolved' | 'returned'
    pub status: String,
    pub movement_id: Option<Uuid>,
}

pub async fn resolve_suspense(
    pool: &PgPool,
    req: ResolveSuspenseRequest,
) -> Result<SuspenseResolution> {
    let row = sqlx::query(
        "SELECT account_id, currency, amount, status, reason FROM suspense WHERE id = $1",
    )
    .bind(req.suspense_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("suspense entry {}", req.suspense_id)))?;
    let account_id: Uuid = row.try_get("account_id")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;
    let status: String = row.try_get("status")?;
    let reason: String = row.try_get("reason")?;
    if status != "held" {
        return Err(Error::refused(format!(
            "this suspense entry is already {status} — resolution happens once (FR-312)"
        )));
    }

    if req.apply {
        // FR-312: a suspended credit applies once the account is open again.
        let acct_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
                .bind(account_id)
                .fetch_optional(pool)
                .await?;
        if acct_status.as_deref() != Some("open") {
            return Err(Error::refused(format!(
                "the account is {}; a suspended credit applies only once the \
                 account is open again (FR-312)",
                acct_status.unwrap_or_else(|| "unknown".into())
            )));
        }
    }

    // WS 2.3: the status transition is the gate, and it happens before any
    // movement exists — a concurrent resolver sees zero rows and is refused
    // instead of applying the credit twice (FR-312). Gate, movement and
    // record commit together or not at all.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let new_status = if req.apply { "resolved" } else { "returned" };
    let claimed = sqlx::query("UPDATE suspense SET status = $2 WHERE id = $1 AND status = 'held'")
        .bind(req.suspense_id)
        .bind(new_status)
        .execute(&mut *tx)
        .await?;
    if claimed.rows_affected() == 0 {
        let current: String = sqlx::query_scalar("SELECT status FROM suspense WHERE id = $1")
            .bind(req.suspense_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(Error::refused(format!(
            "this suspense entry is already {current} — resolution happens once (FR-312)"
        )));
    }
    let movement_id;
    if req.apply {
        // WS 2.4 / FR-204: re-verify eligibility at application — the
        // product may have changed since the credit was suspended, and
        // money never lands where it is not offered (FR-312).
        let eligible: Vec<String> = sqlx::query_scalar(
            "SELECT p.eligible_currencies FROM accounts a \
             JOIN products p ON p.id = a.product_id WHERE a.id = $1",
        )
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
        if !eligible.iter().any(|c| c == currency.as_str()) {
            return Err(Error::refused(format!(
                "{} is not offered by this account's product; the suspended credit \
                 cannot be applied (FR-204, FR-312)",
                currency
            )));
        }
        // WS 2.4 / DR-04: ensure the landing balance exists before the
        // credit lands — auto-created when eligible but the row is missing.
        let ccy = Currency::parse(&currency)?;
        sqlx::query(
            "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
             VALUES ($1, $2, 'auto_created', $3, $4) \
             ON CONFLICT (account_id, currency) DO NOTHING",
        )
        .bind(account_id)
        .bind(&currency)
        .bind(req.on_date)
        .bind(crate::service::accounts::market_marker(ccy))
        .execute(&mut *tx)
        .await?;
        let mid = Uuid::now_v7();
        let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
            &mut tx,
            mid,
            account_id,
            &currency,
            amount,
            "credit",
            req.on_date,
            req.on_date,
        )
        .await?;
        sqlx::query(
            "INSERT INTO movements (id, account_id, currency, amount, direction, \
             value_date, booking_date, status, channel, reason, reference, initiated_by, \
             chain_seq, row_mac) \
             VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'suspense-resolution', \
                     $6, $7, $8, $9, $10)",
        )
        .bind(mid)
        .bind(account_id)
        .bind(&currency)
        .bind(amount)
        .bind(req.on_date)
        .bind(&reason)
        .bind(format!("suspense {}", req.suspense_id))
        .bind(&req.actor)
        .bind(chain_seq)
        .bind(row_mac)
        .execute(&mut *tx)
        .await?;

        // WS 2.6 (TR-08): the landing credit rides the stream — linked
        // to the entry it resolves.
        outbox::record(
            &mut *tx,
            mid,
            "movement",
            serde_json::json!({"suspense_id": req.suspense_id}),
        )
        .await?;
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ($1, 'suspense_resolved', 'suspense', $2, $3)",
        )
        .bind(&req.actor)
        .bind(req.suspense_id.to_string())
        .bind(serde_json::json!({
            "decision": "applied",
            "amount": amount.to_string(),
            "currency": currency,
            "movement_id": mid.to_string(),
        }))
        .execute(&mut *tx)
        .await?;
        movement_id = Some(mid);
    } else {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ($1, 'suspense_returned', 'suspense', $2, $3)",
        )
        .bind(&req.actor)
        .bind(req.suspense_id.to_string())
        .bind(serde_json::json!({
            "decision": "returned",
            "amount": amount.to_string(),
            "currency": currency,
        }))
        .execute(&mut *tx)
        .await?;
        movement_id = None;
    }
    tx.commit().await?;

    Ok(SuspenseResolution {
        suspense_id: req.suspense_id,
        status: new_status.to_string(),
        movement_id,
    })
}
