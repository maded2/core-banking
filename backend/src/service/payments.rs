//! Payments out (US-201, Epic 2).
//!
//! Realises: FR-404 (beneficiaries, first-time vs previously used),
//! FR-419/DR-17 (three fee layers collapse into one customer-visible
//! price), FR-421/T-3 (the effective cut-off is the earliest binding
//! constraint across vendor, scheme and funding partner — not the
//! published scheme cut-off), FR-403 (expected value date told before
//! submission), FR-420 ("instant" promised only where the route exists,
//! stated plainly where it does not), FR-418 (screening refusals
//! distinguish their origins; the funding partner's block is a hard stop
//! that cannot be overridden), TR-22 (submission reserves capacity at
//! acceptance — a held debit — not only at processing), TR-19 (the API
//! acknowledges with a pending status handle; it never claims settlement),
//! FR-901 (submission audited).

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::authority;
use crate::service::deposits;
use crate::service::fraud;
use crate::service::limits;
use crate::service::outbox;
use crate::service::tenancy;
use crate::service::transfers;

// ---------------------------------------------------------------------------
// Beneficiaries (FR-404)
// ---------------------------------------------------------------------------

pub struct AddBeneficiaryRequest {
    pub account_id: Uuid,
    pub name: String,
    pub currency: String,
    pub scheme_details: serde_json::Value,
    pub actor: String,
}

#[derive(Debug)]
pub struct BeneficiaryView {
    pub id: Uuid,
    pub name: String,
    pub currency: String,
    /// True when this is the first time the beneficiary is used for the
    /// account (FR-404 — first-time payees carry extra fraud attention,
    /// Epic 5).
    pub first_time: bool,
}

pub async fn add_beneficiary(pool: &PgPool, req: AddBeneficiaryRequest) -> Result<BeneficiaryView> {
    let mut tx = pool.begin().await?;
    let out = add_beneficiary_as(&mut tx, req).await?;
    tx.commit().await?;
    Ok(out)
}

/// WS 2.5: the beneficiary write rides the caller's transaction — the
/// migration commit records beneficiaries and the references to them
/// atomically with the book.
pub(crate) async fn add_beneficiary_as(
    exec: &mut sqlx::postgres::PgConnection,
    req: AddBeneficiaryRequest,
) -> Result<BeneficiaryView> {
    // First-time vs previously used is decided by the database's own
    // uniqueness: (account, name, currency).
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM beneficiaries WHERE account_id = $1 AND name = $2 AND currency = $3",
    )
    .bind(req.account_id)
    .bind(&req.name)
    .bind(&req.currency)
    .fetch_optional(&mut *exec)
    .await?;

    if let Some(id) = existing {
        return Ok(BeneficiaryView {
            id,
            name: req.name,
            currency: req.currency,
            first_time: false,
        });
    }

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO beneficiaries (id, account_id, name, currency, scheme_details) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(&req.name)
    .bind(&req.currency)
    .bind(&req.scheme_details)
    .execute(&mut *exec)
    .await?;

    Ok(BeneficiaryView {
        id,
        name: req.name,
        currency: req.currency,
        first_time: true,
    })
}

