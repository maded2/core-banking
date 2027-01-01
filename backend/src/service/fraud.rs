//! Fraud controls and holds (US-503, Epic 5).
//!
//! FR-805: fraud controls — first-time beneficiary, velocity, unusual
//! amount (sanctions screening itself is FR-418 and lives with payments).
//! A control that fires raises a hold: the payment is still accepted
//! (pending), but release is deferred until the hold is released or
//! lapses — protection, with an explanation, not obstruction.
//!
//! FR-304: every hold carries reason, amount, currency, expiry and
//! authorising party — its own record, not just a movement status.
//!
//! Q-12 (hold maxima — our choice): risk-based within a disclosed cap.
//! The cap is the `hold_expiry_hours` parameter (default 72h), disclosed
//! on the hold row as `expires_at`. An expired hold lapses: it stops
//! blocking and can no longer be released.
//!
//! FR-807: freeze/restrict carries reason, scope, duration and audit
//! trail. The only supported scope is 'full' (the US-501 matrix: a
//! frozen account permits nothing); partial scopes arrive with the
//! lifecycle stories.
//!
//! FR-418 contrast: our/scheme screening blocks can be cleared by staff
//! with a reason (audited, append-only overrides); a funding-partner
//! block is a hard stop — the override itself is refused.
//!
//! Documented boundary: FR-805 controls are enabled by configuration —
//! with no settings rows the checks are inert (the A-17 funding-gate
//! precedent: deliverability of control policy is the institution's
//! decision, never a silent platform default). The expiry parameter is
//! the only always-on setting, because FR-304 requires every hold to
//! carry one.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::{Executor, PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::outbox;

// ---------------------------------------------------------------------------
// Control parameters (FR-616 pattern: configuration, never hard-coded)
// ---------------------------------------------------------------------------

async fn get_setting<'e, E>(
    exec: E,
    tenant_key: &str,
    key: &str,
) -> Result<Option<serde_json::Value>>
where
    E: Executor<'e, Database = Postgres>,
{
    Ok(sqlx::query_scalar(
        "SELECT value FROM fraud_control_settings WHERE tenant_key = $1 AND setting = $2",
    )
    .bind(tenant_key)
    .bind(key)
    .fetch_optional(exec)
    .await?)
}

/// Risk configuration is a parameter — every change is audited.
pub async fn set_fraud_setting(
    pool: &PgPool,
    setting: &str,
    value: serde_json::Value,
    actor: &str,
) -> Result<()> {
    set_fraud_setting_in_tenant(pool, "platform", setting, value, actor).await
}

pub async fn set_fraud_setting_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    setting: &str,
    value: serde_json::Value,
    actor: &str,
) -> Result<()> {
    // WS 2.3 / SEC-11: the setting and its tenant-scoped audit record commit together.
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    crate::service::tenancy::require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query(
        "INSERT INTO fraud_control_settings (tenant_key, setting, value, updated_at, actor) \
         VALUES ($1, $2, $3, now(), $4) \
         ON CONFLICT (tenant_key, setting) DO UPDATE \
         SET value = $3, updated_at = now(), actor = $4",
    )
    .bind(tenant_key)
    .bind(setting)
    .bind(&value)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, tenant_key) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(actor)
    .bind("fraud_setting_set")
    .bind("fraud_control")
    .bind(setting)
    .bind(serde_json::json!({ "tenant_key": tenant_key, "setting": setting, "value": value }))
    .bind(tenant_key)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Q-12: the disclosed hold cap — default 72 hours.
pub async fn hold_expiry_hours(pool: &PgPool) -> Result<i64> {
    hold_expiry_hours_in_tenant(pool, "platform").await
}

pub async fn hold_expiry_hours_in_tenant(pool: &PgPool, tenant_key: &str) -> Result<i64> {
    Ok(get_setting(pool, tenant_key, "hold_expiry_hours")
        .await?
        .and_then(|v| v.as_i64())
        .unwrap_or(72))
}

// ---------------------------------------------------------------------------
// FR-805: the checks
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct FiredCheck {
    pub kind: &'static str,
    pub reason: String,
}

/// Run the configured fraud controls. Enabled by configuration — inert
/// without settings rows (documented boundary). The velocity count and
/// the first-time history are taken *before* the current payment exists,
/// so neither ever counts the submission being checked.
pub async fn run_fraud_checks(
    pool: &PgPool,
    account_id: Uuid,
    beneficiary_id: Uuid,
    currency: &str,
    amount: Decimal,
) -> Result<Vec<FiredCheck>> {
    let mut conn = pool.acquire().await?;
    run_fraud_checks_conn(&mut conn, account_id, beneficiary_id, currency, amount).await
}

