use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::service::outbox;

// ---------------------------------------------------------------------------

pub struct RecordSchemeStatusRequest {
    pub payment_id: Uuid,
    pub scheme: String,
    /// The scheme-native code — translated through the declared mapping,
    /// never shown to the customer (FR-417).
    pub scheme_code: String,
    pub occurred_at: DateTime<Utc>,
    pub reason: Option<String>,
}

/// The customer-facing view of a payment: exactly three states, each with
/// its time (FR-402, FR-402b). Scheme-native codes never appear here.
#[derive(Debug)]
pub struct PaymentStatusView {
    pub payment_id: Uuid,
    /// Exactly one of: pending | completed | failed.
    pub state: String,
    /// Pending carries an expected-by (FR-402b).
    pub expected_by: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
    /// Failed carries a mandatory readable reason (FR-402).
    pub failure_reason: Option<String>,
}

pub async fn record_scheme_status(
    pool: &PgPool,
    req: RecordSchemeStatusRequest,
) -> Result<PaymentStatusView> {
    // The payment must exist.
    let current: String = sqlx::query_scalar("SELECT status FROM payments WHERE id = $1")
        .bind(req.payment_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;

    // FR-416 / R12: every customer state is traceable to a scheme status
    // through a declared mapping. Mappings are platform-global (one declared
    // mapping per scheme code, keyed by scheme+code) — there is no per-tenant
    // override today, deliberately: a tenant's scheme codes come from the
    // same scheme operator. An unmapped code raises an alarm and never
    // defaults to Pending.
    let mapped: Option<String> = sqlx::query_scalar(
        "SELECT customer_state FROM scheme_status_mappings \
         WHERE scheme = $1 AND scheme_code = $2",
    )
    .bind(&req.scheme)
    .bind(&req.scheme_code)
    .fetch_optional(pool)
    .await?;
    let Some(customer_state) = mapped else {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
             VALUES ('scheme-interface', 'unmapped_scheme_code_alarm', 'payment', $1, $2, $3)",
        )
        .bind(req.payment_id.to_string())
        .bind(serde_json::json!({
            "scheme": req.scheme,
            "scheme_code": req.scheme_code,
        }))
        .bind(format!(
            "scheme code '{}' from {} is not in the declared mapping; \
             the payment state was left untouched",
            req.scheme_code, req.scheme
        ))
        .execute(pool)
        .await?;
        // FR-417 / R6: the scheme-native code is an internal detail — it is
        // recorded in the audit row above, never echoed in a customer-facing
        // refusal. An unrecognised status is reported in plain language.
        return Err(Error::refused(
            "the payment network returned an unmapped status — it is not declared \
             in our mapping; the payment was left unchanged and the status has been \
             recorded for investigation",
        ));
    };

    // FR-402b: finality is the scheme's, not the status's — a completed
    // (or failed) payment is final. A return would be an event attached to
    // the payment (US-203), never a status change.
    //
    // S8: replay-tolerant — if the payment is already in a final state, return
    // the current state instead of an error, making the endpoint idempotent.
    if current != "pending" {
        return payment_status(pool, req.payment_id).await;
    }

    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Serialize scheme/funding state transitions on the payment row.
    let locked_row = sqlx::query(
        "SELECT status, reservation_movement_id, funding_reserved, currency \
         FROM payments WHERE id = $1 FOR UPDATE",
    )
    .bind(req.payment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;
    let current: String = locked_row.try_get("status")?;
    let reservation_id: Option<Uuid> = locked_row.try_get("reservation_movement_id")?;
    let funding_reserved: Option<Decimal> = locked_row.try_get("funding_reserved")?;
    let currency: String = locked_row.try_get("currency")?;
    // S8: replay-tolerant — if the payment is already in a final state (e.g.,
    // concurrent request changed it), return the current state instead of an
    // error, making the endpoint idempotent.
    if current != "pending" {
        drop(tx);
        return payment_status(pool, req.payment_id).await;
    }

    // FR-805: screening before release — an unexpired fraud hold defers a
    // completed event; the payment stays pending until the hold is
    // released (or lapses at its disclosed expiry). The event is still
    // recorded, so the history stays complete.
    let mut deferred: Option<(Uuid, String)> = None;

    match customer_state.as_str() {
        "completed" => {
            let hold: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT id, kind FROM hold_details \
                 WHERE payment_id = $1 AND status = 'active' AND expires_at > now() \
                 ORDER BY created_at LIMIT 1",
            )
            .bind(req.payment_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(pair) = hold {
                deferred = Some(pair);
            } else {
                let upd = sqlx::query(
                    "UPDATE payments SET status = 'completed', completed_at = $2 \
                     WHERE id = $1 AND status = 'pending'",
                )
                .bind(req.payment_id)
                .bind(req.occurred_at)
                .execute(&mut *tx)
                .await?;
                if upd.rows_affected() != 1 {
                    return Err(Error::refused(
                        "payment status changed concurrently; cannot complete",
                    ));
                }
                // TR-22 → capture: the reservation taken at acceptance becomes
                // the real debit. The money has genuinely left.
                if let Some(reservation_id) = reservation_id {
                    let cap = sqlx::query(
                        "UPDATE movements SET status = 'cleared', \
                         reason = 'payment completed; capacity reservation captured' \
                         WHERE id = $1 AND status = 'held'",
                    )
                    .bind(reservation_id)
                    .execute(&mut *tx)
                    .await?;
                    if cap.rows_affected() == 1 {
                        // WS 2.6 (TR-08): the capture flip rides the stream.
                        outbox::record(&mut *tx, reservation_id, "movement", serde_json::json!({}))
                            .await?;
                    }
                }
            }
        }
        "failed" => {
            // FR-402: Failed carries a mandatory readable reason — even
            // when the scheme gives none. Plain language, never the
            // scheme-native code (FR-417).
            let reason = req.reason.clone().unwrap_or_else(|| {
                "the payment was rejected by the receiving bank; \
                 contact us and we will explain what happened"
                    .to_string()
            });
            let upd = sqlx::query(
                "UPDATE payments SET status = 'failed', failed_at = $2, failure_reason = $3 \
                 WHERE id = $1 AND status = 'pending'",
            )
            .bind(req.payment_id)
            .bind(req.occurred_at)
            .bind(&reason)
            .execute(&mut *tx)
            .await?;
            if upd.rows_affected() != 1 {
                return Err(Error::refused(
                    "payment status changed concurrently; cannot fail",
                ));
            }
            // TR-22 → release: the payment never went out, so the capacity
            // reservation is cancelled and availability is restored.
            if let Some(reservation_id) = reservation_id {
                let rel = sqlx::query(
                    "UPDATE movements SET status = 'cancelled', \
                     reason = 'payment failed; capacity reservation released' \
                     WHERE id = $1 AND status = 'held'",
                )
                .bind(reservation_id)
                .execute(&mut *tx)
                .await?;
                if rel.rows_affected() == 1 {
                    // WS 2.6 (TR-08): the release flip rides the stream.
                    outbox::record(&mut *tx, reservation_id, "movement", serde_json::json!({}))
                        .await?;
                }
            }
            // WS 2.4 / DR-18: scheme failure before settlement restores
            // the confirmed-funding reservation (TR-22 release, funding
            // side). Settlement consumes it; nothing here touches that.
            if let Some(reserved) = funding_reserved {
                sqlx::query(
                    "UPDATE funding_positions SET available = available + $1, updated_at = now() \
                     WHERE currency = $2 AND tenant_key = (SELECT pr.tenant_key \
                       FROM payments pa JOIN accounts a ON a.id = pa.account_id \
                       JOIN products pr ON pr.id = a.product_id WHERE pa.id = $3)",
                )
                .bind(reserved)
                .bind(&currency)
                .bind(req.payment_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        // "pending" maps to pending: the state is already pending; the
        // event is still recorded so the history is complete.
        _ => {}
    }

    // FR-402: scheme activity is an event attached to the payment.
    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, scheme, scheme_code, \
         occurred_at, detail) \
         VALUES ($1, $2, 'scheme_status', $3, $4, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(req.payment_id)
    .bind(&req.scheme)
    .bind(&req.scheme_code)
    .bind(req.occurred_at)
    .bind(serde_json::json!({
        "customer_state": customer_state,
        "reason": req.reason,
        "completion_deferred": deferred.is_some(),
        "completion_deferred_by_hold": deferred
            .as_ref()
            .map(|(id, kind)| {
                serde_json::json!({"hold_id": id.to_string(), "kind": kind})
            }),
    }))
    .execute(&mut *tx)
    .await?;

    if let Some((hold_id, kind)) = &deferred {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
             VALUES ('scheme-interface', 'completion_deferred_by_hold', 'payment', $1, $2)",
        )
        .bind(req.payment_id.to_string())
        .bind(serde_json::json!({
            "hold_id": hold_id.to_string(),
            "kind": kind,
            "scheme_code": req.scheme_code,
        }))
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    payment_status(pool, req.payment_id).await
}

/// FR-414: status enquiry — the customer-facing view at any time. Exactly
/// three states, each with its time; scheme-native codes never appear.
pub async fn payment_status(pool: &PgPool, payment_id: Uuid) -> Result<PaymentStatusView> {
    let row = sqlx::query(
        "SELECT status, expected_by, completed_at, failed_at, failure_reason \
         FROM payments WHERE id = $1",
    )
    .bind(payment_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {payment_id}")))?;

    Ok(PaymentStatusView {
        payment_id,
        state: row.try_get("status")?,
        expected_by: row.try_get("expected_by")?,
        completed_at: row.try_get("completed_at")?,
        failed_at: row.try_get("failed_at")?,
        failure_reason: row.try_get("failure_reason")?,
    })
}

// ---------------------------------------------------------------------------
// Returns and recalls (US-203, DR-19, FR-402a/407/412/415)
// ---------------------------------------------------------------------------

pub struct RecordReturnRequest {
    pub payment_id: Uuid,
    /// Plain-language reason — mandatory (FR-407: communicated in plain
    /// terms).
    pub reason: String,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
}

#[derive(Debug)]
pub struct ReturnResult {
    /// The new credit movement, linked to the payment it returns
    /// (FR-402a: a Completed payment is never silently reversed).
    pub credit_movement_id: Uuid,
    pub event_id: Uuid,
    /// Total returned: amount + fee (the customer bears no cost for a
    /// payment that never landed; who bears return *fees* is Q-14 —
    /// negotiable).
    pub amount_returned: Decimal,
}

pub async fn record_payment_return(
    pool: &PgPool,
    req: RecordReturnRequest,
) -> Result<ReturnResult> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a return must carry a plain-language reason (FR-407)",
        ));
    }

    let credit_id = Uuid::now_v7();
    let event_id = Uuid::now_v7();

    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Lock the payment row and re-verify status & uniqueness inside tx
    // (backed by payment_events_single_return_idx).
    let locked = sqlx::query(
        "SELECT status, currency, amount, fee_total, reference, account_id \
         FROM payments WHERE id = $1 FOR UPDATE",
    )
    .bind(req.payment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;
    let status: String = locked.try_get("status")?;
    if status != "completed" {
        return Err(Error::refused(format!(
            "the payment is {status}, not completed — only a completed payment \
             that has landed can be returned"
        )));
    }
    let already: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM payment_events \
         WHERE payment_id = $1 AND event_type = 'return'",
    )
    .bind(req.payment_id)
    .fetch_one(&mut *tx)
    .await?;
    if already > 0 {
        return Err(Error::refused(
            "this payment has already been returned; a second return must be \
             raised as a new investigation, not a duplicate credit",
        ));
    }
    let currency: String = locked.try_get("currency")?;
    let amount: Decimal = locked.try_get("amount")?;
    let fee_total: Decimal = locked.try_get("fee_total")?;
    let reference: Option<String> = locked.try_get("reference")?;
    let account_id: Uuid = locked.try_get("account_id")?;
    let amount_returned = amount + fee_total;

    // FR-402a: a NEW credit movement linked to the payment — the payment's
    // own status is never silently reversed.
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        credit_id,
        account_id,
        &currency,
        amount_returned,
        "credit",
        req.occurred_at.date_naive(),
        req.occurred_at.date_naive(),
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'payment-return', $6, $7, $8, $9, $10)",
    )
    .bind(credit_id)
    .bind(account_id)
    .bind(&currency)
    .bind(amount_returned)
    .bind(req.occurred_at.date_naive())
    .bind(&req.reason)
    // FR-412: the remittance reference survives end-to-end.
    .bind(&reference)
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the return rides the stream — linked to the
    // payment it comes back from.
    outbox::record(
        &mut *tx,
        credit_id,
        "payment-return",
        serde_json::json!({"payment_id": req.payment_id}),
    )
    .await?;

    // FR-402: the return is an event attached to the payment.
    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at, detail) \
         VALUES ($1, $2, 'return', $3, $4)",
    )
    .bind(event_id)
    .bind(req.payment_id)
    .bind(req.occurred_at)
    .bind(serde_json::json!({
        "credit_movement_id": credit_id.to_string(),
        "amount_returned": amount_returned.to_string(),
        "reason": req.reason,
    }))
    .execute(&mut *tx)
    .await?;

    // FR-901: who recorded the return, what, when, why.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'payment_returned', 'payment', $2, $3, $4)",
    )
    .bind(&req.actor)
    .bind(req.payment_id.to_string())
    .bind(serde_json::json!({
        "credit_movement_id": credit_id.to_string(),
        "amount_returned": amount_returned.to_string(),
    }))
    .bind(&req.reason)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ReturnResult {
        credit_movement_id: credit_id,
        event_id,
        amount_returned,
    })
}

