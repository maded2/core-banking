//! Fees I can predict (US-703, Epic 7).
//!
//! FR-1006: periodic, event-based and conditional fees, configurable per
//! currency with a defined settlement currency. FR-209: a fee in a
//! currency the account does not hold has a defined outcome — the
//! balance is auto-created, recorded and notified when the product offers
//! the currency (DR-04/FR-201c), and a currency the product does not
//! offer is skipped with a reason (DR-03: never forced into another
//! balance). FR-1007: waivers and refunds are auditable operations — in
//! an append-only ledger, a waiver is a compensating movement, linked
//! and identified.
//!
//! FR-1009/DR-07 (definition of done): the disclosure text travels with
//! the policy; effective-dated append-only rows ARE the versioning with
//! the product. Per-tenant and per-jurisdiction overlays land with
//! US-901; householding (FR-110) is a documented boundary — segment
//! pricing is per product here.
//!
//! Defined mechanics (documented):
//!  * Periodic and conditional fees are charged by the monthly sweep;
//!    event fees are charged at the event; an undeclared event is free —
//!    fee income never arrives as a surprise.
//!  * Applicability: a periodic/conditional policy applies to accounts of
//!    the product that have activity (movements) in the charge currency.
//!  * The settlement currency is declared; conversion is the directional
//!    fx_rates pair (FR-208) — a missing rate skips with a reason rather
//!    than guessing.
//!  * The dormant fee (US-702's disclosed parameter) is charged here —
//!    the boundary US-702 documented is closed.
//!  * Frozen and closed accounts are never charged (FR-107).

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;
use crate::service::balance;
use crate::service::outbox;

// ---------------------------------------------------------------------------
// FR-1006: the policies — effective-dated, append-only, disclosed
// ---------------------------------------------------------------------------

/// FR-1006: the three fee kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeKind {
    Periodic,
    Event,
    Conditional,
}

impl FeeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Periodic => "periodic",
            Self::Event => "event",
            Self::Conditional => "conditional",
        }
    }
}

#[derive(Debug)]
pub struct SetFeePolicyRequest {
    /// FR-1008: the tenant that owns the fee policy.
    pub tenant_key: String,
    pub product_code: String,
    /// The charge currency — the currency the fee is expressed in.
    pub currency: String,
    /// FR-1006: the defined settlement currency.
    pub settlement_currency: String,
    pub kind: FeeKind,
    pub amount: Decimal,
    /// Required for kind = 'event'.
    pub event_name: Option<String>,
    /// Required for kind = 'conditional' (charge when booked is below).
    pub condition_below: Option<Decimal>,
    /// FR-1009: the disclosure text travels with the policy.
    pub disclosure_text: String,
    pub effective_from: NaiveDate,
    pub effective_to: Option<NaiveDate>,
    pub actor: String,
}

