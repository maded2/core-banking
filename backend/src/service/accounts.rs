//! Account opening (US-001, Epic 0).
//!
//! Realises: FR-102 (one type), FR-103 (ownership), FR-109 (terms snapshot),
//! FR-204 (eligibility closed by default), FR-901 (opening is audited),
//! FR-1003 (identifier issuance, initial funding or zero-balance opening).

use chrono::NaiveDate;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::model::{Account, AccountStatus, OwnerRole};
use crate::money::{Currency, Money};
use crate::service::outbox;

pub struct OpenAccountRequest {
    pub product_code: String,
    pub legal_owner: Uuid,
    pub beneficial_owners: Vec<Uuid>,
    pub initial_funding: Option<Money>,
    pub opened_on: NaiveDate,
    pub actor: String,
}

#[derive(Debug)]
pub struct OpenedAccount {
    pub account: Account,
    pub identifier: String,
    #[allow(dead_code)]
    pub owners: Vec<(Uuid, OwnerRole)>,
}

/// FR-201b: receiving details state that inbound payments are credited in
/// the currency of the payment, and which currencies are accepted.
#[derive(Debug)]
pub struct ReceivingDetails {
    pub account_id: Uuid,
    pub identifier: String,
    pub accepted_currencies: Vec<Currency>,
    pub statement: String,
}

pub async fn receiving_details(pool: &PgPool, account_id: Uuid) -> Result<ReceivingDetails> {
    let row = sqlx::query(
        "SELECT a.identifier, p.eligible_currencies \
         FROM accounts a JOIN products p ON p.id = a.product_id \
         WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {account_id}")))?;

    let identifier: String = row.try_get("identifier")?;
    let eligible: Vec<String> = row.try_get("eligible_currencies")?;
    let currencies: Vec<Currency> = eligible
        .iter()
        .map(|c| Currency::parse(c))
        .collect::<Result<_>>()?;

    let list = currencies
        .iter()
        .map(|c| c.code())
        .collect::<Vec<_>>()
        .join(", ");

    Ok(ReceivingDetails {
        account_id,
        identifier: identifier.clone(),
        accepted_currencies: currencies,
        statement: format!(
            "Inbound payments to {identifier} are credited in the currency of \
             the payment. Accepted currencies: {list}."
        ),
    })
}

/// FR-214 / DR-11: the internal market marker for a currency — CNY is
/// offshore renminbi (CNH); everything else carries no marker. Never
/// customer-facing.
pub(crate) fn market_marker(currency: Currency) -> Option<&'static str> {
    match currency {
        Currency::Cny => Some("CNH"),
        _ => None,
    }
}

/// Issue a counterparty-usable identifier (FR-1003). Uses 64 bits of
/// CSPRNG entropy (`Uuid::new_v4`) so concurrent same-millisecond opens
/// never collide; uniqueness enforced by the database.
fn issue_identifier() -> String {
    format!(
        "CB-{}",
        Uuid::new_v4().simple().to_string()[..16].to_uppercase()
    )
}

pub async fn open_account(pool: &PgPool, req: OpenAccountRequest) -> Result<OpenedAccount> {
    // WS 2.5: the writes ride one transaction — the pool APIs keep their
    // atomicity; a caller holding a transaction passes it in directly.
    let mut tx = pool.begin().await?;
    let out = open_account_as(&mut tx, "platform", req).await?;
    tx.commit().await?;
    Ok(out)
}

/// US-901 / FR-1008: open inside a registered tenant — the product code
/// resolves within that tenant, and the terms snapshot records the
/// tenant's convention.
#[tracing::instrument(skip(pool, req), fields(tenant_key = %tenant_key, product_code = %req.product_code))]
pub async fn open_account_in_tenant(
    pool: &PgPool,
    tenant_key: &str,
    req: OpenAccountRequest,
) -> Result<OpenedAccount> {
    let mut tx = pool.begin().await?;
    let out = open_account_as(&mut tx, tenant_key, req).await?;
    tx.commit().await?;
    Ok(out)
}

