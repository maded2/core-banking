//! Dispute handling and tracked clocks (US-602, Epic 6).
//!
//! FR-905: a dispute links claim, movement, investigation, outcome and any
//! provisional credit — the link table (dispute_events) is append-only, so
//! the story of a dispute is never rewritten.
//!
//! FR-911: one dispute carries multiple concurrent deadlines, each
//! tracked separately. Q-30 is negotiable and depends on the unresolved
//! Q-36 — so the clocks themselves are configuration
//! (`dispute_clock_settings`), never hard-coded. Deadlines are
//! materialised at raise time from the configured clocks and never moved
//! afterwards; an open deadline past its due date is surfaced as breached
//! at read time (no sweeper in the skeleton); resolving a dispute
//! settles its open deadlines, even the late ones.
//!
//! Documented boundaries:
//!  * A provisional credit is a real cleared credit movement, linked to
//!    the dispute, with its initiator identified (FR-801), capped
//!    cumulatively at the disputed amount.
//!  * A dispute is linked to a movement on the claimant's own account.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::{outbox, tenancy};

// ---------------------------------------------------------------------------
// Q-30: the clocks are configuration, never hard-coded
// ---------------------------------------------------------------------------

pub async fn set_dispute_clock(pool: &PgPool, clock: &str, days: i32, actor: &str) -> Result<()> {
    set_dispute_clock_in_tenant(pool, "platform", clock, days, actor).await
}