pub async fn run_fraud_checks_tx(
    tx: &mut Transaction<'_, Postgres>,
    account_id: Uuid,
    beneficiary_id: Uuid,
    currency: &str,
    amount: Decimal,
) -> Result<Vec<FiredCheck>> {
    run_fraud_checks_conn(tx, account_id, beneficiary_id, currency, amount).await
}

async fn run_fraud_checks_conn(
    conn: &mut sqlx::PgConnection,
    account_id: Uuid,
    beneficiary_id: Uuid,
    currency: &str,
    amount: Decimal,
) -> Result<Vec<FiredCheck>> {
    let tenant_key =
        crate::service::tenancy::require_active_account_tenant(&mut *conn, account_id).await?;
    let mut fired: Vec<FiredCheck> = Vec::new();

    let first_time_on = get_setting(&mut *conn, &tenant_key, "first_time_beneficiary_hold")
        .await?
        .and_then(|v| v.as_bool())
        == Some(true);
    if first_time_on {
        let prior: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM payments WHERE beneficiary_id = $1 AND status <> 'failed'",
        )
        .bind(beneficiary_id)
        .fetch_one(&mut *conn)
        .await?;
        if prior == 0 {
            fired.push(FiredCheck {
                kind: "first_time_beneficiary",
                reason:
                    "first-time beneficiary: no previous non-failed payment to this beneficiary \
                         — held for review (FR-805)"
                        .into(),
            });
        }
    }

    if let Some(max) = get_setting(&mut *conn, &tenant_key, "velocity_max_payments_per_day")
        .await?
        .and_then(|v| v.as_i64())
    {
        let today: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM payments \
             WHERE account_id = $1 AND (submitted_at AT TIME ZONE 'UTC')::date = (now() AT TIME ZONE 'UTC')::date",
        )
        .bind(account_id)
        .fetch_one(&mut *conn)
        .await?;
        if today >= max {
            fired.push(FiredCheck {
                kind: "velocity",
                reason: format!(
                    "velocity: {today} payments already submitted from this account \
                     today against a configured limit of {max} — held for review (FR-805)"
                ),
            });
        }
    }

    if let Some(thresholds) =
        get_setting(&mut *conn, &tenant_key, "unusual_amount_thresholds").await?
        && let Some(raw_cap) = thresholds.get(currency)
    {
        let cap = match raw_cap {
            serde_json::Value::String(s) => Decimal::from_str_exact(s.trim()).map_err(|_| {
                Error::refused(format!(
                    "invalid unusual_amount_thresholds entry for {currency} — failing closed"
                ))
            })?,
            serde_json::Value::Number(n) => {
                Decimal::from_str_exact(&n.to_string()).map_err(|_| {
                    Error::refused(format!(
                        "invalid unusual_amount_thresholds entry for {currency} — failing closed"
                    ))
                })?
            }
            _ => {
                return Err(Error::refused(format!(
                    "invalid unusual_amount_thresholds entry for {currency} — failing closed"
                )));
            }
        };
        if amount > cap {
            fired.push(FiredCheck {
                kind: "unusual_amount",
                reason: format!(
                    "unusual amount: {amount} {currency} exceeds the configured \
                     review threshold {cap} — held (FR-805)"
                ),
            });
        }
    }

    Ok(fired)
}

// ---------------------------------------------------------------------------
// FR-304: the hold record
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct NewHold<'a> {
    pub payment_id: Option<Uuid>,
    pub movement_id: Option<Uuid>,
    pub account_id: Uuid,
    pub kind: &'a str,
    pub reason: &'a str,
    pub amount: Decimal,
    pub currency: &'a str,
    pub authorising_party: &'a str,
    pub expiry_hours: i64,
}

const HOLD_INSERT: &str = "INSERT INTO hold_details (id, movement_id, payment_id, account_id, \
     kind, reason, amount, currency, expires_at, authorising_party) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now() + make_interval(hours => $9), $10)";

/// Inside a transaction — the payment path raises holds atomically with
/// the payment itself.
pub async fn insert_hold_tx(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    hold: &NewHold<'_>,
) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(HOLD_INSERT)
        .bind(id)
        .bind(hold.movement_id)
        .bind(hold.payment_id)
        .bind(hold.account_id)
        .bind(hold.kind)
        .bind(hold.reason)
        .bind(hold.amount)
        .bind(hold.currency)
        .bind(hold.expiry_hours as i32)
        .bind(hold.authorising_party)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