pub(crate) async fn open_account_as(
    exec: &mut sqlx::postgres::PgConnection,
    tenant_key: &str,
    req: OpenAccountRequest,
) -> Result<OpenedAccount> {
    // 0. FR-1008: the tenant must be registered, and active.
    let tenant_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tenants WHERE tenant_key = $1")
            .bind(tenant_key)
            .fetch_optional(&mut *exec)
            .await?;
    match tenant_status.as_deref() {
        None => {
            return Err(Error::refused(format!(
                "tenant '{tenant_key}' is not registered (FR-1008)"
            )));
        }
        Some("suspended") => {
            return Err(Error::refused(format!(
                "tenant '{tenant_key}' is suspended — no new accounts (FR-1008)"
            )));
        }
        Some("active") => {}
        Some(other) => {
            return Err(Error::refused(format!(
                "tenant '{tenant_key}' is in an unknown state '{other}'"
            )));
        }
    }

    // 1. Resolve the product within the tenant. Unknown product code is a
    //    refusal with a reason.
    let product = sqlx::query(
        "SELECT id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance \
         FROM products WHERE code = $1 AND tenant_key = $2",
    )
    .bind(&req.product_code)
    .bind(tenant_key)
    .fetch_optional(&mut *exec)
    .await?
    .ok_or_else(|| Error::refused(format!("no product '{}' is offered", req.product_code)))?;

    let product_id: Uuid = product.try_get("id")?;
    let pays_interest: bool = product.try_get("pays_interest")?;
    let eligible: Vec<String> = product.try_get("eligible_currencies")?;
    let fee_schedule: serde_json::Value = product.try_get("fee_schedule")?;
    let min_balance: serde_json::Value = product.try_get("min_balance")?;

    // 2. Eligibility is closed by default (FR-204): no currencies, no opening.
    if eligible.is_empty() {
        return Err(Error::refused(format!(
            "product '{}' offers no eligible currencies",
            req.product_code
        )));
    }

    // 3. Initial funding, if any, must be positive and in an eligible currency.
    if let Some(funding) = req.initial_funding {
        if funding.amount <= rust_decimal::Decimal::ZERO {
            return Err(Error::validation("initial funding amount must be positive"));
        }
        if !eligible.contains(&funding.currency.code().to_string()) {
            return Err(Error::refused(format!(
                "{} is not eligible for product '{}'; eligible currencies: {}",
                funding.currency,
                req.product_code,
                eligible.join(", ")
            )));
        }
    }

    // 4. Terms snapshot in force at opening (FR-109): what the customer saw
    //    before committing (J-1) is reproducible later.
    let terms_snapshot = serde_json::json!({
        "tenant_key": tenant_key,
        "product_code": req.product_code,
        "pays_interest": pays_interest,
        "eligible_currencies": eligible,
        "fee_schedule": fee_schedule,
        "min_balance": min_balance,
        "opened_on": req.opened_on.to_string(),
    });

    let account_id = Uuid::now_v7();
    let identifier = issue_identifier();

    sqlx::query(
        "INSERT INTO accounts (id, identifier, product_id, status, opened_on, \
         terms_snapshot) \
         VALUES ($1, $2, $3, 'open', $4, $5)",
    )
    .bind(account_id)
    .bind(&identifier)
    .bind(product_id)
    .bind(req.opened_on)
    .bind(&terms_snapshot)
    .execute(&mut *exec)
    .await?;

    // 5. Ownership (FR-103): legal owner and beneficial owners recorded
    //    separately.
    sqlx::query(
        "INSERT INTO account_owners (account_id, party_id, role) \
         VALUES ($1, $2, 'legal_owner')",
    )
    .bind(account_id)
    .bind(req.legal_owner)
    .execute(&mut *exec)
    .await?;
    let mut unique_beneficial_owners = Vec::with_capacity(req.beneficial_owners.len());
    for beneficiary in &req.beneficial_owners {
        if !unique_beneficial_owners.contains(beneficiary) {
            unique_beneficial_owners.push(*beneficiary);
            sqlx::query(
                "INSERT INTO account_owners (account_id, party_id, role) \
                 VALUES ($1, $2, 'beneficial_owner')",
            )
            .bind(account_id)
            .bind(beneficiary)
            .execute(&mut *exec)
            .await?;
        }
    }

    // 6. A zero balance in each eligible currency (FR-201, DR-01).
    for code in &eligible {
        let currency = Currency::parse(code)?;
        sqlx::query(
            "INSERT INTO balances (account_id, currency, origin, created_on, market_marker) \
             VALUES ($1, $2, 'opened', $3, $4)",
        )
        .bind(account_id)
        .bind(code)
        .bind(req.opened_on)
        .bind(market_marker(currency))
        .execute(&mut *exec)
        .await?;
    }

    // 7. Initial funding, if any, is a recorded opening credit.
    if let Some(funding) = req.initial_funding {
        record_movement(
            exec,
            account_id,
            funding,
            req.opened_on,
            Some("opening"),
            None,
            &req.actor,
        )
        .await?;
    }

    // 8. Opening is a state change affecting entitlement: permanently
    //    recorded with who/what/when (FR-901; R3: first-class columns).
    crate::service::audit::record(
        &mut *exec,
        &req.actor,
        "account_opened",
        "account",
        &account_id.to_string(),
        Some(account_id),
        Some(tenant_key),
        terms_snapshot.clone(),
        None,
    )
    .await?;

    let account = Account {
        id: account_id,
        identifier: identifier.clone(),
        product_id,
        status: AccountStatus::Open,
        opened_on: req.opened_on,
        terms_snapshot,
    };

    let mut owners = vec![(req.legal_owner, OwnerRole::LegalOwner)];
    owners.extend(
        unique_beneficial_owners
            .iter()
            .map(|p| (*p, OwnerRole::BeneficialOwner)),
    );

    Ok(OpenedAccount {
        account,
        identifier,
        owners,
    })
}

/// Record one movement leg inside an open transaction (shared with later
/// stories — deposits, transfers). FR-801: the initiator is recorded with
/// every movement.
pub(crate) async fn record_movement(
    tx: &mut sqlx::postgres::PgConnection,
    account_id: Uuid,
    money: Money,
    value_date: NaiveDate,
    channel: Option<&str>,
    source_of_funds: Option<&str>,
    initiated_by: &str,
) -> Result<Uuid> {
    let movement_id = Uuid::now_v7();
    let (chain_seq, row_mac) = crate::service::integrity::allocate_and_sign(
        &mut *tx,
        movement_id,
        account_id,
        money.currency.code(),
        money.amount,
        "credit",
        value_date,
        value_date,
    )
    .await?;
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, source_of_funds, \
         initiated_by, chain_seq, row_mac) \
         VALUES ($1, $2, $3, $4, 'credit', $5, $5, 'cleared', $6, $7, $8, $9, $10)",
    )
    .bind(movement_id)
    .bind(account_id)
    .bind(money.currency.code())
    .bind(money.amount)
    .bind(value_date)
    .bind(channel)
    .bind(source_of_funds)
    .bind(initiated_by)
    .bind(chain_seq)
    .bind(row_mac)
    .execute(&mut *tx)
    .await?;

    // WS 2.6 (TR-08): the opening funding rides the event stream in the
    // same transaction.
    outbox::record(
        tx,
        movement_id,
        channel.unwrap_or("movement"),
        serde_json::json!({}),
    )
    .await?;

    Ok(movement_id)
}