pub async fn set_fee_policy(pool: &PgPool, req: SetFeePolicyRequest) -> Result<Uuid> {
    crate::service::tenancy::require_active_tenant(pool, &req.tenant_key).await?;
    let tenant_exists: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenants WHERE tenant_key = $1")
            .bind(&req.tenant_key)
            .fetch_optional(pool)
            .await?;
    if tenant_exists.is_none() {
        return Err(Error::refused(format!(
            "tenant '{}' is not registered (FR-1008)",
            req.tenant_key
        )));
    }
    if req.amount <= Decimal::ZERO {
        return Err(Error::validation("a fee amount must be positive (FR-1006)"));
    }
    match req.kind {
        FeeKind::Event => {
            if req
                .event_name
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                return Err(Error::validation(
                    "an event fee must name its event (FR-1006)",
                ));
            }
        }
        FeeKind::Conditional => match req.condition_below {
            Some(threshold) if threshold > Decimal::ZERO => {}
            _ => {
                return Err(Error::validation(
                    "a conditional fee must declare a positive threshold (FR-1006)",
                ));
            }
        },
        FeeKind::Periodic => {}
    }
    if req.disclosure_text.trim().is_empty() {
        return Err(Error::validation(
            "a fee policy must carry its disclosure text (FR-1009)",
        ));
    }
    if let Some(to) = req.effective_to
        && to < req.effective_from
    {
        return Err(Error::validation(
            "effective_to must not precede effective_from",
        ));
    }
    req.currency.parse::<Currency>()?;
    req.settlement_currency.parse::<Currency>()?;

    // S3: validate that the product exists in the tenant.
    let product_exists: Option<String> =
        sqlx::query_scalar("SELECT code FROM products WHERE code = $1 AND tenant_key = $2")
            .bind(&req.product_code)
            .bind(&req.tenant_key)
            .fetch_optional(pool)
            .await?;
    if product_exists.is_none() {
        return Err(Error::refused(format!(
            "product '{}' is not offered by tenant '{}' — the field is unmapped (FR-1112)",
            req.product_code, req.tenant_key
        )));
    }

    // WS 2.3 / H-1: the policy and its record commit together.
    let id = Uuid::now_v7();
    let mut tx = crate::db::begin_tenant_tx(pool, &req.tenant_key).await?;
    sqlx::query(
        "INSERT INTO fee_policies (id, tenant_key, product_code, currency, settlement_currency, \
         kind, amount, event_name, condition_below, disclosure_text, \
         effective_from, effective_to, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(id)
    .bind(&req.tenant_key)
    .bind(&req.product_code)
    .bind(&req.currency)
    .bind(&req.settlement_currency)
    .bind(req.kind.as_str())
    .bind(req.amount)
    .bind(req.event_name.as_deref().map(str::trim))
    .bind(req.condition_below)
    .bind(req.disclosure_text.trim())
    .bind(req.effective_from)
    .bind(req.effective_to)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("fee_policy_set")
    .bind("fee_policy")
    .bind(id.to_string())
    .bind(serde_json::json!({
        "product_code": req.product_code,
        "currency": req.currency,
        "settlement_currency": req.settlement_currency,
        "kind": req.kind.as_str(),
        "amount": req.amount.to_string(),
        "event_name": req.event_name,
        "condition_below": req.condition_below.map(|t| t.to_string()),
        "disclosure_text": req.disclosure_text.trim(),
        "effective_from": req.effective_from.to_string(),
        "effective_to": req.effective_to.map(|t| t.to_string()),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// What charging produces
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ChargedFee {
    pub account_id: Uuid,
    pub movement_id: Uuid,
    pub policy_id: Option<Uuid>,
    /// 'periodic' | 'event' | 'conditional' | 'dormancy'
    pub kind: String,
    pub charge_currency: Currency,
    pub settlement_currency: Currency,
    /// The fee as debited, in the settlement currency.
    pub amount_settled: Decimal,
    /// FR-209: true when the settlement balance had to be created first.
    pub balance_created: bool,
}

#[derive(Debug)]
pub struct SkippedFee {
    pub account_id: Uuid,
    /// The reason staff (and the customer's statement) can act on.
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct FeeSweepResult {
    pub charged: Vec<ChargedFee>,
    pub skipped: Vec<SkippedFee>,
}

enum ChargeOutcome {
    Charged(ChargedFee),
    Skipped(String),
    AlreadyCharged,
}

async fn skip_audit(
    pool: &PgPool,
    actor: &str,
    account_id: Uuid,
    reference_key: &str,
    reason: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
         VALUES ($1, 'fee_skipped', 'account', $2, $3, $4)",
    )
    .bind(actor)
    .bind(account_id.to_string())
    .bind(serde_json::json!({ "reference": reference_key }))
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// The charging core — the defined outcomes, in order:
///  1. the rail: a fee is charged once per reference key;
///  2. FR-1006/FR-208: settlement conversion on the fx_rates basis — a
///     missing rate skips with a reason rather than guessing;
///  3. FR-209: hold the settlement balance, or create it recorded
///     (DR-04/FR-201c) when the product offers the currency; a currency
///     the product does not offer skips (DR-03: never forced);
///  4. the fee movement — identified: channel, disclosure, initiator.
struct FeeCharge<'a> {
    as_of: NaiveDate,
    actor: &'a str,
    account_id: Uuid,
    eligible: &'a [String],
    policy_id: Option<Uuid>,
    kind: &'a str,
    charge_ccy: Currency,
    settlement_ccy: Currency,
    amount: Decimal,
    disclosure: &'a str,
    reference_key: &'a str,
}

async fn charge_fee(pool: &PgPool, fee: &FeeCharge<'_>) -> Result<ChargeOutcome> {
    let FeeCharge {
        as_of,
        actor,
        account_id,
        eligible,
        policy_id,
        kind,
        charge_ccy,
        settlement_ccy,
        amount,
        disclosure,
        reference_key,
    } = *fee;
    // H-2: scope fee deduplication to this account and channel='fee' so
    // user-controlled references on transfers/payments cannot suppress fees.
    let exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM movements \
         WHERE account_id = $1 AND channel = 'fee' AND reference = $2",
    )
    .bind(account_id)
    .bind(reference_key)
    .fetch_one(pool)
    .await?;
    if exists > 0 {
        return Ok(ChargeOutcome::AlreadyCharged);
    }

    let (amount_settled, debit_ccy) = if charge_ccy.code() == settlement_ccy.code() {
        (amount, charge_ccy)
    } else {
        let rate: Option<Decimal> = sqlx::query_scalar(
            "SELECT rate FROM fx_rates WHERE from_ccy = $1 AND to_ccy = $2 \
             AND tenant_key = (SELECT p.tenant_key FROM accounts a \
               JOIN products p ON p.id = a.product_id WHERE a.id = $3)",
        )
        .bind(charge_ccy.code())
        .bind(settlement_ccy.code())
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
        match rate {
            // BR-04 / WS 2.1: settlement never writes sub-minor units —
            // a yen fee settles as whole yen, rounded once here.
            Some(r) => (
                (amount * r).round_dp(settlement_ccy.exponent()),
                settlement_ccy,
            ),
            None => {
                let reason = format!(
                    "no {charge_ccy}→{settlement_ccy} conversion rate on the fx_rates \
                     basis; the fee is skipped rather than guessed (FR-208)"
                );
                skip_audit(pool, actor, account_id, reference_key, &reason).await?;
                return Ok(ChargeOutcome::Skipped(reason));
            }
        }
    };

    let origin: Option<String> =
        sqlx::query_scalar("SELECT origin FROM balances WHERE account_id = $1 AND currency = $2")
            .bind(account_id)
            .bind(debit_ccy.code())
            .fetch_optional(pool)
            .await?;
    let balance_created = origin.is_none();
    if balance_created && !eligible.iter().any(|c| c == debit_ccy.code()) {
        let reason = format!(
            "the settlement currency {debit_ccy} is not offered by this product; \
             the fee is skipped rather than forced into another balance (FR-209, DR-03)"
        );
        skip_audit(pool, actor, account_id, reference_key, &reason).await?;
        return Ok(ChargeOutcome::Skipped(reason));
    }
    // WS 2.3: the balance, its record and the fee movement commit
    // together — a charged fee never exists without its balance, and the
    // movement is never orphaned by a half-created balance.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    if balance_created {
        sqlx::query(
            "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
             VALUES ($1, $2, 'auto_created', $3, $4)",
        )
        .bind(account_id)
        .bind(debit_ccy.code())
        .bind(as_of)
        .bind(crate::service::accounts::market_marker(debit_ccy))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail, reason) \
             VALUES ($1, 'balance_auto_created', 'account', $2, $3, $4)",
        )
        .bind(actor)
        .bind(account_id.to_string())
        .bind(serde_json::json!({
            "currency": debit_ccy.code(),
            "origin": "auto_created",
            "fee": reference_key,
        }))
        .bind(format!(
            "a fee balance was auto-created to charge {debit_ccy} (DR-04, FR-201c)"
        ))
        .execute(&mut *tx)
        .await?;
    }

    let movement_id = Uuid::now_v7();
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        movement_id,
        account_id,
        debit_ccy.code(),
        amount_settled,
        "debit",
        as_of,
        as_of,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, initiated_by, \
         chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'fee', $6, $7, $8, $9, $10)",
    )
    .bind(movement_id)
    .bind(account_id)
    .bind(debit_ccy.code())
    .bind(amount_settled)
    .bind(as_of)
    .bind(disclosure)
    .bind(reference_key)
    .bind(actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the charge rides the stream in the same
    // transaction as the movement.
    outbox::record(&mut *tx, movement_id, "fee", serde_json::json!({})).await?;
    tx.commit().await?;

    Ok(ChargeOutcome::Charged(ChargedFee {
        account_id,
        movement_id,
        policy_id,
        kind: kind.into(),
        charge_currency: charge_ccy,
        settlement_currency: settlement_ccy,
        amount_settled,
        balance_created,
    }))
}

