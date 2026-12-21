//! Customer-level limits (US-502, Epic 5).
//!
//! FR-803: limits apply across currencies on a defined basis so splitting
//! cannot circumvent them. FR-208: the reference currency and the
//! conversion basis are declared — conversions are the directional
//! `fx_rates` pair (movement currency → reference currency); a missing
//! rate fails closed with a refusal that names the problem, because a
//! limit that cannot be evaluated is not evaluated as zero.
//!
//! FR-804: customer-level limits apply across channels and accounts. The
//! customer is an owner party, not an account; daily outflow counts debits
//! from every account of that party through every channel.
//!
//! FR-806: every refusal carries the numbers staff can act on — usage,
//! limit, attempted amount, conversion and projection.
//!
//! Q-27 (negotiable) — the story's decision is **layered** composition:
//! per-transaction caps and the customer-aggregated daily outflow limit
//! are separate layers (per-role mandate limits are the US-501 layer).
//!
//! Documented boundaries:
//!  * A customer without configured limits is ungated — deliverability of
//!    limit policy is the institution's decision (as with funding
//!    positions, A-17).
//!  * Internal legs (same legal owner on both sides) and correction
//!    channels (transfer/interest reversals) consume nothing.
//!  * Limits are evaluated at submission — the moment of action. The
//!    payment check uses the instructed amount; fees reserve on top.
//!  * Scheduled/batch orchestration keeps its existing checks (as with
//!    US-501); customer-facing submission entry points are gated.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Currency;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Q-27 (the story's decision): layered composition — these scopes are
/// separate layers, evaluated together at the moment of action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitScope {
    PerTransaction,
    DailyOut,
}

impl LimitScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerTransaction => "per_transaction",
            Self::DailyOut => "daily_out",
        }
    }
}

#[derive(Debug)]
pub struct SetLimitRequest {
    /// FR-1008: the tenant in which the limit operates.
    pub tenant_key: String,
    pub customer_id: Uuid,
    pub scope: LimitScope,
    pub reference_currency: Currency,
    pub limit_amount: Decimal,
    pub effective_from: NaiveDate,
    pub effective_to: Option<NaiveDate>,
    pub actor: String,
}

/// FR-1002 pattern: limits are effective-dated parameters — append-only
/// (the table triggers refuse edits), audited, never silently changed.
/// S5: insert a customer limit row and audit record in an existing transaction.
/// Used by `set_limit` and `change_authority::apply_change` to avoid duplication.
pub(crate) async fn insert_limit_tx(
    tx: &mut sqlx::postgres::PgConnection,
    req: &SetLimitRequest,
) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO customer_limits (id, tenant_key, customer_id, scope, reference_currency, \
         limit_amount, conversion_basis, effective_from, effective_to, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, 'fx_rates', $7, $8, $9)",
    )
    .bind(id)
    .bind(&req.tenant_key)
    .bind(req.customer_id)
    .bind(req.scope.as_str())
    .bind(req.reference_currency.code())
    .bind(req.limit_amount)
    .bind(req.effective_from)
    .bind(req.effective_to)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'customer_limit_set', 'customer', $2, $3)",
    )
    .bind(&req.actor)
    .bind(req.customer_id.to_string())
    .bind(serde_json::json!({
        "scope": req.scope.as_str(),
        "reference_currency": req.reference_currency.code(),
        "limit_amount": req.limit_amount.to_string(),
        "effective_from": req.effective_from.to_string(),
        "effective_to": req.effective_to.map(|t| t.to_string()),
    }))
    .execute(&mut *tx)
    .await?;
    Ok(id)
}

