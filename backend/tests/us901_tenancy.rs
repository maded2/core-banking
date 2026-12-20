//! Acceptance tests for US-901 — My tenant's rules are my rules.
//!
//! Story criteria (user-stories.md):
//!  * Types, variants, rates, tiers, day counts, fees, limits, currencies
//!    and mandates are configurable without new account types (FR-1001).
//!  * Configuration is tenant-scoped and effective-dated (FR-1002,
//!    FR-1008) — one tenant's rates, currencies, limits and disclosures
//!    never apply to another.
//!  * The terms snapshot in force at any past date is reproducible,
//!    including per-tenant conventions (FR-109).
//!
//! Definition of done: R-17 (tenant variance explosion) — every parameter
//! that can differ will differ; configuration governance is the only
//! defence. Blocking dependency Q-41 (who is the legal PSP per tenant)
//! decides disclosure CONTENT; the isolation holds regardless — the
//! disclosure surface here is per tenant, per jurisdiction, versioned
//! with the product (FR-1009), and its integration into issued statements
//! is the Q-41 boundary.
//!
//! Defined mechanics (documented):
//!  * The platform is the implicit tenant ('platform'); every existing
//!    configuration row is platform-scoped by default, so a tenant's
//!    configuration is additive isolation, never a retrofit risk.
//!  * A tenant opens accounts through `open_account_in_tenant`; the
//!    product code resolves within the tenant, and the terms snapshot
//!    records the tenant convention.
//!  * Rates, fees, limits and disclosures resolve through the account's
//!    product tenant; a currency the tenant's product does not offer is
//!    refused (FR-204, closed by default).
//!  * Migration books carry tenant labels today; the registry governs
//!    product/configuration tenancy — the documented relationship.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::tenancy::{self, SetDisclosureRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn register(db: &TestDb, key: &str, name: &str) {
    tenancy::register_tenant(&db.pool, key, name, "ops")
        .await
        .unwrap();
}

async fn seed_tenant_product(
    db: &TestDb,
    tenant: &str,
    code: &str,
    currencies: &[&str],
    pays_interest: bool,
) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, $4, $5, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(pays_interest)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_terms(db: &TestDb, tenant: &str, product: &str, ccy: &str, rate: &str, from: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, tenant_key, product_code, currency, annual_rate, \
         day_count_basis, effective_from) \
         VALUES ($1, $2, $3, $4, $5, 'act_365_fixed', $6)",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(product)
    .bind(ccy)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(date(from))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_in_tenant(
    db: &TestDb,
    tenant: &str,
    product: &str,
    owner: Uuid,
    opened_on: &str,
) -> Result<Uuid, Error> {
    accounts::open_account_in_tenant(
        &db.pool,
        tenant,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date(opened_on),
            actor: "test".into(),
        },
    )
    .await
    .map(|opened| opened.account.id)
}

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str, on: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date(on),
            booking_date: date(on),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

async fn accrue_on(db: &TestDb, account: Uuid, ccy: Currency, on: &str) -> Decimal {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: ccy,
            on_date: date(on),
        },
    )
    .await
    .unwrap()
    .accrued_amount
}

