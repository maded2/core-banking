//! Push-payment fraud reimbursement (US-603, Epic 6).
//!
//! FR-909: where the market imposes push-payment fraud reimbursement, the
//! system supports a claim, a decision, a payment out and the deadline
//! clock. FR-910: a claim records vulnerability indicators and the basis
//! for any excess or refusal. S-13: decisions are auditable and the
//! evidence immutable — nothing re-decides or re-pays. S-14: unreimbursed
//! fraud made visible (overdue claims) and lateness audited.
//!
//! The story's blocking dependency is honoured: Q-36 (which markets, what
//! cap, what excess, what evidence) is mandatory and unresolved, and Q-30
//! depends on it — so the regime is configuration
//! (`reimbursement_markets`), never hard-coded. A market without a
//! configured obligation carries none (the A-17 precedent); when Q-36 is
//! answered, it is pure configuration. **Acceptance of this story remains
//! blocked until Q-36/Q-30 are answered.**
//!
//! Defined choices (documented):
//!  * A claim is linked to an actual push payment (FR-909 is about
//!    authorised push payments); the claimed amount cannot exceed it.
//!  * Excess = claimed − reimbursed when the market cap bites; a basis is
//!    required for any excess (FR-910) and for every refusal.
//!  * Deadline clock: filed date + the market's deadline_days; claims
//!    unresolved or unpaid past the deadline surface in `overdue_claims`.
//!  * S-14 interest: the market's interest_rate is a declared parameter;
//!    the computation machinery awaits Q-36 — the skeleton records
//!    lateness, never invents a regime.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::{outbox, tenancy};

pub(crate) async fn audit<'e, E>(
    pool: E,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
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
// Q-36: the regime is configuration — a market carries the obligation or
// it carries none.
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct MarketConfig {
    pub market: String,
    pub enabled: bool,
    /// The reimbursement cap; None means no cap (documented).
    pub cap: Option<Decimal>,
    pub deadline_days: i32,
    /// Declared parameter — the computation machinery awaits Q-36.
    pub interest_rate: Decimal,
}

pub async fn set_reimbursement_market(
    pool: &PgPool,
    cfg: &MarketConfig,
    actor: &str,
) -> Result<()> {
    if cfg.deadline_days <= 0 {
        return Err(Error::validation(
            "a reimbursement deadline must be a positive number of days (FR-909)",
        ));
    }
    set_reimbursement_market_in_tenant(pool, "platform", cfg, actor).await
}

