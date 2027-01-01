//! Internal transfers (US-003, US-301, Epic 0/3).
//!
//! Realises: FR-505 (atomic debit+credit, one transaction), FR-503
//! (internal finality immediate — both legs cleared at submission, no
//! scheme involved), FR-510 (reference on both sides), FR-411 (idempotency
//! key: a resubmission returns the original outcome, moves no money twice),
//! FR-501/FR-502/DR-02 (ownership classification: same_owner / related_party
//! / third_party — missing evidence fails closed to third-party
//! *treatment*, never to refusal), FR-506 (third-party transfers carry the
//! fraud expectations of external payments: screening applies), FR-513
//! (refusals explain without disclosing counterparty data), FR-514 (stale
//! evidence degrades to third-party), FR-107 (closed accounts refuse
//! operations), FR-901 (audit).

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::{Currency, Money};
use crate::service::authority;
use crate::service::balance;
use crate::service::deposits;
use crate::service::limits;
use crate::service::outbox;
use crate::service::payments;
use crate::service::tenancy;

/// FR-509: the reversal condition, stated with the transfer itself —
/// before the customer relies on it, not after something goes wrong.
pub const REVERSAL_POLICY: &str = "This transfer can be reversed only while the receiving account still holds \
     the funds — once the money is no longer recoverable there, reversal is not \
     possible.";

#[derive(Debug)]
pub struct TransferRequest {
    pub from_account: Uuid,
    pub to_account: Uuid,
    pub money: Money,
    pub reference: Option<String>,
    /// FR-411: a resubmission with the same key returns the original
    /// outcome and moves no money twice.
    pub idempotency_key: String,
    pub value_date: chrono::NaiveDate,
    pub actor: String,
}

#[derive(Debug)]
pub struct TransferResult {
    pub debit_movement_id: Uuid,
    pub credit_movement_id: Uuid,
    /// True when this call was a resubmission returning the original outcome.
    pub duplicated: bool,
    /// FR-509: the reversal condition, stated with the confirmation —
    /// reversal is only possible while the funds are recoverable.
    pub reversal_policy: String,
}

/// FR-411 / TR-14: look up a previously executed command by its
/// tenant-scoped idempotency key.
async fn find_original<'e, E>(
    pool: E,
    tenant_key: &str,
    key: &str,
    expected_hash: &str,
) -> Result<Option<TransferResult>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row = sqlx::query(
        "SELECT kind, result FROM operations WHERE tenant_key = $1 AND idempotency_key = $2",
    )
    .bind(tenant_key)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let kind: String = row.try_get("kind")?;
    if kind != "transfer" {
        return Err(Error::refused(
            "this idempotency key was used for a different operation kind (TR-14)",
        ));
    }
    let result: serde_json::Value = row.try_get("result")?;
    if let Some(stored_hash) = result["request_hash"].as_str()
        && stored_hash != expected_hash
    {
        return Err(Error::refused(
            "this idempotency key was used with a different transfer payload (TR-14)",
        ));
    }
    let parse = |field: &str| {
        result[field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| {
                Error::validation(format!("stored transfer result is malformed: {field}"))
            })
    };
    Ok(Some(TransferResult {
        debit_movement_id: parse("debit_movement_id")?,
        credit_movement_id: parse("credit_movement_id")?,
        duplicated: true,
        reversal_policy: REVERSAL_POLICY.to_string(),
    }))
}

/// Account status check (FR-107): only open accounts participate.
async fn require_open(pool: &PgPool, account: Uuid, label: &str) -> Result<()> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_optional(pool)
        .await?;
    match status {
        None => Err(Error::NotFound(format!("{} account {}", label, account))),
        Some(s) if s != "open" => Err(Error::refused(format!(
            "{label} account is {s}; transfers require open accounts"
        ))),
        Some(_) => Ok(()),
    }
}

/// FR-502 / DR-02: the ownership classification of a transfer between two
/// accounts. It is an evidence standard, not a data field: same-owner needs
/// a shared evidenced owner; related-party needs registry-corroborated,
/// timestamped, versioned evidence that is still current; everything else
/// fails closed to third-party (FR-502). FR-514: stale evidence degrades to
/// third-party rather than persisting a stale exemption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipClass {
    SameOwner,
    RelatedParty,
    ThirdParty,
}

