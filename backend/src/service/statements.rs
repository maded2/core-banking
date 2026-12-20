//! Statements (US-004, Epic 0).
//!
//! Realises: FR-903 (statement for any period and currency: opening,
//! closing, all movements including failed/cancelled/reversed), FR-703
//! (movements reconcile to the booked balance for any date range),
//! FR-701/FR-702 (every displayed balance states which balance it is),
//! FR-706 (balance and state as of any past date), FR-211 (transient
//! negative disclosed as debt).
//!
//! Epic 0 semantics: the period view filters movements by value date;
//! lifecycle classification (received/held/cleared/failed/...) uses the
//! movement's current status. True point-in-time status history arrives
//! with the evidence stories.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::model::Direction;
use crate::money::Currency;
use crate::service::balance;
use crate::service::deposits::{MOVEMENT_COLS, fetch_movement};

#[derive(Debug)]
pub struct StatementRequest {
    pub account_id: Uuid,
    pub currency: Currency,
    pub from: NaiveDate,
    pub to: NaiveDate,
}

/// A balance snapshot that states *which* balance it is (FR-701, FR-702).
#[derive(Debug)]
pub struct BalanceSnapshot {
    pub booked: Decimal,
    pub available: Decimal,
    pub held: Decimal,
    pub pending: Decimal,
    /// FR-206a / FR-607: accrued-but-not-capitalised interest, unrounded.
    /// Distinct from booked and from any credited (rounded) figure; it
    /// enters the balance only when capitalised (FR-608, US-402).
    pub accrued_interest: Decimal,
    /// FR-211: a transient negative is disclosed as a debt.
    pub negative_debt: Option<String>,
}

/// One statement line: the movement plus its effect on the booked balance.
#[derive(Debug)]
pub struct StatementLine {
    pub movement: crate::model::Movement,
    /// False for failed/cancelled movements: shown, but never counted.
    pub affects_booked: bool,
    /// Booked balance after this movement — the reconciliation rail (FR-703).
    pub running_booked: Decimal,
}

#[derive(Debug)]
pub struct Statement {
    pub account_id: Uuid,
    pub currency: Currency,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub opening: BalanceSnapshot,
    pub closing: BalanceSnapshot,
    pub lines: Vec<StatementLine>,
    /// FR-903: fees disclosed in the period — every payment whose
    /// capacity reservation is value-dated in the period, whatever the
    /// payment's outcome (disclosure omits nothing).
    pub fees: Decimal,
    /// FR-903: tax withheld in the period — the withholding of every
    /// capitalisation whose period ends inside the window.
    pub tax_withheld: Decimal,
    /// FR-702: every figure states which balance it is.
    pub basis: String,
}

const BASIS: &str = "booked counts every arrival and every cleared departure — \
     held and received debits reduce availability only, never booked; \
     available is booked minus held, pending credits and pending debits, \
     each subtracted once; held and pending are shown separately so no \
     figure is bare 'balance'; accrued interest is shown separately, \
     unrounded, and is not part of booked until it is capitalised";

/// Snapshot of booked/available/held/pending for movements value-dated on
/// or before `on` (FR-706 temporal view; FR-302 classification).
async fn snapshot(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
    on: NaiveDate,
) -> Result<BalanceSnapshot> {
    // WS 2.1: one truth — the shared canonical formula (service::balance),
    // value-dated by `on`. The old inline SQL counted held reservation
    // debits against booked and subtracted them again via `held`.
    let figs = balance::compute_balance_snapshot(pool, account_id, currency, Some(on)).await?;
    let booked = figs.booked;
    let available = figs.available;
    // FR-206a / FR-607: accrued-but-not-capitalised interest, unrounded and
    // distinct — it is not part of booked until capitalised (FR-608). One
    // truth: the same figure the interest engine reports, restatement
    // adjustments included (FR-603).
    let accrued_interest =
        crate::service::interest::accrued_interest(pool, account_id, currency, on).await?;
    let negative_debt = (booked < Decimal::ZERO).then(|| {
        format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance"
        )
    });

    Ok(BalanceSnapshot {
        booked,
        available,
        held: figs.held,
        pending: figs.pending,
        accrued_interest,
        negative_debt,
    })
}

/// FR-706: the balance and state as of any past date.
pub async fn balance_as_of(
    pool: &PgPool,
    account_id: Uuid,
    currency: Currency,
    on: NaiveDate,
) -> Result<BalanceSnapshot> {
    snapshot(pool, account_id, currency, on).await
}

