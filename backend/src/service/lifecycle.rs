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

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::balance;
use crate::service::interest::{self, SettleRequest};
use crate::service::outbox;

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

async fn audit(
    pool: &PgPool,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()> {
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
        // WS 2.1: the canonical booked figure (service::balance) — a held
        // reservation debit reduces availability only, never booked.
        let booked = balance::compute_balance_snapshot(pool, account_id, ccy, Some(on_date))
            .await?
            .booked;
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
    /// FR-312: the suspense entry the residual was routed through when
    /// the receiving account is dormant — None for a direct payout.
    pub suspense_id: Option<Uuid>,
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

#[tracing::instrument(skip(pool, req), fields(account_id = %req.account_id))]
pub async fn close_account(pool: &PgPool, req: CloseAccountRequest) -> Result<ClosureResult> {
    // Open the disposition transaction first and lock the closing account
    // (plus any receiving account, sorted by UUID) FOR UPDATE so concurrent
    // closures, freezes, and payouts serialize cleanly.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    if let Some(r) = req.residual_account {
        if r == req.account_id {
            return Err(Error::refused(
                "the receiving account cannot be the account itself (FR-1004)",
            ));
        }
        let t1 = crate::service::tenancy::require_active_account_tenant(&mut *tx, req.account_id)
            .await?;
        crate::db::set_tenant_context(&mut tx, &t1).await?;
        let t2 = crate::service::tenancy::require_active_account_tenant(&mut *tx, r).await?;
        if t1 != t2 {
            return Err(Error::refused(
                "the residual cannot be paid across tenant boundaries (FR-1008)",
            ));
        }
        let (first, second) = if req.account_id < r {
            (req.account_id, r)
        } else {
            (r, req.account_id)
        };
        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(first)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(second)
            .fetch_optional(&mut *tx)
            .await?;
    } else {
        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(req.account_id)
            .fetch_optional(&mut *tx)
            .await?;
    }

    // Lock all balance rows for this account in deterministic currency order.
    sqlx::query("SELECT currency FROM balances WHERE account_id = $1 ORDER BY currency FOR UPDATE")
        .bind(req.account_id)
        .fetch_all(&mut *tx)
        .await?;

    // FR-107: the lifecycle matrix decides — a frozen account is unfrozen
    // first; closure is terminal until Q-33 is answered.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(&mut *tx)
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

    // The currencies the account holds (including 0-balance migrated openings
    // that may carry opening_accrued).
    let currencies: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT currency FROM ( \
           SELECT currency FROM movements WHERE account_id = $1 \
           UNION \
           SELECT currency FROM balances WHERE account_id = $1 \
           UNION \
           SELECT currency FROM migration_openings WHERE account_id = $1 \
         ) c ORDER BY currency",
    )
    .bind(req.account_id)
    .fetch_all(&mut *tx)
    .await?;

    // WS 2.4 / FR-1004: closure safety guards — all evaluated inside tx.
    let mut negatives: Vec<String> = Vec::new();
    for code in &currencies {
        let ccy: Currency = code.parse()?;
        let booked =
            balance::compute_balance_snapshot(&mut *tx, req.account_id, ccy, Some(req.on_date))
                .await?
                .booked;
        if booked < Decimal::ZERO {
            negatives.push(format!("{code} {booked}"));
        }
    }
    if !negatives.is_empty() {
        return Err(Error::refused(format!(
            "cannot close with a negative balance ({}) — fund the account or \
             correct the erroneous debit before closure (FR-1004)",
            negatives.join(", ")
        )));
    }
    let future_dated: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements \
         WHERE account_id = $1 \
           AND (status IN ('cleared', 'received') OR (status = 'held' AND direction = 'credit')) \
           AND (value_date > $2 OR booking_date > $2)",
    )
    .bind(req.account_id)
    .bind(req.on_date)
    .fetch_one(&mut *tx)
    .await?;
    if future_dated > 0 {
        return Err(Error::refused(format!(
            "cannot close as of {}: {future_dated} movement(s) are dated after \
             the closure date — close as of a later date or reverse them first \
             (FR-1004)",
            req.on_date
        )));
    }
    let held_suspense: Vec<(String, i64, Decimal)> = sqlx::query_as(
        "SELECT currency, count(*)::bigint, sum(amount) FROM suspense \
         WHERE account_id = $1 AND status = 'held' \
         GROUP BY currency ORDER BY currency",
    )
    .bind(req.account_id)
    .fetch_all(&mut *tx)
    .await?;
    if !held_suspense.is_empty() {
        let listing: Vec<String> = held_suspense
            .iter()
            .map(|(c, n, t)| format!("{c} {t} ({n} held)"))
            .collect();
        return Err(Error::refused(format!(
            "cannot close with unresolved suspense: {} — resolve or return the \
             held entries before closure (FR-1004)",
            listing.join(", ")
        )));
    }

    if let Some(r) = req.residual_account {
        let rrow = sqlx::query(
            "SELECT a.status, p.eligible_currencies FROM accounts a \
             JOIN products p ON p.id = a.product_id WHERE a.id = $1",
        )
        .bind(r)
        .fetch_optional(&mut *tx)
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
        // Check eligibility only for currencies that actually have non-zero residual or settled interest.
        let mut non_zero_ccies: Vec<String> = Vec::new();
        for code in &currencies {
            let ccy: Currency = code.parse()?;
            let figs =
                balance::compute_balance_snapshot(&mut *tx, req.account_id, ccy, Some(req.on_date))
                    .await?;
            if figs.booked != Decimal::ZERO {
                non_zero_ccies.push(code.clone());
            }
        }
        let missing: Vec<&str> = non_zero_ccies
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

    // FR-608: settle the accrual per currency inside the same closure tx.
    let mut settled: Vec<(String, Decimal)> = Vec::new();
    for code in &currencies {
        let posting = interest::settle_accrued_on_closure_tx(
            &mut tx,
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

    // FR-1004 / TR-22: pending payments fail with a stated reason; their
    // capacity reservations and confirmed funding positions are restored.
    let pending_rows = sqlx::query(
        "SELECT id, reservation_movement_id, funding_reserved, currency FROM payments \
         WHERE account_id = $1 AND status = 'pending' ORDER BY id FOR UPDATE",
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
        let funding_reserved: Option<Decimal> = prow.try_get("funding_reserved")?;
        let currency: String = prow.try_get("currency")?;
        sqlx::query(
            "UPDATE payments SET status = 'failed', failed_at = now(), failure_reason = $2 \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(payment_id)
        .bind(&failure_reason)
        .execute(&mut *tx)
        .await?;
        if let Some(res) = reservation {
            let rel = sqlx::query(
                "UPDATE movements SET status = 'cancelled', reason = $2 \
                 WHERE id = $1 AND status = 'held'",
            )
            .bind(res)
            .bind("account closed; capacity reservation released")
            .execute(&mut *tx)
            .await?;
            if rel.rows_affected() == 1 {
                // WS 2.6 (TR-08): the release flip rides the stream.
                outbox::record(&mut *tx, res, "movement", serde_json::json!({})).await?;
            }
        }
        if let Some(reserved) = funding_reserved {
            sqlx::query(
                "UPDATE funding_positions SET available = available + $1, updated_at = now() \
                 WHERE currency = $2 AND tenant_key = (SELECT pr.tenant_key \
                   FROM accounts a JOIN products pr ON pr.id = a.product_id \
                   WHERE a.id = $3)",
            )
            .bind(reserved)
            .bind(&currency)
            .bind(req.account_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO payment_events (id, payment_id, event_type, occurred_at, detail) \
             VALUES ($1, $2, 'closure_failure', now(), $3)",
        )
        .bind(Uuid::now_v7())
        .bind(payment_id)
        .bind(serde_json::json!({ "reason": failure_reason }))
        .execute(&mut *tx)
        .await?;
        payments_failed += 1;
    }

    // FR-304 / FR-1004: holds are released — held credits (deposit holds)
    // clear into the residual, while held debits (migration holds) are
    // cancelled so they do not subtract from booked funds!
    let held_movements: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT hd.movement_id, m.direction FROM hold_details hd \
         JOIN movements m ON m.id = hd.movement_id \
         WHERE hd.account_id = $1 AND hd.status = 'active' AND hd.movement_id IS NOT NULL \
         FOR UPDATE OF m",
    )
    .bind(req.account_id)
    .fetch_all(&mut *tx)
    .await?;
    for (mid, direction) in held_movements {
        let target_status = if direction == "debit" {
            "cancelled"
        } else {
            "cleared"
        };
        let upd = sqlx::query(
            "UPDATE movements SET status = $2, reason = $3 \
             WHERE id = $1 AND status = 'held'",
        )
        .bind(mid)
        .bind(target_status)
        .bind("hold released at account closure")
        .execute(&mut *tx)
        .await?;
        if upd.rows_affected() == 1 {
            // WS 2.6 (TR-08): the hold release rides the stream.
            outbox::record(&mut *tx, mid, "movement", serde_json::json!({})).await?;
        }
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
    // WS 2.1: the residual reads the same canonical booked figure per
    // currency (service::balance), inside the disposition transaction.
    let residual_ccies: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT currency FROM movements \
         WHERE account_id = $1 AND value_date <= $2 \
         ORDER BY currency",
    )
    .bind(req.account_id)
    .bind(req.on_date)
    .fetch_all(&mut *tx)
    .await?;

    let mut per_currency = Vec::with_capacity(residual_ccies.len());
    for code in residual_ccies {
        let ccy: Currency = code.parse()?;
        let residual =
            balance::compute_balance_snapshot(&mut *tx, req.account_id, ccy, Some(req.on_date))
                .await?
                .booked;
        let interest_settled = settled.iter().find(|(c, _)| c == &code).map(|(_, n)| *n);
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
                suspense_id: None,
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
        // FR-312: a dormant receiver cannot take a direct credit — the
        // residual is routed through a held suspense entry against the
        // receiver and lands when the account is reactivated. The status
        // is re-read on this transaction: the pool-level check above is
        // advisory, this read is authoritative.
        let receiver_status: String =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
                .bind(receiving)
                .fetch_one(&mut *tx)
                .await?;
        if receiver_status == "dormant" {
            let suspense_id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO suspense (id, account_id, currency, amount, value_date, \
                 reason, status) \
                 VALUES ($1, $2, $3, $4, $5, $6, 'held')",
            )
            .bind(suspense_id)
            .bind(receiving)
            .bind(&code)
            .bind(residual)
            .bind(req.on_date)
            .bind(
                "account closure residual routed through suspense — receiving \
                 account dormant (FR-312)",
            )
            .execute(&mut *tx)
            .await?;
            let debit_id = Uuid::now_v7();
            let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
                &mut tx,
                debit_id,
                req.account_id,
                &code,
                residual,
                "debit",
                req.on_date,
                req.on_date,
            )
            .await?;
            sqlx::query(
                "INSERT INTO movements (id, account_id, currency, amount, direction, \
                 value_date, booking_date, status, channel, reason, reference, \
                 counterpart_movement_id, initiated_by, chain_seq, row_mac) \
                 VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'account-closure', \
                         $6, $7, NULL, $8, $9, $10)",
            )
            .bind(debit_id)
            .bind(req.account_id)
            .bind(&code)
            .bind(residual)
            .bind(req.on_date)
            .bind("account closure residual routed to suspense (FR-312)")
            .bind(format!("closure {}", req.account_id))
            .bind(&req.actor)
            .bind(chain_seq)
            .bind(row_mac)
            .execute(&mut *tx)
            .await?;
            // WS 2.6 (TR-08): the routed residual rides the stream —
            // the event names the suspense entry it lands in.
            outbox::record(
                &mut *tx,
                debit_id,
                "account-closure",
                serde_json::json!({
                    "suspense_id": suspense_id,
                    "receiving_account": receiving,
                }),
            )
            .await?;
            per_currency.push(CurrencyDisposition {
                currency: ccy,
                residual,
                interest_settled,
                payout_debit_id: Some(debit_id),
                payout_credit_id: None,
                suspense_id: Some(suspense_id),
                zero_rule_applied: false,
            });
            continue;
        }
        if receiver_status != "open" {
            return Err(Error::refused(format!(
                "the receiving account is {receiver_status}; residuals need an \
                 open or dormant receiving account (FR-1004)"
            )));
        }
        let debit_id = Uuid::now_v7();
        let credit_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
             VALUES ($1, $2, 'auto_created', $3, $4) \
             ON CONFLICT (account_id, currency) DO NOTHING",
        )
        .bind(receiving)
        .bind(&code)
        .bind(req.on_date)
        .bind(crate::service::accounts::market_marker(ccy))
        .execute(&mut *tx)
        .await?;
        for (id, account, direction, counterpart) in [
            (debit_id, req.account_id, "debit", credit_id),
            (credit_id, receiving, "credit", debit_id),
        ] {
            let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
                &mut tx,
                id,
                account,
                &code,
                residual,
                direction,
                req.on_date,
                req.on_date,
            )
            .await?;
            sqlx::query(
                "INSERT INTO movements (id, account_id, currency, amount, direction, \
                 value_date, booking_date, status, channel, reason, reference, \
                 counterpart_movement_id, initiated_by, chain_seq, row_mac) \
                 VALUES ($1, $2, $3, $4, $5, $6, $6, 'cleared', 'account-closure', \
                         $7, $8, $9, $10, $11, $12)",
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
            .bind(chain_seq)
            .bind(row_mac)
            .execute(&mut *tx)
            .await?;
            // WS 2.6 (TR-08): both payout legs ride the stream.
            outbox::record(
                &mut *tx,
                id,
                "account-closure",
                serde_json::json!({"counterpart_movement_id": counterpart}),
            )
            .await?;
        }
        per_currency.push(CurrencyDisposition {
            currency: ccy,
            residual,
            interest_settled,
            payout_debit_id: Some(debit_id),
            payout_credit_id: Some(credit_id),
            suspense_id: None,
            zero_rule_applied: false,
        });
    }

    // FR-107: the account becomes closed — no further operation is permitted.
    let closed = sqlx::query(
        "UPDATE accounts SET status = 'closed' WHERE id = $1 AND status IN ('open', 'dormant')",
    )
    .bind(req.account_id)
    .execute(&mut *tx)
    .await?;
    if closed.rows_affected() != 1 {
        return Err(Error::refused(
            "account status changed concurrently; closure aborted",
        ));
    }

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
            "suspense_id": c.suspense_id.map(|id| id.to_string()),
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

// ---------------------------------------------------------------------------
// FR-1005: dormancy — disclosed policy, notice first, account-level,
// reactivation defined, escheatment surfaced but never silent.
// ---------------------------------------------------------------------------

pub async fn set_dormancy_setting(
    pool: &PgPool,
    setting: &str,
    value: serde_json::Value,
    actor: &str,
) -> Result<()> {
    set_dormancy_setting_in_tenant(pool, "platform", setting, value, actor).await
}

pub async fn set_dormancy_setting_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    setting: &str,
    value: serde_json::Value,
    actor: &str,
) -> Result<()> {
    crate::service::tenancy::require_active_tenant(pool, tenant_key).await?;
    sqlx::query(
        "INSERT INTO dormancy_settings (tenant_key, setting, value, updated_at, actor) \
         VALUES ($1, $2, $3, now(), $4) \
         ON CONFLICT (tenant_key, setting) DO UPDATE \
         SET value = $3, updated_at = now(), actor = $4",
    )
    .bind(tenant_key)
    .bind(setting)
    .bind(&value)
    .bind(actor)
    .execute(pool)
    .await?;
    audit(
        pool,
        actor,
        "dormancy_setting_set",
        "dormancy_policy",
        setting,
        serde_json::json!({ "setting": setting, "value": value }),
    )
    .await?;
    Ok(())
}