pub async fn list_beneficiaries(pool: &PgPool, account_id: Uuid) -> Result<Vec<BeneficiaryView>> {
    let rows = sqlx::query(
        "SELECT id, name, currency FROM beneficiaries \
         WHERE account_id = $1 ORDER BY name, first_seen_at",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;

    rows.iter()
        .map(|row| {
            Ok(BeneficiaryView {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                currency: row.try_get("currency")?,
                first_time: false, // listing never re-announces first-time use
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Payment configuration and disclosure
// ---------------------------------------------------------------------------

pub(crate) struct PaymentConfig {
    vendor_cut_off: NaiveTime,
    scheme_cut_off: NaiveTime,
    funding_cut_off: NaiveTime,
    instant_available: bool,
    value_date_lag_days: i32,
    fee_vendor: Decimal,
    fee_correspondent: Decimal,
    fee_scheme: Decimal,
}

pub(crate) async fn load_config(pool: &PgPool, currency: &str) -> Result<PaymentConfig> {
    let row = sqlx::query(
        "SELECT vendor_cut_off, scheme_cut_off, funding_cut_off, instant_available, \
         value_date_lag_days, fee_vendor, fee_correspondent, fee_scheme \
         FROM payment_configs WHERE currency = $1",
    )
    .bind(currency)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        Error::refused(format!(
            "payments in {currency} are not offered: no payment configuration exists for this currency"
        ))
    })?;

    Ok(PaymentConfig {
        vendor_cut_off: row.try_get("vendor_cut_off")?,
        scheme_cut_off: row.try_get("scheme_cut_off")?,
        funding_cut_off: row.try_get("funding_cut_off")?,
        instant_available: row.try_get("instant_available")?,
        value_date_lag_days: row.try_get("value_date_lag_days")?,
        fee_vendor: row.try_get("fee_vendor")?,
        fee_correspondent: row.try_get("fee_correspondent")?,
        fee_scheme: row.try_get("fee_scheme")?,
    })
}

/// FR-419 / DR-17: the three layers collapse into one customer-visible
/// price. The breakdown is disclosed alongside it.
pub(crate) fn fee_total(cfg: &PaymentConfig) -> Decimal {
    cfg.fee_vendor + cfg.fee_correspondent + cfg.fee_scheme
}

/// FR-421 / T-3: the effective cut-off is the **earliest binding
/// constraint** across vendor, scheme and funding partner — and once the
/// current time has passed it, it rolls to the next day. Only operations
/// knows by how much earlier the funding partner is; the customer is told
/// the earlier one.
fn effective_cut_off(cfg: &PaymentConfig, now: DateTime<Utc>) -> (DateTime<Utc>, NaiveDate) {
    let earliest = cfg
        .vendor_cut_off
        .min(cfg.scheme_cut_off)
        .min(cfg.funding_cut_off);
    let today = now.date_naive();
    let today_cut = today
        .and_time(earliest)
        .and_utc();
    if now <= today_cut {
        (today_cut, today)
    } else {
        let tomorrow = today + Duration::days(1);
        (tomorrow.and_time(earliest).and_utc(), tomorrow)
    }
}

pub struct QuotePaymentRequest {
    pub account_id: Uuid,
    pub beneficiary_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    pub instant_requested: bool,
    pub actor: String,
}

/// The three fee layers that collapse into one customer-visible price
/// (FR-419, DR-17).
#[derive(Debug)]
pub struct FeeBreakdown {
    pub vendor: Decimal,
    pub correspondent: Decimal,
    pub scheme: Decimal,
}

#[derive(Debug)]
pub struct PaymentQuote {
    /// One customer-visible price (FR-419).
    pub fee_total: Decimal,
    pub fees: FeeBreakdown,
    /// The earliest binding constraint across vendor, scheme and funding
    /// partner — not the published scheme cut-off (FR-421, T-3).
    pub effective_cut_off: DateTime<Utc>,
    /// Told before submission (FR-403).
    pub expected_value_date: NaiveDate,
    /// "Instant" promised only where the route exists (FR-420).
    pub instant: bool,
    /// When instant is not available, the model says so without
    /// appearing broken (FR-420).
    pub instant_note: Option<String>,
}

pub async fn quote_payment(pool: &PgPool, req: QuotePaymentRequest) -> Result<PaymentQuote> {
    require_account_open(pool, req.account_id).await?;
    require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency).await?;
    let cfg = load_config(pool, &req.currency).await?;

    let (cut_off, cut_day) = effective_cut_off(&cfg, Utc::now());

    // FR-420: instant only where the route exists; where it does not, the
    // model states "no instant route" plainly — whether or not it was asked
    // for, so the absence never looks broken.
    let instant = req.instant_requested && cfg.instant_available;
    let instant_note = if cfg.instant_available {
        None
    } else {
        Some(format!(
            "no instant route is available for {}; the payment will use the standard route",
            req.currency
        ))
    };

    Ok(PaymentQuote {
        fee_total: fee_total(&cfg),
        fees: FeeBreakdown {
            vendor: cfg.fee_vendor,
            correspondent: cfg.fee_correspondent,
            scheme: cfg.fee_scheme,
        },
        effective_cut_off: cut_off,
        expected_value_date: cut_day + Duration::days(cfg.value_date_lag_days as i64),
        instant,
        instant_note,
    })
}

// ---------------------------------------------------------------------------
// Submission (TR-19, TR-22, FR-418)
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

async fn require_beneficiary(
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
        return Err(Error::refused("the beneficiary does not belong to this account"));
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
    let malformed = |field: &str| {
        Error::validation(format!("stored payment result is malformed: {field}"))
    };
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

pub async fn submit_payment(pool: &PgPool, req: SubmitPaymentRequest) -> Result<PaymentSubmission> {
    // FR-411 / TR-14: a replayed submission returns the original outcome —
    // the reservation is made once, never twice, and the replay never
    // re-asks authority, limits or screening.
    let tenant = tenancy::tenant_of_account(pool, req.account_id).await?;
    if let Some(stored) =
        tenancy::operation_result(pool, &tenant, &req.idempotency_key).await?
    {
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
    // FR-104 / FR-105: authority at the moment of action.
    authority::require_initiate(
        pool,
        req.account_id,
        &req.actor,
        &req.currency,
        req.amount,
        Utc::now().date_naive(),
    )
    .await?;
    // FR-803 / FR-804: customer-level limits — across channels and
    // accounts. The instructed amount is checked; fees reserve on top.
    // FR-1008: limits resolve within the account's product tenant.
    // WS 2.3: this is the fast path — the authoritative re-check runs in
    // the transaction below, under the customer's owner lock.
    let customer = limits::legal_owner(pool, req.account_id).await?;
    let limit_tenant: Option<String> = if customer.is_some() {
        Some(
            sqlx::query_scalar(
                "SELECT p.tenant_key FROM accounts a \
                 JOIN products p ON p.id = a.product_id WHERE a.id = $1",
            )
            .bind(req.account_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_else(|| "platform".to_string()),
        )
    } else {
        None
    };
    let value_date = Utc::now().date_naive();
    if let (Some(customer), Some(tenant)) = (customer, limit_tenant.as_deref()) {
        limits::check_outflow(
            pool,
            customer,
            req.currency.parse()?,
            req.amount,
            value_date,
            tenant,
        )
        .await?;
    }
    require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency).await?;
    let cfg = load_config(pool, &req.currency).await?;

    // FR-418: screening before release — the single decision-maker is the
    // institution; origins are distinguished in the refusal.
    check_screening(pool, req.account_id, Some(req.beneficiary_id), &req.currency).await?;

    if req.amount <= Decimal::ZERO {
        return Err(Error::validation("payment amount must be positive"));
    }

    let fees = fee_total(&cfg);
    let total_cost = req.amount + fees;

    // FR-422 / DR-18: the funding gate. A payment is not submitted when
    // funding cannot be confirmed, unless post-funding is explicitly
    // accepted. A currency with no funding record is ungated at runtime —
    // deliverability is Treasury's A-17 decision at tenant level, not a
    // silent platform default.
    let funding_row = sqlx::query(
        "SELECT route_confirmed, available FROM funding_positions WHERE currency = $1",
    )
    .bind(&req.currency)
    .fetch_optional(pool)
    .await?;
    let funding: Option<(bool, Decimal)> = match funding_row {
        Some(row) => Some((row.try_get("route_confirmed")?, row.try_get("available")?)),
        None => None,
    };

    let mut post_funding_accepted = false;
    // WS 2.4 / DR-18: confirmed funding is reserved at acceptance. The
    // gate SELECT above is only the fast refusal — the reservation is
    // claimed atomically inside the submit transaction, so concurrent
    // submissions cannot overcommit the position.
    let mut funding_reserved: Option<Decimal> = None;
    if let Some((route_confirmed, funded)) = funding {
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

    // Refused before commitment when funds cannot cover amount + fee.
    let view = deposits::balance_view(pool, req.account_id, Currency::parse(&req.currency)?).await?;
    if total_cost > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, required {} (amount {} + fee {})",
            req.currency, view.available, total_cost, req.amount, fees
        )));
    }

    let now = Utc::now();
    let (cut_off, cut_day) = effective_cut_off(&cfg, now);
    let expected_value_date = cut_day + Duration::days(cfg.value_date_lag_days as i64);
    let instant = req.instant_requested && cfg.instant_available;

    let payment_id = Uuid::now_v7();
    let reservation_id = Uuid::now_v7();

    // FR-805: fraud controls — first-time beneficiary, velocity, unusual
    // amount. Enabled by configuration; inert without settings rows (the
    // A-17 precedent). A hold defers release, not acceptance: the
    // payment is still submitted as pending. The checks run before the
    // payment exists, so neither count ever includes this submission.
    let fired = fraud::run_fraud_checks(
        pool,
        req.account_id,
        req.beneficiary_id,
        &req.currency,
        req.amount,
    )
    .await?;
    let expiry_hours = fraud::hold_expiry_hours(pool).await?;

    let mut tx = pool.begin().await?;

    // WS 2.3 / FR-803: owner-scoped serialisation — the daily_out
    // aggregate is only as fresh as the last commit, so the authoritative
    // check re-runs on this transaction's own connection while the
    // customer's ownership rows are locked: a concurrent outflow re-reads
    // committed usage instead of racing on it.
    if let (Some(customer), Some(tenant)) = (customer, limit_tenant.as_deref()) {
        limits::lock_owner_rows(&mut tx, customer).await?;
        limits::recheck_outflow(
            &mut tx,
            customer,
            tenant,
            req.currency.parse()?,
            req.amount,
            value_date,
        )
        .await?;
    }

    // WS 2.4 / DR-18: the funding reservation is claimed atomically —
    // the conditional decrement takes the confirmed position; zero rows
    // means a concurrent submission consumed it, and this payment is
    // refused before commitment (the transaction rolls the claim
    // back). Lock order stays owner rows → funding row, as everywhere.
    if let Some(cost) = funding_reserved {
        let claimed = sqlx::query(
            "UPDATE funding_positions SET available = available - $1, updated_at = now() \
             WHERE currency = $2 AND available >= $1",
        )
        .bind(cost)
        .bind(&req.currency)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            let funded: Option<Decimal> = sqlx::query_scalar(
                "SELECT available FROM funding_positions WHERE currency = $1",
            )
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

    // TR-22: capacity reserved at acceptance — a held debit for the full
    // cost (amount + fee), visible in the availability it reduces.
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         initiated_by) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'held', 'payment-reservation', $6, $7, $8)",
    )
    .bind(reservation_id)
    .bind(req.account_id)
    .bind(&req.currency)
    .bind(total_cost)
    .bind(now.date_naive())
    .bind(format!("capacity reservation for payment {payment_id}"))
    .bind(&req.reference)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the reservation rides the submitting transaction —
    // linked to its payment.
    outbox::record(
        &mut *tx,
        reservation_id,
        "payment-reservation",
        serde_json::json!({"payment_id": payment_id}),
    )
    .await?;

    // FR-901: who submitted, what, when — with the disclosed price.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'payment_submitted', 'payment', $2, $3)",
    )
    .bind(&req.actor)
    .bind(payment_id.to_string())
    .bind(serde_json::json!({
        "currency": req.currency,
        "amount": req.amount.to_string(),
        "fee_total": fees.to_string(),
        "beneficiary_id": req.beneficiary_id.to_string(),
        "effective_cut_off": cut_off.to_rfc3339(),
        "expected_value_date": expected_value_date.to_string(),
        "instant": instant,
    }))
    .execute(&mut *tx)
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
    let row = sqlx::query(
        "SELECT status, reservation_movement_id, funding_reserved, currency \
         FROM payments WHERE id = $1",
    )
    .bind(req.payment_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;
    let current: String = row.try_get("status")?;
    let reservation_id: Option<Uuid> = row.try_get("reservation_movement_id")?;
    let funding_reserved: Option<Decimal> = row.try_get("funding_reserved")?;
    let currency: String = row.try_get("currency")?;

    // FR-416: every customer state is traceable to a scheme status through
    // a declared mapping. An unmapped code raises an alarm and never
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
        return Err(Error::refused(format!(
            "unmapped scheme code '{}' for scheme '{}': the declared mapping has no \
             customer state for it, and an unmapped code never defaults to Pending",
            req.scheme_code, req.scheme
        )));
    };

    // FR-402b: finality is the scheme's, not the status's — a completed
    // (or failed) payment is final. A return would be an event attached to
    // the payment (US-203), never a status change.
    if current != "pending" {
        return Err(Error::refused(format!(
            "payment is {current} and final; returns, recalls and rejections are \
             events attached to the payment, not status changes"
        )));
    }

    let mut tx = pool.begin().await?;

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
                sqlx::query(
                    "UPDATE payments SET status = 'completed', completed_at = $2 WHERE id = $1",
                )
                .bind(req.payment_id)
                .bind(req.occurred_at)
                .execute(&mut *tx)
                .await?;
                // TR-22 → capture: the reservation taken at acceptance becomes
                // the real debit. The money has genuinely left.
                if let Some(reservation_id) = reservation_id {
                    sqlx::query(
                        "UPDATE movements SET status = 'cleared', \
                         reason = 'payment completed; capacity reservation captured' \
                         WHERE id = $1 AND status = 'held'",
                    )
                    .bind(reservation_id)
                    .execute(&mut *tx)
                    .await?;
                    // WS 2.6 (TR-08): the capture flip rides the stream.
                    outbox::record(
                        &mut *tx,
                        reservation_id,
                        "movement",
                        serde_json::json!({}),
                    )
                    .await?;
                }
            }
        }
        "failed" => {
            // FR-402: Failed carries a mandatory readable reason — even
            // when the scheme gives none. Plain language, never the
            // scheme-native code (FR-417).
            let reason = req.reason.clone().unwrap_or_else(|| {
                "the payment was rejected by the receiving bank; \
                 contact us and we will explain what happened".to_string()
            });
            sqlx::query(
                "UPDATE payments SET status = 'failed', failed_at = $2, failure_reason = $3 \
                 WHERE id = $1",
            )
            .bind(req.payment_id)
            .bind(req.occurred_at)
            .bind(&reason)
            .execute(&mut *tx)
            .await?;
            // TR-22 → release: the payment never went out, so the capacity
            // reservation is cancelled and availability is restored.
            if let Some(reservation_id) = reservation_id {
                sqlx::query(
                    "UPDATE movements SET status = 'cancelled', \
                     reason = 'payment failed; capacity reservation released' \
                     WHERE id = $1 AND status = 'held'",
                )
                .bind(reservation_id)
                .execute(&mut *tx)
                .await?;
                // WS 2.6 (TR-08): the release flip rides the stream.
                outbox::record(
                    &mut *tx,
                    reservation_id,
                    "movement",
                    serde_json::json!({}),
                )
                .await?;
            }
            // WS 2.4 / DR-18: scheme failure before settlement restores
            // the confirmed-funding reservation (TR-22 release, funding
            // side). Settlement consumes it; nothing here touches that.
            if let Some(reserved) = funding_reserved {
                sqlx::query(
                    "UPDATE funding_positions SET available = available + $1, updated_at = now() \
                     WHERE currency = $2",
                )
                .bind(reserved)
                .bind(&currency)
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
        "completion_deferred_by_hold": deferred
            .as_ref()
            .map(|(id, kind)| {
                serde_json::json!({"hold_id": id.to_string(), "kind": kind})
            }),
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    if let Some((hold_id, kind)) = deferred {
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
        .execute(pool)
        .await?;
    }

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

    let row = sqlx::query(
        "SELECT status, currency, amount, fee_total, reference, account_id \
         FROM payments WHERE id = $1",
    )
    .bind(req.payment_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("payment {}", req.payment_id)))?;

    let status: String = row.try_get("status")?;
    if status != "completed" {
        // FR-402a: a return applies to a Completed payment — the money
        // landed somewhere and is coming back. A pending payment has not
        // landed; a failed one never went out.
        return Err(Error::refused(format!(
            "the payment is {status}, not completed — only a completed payment \
             that has landed can be returned"
        )));
    }

    // A payment is returned once; a second return is a different problem.
    let already: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM payment_events \
         WHERE payment_id = $1 AND event_type = 'return'",
    )
    .bind(req.payment_id)
    .fetch_one(pool)
    .await?;
    if already > 0 {
        return Err(Error::refused(
            "this payment has already been returned; a second return must be \
             raised as a new investigation, not a duplicate credit",
        ));
    }

    let currency: String = row.try_get("currency")?;
    let amount: Decimal = row.try_get("amount")?;
    let fee_total: Decimal = row.try_get("fee_total")?;
    let reference: Option<String> = row.try_get("reference")?;
    let account_id: Uuid = row.try_get("account_id")?;

    // Q-14/Q-11 negotiable: the customer bears no cost for a payment that
    // never landed — amount + fee come back.
    let amount_returned = amount + fee_total;
    let credit_id = Uuid::now_v7();
    let event_id = Uuid::now_v7();

    let mut tx = pool.begin().await?;

    // FR-402a: a NEW credit movement linked to the payment — the payment's
    // own status is never silently reversed.
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         initiated_by) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'payment-return', $6, $7, $8)",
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

    let row = sqlx::query(
        "SELECT status, reservation_movement_id, funding_reserved, currency \
         FROM payments WHERE id = $1",
    )
    .bind(payment_id)
        .fetch_optional(pool)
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

    let mut tx = pool.begin().await?;

    sqlx::query(
        "UPDATE payments SET status = 'failed', failed_at = now(), failure_reason = $2 \
         WHERE id = $1",
    )
    .bind(payment_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;

    // The reservation is released — the money is back.
    if let Some(reservation_id) = reservation_id {
        sqlx::query(
            "UPDATE movements \
             SET status = 'cancelled', \
                 reason = 'payment failed on funding; capacity reservation released' \
             WHERE id = $1 AND status = 'held'",
        )
        .bind(reservation_id)
        .execute(&mut *tx)
        .await?;
        // WS 2.6 (TR-08): the release flip rides the stream.
        outbox::record(
            &mut *tx,
            reservation_id,
            "movement",
            serde_json::json!({}),
        )
        .await?;
    }

    // WS 2.4 / DR-18: the confirmed-funding reservation is restored —
    // the position never left, so it comes back. Post-funding
    // acceptance reserved nothing (funding_reserved is NULL), so
    // nothing returns.
    if let Some(reserved) = funding_reserved {
        sqlx::query(
            "UPDATE funding_positions SET available = available + $1, updated_at = now() \
             WHERE currency = $2",
        )
        .bind(reserved)
        .bind(&currency)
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
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM payments WHERE id = $1")
        .bind(req.payment_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Err(Error::NotFound(format!("payment {}", req.payment_id)));
    }

    let event_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO payment_events (id, payment_id, event_type, occurred_at, detail) \
         VALUES ($1, $2, 'recall_request', $3, $4)",
    )
    .bind(event_id)
    .bind(req.payment_id)
    .bind(req.occurred_at)
    .bind(serde_json::json!({ "actor": req.actor }))
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'recall_requested', 'payment', $2, $3)",
    )
    .bind(&req.actor)
    .bind(req.payment_id.to_string())
    .bind(serde_json::json!({ "event_id": event_id.to_string() }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(event_id)
}

// ---------------------------------------------------------------------------
// Scheduled and recurring payments (US-204, FR-408/410/411, TR-24)
// ---------------------------------------------------------------------------

pub struct CreateScheduleRequest {
    pub account_id: Uuid,
    pub beneficiary_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    /// 'daily' | 'weekly' | 'monthly'
    pub frequency: String,
    pub next_run_date: NaiveDate,
    pub reference: Option<String>,
    pub actor: String,
}

#[derive(Debug)]
pub struct ScheduleView {
    pub id: Uuid,
    pub account_id: Uuid,
    /// FR-508: 'payment' (beneficiary-targeted) or 'transfer'
    /// (own-account, to_account-targeted).
    pub kind: String,
    pub beneficiary_id: Option<Uuid>,
    pub to_account: Option<Uuid>,
    pub currency: String,
    pub amount: Decimal,
    pub frequency: String,
    pub reference: Option<String>,
    pub next_run_date: NaiveDate,
    pub status: String,
    /// Insufficient-funds behaviour, defined and disclosed before the
    /// customer creates the schedule (FR-408).
    pub insufficient_funds_behaviour: String,
    /// The disclosed cut-off for skip/amend/cancel (FR-410).
    pub amend_cancel_deadline: String,
}

#[derive(Debug, Default)]
pub struct ScheduleRunReport {
    pub schedules_due: usize,
    pub payments_submitted: usize,
    pub runs_skipped_insufficient_funds: usize,
}

// ---------------------------------------------------------------------------
// Scheduled and recurring payments (US-204, FR-408/410/411, TR-24)
// ---------------------------------------------------------------------------

/// The behaviour disclosed at creation (FR-408) — before commitment.
const INSUFFICIENT_FUNDS_BEHAVIOUR: &str =
    "If funds are insufficient on the run day, the occurrence is skipped — no payment \
     and no partial payment — the skip is recorded, the schedule advances to the next \
     occurrence, and you are notified.";

/// The window disclosed at creation (FR-410).
const AMEND_CANCEL_DEADLINE: &str =
    "Amend or cancel up to the day before the run day; once the run day arrives the \
     cut-off has passed and that occurrence can no longer be changed.";

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Advance a run date by the schedule's frequency; monthly clamps to the
/// end of the next month (31 Jan → 28 Feb in a common year).
fn advance_run_date(from: NaiveDate, frequency: &str) -> NaiveDate {
    match frequency {
        "daily" => from + Duration::days(1),
        "weekly" => from + Duration::days(7),
        "monthly" => {
            let (y, m, d) = (from.year(), from.month(), from.day());
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            NaiveDate::from_ymd_opt(ny, nm, d.min(days_in_month(ny, nm)))
                .unwrap_or(from)
        }
        _ => from + Duration::days(1),
    }
}

async fn schedule_view(pool: &PgPool, schedule_id: Uuid) -> Result<ScheduleView> {
    let row = sqlx::query(
        "SELECT account_id, kind, beneficiary_id, to_account, currency, amount, frequency, \
         reference, next_run_date, status FROM payment_schedules WHERE id = $1",
    )
    .bind(schedule_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("schedule {schedule_id}")))?;

    Ok(ScheduleView {
        id: schedule_id,
        account_id: row.try_get("account_id")?,
        kind: row.try_get("kind")?,
        beneficiary_id: row.try_get("beneficiary_id")?,
        to_account: row.try_get("to_account")?,
        currency: row.try_get("currency")?,
        amount: row.try_get("amount")?,
        frequency: row.try_get("frequency")?,
        reference: row.try_get("reference")?,
        next_run_date: row.try_get("next_run_date")?,
        status: row.try_get("status")?,
        insufficient_funds_behaviour: INSUFFICIENT_FUNDS_BEHAVIOUR.into(),
        amend_cancel_deadline: AMEND_CANCEL_DEADLINE.into(),
    })
}

