//! Account lifecycle: closure (US-701, Epic 7).
//!
//! FR-1004: closure defines outcomes for residual balances in every
//! currency, accrual, holds, schedules and pending payments — and the
//! preview states every outcome before anything is executed, so the
//! customer knows in advance what closure will do.
//!
//! FR-608: accrued interest is settled and paid at closure — mid-month
//! settlement is the existing interest-engine path (`settle_accrued_on_closure`).
//!
//! FR-216: a zero balance left by a reversal is resolved by the stated
//! rule — no payout movement is created for nothing; the closure record
//! documents the zero. Q-33 (may a closed account be reopened?) is
//! unresolved — closure is terminal in this skeleton until it is answered.
//!
//! FR-901 (definition of done): closure is recorded and reproducible —
//! the audit carries the full disposition, and the movements tell the
//! story. FR-112 boundary (DR-09): every product in this skeleton is
//! deposit-type, so closure never creates a mixed regime; the boundary is
//! documented, not built.
//!
//! Defined choices (documented):
//!  * Residuals are paid to a nominated receiving account whose product
//!    offers every currency with a residual — an unpayable currency
//!    refuses closure rather than stranding money (FR-1004).
//!  * Holds are released (funds enter the residual); pending payments are
//!    failed and their reservations released (TR-22); schedules are
//!    cancelled; the account becomes closed (FR-107).
//!  * Settlement runs before the disposition transaction; the posting
//!    rail makes a retried closure safe.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::interest::{self, SettleRequest};

/// FR-1004: every outcome, stated before anything is executed.
const STATED_OUTCOMES: &[&str] = &[
    "accrued interest is settled and paid into the balance per currency at closure (FR-608)",
    "residual booked balances in every currency are paid out to the nominated receiving account (FR-1004)",
    "a currency whose residual is zero — including one left at zero by a reversal — creates no payout movement; the closure record documents the zero (FR-216 stated rule; Q-33: closure is terminal until answered)",
    "active holds are released at closure and their funds enter the residual (FR-304, FR-1004)",
    "pending payments are failed at closure and their capacity reservations released (TR-22, FR-1004)",
    "schedules that are not cancelled are cancelled at closure (FR-1004)",
    "the account becomes closed: no further operation is permitted (FR-107)",
];

// ---------------------------------------------------------------------------
// The preview — what closure will do, stated in advance
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CurrencyClosureView {
    pub currency: Currency,
    /// Booked up to the closure date: failed and cancelled excluded, held
    /// reservations included until their outcome runs.
    pub booked: Decimal,
    pub accrued_interest: Decimal,
    pub held_amount: Decimal,
    pub held_count: i64,
}

#[derive(Debug)]
pub struct ClosurePreview {
    pub account_id: Uuid,
    pub per_currency: Vec<CurrencyClosureView>,
    pub pending_payments: i64,
    pub pending_payment_amount: Decimal,
    pub active_schedules: i64,
    pub stated_outcomes: Vec<String>,
}