// ---------------------------------------------------------------------------
// FR-1006: the monthly sweep — periodic, conditional and the disclosed
// dormant fee
// ---------------------------------------------------------------------------

pub async fn run_fee_sweep(pool: &PgPool, as_of: NaiveDate, actor: &str) -> Result<FeeSweepResult> {
    let mut result = FeeSweepResult::default();
    let month_key = as_of.format("%Y-%m").to_string();

    // FR-107: frozen and closed accounts are never charged.
    let accounts = sqlx::query(
        "SELECT a.id, a.status, p.code AS product_code, p.tenant_key AS product_tenant, \
         p.eligible_currencies \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.status IN ('open', 'dormant') ORDER BY a.id",
    )
    .fetch_all(pool)
    .await?;

    for acct in accounts {
        let account_id: Uuid = acct.try_get("id")?;
        let status: String = acct.try_get("status")?;
        let product_code: String = acct.try_get("product_code")?;
        let product_tenant: String = acct.try_get("product_tenant")?;
        let eligible: Vec<String> = acct.try_get("eligible_currencies")?;

        if status == "open" {
            // The periodic and conditional policies in force — latest per
            // (currency, kind).
            let policies = sqlx::query(
                "SELECT DISTINCT ON (currency, kind) id, currency, settlement_currency, \
                 kind, amount, condition_below, disclosure_text \
                 FROM fee_policies \
                 WHERE product_code = $1 AND tenant_key = $3 \
                   AND kind IN ('periodic', 'conditional') \
                   AND effective_from <= $2 \
                   AND (effective_to IS NULL OR effective_to >= $2) \
                 ORDER BY currency, kind, effective_from DESC, id DESC",
            )
            .bind(&product_code)
            .bind(as_of)
            .bind(&product_tenant)
            .fetch_all(pool)
            .await?;
            for pol in policies {
                let policy_id: Uuid = pol.try_get("id")?;
                let charge_ccy: Currency = pol.try_get::<String, _>("currency")?.parse()?;
                let settlement_ccy: Currency =
                    pol.try_get::<String, _>("settlement_currency")?.parse()?;
                let kind: String = pol.try_get("kind")?;
                let amount: Decimal = pol.try_get("amount")?;
                let disclosure: String = pol.try_get("disclosure_text")?;

                // Applicability: activity in the charge currency.
                let activity: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM movements WHERE account_id = $1 AND currency = $2",
                )
                .bind(account_id)
                .bind(charge_ccy.code())
                .fetch_one(pool)
                .await?;
                if activity == 0 {
                    continue;
                }
                if kind == "conditional" {
                    // The conditional fee bites below its disclosed threshold.
                    let threshold: Option<Decimal> = pol.try_get("condition_below")?;
                    let Some(threshold) = threshold else {
                        continue;
                    };
                    // WS 2.1: the same canonical booked basis (service::balance).
                    let booked = balance::compute_balance_snapshot(
                        pool,
                        account_id,
                        charge_ccy,
                        Some(as_of),
                    )
                    .await?
                    .booked;
                    if booked >= threshold {
                        continue;
                    }
                }

                let key = format!("fee:{account_id}:{policy_id}:{month_key}");
                match charge_fee(
                    pool,
                    &FeeCharge {
                        as_of,
                        actor,
                        account_id,
                        eligible: &eligible,
                        policy_id: Some(policy_id),
                        kind: &kind,
                        charge_ccy,
                        settlement_ccy,
                        amount,
                        disclosure: &disclosure,
                        reference_key: &key,
                    },
                )
                .await?
                {
                    ChargeOutcome::Charged(fee) => result.charged.push(fee),
                    ChargeOutcome::Skipped(reason) => {
                        result.skipped.push(SkippedFee { account_id, reason })
                    }
                    ChargeOutcome::AlreadyCharged => {}
                }
            }
        }

        if status == "dormant" {
            // US-702's disclosed dormant fee — charged by this engine.
            let value: Option<serde_json::Value> = sqlx::query_scalar(
                "SELECT value FROM dormancy_settings WHERE setting = 'dormant_fee' \
                 AND tenant_key = (SELECT p.tenant_key FROM accounts a \
                   JOIN products p ON p.id = a.product_id WHERE a.id = $1)",
            )
            .bind(account_id)
            .fetch_optional(pool)
            .await?;
            if let Some(v) = value {
                let amount: Decimal = v["amount"]
                    .as_str()
                    .and_then(|s| Decimal::from_str_exact(s).ok())
                    .ok_or_else(|| {
                        Error::validation("the dormant_fee parameter needs an amount")
                    })?;
                let ccy: Currency = v["currency"]
                    .as_str()
                    .ok_or_else(|| Error::validation("the dormant_fee parameter needs a currency"))?
                    .parse()?;
                let key = format!("fee:{account_id}:dormancy:{month_key}");
                match charge_fee(
                    pool,
                    &FeeCharge {
                        as_of,
                        actor,
                        account_id,
                        eligible: &eligible,
                        policy_id: None,
                        kind: "dormancy",
                        charge_ccy: ccy,
                        settlement_ccy: ccy,
                        amount,
                        disclosure: "Dormant account fee (disclosed policy)",
                        reference_key: &key,
                    },
                )
                .await?
                {
                    ChargeOutcome::Charged(fee) => result.charged.push(fee),
                    ChargeOutcome::Skipped(reason) => {
                        result.skipped.push(SkippedFee { account_id, reason })
                    }
                    ChargeOutcome::AlreadyCharged => {}
                }
            }
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// FR-1006: event fees are charged at the event — an undeclared event is
// free, so fee income never arrives as a surprise
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct EventFeeRequest {
    pub account_id: Uuid,
    pub event_name: String,
    pub actor: String,
    pub on_date: NaiveDate,
}

pub async fn charge_event_fee(pool: &PgPool, req: EventFeeRequest) -> Result<Option<ChargedFee>> {
    let acct = sqlx::query(
        "SELECT a.status, p.code AS product_code, p.tenant_key AS product_tenant, \
         p.eligible_currencies FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(req.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {}", req.account_id)))?;
    let acct_status: String = acct.try_get("status")?;
    // FR-107: frozen and closed accounts are never charged.
    if matches!(acct_status.as_str(), "frozen" | "closed") {
        return Err(Error::refused(format!(
            "the account is {acct_status}; no fee is charged (FR-107)"
        )));
    }
    let product_code: String = acct.try_get("product_code")?;
    let product_tenant: String = acct.try_get("product_tenant")?;
    let eligible: Vec<String> = acct.try_get("eligible_currencies")?;

    let pol = sqlx::query(
        "SELECT id, currency, settlement_currency, amount, disclosure_text \
         FROM fee_policies \
         WHERE product_code = $1 AND tenant_key = $4 AND kind = 'event' AND event_name = $2 \
           AND effective_from <= $3 AND (effective_to IS NULL OR effective_to >= $3) \
         ORDER BY effective_from DESC, id DESC LIMIT 1",
    )
    .bind(&product_code)
    .bind(&req.event_name)
    .bind(req.on_date)
    .bind(&product_tenant)
    .fetch_optional(pool)
    .await?;
    let Some(pol) = pol else {
        // Undeclared events are free.
        return Ok(None);
    };
    let policy_id: Uuid = pol.try_get("id")?;
    let charge_ccy: Currency = pol.try_get::<String, _>("currency")?.parse()?;
    let settlement_ccy: Currency = pol.try_get::<String, _>("settlement_currency")?.parse()?;
    let amount: Decimal = pol.try_get("amount")?;
    let disclosure: String = pol.try_get("disclosure_text")?;
    let key = format!(
        "fee:{}:{}:{}:{}",
        req.account_id, policy_id, req.event_name, req.on_date
    );
    match charge_fee(
        pool,
        &FeeCharge {
            as_of: req.on_date,
            actor: &req.actor,
            account_id: req.account_id,
            eligible: &eligible,
            policy_id: Some(policy_id),
            kind: "event",
            charge_ccy,
            settlement_ccy,
            amount,
            disclosure: &disclosure,
            reference_key: &key,
        },
    )
    .await?
    {
        ChargeOutcome::Charged(fee) => Ok(Some(fee)),
        // The skip reason is audited ('fee_skipped').
        ChargeOutcome::Skipped(_) => Ok(None),
        ChargeOutcome::AlreadyCharged => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// FR-1007: waivers — and refunds, the same mechanism in an append-only
// ledger — are auditable compensating operations
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct WaiveFeeRequest {
    pub fee_movement_id: Uuid,
    pub actor: String,
    pub reason: String,
    pub on_date: NaiveDate,
}

pub async fn waive_fee(pool: &PgPool, req: WaiveFeeRequest) -> Result<Uuid> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation("a waiver needs a reason (FR-1007)"));
    }
    let waiver_id = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Lock the original fee movement and re-check uniqueness inside tx
    // (backed by movements_single_reversal_idx).
    let locked = sqlx::query(
        "SELECT account_id, currency, amount, direction, channel, status \
         FROM movements WHERE id = $1 FOR UPDATE",
    )
    .bind(req.fee_movement_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("movement {}", req.fee_movement_id)))?;
    let direction: String = locked.try_get("direction")?;
    let channel: Option<String> = locked.try_get("channel")?;
    let status: String = locked.try_get("status")?;
    if direction != "debit" || channel.as_deref() != Some("fee") || status != "cleared" {
        return Err(Error::refused(
            "only a charged fee movement can be waived (FR-1007)",
        ));
    }
    let already: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM movements \
         WHERE counterpart_movement_id = $1 AND channel = 'fee-waiver' \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(req.fee_movement_id)
    .fetch_one(&mut *tx)
    .await?;
    if already > 0 {
        return Err(Error::refused(
            "this fee has already been waived — a waiver happens once (FR-1007)",
        ));
    }
    let account_id: Uuid = locked.try_get("account_id")?;
    let currency: String = locked.try_get("currency")?;
    let amount: Decimal = locked.try_get("amount")?;
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        waiver_id,
        account_id,
        &currency,
        amount,
        "credit",
        req.on_date,
        req.on_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         counterpart_movement_id, initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'fee-waiver', $6, $7, $8, $9, $10, $11)",
    )
    .bind(waiver_id)
    .bind(account_id)
    .bind(&currency)
    .bind(amount)
    .bind(req.on_date)
    .bind(format!("fee waived: {}", req.reason.trim()))
    .bind(format!("waiver of {}", req.fee_movement_id))
    .bind(req.fee_movement_id)
    .bind(&req.actor)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the waiver rides the stream — linked to the fee
    // it waives.
    outbox::record(
        &mut *tx,
        waiver_id,
        "fee-waiver",
        serde_json::json!({"counterpart_movement_id": req.fee_movement_id}),
    )
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&req.actor)
    .bind("fee_waived")
    .bind("movement")
    .bind(req.fee_movement_id.to_string())
    .bind(serde_json::json!({
        "amount": amount.to_string(),
        "currency": currency,
        "waiver_movement_id": waiver_id.to_string(),
        "reason": req.reason.trim(),
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(waiver_id)
}