pub async fn create_schedule(pool: &PgPool, req: CreateScheduleRequest) -> Result<ScheduleView> {
    require_account_open(pool, req.account_id).await?;
    require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency).await?;
    // WS 2.4 / FR-104: the creator's authority is validated at creation —
    // the schedule runs under the principal stored in created_by, and that
    // principal must hold the power to initiate (caps included) at the
    // moment the schedule is made.
    authority::require_initiate(
        pool,
        req.account_id,
        &req.actor,
        &req.currency,
        req.amount,
        Utc::now().date_naive(),
    )
    .await?;

    if req.amount <= Decimal::ZERO {
        return Err(Error::validation("schedule amount must be positive"));
    }
    if !matches!(req.frequency.as_str(), "daily" | "weekly" | "monthly") {
        return Err(Error::validation(format!(
            "frequency must be daily, weekly or monthly, got '{}'",
            req.frequency
        )));
    }

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_schedules (id, account_id, beneficiary_id, currency, amount, \
         frequency, reference, next_run_date, status, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', $9)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.beneficiary_id)
    .bind(&req.currency)
    .bind(req.amount)
    .bind(&req.frequency)
    .bind(&req.reference)
    .bind(req.next_run_date)
    .bind(&req.actor)
    .execute(pool)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'schedule_created', 'schedule', $2, $3)",
    )
    .bind(&req.actor)
    .bind(id.to_string())
    .bind(serde_json::json!({
        "currency": req.currency,
        "amount": req.amount.to_string(),
        "frequency": req.frequency,
        "next_run_date": req.next_run_date.to_string(),
    }))
    .execute(pool)
    .await?;

    schedule_view(pool, id).await
}

