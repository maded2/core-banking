use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::{authority, tenancy, transfers};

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
    pub runs_failed: usize,
}

// ---------------------------------------------------------------------------
// Scheduled and recurring payments (US-204, FR-408/410/411, TR-24)
// ---------------------------------------------------------------------------

/// The behaviour disclosed at creation (FR-408) — before commitment.
const INSUFFICIENT_FUNDS_BEHAVIOUR: &str = "If funds are insufficient on the run day, the occurrence is skipped — no payment \
     and no partial payment — the skip is recorded, the schedule advances to the next \
     occurrence, and you are notified.";

/// The window disclosed at creation (FR-410).
const AMEND_CANCEL_DEADLINE: &str = "Amend or cancel up to the day before the run day; once the run day arrives the \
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
            NaiveDate::from_ymd_opt(ny, nm, d.min(days_in_month(ny, nm))).unwrap_or(from)
        }
        _ => from + Duration::days(1),
    }
}

pub async fn schedule_view(pool: &PgPool, schedule_id: Uuid) -> Result<ScheduleView> {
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
    super::submission::require_account_open(pool, req.account_id).await?;
    super::submission::require_beneficiary(pool, req.beneficiary_id, req.account_id, &req.currency)
        .await?;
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
            super::submission::submit_payment(
                pool,
                super::submission::SubmitPaymentRequest {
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
                    // One failing schedule must not block the rest of the
                    // run: it stays due and is retried on the next pass.
                    report.runs_failed += 1;
                    continue;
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

    // H-3: verify authority and account lifecycle before skipping.
    super::submission::require_account_open(pool, view.account_id).await?;
    authority::require_initiate(
        pool,
        view.account_id,
        actor,
        &view.currency,
        view.amount,
        Utc::now().date_naive(),
    )
    .await?;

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
/// arrived — the day-before cut-off, read from the supplied domain clock.
fn require_window_open(view: &ScheduleView, clock: &dyn crate::clock::Clock) -> Result<()> {
    let today = clock.today();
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
    amend_schedule_at(pool, req, &crate::clock::SystemClock).await
}

/// R8: `amend_schedule` with an explicit domain clock — the R8 seam the
/// acceptance tests drive with a `FixedClock`.
pub async fn amend_schedule_at(
    pool: &PgPool,
    req: AmendScheduleRequest,
    clock: &dyn crate::clock::Clock,
) -> Result<ScheduleView> {
    let view = schedule_view(pool, req.schedule_id).await?;
    if view.status != "active" {
        return Err(Error::refused(format!(
            "schedule is {}; only active schedules can be amended",
            view.status
        )));
    }
    require_window_open(&view, clock)?;

    let effective_amount = req.amount.unwrap_or(view.amount);
    // H-3: validate amount precision and enforce the amender's own mandate
    // authority and account lifecycle; update `created_by` so `run_due_schedules`
    // never executes the amended schedule under a prior creator's authority.
    super::submission::require_account_open(pool, view.account_id).await?;
    let ccy = Currency::parse(&view.currency)?;
    Money::new(effective_amount.normalize(), ccy)?;
    authority::require_initiate(
        pool,
        view.account_id,
        &req.actor,
        &view.currency,
        effective_amount,
        clock.today(),
    )
    .await?;

    if let Some(amount) = req.amount {
        if amount <= Decimal::ZERO {
            return Err(Error::validation("schedule amount must be positive"));
        }
        sqlx::query("UPDATE payment_schedules SET amount = $1, created_by = $3 WHERE id = $2")
            .bind(amount)
            .bind(req.schedule_id)
            .bind(&req.actor)
            .execute(pool)
            .await?;
    }
    if let Some(reference) = &req.reference {
        sqlx::query("UPDATE payment_schedules SET reference = $1, created_by = $3 WHERE id = $2")
            .bind(reference)
            .bind(req.schedule_id)
            .bind(&req.actor)
            .execute(pool)
            .await?;
    }
    if let Some(next_run_date) = req.next_run_date {
        sqlx::query(
            "UPDATE payment_schedules SET next_run_date = $1, created_by = $3 WHERE id = $2",
        )
        .bind(next_run_date)
        .bind(req.schedule_id)
        .bind(&req.actor)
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

pub async fn cancel_schedule(
    pool: &PgPool,
    schedule_id: Uuid,
    actor: &str,
) -> Result<ScheduleView> {
    let view = schedule_view(pool, schedule_id).await?;
    if view.status == "cancelled" {
        return Err(Error::refused("schedule is already cancelled"));
    }
    require_window_open(&view, &crate::clock::SystemClock)?;

    super::submission::require_account_open(pool, view.account_id).await?;
    authority::require_initiate(
        pool,
        view.account_id,
        actor,
        &view.currency,
        view.amount,
        Utc::now().date_naive(),
    )
    .await?;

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

pub async fn aged_pending_payments(pool: &PgPool, now: DateTime<Utc>) -> Result<Vec<AgedPayment>> {
    let rows = sqlx::query(
        "SELECT id, account_id, currency, amount, expected_by FROM payments \
         WHERE status = 'pending' AND expected_by < $1 \
         ORDER BY expected_by LIMIT 500",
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
    let from_tenant = tenancy::require_active_account_tenant(pool, req.account_id).await?;
    let to_tenant = tenancy::require_active_account_tenant(pool, req.to_account).await?;
    if from_tenant != to_tenant {
        return Err(Error::refused(
            "a transfer schedule cannot cross tenant boundaries (FR-1008)",
        ));
    }
    super::submission::require_account_open(pool, req.account_id).await?;
    super::submission::require_account_open(pool, req.to_account).await?;
    let ccy = Currency::parse(&req.currency)?;
    Money::new(req.amount.normalize(), ccy)?;
    // H-3: validate the creator's initiate authority at creation time.
    authority::require_initiate(
        pool,
        req.account_id,
        &req.actor,
        &req.currency,
        req.amount,
        Utc::now().date_naive(),
    )
    .await?;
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
