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
use sqlx::PgPool;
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
    let res = sqlx::query(
        "INSERT INTO event_outbox (event_id, tenant_key, account_id, movement_id, currency, \
         event_type, schema_version, payload) \
         SELECT $1, p.tenant_key, m.account_id, m.id, m.currency, \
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
    // TR-08: an event for a movement that does not exist is a bug, never a
    // silent no-op — fail loudly so the enclosing transaction rolls back.
    if res.rows_affected() == 0 {
        return Err(crate::error::Error::NotFound(format!(
            "movement {movement_id} for outbox event"
        )));
    }
    Ok(())
}

/// One publish-ready event, shaped for the relay. TR-09: the partition
/// key is `(tenant_key, account_id)`; `seq` is the per-account order.
#[derive(Debug, Clone)]
pub struct OutboxEvent {
    pub seq: i64,
    pub event_id: Uuid,
    pub tenant_key: String,
    pub account_id: Uuid,
    pub currency: Option<String>,
    pub event_type: String,
    pub schema_version: i32,
    pub payload: Value,
}

/// The publisher contract (decision (a)): a deployment-layer Pulsar relay
/// implements this — keying messages by `(tenant_key, account_id)` so
/// per-account ordering (TR-09) survives the partition. The skeleton
/// ships a recording implementation; no broker is required to exercise
/// the seam. Publishing is synchronous by design — the relay owns its
/// own concurrency.
pub trait EventPublisher {
    fn publish(&mut self, event: &OutboxEvent) -> Result<()>;
}

/// The skeleton's publisher: records what was offered, in order.
#[derive(Debug, Default)]
pub struct RecordingPublisher {
    pub published: Vec<OutboxEvent>,
}

impl EventPublisher for RecordingPublisher {
    fn publish(&mut self, event: &OutboxEvent) -> Result<()> {
        self.published.push(event.clone());
        Ok(())
    }
}

/// Drain the outbox: unpublished rows in `seq` order — the per-account
/// order the relay's partition key promises (TR-09) — offered to the
/// publisher, then marked published. At-least-once by design: a crash
/// between publishing and marking re-offers the row, and the GL consumer
/// deduplicates on `event_id`. The drain assumes a single relay process
/// per deployment; `seq` ordering is the contract, not a lock.
/// The raw drain row — `payload::text` because the jsonb value is parsed
/// here rather than decoded by sqlx.
type OutboxRow = (i64, Uuid, String, Uuid, Option<String>, String, i32, String);

pub async fn publish_pending<EV: EventPublisher>(
    pool: &PgPool,
    publisher: &mut EV,
    limit: i64,
) -> Result<usize> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let rows: Vec<OutboxRow> = sqlx::query_as(
        "SELECT seq, event_id, tenant_key, account_id, currency, event_type, \
         schema_version, payload::text \
         FROM event_outbox WHERE published_at IS NULL ORDER BY seq LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let mut seqs = Vec::with_capacity(rows.len());
    for row in &rows {
        let (
            seq,
            event_id,
            tenant_key,
            account_id,
            currency,
            event_type,
            schema_version,
            payload_text,
        ) = row;
        let payload: Value = serde_json::from_str(payload_text).map_err(|e| {
            crate::error::Error::validation(format!("corrupt outbox payload seq {seq}: {e}"))
        })?;
        let event = OutboxEvent {
            seq: *seq,
            event_id: *event_id,
            tenant_key: tenant_key.clone(),
            account_id: *account_id,
            currency: currency.clone(),
            event_type: event_type.clone(),
            schema_version: *schema_version,
            payload,
        };
        publisher.publish(&event)?;
        seqs.push(*seq);
    }
    if !seqs.is_empty() {
        sqlx::query("UPDATE event_outbox SET published_at = now() WHERE seq = ANY($1)")
            .bind(&seqs)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(seqs.len())
}

/// TR-08: divergence must be detectable — a committed movement with no
/// event, or an event with no movement behind it. Zero on both sides is
/// the normal state; anything else is what reconciliation asks for.
#[derive(Debug)]
pub struct Divergence {
    pub movements_without_events: i64,
    pub events_without_movements: i64,
}

pub async fn detect_divergence(pool: &PgPool) -> Result<Divergence> {
    let movements_without_events: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements m \
         LEFT JOIN event_outbox e ON coalesce(e.movement_id::text, e.payload->>'movement_id') = m.id::text \
         WHERE e.event_id IS NULL",
    )
    .fetch_one(pool)
    .await?;
    let events_without_movements: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox e \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM movements m \
             WHERE m.id::text = coalesce(e.movement_id::text, e.payload->>'movement_id') \
         )",
    )
    .fetch_one(pool)
    .await?;
    Ok(Divergence {
        movements_without_events,
        events_without_movements,
    })
}