pub async fn closure_preview(
    pool: &PgPool,
    account_id: Uuid,
    on_date: NaiveDate,
) -> Result<ClosurePreview> {
    let exists: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Err(Error::NotFound(format!("account {account_id}")));
    }

    let currencies: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT currency FROM movements WHERE account_id = $1 ORDER BY currency",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;

    let mut per_currency = Vec::with_capacity(currencies.len());
    for code in currencies {
        let ccy: Currency = code.parse()?;
        let booked: Decimal = sqlx::query_scalar(
            "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
             FROM movements \
             WHERE account_id = $1 AND currency = $2 AND value_date <= $3 \
               AND status NOT IN ('failed', 'cancelled')",
        )
        .bind(account_id)
        .bind(ccy.code())
        .bind(on_date)
        .fetch_one(pool)
        .await?;
        let accrued_interest = interest::accrued_interest(pool, account_id, ccy, on_date).await?;
        let held: (Decimal, i64) = sqlx::query_as(
            "SELECT coalesce(sum(amount), 0), count(*) FROM hold_details \
             WHERE account_id = $1 AND currency = $2 AND status = 'active'",
        )
        .bind(account_id)
        .bind(ccy.code())
        .fetch_one(pool)
        .await?;
        per_currency.push(CurrencyClosureView {
            currency: ccy,
            booked,
            accrued_interest,
            held_amount: held.0,
            held_count: held.1,
        });
    }

    let pending: (i64, Decimal) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(amount), 0) FROM payments \
         WHERE account_id = $1 AND status = 'pending'",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    let active_schedules: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM payment_schedules \
         WHERE account_id = $1 AND status IN ('active', 'paused')",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await?;

    Ok(ClosurePreview {
        account_id,
        per_currency,
        pending_payments: pending.0,
        pending_payment_amount: pending.1,
        active_schedules,
        stated_outcomes: STATED_OUTCOMES.iter().map(|s| s.to_string()).collect(),
    })
}

// ---------------------------------------------------------------------------
// FR-1004: the closure itself
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CloseAccountRequest {
    pub account_id: Uuid,
    /// The nominated receiving account for residual payouts (FR-1004).
    pub residual_account: Option<Uuid>,
    pub actor: String,
    pub on_date: NaiveDate,
}

#[derive(Debug)]
pub struct CurrencyDisposition {
    pub currency: Currency,
    /// Booked residual after settlement and disposition, before payout.
    pub residual: Decimal,
    /// Net interest settled at closure (FR-608), when anything posted.
    pub interest_settled: Option<Decimal>,
    pub payout_debit_id: Option<Uuid>,
    pub payout_credit_id: Option<Uuid>,
    /// FR-216 stated rule: a zero residual creates no movement.
    pub zero_rule_applied: bool,
}

#[derive(Debug)]
pub struct ClosureResult {
    pub account_id: Uuid,
    pub on_date: NaiveDate,
    pub per_currency: Vec<CurrencyDisposition>,
    pub pending_payments_failed: i64,
    pub holds_released: i64,
    pub schedules_cancelled: i64,
}

