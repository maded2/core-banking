//! Bulk payments (US-205, Epic 2).
//!
//! Realises: FR-409 (bulk submission with per-item results and a
//! reconcilable batch total), FR-411 (a restarted batch with the same key
//! replays the original outcome and moves nothing twice), FR-806 (every
//! rejected item carries a plain-language reason), FR-901 (the batch is
//! audited).
//!
//! Scope: batches are single-currency. Cross-currency payment disclosure
//! (FR-413) rides on the conversion service (US-103) and is tracked as a
//! follow-up within Epic 2 — not silently skipped.
//!
//! Idempotency rail (FR-411): the batch claims its key in `operations`
//! before any item is processed, and stores the final per-item outcome
//! under the same key. A replay therefore returns exactly what went out —
//! including items that were rejected — and can never process twice. A
//! crash between claim and completion leaves the key 'in_progress'; a
//! later resubmission is told so rather than risking a double run.

use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::deposits;
use crate::service::payments::{self, SubmitPaymentRequest};
use crate::service::tenancy;

pub struct BatchItemRequest {
    pub beneficiary_id: Uuid,
    pub amount: Decimal,
    pub reference: Option<String>,
}

pub struct SubmitBatchRequest {
    pub account_id: Uuid,
    pub currency: String,
    /// FR-411: a restarted batch with the same key never duplicates the
    /// items that already went out.
    pub idempotency_key: String,
    pub items: Vec<BatchItemRequest>,
    pub actor: String,
}

/// Per-item result (FR-409): every item's fate is reported, with a plain
/// reason where it was not submitted (FR-806).
#[derive(Debug)]
pub struct BatchItemOutcome {
    pub seq: usize,
    pub submitted: bool,
    pub payment_id: Option<Uuid>,
    pub reason: Option<String>,
}

#[derive(Debug)]
pub struct BatchResult {
    pub batch_id: Uuid,
    /// True when this call replayed a batch already submitted under the
    /// same idempotency key.
    pub duplicated: bool,
    pub item_count: usize,
    pub submitted_count: usize,
    pub rejected_count: usize,
    /// Reconcilable totals (FR-409): amounts and fees of the items that
    /// actually went out.
    pub total_amount: Decimal,
    pub total_fees: Decimal,
    pub total_cost: Decimal,
    pub items: Vec<BatchItemOutcome>,
}

