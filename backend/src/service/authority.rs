//! Authority, mandates and the approval rail (US-501, Epic 5).
//!
//! FR-104: mandate roles (view, initiate, approve, administer) with
//! per-currency per-operation limits. One role per principal keeps
//! segregation of duties (FR-802) structural.
//!
//! FR-105: authority is enforced at the moment of action. Q-04 is
//! negotiable; our binding choice: for an internal transfer the point of
//! irrevocability is movement creation — a revocation before that point
//! voids a pending approval, and committed movements stand.
//!
//! FR-106: joint-account operating instructions are enforced on every
//! movement. Under 'all', money out moves only through the approval rail.
//!
//! FR-107 lifecycle matrix (each state defines which operations are
//! permitted; dormancy transitions themselves are US-702's):
//!
//! | state    | inbound | outbound | administer |
//! |----------|---------|----------|------------|
//! | open     | yes     | yes      | yes        |
//! | frozen   | no      | no       | no         |
//! | dormant  | yes     | no       | no         |
//! | closed   | no      | no       | no         |
//!
//! Documented boundaries:
//!  * Mandate control activates per account when the first mandate is
//!    granted; before that, account-opening behaviour governs (the
//!    activation grant is open and audited). Lifecycle and operating
//!    instructions are enforced unconditionally.
//!  * Limits are per-operation and per-currency here; a currency absent
//!    from the limits map is uncapped for that mandate. Cross-currency
//!    and aggregated composition is US-502 (Q-27).
//!  * The approval rail covers internal transfers in this story; payment
//!    approval composition lands with the US-503/US-202 surfaces.
//!  * Reversals carry their initiator (FR-801) but are not mandate-gated
//!    in this story — they are corrections of committed commands.

use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::transfers;

// ---------------------------------------------------------------------------
// Roles and operations
// ---------------------------------------------------------------------------

/// FR-104: the four mandate roles. One principal holds at most one role
/// per account, so segregation of duties is structural, not conventional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MandateRole {
    View,
    Initiate,
    Approve,
    Administer,
}

impl MandateRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Initiate => "initiate",
            Self::Approve => "approve",
            Self::Administer => "administer",
        }
    }
}

/// FR-107: the kind of operation the lifecycle matrix is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Inbound,
    Outbound,
    Admin,
}

impl Operation {
    fn describe(self) -> &'static str {
        match self {
            Self::Inbound => "accepting inbound value",
            Self::Outbound => "moving money out",
            Self::Admin => "changing mandates or operating instructions",
        }
    }
}

/// FR-107: the matrix itself — one place decides what each lifecycle
/// state permits, and every entry point asks it.
pub(crate) fn check_lifecycle(status: &str, op: Operation, label: &str) -> Result<()> {
    let permitted = matches!((status, op), ("open", _) | ("dormant", Operation::Inbound));
    if permitted {
        Ok(())
    } else {
        Err(Error::refused(format!(
            "{label} account is {status}; {} is not permitted in this state (FR-107)",
            op.describe()
        )))
    }
}

pub(crate) async fn require_lifecycle(
    pool: &PgPool,
    account_id: Uuid,
    op: Operation,
    label: &str,
) -> Result<()> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
    match status {
        None => Err(Error::NotFound(format!("{label} account {account_id}"))),
        Some(s) => check_lifecycle(&s, op, label),
    }
}

// ---------------------------------------------------------------------------
// FR-104 / FR-105: the moment-of-action gate for initiating
// ---------------------------------------------------------------------------

/// Enforce, at the moment of action: the lifecycle matrix (outbound), the
/// principal's active initiate mandate, and the mandate's per-currency
/// limit. Accounts with no mandates at all are not yet mandate-controlled
/// (documented activation boundary) — the gate is open for them, and the
/// lifecycle still applies.
fn parse_mandate_cap(limits: &serde_json::Value, currency: &str) -> Result<Option<Decimal>> {
    let Some(obj) = limits.as_object() else {
        return Err(Error::refused(
            "mandate limits configuration is malformed — failing closed (FR-104)",
        ));
    };
    let Some(val) = obj.get(currency) else {
        return Ok(None);
    };
    let cap = match val {
        serde_json::Value::String(s) => Decimal::from_str_exact(s.trim()).map_err(|_| {
            Error::refused(format!(
                "mandate limit for {currency} is invalid — failing closed (FR-104)"
            ))
        })?,
        serde_json::Value::Number(n) => Decimal::from_str_exact(&n.to_string()).map_err(|_| {
            Error::refused(format!(
                "mandate limit for {currency} is invalid — failing closed (FR-104)"
            ))
        })?,
        _ => {
            return Err(Error::refused(format!(
                "mandate limit for {currency} is invalid — failing closed (FR-104)"
            )));
        }
    };
    if cap <= Decimal::ZERO {
        return Err(Error::refused(format!(
            "mandate limit for {currency} must be positive — failing closed (FR-104)"
        )));
    }
    Ok(Some(cap))
}

