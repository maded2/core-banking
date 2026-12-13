//! WS 2.6 — transactional outbox for the downstream GL consumer
//! (TR-06, TR-08, TR-09, TR-10; DR-21; decision (a)).
//!
//! Recording is part of the ledger: every `movements` write records its
//! event inside the same ACID transaction, so a committed movement can
//! never be missing from the stream and no event can exist for a movement
//! that did not commit (TR-08). Publishing is a seam: the `publish_pending`
//! drain hands unpublished rows, in `seq` order, to a publisher contract —
//! a deployment-layer Pulsar relay keys messages by `(tenant_key,
//! account_id)` so per-account ordering (TR-09) is honoured without
//! coupling the GL's chart-of-accounts structure into the ledger.
//!
//! Canonical catalogue (TR-10, schema_version 1): `event_type` is the
//! movement's channel — the ledger's own business vocabulary — with the
//! channel-less transfer legs labelled by their operation ("transfer").
//! The payload always carries the canonical accounting attributes, null
//! where a movement has none; sites merge domain context via `extras`:
//!
//! movement_id, channel, direction, amount, currency, value_date,
//! booking_date, status, fee_breakdown, withholding_tax, fx_quote_id,
//! rate, spread.

use serde_json::Value;
use uuid::Uuid;

use crate::error::Result;

/// The catalogue version recorded with every event (TR-10).
pub const SCHEMA_VERSION: i32 = 1;

/// Record the event for one `movements` write — inside the caller's
/// transaction (or the pool's autocommit, for a pool-level writer). The
/// payload is built from the movement's row on this executor, so it sees
/// the write whether it was an INSERT or a state flip, and works from
/// both pool and transaction executors.
pub async fn record<'e, E>(
    exec: E,
    movement_id: Uuid,
    default_event_type: &str,
    extras: Value,
) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "INSERT INTO event_outbox (event_id, tenant_key, account_id, currency, \
         event_type, schema_version, payload) \
         SELECT $1, p.tenant_key, m.account_id, m.currency, \
                coalesce(m.channel, $2), $3, \
                jsonb_build_object( \
                    'movement_id', m.id::text, \
                    'channel', m.channel, \
                    'direction', m.direction, \
                    'amount', m.amount::text, \
                    'currency', m.currency, \
                    'value_date', m.value_date::text, \
                    'booking_date', m.booking_date::text, \
                    'status', m.status, \
                    'fee_breakdown', NULL, \
                    'withholding_tax', NULL, \
                    'fx_quote_id', NULL, \
                    'rate', NULL, \
                    'spread', NULL \
                ) || $4 \
         FROM movements m \
         JOIN accounts a ON a.id = m.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE m.id = $5",
    )
    .bind(Uuid::now_v7())
    .bind(default_event_type)
    .bind(SCHEMA_VERSION)
    .bind(extras)
    .bind(movement_id)
    .execute(exec)
    .await?;
    Ok(())
}