pub async fn close_account(pool: &PgPool, req: CloseAccountRequest) -> Result<ClosureResult> {
    // FR-107: the lifecycle matrix decides — a frozen account is unfrozen
    // first; closure is terminal until Q-33 is answered.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("open") | Some("dormant") => {}
        Some("frozen") => {
            return Err(Error::refused(
                "a frozen account must be unfrozen before closure (FR-107, FR-807)",
            ));
        }
        Some("closed") => {
            return Err(Error::refused(
                "the account is already closed — closure is terminal in this \
                 skeleton until Q-33 is answered (FR-1004)",
            ));
        }
        Some(other) => {
            return Err(Error::refused(format!("account is {other} (FR-107)")));
        }
        None => return Err(Error::NotFound(format!("account {}", req.account_id))),
    }

    // The currencies the account holds.
    let currencies: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT currency FROM movements WHERE account_id = $1 ORDER BY currency",
    )
    .bind(req.account_id)
    .fetch_all(pool)
    .await?;

    // FR-1004: the receiving account must be able to take every currency —
    // an unpayable currency refuses closure rather than strands money.
    if let Some(r) = req.residual_account {
        if r == req.account_id {
            return Err(Error::refused(
                "the receiving account cannot be the account itself (FR-1004)",
            ));
        }
        let rrow = sqlx::query(
            "SELECT a.status, p.eligible_currencies FROM accounts a \
             JOIN products p ON p.id = a.product_id WHERE a.id = $1",
        )
        .bind(r)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("receiving account {r}")))?;
        let rstatus: String = rrow.try_get("status")?;
        if rstatus != "open" && rstatus != "dormant" {
            return Err(Error::refused(format!(
                "the receiving account is {rstatus}; residuals need an open or \
                 dormant receiving account (FR-1004)"
            )));
        }
        let eligible: Vec<String> = rrow.try_get("eligible_currencies")?;
        let missing: Vec<&str> = currencies
            .iter()
            .filter(|c| !eligible.contains(*c))
            .map(|c| c.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(Error::refused(format!(
                "the receiving account does not offer {}; residual payouts would \
                 be stranded (FR-1004)",
                missing.join(", ")
            )));
        }
    }

    // FR-608: settle the accrual per currency, mid-month. The posting rail
    // (unique account, currency, period_end) makes a retried closure safe.
    let mut settled: Vec<(String, Decimal)> = Vec::new();
    for code in &currencies {
        let posting = interest::settle_accrued_on_closure(
            pool,
            SettleRequest {
                account_id: req.account_id,
                currency: code.parse()?,
                on_date: req.on_date,
                actor: req.actor.clone(),
            },
        )
        .await?;
        if let Some(p) = posting {
            settled.push((code.clone(), p.net));
        }
    }

    // The disposition — one transaction.
    let mut tx = pool.begin().await?;

    // FR-1004 / TR-22: pending payments fail with a stated reason; their
    // capacity reservations are released.
    let pending_rows = sqlx::query(
        "SELECT id, reservation_movement_id FROM payments \
         WHERE account_id = $1 AND status = 'pending' ORDER BY id",
    )
    .bind(req.account_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut payments_failed = 0i64;
    let failure_reason = format!(
        "account closed on {}; pending payment failed at closure (FR-1004)",
        req.on_date
    );
    for prow in pending_rows {
        let payment_id: Uuid = prow.try_get("id")?;
        let reservation: Option<Uuid> = prow.try_get("reservation_movement_id")?;
        sqlx::query(
            "UPDATE payments SET status = 'failed', failed_at = now(), failure_reason = $2 \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(payment_id)
        .bind(&failure_reason)
        .execute(&mut *tx)
        .await?;
        if let Some(res) = reservation {
            sqlx::query(
                "UPDATE movements SET status = 'cancelled', reason = $2 \
                 WHERE id = $1 AND status = 'held'",
            )
            .bind(res)
            .bind("account closed; capacity reservation released")
            .execute(&mut *tx)
            .await?;
        }
        payments_failed += 1;
    }

    // FR-304 / FR-1004: holds are released — their funds enter the residual.
    let held_movements: Vec<Uuid> = sqlx::query_scalar(
        "SELECT movement_id FROM hold_details \
         WHERE account_id = $1 AND status = 'active' AND movement_id IS NOT NULL",
    )
    .bind(req.account_id)
    .fetch_all(&mut *tx)
    .await?;
    for mid in held_movements {
        sqlx::query(
            "UPDATE movements SET status = 'cleared', reason = $2 \
             WHERE id = $1 AND status = 'held'",
        )
        .bind(mid)
        .bind("hold released at account closure")
        .execute(&mut *tx)
        .await?;
    }
    let holds = sqlx::query(
        "UPDATE hold_details SET status = 'released', released_by = $2, released_at = now() \
         WHERE account_id = $1 AND status = 'active'",
    )
    .bind(req.account_id)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    let holds_released = holds.rows_affected() as i64;

    // FR-1004: schedules are cancelled — nothing fires against a closed account.
    let schedules = sqlx::query(
        "UPDATE payment_schedules SET status = 'cancelled' \
         WHERE account_id = $1 AND status IN ('active', 'paused')",
    )
    .bind(req.account_id)
    .execute(&mut *tx)
    .await?;
    let schedules_cancelled = schedules.rows_affected() as i64;

    // FR-1004: the residual per currency — and its defined outcome.
    let residual_rows = sqlx::query(
        "SELECT currency, \
           coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) AS booked \
         FROM movements \
         WHERE account_id = $1 AND value_date <= $2 \
           AND status NOT IN ('failed', 'cancelled') \
         GROUP BY currency ORDER BY currency",
    )
    .bind(req.account_id)
    .bind(req.on_date)
    .fetch_all(&mut *tx)
    .await?;

    let mut per_currency = Vec::new();
    for rrow in residual_rows {
        let code: String = rrow.try_get("currency")?;
        let residual: Decimal = rrow.try_get("booked")?;
        let ccy: Currency = code.parse()?;
        let interest_settled = settled
            .iter()
            .find(|(c, _)| c == &code)
            .map(|(_, n)| *n);
        if residual == Decimal::ZERO {
            // FR-216 stated rule: no movement for nothing — the closure
            // record documents the zero, and statement continuity holds
            // because the movements were never touched.
            per_currency.push(CurrencyDisposition {
                currency: ccy,
                residual,
                interest_settled,
                payout_debit_id: None,
                payout_credit_id: None,
                zero_rule_applied: true,
            });
            continue;
        }
        let Some(receiving) = req.residual_account else {
            // Refused inside the transaction — the rollback moves nothing.
            return Err(Error::refused(format!(
                "a residual of {residual} {code} exists — nominate a receiving \
                 account for the payout (FR-1004)"
            )));
        };
        let debit_id = Uuid::now_v7();
        let credit_id = Uuid::now_v7();
        for (id, account, direction, counterpart) in [
            (debit_id, req.account_id, "debit", credit_id),
            (credit_id, receiving, "credit", debit_id),
        ] {
            sqlx::query(
                "INSERT INTO movements (id, account_id, currency, amount, direction, \
                 value_date, booking_date, status, channel, reason, reference, \
                 counterpart_movement_id, initiated_by) \
                 VALUES ($1, $2, $3, $4, $5, $6, $6, 'cleared', 'account-closure', \
                         $7, $8, $9, $10)",
            )
            .bind(id)
            .bind(account)
            .bind(&code)
            .bind(residual)
            .bind(direction)
            .bind(req.on_date)
            .bind("account closure residual payout")
            .bind(format!("closure {}", req.account_id))
            .bind(counterpart)
            .bind(&req.actor)
            .execute(&mut *tx)
            .await?;
        }
        per_currency.push(CurrencyDisposition {
            currency: ccy,
            residual,
            interest_settled,
            payout_debit_id: Some(debit_id),
            payout_credit_id: Some(credit_id),
            zero_rule_applied: false,
        });
    }

    // FR-107: the account becomes closed — no further operation is permitted.
    sqlx::query(
        "UPDATE accounts SET status = 'closed' WHERE id = $1 AND status IN ('open', 'dormant')",
    )
    .bind(req.account_id)
    .execute(&mut *tx)
    .await?;

    // FR-901 (definition of done): closure is recorded and reproducible —
    // the audit carries the whole disposition.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'account_closed', 'account', $2, $3)",
    )
    .bind(&req.actor)
    .bind(req.account_id.to_string())
    .bind(serde_json::json!({
        "on_date": req.on_date.to_string(),
        "residual_account": req.residual_account.map(|r| r.to_string()),
        "per_currency": per_currency.iter().map(|c| serde_json::json!({
            "currency": c.currency.code(),
            "residual": c.residual.to_string(),
            "interest_settled": c.interest_settled.map(|n| n.to_string()),
            "payout_debit_id": c.payout_debit_id.map(|id| id.to_string()),
            "payout_credit_id": c.payout_credit_id.map(|id| id.to_string()),
            "zero_rule_applied": c.zero_rule_applied,
        })).collect::<Vec<_>>(),
        "pending_payments_failed": payments_failed,
        "holds_released": holds_released,
        "schedules_cancelled": schedules_cancelled,
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ClosureResult {
        account_id: req.account_id,
        on_date: req.on_date,
        per_currency,
        pending_payments_failed: payments_failed,
        holds_released,
        schedules_cancelled,
    })
}
