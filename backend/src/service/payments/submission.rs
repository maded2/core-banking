use chrono::{DateTime, Duration, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::{authority, deposits, fraud, limits, outbox, tenancy};

// ---------------------------------------------------------------------------

pub struct SubmitPaymentRequest {
    pub account_id: Uuid,
    pub beneficiary_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    pub reference: Option<String>,
    pub instant_requested: bool,
    /// FR-422: submit despite a confirmed funding shortfall — the explicit
    /// acceptance that turns refusal-before-submission into a
    /// post-funding payment that can still fail after submission.
    pub accept_post_funding: bool,
    /// FR-411 / TR-14: the command's idempotency key, scoped to the
    /// account's tenant — a replay returns the original submission.
    pub idempotency_key: String,
    pub actor: String,
}

/// What submission returns immediately: a status handle, never a
/// settlement claim (TR-19).
#[derive(Debug)]
pub struct PaymentSubmission {
    pub payment_id: Uuid,
    /// Always "pending" at submission — outcomes arrive as events
    /// (US-202 owns the state machine).
    pub status: String,
    pub fee_total: Decimal,
    pub effective_cut_off: DateTime<Utc>,
    pub expected_value_date: NaiveDate,
    /// The capacity reservation created at acceptance (TR-22).
    pub reservation_movement_id: Uuid,
    /// FR-805: fraud holds raised at submission — empty means the
    /// payment was not held. Each hold explains itself (FR-304).
    pub fraud_holds: Vec<Uuid>,
    /// True when this call was a resubmission returning the original
    /// submission (FR-411 / TR-14).
    pub duplicated: bool,
}

pub(crate) async fn require_account_open(pool: &PgPool, account_id: Uuid) -> Result<()> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
    match status {
        None => Err(Error::NotFound(format!("account {account_id}"))),
        Some(s) if s != "open" => Err(Error::refused(format!(
            "account is {s}; payments are only accepted from open accounts"
        ))),
        Some(_) => Ok(()),
    }
}

pub(crate) async fn require_beneficiary(
    pool: &PgPool,
    beneficiary_id: Uuid,
    account_id: Uuid,
    currency: &str,
) -> Result<()> {
    let row = sqlx::query("SELECT account_id, currency FROM beneficiaries WHERE id = $1")
        .bind(beneficiary_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("beneficiary {beneficiary_id}")))?;
    let owner: Uuid = row.try_get("account_id")?;
    let ccy: String = row.try_get("currency")?;
    if owner != account_id {
        return Err(Error::refused(
            "the beneficiary does not belong to this account",
        ));
    }
    if ccy != currency {
        return Err(Error::refused(format!(
            "the beneficiary is registered for {ccy}, not {currency}"
        )));
    }
    Ok(())
}

/// FR-418: screening is the institution's obligation with exactly one
/// decision-maker. The three refusal origins are distinguished by reason
/// code — and the funding partner's block is a hard stop that cannot be
/// overridden by anyone, including an allowance from another origin.
pub(crate) async fn check_screening(
    pool: &PgPool,
    account_id: Uuid,
    beneficiary_id: Option<Uuid>,
    currency: &str,
) -> Result<()> {
    // Scope semantics: a decision with a beneficiary_id is
    // beneficiary-scoped (account_id is optional context); a decision
    // with no beneficiary_id is account-scoped and blocks everything on
    // the account. A beneficiary-scoped decision never blocks its
    // neighbours.
    const SCOPE: &str = "(
            (beneficiary_id = $2 AND (account_id IS NULL OR account_id = $1))
         OR (beneficiary_id IS NULL AND account_id = $1)
        )";

    // Hard stop first: the funding partner's block wins over everything.
    let fp_block: Option<(String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT reason_code, reason FROM screening_decisions \
         WHERE decision = 'block' AND origin = 'funding_partner' AND {SCOPE} \
           AND (currency IS NULL OR currency = $3) \
           AND NOT EXISTS (SELECT 1 FROM screening_overrides o \
                           WHERE o.decision_id = screening_decisions.id) \
         ORDER BY created_at LIMIT 1",
    ))
    .bind(account_id)
    .bind(beneficiary_id)
    .bind(currency)
    .fetch_optional(pool)
    .await?;
    if let Some((code, reason)) = fp_block {
        return Err(Error::refused(format!(
            "funding partner block (hard stop, cannot be overridden) [{}]: {}",
            code,
            reason.unwrap_or_else(|| "no reason given".into())
        )));
    }

    // Then our own screening, then the scheme's — each attributable.
    for origin in ["ours", "scheme"] {
        let block: Option<(String, Option<String>)> = sqlx::query_as(&format!(
            "SELECT reason_code, reason FROM screening_decisions \
             WHERE decision = 'block' AND origin = $4 AND {SCOPE} \
               AND (currency IS NULL OR currency = $3) \
               AND NOT EXISTS (SELECT 1 FROM screening_overrides o \
                               WHERE o.decision_id = screening_decisions.id) \
             ORDER BY created_at LIMIT 1",
        ))
        .bind(account_id)
        .bind(beneficiary_id)
        .bind(currency)
        .bind(origin)
        .fetch_optional(pool)
        .await?;
        if let Some((code, reason)) = block {
            let label = if origin == "ours" {
                "blocked by our screening"
            } else {
                "blocked by the scheme"
            };
            return Err(Error::refused(format!(
                "{label} [{code}]: {}",
                reason.unwrap_or_else(|| "no reason given".into())
            )));
        }
    }

    Ok(())
}