/// FR-903: statement for any period and currency — opening, closing, and
/// every movement in the period including failed, cancelled and reversed
/// items. FR-703: the running booked figure reconciles line by line.
pub async fn statement(pool: &PgPool, req: StatementRequest) -> Result<Statement> {
    if req.from > req.to {
        return Err(Error::validation(
            "a statement period must not end before it starts (FR-903)",
        ));
    }
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Err(Error::NotFound(format!("account {}", req.account_id)));
    }
    // Opening: everything value-dated before the period starts.
    let opening = snapshot(
        pool,
        req.account_id,
        req.currency,
        req.from - chrono::Duration::days(1),
    )
    .await?;
    // Closing: everything value-dated up to the period end.
    let closing = snapshot(pool, req.account_id, req.currency, req.to).await?;

    // Every movement in the period, value-dated, in order. Failed,
    // cancelled and reversed items are shown — history omits nothing.
    let rows = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS} FROM movements \
         WHERE account_id = $1 AND currency = $2 \
           AND value_date >= $3 AND value_date <= $4 \
         ORDER BY value_date, recorded_at, id"
    ))
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.from)
    .bind(req.to)
    .fetch_all(pool)
    .await?;

    let mut lines = Vec::with_capacity(rows.len());
    let mut running = opening.booked;
    for row in &rows {
        let movement = fetch_movement(row)?;
        // WS 2.1 canonical booked: held and received debits reduce
        // availability only — they never enter the running booked figure.
        let finalised = !matches!(
            movement.status,
            crate::model::MovementStatus::Failed | crate::model::MovementStatus::Cancelled
        );
        let affects_booked = finalised
            && (matches!(movement.direction, Direction::Credit)
                || !matches!(
                    movement.status,
                    crate::model::MovementStatus::Held | crate::model::MovementStatus::Received
                ));
        if affects_booked {
            let sign = if movement.direction == Direction::Credit {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            running += sign * movement.amount;
        }
        lines.push(StatementLine {
            movement,
            affects_booked,
            running_booked: running,
        });
    }

    // FR-903 / WS 2.1: fees — scoped to the statement currency: captured
    // or live payment fees (a failed payment's reservation is released,
    // its fee never captured), plus fee-engine charges (channel 'fee')
    // net of waivers (channel 'fee-waiver').
    let fees: Decimal = sqlx::query_scalar(
        "SELECT coalesce(( \
           SELECT sum(p.fee_total) FROM payments p \
             JOIN movements m ON m.id = p.reservation_movement_id \
            WHERE m.account_id = $1 AND p.currency = $2 AND p.status <> 'failed' \
              AND m.value_date >= $3 AND m.value_date <= $4), 0) \
         + coalesce(( \
           SELECT sum(m.amount) FROM movements m \
            WHERE m.account_id = $1 AND m.currency = $2 AND m.channel = 'fee' \
              AND m.status NOT IN ('failed','cancelled') \
              AND m.value_date >= $3 AND m.value_date <= $4), 0) \
         - coalesce(( \
           SELECT sum(m.amount) FROM movements m \
            WHERE m.account_id = $1 AND m.currency = $2 AND m.channel = 'fee-waiver' \
              AND m.status NOT IN ('failed','cancelled') \
              AND m.value_date >= $3 AND m.value_date <= $4), 0)",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.from)
    .bind(req.to)
    .fetch_one(pool)
    .await?;

    // FR-903: tax withheld — capitalisations whose period ends in the window.
    let tax_withheld: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(ip.withholding), 0) FROM interest_postings ip \
         WHERE ip.account_id = $1 AND ip.currency = $2 \
           AND ip.period_end >= $3 AND ip.period_end <= $4 \
           AND NOT EXISTS (SELECT 1 FROM interest_adjustments ia \
                           WHERE ia.kind = 'posting_reversal' AND ia.target_id = ip.id)",
    )
    .bind(req.account_id)
    .bind(req.currency.code())
    .bind(req.from)
    .bind(req.to)
    .fetch_one(pool)
    .await?;

    Ok(Statement {
        account_id: req.account_id,
        currency: req.currency,
        from: req.from,
        to: req.to,
        opening,
        closing,
        lines,
        fees,
        tax_withheld,
        basis: BASIS.to_string(),
    })
}

// ---------------------------------------------------------------------------
// FR-210: the consolidated view — its basis is always stated.
// ---------------------------------------------------------------------------

/// A consolidated statement: every currency the account holds, stated
/// separately, plus a consolidated figure whose basis is stated (FR-210).
#[derive(Debug)]
pub struct ConsolidatedStatement {
    pub account_id: Uuid,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub consolidation_currency: Currency,
    pub per_currency: Vec<Statement>,
    /// Closing booked balances converted on the stated basis.
    pub booked_total: Decimal,
    /// FR-210: the consolidation basis, stated — never implicit.
    pub basis: String,
}