impl OwnershipClass {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnershipClass::SameOwner => "same_owner",
            OwnershipClass::RelatedParty => "related_party",
            OwnershipClass::ThirdParty => "third_party",
        }
    }
}

/// Classify the ownership relationship between two accounts, FR-502/DR-02
/// and FR-514.
pub(crate) async fn classify_ownership(
    pool: &PgPool,
    from: Uuid,
    to: Uuid,
    now: DateTime<Utc>,
) -> Result<OwnershipClass> {
    // 1. A shared, evidenced owner on either account → same-owner.
    let shared: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT a.party_id)::bigint \
         FROM account_owners a JOIN account_owners b \
           ON a.party_id = b.party_id \
         WHERE a.account_id = $1 AND b.account_id = $2",
    )
    .bind(from)
    .bind(to)
    .fetch_one(pool)
    .await?;
    if shared > 0 {
        return Ok(OwnershipClass::SameOwner);
    }

    // 2. Registry-corroborated evidence, in either direction. FR-502:
    //    timestamped and versioned — the *latest* version decides, so a
    //    superseded-but-valid older row cannot rescue expired newer
    //    evidence (FR-514).
    let row = sqlx::query(
        "SELECT valid_until FROM ownership_relationships \
         WHERE (from_account = $1 AND to_account = $2) \
            OR (from_account = $2 AND to_account = $1) \
         ORDER BY version DESC LIMIT 1",
    )
    .bind(from)
    .bind(to)
    .fetch_optional(pool)
    .await?;
    if let Some(row) = row {
        let valid_until: Option<DateTime<Utc>> = row.try_get("valid_until")?;
        if valid_until.is_none_or(|until| until > now) {
            return Ok(OwnershipClass::RelatedParty);
        }
    }

    // 3. Fail closed: no evidence → third-party treatment, not refusal.
    Ok(OwnershipClass::ThirdParty)
}

#[tracing::instrument(skip(pool, req), fields(from_account = %req.from_account, to_account = %req.to_account, idempotency_key = %req.idempotency_key))]
pub async fn transfer(pool: &PgPool, req: TransferRequest) -> Result<TransferResult> {
    // FR-411 / TR-14: a duplicate resubmission within the tenant returns
    // the original outcome — a committed command is past the point of
    // irrevocability (FR-105), so the replay never re-asks authority.
    // H-4 / TR-14: compute deterministic request hash so reusing an
    // idempotency key for a different account/kind/payload is refused.
    let request_hash = format!(
        "transfer|{}|{}|{}|{}|{}",
        req.from_account,
        req.to_account,
        req.money.currency.code(),
        req.money.amount.normalize(),
        req.reference.as_deref().unwrap_or("")
    );
    let tenant = tenancy::require_active_account_tenant(pool, req.from_account).await?;
    if let Some(original) =
        find_original(pool, &tenant, &req.idempotency_key, &request_hash).await?
    {
        return Ok(original);
    }

    // FR-106: joint-account operating instructions are enforced on every
    // movement — under 'all', money out moves only through the approval
    // rail.
    let instructions: Option<String> =
        sqlx::query_scalar("SELECT operating_instructions FROM accounts WHERE id = $1")
            .bind(req.from_account)
            .fetch_optional(pool)
            .await?;
    match instructions.as_deref() {
        None => {
            return Err(Error::NotFound(format!(
                "source account {}",
                req.from_account
            )));
        }
        Some("all") => {
            return Err(Error::refused(
                "joint-account operating instructions 'all' require a second holder's \
                 approval — submit the transfer through the approval workflow (FR-106)",
            ));
        }
        Some(_) => {}
    }

    // FR-104 / FR-105: authority at the moment of action.
    authority::require_initiate(
        pool,
        req.from_account,
        &req.actor,
        req.money.currency.code(),
        req.money.amount,
        req.value_date,
    )
    .await?;

    // FR-803 / FR-804: customer-level limits — aggregated across
    // currencies, accounts and channels; an internal leg (same legal
    // owner) consumes nothing.
    limits::check_transfer_outflow(
        pool,
        req.from_account,
        req.to_account,
        req.money.currency,
        req.money.amount,
        req.value_date,
    )
    .await?;

    transfer_inner(pool, req, None).await
}