/// FR-411 / TR-14: reconstruct the submission stored under an idempotency
/// key — the replay returns the original record, marked as such.
fn parse_submission(v: &serde_json::Value) -> Result<PaymentSubmission> {
    let malformed =
        |field: &str| Error::validation(format!("stored payment result is malformed: {field}"));
    let parse_uuid = |field: &str| {
        v[field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| malformed(field))
    };
    let fee_total: Decimal = v["fee_total"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| malformed("fee_total"))?;
    let effective_cut_off: DateTime<Utc> = v["effective_cut_off"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
        .ok_or_else(|| malformed("effective_cut_off"))?;
    let expected_value_date: NaiveDate = NaiveDate::parse_from_str(
        v["expected_value_date"]
            .as_str()
            .ok_or_else(|| malformed("expected_value_date"))?,
        "%Y-%m-%d",
    )
    .map_err(|_| malformed("expected_value_date"))?;
    let mut fraud_holds = Vec::new();
    if let Some(arr) = v["fraud_holds"].as_array() {
        for h in arr {
            fraud_holds.push(
                h.as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or_else(|| malformed("fraud_holds"))?,
            );
        }
    }
    Ok(PaymentSubmission {
        payment_id: parse_uuid("payment_id")?,
        status: v["status"].as_str().unwrap_or("pending").to_string(),
        fee_total,
        effective_cut_off,
        expected_value_date,
        reservation_movement_id: parse_uuid("reservation_movement_id")?,
        fraud_holds,
        duplicated: true,
    })
}

#[tracing::instrument(skip(pool, req), fields(account_id = %req.account_id, currency = %req.currency, idempotency_key = %req.idempotency_key))]
pub async fn submit_payment(pool: &PgPool, req: SubmitPaymentRequest) -> Result<PaymentSubmission> {
    // FR-411 / TR-14: a replayed submission returns the original outcome —
    // the reservation is made once, never twice, and the replay never
    // re-asks authority, limits or screening.
    // H-4: validate kind/account_id/request_hash on payment replay.
    let request_hash = format!(
        "payment|{}|{}|{}|{}|{}",
        req.account_id,
        req.beneficiary_id,
        req.currency,
        req.amount.normalize(),
        req.reference.as_deref().unwrap_or("")
    );
    let tenant = tenancy::require_active_account_tenant(pool, req.account_id).await?;
    if let Some(stored) = tenancy::operation_result(pool, &tenant, &req.idempotency_key).await? {
        if let Some(acct) = stored["account_id"].as_str()
            && acct != req.account_id.to_string()
        {
            return Err(Error::refused(
                "this idempotency key was used for a different account (TR-14)",
            ));
        }
        if let Some(h) = stored["request_hash"].as_str()
            && h != request_hash
        {
            return Err(Error::refused(
                "this idempotency key was used with a different payment payload (TR-14)",
            ));
        }
        return parse_submission(&stored);
    }
    require_account_open(pool, req.account_id).await?;
    // WS 2.4 / FR-106: joint-account operating instructions are enforced on
    // every outbound movement — under 'all', money out moves only through
    // the approval rail, which covers transfers; a payment refuses directly.
    let instructions: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(req.account_id)
            .fetch_optional(pool)
            .await?;
    if instructions.as_deref() == Some("all") {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a payment cannot move directly (FR-106)",
        ));
    }
    let pay_ccy = Currency::parse(&req.currency)?;
    // FR-206 / BR-01: the raw amount must fit the currency's minor unit.
    Money::new(req.amount.normalize(), pay_ccy)?;
    let now = Utc::now();
    let value_date = now.date_naive();
    // FR-104 / FR-105: authority at the moment of action.
    authority::require_initiate(
        pool,
        req.account_id,
        &req.actor,
        &req.currency,
        req.amount,
        value_date,
    )
    .await?;
    // FR-803 / FR-804: customer-level limits — across channels and
    // accounts. The instructed amount is checked; fees reserve on top.
    // FR-1008: limits resolve within the account's product tenant.
    // WS 2.3: this is the fast path — the authoritative re-check runs in
    // the transaction below, under the customer's owner lock.
    let owners = limits::legal_owners(pool, req.account_id).await?;
    for customer in owners.iter().copied() {
        limits::check_outflow(pool, customer, pay_ccy, req.amount, value_date, &tenant).await?;
    }
    require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency).await?;
    let cfg = super::quotes::load_config(pool, &tenant, &req.currency).await?;

    // FR-418: screening before release — the single decision-maker is the
    // institution; origins are distinguished in the refusal.
    check_screening(
        pool,
        req.account_id,
        Some(req.beneficiary_id),
        &req.currency,
    )
    .await?;

    if req.amount <= Decimal::ZERO {
        return Err(Error::validation("payment amount must be positive"));
    }

    let fees = super::quotes::fee_total(&cfg);
    let total_cost = req.amount + fees;

    // FR-422 / DR-18: the funding gate. A payment is not submitted when
    // funding cannot be confirmed, unless post-funding is explicitly
    // accepted. A currency with no funding record is ungated at runtime —
    // deliverability is Treasury's A-17 decision at tenant level, not a
    // silent platform default.
    let funding_row = sqlx::query(
        "SELECT route_confirmed, available FROM funding_positions \
         WHERE tenant_key = $1 AND currency = $2",
    )
    .bind(&tenant)
    .bind(&req.currency)
    .fetch_optional(pool)
    .await?;
    let funding: Option<(bool, Decimal)> = match funding_row {
        Some(row) => Some((row.try_get("route_confirmed")?, row.try_get("available")?)),
        None => None,
    };

    let mut post_funding_accepted = false;
    // WS 2.4 / DR-18 / DOM-01: confirmed funding is reserved at acceptance. The
    // gate SELECT above is only the fast refusal — the reservation is
    // claimed atomically inside the submit transaction, so concurrent
    // submissions cannot overcommit the position. When `tenants.require_funding_route`
    // is enabled, an absent `funding_positions` row fails closed (FR-422).
    let mut funding_reserved: Option<Decimal> = None;
    match funding {
        Some((route_confirmed, funded)) => {
            let shortfall = !route_confirmed || funded < total_cost;
            if shortfall && !req.accept_post_funding {
                let reason = if route_confirmed {
                    format!(
                        "funding for {} is short: confirmed position {}, required {} \
                         — the payment was not submitted; accept post-funding \
                         explicitly to submit anyway",
                        req.currency, funded, total_cost
                    )
                } else {
                    format!(
                        "funding for {} cannot be confirmed: no confirmed funding \
                         route — the payment was not submitted; accept post-funding \
                         explicitly to submit anyway",
                        req.currency
                    )
                };
                return Err(Error::refused(reason));
            }
            post_funding_accepted = shortfall && req.accept_post_funding;
            if !shortfall {
                funding_reserved = Some(total_cost);
            }
        }
        None => {
            if tenancy::require_funding_route(pool, &tenant).await? {
                if !req.accept_post_funding {
                    return Err(Error::refused(format!(
                        "funding for {} cannot be confirmed: no confirmed funding \
                         route is configured for tenant '{}' — the payment was not \
                         submitted; accept post-funding explicitly to submit anyway (FR-422, DR-18)",
                        req.currency, tenant
                    )));
                }
                post_funding_accepted = true;
            }
        }
    }

    // Refused before commitment when funds cannot cover amount + fee.
    let view = deposits::balance_view(pool, req.account_id, pay_ccy).await?;
    if total_cost > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, required {} (amount {} + fee {})",
            req.currency, view.available, total_cost, req.amount, fees
        )));
    }

    let (cut_off, cut_day) = super::quotes::effective_cut_off(&cfg, now);
    let expected_value_date = cut_day + Duration::days(cfg.value_date_lag_days as i64);
    let instant = req.instant_requested && cfg.instant_available;

    let payment_id = Uuid::now_v7();
    let reservation_id = Uuid::now_v7();
    let expiry_hours = fraud::hold_expiry_hours_in_tenant(pool, &tenant).await?;

    let mut tx = crate::db::begin_tenant_tx(pool, &tenant).await?;

    // WS / R1: serialize concurrent commands sharing one idempotency key
    // before any state is read or written. The loser re-checks the stored
    // outcome inside the transaction and replays it instead of racing to
    // a unique-key 23505 at commit.
    tenancy::lock_idempotency_key(&mut *tx, &tenant, &req.idempotency_key).await?;
    if let Some(stored) = tenancy::operation_result(&mut *tx, &tenant, &req.idempotency_key).await?
    {
        tx.rollback().await?;
        if let Some(acct) = stored["account_id"].as_str()
            && acct != req.account_id.to_string()
        {
            return Err(Error::refused(
                "this idempotency key was used for a different account (TR-14)",
            ));
        }
        if let Some(h) = stored["request_hash"].as_str()
            && h != request_hash
        {
            return Err(Error::refused(
                "this idempotency key was used with a different payment payload (TR-14)",
            ));
        }
        return parse_submission(&stored);
    }

    // Global lock order:
    // 1) accounts FOR SHARE (lifecycle + operating instructions re-check)
    let acct_row =
        sqlx::query("SELECT status, operating_instructions FROM accounts WHERE id = $1 FOR SHARE")
            .bind(req.account_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    let acct_status: String = acct_row.try_get("status")?;
    authority::check_lifecycle(&acct_status, authority::Operation::Outbound, "account")?;
    let acct_instr: String = acct_row.try_get("operating_instructions")?;
    if acct_instr == "all" {
        return Err(Error::refused(
            "joint-account operating instructions 'all' require a second holder's \
             approval — a payment cannot move directly (FR-106)",
        ));
    }

    // 2) balances FOR UPDATE + authoritative available-balance re-check
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(req.account_id)
    .bind(pay_ccy.code())
    .fetch_optional(&mut *tx)
    .await?;
    let figs =
        crate::service::balance::compute_balance_snapshot(&mut *tx, req.account_id, pay_ccy, None)
            .await?;
    if total_cost > figs.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, required {} (amount {} + fee {})",
            req.currency, figs.available, total_cost, req.amount, fees
        )));
    }

    // 3) owner-scoped serialisation + limit re-check
    for customer in owners.iter().copied() {
        limits::lock_owner_rows(&mut tx, customer).await?;
    }
    for customer in owners.iter().copied() {
        limits::recheck_outflow(&mut tx, customer, &tenant, pay_ccy, req.amount, value_date)
            .await?;
    }

    // 4) FR-805: fraud controls inside tx so concurrent bursts serialize on
    // velocity and first-time-beneficiary checks before the payment row inserts.
    let fired = fraud::run_fraud_checks_tx(
        &mut tx,
        req.account_id,
        req.beneficiary_id,
        &req.currency,
        req.amount,
    )
    .await?;

    // WS 2.4 / DR-18: the funding reservation is claimed atomically —
    // the conditional decrement takes the confirmed position; zero rows
    // means a concurrent submission consumed it, and this payment is
    // refused before commitment (the transaction rolls the claim
    // back). Lock order stays owner rows → funding row, as everywhere.
    if let Some(cost) = funding_reserved {
        let claimed = sqlx::query(
            "UPDATE funding_positions SET available = available - $1, updated_at = now() \
             WHERE tenant_key = $3 AND currency = $2 AND available >= $1",
        )
        .bind(cost)
        .bind(&req.currency)
        .bind(&tenant)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            let funded: Option<Decimal> = sqlx::query_scalar(
                "SELECT available FROM funding_positions \
                 WHERE tenant_key = $1 AND currency = $2",
            )
            .bind(&tenant)
            .bind(&req.currency)
            .fetch_optional(&mut *tx)
            .await?;
            return Err(Error::refused(format!(
                "funding for {} is short: confirmed position {}, required {} \
                 — the payment was not submitted; accept post-funding \
                 explicitly to submit anyway",
                req.currency,
                funded.unwrap_or_default(),
                cost
            )));
        }
    }

    // TR-22: capacity reserved at acceptance — a held debit for the full
    // cost (amount + fee), visible in the availability it reduces.
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        reservation_id,
        req.account_id,
        &req.currency,
        total_cost,
        "debit",
        now.date_naive(),
        now.date_naive(),
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'held', 'payment-reservation', $6, $7, $8, $9, $10)",
    )
    .bind(reservation_id)
    .bind(req.account_id)
    .bind(&req.currency)
    .bind(total_cost)
    .bind(now.date_naive())
    .bind(format!("capacity reservation for payment {payment_id}"))
    .bind(&req.reference)
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // TR-19: the row is created as pending — a handle, not a settlement.
    // FR-402b: Pending carries an expected-by (the effective cut-off).
    // FR-422: post_funding_accepted records the explicit acceptance.
    sqlx::query(
        "INSERT INTO payments (id, account_id, beneficiary_id, currency, amount, \
         fee_total, status, expected_by, expected_value_date, effective_cut_off, instant, \
         post_funding_accepted, reference, reservation_movement_id, funding_reserved) \
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $7, $9, $10, $11, $12, $13)",
    )
    .bind(payment_id)
    .bind(req.account_id)
    .bind(req.beneficiary_id)
    .bind(&req.currency)
    .bind(req.amount)
    .bind(fees)
    .bind(cut_off)
    .bind(expected_value_date)
    .bind(instant)
    .bind(post_funding_accepted)
    .bind(&req.reference)
    .bind(reservation_id)
    .bind(funding_reserved)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the reservation rides the submitting transaction —
    // linked to its payment.
    outbox::record(
        &mut *tx,
        reservation_id,
        "payment-reservation",
        serde_json::json!({
            "payment_id": payment_id,
            "fee_breakdown": {
                "vendor": cfg.fee_vendor.to_string(),
                "correspondent": cfg.fee_correspondent.to_string(),
                "scheme": cfg.fee_scheme.to_string(),
            },
        }),
    )
    .await?;

    // FR-901: who submitted, what, when — with the disclosed price.
    crate::service::audit::record(
        &mut *tx,
        &req.actor,
        "payment_submitted",
        "payment",
        &payment_id.to_string(),
        Some(req.account_id),
        Some(&tenant),
        serde_json::json!({
            "currency": req.currency,
            "amount": req.amount.to_string(),
            "fee_total": fees.to_string(),
            "beneficiary_id": req.beneficiary_id.to_string(),
            "effective_cut_off": cut_off.to_rfc3339(),
            "expected_value_date": expected_value_date.to_string(),
            "instant": instant,
        }),
        None,
    )
    .await?;

    // FR-805 / FR-304: each fired control records its own hold — reason,
    // amount, currency, expiry and authorising party — atomically with
    // the payment itself.
    let mut fraud_holds = Vec::new();
    for check in &fired {
        fraud_holds.push(
            fraud::insert_hold_tx(
                &mut tx,
                &fraud::NewHold {
                    payment_id: Some(payment_id),
                    movement_id: None,
                    account_id: req.account_id,
                    kind: check.kind,
                    reason: &check.reason,
                    amount: req.amount,
                    currency: &req.currency,
                    authorising_party: "fraud-engine",
                    expiry_hours,
                },
            )
            .await?,
        );
    }

    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key, in the same transaction as the payment and its
    // reservation — a committed submission can never be replayed.
    tenancy::record_operation(
        &mut *tx,
        &tenant,
        &req.idempotency_key,
        "payment",
        serde_json::json!({
            "payment_id": payment_id.to_string(),
            "account_id": req.account_id.to_string(),
            "request_hash": request_hash,
            "status": "pending",
            "fee_total": fees.to_string(),
            "effective_cut_off": cut_off.to_rfc3339(),
            "expected_value_date": expected_value_date.to_string(),
            "reservation_movement_id": reservation_id.to_string(),
            "fraud_holds": fraud_holds.iter().map(|h| h.to_string()).collect::<Vec<_>>(),
        }),
    )
    .await?;

    tx.commit().await?;

    Ok(PaymentSubmission {
        payment_id,
        status: "pending".into(),
        fee_total: fees,
        effective_cut_off: cut_off,
        expected_value_date,
        reservation_movement_id: reservation_id,
        fraud_holds,
        duplicated: false,
    })
}

// ---------------------------------------------------------------------------
// Three-state tracking (US-202, DR-19, FR-402/402b/416/417)
