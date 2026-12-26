//! Tenancy (US-901, Epic 9): the registry and the disclosure surface.
//!
//! FR-1008: product configuration is tenant-scoped — one tenant's rates,
//! currencies, limits and disclosures never apply to another. The
//! registry is the gate: accounts open inside registered, active tenants
//! (accounts::open_account_in_tenant), and configuration resolves within
//! them.
//!
//! FR-1009: disclosure text is per tenant and per jurisdiction, versioned
//! with the product. Versions are append-only rows — never edited. The
//! jurisdiction is a governance attribute here; its interpretation lands
//! with US-902's jurisdictional scope (Q-29), and disclosure content
//! depends on Q-41 (who is the legal PSP per tenant) — the isolation
//! holds regardless.
//!
//! Documented relationship: migration books carry tenant labels today;
//! the registry governs product/configuration tenancy.

use chrono::NaiveDate;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};

// ---------------------------------------------------------------------------
// TR-14: the tenant-scoped idempotency rail — where a command's stored
// outcome lives, and how it gets there
// ---------------------------------------------------------------------------

/// FR-1008 / TR-14: the tenant an account's commands are scoped to — the
/// tenant its idempotency keys live in.
pub async fn tenant_of_account(pool: &PgPool, account_id: Uuid) -> Result<String> {
    sqlx::query_scalar(
        "SELECT p.tenant_key FROM accounts a \
         JOIN products p ON p.id = a.product_id WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {account_id}")))
}

/// FR-1008: verify that a tenant is registered and active.
pub async fn require_active_tenant<'e, E>(exec: E, tenant_key: &str) -> Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tenants WHERE tenant_key = $1")
            .bind(tenant_key)
            .fetch_optional(exec)
            .await?;
    match status.as_deref() {
        Some("active") => Ok(()),
        Some("suspended") => Err(Error::refused(format!(
            "tenant '{tenant_key}' is suspended (FR-1008)"
        ))),
        Some(other) => Err(Error::refused(format!(
            "tenant '{tenant_key}' is not active (status={other}) (FR-1008)"
        ))),
        None => Err(Error::refused(format!(
            "tenant '{tenant_key}' is not registered (FR-1008)"
        ))),
    }
}

/// DOM-01 (FR-422 / DR-18): configure whether a tenant fails closed when a
/// currency lacks an explicit `funding_positions` row.
pub async fn set_require_funding_route(
    pool: &PgPool,
    tenant_key: &str,
    required: bool,
    actor: &str,
) -> Result<()> {
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    require_active_tenant(&mut *tx, tenant_key).await?;
    sqlx::query("UPDATE tenants SET require_funding_route = $2 WHERE tenant_key = $1")
        .bind(tenant_key)
        .bind(required)
        .execute(&mut *tx)
        .await?;
    crate::service::audit::record(
        &mut *tx,
        actor,
        "tenant_funding_route_policy_set",
        "tenant",
        tenant_key,
        None,
        Some(tenant_key),
        serde_json::json!({ "require_funding_route": required }),
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// DOM-01 (FR-422 / DR-18): check whether `tenant_key` requires an explicit
/// `funding_positions` row for every outbound payment currency.
pub async fn require_funding_route<'e, E>(exec: E, tenant_key: &str) -> Result<bool>
where
    E: sqlx::PgExecutor<'e>,
{
    let val: Option<bool> =
        sqlx::query_scalar("SELECT require_funding_route FROM tenants WHERE tenant_key = $1")
            .bind(tenant_key)
            .fetch_optional(exec)
            .await?;
    Ok(val.unwrap_or(false))
}

/// FR-1008: resolve an account's tenant and verify that it is active.
pub async fn require_active_account_tenant<'e, E>(exec: E, account_id: Uuid) -> Result<String>
where
    E: sqlx::PgExecutor<'e>,
{
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT p.tenant_key, t.status \
         FROM accounts a \
         JOIN products p ON p.id = a.product_id \
         JOIN tenants t ON t.tenant_key = p.tenant_key \
         WHERE a.id = $1",
    )
    .bind(account_id)
    .fetch_optional(exec)
    .await?;
    match row {
        Some((tenant_key, status)) if status == "active" => Ok(tenant_key),
        Some((tenant_key, _)) => Err(Error::refused(format!(
            "tenant '{tenant_key}' is suspended (FR-1008)"
        ))),
        None => Err(Error::NotFound(format!("account {account_id}"))),
    }
}

/// FR-411: read back the stored outcome of a previously executed command,
/// scoped to the tenant the key lives in.
pub async fn operation_result<'e, E>(
    pool: E,
    tenant_key: &str,
    idempotency_key: &str,
) -> Result<Option<serde_json::Value>>
where
    E: sqlx::PgExecutor<'e>,
{
    let row =
        sqlx::query("SELECT result FROM operations WHERE tenant_key = $1 AND idempotency_key = $2")
            .bind(tenant_key)
            .bind(idempotency_key)
            .fetch_optional(pool)
            .await?;
    match row {
        Some(r) => Ok(Some(r.try_get("result")?)),
        None => Ok(None),
    }
}