pub async fn run_due_schedules(pool: &PgPool, as_of: NaiveDate) -> Result<ScheduleRunReport> {
    let rows = sqlx::query(
        "SELECT id, account_id, kind, beneficiary_id, to_account, currency, amount, \
         frequency, reference, next_run_date, created_by FROM payment_schedules \
         WHERE status = 'active' AND next_run_date <= $1 \
         ORDER BY next_run_date, id",
    )
    .bind(as_of)
    .fetch_all(pool)
    .await?;

    let mut report = ScheduleRunReport::default();
    for row in &rows {
        report.schedules_due += 1;
        let schedule_id: Uuid = row.try_get("id")?;
        let run_date: NaiveDate = row.try_get("next_run_date")?;
        let frequency: String = row.try_get("frequency")?;
        // WS 2.4: the schedule runs under its stored authorising principal —
        // the mandate holder validated at creation, not an anonymous engine.
        let actor: String = row.try_get("created_by")?;

        // FR-411 rail: has this occurrence already run? The run log's
        // primary key is the idempotency guarantee — a retry or a second
        // pass on the same day can never duplicate a payment.
        let already: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM schedule_runs \
             WHERE schedule_id = $1 AND run_date = $2",
        )
        .bind(schedule_id)
        .bind(run_date)
        .fetch_one(pool)
        .await?;
        if already > 0 {
            continue;
        }

        // FR-508: transfer schedules run through the transfer path — the
        // same engine, the same rails, the same disclosed behaviour.
        let kind: String = row.try_get("kind")?;
        let attempt: Result<Option<Uuid>> = if kind == "transfer" {
            let to_account: Uuid = row
                .try_get::<Option<Uuid>, _>("to_account")?
                .ok_or_else(|| Error::validation("transfer schedule has no destination"))?;
            let currency = Currency::parse(&row.try_get::<String, _>("currency")?)?;
            // NUMERIC(20,6) reads back at scale 6; normalise to the value's
            // natural scale so Money's minor-unit check sees the real figure.
            let money = Money::new(row.try_get::<Decimal, _>("amount")?.normalize(), currency)?;
            transfers::transfer(
                pool,
                transfers::TransferRequest {
                    from_account: row.try_get("account_id")?,
                    to_account,
                    money,
                    reference: row.try_get("reference")?,
                    idempotency_key: format!("schedule-transfer-{schedule_id}-{run_date}"),
                    value_date: run_date,
                    actor: actor.clone(),
                },
            )
            .await
            .map(|_| None)
        } else {
            submit_payment(
                pool,
                SubmitPaymentRequest {
                    account_id: row.try_get("account_id")?,
                    beneficiary_id: row.try_get("beneficiary_id")?,
                    currency: row.try_get("currency")?,
                    amount: row.try_get("amount")?,
                    reference: row.try_get("reference")?,
                    instant_requested: false,
                    accept_post_funding: false,
                    // TR-14: the run date makes the key deterministic — a
                    // schedule re-run for the same date never pays twice.
                    idempotency_key: format!("schedule-payment-{schedule_id}-{run_date}"),
                    actor: actor.clone(),
                },
            )
            .await
            .map(|sub| Some(sub.payment_id))
        };

        match attempt {
            Ok(payment_id) => {
                sqlx::query(
                    "INSERT INTO schedule_runs (schedule_id, run_date, outcome, payment_id) \
                     VALUES ($1, $2, 'submitted', $3)",
                )
                .bind(schedule_id)
                .bind(run_date)
                .bind(payment_id)
                .execute(pool)
                .await?;
                report.payments_submitted += 1;
            }
            Err(e) => {
                // The disclosed insufficient-funds behaviour: a recorded
                // skip, never a partial payment, never a silent drop.
                if e.to_string().to_lowercase().contains("insufficient") {
                    sqlx::query(
                        "INSERT INTO schedule_runs (schedule_id, run_date, outcome) \
                         VALUES ($1, $2, 'skipped_insufficient_funds')",
                    )
                    .bind(schedule_id)
                    .bind(run_date)
                    .execute(pool)
                    .await?;
                    report.runs_skipped_insufficient_funds += 1;
                } else {
                    return Err(Error::refused(format!(
                        "schedule {schedule_id} could not run on {run_date}: {e}"
                    )));
                }
            }
        }

        let next = advance_run_date(run_date, &frequency);
        sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
            .bind(next)
            .bind(schedule_id)
            .execute(pool)
            .await?;
    }

    Ok(report)
}