fn validate_mandate_limits(limits: &serde_json::Value) -> Result<()> {
    let Some(obj) = limits.as_object() else {
        return Err(Error::validation("mandate limits must be a JSON object"));
    };
    for (key, val) in obj {
        let cap = match val {
            serde_json::Value::String(s) => Decimal::from_str_exact(s.trim())
                .map_err(|_| Error::validation(format!("invalid limit amount for {key}")))?,
            serde_json::Value::Number(n) => Decimal::from_str_exact(&n.to_string())
                .map_err(|_| Error::validation(format!("invalid limit amount for {key}")))?,
            _ => {
                return Err(Error::validation(format!(
                    "limit for {key} must be a positive decimal"
                )));
            }
        };
        if cap <= Decimal::ZERO {
            return Err(Error::validation(format!(
                "mandate limit for {key} must be positive"
            )));
        }
    }
    Ok(())
}

pub async fn require_initiate(
    pool: &PgPool,
    account_id: Uuid,
    principal: &str,
    currency: &str,
    amount: Decimal,
    on_date: NaiveDate,
) -> Result<()> {
    let principal = principal.trim();
    if principal.is_empty() {
        return Err(Error::validation("principal must not be empty (FR-104)"));
    }
    require_lifecycle(pool, account_id, Operation::Outbound, "account").await?;

    let controlled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mandates WHERE account_id = $1")
            .bind(account_id)
            .fetch_one(pool)
            .await?;
    if controlled == 0 {
        return Ok(());
    }

    let row = sqlx::query(
        "SELECT role, limits FROM account_mandates \
         WHERE account_id = $1 AND principal = $2 \
           AND granted_on <= $3 \
           AND (revoked_on IS NULL OR revoked_on > $3)",
    )
    .bind(account_id)
    .bind(principal)
    .bind(on_date)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Err(Error::refused(format!(
            "{principal} holds no active mandate on this account as of {on_date} (FR-104)"
        )));
    };
    let role: String = row.try_get("role")?;
    if role != "initiate" {
        return Err(Error::refused(format!(
            "{principal}'s mandate role is '{role}'; initiating requires 'initiate' (FR-104)"
        )));
    }

    // FR-104 limits: per operation, per currency. A currency absent from
    // the map is uncapped for this mandate (composition is US-502).
    let limits: serde_json::Value = row.try_get("limits")?;
    if let Some(cap) = parse_mandate_cap(&limits, currency)?
        && amount > cap
    {
        return Err(Error::refused(format!(
            "{principal}'s initiate mandate caps {currency} operations at {cap}; \
             attempted {amount} (FR-104)"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-104: mandate administration
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct GrantMandateRequest {
    pub account_id: Uuid,
    pub principal: String,
    pub role: MandateRole,
    pub limits: serde_json::Value,
    pub granted_on: NaiveDate,
    pub granted_by: String,
}

/// A mandate as staff see it.
#[derive(Debug)]
pub struct MandateView {
    pub principal: String,
    pub role: String,
    pub limits: serde_json::Value,
    pub granted_on: NaiveDate,
    pub granted_by: Option<String>,
    pub revoked_on: Option<NaiveDate>,
}

async fn audit(
    pool: &PgPool,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

/// FR-104 / FR-105: granting a mandate is itself an action within
/// authority — once an account is mandate-controlled, only an active
/// administer mandate holder may grant or revoke. The first mandate on an
/// account is the activation grant: open to the setup staff, and audited.
pub async fn grant_mandate(pool: &PgPool, req: GrantMandateRequest) -> Result<Uuid> {
    let principal = req.principal.trim();
    let granted_by = req.granted_by.trim();
    if principal.is_empty() || granted_by.is_empty() {
        return Err(Error::validation(
            "mandate principal and grantor must not be empty (FR-104)",
        ));
    }
    validate_mandate_limits(&req.limits)?;

    // M-1: lock the account row inside a transaction so concurrent mandate
    // activation requests (`existing == 0`) serialize cleanly.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(req.account_id)
            .fetch_optional(&mut *tx)
            .await?;
    match status {
        None => return Err(Error::NotFound(format!("account {}", req.account_id))),
        Some(s) => check_lifecycle(&s, Operation::Admin, "account")?,
    }

    let existing: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mandates WHERE account_id = $1")
            .bind(req.account_id)
            .fetch_one(&mut *tx)
            .await?;
    if existing == 0 && req.role == MandateRole::View {
        return Err(Error::refused(
            "the first mandate activating mandate control on an account cannot be 'view' alone \
             — that would permanently lock out administration and outflows (FR-104)",
        ));
    }
    if existing > 0 {
        let is_admin: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_mandates \
             WHERE account_id = $1 AND principal = $2 AND role = 'administer' \
               AND granted_on <= $3 \
               AND (revoked_on IS NULL OR revoked_on > $3)",
        )
        .bind(req.account_id)
        .bind(granted_by)
        .bind(req.granted_on)
        .fetch_one(&mut *tx)
        .await?;
        if is_admin == 0 {
            return Err(Error::refused(format!(
                "{granted_by} does not hold an active administer mandate on this account as of {}; \
                 only an administer mandate holder can grant mandates (FR-104)",
                req.granted_on
            )));
        }
    }

    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_mandates \
         WHERE account_id = $1 AND principal = $2 \
           AND (revoked_on IS NULL OR revoked_on > $3)",
    )
    .bind(req.account_id)
    .bind(principal)
    .bind(req.granted_on)
    .fetch_one(&mut *tx)
    .await?;
    if active > 0 {
        return Err(Error::refused(format!(
            "{principal} already holds an active mandate on this account"
        )));
    }

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_mandates (id, account_id, principal, role, limits, granted_on, granted_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(req.account_id)
    .bind(principal)
    .bind(req.role.as_str())
    .bind(&req.limits)
    .bind(req.granted_on)
    .bind(granted_by)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(granted_by)
    .bind("mandate_granted")
    .bind("account")
    .bind(req.account_id.to_string())
    .bind(serde_json::json!({
        "principal": principal,
        "role": req.role.as_str(),
        "limits": req.limits,
        "granted_on": req.granted_on.to_string(),
        "activation": existing == 0,
    }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn holds_administer(
    pool: &PgPool,
    account_id: &Uuid,
    principal: &str,
    on_date: NaiveDate,
) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_mandates \
         WHERE account_id = $1 AND principal = $2 AND role = 'administer' \
           AND granted_on <= $3 \
           AND (revoked_on IS NULL OR revoked_on > $3)",
    )
    .bind(account_id)
    .bind(principal)
    .bind(on_date)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

/// FR-105: revocation takes a date and binds the next moment of action —
/// nothing retroactive, everything audited.
pub async fn revoke_mandate(
    pool: &PgPool,
    account_id: Uuid,
    principal: &str,
    revoked_on: NaiveDate,
    revoked_by: &str,
) -> Result<()> {
    require_lifecycle(pool, account_id, Operation::Admin, "account").await?;
    if !holds_administer(pool, &account_id, revoked_by, revoked_on).await? {
        return Err(Error::refused(format!(
            "{revoked_by} does not hold an active administer mandate on this account as of \
             {revoked_on}; only an administer mandate holder can revoke mandates (FR-104)"
        )));
    }
    let res = sqlx::query(
        "UPDATE account_mandates SET revoked_on = $3 \
         WHERE account_id = $1 AND principal = $2 AND revoked_on IS NULL",
    )
    .bind(account_id)
    .bind(principal)
    .bind(revoked_on)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(Error::refused(format!(
            "{principal} holds no active mandate to revoke on this account"
        )));
    }
    audit(
        pool,
        revoked_by,
        "mandate_revoked",
        "account",
        &account_id.to_string(),
        serde_json::json!({
            "principal": principal,
            "revoked_on": revoked_on.to_string(),
        }),
    )
    .await?;
    Ok(())
}

pub async fn list_mandates(pool: &PgPool, account_id: Uuid) -> Result<Vec<MandateView>> {
    let rows = sqlx::query(
        "SELECT principal, role, limits, granted_on, granted_by, revoked_on \
         FROM account_mandates WHERE account_id = $1 ORDER BY granted_on, principal",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(MandateView {
                principal: row.try_get("principal")?,
                role: row.try_get("role")?,
                limits: row.try_get("limits")?,
                granted_on: row.try_get("granted_on")?,
                granted_by: row.try_get("granted_by")?,
                revoked_on: row.try_get("revoked_on")?,
            })
        })
        .collect()
}

/// FR-106: changing the operating instructions is an administration
/// action — lifecycle-gated, and administered once the account is
/// mandate-controlled. Never silent: every change is audited.
pub async fn set_operating_instructions(
    pool: &PgPool,
    account_id: Uuid,
    instructions: &str,
    actor: &str,
) -> Result<()> {
    if instructions != "any" && instructions != "all" {
        return Err(Error::validation(format!(
            "operating instructions must be 'any' or 'all', got '{instructions}'"
        )));
    }
    require_lifecycle(pool, account_id, Operation::Admin, "account").await?;

    let existing: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mandates WHERE account_id = $1")
            .bind(account_id)
            .fetch_one(pool)
            .await?;
    if existing > 0 && !holds_administer(pool, &account_id, actor, Utc::now().date_naive()).await? {
        return Err(Error::refused(format!(
            "{actor} does not hold an active administer mandate on this account; \
             only an administer mandate holder can change operating instructions (FR-104)"
        )));
    }

    let from: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(pool)
            .await?;
    let Some(from) = from else {
        return Err(Error::NotFound(format!("account {account_id}")));
    };
    if from == instructions {
        return Ok(());
    }
    sqlx::query("UPDATE accounts SET operating_instructions = $2 WHERE id = $1")
        .bind(account_id)
        .bind(instructions)
        .execute(pool)
        .await?;
    audit(
        pool,
        actor,
        "operating_instructions_changed",
        "account",
        &account_id.to_string(),
        serde_json::json!({ "from": from, "to": instructions }),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-106 / FR-801 / FR-802 / Q-04: the approval rail
// ---------------------------------------------------------------------------

/// A transfer submitted for a second holder's approval. The payload
/// carries everything the replay needs — submission is the moment of
/// authority, execution is the moment of irrevocability.
#[derive(Debug)]
pub struct SubmitApprovalRequest {
    pub from_account: Uuid,
    pub to_account: Uuid,
    pub money: Money,
    pub reference: Option<String>,
    pub value_date: NaiveDate,
    pub initiated_by: String,
}

/// FR-106: under 'all' operating instructions, money out is submitted to
/// the approval rail instead of moving directly. The initiator's authority
/// is checked at submission (the moment of action).
pub async fn submit_for_approval(pool: &PgPool, req: SubmitApprovalRequest) -> Result<Uuid> {
    let row = sqlx::query("SELECT status, operating_instructions FROM accounts WHERE id = $1")
        .bind(req.from_account)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("account {}", req.from_account)))?;
    let status: String = row.try_get("status")?;
    check_lifecycle(&status, Operation::Outbound, "account")?;
    let instructions: String = row.try_get("operating_instructions")?;
    if instructions != "all" {
        return Err(Error::refused(
            "this account's operating instructions do not require a second-holder approval (FR-106)",
        ));
    }
    let dest: Option<Uuid> = sqlx::query_scalar("SELECT id FROM accounts WHERE id = $1")
        .bind(req.to_account)
        .fetch_optional(pool)
        .await?;
    if dest.is_none() {
        return Err(Error::NotFound(format!("account {}", req.to_account)));
    }

    // FR-104 / FR-105: the initiator acts within authority at submission.
    require_initiate(
        pool,
        req.from_account,
        &req.initiated_by,
        req.money.currency.code(),
        req.money.amount,
        req.value_date,
    )
    .await?;

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO approval_requests (id, account_id, operation, payload, initiated_by) \
         VALUES ($1, $2, 'transfer', $3, $4)",
    )
    .bind(id)
    .bind(req.from_account)
    .bind(serde_json::json!({
        "from_account": req.from_account.to_string(),
        "to_account": req.to_account.to_string(),
        "currency": req.money.currency.code(),
        "amount": req.money.amount.to_string(),
        "reference": req.reference,
        "value_date": req.value_date.to_string(),
    }))
    .bind(&req.initiated_by)
    .execute(pool)
    .await?;
    audit(
        pool,
        &req.initiated_by,
        "approval_submitted",
        "approval_request",
        &id.to_string(),
        serde_json::json!({
            "from_account": req.from_account.to_string(),
            "to_account": req.to_account.to_string(),
            "currency": req.money.currency.code(),
            "amount": req.money.amount.to_string(),
        }),
    )
    .await?;
    Ok(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approved,
    Rejected,
}

#[derive(Debug)]
pub struct DecideApprovalRequest {
    pub request_id: Uuid,
    pub decision: Decision,
    pub decided_by: String,
    pub on_date: NaiveDate,
    pub reason: Option<String>,
}

#[derive(Debug)]
pub struct DecidedApproval {
    /// 'approved' | 'rejected'
    pub status: String,
    /// Present only when the decision executed the transfer.
    pub debit_movement_id: Option<Uuid>,
    pub credit_movement_id: Option<Uuid>,
}

/// Decide a pending approval. FR-802: the initiator can never be the
/// approver. Under mandate control the approver must hold an active
/// 'approve' role. Q-04 (our binding choice): a revocation of the
/// initiator before the point of irrevocability — movement creation —
/// voids the request; approval then executes the transfer and stamps both
/// actors onto the movements (FR-801).
pub async fn decide_approval(pool: &PgPool, req: DecideApprovalRequest) -> Result<DecidedApproval> {
    let decided_by = req.decided_by.trim();
    if decided_by.is_empty() {
        return Err(Error::validation("approver must not be empty (FR-802)"));
    }

    // M-1: serialize concurrent decisions on this approval request so
    // approve-vs-approve and approve-vs-reject races cannot interleave.
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
    let row = sqlx::query(
        "SELECT account_id, payload, initiated_by, status \
         FROM approval_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(req.request_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound(format!("approval request {}", req.request_id)))?;
    let status: String = row.try_get("status")?;
    if status != "pending" {
        return Err(Error::refused(format!(
            "this approval request is already {status}"
        )));
    }
    let account_id: Uuid = row.try_get("account_id")?;
    let initiated_by: String = row.try_get("initiated_by")?;
    let payload: serde_json::Value = row.try_get("payload")?;

    // FR-802: segregation of duties is structural.
    if decided_by == initiated_by.trim() {
        return Err(Error::refused(
            "the initiator cannot approve their own request — segregation of duties (FR-802)",
        ));
    }

    let acct_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR SHARE")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?;
    match acct_status {
        None => return Err(Error::NotFound(format!("account {account_id}"))),
        Some(s) => check_lifecycle(&s, Operation::Outbound, "account")?,
    }

    let controlled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mandates WHERE account_id = $1")
            .bind(account_id)
            .fetch_one(&mut *tx)
            .await?;
    if controlled > 0 {
        let approver_row = sqlx::query(
            "SELECT role, limits FROM account_mandates \
             WHERE account_id = $1 AND principal = $2 AND granted_on <= $3 \
               AND (revoked_on IS NULL OR revoked_on > $3)",
        )
        .bind(account_id)
        .bind(decided_by)
        .bind(req.on_date)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(arow) = approver_row else {
            return Err(Error::refused(format!(
                "{decided_by} holds no active mandate on this account as of {} (FR-104)",
                req.on_date
            )));
        };
        let approver_role: String = arow.try_get("role")?;
        if approver_role != "approve" {
            return Err(Error::refused(format!(
                "{decided_by}'s mandate role is '{approver_role}'; approving requires 'approve' (FR-104)"
            )));
        }
        if req.decision == Decision::Approved {
            let limits: serde_json::Value = arow.try_get("limits")?;
            if let (Some(ccy), Some(amt_str)) =
                (payload["currency"].as_str(), payload["amount"].as_str())
                && let Ok(amt) = Decimal::from_str_exact(amt_str)
                && let Some(cap) = parse_mandate_cap(&limits, ccy)?
                && amt > cap
            {
                return Err(Error::refused(format!(
                    "{decided_by}'s approve mandate caps {ccy} approvals at {cap}; \
                     attempted {amt} (FR-104)"
                )));
            }
        }

        // Q-04: a revocation of the initiator's 'initiate' authority before the
        // point of irrevocability voids the request.
        let initiator_active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_mandates \
             WHERE account_id = $1 AND principal = $2 AND role = 'initiate' \
               AND granted_on <= $3 AND (revoked_on IS NULL OR revoked_on > $3)",
        )
        .bind(account_id)
        .bind(initiated_by.trim())
        .bind(req.on_date)
        .fetch_one(&mut *tx)
        .await?;
        if initiator_active == 0 {
            sqlx::query(
                "UPDATE approval_requests \
                 SET status = 'cancelled', decided_by = $2, decided_at = now(), \
                     reason = $3 \
                 WHERE id = $1 AND status = 'pending'",
            )
            .bind(req.request_id)
            .bind(&req.decided_by)
            .bind(
                "the initiator's authority was revoked before the point of irrevocability (FR-105)",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&req.decided_by)
            .bind("approval_cancelled")
            .bind("approval_request")
            .bind(req.request_id.to_string())
            .bind(serde_json::json!({ "initiated_by": initiated_by }))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Err(Error::refused(
                "the initiator's authority was revoked before the point of \
                 irrevocability — the request is void (FR-105)",
            ));
        }
    }

    match req.decision {
        Decision::Approved => {
            let field = |name: &str| -> Result<String> {
                payload[name].as_str().map(str::to_owned).ok_or_else(|| {
                    Error::validation(format!("stored approval payload is malformed: {name}"))
                })
            };
            let tr = transfers::TransferRequest {
                from_account: Uuid::parse_str(&field("from_account")?)
                    .map_err(|e| Error::validation(format!("payload: {e}")))?,
                to_account: Uuid::parse_str(&field("to_account")?)
                    .map_err(|e| Error::validation(format!("payload: {e}")))?,
                money: Money::new(
                    Decimal::from_str_exact(&field("amount")?)
                        .map_err(|e| Error::validation(format!("payload: {e}")))?,
                    field("currency")?.parse::<Currency>()?,
                )?,
                reference: payload["reference"].as_str().map(str::to_owned),
                idempotency_key: format!("approval-{}", req.request_id),
                value_date: NaiveDate::parse_from_str(&field("value_date")?, "%Y-%m-%d")
                    .map_err(|e| Error::validation(format!("payload: {e}")))?,
                actor: initiated_by.clone(),
            };
            // Execution at the point of approval — the movement is the
            // point of irrevocability. Both actors are stamped (FR-801).
            let res = transfers::transfer_inner(pool, tr, Some(&req.decided_by)).await?;
            sqlx::query(
                "UPDATE approval_requests \
                 SET status = 'approved', decided_by = $2, decided_at = now(), reason = $3 \
                 WHERE id = $1 AND status = 'pending'",
            )
            .bind(req.request_id)
            .bind(&req.decided_by)
            .bind(req.reason.as_deref())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&req.decided_by)
            .bind("approval_decided")
            .bind("approval_request")
            .bind(req.request_id.to_string())
            .bind(serde_json::json!({
                "decision": "approved",
                "initiated_by": initiated_by,
                "debit_movement_id": res.debit_movement_id.to_string(),
                "credit_movement_id": res.credit_movement_id.to_string(),
            }))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(DecidedApproval {
                status: "approved".into(),
                debit_movement_id: Some(res.debit_movement_id),
                credit_movement_id: Some(res.credit_movement_id),
            })
        }
        Decision::Rejected => {
            sqlx::query(
                "UPDATE approval_requests \
                 SET status = 'rejected', decided_by = $2, decided_at = now(), reason = $3 \
                 WHERE id = $1 AND status = 'pending'",
            )
            .bind(req.request_id)
            .bind(&req.decided_by)
            .bind(req.reason.as_deref())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&req.decided_by)
            .bind("approval_decided")
            .bind("approval_request")
            .bind(req.request_id.to_string())
            .bind(serde_json::json!({ "decision": "rejected", "initiated_by": initiated_by }))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(DecidedApproval {
                status: "rejected".into(),
                debit_movement_id: None,
                credit_movement_id: None,
            })
        }
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn verify_fr107_lifecycle_matrix_is_fail_closed() {
        let state = match kani::any::<u8>() % 5 {
            0 => "open",
            1 => "frozen",
            2 => "dormant",
            3 => "closed",
            _ => "unknown",
        };
        let op = match kani::any::<u8>() % 3 {
            0 => Operation::Inbound,
            1 => Operation::Outbound,
            _ => Operation::Admin,
        };
        let res = check_lifecycle(state, op, "test");
        match (state, op) {
            ("open", _) => assert!(res.is_ok()),
            ("dormant", Operation::Inbound) => assert!(res.is_ok()),
            _ => assert!(res.is_err()),
        }
    }
}