/// T3: the validated limit write — every rule the direct setter enforces
/// (tenant registered, positive amount, date order, customer not owned by
/// another tenant) plus the row+audit insert. Shared by `set_limit` and
/// `change_authority::apply_change` so governance-approved changes cannot
/// bypass the rules.
pub(crate) async fn set_limit_validated(
    tx: &mut sqlx::postgres::PgConnection,
    req: &SetLimitRequest,
) -> Result<Uuid> {
    let tenant_exists: Option<String> =
        sqlx::query_scalar("SELECT tenant_key FROM tenants WHERE tenant_key = $1")
            .bind(&req.tenant_key)
            .fetch_optional(&mut *tx)
            .await?;
    if tenant_exists.is_none() {
        return Err(Error::refused(format!(
            "tenant '{}' is not registered (FR-1008)",
            req.tenant_key
        )));
    }
    if req.limit_amount <= Decimal::ZERO {
        return Err(Error::validation("limit amount must be positive"));
    }
    if let Some(to) = req.effective_to
        && to < req.effective_from
    {
        return Err(Error::validation(
            "effective_to must not precede effective_from",
        ));
    }
    // R4 / FR-1008: a customer must not belong to another tenant — a party
    // with accounts owned in a different tenant is refused before any write.
    // A party with no accounts yet (e.g. a limit configured before onboarding)
    // is allowed: the limit is inert until an account in this tenant exists.
    let owns_accounts_here: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT 1 FROM account_owners o \
           JOIN accounts a ON a.id = o.account_id \
           JOIN products p ON p.id = a.product_id \
           WHERE o.party_id = $1 AND p.tenant_key = $2)",
    )
    .bind(req.customer_id)
    .bind(&req.tenant_key)
    .fetch_one(&mut *tx)
    .await?;
    let owns_accounts_elsewhere: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT 1 FROM account_owners o \
           JOIN accounts a ON a.id = o.account_id \
           JOIN products p ON p.id = a.product_id \
           WHERE o.party_id = $1 AND p.tenant_key <> $2)",
    )
    .bind(req.customer_id)
    .bind(&req.tenant_key)
    .fetch_one(&mut *tx)
    .await?;
    if !owns_accounts_here && owns_accounts_elsewhere {
        return Err(Error::refused(format!(
            "customer {} belongs to another tenant — a limit cannot be set \
             across tenants (FR-1008)",
            req.customer_id
        )));
    }
    insert_limit_tx(&mut *tx, req).await
}

pub async fn set_limit(pool: &PgPool, req: SetLimitRequest) -> Result<Uuid> {
    // R4: validate, write and audit in one transaction — a crash between the
    // limit row and its audit record can no longer leave an un-audited change.
    let mut tx = pool.begin().await?;
    let id = set_limit_validated(&mut tx, &req).await?;
    tx.commit().await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// The customer behind an account
// ---------------------------------------------------------------------------

/// FR-804: the customer is an owner party, not an account — limits scope
/// to the party, so every account and channel of theirs shares the pool.
pub async fn legal_owner(pool: &PgPool, account_id: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT party_id FROM account_owners WHERE account_id = $1 AND role = 'legal_owner'",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?)
}

/// FR-803: every legal owner of the account — a joint account answers to
/// each co-owner's limits, sorted so lock order is deterministic.
pub async fn legal_owners(pool: &PgPool, account_id: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT party_id FROM account_owners \
         WHERE account_id = $1 AND role = 'legal_owner' ORDER BY party_id",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?)
}

async fn legal_owners_exec<'e, E>(exec: E, account_id: Uuid) -> Result<Vec<Uuid>>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(sqlx::query_scalar(
        "SELECT party_id FROM account_owners \
         WHERE account_id = $1 AND role = 'legal_owner' ORDER BY party_id",
    )
    .bind(account_id)
    .fetch_all(exec)
    .await?)
}

// ---------------------------------------------------------------------------
// FR-208: the defined conversion basis
// ---------------------------------------------------------------------------

/// Convert on the defined basis: the directional `fx_rates` pair. A missing
/// rate fails closed — the refusal names the problem instead of treating
/// the amount as zero.
async fn to_reference<'e, E>(
    exec: E,
    tenant_key: &str,
    amount: Decimal,
    from: Currency,
    to: Currency,
) -> Result<Decimal>
where
    E: sqlx::PgExecutor<'e>,
{
    if from.code() == to.code() {
        return Ok(amount);
    }
    let rate: Option<Decimal> = sqlx::query_scalar(
        "SELECT rate FROM fx_rates WHERE tenant_key = $1 AND from_ccy = $2 AND to_ccy = $3",
    )
    .bind(tenant_key)
    .bind(from.code())
    .bind(to.code())
    .fetch_optional(exec)
    .await?;
    rate.map(|r| amount * r).ok_or_else(|| {
        Error::refused(format!(
            "cannot evaluate limits: no {from}→{to} conversion rate on the \
             fx_rates basis (FR-208)"
        ))
    })
}