async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    amount: &str,
    on: &str,
) -> Result<transfers::TransferResult, Error> {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            reference: None,
            idempotency_key: format!("xfer-{from}-{to}-{amount}-{on}"),
            value_date: date(on),
            actor: "alice".into(),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// FR-1008: two tenants, the same product code, different rules — and
// neither tenant's terms ever reach the other.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tenants_register_and_isolate_rates() {
    let db = TestDb::new().await;
    register(&db, "alpha", "Alpha Bank").await;
    register(&db, "beta", "Beta Bank").await;
    seed_tenant_product(&db, "alpha", "SAVINGS", &["GBP"], true).await;
    seed_tenant_product(&db, "beta", "SAVINGS", &["GBP"], true).await;
    seed_terms(&db, "alpha", "SAVINGS", "GBP", "0.05", "2026-01-01").await;
    seed_terms(&db, "beta", "SAVINGS", "GBP", "0.01", "2026-01-01").await;

    let x = Uuid::now_v7();
    let a1 = open_in_tenant(&db, "alpha", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();
    let a2 = open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();
    fund(&db, a1, Currency::Gbp, "36500.00", "2026-01-01").await;
    fund(&db, a2, Currency::Gbp, "36500.00", "2026-01-01").await;

    // The same product code, each tenant's own rate: 5.00 vs 1.00.
    assert_eq!(
        accrue_on(&db, a1, Currency::Gbp, "2026-01-31").await,
        d("5.00")
    );
    assert_eq!(
        accrue_on(&db, a2, Currency::Gbp, "2026-01-31").await,
        d("1.00")
    );

    // A third tenant with the same product but no terms of its own gets
    // no terms — isolation holds in both directions.
    register(&db, "gamma", "Gamma Bank").await;
    seed_tenant_product(&db, "gamma", "SAVINGS", &["GBP"], true).await;
    let a3 = open_in_tenant(&db, "gamma", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();
    fund(&db, a3, Currency::Gbp, "36500.00", "2026-01-01").await;
    assert!(
        interest::accrue_day(
            &db.pool,
            AccrualRequest {
                account_id: a3,
                currency: Currency::Gbp,
                on_date: date("2026-01-31")
            },
        )
        .await
        .is_err()
    );

    // A tenant is registered once.
    assert!(
        tenancy::register_tenant(&db.pool, "alpha", "Alpha Again", "ops")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-204/FR-1008: currency eligibility is a per-tenant product parameter —
// closed by default, never borrowed from another tenant.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn currency_eligibility_is_per_tenant_product() {
    let db = TestDb::new().await;
    register(&db, "alpha", "Alpha Bank").await;
    register(&db, "beta", "Beta Bank").await;
    seed_tenant_product(&db, "alpha", "SAVINGS", &["GBP"], false).await;
    seed_tenant_product(&db, "beta", "SAVINGS", &["GBP", "EUR"], false).await;

    let x = Uuid::now_v7();
    let a1 = open_in_tenant(&db, "alpha", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();
    let a2 = open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();

    // EUR: not offered by alpha's product, offered by beta's.
    let err = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a1,
            money: Money::new(d("50.00"), Currency::Eur).unwrap(),
            channel: "branch".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        !format!("{err}").to_lowercase().contains("beta"),
        "alpha's refusal never mentions another tenant: {err}"
    );
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a2,
            money: Money::new(d("50.00"), Currency::Eur).unwrap(),
            channel: "branch".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// FR-109/FR-1002: the terms snapshot records the tenant convention, and
// the figure in force at any past date is reproducible — effective-dated,
// never retroactive.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn terms_snapshot_and_past_date_reproducibility() {
    let db = TestDb::new().await;
    register(&db, "alpha", "Alpha Bank").await;
    register(&db, "beta", "Beta Bank").await;
    seed_tenant_product(&db, "alpha", "SAVINGS", &["GBP"], true).await;
    seed_tenant_product(&db, "beta", "SAVINGS", &["GBP"], true).await;
    // Alpha: 0.05 from January, 0.07 from March — a new row, never an edit.
    seed_terms(&db, "alpha", "SAVINGS", "GBP", "0.05", "2026-01-01").await;
    seed_terms(&db, "alpha", "SAVINGS", "GBP", "0.07", "2026-03-01").await;
    seed_terms(&db, "beta", "SAVINGS", "GBP", "0.03", "2026-01-01").await;

    let x = Uuid::now_v7();
    let a1 = open_in_tenant(&db, "alpha", "SAVINGS", x, "2026-01-15")
        .await
        .unwrap();
    fund(&db, a1, Currency::Gbp, "36500.00", "2026-01-15").await;

    // The snapshot in force at opening carries the tenant convention.
    let snapshot: serde_json::Value =
        sqlx::query_scalar("SELECT terms_snapshot FROM accounts WHERE id = $1")
            .bind(a1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(snapshot["tenant_key"], serde_json::json!("alpha"));
    assert_eq!(snapshot["product_code"], serde_json::json!("SAVINGS"));

    // The rate in force on each date — reproducible, per tenant.
    assert_eq!(
        accrue_on(&db, a1, Currency::Gbp, "2026-01-20").await,
        d("5.00")
    );
    assert_eq!(
        accrue_on(&db, a1, Currency::Gbp, "2026-03-05").await,
        d("7.00")
    );

    // Beta's 0.03 never touches alpha's figures.
    let a2 = open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-15")
        .await
        .unwrap();
    fund(&db, a2, Currency::Gbp, "36500.00", "2026-01-15").await;
    assert_eq!(
        accrue_on(&db, a2, Currency::Gbp, "2026-01-20").await,
        d("3.00")
    );
}

// ---------------------------------------------------------------------------
// FR-1009: disclosure text is per tenant, per jurisdiction, versioned
// with the product — versioned rows, append-only, tenant-isolated.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn disclosures_are_per_tenant_and_versioned() {
    let db = TestDb::new().await;
    register(&db, "alpha", "Alpha Bank").await;
    register(&db, "beta", "Beta Bank").await;

    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "alpha".into(),
            product_code: None,
            doc_type: "interest_terms".into(),
            jurisdiction: Some("UK".into()),
            version: 1,
            text: "Alpha rates disclosure v1".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();
    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "alpha".into(),
            product_code: None,
            doc_type: "interest_terms".into(),
            jurisdiction: Some("UK".into()),
            version: 2,
            text: "Alpha rates disclosure v2".into(),
            effective_from: date("2026-03-01"),
            effective_to: None,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();
    tenancy::set_disclosure(
        &db.pool,
        SetDisclosureRequest {
            tenant_key: "beta".into(),
            product_code: None,
            doc_type: "interest_terms".into(),
            jurisdiction: None,
            version: 1,
            text: "Beta rates disclosure v1".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();

    // The version in force at a date — each tenant's own.
    let jan = tenancy::active_disclosure(
        &db.pool,
        "alpha",
        "interest_terms",
        None,
        date("2026-01-15"),
    )
    .await
    .unwrap()
    .expect("alpha discloses in January");
    assert_eq!(jan.text, "Alpha rates disclosure v1");
    assert_eq!(jan.version, 1);
    assert_eq!(jan.jurisdiction.as_deref(), Some("UK"));
    let apr = tenancy::active_disclosure(
        &db.pool,
        "alpha",
        "interest_terms",
        None,
        date("2026-04-01"),
    )
    .await
    .unwrap()
    .expect("alpha's v2 is in force from March");
    assert_eq!(apr.text, "Alpha rates disclosure v2");
    let beta =
        tenancy::active_disclosure(&db.pool, "beta", "interest_terms", None, date("2026-01-15"))
            .await
            .unwrap()
            .expect("beta discloses its own");
    assert_eq!(beta.text, "Beta rates disclosure v1");
    assert!(
        tenancy::active_disclosure(&db.pool, "alpha", "fee_schedule", None, date("2026-01-15"))
            .await
            .unwrap()
            .is_none()
    );

    // Versions are unique per tenant and document; disclosures are
    // append-only — a version is never edited.
    assert!(
        tenancy::set_disclosure(
            &db.pool,
            SetDisclosureRequest {
                tenant_key: "alpha".into(),
                product_code: None,
                doc_type: "interest_terms".into(),
                jurisdiction: Some("UK".into()),
                version: 1,
                text: "clash".into(),
                effective_from: date("2026-01-01"),
                effective_to: None,
                actor: "compliance".into(),
            },
        )
        .await
        .is_err()
    );
    assert!(
        sqlx::query("UPDATE tenant_disclosures SET text = 'x'")
            .execute(&db.pool)
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1008 governance: a suspended tenant opens no new accounts; the
// platform and registered tenants are unaffected.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tenant_status_gates_openings() {
    let db = TestDb::new().await;
    register(&db, "beta", "Beta Bank").await;
    seed_tenant_product(&db, "beta", "SAVINGS", &["GBP"], false).await;
    seed_tenant_product(&db, "platform", "PLATFORMSAVINGS", &["GBP"], false).await;
    let x = Uuid::now_v7();

    open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-01")
        .await
        .unwrap();

    tenancy::set_tenant_status(&db.pool, "beta", "suspended", "ops")
        .await
        .unwrap();
    assert!(
        open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-05")
            .await
            .is_err()
    );

    // The platform keeps opening accounts; unknown tenants never do.
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "PLATFORMSAVINGS".into(),
            legal_owner: x,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        open_in_tenant(&db, "unknown", "SAVINGS", x, "2026-01-05")
            .await
            .is_err()
    );

    tenancy::set_tenant_status(&db.pool, "beta", "active", "ops")
        .await
        .unwrap();
    assert!(
        open_in_tenant(&db, "beta", "SAVINGS", x, "2026-01-06")
            .await
            .is_ok()
    );
    assert!(
        tenancy::set_tenant_status(&db.pool, "beta", "vibes", "ops")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1008: limits are tenant-scoped — the same customer's account in
// another tenant is never governed by this tenant's limit.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn limits_are_tenant_scoped() {
    let db = TestDb::new().await;
    register(&db, "alpha", "Alpha Bank").await;
    register(&db, "beta", "Beta Bank").await;
    seed_tenant_product(&db, "alpha", "SAVINGS", &["GBP"], false).await;
    seed_tenant_product(&db, "beta", "SAVINGS", &["GBP"], false).await;
    // TR-17: the destination accounts live in the source's tenant — the
    // transfers below generate outflows for the limit scoping under test;
    // they never cross tenants.
    seed_tenant_product(&db, "alpha", "EXT", &["GBP"], false).await;
    seed_tenant_product(&db, "beta", "EXT", &["GBP"], false).await;

    let c = Uuid::now_v7();
    let e = Uuid::now_v7();
    let a1 = open_in_tenant(&db, "alpha", "SAVINGS", c, "2026-01-01")
        .await
        .unwrap();
    let a2 = open_in_tenant(&db, "beta", "SAVINGS", c, "2026-01-01")
        .await
        .unwrap();
    let ext1 = open_in_tenant(&db, "alpha", "EXT", e, "2026-01-01")
        .await
        .unwrap();
    let ext2 = open_in_tenant(&db, "beta", "EXT", e, "2026-01-01")
        .await
        .unwrap();
    fund(&db, a1, Currency::Gbp, "1000.00", "2026-01-01").await;
    fund(&db, a2, Currency::Gbp, "1000.00", "2026-01-01").await;

    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            customer_id: c,
            scope: LimitScope::DailyOut,
            reference_currency: Currency::Gbp,
            limit_amount: d("500.00"),
            effective_from: date("2026-01-01"),
            effective_to: None,
            tenant_key: "alpha".into(),
            actor: "risk".into(),
        },
    )
    .await
    .unwrap();

    // Alpha's account is governed by alpha's limit...
    assert!(xfer(&db, a1, ext1, "600.00", "2026-01-15").await.is_err());
    assert!(xfer(&db, a1, ext1, "400.00", "2026-01-16").await.is_ok());
    // ...and the same customer's beta account is not: beta has no limit.
    assert!(xfer(&db, a2, ext2, "600.00", "2026-01-15").await.is_ok());
}
