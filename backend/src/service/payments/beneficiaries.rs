use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::Result;
use crate::money::Currency;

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
    let mut tx = crate::db::begin_scoped_tx(pool).await?;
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
    // L-2: validate currency code and ensure the account belongs to an active
    // tenant and is open before registering a beneficiary.
    Currency::parse(&req.currency)?;
    crate::service::tenancy::require_active_account_tenant(&mut *exec, req.account_id).await?;
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(req.account_id)
        .fetch_optional(&mut *exec)
        .await?;
    match status.as_deref() {
        Some("open") => {}
        Some(other) => {
            return Err(crate::error::Error::refused(format!(
                "account is {other}; beneficiaries can only be added to open accounts"
            )));
        }
        None => {
            return Err(crate::error::Error::NotFound(format!(
                "account {}",
                req.account_id
            )));
        }
    }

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