pub async fn set_dispute_clock_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    clock: &str,
    days: i32,
    actor: &str,
) -> Result<()> {
    if days <= 0 {
        return Err(Error::validation(
            "a dispute clock must be a positive number of days (FR-911, Q-30)",
        ));
    }
    // WS 2.3 / H-1: the configuration change and its record commit together.
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    tenancy::require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query(
        "INSERT INTO dispute_clock_settings (tenant_key, clock, days, updated_at, actor) \
         VALUES ($1, $2, $3, now(), $4) \
         ON CONFLICT (tenant_key, clock) DO UPDATE \
         SET days = $3, updated_at = now(), actor = $4",
    )
    .bind(tenant_key)
    .bind(clock)
    .bind(days)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind("dispute_clock_set")
    .bind("dispute_clock")
    .bind(clock)
    .bind(serde_json::json!({ "tenant_key": tenant_key, "clock": clock, "days": days }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-905: raising a dispute — the claim links to its movement
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct RaiseDisputeRequest {
    pub account_id: Uuid,
    pub movement_id: Uuid,
    pub raised_by: String,
    pub reason: String,
    pub on_date: NaiveDate,
}

pub async fn raise_dispute(pool: &PgPool, req: RaiseDisputeRequest) -> Result<Uuid> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation("a dispute needs a reason (FR-905)"));
    }
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let row = sqlx::query(
        "SELECT account_id, currency, amount, direction, status, channel \
         FROM movements WHERE id = $1 FOR SHARE",
    )
    .bind(req.movement_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("movement {}", req.movement_id)))?;
    let movement_account: Uuid = row.try_get("account_id")?;
    if movement_account != req.account_id {
        return Err(Error::refused(
            "the movement is not on this account — a dispute is linked to the \
             claimant's own movement (FR-905)",
        ));
    }
    let direction: String = row.try_get("direction")?;
    let m_status: String = row.try_get("status")?;
    let m_channel: Option<String> = row.try_get("channel")?;
    if direction != "debit" || m_status != "cleared" {
        return Err(Error::refused(format!(
            "only cleared debit movements can be disputed (movement is {direction} / {m_status})"
        )));
    }
    if m_channel.as_deref() == Some("dispute-provisional-credit") {
        return Err(Error::refused(
            "a provisional credit movement cannot be disputed",
        ));
    }
    let active_disputes: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM disputes \
         WHERE movement_id = $1 AND status IN ('open', 'investigating', 'resolved_upheld')",
    )
    .bind(req.movement_id)
    .fetch_one(&mut *tx)
    .await?;
    if active_disputes > 0 {
        return Err(Error::refused(
            "an active or upheld dispute already exists for this movement (FR-905)",
        ));
    }
    let tenant = tenancy::require_active_account_tenant(&mut *tx, req.account_id).await?;
    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;

    // FR-911 / Q-30: deadlines are materialised at raise time from the
    // configured clocks — never hard-coded, never moved afterwards.
    let clocks = sqlx::query(
        "SELECT clock, days FROM dispute_clock_settings WHERE tenant_key = $1 ORDER BY clock",
    )
    .bind(&tenant)
    .fetch_all(&mut *tx)
    .await?;

    // WS 2.3: the dispute, its materialised deadlines and the record
    // commit together — a dispute never exists without its clocks.
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO disputes (id, account_id, movement_id, currency, amount, \
         raised_by, reason) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.movement_id)
    .bind(&currency)
    .bind(amount)
    .bind(&req.raised_by)
    .bind(req.reason.trim())
    .execute(&mut *tx)
    .await?;

    let mut due = Vec::new();
    for clock_row in clocks {
        let kind: String = clock_row.try_get("clock")?;
        let days: i32 = clock_row.try_get("days")?;
        let due_on = req.on_date + chrono::Duration::days(days as i64);
        sqlx::query(
            "INSERT INTO dispute_deadlines (id, dispute_id, kind, due_on) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(&kind)
        .bind(due_on)
        .execute(&mut *tx)
        .await?;
        due.push(format!("{kind} due {due_on}"));
    }

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.raised_by)
    .bind("dispute_raised")
    .bind("dispute")
    .bind(id.to_string())
    .bind(serde_json::json!({
        "movement_id": req.movement_id.to_string(),
        "currency": currency,
        "amount": amount.to_string(),
        "reason": req.reason.trim(),
        "on_date": req.on_date.to_string(),
        "deadlines": due,
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// FR-905: the investigation is recorded and linked
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct InvestigationNoteRequest {
    pub dispute_id: Uuid,
    pub actor: String,
    pub note: String,
}

pub async fn add_investigation_note(pool: &PgPool, req: InvestigationNoteRequest) -> Result<()> {
    if req.note.trim().is_empty() {
        return Err(Error::validation(
            "an investigation note must say something (FR-905)",
        ));
    }
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM disputes WHERE id = $1 FOR UPDATE")
            .bind(req.dispute_id)
            .fetch_optional(&mut *tx)
            .await?;
    match status.as_deref() {
        Some("open") => {
            sqlx::query("UPDATE disputes SET status = 'investigating' WHERE id = $1")
                .bind(req.dispute_id)
                .execute(&mut *tx)
                .await?;
        }
        Some("investigating") => {}
        Some(other) => {
            return Err(Error::refused(format!(
                "the dispute is {other}; no further investigation is recorded (FR-905)"
            )));
        }
        None => return Err(Error::NotFound(format!("dispute {}", req.dispute_id))),
    }
    sqlx::query(
        "INSERT INTO dispute_events (id, dispute_id, kind, actor, detail) \
         VALUES ($1, $2, 'investigation_note', $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(req.dispute_id)
    .bind(&req.actor)
    .bind(serde_json::json!({ "note": req.note.trim() }))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("dispute_investigation_note")
    .bind("dispute")
    .bind(req.dispute_id.to_string())
    .bind(serde_json::json!({ "note": req.note.trim() }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-905: a provisional credit is real money — real movement, linked
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ProvisionalCreditRequest {
    pub dispute_id: Uuid,
    pub amount: Decimal,
    pub actor: String,
    pub on_date: NaiveDate,
}

pub async fn issue_provisional_credit(
    pool: &PgPool,
    req: ProvisionalCreditRequest,
) -> Result<Uuid> {
    if req.amount <= Decimal::ZERO {
        return Err(Error::validation(
            "a provisional credit must be positive (FR-905)",
        ));
    }
    let row =
        sqlx::query("SELECT account_id, currency, amount, status FROM disputes WHERE id = $1")
            .bind(req.dispute_id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("dispute {}", req.dispute_id)))?;
    let status: String = row.try_get("status")?;
    if status.starts_with("resolved") {
        return Err(Error::refused(format!(
            "the dispute is {status}; no further provisional credit is issued (FR-905)"
        )));
    }
    let account_id: Uuid = row.try_get("account_id")?;
    let currency: String = row.try_get("currency")?;
    let dispute_amount: Decimal = row.try_get("amount")?;

    // Cumulative cap: the disputed amount.
    let credited: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(m.amount), 0) FROM dispute_events e \
         JOIN movements m ON m.id = e.movement_id \
         WHERE e.dispute_id = $1 AND e.kind = 'provisional_credit'",
    )
    .bind(req.dispute_id)
    .fetch_one(pool)
    .await?;
    if credited + req.amount > dispute_amount {
        return Err(Error::refused(format!(
            "a provisional credit would exceed the disputed amount: {credited} already \
             credited of {dispute_amount} {currency}, requested {} (FR-905)",
            req.amount
        )));
    }

    // WS 2.3: the dispute row is the serialisation point — concurrent
    // provisional credits re-read the cumulative cap against committed
    // state instead of racing on it (FR-905). The pool-level checks above
    // stay the fast path.
    let movement_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let row = sqlx::query("SELECT status, amount FROM disputes WHERE id = $1 FOR UPDATE")
        .bind(req.dispute_id)
        .fetch_one(&mut *tx)
        .await?;
    let current_status: String = row.try_get("status")?;
    let current_amount: Decimal = row.try_get("amount")?;
    if current_status.starts_with("resolved") {
        return Err(Error::refused(format!(
            "the dispute is {current_status}; no further provisional credit is issued (FR-905)"
        )));
    }
    let credited: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(m.amount), 0) FROM dispute_events e \
         JOIN movements m ON m.id = e.movement_id \
         WHERE e.dispute_id = $1 AND e.kind = 'provisional_credit'",
    )
    .bind(req.dispute_id)
    .fetch_one(&mut *tx)
    .await?;
    if credited + req.amount > current_amount {
        return Err(Error::refused(format!(
            "a provisional credit would exceed the disputed amount: {credited} already \
             credited of {current_amount} {currency}, requested {} (FR-905)",
            req.amount
        )));
    }
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        movement_id,
        account_id,
        &currency,
        req.amount,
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
                 'dispute-provisional-credit', $6, $7, $8, $9, $10)",
    )
    .bind(movement_id)
    .bind(account_id)
    .bind(&currency)
    .bind(req.amount)
    .bind(req.on_date)
    .bind("provisional credit while the dispute is open")
    .bind(format!("dispute {}", req.dispute_id))
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the provisional credit rides the stream — linked
    // to the dispute it answers.
    outbox::record(
        &mut *tx,
        movement_id,
        "movement",
        serde_json::json!({"dispute_id": req.dispute_id}),
    )
    .await?;
    sqlx::query(
        "INSERT INTO dispute_events (id, dispute_id, kind, actor, detail, movement_id) \
         VALUES ($1, $2, 'provisional_credit', $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(req.dispute_id)
    .bind(&req.actor)
    .bind(serde_json::json!({
        "amount": req.amount.to_string(),
        "movement_id": movement_id.to_string(),
        "on_date": req.on_date.to_string(),
    }))
    .bind(movement_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("dispute_provisional_credit")
    .bind("dispute")
    .bind(req.dispute_id.to_string())
    .bind(serde_json::json!({
        "amount": req.amount.to_string(),
        "currency": currency,
        "movement_id": movement_id.to_string(),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(movement_id)
}

// ---------------------------------------------------------------------------
// FR-905 / FR-911: the outcome settles the dispute and its clocks
// ---------------------------------------------------------------------------

/// FR-905: the outcome — upheld or rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Upheld,
    Rejected,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Upheld => "upheld",
            Self::Rejected => "rejected",
        }
    }
    fn status_str(self) -> &'static str {
        match self {
            Self::Upheld => "resolved_upheld",
            Self::Rejected => "resolved_rejected",
        }
    }
}

#[derive(Debug)]
pub struct ResolveDisputeRequest {
    pub dispute_id: Uuid,
    pub outcome: Outcome,
    pub actor: String,
    pub reason: String,
}

pub async fn resolve_dispute(pool: &PgPool, req: ResolveDisputeRequest) -> Result<()> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation("a resolution needs a reason (FR-905)"));
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM disputes WHERE id = $1")
        .bind(req.dispute_id)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("open") | Some("investigating") => {}
        Some(other) => {
            return Err(Error::refused(format!(
                "the dispute is already {other} — outcomes are never rewritten (FR-905)"
            )));
        }
        None => return Err(Error::NotFound(format!("dispute {}", req.dispute_id))),
    }
    // WS 2.3: the guarded transition is the gate — a concurrent resolver
    // sees zero rows, re-reads the decided status and is refused, so the
    // outcome, the settled deadlines and the record commit exactly once.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let updated = sqlx::query(
        "UPDATE disputes SET status = $2, resolved_at = now() \
         WHERE id = $1 AND status IN ('open', 'investigating')",
    )
    .bind(req.dispute_id)
    .bind(req.outcome.status_str())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        let current: String = sqlx::query_scalar("SELECT status FROM disputes WHERE id = $1")
            .bind(req.dispute_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(Error::refused(format!(
            "the dispute is already {current} — outcomes are never rewritten (FR-905)"
        )));
    }
    // FR-911: resolving settles the tracked deadlines — and the record
    // tells the truth: a deadline already past its due date at resolution
    // stamps 'breached', an on-time one stamps 'met' (WS 2.4 decision:
    // breach history persists; it is never rewritten into on-time).
    sqlx::query(
        "UPDATE dispute_deadlines \
         SET status = CASE WHEN current_date > due_on THEN 'breached' ELSE 'met' END, \
             settled_at = now() \
         WHERE dispute_id = $1 AND status = 'open'",
    )
    .bind(req.dispute_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO dispute_events (id, dispute_id, kind, actor, detail) \
         VALUES ($1, $2, 'outcome', $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(req.dispute_id)
    .bind(&req.actor)
    .bind(serde_json::json!({
        "outcome": req.outcome.as_str(),
        "reason": req.reason.trim(),
    }))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("dispute_resolved")
    .bind("dispute")
    .bind(req.dispute_id.to_string())
    .bind(serde_json::json!({
        "outcome": req.outcome.as_str(),
        "reason": req.reason.trim(),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The linked view — claim, movement, investigation, outcome, credit
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct DeadlineView {
    pub kind: String,
    pub due_on: NaiveDate,
    /// The stored status — resolution stamps 'breached' on a deadline
    /// already past its due date (FR-911); an 'open' deadline past its
    /// due date is additionally surfaced as 'breached' at read time (no
    /// sweeper in the skeleton).
    pub status: String,
    pub settled_at: Option<DateTime<Utc>>,
    pub note: Option<String>,
}

#[derive(Debug)]
pub struct EventView {
    pub kind: String,
    pub actor: String,
    pub detail: serde_json::Value,
    pub movement_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct DisputeView {
    pub id: Uuid,
    pub account_id: Uuid,
    pub movement_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    pub status: String,
    pub raised_by: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub deadlines: Vec<DeadlineView>,
    pub events: Vec<EventView>,
}

/// FR-905: the whole linked story at a glance — claim, movement,
/// investigation, outcome and any provisional credit, with every deadline
/// in its own state (FR-911).
pub async fn dispute_view(
    pool: &PgPool,
    dispute_id: Uuid,
    as_of: NaiveDate,
) -> Result<DisputeView> {
    let row = sqlx::query(
        "SELECT id, account_id, movement_id, currency, amount, status, \
         raised_by, reason, created_at, resolved_at FROM disputes WHERE id = $1",
    )
    .bind(dispute_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("dispute {dispute_id}")))?;

    let deadline_rows = sqlx::query(
        "SELECT kind, due_on, status, settled_at, note FROM dispute_deadlines \
         WHERE dispute_id = $1 ORDER BY due_on, kind",
    )
    .bind(dispute_id)
    .fetch_all(pool)
    .await?;
    let mut deadlines = Vec::with_capacity(deadline_rows.len());
    for dr in deadline_rows {
        let stored: String = dr.try_get("status")?;
        let due_on: NaiveDate = dr.try_get("due_on")?;
        let status = if stored == "open" && as_of > due_on {
            "breached".to_string()
        } else {
            stored
        };
        deadlines.push(DeadlineView {
            kind: dr.try_get("kind")?,
            due_on,
            status,
            settled_at: dr.try_get("settled_at")?,
            note: dr.try_get("note")?,
        });
    }

    let event_rows = sqlx::query(
        "SELECT kind, actor, detail, movement_id, created_at FROM dispute_events \
         WHERE dispute_id = $1 ORDER BY created_at, id",
    )
    .bind(dispute_id)
    .fetch_all(pool)
    .await?;
    let events = event_rows
        .iter()
        .map(|er| {
            Ok(EventView {
                kind: er.try_get("kind")?,
                actor: er.try_get("actor")?,
                detail: er.try_get("detail")?,
                movement_id: er.try_get("movement_id")?,
                created_at: er.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<EventView>>>()?;

    Ok(DisputeView {
        id: row.try_get("id")?,
        account_id: row.try_get("account_id")?,
        movement_id: row.try_get("movement_id")?,
        currency: row.try_get("currency")?,
        amount: row.try_get("amount")?,
        status: row.try_get("status")?,
        raised_by: row.try_get("raised_by")?,
        reason: row.try_get("reason")?,
        created_at: row.try_get("created_at")?,
        resolved_at: row.try_get("resolved_at")?,
        deadlines,
        events,
    })
}