/// The execution itself — shared by the direct path and the approval rail's
/// replay. `approved_by` is stamped onto both legs when an approval
/// executed the transfer (FR-801).
pub(crate) async fn transfer_inner(
    pool: &PgPool,
    req: TransferRequest,
    approved_by: Option<&str>,
) -> Result<TransferResult> {
    // FR-411 / TR-14: a duplicate resubmission within the tenant returns
    // the original outcome — the approval rail's replay takes the same
    // rail as the direct path.
    // H-4 / TR-14: deterministic request hash binding replay to payload.
    let request_hash = format!(
        "transfer|{}|{}|{}|{}|{}",
        req.from_account,
        req.to_account,
        req.money.currency.code(),
        req.money.amount.normalize(),
        req.reference.as_deref().unwrap_or("")
    );
    let tenant = tenancy::require_active_account_tenant(pool, req.from_account).await?;
    if let Some(original) =
        find_original(pool, &tenant, &req.idempotency_key, &request_hash).await?
    {
        return Ok(original);
    }

    if req.from_account == req.to_account {
        return Err(Error::validation(
            "the source and destination accounts must differ",
        ));
    }

    require_open(pool, req.from_account, "source").await?;
    require_open(pool, req.to_account, "destination").await?;

    // WS 2.4 / TR-17: a transfer never crosses tenant boundaries — the
    // accounts' products place them in their tenants.
    let dest_tenant = tenancy::require_active_account_tenant(pool, req.to_account).await?;
    if dest_tenant != tenant {
        return Err(Error::refused(format!(
            "a transfer cannot cross tenants ({tenant} → {dest_tenant}) — the \
             source and destination accounts live in different tenants (TR-17)"
        )));
    }

    // WS 2.4 / FR-204: money never lands where it is not offered — the
    // destination product must offer the currency.
    let dest_eligible: Vec<String> = sqlx::query_scalar(
        "SELECT p.eligible_currencies FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(req.to_account)
    .fetch_one(pool)
    .await?;
    if !dest_eligible.iter().any(|c| c == req.money.currency.code()) {
        return Err(Error::refused(format!(
            "{} is not offered by the destination account's product; accepted \
             currencies: {}",
            req.money.currency,
            dest_eligible.join(", ")
        )));
    }

    // FR-501 / FR-502 / DR-02 / FR-514: classify; missing or stale evidence
    // fails closed to third-party treatment.
    let ownership = classify_ownership(pool, req.from_account, req.to_account, Utc::now()).await?;

    // FR-506: third-party internal transfers carry the fraud expectations
    // of external payments (adjusted for reduced settlement risk) — the
    // destination account is screened before release. FR-513: the refusal
    // is attributable but never discloses counterparty data.
    if ownership == OwnershipClass::ThirdParty {
        payments::check_screening(pool, req.from_account, None, req.money.currency.code()).await?;
        payments::check_screening(pool, req.to_account, None, req.money.currency.code()).await?;
    }

    // FR-505 / availability: the debit is checked against *available*
    // balance (held and pending money is not spendable) and refused before
    // commitment — no partial state is ever created.
    let view = deposits::balance_view(pool, req.from_account, req.money.currency).await?;
    if req.money.amount > view.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            req.money.currency, view.available, req.money.amount
        )));
    }

    // WS 2.3: resolve the limit customer before the transaction opens —
    // the owner lock and the authoritative re-check run inside it, on the
    // transaction's own connection.
    let outflow_customer = limits::legal_owner(pool, req.from_account).await?;

    let debit_id = Uuid::now_v7();
    let credit_id = Uuid::now_v7();

    let mut tx = crate::db::begin_tenant_tx(pool, &tenant).await?;

    // WS / R1: serialize concurrent commands sharing one idempotency key
    // before touching balances. The loser replays the stored outcome
    // instead of racing to a unique-key 23505 at commit.
    tenancy::lock_idempotency_key(&mut *tx, &tenant, &req.idempotency_key).await?;
    if let Some(original) =
        find_original(&mut *tx, &tenant, &req.idempotency_key, &request_hash).await?
    {
        tx.rollback().await?;
        return Ok(original);
    }

    // WS 2.3 / M-1: lock the source and destination accounts FOR SHARE in
    // deterministic UUID order and re-verify lifecycle & operating instructions
    // inside the transaction so a concurrent freeze/closure cannot race past
    // the pool-level checks above.
    let (first_lock, second_lock) = if req.from_account <= req.to_account {
        (req.from_account, req.to_account)
    } else {
        (req.to_account, req.from_account)
    };
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR SHARE")
        .bind(first_lock)
        .fetch_optional(&mut *tx)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR SHARE")
        .bind(second_lock)
        .fetch_optional(&mut *tx)
        .await?;
    let from_status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.from_account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("source account {}", req.from_account)))?;
    if from_status != "open" {
        return Err(Error::refused(format!(
            "source account is {from_status}; transfers require open accounts"
        )));
    }
    let to_status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.to_account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("destination account {}", req.to_account)))?;
    if to_status != "open" {
        return Err(Error::refused(format!(
            "destination account is {to_status}; transfers require open accounts"
        )));
    }

    // WS 2.3 / FR-505: the availability check above is a fast path — it is
    // authoritative only under the row lock. Concurrent debits on the same
    // balance serialise on it, and each loser re-reads the committed figure
    // before deciding (refused before commitment, no partial state ever
    // created). Single balance row per transfer; owner-scoped multi-row
    // locks arrive with the limits work, ordered by (account_id, currency)
    // so deadlocks stay impossible.
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(req.from_account)
    .bind(req.money.currency.code())
    .fetch_optional(&mut *tx)
    .await?;
    let figs =
        balance::compute_balance_snapshot(&mut *tx, req.from_account, req.money.currency, None)
            .await?;
    if req.money.amount > figs.available {
        return Err(Error::refused(format!(
            "insufficient available balance in {}: available {}, requested {}",
            req.money.currency, figs.available, req.money.amount
        )));
    }

    // WS 2.3 / FR-803: owner-scoped serialisation — concurrent outflows
    // for the same customer re-read committed daily_out usage instead of
    // racing on it; the pool-level check in transfer() is the fast path.
    // Lock order is the balance row, then the owner rows — consistently
    // ordered, so deadlocks stay impossible.
    if outflow_customer.is_some() {
        limits::recheck_transfer_outflow(
            &mut tx,
            req.from_account,
            req.to_account,
            req.money.currency,
            req.money.amount,
            req.value_date,
        )
        .await?;
    }

    // WS 2.4 / DR-04: the landing balance exists before the credit lands —
    // auto-created when the destination is eligible but the row is missing.
    sqlx::query(
        "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
         VALUES ($1, $2, 'auto_created', $3, $4) \
         ON CONFLICT (account_id, currency) DO NOTHING",
    )
    .bind(req.to_account)
    .bind(req.money.currency.code())
    .bind(req.value_date)
    .bind(crate::service::accounts::market_marker(req.money.currency))
    .execute(&mut *tx)
    .await?;

    // FR-505: one commercial intent is one atomic transaction — both legs
    // commit together or not at all. FR-503: internal finality is immediate;
    // both legs are cleared at submission, no scheme in the path.
    let (debit_seq, debit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        debit_id,
        req.from_account,
        req.money.currency.code(),
        req.money.amount,
        "debit",
        req.value_date,
        req.value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, reference, counterpart_movement_id, \
         ownership_class, initiated_by, approved_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(debit_id)
    .bind(req.from_account)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&req.reference)
    .bind(credit_id)
    .bind(ownership.as_str())
    .bind(&req.actor)
    .bind(approved_by)
    .bind(debit_seq)
    .bind(debit_mac)
    .execute(&mut *tx)
    .await?;

    let (credit_seq, credit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        credit_id,
        req.to_account,
        req.money.currency.code(),
        req.money.amount,
        "credit",
        req.value_date,
        req.value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, reference, counterpart_movement_id, \
         ownership_class, initiated_by, approved_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(credit_id)
    .bind(req.to_account)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&req.reference)
    .bind(debit_id)
    .bind(ownership.as_str())
    .bind(&req.actor)
    .bind(approved_by)
    .bind(credit_seq)
    .bind(credit_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): both legs ride the event stream in this one
    // transaction — the downstream GL derives its postings per account,
    // in seq order, linked to each other.
    outbox::record(
        &mut *tx,
        debit_id,
        "transfer",
        serde_json::json!({"counterpart_movement_id": credit_id}),
    )
    .await?;
    outbox::record(
        &mut *tx,
        credit_id,
        "transfer",
        serde_json::json!({"counterpart_movement_id": debit_id}),
    )
    .await?;

    // FR-411 / TR-14: record the outcome against the tenant-scoped
    // idempotency key, in the same transaction — a committed transfer can
    // never be replayed.
    tenancy::record_operation(
        &mut *tx,
        &tenant,
        &req.idempotency_key,
        "transfer",
        serde_json::json!({
            "debit_movement_id": debit_id.to_string(),
            "credit_movement_id": credit_id.to_string(),
            "from_account": req.from_account.to_string(),
            "request_hash": request_hash,
        }),
    )
    .await?;

    // FR-901: who moved money, what, when.
    crate::service::audit::record(
        &mut *tx,
        &req.actor,
        "transfer_executed",
        "movement",
        &debit_id.to_string(),
        Some(req.from_account),
        Some(&tenant),
        serde_json::json!({
            "from_account": req.from_account.to_string(),
            "to_account": req.to_account.to_string(),
            "currency": req.money.currency.code(),
            "amount": req.money.amount.to_string(),
            "reference": req.reference,
            "value_date": req.value_date.to_string(),
            "ownership_class": ownership.as_str(),
            "approved_by": approved_by,
        }),
        None,
    )
    .await?;

    tx.commit().await?;

    Ok(TransferResult {
        debit_movement_id: debit_id,
        credit_movement_id: credit_id,
        duplicated: false,
        reversal_policy: REVERSAL_POLICY.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Transfer reversal (US-302, FR-509)
// ---------------------------------------------------------------------------

pub struct ReverseTransferRequest {
    /// The source leg (debit movement) of the original transfer.
    pub original_debit_movement_id: Uuid,
    pub reason: String,
    pub value_date: chrono::NaiveDate,
    pub actor: String,
}

#[derive(Debug)]
pub struct ReversalResult {
    pub reversal_debit_id: Uuid,
    pub reversal_credit_id: Uuid,
    pub amount: Decimal,
}

pub async fn reverse_transfer(
    pool: &PgPool,
    req: ReverseTransferRequest,
) -> Result<ReversalResult> {
    if req.reason.trim().is_empty() {
        return Err(Error::validation(
            "a reversal must carry a plain-language reason",
        ));
    }

    // The original source leg (the transfer's debit).
    let row = sqlx::query(
        "SELECT account_id, currency, amount, direction, channel, counterpart_movement_id, \
         ownership_class, reference FROM movements WHERE id = $1",
    )
    .bind(req.original_debit_movement_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("movement {}", req.original_debit_movement_id)))?;

    let direction: String = row.try_get("direction")?;
    let channel: Option<String> = row.try_get("channel")?;
    let ownership: Option<String> = row.try_get("ownership_class")?;
    if direction != "debit" || ownership.is_none() {
        return Err(Error::refused(
            "only the source leg of a transfer can be reversed; \
             this movement is not a transfer",
        ));
    }
    if channel.as_deref() == Some("transfer-reversal") {
        return Err(Error::refused(
            "a transfer-reversal movement cannot itself be reversed",
        ));
    }
    let counterpart: Uuid = row
        .try_get::<Option<Uuid>, _>("counterpart_movement_id")?
        .ok_or_else(|| Error::validation("movement has no counterpart leg"))?;
    let source_account: Uuid = row.try_get("account_id")?;
    let currency = Currency::parse(&row.try_get::<String, _>("currency")?)?;
    let amount: Decimal = row.try_get("amount")?;
    let reference: Option<String> = row.try_get("reference")?;

    // The destination leg.
    let dest_row = sqlx::query("SELECT account_id FROM movements WHERE id = $1")
        .bind(counterpart)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("counterpart movement {counterpart}")))?;
    let dest_account: Uuid = dest_row.try_get("account_id")?;

    // FR-509: reversal only where the funds are recoverable — the
    // destination must still hold them. The lens that matters is
    // availability: booked money that is reserved (e.g. by a payment
    // hold) cannot be reversed without taking availability below zero
    // (WS 2.2).
    let view = deposits::balance_view(pool, dest_account, currency).await?;
    if view.available < amount {
        return Err(Error::refused(format!(
            "the transfer is no longer recoverable: the destination account holds \
             {} {} available, less than the {} {} transferred — reversing would take \
             availability below zero",
            view.available, currency, amount, currency
        )));
    }

    let rev_debit = Uuid::now_v7();
    let rev_credit = Uuid::now_v7();
    let mut tx = crate::db::begin_scoped_tx(pool).await?;

    // Global lock order: lock balances sorted by account_id ASC, then original movement.
    let (first_acct, second_acct) = if dest_account <= source_account {
        (dest_account, source_account)
    } else {
        (source_account, dest_account)
    };
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
    )
    .bind(first_acct)
    .bind(currency.code())
    .fetch_optional(&mut *tx)
    .await?;
    if second_acct != first_acct {
        sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM balances WHERE account_id = $1 AND currency = $2 FOR UPDATE",
        )
        .bind(second_acct)
        .bind(currency.code())
        .fetch_optional(&mut *tx)
        .await?;
    }

    // Authoritative recoverability check under the destination balance lock (FR-509).
    let figs = balance::compute_balance_snapshot(&mut *tx, dest_account, currency, None).await?;
    if figs.available < amount {
        return Err(Error::refused(format!(
            "the transfer is no longer recoverable: the destination account holds \
             {} {} available, less than the {} {} transferred — reversing would take \
             availability below zero",
            figs.available, currency, amount, currency
        )));
    }

    // WS 2.2: lock the original leg — concurrent reversals serialise on the
    // row lock — then read the state off the reversal record: the audit row
    // (entity = the original debit leg) is what "was reversed" means.
    sqlx::query("SELECT id FROM movements WHERE id = $1 FOR UPDATE")
        .bind(req.original_debit_movement_id)
        .fetch_one(&mut *tx)
        .await?;
    let reversed_before: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM audit_log \
         WHERE action = 'transfer_reversed' AND entity_id = $1",
    )
    .bind(req.original_debit_movement_id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    if reversed_before > 0 {
        return Err(Error::refused("this transfer has already been reversed"));
    }

    // The mirror of the original: debit the destination, credit the source.
    let (rev_debit_seq, rev_debit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        rev_debit,
        dest_account,
        currency.code(),
        amount,
        "debit",
        req.value_date,
        req.value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         counterpart_movement_id, ownership_class, initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', 'transfer-reversal', $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(rev_debit)
    .bind(dest_account)
    .bind(currency.code())
    .bind(amount)
    .bind(req.value_date)
    .bind(req.reason.trim())
    .bind(&reference)
    .bind(rev_credit)
    .bind(&ownership)
    .bind(&req.actor)
    .bind(rev_debit_seq)
    .bind(rev_debit_mac)
    .execute(&mut *tx)
    .await?;

    let (rev_credit_seq, rev_credit_mac) = crate::service::integrity::allocate_and_sign(
        &mut tx,
        rev_credit,
        source_account,
        currency.code(),
        amount,
        "credit",
        req.value_date,
        req.value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, reason, reference, \
         counterpart_movement_id, ownership_class, initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', 'transfer-reversal', $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(rev_credit)
    .bind(source_account)
    .bind(currency.code())
    .bind(amount)
    .bind(req.value_date)
    .bind(req.reason.trim())
    .bind(&reference)
    .bind(rev_debit)
    .bind(&ownership)
    .bind(&req.actor)
    .bind(rev_credit_seq)
    .bind(rev_credit_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the reversal legs ride the stream too — the GL
    // unwinds its postings from the same transaction.
    outbox::record(
        &mut *tx,
        rev_debit,
        "transfer-reversal",
        serde_json::json!({"counterpart_movement_id": rev_credit}),
    )
    .await?;
    outbox::record(
        &mut *tx,
        rev_credit,
        "transfer-reversal",
        serde_json::json!({"counterpart_movement_id": rev_debit}),
    )
    .await?;

    // FR-901: who reversed, what, when, why.
    crate::service::audit::record(
        &mut *tx,
        &req.actor,
        "transfer_reversed",
        "movement",
        &req.original_debit_movement_id.to_string(),
        Some(source_account),
        None,
        serde_json::json!({
            "reversal_debit_id": rev_debit.to_string(),
            "reversal_credit_id": rev_credit.to_string(),
            "amount": amount.to_string(),
        }),
        Some(req.reason.trim()),
    )
    .await?;

    tx.commit().await?;

    Ok(ReversalResult {
        reversal_debit_id: rev_debit,
        reversal_credit_id: rev_credit,
        amount,
    })
}