/// TR-14: serialise concurrent commands sharing one idempotency key for the
/// life of the transaction, so exactly one of them executes and the rest
/// replay its stored outcome.
pub async fn lock_idempotency_key<'e, E>(
    exec: E,
    tenant_key: &str,
    idempotency_key: &str,
) -> Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{tenant_key}\u{1f}{idempotency_key}"))
        .execute(exec)
        .await?;
    Ok(())
}

/// FR-411: record a command's outcome against its tenant-scoped idempotency
/// key — inside the same transaction as the money wherever the command has
/// one, so a committed command can never be replayed.
pub async fn record_operation<'e, E>(
    exec: E,
    tenant_key: &str,
    idempotency_key: &str,
    kind: &str,
    result: serde_json::Value,
) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "INSERT INTO operations (tenant_key, idempotency_key, kind, result) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(tenant_key)
    .bind(idempotency_key)
    .bind(kind)
    .bind(result)
    .execute(exec)
    .await?;
    Ok(())
}

async fn audit<'e, E>(
    exec: E,
    actor: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: serde_json::Value,
) -> Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "INSERT INTO audit_log (actor, action, entity_type, entity_id, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(detail)
    .execute(exec)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// FR-1008: the registry
// ---------------------------------------------------------------------------

pub async fn register_tenant(
    pool: &PgPool,
    tenant_key: &str,
    name: &str,
    actor: &str,
) -> Result<()> {
    if tenant_key.trim().is_empty() {
        return Err(Error::validation(
            "a tenant is identified by its key (FR-1008)",
        ));
    }
    if name.trim().is_empty() {
        return Err(Error::validation("a tenant is named (FR-1008)"));
    }
    let key = tenant_key.trim();
    let trimmed_name = name.trim();
    let mut tx = crate::db::begin_tenant_tx(pool, key).await?;
    let res = sqlx::query(
        "INSERT INTO tenants (tenant_key, name, actor) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_key) DO NOTHING",
    )
    .bind(key)
    .bind(trimmed_name)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(Error::refused(format!(
            "tenant '{tenant_key}' is already registered (FR-1008)"
        )));
    }
    audit(
        &mut *tx,
        actor,
        "tenant_registered",
        "tenant",
        key,
        serde_json::json!({ "name": trimmed_name }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn set_tenant_status(
    pool: &PgPool,
    tenant_key: &str,
    status: &str,
    actor: &str,
) -> Result<()> {
    if !matches!(status, "active" | "suspended") {
        return Err(Error::validation(
            "a tenant is 'active' or 'suspended' (FR-1008)",
        ));
    }
    let mut tx = crate::db::begin_tenant_tx(pool, tenant_key).await?;
    let current: Option<String> =
        sqlx::query_scalar("SELECT status FROM tenants WHERE tenant_key = $1 FOR UPDATE")
            .bind(tenant_key)
            .fetch_optional(&mut *tx)
            .await?;
    match current {
        None => Err(Error::NotFound(format!("tenant {tenant_key}"))),
        Some(cur) if cur == status => {
            tx.commit().await?;
            Ok(())
        }
        Some(_) => {
            sqlx::query("UPDATE tenants SET status = $2 WHERE tenant_key = $1")
                .bind(tenant_key)
                .bind(status)
                .execute(&mut *tx)
                .await?;
            audit(
                &mut *tx,
                actor,
                "tenant_status_changed",
                "tenant",
                tenant_key,
                serde_json::json!({ "status": status }),
            )
            .await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// FR-1009: the disclosure surface — per tenant, per jurisdiction,
// versioned with the product
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SetDisclosureRequest {
    pub tenant_key: String,
    /// Versioned with the product: None is the tenant-wide disclosure.
    pub product_code: Option<String>,
    pub doc_type: String,
    pub jurisdiction: Option<String>,
    pub version: i32,
    pub text: String,
    pub effective_from: NaiveDate,
    pub effective_to: Option<NaiveDate>,
    pub actor: String,
}

/// S5: insert a disclosure row and audit record in an existing transaction.
/// Used by `set_disclosure` and `change_authority::apply_change` to avoid duplication.
pub(crate) async fn insert_disclosure_tx(
    tx: &mut sqlx::postgres::PgConnection,
    req: &SetDisclosureRequest,
) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let product = req
        .product_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let res = sqlx::query(
        "INSERT INTO tenant_disclosures (id, tenant_key, product_code, doc_type, \
         jurisdiction, version, text, effective_from, effective_to, actor) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (tenant_key, doc_type, (coalesce(product_code, '')), \
         (coalesce(jurisdiction, '')), version) DO NOTHING",
    )
    .bind(id)
    .bind(&req.tenant_key)
    .bind(product)
    .bind(req.doc_type.trim())
    .bind(req.jurisdiction.as_deref().map(str::trim))
    .bind(req.version)
    .bind(req.text.trim())
    .bind(req.effective_from)
    .bind(req.effective_to)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(Error::refused(format!(
            "version {} of '{}' is already set for this tenant (FR-1009)",
            req.version,
            req.doc_type.trim()
        )));
    }
    audit(
        &mut *tx,
        &req.actor,
        "disclosure_set",
        "tenant",
        &req.tenant_key,
        serde_json::json!({
            "product_code": product,
            "doc_type": req.doc_type.trim(),
            "jurisdiction": req.jurisdiction.as_deref().map(str::trim),
            "version": req.version,
            "effective_from": req.effective_from.to_string(),
            "effective_to": req.effective_to.map(|t| t.to_string()),
        }),
    )
    .await?;
    Ok(id)
}

/// T3: the validated disclosure write — every rule the direct setter enforces
/// (doc type, text, version, date order, tenant registered, product offered
/// by the tenant) plus the row+audit insert. Shared by `set_disclosure` and
/// `change_authority::apply_change` so governance-approved changes cannot
/// bypass the rules.
pub(crate) async fn set_disclosure_validated(
    tx: &mut sqlx::postgres::PgConnection,
    req: &SetDisclosureRequest,
) -> Result<Uuid> {
    if req.doc_type.trim().is_empty() {
        return Err(Error::validation(
            "a disclosure names its document type (FR-1009)",
        ));
    }
    if req.text.trim().is_empty() {
        return Err(Error::validation("a disclosure carries its text (FR-1009)"));
    }
    if req.version <= 0 {
        return Err(Error::validation(
            "a disclosure version is positive (FR-1009)",
        ));
    }
    if let Some(to) = req.effective_to
        && to < req.effective_from
    {
        return Err(Error::validation(
            "effective_to must not precede effective_from",
        ));
    }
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
    let product = req
        .product_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(code) = product {
        let prod_exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM products WHERE tenant_key = $1 AND code = $2")
                .bind(&req.tenant_key)
                .bind(code)
                .fetch_optional(&mut *tx)
                .await?;
        if prod_exists.is_none() {
            return Err(Error::NotFound(format!(
                "product {code} for tenant {}",
                req.tenant_key
            )));
        }
    }
    insert_disclosure_tx(&mut *tx, req).await
}

pub async fn set_disclosure(pool: &PgPool, req: SetDisclosureRequest) -> Result<Uuid> {
    let mut tx = crate::db::begin_tenant_tx(pool, &req.tenant_key).await?;
    let id = set_disclosure_validated(&mut tx, &req).await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(Debug)]
pub struct DisclosureView {
    pub tenant_key: String,
    pub product_code: Option<String>,
    pub doc_type: String,
    pub jurisdiction: Option<String>,
    pub version: i32,
    pub text: String,
    pub effective_from: NaiveDate,
    pub effective_to: Option<NaiveDate>,
}

/// The disclosure version in force at a date. `product_code` scopes the
/// lookup: Some(pc) is that product's disclosure, None is the tenant-wide
/// one. The jurisdiction is carried, not interpreted — its scope lands
/// with Q-29 (US-902), and the content with Q-41.
pub async fn active_disclosure(
    pool: &PgPool,
    tenant_key: &str,
    doc_type: &str,
    product_code: Option<&str>,
    on_date: NaiveDate,
) -> Result<Option<DisclosureView>> {
    let product = product_code.map(str::trim).filter(|s| !s.is_empty());
    let row = sqlx::query(
        "SELECT tenant_key, product_code, doc_type, jurisdiction, version, text, \
         effective_from, effective_to FROM tenant_disclosures \
         WHERE tenant_key = $1 AND doc_type = $2 \
           AND (($3::text IS NULL AND product_code IS NULL) \
             OR ($3::text IS NOT NULL AND product_code = $3)) \
           AND effective_from <= $4 \
           AND (effective_to IS NULL OR effective_to >= $4) \
         ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant_key)
    .bind(doc_type)
    .bind(product)
    .bind(on_date)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(DisclosureView {
            tenant_key: row.try_get("tenant_key")?,
            product_code: row.try_get("product_code")?,
            doc_type: row.try_get("doc_type")?,
            jurisdiction: row.try_get("jurisdiction")?,
            version: row.try_get("version")?,
            text: row.try_get("text")?,
            effective_from: row.try_get("effective_from")?,
            effective_to: row.try_get("effective_to")?,
        })
    })
    .transpose()
}
