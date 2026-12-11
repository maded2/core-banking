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
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::Result;
use crate::model::Direction;
use crate::money::Currency;
use crate::service::deposits::{fetch_movement, MOVEMENT_COLS};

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
    /// FR-702: every figure states which balance it is.
    pub basis: String,
}

const BASIS: &str = "booked counts every movement except failed and cancelled; \
     available is booked minus held and pending (received) amounts; \
     held and pending are shown separately so no figure is bare 'balance'; \
     accrued interest is shown separately, unrounded, and is not part of \
     booked until it is capitalised";

/// Snapshot of booked/available/held/pending for movements value-dated on
/// or before `on` (FR-706 temporal view; FR-302 classification).
async fn snapshot(pool: &PgPool, account_id: Uuid, currency: Currency, on: NaiveDate) -> Result<BalanceSnapshot> {
    let row = sqlx::query(
        "SELECT \
           coalesce(sum(CASE WHEN direction = 'credit' \
                             AND status NOT IN ('failed','cancelled') \
                             THEN amount ELSE 0 END), 0) AS credit_sum, \
           coalesce(sum(CASE WHEN direction = 'debit' \
                             AND status NOT IN ('failed','cancelled') \
                             THEN amount ELSE 0 END), 0) AS debit_sum, \
           coalesce(sum(CASE WHEN status = 'held' THEN amount ELSE 0 END), 0) AS held, \
           coalesce(sum(CASE WHEN status = 'received' THEN amount ELSE 0 END), 0) AS pending \
         FROM movements \
         WHERE account_id = $1 AND currency = $2 AND value_date <= $3",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(on)
    .fetch_one(pool)
    .await?;

    let credit: Decimal = row.try_get("credit_sum")?;
    let debit: Decimal = row.try_get("debit_sum")?;
    let held: Decimal = row.try_get("held")?;
    let pending: Decimal = row.try_get("pending")?;

    let booked = credit - debit;
    let available = booked - held - pending;
    // FR-206a / FR-607: accrued-but-not-capitalised interest, unrounded and
    // distinct — it is not part of booked until capitalised (FR-608).
    let accrued_interest: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(accrued_amount), 0) FROM interest_accruals \
         WHERE account_id = $1 AND currency = $2 AND accrual_date <= $3",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(on)
    .fetch_one(pool)
    .await?;
    let negative_debt = (booked < Decimal::ZERO).then(|| {
        format!(
            "your {currency} balance is negative ({booked} {currency}): \
             this is a debt you owe the bank, disclosed as a transient negative balance"
        )
    });

    Ok(BalanceSnapshot {
        booked,
        available,
        held,
        pending,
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
    // Opening: everything value-dated before the period starts.
    let opening = snapshot(pool, req.account_id, req.currency, req.from - chrono::Duration::days(1))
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
        let affects_booked = !matches!(
            movement.status,
            crate::model::MovementStatus::Failed | crate::model::MovementStatus::Cancelled
        );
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

    Ok(Statement {
        account_id: req.account_id,
        currency: req.currency,
        from: req.from,
        to: req.to,
        opening,
        closing,
        lines,
        basis: BASIS.to_string(),
    })
}