async fn get_dormancy_int(pool: &PgPool, tenant_key: &str, key: &str) -> Result<Option<i64>> {
    let value: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT value FROM dormancy_settings WHERE tenant_key = $1 AND setting = $2",
    )
    .bind(tenant_key)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(value.and_then(|v| v.as_i64()))
}

/// Whole calendar months from `from` to `to` — day-aware.
fn whole_months(from: NaiveDate, to: NaiveDate) -> i64 {
    let months =
        i64::from(to.year() - from.year()) * 12 + i64::from(to.month()) - i64::from(from.month());
    months - i64::from(to.day() < from.day())
}

#[derive(Debug)]
pub struct DormancyScanResult {
    /// Accounts a dormancy notice was issued for.
    pub noticed: Vec<Uuid>,
    /// Accounts that became dormant.
    pub made_dormant: Vec<Uuid>,
    /// Accounts surfaced as escheatment candidates — surfaced, never moved.
    pub escheat_candidates: Vec<Uuid>,
}

pub async fn scan_dormancy(
    pool: &PgPool,
    as_of: NaiveDate,
    actor: &str,
) -> Result<DormancyScanResult> {
    let tenants: Vec<String> = sqlx::query_scalar(
        "SELECT tenant_key FROM tenants WHERE status = 'active' ORDER BY tenant_key",
    )
    .fetch_all(pool)
    .await?;
    let mut merged = DormancyScanResult {
        noticed: Vec::new(),
        made_dormant: Vec::new(),
        escheat_candidates: Vec::new(),
    };
    for tenant in tenants {
        let r = scan_dormancy_tenant(pool, &tenant, as_of, actor).await?;
        merged.noticed.extend(r.noticed);
        merged.made_dormant.extend(r.made_dormant);
        merged.escheat_candidates.extend(r.escheat_candidates);
    }
    Ok(merged)
}

