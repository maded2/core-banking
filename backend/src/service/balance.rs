//! The one truth for balance figures (implementation-plan WS 2.1).
//!
//! Every consumer — the current view (`deposits::balance_view`), the
//! temporal snapshot (`statements`), the interest basis, the
//! conditional-fee threshold and the closure preview/residual — computes
//! booked/available through this single helper. Before WS 2.1 the surfaces
//! carried separate inline SQL and diverged: a payment reservation is a
//! held debit (TR-22), the snapshot counted it against booked while the
//! current view did not — and then subtracted `held` again, double-counting
//! the reservation against available.
//!
//! Canonical formula (FR-302 / FR-701 / FR-703 / TR-22):
//!   booked    = credits not failed/cancelled
//!             − debits not failed/cancelled/held/received
//!   available = booked − held − pending credits − pending debits
//!
//! Money committed out but not final (held reservations, received debits)
//! reduces availability only — it is not booked. Each bucket is subtracted
//! exactly once.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{Postgres, Row};
use uuid::Uuid;

use crate::error::Result;
use crate::money::Currency;

/// The five distinguishable figures, computed identically everywhere.
#[derive(Debug, Clone, Copy)]
pub struct BalanceFigures {
    pub booked: Decimal,
    pub available: Decimal,
    /// All held amounts (credits and debits).
    pub held: Decimal,
    /// Received credits.
    pub pending: Decimal,
    /// Received debits — money committed out but not yet final.
    pub pending_debits: Decimal,
}

/// Pure canonical balance equation (FR-302 / FR-701 / FR-703 / TR-22):
///   `booked    = credit - debit`
///   `available = booked - held - pending - pending_debits`
pub fn compute_balance_figures(
    credit: Decimal,
    debit: Decimal,
    held: Decimal,
    pending: Decimal,
    pending_debits: Decimal,
) -> BalanceFigures {
    let booked = credit - debit;
    let available = booked - held - pending - pending_debits;
    BalanceFigures {
        booked,
        available,
        held,
        pending,
        pending_debits,
    }
}

/// Compute the canonical balance figures for one account and currency,
/// optionally value-dated (`as_of`: movements with `value_date <= as_of`
/// only; `None` = everything — the current view). Accepts any SQLx
/// executor, so it works inside a transaction as well as against a pool.
pub async fn compute_balance_snapshot<'e, E>(
    exec: E,
    account_id: Uuid,
    currency: Currency,
    as_of: Option<NaiveDate>,
) -> Result<BalanceFigures>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let row = sqlx::query(
        "SELECT \
           coalesce(sum(CASE WHEN direction = 'credit' \
                             AND status NOT IN ('failed','cancelled') \
                             THEN amount ELSE 0 END), 0) AS credit_sum, \
           coalesce(sum(CASE WHEN direction = 'debit' \
                             AND status NOT IN ('failed','cancelled','held','received') \
                             THEN amount ELSE 0 END), 0) AS debit_sum, \
           coalesce(sum(CASE WHEN status = 'held' THEN amount ELSE 0 END), 0) AS held, \
           coalesce(sum(CASE WHEN status = 'received' AND direction = 'credit' \
                             THEN amount ELSE 0 END), 0) AS pending, \
           coalesce(sum(CASE WHEN status = 'received' AND direction = 'debit' \
                             THEN amount ELSE 0 END), 0) AS pending_debits \
         FROM movements \
         WHERE account_id = $1 AND currency = $2 \
           AND ($3::date IS NULL OR value_date <= $3)",
    )
    .bind(account_id)
    .bind(currency.code())
    .bind(as_of)
    .fetch_one(exec)
    .await?;

    let credit: Decimal = row.try_get("credit_sum")?;
    let debit: Decimal = row.try_get("debit_sum")?;
    let held: Decimal = row.try_get("held")?;
    let pending: Decimal = row.try_get("pending")?;
    let pending_debits: Decimal = row.try_get("pending_debits")?;

    Ok(compute_balance_figures(
        credit,
        debit,
        held,
        pending,
        pending_debits,
    ))
}

/// DOM-05 (DR-14 / FR-211): synchronize transient negative-balance `negative_cause`
/// and `negative_since` metadata on `balances` after a movement commit.
/// Sets cause + timestamp when `booked < 0` (preserving existing `negative_since`
/// if already negative), and clears both when the balance recovers to `>= 0`.
pub async fn sync_negative_balance_tracking(
    conn: &mut sqlx::PgConnection,
    account_id: Uuid,
    currency: Currency,
    cause: &str,
) -> Result<()> {
    let figs = compute_balance_snapshot(&mut *conn, account_id, currency, None).await?;
    if figs.booked < Decimal::ZERO {
        sqlx::query(
            "UPDATE balances \
             SET negative_cause = COALESCE(negative_cause, $3), \
                 negative_since = COALESCE(negative_since, now()) \
             WHERE account_id = $1 AND currency = $2",
        )
        .bind(account_id)
        .bind(currency.code())
        .bind(cause)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query(
            "UPDATE balances \
             SET negative_cause = NULL, negative_since = NULL \
             WHERE account_id = $1 AND currency = $2 AND negative_since IS NOT NULL",
        )
        .bind(account_id)
        .bind(currency.code())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_balance_equation_conservation_and_availability_bound() {
        let c: i64 = kani::any();
        let d: i64 = kani::any();
        let h: i64 = kani::any();
        let p: i64 = kani::any();
        let pd: i64 = kani::any();
        // Bound buckets to realistic non-negative minor-unit quantities (up to 10^12).
        kani::assume((0..=1_000_000_000_000).contains(&c));
        kani::assume((0..=1_000_000_000_000).contains(&d));
        kani::assume((0..=1_000_000_000_000).contains(&h));
        kani::assume((0..=1_000_000_000_000).contains(&p));
        kani::assume((0..=1_000_000_000_000).contains(&pd));

        let credit = Decimal::new(c, 2);
        let debit = Decimal::new(d, 2);
        let held = Decimal::new(h, 2);
        let pending = Decimal::new(p, 2);
        let pending_debits = Decimal::new(pd, 2);

        let figs = compute_balance_figures(credit, debit, held, pending, pending_debits);
        assert_eq!(figs.booked, credit - debit);
        assert_eq!(
            figs.available,
            figs.booked - figs.held - figs.pending - figs.pending_debits
        );
        // Each encumbrance bucket is subtracted once; non-negative encumbrances
        // can never inflate available above booked.
        assert!(figs.available <= figs.booked);
    }
}