// ---------------------------------------------------------------------------
// The moment-of-action gates
// ---------------------------------------------------------------------------

/// FR-803/FR-804 for transfers: the check runs for outflows only — an
/// internal leg (same legal owner on both sides) consumes nothing.
pub async fn check_transfer_outflow(
    pool: &PgPool,
    from: Uuid,
    to: Uuid,
    currency: Currency,
    amount: Decimal,
    value_date: NaiveDate,
) -> Result<()> {
    let from_owners = legal_owners(pool, from).await?;
    let to_owners = legal_owners(pool, to).await?;
    if from_owners.is_empty() {
        return Ok(());
    }
    // FR-1008: limits resolve within the account's product tenant.
    let tenant: String = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(from)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {from}")))?;
    for customer in from_owners {
        // An internal leg (same customer both sides) consumes nothing.
        if to_owners.contains(&customer) {
            continue;
        }
        check_outflow(pool, customer, currency, amount, value_date, &tenant).await?;
    }
    Ok(())
}

/// Evaluate the attempt against every limit layer in force for the
/// customer on this day: per-transaction caps, then the customer-aggregated
/// daily outflow across accounts and channels, on the defined basis.
///
/// T7 — effective-date collision rule: config tables are append-only and
/// effective-dated, so two rows can share the same
/// `(customer, scope, effective_from)`. The lookup below resolves that with
/// `DISTINCT ON (scope) … ORDER BY effective_from DESC, id DESC` — i.e.
/// **last-write-wins**: the most recently inserted row prevails. This is
/// deliberate, not an accident: in an append-only model a same-day correction
/// inserts a new row with the same `effective_from` to supersede the prior
/// one, so refusing same-day writes would break corrections. The rule is
/// pinned by `tests/r_effective_date_rule.rs`.
pub async fn check_outflow(
    pool: &PgPool,
    customer_id: Uuid,
    currency: Currency,
    amount: Decimal,
    value_date: NaiveDate,
    tenant_key: &str,
) -> Result<()> {
    // The limits in force — the latest effective row per scope, within
    // the account's tenant (FR-1008). Ties on effective_from resolve
    // last-write-wins via `id DESC` (see the doc comment above).
    let limits = sqlx::query(
        "SELECT DISTINCT ON (scope) scope, reference_currency, limit_amount \
         FROM customer_limits \
         WHERE customer_id = $1 AND tenant_key = $3 \
           AND effective_from <= $2 \
           AND (effective_to IS NULL OR effective_to >= $2) \
         ORDER BY scope, effective_from DESC, id DESC",
    )
    .bind(customer_id)
    .bind(value_date)
    .bind(tenant_key)
    .fetch_all(pool)
    .await?;
    if limits.is_empty() {
        // Documented boundary: no configured limit policy → ungated.
        return Ok(());
    }

    for row in limits {
        let scope: String = row.try_get("scope")?;
        let ref_ccy: Currency = row.try_get::<String, _>("reference_currency")?.parse()?;
        let limit: Decimal = row.try_get("limit_amount")?;
        let converted = to_reference(pool, tenant_key, amount, currency, ref_ccy).await?;

        if scope == "per_transaction" {
            if converted > limit {
                return Err(per_transaction_refusal(
                    amount, currency, converted, ref_ccy, limit, value_date,
                ));
            }
            continue;
        }

        // daily_out: everything the customer moved out that day — across
        // accounts and channels within the tenant (FR-1008). Internal legs
        // (same legal owner both sides) and correction channels consume
        // nothing; the internal exclusion needs the counterpart leg on a
        // *different* account, so a deposit reversal (same account) still
        // counts.
        let usage = sqlx::query(DAILY_OUT_USAGE_SQL)
            .bind(customer_id)
            .bind(value_date)
            .bind(tenant_key)
            .fetch_all(pool)
            .await?;

        let mut used = Decimal::ZERO;
        for u in usage {
            let ccy: Currency = u.try_get::<String, _>("ccy")?.parse()?;
            let total: Decimal = u.try_get("total")?;
            used += to_reference(pool, tenant_key, total, ccy, ref_ccy).await?;
        }
        let projected = used + converted;
        if projected > limit {
            // FR-806: the refusal carries what staff can act on.
            return Err(daily_out_refusal(
                used, ref_ccy, value_date, limit, amount, currency, converted, projected,
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// WS 2.3: the transactional authoritative path — owner-scoped locking and
// the tenant-scoped re-check, on the money transaction's own connection
// ---------------------------------------------------------------------------

/// WS 2.3 / FR-1008: the daily_out usage aggregation — one SQL shared by
/// the pool-level fast path and the transactional re-check, so the two can
/// never drift. Scoped to the tenant the limit operates in ($3): one
/// tenant's outflow never counts against another's usage.
const DAILY_OUT_USAGE_SQL: &str = "SELECT m.currency AS ccy, coalesce(sum(m.amount), 0) AS total \
     FROM movements m \
     WHERE m.direction = 'debit' \
       AND m.value_date = $2 \
       AND m.status IN ('received', 'cleared', 'held') \
       AND (m.channel IS NULL OR m.channel NOT IN \
            ('transfer-reversal', 'interest-reversal')) \
       AND EXISTS (SELECT 1 FROM account_owners o \
                   WHERE o.account_id = m.account_id AND o.party_id = $1 \
                         AND o.role = 'legal_owner') \
       AND EXISTS (SELECT 1 FROM accounts a \
                   JOIN products p ON p.id = a.product_id \
                   WHERE a.id = m.account_id AND p.tenant_key = $3) \
       AND (m.counterpart_movement_id IS NULL OR NOT EXISTS ( \
           SELECT 1 \
           FROM movements c \
           JOIN account_owners co ON co.account_id = c.account_id \
                AND co.role = 'legal_owner' \
           JOIN account_owners so ON so.account_id = m.account_id \
                AND so.role = 'legal_owner' \
           WHERE c.id = m.counterpart_movement_id \
             AND c.direction = 'credit' \
             AND c.account_id <> m.account_id \
             AND co.party_id = so.party_id \
       )) \
     GROUP BY m.currency";

fn per_transaction_refusal(
    amount: Decimal,
    currency: Currency,
    converted: Decimal,
    ref_ccy: Currency,
    limit: Decimal,
    value_date: NaiveDate,
) -> Error {
    Error::refused(format!(
        "per-transaction limit exceeded: {amount} {currency} ≈ {converted} \
         {ref_ccy} exceeds the {limit} {ref_ccy} cap in force on {value_date} \
         (FR-803, FR-806)"
    ))
}

#[allow(clippy::too_many_arguments)] // FR-806: the refusal carries the full acted-on picture.
fn daily_out_refusal(
    used: Decimal,
    ref_ccy: Currency,
    value_date: NaiveDate,
    limit: Decimal,
    amount: Decimal,
    currency: Currency,
    converted: Decimal,
    projected: Decimal,
) -> Error {
    Error::refused(format!(
        "daily outflow limit exceeded: {used} {ref_ccy} already used on \
         {value_date} of the {limit} {ref_ccy} limit; attempted {amount} \
         {currency} ≈ {converted} {ref_ccy}, projected {projected} {ref_ccy} \
         (conversion basis: fx_rates, FR-208, FR-803, FR-806)"
    ))
}

/// WS 2.3 / FR-803: the owner-scoped lock — every legal_owner row of the
/// customer, locked in a deterministic order and held until the enclosing
/// transaction commits. Concurrent outflows for one customer serialise on
/// it, so the daily_out aggregate is re-read against committed state.
pub async fn lock_owner_rows(
    tx: &mut sqlx::postgres::PgConnection,
    customer_id: Uuid,
) -> Result<()> {
    sqlx::query(
        "SELECT 1 FROM account_owners \
         WHERE party_id = $1 AND role = 'legal_owner' \
         ORDER BY party_id, account_id \
         FOR UPDATE",
    )
    .bind(customer_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// WS 2.3 / FR-803: the authoritative limit check, run inside the money
/// transaction on its own connection while the customer's owner rows are
/// locked. Mirrors `check_outflow` exactly — same limits query, same
/// tenant-scoped usage aggregation, same refusals — so a concurrent
/// outflow re-reads committed usage instead of racing on it.
pub async fn recheck_outflow(
    tx: &mut sqlx::postgres::PgConnection,
    customer_id: Uuid,
    tenant_key: &str,
    currency: Currency,
    amount: Decimal,
    value_date: NaiveDate,
) -> Result<()> {
    let limits = sqlx::query(
        "SELECT DISTINCT ON (scope) scope, reference_currency, limit_amount \
         FROM customer_limits \
         WHERE customer_id = $1 AND tenant_key = $3 \
           AND effective_from <= $2 \
           AND (effective_to IS NULL OR effective_to >= $2) \
         ORDER BY scope, effective_from DESC, id DESC",
    )
    .bind(customer_id)
    .bind(value_date)
    .bind(tenant_key)
    .fetch_all(&mut *tx)
    .await?;
    if limits.is_empty() {
        // Documented boundary: no configured limit policy → ungated.
        return Ok(());
    }

    for row in limits {
        let scope: String = row.try_get("scope")?;
        let ref_ccy: Currency = row.try_get::<String, _>("reference_currency")?.parse()?;
        let limit: Decimal = row.try_get("limit_amount")?;
        let converted = to_reference(&mut *tx, tenant_key, amount, currency, ref_ccy).await?;

        if scope == "per_transaction" {
            if converted > limit {
                return Err(per_transaction_refusal(
                    amount, currency, converted, ref_ccy, limit, value_date,
                ));
            }
            continue;
        }

        let usage = sqlx::query(DAILY_OUT_USAGE_SQL)
            .bind(customer_id)
            .bind(value_date)
            .bind(tenant_key)
            .fetch_all(&mut *tx)
            .await?;
        let mut used = Decimal::ZERO;
        for u in usage {
            let ccy: Currency = u.try_get::<String, _>("ccy")?.parse()?;
            let total: Decimal = u.try_get("total")?;
            used += to_reference(&mut *tx, tenant_key, total, ccy, ref_ccy).await?;
        }
        let projected = used + converted;
        if projected > limit {
            return Err(daily_out_refusal(
                used, ref_ccy, value_date, limit, amount, currency, converted, projected,
            ));
        }
    }
    Ok(())
}

/// WS 2.3 / FR-803: the authoritative transfer-path re-check — mirrors
/// `check_transfer_outflow` on the transaction's own connection: internal
/// legs (same legal owner both sides) consume nothing, everything else
/// re-reads the tenant-scoped aggregate under the owner lock.
pub async fn recheck_transfer_outflow(
    tx: &mut sqlx::postgres::PgConnection,
    from: Uuid,
    to: Uuid,
    currency: Currency,
    amount: Decimal,
    value_date: NaiveDate,
) -> Result<()> {
    let from_owners = legal_owners_exec(&mut *tx, from).await?;
    let to_owners = legal_owners_exec(&mut *tx, to).await?;
    if from_owners.is_empty() {
        return Ok(());
    }
    // FR-1008: limits resolve within the account's product tenant.
    let tenant: String = sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(from)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {from}")))?;
    // Lock every co-owner first, in sorted order, then re-read usage.
    for customer in &from_owners {
        lock_owner_rows(&mut *tx, *customer).await?;
    }
    for customer in from_owners {
        if to_owners.contains(&customer) {
            continue;
        }
        recheck_outflow(&mut *tx, customer, &tenant, currency, amount, value_date).await?;
    }
    Ok(())
}
