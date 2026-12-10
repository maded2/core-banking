//! Internal transfers (US-003, Epic 0).
//!
//! Realises: FR-505 (atomic debit+credit, one transaction), FR-503
//! (internal finality immediate — both legs cleared at submission, no
//! scheme involved), FR-510 (reference on both sides), FR-411 (idempotency
//! key: a resubmission returns the original outcome, moves no money twice),
//! FR-502/DR-02 (ownership is evidence — no shared evidenced owner fails
//! closed), FR-107 (closed accounts refuse operations), FR-901 (audit).

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::money::Money;
use crate::service::deposits;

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
}

/// FR-411: look up a previously executed command by its idempotency key.
async fn find_original(pool: &PgPool, key: &str) -> Result<Option<TransferResult>> {
    let row = sqlx::query("SELECT result FROM operations WHERE idempotency_key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let result: serde_json::Value = row.try_get("result")?;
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
    }))
}

/// Account status check (FR-107): only open accounts participate.
async fn require_open(pool: &PgPool, account: Uuid, label: &str) -> Result<()> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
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

/// FR-502 / DR-02: ownership is an evidence standard, not a data field.
/// An own-account transfer requires at least one party evidenced as owner
/// of *both* accounts. Where that is not evidenced the transfer fails
/// closed — it is never treated as own-account by default.
async fn require_shared_owner(pool: &PgPool, from: Uuid, to: Uuid) -> Result<()> {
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
    if shared == 0 {
        return Err(Error::refused(
            "no shared, evidenced owner between the two accounts; \
             the transfer fails closed and would be treated as a third-party \
             transfer, which this operation does not support",
        ));
    }
    Ok(())
}

pub async fn transfer(pool: &PgPool, req: TransferRequest) -> Result<TransferResult> {
    // FR-411: duplicate resubmission returns the original outcome.
    if let Some(original) = find_original(pool, &req.idempotency_key).await? {
        return Ok(original);
    }

    require_open(pool, req.from_account, "source").await?;
    require_open(pool, req.to_account, "destination").await?;
    require_shared_owner(pool, req.from_account, req.to_account).await?;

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

    let debit_id = Uuid::now_v7();
    let credit_id = Uuid::now_v7();

    let mut tx = pool.begin().await?;

    // FR-505: one commercial intent is one atomic transaction — both legs
    // commit together or not at all. FR-503: internal finality is immediate;
    // both legs are cleared at submission, no scheme in the path.
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, reference, counterpart_movement_id) \
         VALUES ($1, $2, $3, $4, 'debit', $5, $5, 'cleared', $6, $7)",
    )
    .bind(debit_id)
    .bind(req.from_account)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&req.reference)
    .bind(credit_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, reference, counterpart_movement_id) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', $6, $7)",
    )
    .bind(credit_id)
    .bind(req.to_account)
    .bind(req.money.currency.code())
    .bind(req.money.amount)
    .bind(req.value_date)
    .bind(&req.reference)
    .bind(debit_id)
    .execute(&mut *tx)
    .await?;

    // FR-411: record the outcome against the idempotency key, in the same
    // transaction — a committed transfer can never be replayed.
    sqlx::query(
        "INSERT INTO operations (idempotency_key, kind, result) \
         VALUES ($1, 'transfer', $2)",
    )
    .bind(&req.idempotency_key)
    .bind(serde_json::json!({
        "debit_movement_id": debit_id.to_string(),
        "credit_movement_id": credit_id.to_string(),
    }))
    .execute(&mut *tx)
    .await?;

    // FR-901: who moved money, what, when.
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, 'transfer_executed', 'movement', $2, $3)",
    )
    .bind(&req.actor)
    .bind(debit_id.to_string())
    .bind(serde_json::json!({
        "from_account": req.from_account.to_string(),
        "to_account": req.to_account.to_string(),
        "currency": req.money.currency.code(),
        "amount": req.money.amount.to_string(),
        "reference": req.reference,
        "value_date": req.value_date.to_string(),
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(TransferResult {
        debit_movement_id: debit_id,
        credit_movement_id: credit_id,
        duplicated: false,
    })
}