pub async fn skip_next_occurrence(
    pool: &PgPool,
    schedule_id: Uuid,
    actor: &str,
) -> Result<ScheduleView> {
    let view = schedule_view(pool, schedule_id).await?;
    if view.status != "active" {
        return Err(Error::refused(format!(
            "schedule is {}; only active schedules can be skipped",
            view.status
        )));
    }

    sqlx::query(
        "INSERT INTO schedule_runs (schedule_id, run_date, outcome) \
         VALUES ($1, $2, 'skipped_by_customer')",
    )
    .bind(schedule_id)
    .bind(view.next_run_date)
    .execute(pool)
    .await?;

    let next = advance_run_date(view.next_run_date, &view.frequency);
    sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
        .bind(next)
        .bind(schedule_id)
        .execute(pool)
        .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'schedule_occurrence_skipped', 'schedule', $2, $3)",
    )
    .bind(actor)
    .bind(schedule_id.to_string())
    .bind(serde_json::json!({ "skipped_run_date": view.next_run_date.to_string() }))
    .execute(pool)
    .await?;

    schedule_view(pool, schedule_id).await
}

/// FR-410: amend/cancel are allowed only while the run day has not yet
/// arrived — the day-before cut-off.
fn require_window_open(view: &ScheduleView) -> Result<()> {
    let today = Utc::now().date_naive();
    if today >= view.next_run_date {
        return Err(Error::refused(format!(
            "the amend/cancel cut-off has passed: the run day ({}) has arrived, \
             so that occurrence can no longer be changed",
            view.next_run_date
        )));
    }
    Ok(())
}