/// FR-411 / TR-14: read back a completed batch stored under a
/// tenant-scoped idempotency key.
async fn fetch_stored(pool: &PgPool, tenant: &str, key: &str) -> Result<Option<BatchResult>> {
    let row = sqlx::query(
        "SELECT result FROM operations \
         WHERE tenant_key = $1 AND idempotency_key = $2 AND kind = 'payment_batch'",
    )
    .bind(tenant)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let v: serde_json::Value = row.try_get("result")?;
    if v["status"].as_str() != Some("complete") {
        return Ok(None);
    }

    let malformed = || Error::validation("stored batch result is malformed");
    let batch_id =
        Uuid::parse_str(v["batch_id"].as_str().ok_or_else(malformed)?).map_err(|_| malformed())?;

    let mut items = Vec::new();
    if let Some(arr) = v["items"].as_array() {
        for i in arr {
            items.push(BatchItemOutcome {
                seq: i["seq"].as_u64().unwrap_or(0) as usize,
                submitted: i["submitted"].as_bool().unwrap_or(false),
                payment_id: i["payment_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                reason: i["reason"].as_str().map(|s| s.to_string()),
            });
        }
    }

    let dec = |field: &str| -> Result<Decimal> {
        v[field]
            .as_str()
            .ok_or_else(malformed)?
            .parse::<Decimal>()
            .map_err(|_| malformed())
    };

    Ok(Some(BatchResult {
        batch_id,
        duplicated: true,
        item_count: v["item_count"].as_u64().unwrap_or(0) as usize,
        submitted_count: v["submitted_count"].as_u64().unwrap_or(0) as usize,
        rejected_count: v["rejected_count"].as_u64().unwrap_or(0) as usize,
        total_amount: dec("total_amount")?,
        total_fees: dec("total_fees")?,
        total_cost: dec("total_cost")?,
        items,
    }))
}

pub async fn submit_batch(pool: &PgPool, req: SubmitBatchRequest) -> Result<BatchResult> {
    if req.items.is_empty() {
        return Err(Error::validation("a batch must contain at least one item"));
    }
    for item in &req.items {
        if item.amount <= Decimal::ZERO {
            return Err(Error::validation("batch item amounts must be positive"));
        }
    }

    // FR-411 / TR-14: the rail is tenant-scoped — resolve the tenant the
    // key lives in before reading it back. A completed batch under this
    // key replays its stored outcome.
    let tenant = tenancy::require_active_account_tenant(pool, req.account_id).await?;
    if let Some(stored) = fetch_stored(pool, &tenant, &req.idempotency_key).await? {
        return Ok(stored);
    }

    payments::require_account_open(pool, req.account_id).await?;
    // WS 2.4 / FR-106: the same joint-account rule gates the batch as a
    // whole — an account-level rule refuses before any item is created.
    let instructions: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(req.account_id)
            .fetch_optional(pool)
            .await?;
    if instructions.as_deref() == Some("all") {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a batch cannot move directly (FR-106)",
        ));
    }
    let cfg = payments::load_config(pool, &tenant, &req.currency).await?;
    let fee = payments::fee_total(&cfg);
    let currency = Currency::parse(&req.currency)?;

    // TR-14 / TR-21: a key already claimed by an interrupted batch resumes
    // BEFORE the whole-batch funds check — part of the batch has already
    // spent the funds that check would count again.
    if let Some(stored) = tenancy::operation_result(pool, &tenant, &req.idempotency_key).await?
        && stored["status"].as_str() != Some("complete")
    {
        let interrupted = Uuid::parse_str(
            stored["batch_id"]
                .as_str()
                .ok_or_else(|| Error::validation("stored batch claim is malformed"))?,
        )
        .map_err(|_| Error::validation("stored batch claim is malformed"))?;
        return resume_batch(pool, &tenant, interrupted, &req, fee).await;
    }

    // The whole-batch funds check happens before commitment: a batch that
    // cannot be covered is refused as a whole and reserves nothing.
    let mut gross = Decimal::ZERO;
    for item in &req.items {
        gross += item.amount;
    }
    let mut required = gross;
    for _ in 0..req.items.len() {
        required += fee;
    }
    let view = deposits::balance_view(pool, req.account_id, currency).await?;
    if required > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, required {} \
             for the whole batch ({} items plus {} fee each)",
            req.currency,
            view.available,
            required,
            req.items.len(),
            fee
        )));
    }

    // FR-411 / TR-21: claim the tenant-scoped idempotency key before
    // anything moves; the claim carries the batch id so an interrupted
    // batch can be found and resumed.
    let batch_id = Uuid::now_v7();
    let claimed = sqlx::query(
        "INSERT INTO operations (tenant_key, idempotency_key, kind, result) \
         VALUES ($1, $2, 'payment_batch', $3) \
         ON CONFLICT (tenant_key, idempotency_key) DO NOTHING",
    )
    .bind(&tenant)
    .bind(&req.idempotency_key)
    .bind(serde_json::json!({
        "status": "in_progress",
        "batch_id": batch_id.to_string(),
    }))
    .execute(pool)
    .await?;
    if claimed.rows_affected() == 0 {
        // FR-411 / TR-21: the key was already claimed — either the batch
        // completed (replay the stored outcome) or the caller that claimed
        // it died mid-flight (resume the pending items).
        let stored = tenancy::operation_result(pool, &tenant, &req.idempotency_key)
            .await?
            .ok_or_else(|| {
                Error::NotFound(format!("batch key {} vanished", req.idempotency_key))
            })?;
        if stored["status"].as_str() == Some("complete") {
            return fetch_stored(pool, &tenant, &req.idempotency_key)
                .await?
                .ok_or_else(|| Error::validation("stored batch result is malformed"));
        }
        let interrupted = Uuid::parse_str(
            stored["batch_id"]
                .as_str()
                .ok_or_else(|| Error::validation("stored batch claim is malformed"))?,
        )
        .map_err(|_| Error::validation("stored batch claim is malformed"))?;
        return resume_batch(pool, &tenant, interrupted, &req, fee).await;
    }
    sqlx::query(
        "INSERT INTO payment_batches (id, account_id, currency, status, item_count, created_by) \
         VALUES ($1, $2, $3, 'open', $4, $5)",
    )
    .bind(batch_id)
    .bind(req.account_id)
    .bind(&req.currency)
    .bind(req.items.len() as i32)
    .bind(&req.actor)
    .execute(pool)
    .await?;

    for (seq, item) in req.items.iter().enumerate() {
        sqlx::query(
            "INSERT INTO payment_batch_items (id, batch_id, seq, beneficiary_id, amount, reference) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(batch_id)
        .bind(seq as i32)
        .bind(item.beneficiary_id)
        .bind(item.amount)
        .bind(&item.reference)
        .execute(pool)
        .await?;
    }

    // Process each item: one commercial intent per item, each reserving
    // its own capacity at acceptance (TR-22 via submit_payment). A
    // rejected item never hides the others (FR-409).
    let mut outcomes = Vec::with_capacity(req.items.len());
    let mut submitted_count = 0usize;
    let mut rejected_count = 0usize;
    let mut total_amount = Decimal::ZERO;
    let mut total_fees = Decimal::ZERO;

    for (seq, item) in req.items.iter().enumerate() {
        let attempt = payments::submit_payment(
            pool,
            SubmitPaymentRequest {
                account_id: req.account_id,
                beneficiary_id: item.beneficiary_id,
                currency: req.currency.clone(),
                amount: item.amount,
                reference: item.reference.clone(),
                instant_requested: false,
                accept_post_funding: false,
                // TR-21: the per-item key is deterministic — a resumed or
                // re-run batch returns the original payment for an item
                // that already went out, never a second one.
                idempotency_key: format!("batch-item-{batch_id}-{seq}"),
                actor: req.actor.clone(),
            },
        )
        .await;

        match attempt {
            Ok(sub) => {
                sqlx::query(
                    "UPDATE payment_batch_items SET outcome = 'submitted', payment_id = $2 \
                     WHERE batch_id = $1 AND seq = $3",
                )
                .bind(batch_id)
                .bind(sub.payment_id)
                .bind(seq as i32)
                .execute(pool)
                .await?;
                submitted_count += 1;
                total_amount += item.amount;
                total_fees += fee;
                outcomes.push(BatchItemOutcome {
                    seq,
                    submitted: true,
                    payment_id: Some(sub.payment_id),
                    reason: None,
                });
            }
            Err(e) => {
                // FR-806: the per-item reason is plain language.
                let reason = e.to_string();
                sqlx::query(
                    "UPDATE payment_batch_items SET outcome = 'rejected', rejection_reason = $2 \
                     WHERE batch_id = $1 AND seq = $3",
                )
                .bind(batch_id)
                .bind(&reason)
                .bind(seq as i32)
                .execute(pool)
                .await?;
                rejected_count += 1;
                outcomes.push(BatchItemOutcome {
                    seq,
                    submitted: false,
                    payment_id: None,
                    reason: Some(reason),
                });
            }
        }
    }

    finalize_batch(
        pool,
        &tenant,
        batch_id,
        &req.actor,
        &req.currency,
        &req.idempotency_key,
        outcomes,
        submitted_count,
        rejected_count,
        total_amount,
        total_fees,
    )
    .await
}

