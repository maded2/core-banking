//! Operational reconciliation (US-602, Epic 6).
//!
//! FR-906 (definition of done): operational reconciliation against
//! schemes, correspondents and the ledger, surfacing breaks with context
//! — in user terms: support can always see where money and records
//! disagree.
//!
//! The skeleton compares the payment records (scheme side) against the
//! ledger:
//!  * a payment marked completed whose capacity reservation the ledger
//!    has not captured — the scheme says the money left, the ledger
//!    still holds it;
//!  * a payment marked failed whose reservation is still held — the
//!    ledger reserves capacity for money that never landed;
//!  * a payment still pending past the expected-by it was given.
//!
//! Reconciliation reads; it never mutates. Every break carries the
//! context support needs: identity, amount, currency and the disagreement.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::Result;

/// One surfaced break: where money and records disagree, with context
/// (FR-906).
#[derive(Debug)]
pub struct DisputeBreak {
    pub payment_id: Uuid,
    /// 'reservation_not_captured' | 'reservation_not_released' |
    /// 'overdue_pending'
    pub kind: String,
    pub currency: String,
    pub amount: Decimal,
    pub context: String,
}

pub async fn reconcile(pool: &PgPool, as_of: DateTime<Utc>) -> Result<Vec<DisputeBreak>> {
    let mut conn = pool.acquire().await?;
    reconcile_conn(&mut conn, as_of).await
}

/// SEC-09: run reconciliation inside a tenant-scoped transaction (`app.tenant_key`)
/// so fail-closed RLS applies cleanly under `corebank_app`.
pub async fn reconcile_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    as_of: DateTime<Utc>,
) -> Result<Vec<DisputeBreak>> {
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    let breaks = reconcile_conn(&mut tx, as_of).await?;
    if breaks.is_empty() {
        return Ok(breaks);
    }
    let ids: Vec<Uuid> = breaks.iter().map(|b| b.payment_id).collect();
    let owned: Vec<Uuid> = sqlx::query_scalar(
        "SELECT pm.id FROM payments pm \
         JOIN accounts a ON a.id = pm.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE p.tenant_key = $1 AND pm.id = ANY($2)",
    )
    .bind(tenant_key)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    let owned_set: std::collections::HashSet<Uuid> = owned.into_iter().collect();
    Ok(breaks
        .into_iter()
        .filter(|b| owned_set.contains(&b.payment_id))
        .collect())
}

async fn reconcile_conn(
    conn: &mut sqlx::PgConnection,
    as_of: DateTime<Utc>,
) -> Result<Vec<DisputeBreak>> {
    let mut breaks = Vec::new();

    // Completed on the scheme side, not captured on the ledger side.
    let rows = sqlx::query(
        "SELECT p.id, p.currency, p.amount, m.status AS reservation_status \
         FROM payments p JOIN movements m ON m.id = p.reservation_movement_id \
         WHERE p.status = 'completed' AND m.status <> 'cleared'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let payment_id: Uuid = row.try_get("id")?;
        let currency: String = row.try_get("currency")?;
        let amount: Decimal = row.try_get("amount")?;
        let reservation_status: String = row.try_get("reservation_status")?;
        let context = format!(
            "payment {payment_id} is completed ({amount} {currency}) but its \
             capacity reservation is still '{reservation_status}' — the scheme \
             says the money left and the ledger still holds it"
        );
        breaks.push(DisputeBreak {
            payment_id,
            kind: "reservation_not_captured".into(),
            currency,
            amount,
            context,
        });
    }

    // Failed on the scheme side, reservation still held.
    let rows = sqlx::query(
        "SELECT p.id, p.currency, p.amount \
         FROM payments p JOIN movements m ON m.id = p.reservation_movement_id \
         WHERE p.status = 'failed' AND m.status = 'held'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let payment_id: Uuid = row.try_get("id")?;
        let currency: String = row.try_get("currency")?;
        let amount: Decimal = row.try_get("amount")?;
        let context = format!(
            "payment {payment_id} failed ({amount} {currency}) but its capacity \
             reservation is still held — the ledger reserves capacity for money \
             that never landed"
        );
        breaks.push(DisputeBreak {
            payment_id,
            kind: "reservation_not_released".into(),
            currency,
            amount,
            context,
        });
    }

    // Pending past the expected-by the customer was given.
    let rows = sqlx::query(
        "SELECT id, currency, amount, expected_by FROM payments \
         WHERE status = 'pending' AND expected_by IS NOT NULL AND expected_by < $1",
    )
    .bind(as_of)
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let payment_id: Uuid = row.try_get("id")?;
        let currency: String = row.try_get("currency")?;
        let amount: Decimal = row.try_get("amount")?;
        let expected_by: DateTime<Utc> = row.try_get("expected_by")?;
        let context = format!(
            "payment {payment_id} ({amount} {currency}) was expected to resolve \
             by {expected_by} and is still pending at {as_of}"
        );
        breaks.push(DisputeBreak {
            payment_id,
            kind: "overdue_pending".into(),
            currency,
            amount,
            context,
        });
    }

    Ok(breaks)
}