pub struct AmendScheduleRequest {
    pub schedule_id: Uuid,
    pub amount: Option<Decimal>,
    pub reference: Option<String>,
    pub next_run_date: Option<NaiveDate>,
    pub actor: String,
}

pub async fn amend_schedule(pool: &PgPool, req: AmendScheduleRequest) -> Result<ScheduleView> {
    let view = schedule_view(pool, req.schedule_id).await?;
    if view.status != "active" {
        return Err(Error::refused(format!(
            "schedule is {}; only active schedules can be amended",
            view.status
        )));
    }
    require_window_open(&view)?;

    if let Some(amount) = req.amount {
        if amount <= Decimal::ZERO {
            return Err(Error::validation("schedule amount must be positive"));
        }
        sqlx::query("UPDATE payment_schedules SET amount = $1 WHERE id = $2")
            .bind(amount)
            .bind(req.schedule_id)
            .execute(pool)
            .await?;
    }
    if let Some(reference) = &req.reference {
        sqlx::query("UPDATE payment_schedules SET reference = $1 WHERE id = $2")
            .bind(reference)
            .bind(req.schedule_id)
            .execute(pool)
            .await?;
    }
    if let Some(next_run_date) = req.next_run_date {
        sqlx::query("UPDATE payment_schedules SET next_run_date = $1 WHERE id = $2")
            .bind(next_run_date)
            .bind(req.schedule_id)
            .execute(pool)
            .await?;
    }

    let amount_str: Option<String> = req.amount.map(|a| a.to_string());
    let next_str: Option<String> = req.next_run_date.map(|d| d.to_string());

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'schedule_amended', 'schedule', $2, $3)",
    )
    .bind(&req.actor)
    .bind(req.schedule_id.to_string())
    .bind(serde_json::json!({
        "amount": amount_str,
        "reference": req.reference,
        "next_run_date": next_str,
    }))
    .execute(pool)
    .await?;

    schedule_view(pool, req.schedule_id).await
}