/// FR-411 / TR-21: close the batch, store the outcome under the claimed
/// tenant-scoped key, and audit (FR-901) — together, so the rail and the
/// record agree. Shared by the fresh path and the resume path.
#[allow(clippy::too_many_arguments)] // FR-411 / TR-21: the closing rail takes
// the batch, the key, and the reconciled statistics as separate, plain values.
async fn finalize_batch(
    pool: &PgPool,
    tenant: &str,
    batch_id: Uuid,
    actor: &str,
    currency: &str,
    idempotency_key: &str,
    outcomes: Vec<BatchItemOutcome>,
    submitted_count: usize,
    rejected_count: usize,
    total_amount: Decimal,
    total_fees: Decimal,
) -> Result<BatchResult> {
    let total_cost = total_amount + total_fees;
    let item_count = outcomes.len();

    let result_json = serde_json::json!({
        "status": "complete",
        "batch_id": batch_id.to_string(),
        "item_count": item_count,
        "submitted_count": submitted_count,
        "rejected_count": rejected_count,
        "total_amount": total_amount.to_string(),
        "total_fees": total_fees.to_string(),
        "total_cost": total_cost.to_string(),
        "items": outcomes.iter().map(|o| serde_json::json!({
            "seq": o.seq,
            "submitted": o.submitted,
            "payment_id": o.payment_id.map(|p| p.to_string()),
            "reason": o.reason,
        })).collect::<Vec<_>>(),
    });

    let mut tx = crate::db::begin_tenant_tx(pool, tenant).await?;
    sqlx::query(
        "UPDATE payment_batches SET status = 'closed', total_amount = $2, total_fee = $3 WHERE id = $1",
    )
    .bind(batch_id)
    .bind(total_amount)
    .bind(total_fees)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE operations SET result = $2 \
         WHERE tenant_key = $3 AND idempotency_key = $1 AND kind = 'payment_batch'",
    )
    .bind(idempotency_key)
    .bind(result_json)
    .bind(tenant)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'payment_batch_submitted', 'payment_batch', $2, $3)",
    )
    .bind(actor)
    .bind(batch_id.to_string())
    .bind(serde_json::json!({
        "currency": currency,
        "item_count": item_count,
        "submitted_count": submitted_count,
        "rejected_count": rejected_count,
        "total_amount": total_amount.to_string(),
        "total_fees": total_fees.to_string(),
        "total_cost": total_cost.to_string(),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(BatchResult {
        batch_id,
        duplicated: false,
        item_count,
        submitted_count,
        rejected_count,
        total_amount,
        total_fees,
        total_cost,
        items: outcomes,
    })
}

/// FR-411 / TR-21: resume a batch whose caller died mid-flight. The items
/// that already went out are not duplicated — each carries a deterministic
/// per-item idempotency key — and the ones still pending are submitted now.
/// The batch-level funds check is not re-run: the original submission made
/// it, and each item's own submission checks govern from here.
async fn resume_batch(
    pool: &PgPool,
    tenant: &str,
    batch_id: Uuid,
    req: &SubmitBatchRequest,
    fee: Decimal,
) -> Result<BatchResult> {
    // H-4: lock the batch row FOR UPDATE and verify ownership so concurrent
    // resume attempts serialize and another account cannot hijack the batch.
    let mut lock_tx = crate::db::begin_tenant_tx(pool, tenant).await?;
    let batch_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM payment_batches WHERE id = $1 FOR UPDATE")
            .bind(batch_id)
            .fetch_optional(&mut *lock_tx)
            .await?;
    match batch_owner {
        Some(owner) if owner == req.account_id => {}
        _ => {
            return Err(Error::refused(
                "this idempotency key belongs to a different account's batch (TR-14)",
            ));
        }
    }
    lock_tx.commit().await?;
    payments::require_account_open(pool, req.account_id).await?;
    let rows = sqlx::query(
        "SELECT seq, beneficiary_id, amount, reference, outcome, rejection_reason, payment_id \
         FROM payment_batch_items WHERE batch_id = $1 ORDER BY seq",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Err(Error::NotFound(format!("batch {batch_id}")));
    }

    let mut outcomes = Vec::with_capacity(rows.len());
    let mut submitted_count = 0usize;
    let mut rejected_count = 0usize;
    let mut total_amount = Decimal::ZERO;
    let mut total_fees = Decimal::ZERO;

    for row in &rows {
        let seq: i32 = row.try_get("seq")?;
        let outcome: String = row.try_get("outcome")?;
        match outcome.as_str() {
            "pending" => {
                let amount: Decimal = row.try_get("amount")?;
                let beneficiary_id: Uuid = row.try_get("beneficiary_id")?;
                let reference: Option<String> = row.try_get("reference")?;
                let attempt = payments::submit_payment(
                    pool,
                    SubmitPaymentRequest {
                        account_id: req.account_id,
                        beneficiary_id,
                        currency: req.currency.clone(),
                        amount,
                        reference,
                        instant_requested: false,
                        accept_post_funding: false,
                        // TR-21: the same deterministic key the original
                        // run used — an item that already went out returns
                        // its stored payment, never a second one.
                        idempotency_key: format!("batch-item-{batch_id}-{seq}"),
                        actor: req.actor.clone(),
                    },
                )
                .await;
                match attempt {
                    Ok(sub) => {
                        sqlx::query(
                            "UPDATE payment_batch_items SET outcome = 'submitted', payment_id = $2 \
                             WHERE batch_id = $1 AND seq = $3",
                        )
                        .bind(batch_id)
                        .bind(sub.payment_id)
                        .bind(seq)
                        .execute(pool)
                        .await?;
                        submitted_count += 1;
                        total_amount += amount;
                        total_fees += fee;
                        outcomes.push(BatchItemOutcome {
                            seq: seq as usize,
                            submitted: true,
                            payment_id: Some(sub.payment_id),
                            reason: None,
                        });
                    }
                    Err(e) => {
                        // FR-806: the per-item reason is plain language.
                        let reason = e.to_string();
                        sqlx::query(
                            "UPDATE payment_batch_items SET outcome = 'rejected', rejection_reason = $2 \
                             WHERE batch_id = $1 AND seq = $3",
                        )
                        .bind(batch_id)
                        .bind(&reason)
                        .bind(seq)
                        .execute(pool)
                        .await?;
                        rejected_count += 1;
                        outcomes.push(BatchItemOutcome {
                            seq: seq as usize,
                            submitted: false,
                            payment_id: None,
                            reason: Some(reason),
                        });
                    }
                }
            }
            "submitted" => {
                submitted_count += 1;
                total_amount += row.try_get::<Decimal, _>("amount")?;
                total_fees += fee;
                outcomes.push(BatchItemOutcome {
                    seq: seq as usize,
                    submitted: true,
                    payment_id: row.try_get("payment_id")?,
                    reason: None,
                });
            }
            "rejected" => {
                rejected_count += 1;
                outcomes.push(BatchItemOutcome {
                    seq: seq as usize,
                    submitted: false,
                    payment_id: None,
                    reason: row.try_get("rejection_reason")?,
                });
            }
            other => {
                return Err(Error::validation(format!("a batch item cannot be {other}")));
            }
        }
    }

    finalize_batch(
        pool,
        tenant,
        batch_id,
        &req.actor,
        &req.currency,
        &req.idempotency_key,
        outcomes,
        submitted_count,
        rejected_count,
        total_amount,
        total_fees,
    )
    .await
}