pub struct RecallRequest {
    pub payment_id: Uuid,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
}

/// FR-422: funding could not be confirmed *after* submission — the
/// payment fails with a readable reason and its reservation is released.
/// Distinct from refusal-before-submission: the payment existed.
pub async fn fail_payment_for_funding(
    pool: &PgPool,
    payment_id: Uuid,
    reason: &str,
    actor: &str,
) -> Result<()> {
    if reason.trim().is_empty() {
        return Err(Error::validation(
            "a funding failure must carry a readable reason",
        ));
    }

    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    let row = sqlx::query(
        "SELECT status, reservation_movement_id, funding_reserved, currency \
         FROM payments WHERE id = $1 FOR UPDATE",
    )
    .bind(payment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {payment_id}")))?;
    let status: String = row.try_get("status")?;
    if status != "pending" {
        // FR-402b: finality is the scheme's — a completed (or failed)
        // payment cannot be failed by funding.
        return Err(Error::refused(format!(
            "payment is {status} and final; funding can only fail a pending payment"
        )));
    }
    let reservation_id: Option<Uuid> = row.try_get("reservation_movement_id")?;
    let funding_reserved: Option<Decimal> = row.try_get("funding_reserved")?;
    let currency: String = row.try_get("currency")?;

    let upd = sqlx::query(
        "UPDATE payments SET status = 'failed', failed_at = now(), failure_reason = $2 \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(payment_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    if upd.rows_affected() != 1 {
        return Err(Error::refused(
            "payment status changed concurrently; cannot fail on funding",
        ));
    }

    // The reservation is released — the money is back.
    if let Some(reservation_id) = reservation_id {
        let rel = sqlx::query(
            "UPDATE movements \
             SET status = 'cancelled', \
                 reason = 'payment failed on funding; capacity reservation released' \
             WHERE id = $1 AND status = 'held'",
        )
        .bind(reservation_id)
        .execute(&mut *tx)
        .await?;
        if rel.rows_affected() == 1 {
            // WS 2.6 (TR-08): the release flip rides the stream.
            outbox::record(&mut *tx, reservation_id, "movement", serde_json::json!({})).await?;
        }
    }

    // WS 2.4 / DR-18: the confirmed-funding reservation is restored —
    // the position never left, so it comes back. Post-funding
    // acceptance reserved nothing (funding_reserved is NULL), so
    // nothing returns.
    if let Some(reserved) = funding_reserved {
        sqlx::query(
            "UPDATE funding_positions SET available = available + $1, updated_at = now() \
             WHERE currency = $2 AND tenant_key = (SELECT pr.tenant_key \
               FROM payments pa JOIN accounts a ON a.id = pa.account_id \
               JOIN products pr ON pr.id = a.product_id WHERE pa.id = $3)",
        )
        .bind(reserved)
        .bind(&currency)
        .bind(payment_id)
        .execute(&mut *tx)
        .await?;
    }

    // FR-402: the failure is an event attached to the payment.
    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at, detail) \
         VALUES ($1, $2, 'funding_failure', now(), $3)",
    )
    .bind(Uuid::now_v7())
    .bind(payment_id)
    .bind(serde_json::json!({ "reason": reason, "actor": actor }))
    .execute(&mut *tx)
    .await?;

    // FR-901: who failed it on funding, and why.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'payment_failed_funding', 'payment', $2, $3, $4)",
    )
    .bind(actor)
    .bind(payment_id.to_string())
    .bind(serde_json::json!({}))
    .bind(reason)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// FR-415: a recall request is recorded as an event attached to the