pub async fn cancel_schedule(pool: &PgPool, schedule_id: Uuid, actor: &str) -> Result<ScheduleView> {
    let view = schedule_view(pool, schedule_id).await?;
    if view.status == "cancelled" {
        return Err(Error::refused("schedule is already cancelled"));
    }
    require_window_open(&view)?;

    sqlx::query("UPDATE payment_schedules SET status = 'cancelled' WHERE id = $1")
        .bind(schedule_id)
        .execute(pool)
        .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'schedule_cancelled', 'schedule', $2, $3)",
    )
    .bind(actor)
    .bind(schedule_id.to_string())
    .bind(serde_json::json!({ "next_run_date_was": view.next_run_date.to_string() }))
    .execute(pool)
    .await?;

    schedule_view(pool, schedule_id).await
}

/// TR-24 in user terms: support can always tell what happened to a payment
/// that is late — pending payments past their expected-by are visible,
/// aged, and owned; never dropped.
#[derive(Debug)]
pub struct AgedPayment {
    pub payment_id: Uuid,
    pub account_id: Uuid,
    pub currency: String,
    pub amount: Decimal,
    pub expected_by: DateTime<Utc>,
    pub age: Duration,
}

pub async fn aged_pending_payments(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Vec<AgedPayment>> {
    let rows = sqlx::query(
        "SELECT id, account_id, currency, amount, expected_by FROM payments \
         WHERE status = 'pending' AND expected_by < $1 \
         ORDER BY expected_by",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;

    rows.iter()
        .map(|row| {
            let expected_by: DateTime<Utc> = row.try_get("expected_by")?;
            Ok(AgedPayment {
                payment_id: row.try_get("id")?,
                account_id: row.try_get("account_id")?,
                currency: row.try_get("currency")?,
                amount: row.try_get("amount")?,
                expected_by,
                age: now - expected_by,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Scheduled own-account transfers (US-302, FR-508/509)
// ---------------------------------------------------------------------------

pub struct CreateTransferScheduleRequest {
    pub account_id: Uuid,
    pub to_account: Uuid,
    pub currency: String,
    pub amount: Decimal,
    /// 'daily' | 'weekly' | 'monthly'
    pub frequency: String,
    pub next_run_date: NaiveDate,
    pub reference: Option<String>,
    pub actor: String,
}

pub async fn create_transfer_schedule(
    pool: &PgPool,
    req: CreateTransferScheduleRequest,
) -> Result<ScheduleView> {
    require_account_open(pool, req.account_id).await?;
    require_account_open(pool, req.to_account).await?;
    if req.account_id == req.to_account {
        return Err(Error::validation(
            "the source and destination accounts must differ",
        ));
    }
    if req.amount <= Decimal::ZERO {
        return Err(Error::validation("schedule amount must be positive"));
    }
    if !matches!(req.frequency.as_str(), "daily" | "weekly" | "monthly") {
        return Err(Error::validation(format!(
            "frequency must be daily, weekly or monthly, got '{}'",
            req.frequency
        )));
    }

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_schedules (id, account_id, kind, to_account, currency, amount, \
         frequency, reference, next_run_date, status, created_by) \
         VALUES ($1, $2, 'transfer', $3, $4, $5, $6, $7, $8, 'active', $9)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(req.to_account)
    .bind(&req.currency)
    .bind(req.amount)
    .bind(&req.frequency)
    .bind(&req.reference)
    .bind(req.next_run_date)
    .bind(&req.actor)
    .execute(pool)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'schedule_created', 'schedule', $2, $3)",
    )
    .bind(&req.actor)
    .bind(id.to_string())
    .bind(serde_json::json!({
        "kind": "transfer",
        "account_id": req.account_id.to_string(),
        "to_account": req.to_account.to_string(),
        "currency": req.currency,
        "amount": req.amount.to_string(),
        "frequency": req.frequency,
        "next_run_date": req.next_run_date.to_string(),
    }))
    .execute(pool)
    .await?;

    schedule_view(pool, id).await
}