/// Outside a transaction — the deposit path holds with its own record.
pub async fn insert_hold(pool: &PgPool, hold: &NewHold<'_>) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(HOLD_INSERT)
        .bind(id)
        .bind(hold.movement_id)
        .bind(hold.payment_id)
        .bind(hold.account_id)
        .bind(hold.kind)
        .bind(hold.reason)
        .bind(hold.amount)
        .bind(hold.currency)
        .bind(hold.expiry_hours as i32)
        .bind(hold.authorising_party)
        .execute(pool)
        .await?;
    Ok(id)
}

/// Release a hold — staff act, audited. An expired hold has lapsed: it
/// can no longer be released, and (by its disclosed expiry) it no longer
/// blocks (Q-12).
pub async fn release_hold(pool: &PgPool, hold_id: Uuid, actor: &str) -> Result<()> {
    release_hold_inner(pool, None, hold_id, actor).await
}

/// C-4: release a hold scoped to `account_id`, preventing cross-account /
/// cross-tenant IDOR release when callers supply an arbitrary `hold_id`.
pub async fn release_hold_for_account(
    pool: &PgPool,
    account_id: Uuid,
    hold_id: Uuid,
    actor: &str,
) -> Result<()> {
    release_hold_inner(pool, Some(account_id), hold_id, actor).await
}