/// payment — it never changes the payment's status (finality is the
/// scheme's, FR-402b).
pub async fn request_recall(pool: &PgPool, req: RecallRequest) -> Result<Uuid> {
    request_recall_with_reason(pool, req, None).await
}

/// FR-415 / DOM-07: record a recall request along with an optional operator
/// justification persisted in both `payment_events.detail` and `audit_log`.
pub async fn request_recall_with_reason(
    pool: &PgPool,
    req: RecallRequest,
    reason: Option<&str>,
) -> Result<Uuid> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT pay.account_id, COALESCE(pay.tenant_key, p.tenant_key) \
         FROM payments pay \
         JOIN accounts a ON a.id = pay.account_id \
         JOIN products p ON p.id = a.product_id \
         WHERE pay.id = $1",
    )
    .bind(req.payment_id)
    .fetch_optional(pool)
    .await?;
    let Some((account_id, tenant_key)) = row else {
        return Err(Error::NotFound(format!("payment {}", req.payment_id)));
    };

    let event_id = Uuid::now_v7();
    let mut tx = crate::db::begin_tenant_tx(pool, &tenant_key).await?;

    let mut event_detail = serde_json::json!({ "actor": req.actor });
    let mut audit_detail = serde_json::json!({
        "event_id": event_id.to_string(),
        "account_id": account_id.to_string(),
    });
    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        event_detail["reason"] = serde_json::json!(r);
        audit_detail["reason"] = serde_json::json!(r);
    }

    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at, detail) \
         VALUES ($1, $2, 'recall_request', $3, $4)",
    )
    .bind(event_id)
    .bind(req.payment_id)
    .bind(req.occurred_at)
    .bind(&event_detail)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, tenant_key, account_id) \
         VALUES ($1, 'recall_requested', 'payment', $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind(req.payment_id.to_string())
    .bind(&audit_detail)
    .bind(&tenant_key)
    .bind(account_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(event_id)
}

// ---------------------------------------------------------------------------
// Scheduled and recurring payments (US-204, FR-408/410/411, TR-24)