async fn scan_dormancy_tenant(
    pool: &PgPool,
    tenant_key: &str,
    as_of: NaiveDate,
    actor: &str,
) -> Result<DormancyScanResult> {
    let mut result = DormancyScanResult {
        noticed: Vec::new(),
        made_dormant: Vec::new(),
        escheat_candidates: Vec::new(),
    };

    // The policy must be disclosed and complete — inert otherwise
    // (the A-17 precedent: never a silent platform default).
    let (Some(trigger), Some(notice_days)) = (
        get_dormancy_int(pool, tenant_key, "trigger_inactive_months").await?,
        get_dormancy_int(pool, tenant_key, "notice_period_days").await?,
    ) else {
        return Ok(result);
    };
    let escheat_months = get_dormancy_int(pool, tenant_key, "escheat_after_months").await?;

    let accounts = sqlx::query(
        "SELECT a.id, a.status, a.opened_on, a.dormant_since, a.reactivated_on FROM accounts a \
         JOIN products p ON p.id = a.product_id \
         WHERE a.status IN ('open', 'dormant') AND p.tenant_key = $1 ORDER BY a.id",
    )
    .bind(tenant_key)
    .fetch_all(pool)
    .await?;
    for acct in accounts {
        let id: Uuid = acct.try_get("id")?;
        let status: String = acct.try_get("status")?;
        let opened_on: NaiveDate = acct.try_get("opened_on")?;
        let dormant_since: Option<NaiveDate> = acct.try_get("dormant_since")?;

        // Account-level last activity: customer-initiated, non-failed
        // movements only (FR-1005 — dormancy is account-level even where
        // activity exists in only one currency). System postings (fees,
        // interest) and failed/cancelled movements are not customer
        // activity — they never hold an account open (WS 2.4).
        let last_activity: Option<NaiveDate> = sqlx::query_scalar(
            "SELECT max(value_date) FROM movements \
             WHERE account_id = $1 \
               AND (channel IS NULL OR channel NOT IN \
                    ('fee', 'fee-waiver', 'interest-capitalisation', \
                     'interest-settlement', 'interest-reversal')) \
               AND status NOT IN ('failed', 'cancelled')",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        let reactivated_on: Option<NaiveDate> = acct.try_get("reactivated_on")?;
        // FR-1005: a reactivation counts as the start of a fresh episode.
        let last_activity = [Some(last_activity.unwrap_or(opened_on)), reactivated_on]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(opened_on);

        match status.as_str() {
            "open" => {
                // A notice issued before the latest activity is stale —
                // the episode broke.
                sqlx::query(
                    "UPDATE dormancy_notices SET closed_on = $2, close_reason = $3 \
                     WHERE account_id = $1 AND closed_on IS NULL AND issued_on <= $2",
                )
                .bind(id)
                .bind(last_activity)
                .bind("activity recorded after notice")
                .execute(pool)
                .await?;

                if whole_months(last_activity, as_of) < trigger {
                    continue;
                }
                // The notice covering this episode?
                let covering: Option<(Uuid, NaiveDate)> = sqlx::query_as(
                    "SELECT id, issued_on FROM dormancy_notices \
                     WHERE account_id = $1 AND closed_on IS NULL AND issued_on > $2 \
                     ORDER BY issued_on DESC LIMIT 1",
                )
                .bind(id)
                .bind(last_activity)
                .fetch_optional(pool)
                .await?;
                match covering {
                    None => {
                        let escheat_clause = escheat_months
                            .map(|m| {
                                format!(
                                    " Escheatment consideration begins after {m} months \
                                 of dormancy; it is surfaced with its cause, never silent."
                                )
                            })
                            .unwrap_or_default();
                        let notice_text = format!(
                            "dormancy policy: no activity on this account since \
                         {last_activity}. After {trigger} months of inactivity this \
                         notice was issued; after {notice_days} more days the account \
                         becomes dormant, with the FR-107 restrictions (inbound only). \
                         Reactivation is a defined operation — contact us.\
                         {escheat_clause}"
                        );
                        sqlx::query(
                            "INSERT INTO dormancy_notices (id, account_id, issued_on, \
                             issued_by, notice_text) \
                             VALUES ($1, $2, $3, $4, $5)",
                        )
                        .bind(Uuid::now_v7())
                        .bind(id)
                        .bind(as_of)
                        .bind(actor)
                        .bind(&notice_text)
                        .execute(pool)
                        .await?;
                        audit(
                            pool,
                            actor,
                            "dormancy_notice_issued",
                            "account",
                            &id.to_string(),
                            serde_json::json!({
                                "last_activity": last_activity.to_string(),
                                "trigger_inactive_months": trigger,
                                "notice_period_days": notice_days,
                                "issued_on": as_of.to_string(),
                            }),
                        )
                        .await?;
                        result.noticed.push(id);
                    }
                    Some((_notice_id, issued_on))
                        if (as_of - issued_on).num_days() >= notice_days =>
                    {
                        sqlx::query(
                            "UPDATE accounts SET status = 'dormant', dormant_since = $2 \
                             WHERE id = $1 AND status = 'open'",
                        )
                        .bind(id)
                        .bind(as_of)
                        .execute(pool)
                        .await?;
                        audit(
                            pool,
                            actor,
                            "account_dormant",
                            "account",
                            &id.to_string(),
                            serde_json::json!({
                                "last_activity": last_activity.to_string(),
                                "dormant_since": as_of.to_string(),
                            }),
                        )
                        .await?;
                        result.made_dormant.push(id);
                    }
                    Some(_) => {}
                }
            }
            "dormant" => {
                // FR-1005: escheatment — surfaced with its cause, never
                // silently moved. The transfer itself is a documented
                // boundary (regulatory registry integration).
                if let (Some(escheat), Some(since)) = (escheat_months, dormant_since)
                    && whole_months(since, as_of) >= escheat
                    && last_activity <= since
                {
                    audit(
                        pool,
                        actor,
                        "escheatment_candidate",
                        "account",
                        &id.to_string(),
                        serde_json::json!({
                            "dormant_since": since.to_string(),
                            "last_activity": last_activity.to_string(),
                            "escheat_after_months": escheat,
                        }),
                    )
                    .await?;
                    result.escheat_candidates.push(id);
                }
            }
            _ => {}
        }
    }
    Ok(result)
}

#[derive(Debug)]
pub struct ReactivateRequest {
    pub account_id: Uuid,
    pub actor: String,
    pub reason: String,
    pub on_date: NaiveDate,
}

/// FR-1005: reactivation is a defined operation — the account returns to
/// open, the notice closes, and the episode clock restarts honestly.
pub async fn reactivate_account(pool: &PgPool, req: ReactivateRequest) -> Result<()> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation("a reactivation needs a reason (FR-1005)"));
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("dormant") => {}
        Some(other) => {
            return Err(Error::refused(format!(
                "the account is {other}; only a dormant account is reactivated (FR-1005)"
            )));
        }
        None => return Err(Error::NotFound(format!("account {}", req.account_id))),
    }
    sqlx::query(
        "UPDATE accounts SET status = 'open', dormant_since = NULL, reactivated_on = $2 \
         WHERE id = $1 AND status = 'dormant'",
    )
    .bind(req.account_id)
    .bind(req.on_date)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE dormancy_notices SET closed_on = $2, close_reason = $3 \
         WHERE account_id = $1 AND closed_on IS NULL",
    )
    .bind(req.account_id)
    .bind(req.on_date)
    .bind(req.reason.trim())
    .execute(pool)
    .await?;
    audit(
        pool,
        &req.actor,
        "account_reactivated",
        "account",
        &req.account_id.to_string(),
        serde_json::json!({
            "reason": req.reason.trim(),
            "on_date": req.on_date.to_string(),
        }),
    )
    .await?;
    Ok(())
}