pub async fn set_reimbursement_market_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    cfg: &MarketConfig,
    actor: &str,
) -> Result<()> {
    if cfg.market.trim().is_empty() {
        return Err(Error::validation(
            "a reimbursement market must be named (FR-909)",
        ));
    }
    if cfg.deadline_days <= 0 {
        return Err(Error::validation(
            "a reimbursement deadline must be positive (FR-909)",
        ));
    }
    if cfg.interest_rate < Decimal::ZERO {
        return Err(Error::validation(
            "a reimbursement interest rate must not be negative",
        ));
    }
    if let Some(cap) = cfg.cap
        && cap <= Decimal::ZERO
    {
        return Err(Error::validation(
            "a reimbursement cap must be positive, or absent for no cap",
        ));
    }
    // R4 / H-1: validate, write and audit in one transaction.
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    tenancy::require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query(
        "INSERT INTO reimbursement_markets (tenant_key, market, enabled, cap, deadline_days, \
         interest_rate, updated_at, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, now(), $7) \
         ON CONFLICT (tenant_key, market) DO UPDATE \
         SET enabled = $3, cap = $4, deadline_days = $5, interest_rate = $6, \
             updated_at = now(), actor = $7",
    )
    .bind(tenant_key)
    .bind(&cfg.market)
    .bind(cfg.enabled)
    .bind(cfg.cap)
    .bind(cfg.deadline_days)
    .bind(cfg.interest_rate)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut *tx,
        actor,
        "reimbursement_market_set",
        "reimbursement_market",
        &cfg.market,
        serde_json::json!({
            "tenant_key": tenant_key,
            "enabled": cfg.enabled,
            "cap": cfg.cap.map(|c| c.to_string()),
            "deadline_days": cfg.deadline_days,
            "interest_rate": cfg.interest_rate.to_string(),
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What the filing needs from the regime. The cap is applied at decision
/// time from the row as filed, and the interest_rate is a declared
/// parameter whose computation machinery awaits Q-36 — neither is read
/// here, and neither is invented here.
struct MarketPolicy {
    deadline_days: i32,
}

/// The obligation of a market — or the refusal that names the blocked
/// regime. Unconfigured or disabled: none (Q-36 unresolved).
async fn load_market<'e, E>(exec: E, tenant_key: &str, market: &str) -> Result<MarketPolicy>
where
    E: sqlx::PgExecutor<'e>,
{
    let row = sqlx::query(
        "SELECT enabled, deadline_days \
         FROM reimbursement_markets WHERE tenant_key = $1 AND market = $2",
    )
    .bind(tenant_key)
    .bind(market)
    .fetch_optional(exec)
    .await?;
    let Some(row) = row else {
        return Err(Error::refused(format!(
            "no reimbursement obligation is configured for market '{market}' — \
             the regime awaits Q-36 (FR-909); acceptance of this story is blocked \
             until Q-36/Q-30 are answered"
        )));
    };
    let enabled: bool = row.try_get("enabled")?;
    if !enabled {
        return Err(Error::refused(format!(
            "market '{market}' carries no reimbursement obligation (configured, \
             disabled) (FR-909, Q-36)"
        )));
    }
    Ok(MarketPolicy {
        deadline_days: row.try_get("deadline_days")?,
    })
}

// ---------------------------------------------------------------------------
// FR-909: the claim — indicators recorded (FR-910), clock started
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct FileClaimRequest {
    pub market: String,
    pub account_id: Uuid,
    pub payment_id: Uuid,
    pub amount_claimed: Decimal,
    pub vulnerability_indicators: Vec<String>,
    pub raised_by: String,
    pub on_date: NaiveDate,
}

pub async fn file_claim(pool: &PgPool, req: FileClaimRequest) -> Result<Uuid> {
    if req.amount_claimed <= Decimal::ZERO {
        return Err(Error::validation(
            "a reimbursement claim must be positive (FR-909)",
        ));
    }
    // FR-909: the claim is linked to an actual completed push payment —
    // the claimant's own, never more than it was, and at most one active/paid
    // claim per payment (S-13).
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let tenant = tenancy::require_active_account_tenant(&mut *tx, req.account_id).await?;
    crate::db::set_tenant_context(&mut tx, &tenant).await?;
    let policy = load_market(&mut *tx, &tenant, &req.market).await?;
    let prow = sqlx::query(
        "SELECT account_id, currency, amount, status FROM payments WHERE id = $1 FOR UPDATE",
    )
    .bind(req.payment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;
    let payment_account: Uuid = prow.try_get("account_id")?;
    if payment_account != req.account_id {
        return Err(Error::refused(
            "the payment is not on this account — a claim is linked to the \
             claimant's own push payment (FR-909)",
        ));
    }
    let payment_status: String = prow.try_get("status")?;
    if payment_status != "completed" {
        return Err(Error::refused(format!(
            "the payment is {payment_status}; only completed push payments can be \
             claimed for reimbursement (FR-909)"
        )));
    }
    let existing_claims: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM reimbursement_claims \
         WHERE payment_id = $1 AND status <> 'decided_refused'",
    )
    .bind(req.payment_id)
    .fetch_one(&mut *tx)
    .await?;
    if existing_claims > 0 {
        return Err(Error::refused(
            "a reimbursement claim already exists for this payment — duplicate \
             claims are not permitted (S-13)",
        ));
    }
    let currency: String = prow.try_get("currency")?;
    let payment_amount: Decimal = prow.try_get("amount")?;
    if req.amount_claimed > payment_amount {
        return Err(Error::refused(format!(
            "the claimed amount {} exceeds the payment {payment_amount} {currency} (FR-909)",
            req.amount_claimed
        )));
    }

    // FR-909: the deadline clock starts at filing.
    let deadline = req.on_date + chrono::Duration::days(policy.deadline_days as i64);

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO reimbursement_claims (id, tenant_key, market, account_id, payment_id, \
         currency, amount_claimed, raised_by, vulnerability_indicators, deadline) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(&tenant)
    .bind(&req.market)
    .bind(req.account_id)
    .bind(req.payment_id)
    .bind(&currency)
    .bind(req.amount_claimed)
    .bind(&req.raised_by)
    .bind(serde_json::json!(req.vulnerability_indicators))
    .bind(deadline)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'reimbursement_claim_filed', 'reimbursement_claim', $2, $3)",
    )
    .bind(&req.raised_by)
    .bind(id.to_string())
    .bind(serde_json::json!({
        "market": req.market,
        "payment_id": req.payment_id.to_string(),
        "currency": currency,
        "amount_claimed": req.amount_claimed.to_string(),
        "vulnerability_indicators": req.vulnerability_indicators,
        "deadline": deadline.to_string(),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// FR-909 / FR-910: the decision — basis for any excess or refusal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Upheld,
    Refused,
}

#[derive(Debug)]
pub struct DecideClaimRequest {
    pub claim_id: Uuid,
    pub outcome: Decision,
    pub decision_basis: Option<String>,
    pub actor: String,
}

pub async fn decide_claim(pool: &PgPool, req: DecideClaimRequest) -> Result<()> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let row = sqlx::query(
        "SELECT tenant_key, market, currency, amount_claimed, raised_by, status \
         FROM reimbursement_claims WHERE id = $1 FOR UPDATE",
    )
    .bind(req.claim_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("claim {}", req.claim_id)))?;
    let tenant_key: String = row.try_get("tenant_key")?;
    let market: String = row.try_get("market")?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount_claimed")?;
    let raised_by: String = row.try_get("raised_by")?;
    let status: String = row.try_get("status")?;
    // S-13: immutable evidence — a decision is made once.
    if status != "filed" {
        return Err(Error::refused(format!(
            "the claim is already {status} — decisions are immutable evidence (S-13)"
        )));
    }
    // C-2 / FR-802: segregation of duties — the claimant cannot decide their own claim.
    if req.actor.trim() == raised_by.trim() {
        return Err(Error::refused(
            "the claimant cannot decide their own reimbursement claim — segregation of duties (FR-802)",
        ));
    }
    let basis = req
        .decision_basis
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match req.outcome {
        Decision::Upheld => {
            let cap: Option<Decimal> = sqlx::query_scalar(
                "SELECT cap FROM reimbursement_markets WHERE tenant_key = $1 AND market = $2",
            )
            .bind(&tenant_key)
            .bind(&market)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
            let reimbursed = match cap {
                Some(c) if c < amount => c,
                _ => amount,
            };
            let excess = amount - reimbursed;
            // FR-910: the basis for any excess is recorded — required.
            if excess > Decimal::ZERO && basis.is_none() {
                return Err(Error::refused(format!(
                    "an excess of {excess} {currency} requires a recorded basis \
                     (FR-910)"
                )));
            }
            let upd = sqlx::query(
                "UPDATE reimbursement_claims \
                 SET status = 'decided_upheld', decision_basis = $2, \
                     reimbursed_amount = $3, excess_amount = $4, \
                     decided_at = now(), decided_by = $5 \
                 WHERE id = $1 AND status = 'filed'",
            )
            .bind(req.claim_id)
            .bind(basis)
            .bind(reimbursed)
            .bind((excess > Decimal::ZERO).then_some(excess))
            .bind(&req.actor)
            .execute(&mut *tx)
            .await?;
            if upd.rows_affected() != 1 {
                return Err(Error::refused(
                    "the claim was decided concurrently — decisions are immutable (S-13)",
                ));
            }
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, 'reimbursement_claim_decided', 'reimbursement_claim', $2, $3)",
            )
            .bind(&req.actor)
            .bind(req.claim_id.to_string())
            .bind(serde_json::json!({
                "outcome": "upheld",
                "amount_claimed": amount.to_string(),
                "reimbursed": reimbursed.to_string(),
                "excess": (excess > Decimal::ZERO).then(|| excess.to_string()),
                "basis": basis,
                "currency": currency,
            }))
            .execute(&mut *tx)
            .await?;
        }
        Decision::Refused => {
            // FR-910: the basis for a refusal is recorded — always.
            let Some(basis) = basis else {
                return Err(Error::refused(
                    "a refusal requires a recorded basis (FR-910)",
                ));
            };
            let upd = sqlx::query(
                "UPDATE reimbursement_claims \
                 SET status = 'decided_refused', decision_basis = $2, \
                     decided_at = now(), decided_by = $3 \
                 WHERE id = $1 AND status = 'filed'",
            )
            .bind(req.claim_id)
            .bind(basis)
            .bind(&req.actor)
            .execute(&mut *tx)
            .await?;
            if upd.rows_affected() != 1 {
                return Err(Error::refused(
                    "the claim was decided concurrently — decisions are immutable (S-13)",
                ));
            }
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, 'reimbursement_claim_decided', 'reimbursement_claim', $2, $3)",
            )
            .bind(&req.actor)
            .bind(req.claim_id.to_string())
            .bind(serde_json::json!({
                "outcome": "refused",
                "amount_claimed": amount.to_string(),
                "basis": basis,
                "currency": currency,
            }))
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-909 / S-14: the payment out — real money, lateness audited
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct PayClaimRequest {
    pub claim_id: Uuid,
    pub actor: String,
    pub on_date: NaiveDate,
}

pub async fn pay_claim(pool: &PgPool, req: PayClaimRequest) -> Result<Uuid> {
    let row = sqlx::query(
        "SELECT account_id, currency, status, reimbursed_amount, deadline \
         FROM reimbursement_claims WHERE id = $1",
    )
    .bind(req.claim_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("claim {}", req.claim_id)))?;
    let account_id: Uuid = row.try_get("account_id")?;
    let currency: String = row.try_get("currency")?;
    let status: String = row.try_get("status")?;
    match status.as_str() {
        "decided_upheld" => {}
        "paid" => {
            return Err(Error::refused(
                "the claim is already paid (S-13 — nothing re-pays)",
            ));
        }
        "filed" => {
            return Err(Error::refused(
                "the claim must be decided before it is paid (FR-909)",
            ));
        }
        other => {
            return Err(Error::refused(format!(
                "a {other} claim is not paid (FR-909)"
            )));
        }
    }
    let reimbursed: Option<Decimal> = row.try_get("reimbursed_amount")?;
    let Some(reimbursed) = reimbursed else {
        return Err(Error::validation(
            "the decision recorded no reimbursed amount",
        ));
    };
    let deadline: NaiveDate = row.try_get("deadline")?;

    // S-14: lateness is recorded, never hidden — and the interest
    // machinery awaits Q-36, so no regime is invented here.
    let late = req.on_date > deadline;
    let days_late = if late {
        (req.on_date - deadline).num_days()
    } else {
        0
    };

    let movement_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Lock the claim FOR UPDATE so concurrent payouts serialize cleanly, then
    // insert the movement before setting paid_movement_id (FK).
    let locked_status: String =
        sqlx::query_scalar("SELECT status FROM reimbursement_claims WHERE id = $1 FOR UPDATE")
            .bind(req.claim_id)
            .fetch_one(&mut *tx)
            .await?;
    if locked_status != "decided_upheld" {
        return Err(Error::refused(
            "the claim is already paid (S-13 — nothing re-pays)",
        ));
    }

    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        movement_id,
        account_id,
        &currency,
        reimbursed,
        "credit",
        req.on_date,
        req.on_date,
    )
    .await?;

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, initiated_by, \
         chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', \
                 'fraud-reimbursement', $6, $7, $8, $9, $10)",
    )
    .bind(movement_id)
    .bind(account_id)
    .bind(&currency)
    .bind(reimbursed)
    .bind(req.on_date)
    .bind(format!("fraud reimbursement for claim {}", req.claim_id))
    .bind(req.claim_id.to_string())
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    let claimed = sqlx::query(
        "UPDATE reimbursement_claims \
         SET status = 'paid', paid_at = now(), paid_movement_id = $2 \
         WHERE id = $1 AND status = 'decided_upheld'",
    )
    .bind(req.claim_id)
    .bind(movement_id)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        return Err(Error::refused(
            "the claim is already paid (S-13 — nothing re-pays)",
        ));
    }

    // WS 2.6 (TR-08): the reimbursement rides the stream — linked to
    // the claim it pays out.
    outbox::record(
        &mut *tx,
        movement_id,
        "movement",
        serde_json::json!({"claim_id": req.claim_id}),
    )
    .await?;

    // FR-901: the payout is audited in the same transaction — the money and
    // its record commit together or not at all.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("reimbursement_claim_paid")
    .bind("reimbursement_claim")
    .bind(req.claim_id.to_string())
    .bind(serde_json::json!({
        "amount": reimbursed.to_string(),
        "currency": currency,
        "movement_id": movement_id.to_string(),
        "deadline": deadline.to_string(),
        "paid_on": req.on_date.to_string(),
        "late": late,
        "days_late": days_late,
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(movement_id)
}

// ---------------------------------------------------------------------------
// The claim view and the S-14 overdue surface
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ClaimView {
    pub id: Uuid,
    pub market: String,
    pub account_id: Uuid,
    pub payment_id: Uuid,
    pub currency: String,
    pub amount_claimed: Decimal,
    pub status: String,
    pub raised_by: String,
    /// FR-910: recorded with the claim.
    pub vulnerability_indicators: Vec<String>,
    /// FR-910: the basis for any excess or refusal.
    pub decision_basis: Option<String>,
    pub reimbursed_amount: Option<Decimal>,
    pub excess_amount: Option<Decimal>,
    pub deadline: NaiveDate,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    pub paid_at: Option<DateTime<Utc>>,
    pub paid_movement_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

pub async fn claim_view(pool: &PgPool, claim_id: Uuid) -> Result<ClaimView> {
    let row = sqlx::query(
        "SELECT id, market, account_id, payment_id, currency, amount_claimed, \
         status, raised_by, vulnerability_indicators, decision_basis, \
         reimbursed_amount, excess_amount, deadline, decided_at, decided_by, \
         paid_at, paid_movement_id, created_at \
         FROM reimbursement_claims WHERE id = $1",
    )
    .bind(claim_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("claim {claim_id}")))?;
    let indicators: serde_json::Value = row.try_get("vulnerability_indicators")?;
    let vulnerability_indicators = indicators
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(ClaimView {
        id: row.try_get("id")?,
        market: row.try_get("market")?,
        account_id: row.try_get("account_id")?,
        payment_id: row.try_get("payment_id")?,
        currency: row.try_get("currency")?,
        amount_claimed: row.try_get("amount_claimed")?,
        status: row.try_get("status")?,
        raised_by: row.try_get("raised_by")?,
        vulnerability_indicators,
        decision_basis: row.try_get("decision_basis")?,
        reimbursed_amount: row.try_get("reimbursed_amount")?,
        excess_amount: row.try_get("excess_amount")?,
        deadline: row.try_get("deadline")?,
        decided_at: row.try_get("decided_at")?,
        decided_by: row.try_get("decided_by")?,
        paid_at: row.try_get("paid_at")?,
        paid_movement_id: row.try_get("paid_movement_id")?,
        created_at: row.try_get("created_at")?,
    })
}

/// S-14: unreimbursed fraud made visible — claims unresolved (or unpaid)
/// past their deadline clock.
pub async fn overdue_claims(pool: &PgPool, as_of: NaiveDate) -> Result<Vec<ClaimView>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM reimbursement_claims \
         WHERE status IN ('filed', 'decided_upheld') AND deadline < $1 \
         ORDER BY deadline, id LIMIT 500",
    )
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    let mut views = Vec::with_capacity(ids.len());
    for id in ids {
        views.push(claim_view(pool, id).await?);
    }
    Ok(views)
}