pub async fn consolidated_statement(
    pool: &PgPool,
    account_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
    consolidation_currency: Currency,
) -> Result<ConsolidatedStatement> {
    let currencies: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT currency FROM movements WHERE account_id = $1 ORDER BY currency",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;

    let mut per_currency = Vec::new();
    let mut booked_total = Decimal::ZERO;
    let mut conversions = Vec::new();
    for code in currencies {
        let ccy: Currency = code.parse()?;
        let st = statement(
            pool,
            StatementRequest {
                account_id,
                currency: ccy,
                from,
                to,
            },
        )
        .await?;
        let closing = st.closing.booked;
        if ccy.code() == consolidation_currency.code() {
            booked_total += closing;
        } else {
            // FR-208 / FR-210: the defined basis — the directional fx_rates
            // pair as of the period end. A missing rate fails closed: an
            // unevaluable currency is never hidden inside a total.
            let rate: Option<Decimal> = sqlx::query_scalar(
                "SELECT rate FROM fx_rates WHERE from_ccy = $1 AND to_ccy = $2 \
                 AND tenant_key = (SELECT p.tenant_key FROM accounts a \
                   JOIN products p ON p.id = a.product_id WHERE a.id = $3)",
            )
            .bind(ccy.code())
            .bind(consolidation_currency.code())
            .bind(account_id)
            .fetch_optional(pool)
            .await?;
            let rate = rate.ok_or_else(|| {
                Error::refused(format!(
                    "cannot consolidate {ccy} into {}: no {ccy}→{} conversion rate \
                     on the fx_rates basis (FR-208, FR-210)",
                    consolidation_currency, consolidation_currency
                ))
            })?;
            conversions.push(format!("{ccy}→{} at {rate}", consolidation_currency));
            booked_total += closing * rate;
        }
        per_currency.push(st);
    }

    let extra = if conversions.is_empty() {
        " — no conversion was needed".to_string()
    } else {
        format!(" — converted: {}", conversions.join(", "))
    };
    let basis = format!(
        "consolidation basis: each currency's closing booked balance converted to {} \
         at the directional fx_rates rate as of {to} (FR-208, FR-210){extra}; the \
         per-currency statements above are the primary disclosure",
        consolidation_currency
    );

    Ok(ConsolidatedStatement {
        account_id,
        from,
        to,
        consolidation_currency,
        per_currency,
        booked_total,
        basis,
    })
}

// ---------------------------------------------------------------------------
// FR-908 / FR-907: customer-initiated search and export.
// ---------------------------------------------------------------------------

/// FR-908: every filter optional — a customer's search omits nothing by
/// construction; every outcome is retrievable (FR-907: retention in usable
/// form; movements are append-only and never purged in this skeleton).
#[derive(Debug)]
pub struct SearchRequest {
    pub account_id: Uuid,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub currency: Option<Currency>,
    pub direction: Option<Direction>,
    pub status: Option<String>,
}

pub async fn search_transactions(
    pool: &PgPool,
    req: SearchRequest,
) -> Result<Vec<crate::model::Movement>> {
    let status = match req.status.as_deref() {
        Some(s) => Some(
            crate::model::MovementStatus::parse(s)
                .ok_or_else(|| Error::validation(format!("unknown movement status '{s}'")))?
                .as_str()
                .to_string(),
        ),
        None => None,
    };
    let rows = sqlx::query(&format!(
        "SELECT {MOVEMENT_COLS} FROM movements \
         WHERE account_id = $1 AND value_date >= $2 AND value_date <= $3 \
           AND ($4::text IS NULL OR currency = $4) \
           AND ($5::text IS NULL OR direction = $5) \
           AND ($6::text IS NULL OR status = $6) \
         ORDER BY value_date, recorded_at, id \
         LIMIT 1000"
    ))
    .bind(req.account_id)
    .bind(req.from)
    .bind(req.to)
    .bind(req.currency.map(|c| c.code().to_string()))
    .bind(req.direction.map(|dr| dr.as_str().to_string()))
    .bind(status)
    .fetch_all(pool)
    .await?;
    rows.iter().map(fetch_movement).collect()
}

/// FR-908 / FR-907: export — the statement in machine-readable form,
/// retrievable long after the fact, in usable form.
pub async fn export_statement(pool: &PgPool, req: StatementRequest) -> Result<serde_json::Value> {
    let st = statement(pool, req).await?;
    let snap = |s: &BalanceSnapshot| {
        serde_json::json!({
            "booked": s.booked.to_string(),
            "available": s.available.to_string(),
            "held": s.held.to_string(),
            "pending": s.pending.to_string(),
            "accrued_interest": s.accrued_interest.to_string(),
            "negative_debt": s.negative_debt,
        })
    };
    let lines: Vec<serde_json::Value> = st
        .lines
        .iter()
        .map(|line| {
            serde_json::json!({
                "movement_id": line.movement.id.to_string(),
                "direction": line.movement.direction.as_str(),
                "amount": line.movement.amount.to_string(),
                "currency": line.movement.currency.code(),
                "value_date": line.movement.value_date.to_string(),
                "booking_date": line.movement.booking_date.to_string(),
                "status": line.movement.status.as_str(),
                "channel": line.movement.channel,
                "counterparty": line.movement.counterparty,
                "reason": line.movement.reason,
                "reference": line.movement.reference,
                "affects_booked": line.affects_booked,
                "running_booked": line.running_booked.to_string(),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "account_id": st.account_id.to_string(),
        "currency": st.currency.code(),
        "from": st.from.to_string(),
        "to": st.to.to_string(),
        "opening": snap(&st.opening),
        "closing": snap(&st.closing),
        "fees": st.fees.to_string(),
        "tax_withheld": st.tax_withheld.to_string(),
        "basis": st.basis,
        "lines": lines,
    }))
}