async fn release_hold_inner(
    pool: &PgPool,
    expected_account_id: Option<Uuid>,
    hold_id: Uuid,
    actor: &str,
) -> Result<()> {
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    let row = match expected_account_id {
        Some(acct_id) => {
            sqlx::query(
                "SELECT kind, status, expires_at, payment_id, movement_id FROM hold_details \
                 WHERE id = $1 AND account_id = $2 FOR UPDATE",
            )
            .bind(hold_id)
            .bind(acct_id)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => {
            sqlx::query(
                "SELECT kind, status, expires_at, payment_id, movement_id FROM hold_details \
                 WHERE id = $1 FOR UPDATE",
            )
            .bind(hold_id)
            .fetch_optional(&mut *tx)
            .await?
        }
    }
    .ok_or_else(|| Error::NotFound(format!("hold {hold_id}")))?;
    let kind: String = row.try_get("kind")?;
    let status: String = row.try_get("status")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let payment_id: Option<Uuid> = row.try_get("payment_id")?;
    let movement_id: Option<Uuid> = row.try_get("movement_id")?;
    if status != "active" {
        return Err(Error::refused(format!("this hold is already {status}")));
    }
    if expires_at <= Utc::now() {
        let updated = sqlx::query(
            "UPDATE hold_details SET status = 'expired' WHERE id = $1 AND status = 'active'",
        )
        .bind(hold_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            let current: String =
                sqlx::query_scalar("SELECT status FROM hold_details WHERE id = $1")
                    .bind(hold_id)
                    .fetch_one(&mut *tx)
                    .await?;
            return Err(Error::refused(format!("this hold is already {current}")));
        }
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(actor)
        .bind("hold_expired")
        .bind("hold")
        .bind(hold_id.to_string())
        .bind(serde_json::json!({ "kind": kind }))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(Error::refused(
            "the hold passed its disclosed expiry — it has lapsed; release is not \
             permitted (FR-304, Q-12)",
        ));
    }
    let updated = sqlx::query(
        "UPDATE hold_details SET status = 'released', released_by = $2, released_at = now() \
         WHERE id = $1 AND status = 'active'",
    )
    .bind(hold_id)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        let current: String = sqlx::query_scalar("SELECT status FROM hold_details WHERE id = $1")
            .bind(hold_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(Error::refused(format!("this hold is already {current}")));
    }
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind("hold_released")
    .bind("hold")
    .bind(hold_id.to_string())
    .bind(serde_json::json!({ "kind": kind }))
    .execute(&mut *tx)
    .await?;

    // Movement-linked holds (deposit_hold / migration_hold): update the held
    // movement so availability is restored (credits clear, debits cancel).
    if payment_id.is_none()
        && let Some(mid) = movement_id
    {
        let direction: Option<String> =
            sqlx::query_scalar("SELECT direction FROM movements WHERE id = $1 FOR UPDATE")
                .bind(mid)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(dir) = direction {
            let next_status = if dir == "debit" {
                "cancelled"
            } else {
                "cleared"
            };
            let upd = sqlx::query(
                "UPDATE movements SET status = $2, reason = 'hold released' \
                 WHERE id = $1 AND status = 'held'",
            )
            .bind(mid)
            .bind(next_status)
            .execute(&mut *tx)
            .await?;
            if upd.rows_affected() == 1 {
                outbox::record(&mut *tx, mid, "movement", serde_json::json!({})).await?;
            }
        }
    }

    // WS 2.4 / FR-805: a scheme 'completed' deferred by any hold on this
    // payment finalises once the last active hold is released.
    if let Some(payment_id) = payment_id {
        sqlx::query("SELECT id FROM payments WHERE id = $1 FOR UPDATE")
            .bind(payment_id)
            .fetch_optional(&mut *tx)
            .await?;
        let deferred_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT occurred_at FROM payment_events \
             WHERE payment_id = $1 AND event_type = 'scheme_status' \
               AND (detail ? 'completion_deferred_by_hold' \
                    OR coalesce((detail->>'completion_deferred')::boolean, false)) \
               AND detail->>'customer_state' = 'completed' \
             ORDER BY occurred_at DESC LIMIT 1",
        )
        .bind(payment_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(occurred_at) = deferred_at {
            let others: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM hold_details \
                 WHERE payment_id = $1 AND status = 'active' AND expires_at > now()",
            )
            .bind(payment_id)
            .fetch_one(&mut *tx)
            .await?;
            if others == 0 {
                let completed = sqlx::query(
                    "UPDATE payments SET status = 'completed', completed_at = $2 \
                     WHERE id = $1 AND status = 'pending'",
                )
                .bind(payment_id)
                .bind(occurred_at)
                .execute(&mut *tx)
                .await?;
                if completed.rows_affected() > 0 {
                    let reservation: Option<Uuid> = sqlx::query_scalar(
                        "SELECT reservation_movement_id FROM payments WHERE id = $1",
                    )
                    .bind(payment_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if let Some(reservation_id) = reservation {
                        sqlx::query(
                            "UPDATE movements SET status = 'cleared', \
                             reason = 'payment completed; capacity reservation captured' \
                             WHERE id = $1 AND status = 'held'",
                        )
                        .bind(reservation_id)
                        .execute(&mut *tx)
                        .await?;
                        // WS 2.6 (TR-08): the capture flip rides the stream.
                        outbox::record(&mut *tx, reservation_id, "movement", serde_json::json!({}))
                            .await?;
                    }
                    sqlx::query(
                        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                         VALUES ($1, $2, $3, $4, $5)",
                    )
                    .bind(actor)
                    .bind("completion_finalised_after_hold_release")
                    .bind("payment")
                    .bind(payment_id.to_string())
                    .bind(serde_json::json!({
                        "hold_id": hold_id.to_string(),
                        "occurred_at": occurred_at,
                    }))
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }

    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-418: the override contrast — ours/scheme clearable; the hard stop
// refuses its own override.
// ---------------------------------------------------------------------------

pub async fn clear_screening_block(
    pool: &PgPool,
    decision_id: Uuid,
    actor: &str,
    reason: &str,
) -> Result<()> {
    let row = sqlx::query(
        "SELECT sd.origin, sd.decision, \
                COALESCE(sd.account_id, b.account_id) AS resolved_account_id, \
                COALESCE(p.tenant_key, pb.tenant_key) AS resolved_tenant_key \
         FROM screening_decisions sd \
         LEFT JOIN accounts a ON a.id = sd.account_id \
         LEFT JOIN products p ON p.id = a.product_id \
         LEFT JOIN beneficiaries b ON b.id = sd.beneficiary_id \
         LEFT JOIN accounts ab ON ab.id = b.account_id \
         LEFT JOIN products pb ON pb.id = ab.product_id \
         WHERE sd.id = $1",
    )
    .bind(decision_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("screening decision {decision_id}")))?;
    let origin: String = row.try_get("origin")?;
    let decision: String = row.try_get("decision")?;
    let resolved_account_id: Option<Uuid> = row.try_get("resolved_account_id")?;
    let resolved_tenant_key: Option<String> = row.try_get("resolved_tenant_key")?;
    if decision != "block" {
        return Err(Error::validation("only block decisions can be overridden"));
    }
    if origin == "funding_partner" {
        return Err(Error::refused(
            "funding partner blocks are hard stops and cannot be overridden (FR-418, DR-17)",
        ));
    }
    if reason.trim().is_empty() {
        return Err(Error::validation("an override needs a reason"));
    }
    let tenant_key = resolved_tenant_key.unwrap_or_else(|| "platform".to_string());
    // WS 2.3 / SEC-11: the override and its tenant-scoped audit record commit together.
    let mut tx = crate::db::begin_tenant_tx(pool, &tenant_key).await?;
    sqlx::query(
        "INSERT INTO screening_overrides (id, decision_id, overridden_by, reason) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(decision_id)
    .bind(actor)
    .bind(reason.trim())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, tenant_key, account_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(actor)
    .bind("screening_block_overridden")
    .bind("screening_decision")
    .bind(decision_id.to_string())
    .bind(serde_json::json!({
        "origin": origin,
        "reason": reason.trim(),
        "account_id": resolved_account_id.map(|u| u.to_string()),
    }))
    .bind(&tenant_key)
    .bind(resolved_account_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-807: freeze / restrict
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct FreezeRequest {
    pub account_id: Uuid,
    pub reason: String,
    pub scope: String,
    pub duration_hours: i64,
    pub actor: String,
}

pub async fn freeze_account(pool: &PgPool, req: FreezeRequest) -> Result<Uuid> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a freeze without a reason is not a freeze (FR-807)",
        ));
    }
    if req.scope != "full" {
        return Err(Error::validation(
            "the only supported freeze scope is 'full'; partial scopes arrive with \
             the lifecycle stories (FR-807)",
        ));
    }
    if req.duration_hours <= 0 {
        return Err(Error::validation(
            "freeze duration must be positive (FR-807)",
        ));
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("open") => {}
        Some("frozen") => {
            return Err(Error::refused("the account is already frozen (FR-807)"));
        }
        Some(other) => {
            return Err(Error::refused(format!(
                "a {other} account cannot be frozen (FR-807)"
            )));
        }
        None => return Err(Error::NotFound(format!("account {}", req.account_id))),
    }

    // WS 2.3: the freeze record, the status change and the audit commit
    // together. (The double-freeze race is lifecycle territory — WS 2.4.)
    let id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let locked_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(req.account_id)
            .fetch_optional(&mut *tx)
            .await?;
    match locked_status.as_deref() {
        Some("open") => {}
        Some("frozen") => {
            return Err(Error::refused("the account is already frozen (FR-807)"));
        }
        Some(other) => {
            return Err(Error::refused(format!(
                "a {other} account cannot be frozen (FR-807)"
            )));
        }
        None => return Err(Error::NotFound(format!("account {}", req.account_id))),
    }
    let upd =
        sqlx::query("UPDATE accounts SET status = 'frozen' WHERE id = $1 AND status = 'open'")
            .bind(req.account_id)
            .execute(&mut *tx)
            .await?;
    if upd.rows_affected() != 1 {
        return Err(Error::refused(
            "account status changed concurrently; freeze aborted (FR-807)",
        ));
    }
    sqlx::query(
        "INSERT INTO account_freezes (id, account_id, reason, scope, requested_by, expires_at) \
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(hours => $6))",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.reason.trim())
    .bind(&req.scope)
    .bind(&req.actor)
    .bind(req.duration_hours.min(i32::MAX as i64) as i32)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("account_frozen")
    .bind("account")
    .bind(req.account_id.to_string())
    .bind(serde_json::json!({
        "reason": req.reason.trim(),
        "scope": req.scope,
        "duration_hours": req.duration_hours,
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn unfreeze_account(
    pool: &PgPool,
    account_id: Uuid,
    actor: &str,
    reason: &str,
) -> Result<()> {
    if reason.trim().is_empty() {
        return Err(Error::validation("an unfreeze needs a reason (FR-807)"));
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
    match status.as_deref() {
        Some("frozen") => {}
        Some(other) => {
            return Err(Error::refused(format!(
                "the account is not frozen (it is {other}) (FR-807)"
            )));
        }
        None => return Err(Error::NotFound(format!("account {account_id}"))),
    }
    // WS 2.3: the close-out, the status change and the audit commit
    // together.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    sqlx::query(
        "UPDATE account_freezes SET ended_at = now(), end_reason = $2 \
         WHERE account_id = $1 AND ended_at IS NULL",
    )
    .bind(account_id)
    .bind(reason.trim())
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE accounts SET status = 'open' WHERE id = $1 AND status = 'frozen'")
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind("account_unfrozen")
    .bind("account")
    .bind(account_id.to_string())
    .bind(serde_json::json!({ "reason": reason.trim() }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
