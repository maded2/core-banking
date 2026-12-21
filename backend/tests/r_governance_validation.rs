//! T3 — governance changes must apply the SAME validation as the direct
//! config setters (ATDD RED phase).
//!
//! User story: "As a tenant admin, a governance-approved change (customer
//! limit, disclosure, interest terms) is held to the exact rules the direct
//! setter enforces — a foreign customer, an unknown product, or a malformed
//! payload is refused on the governance path too."
//!
//! Acceptance criteria:
//!  1. A `customer_limit` governance change for a customer owned by another
//!     tenant is refused (the R4 cross-tenant check applies on the governance
//!     path, not just the direct setter).
//!  2. A `disclosure` governance change naming a product the tenant does not
//!     offer is refused (the product-existence check applies).
//!  3. An `interest_terms` governance change naming an unknown product is
//!     refused (pins the existing submit-time check against regression).

mod common;

use common::TestDb;
use corebank_backend::service::change_authority::{self, SubmitChangeRequest};
use corebank_backend::service::tenancy;
use uuid::Uuid;

async fn register(db: &TestDb, tenant: &str) {
    tenancy::register_tenant(&db.pool, tenant, tenant, "ops")
        .await
        .unwrap();
}

/// Seed a product for a tenant and an account owned by `owner` in it.
async fn seed_customer_in(db: &TestDb, tenant: &str, product: &str, owner: Uuid) {
    db.seed_tenant_product(tenant, product, &["GBP"], false)
        .await;
    let acct = Uuid::now_v7();
    let prod_id: Uuid =
        sqlx::query_scalar("SELECT id FROM products WHERE tenant_key = $1 AND code = $2")
            .bind(tenant)
            .bind(product)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO accounts (id, identifier, product_id, opened_on) \
         VALUES ($1, $2, $3, '2026-01-01')",
    )
    .bind(acct)
    .bind(format!("CB-{acct}"))
    .bind(prod_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_owners (account_id, party_id, role) VALUES ($1, $2, 'legal_owner')",
    )
    .bind(acct)
    .bind(owner)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn governance_customer_limit_for_foreign_customer_is_refused() {
    let db = TestDb::new().await;
    register(&db, "acme").await;
    register(&db, "beta").await;
    let foreign_customer = Uuid::now_v7();
    seed_customer_in(&db, "beta", "CUR", foreign_customer).await;

    // Default authority mode is 'automatic' — submit_change applies inline,
    // so a refusal here proves apply_change enforces the cross-tenant rule.
    let res = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "customer_limit".into(),
            payload: serde_json::json!({
                "customer_id": foreign_customer.to_string(),
                "scope": "daily_out",
                "reference_currency": "GBP",
                "limit_amount": "1000.00",
                "effective_from": "2026-02-01",
            }),
            maker: "alice".into(),
            why: "should be refused — customer lives in another tenant".into(),
        },
    )
    .await;
    assert!(
        res.is_err(),
        "a governance limit for another tenant's customer must be refused"
    );

    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM customer_limits")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no limit row may be written on refusal");
}

#[tokio::test]
async fn governance_disclosure_for_unknown_product_is_refused() {
    let db = TestDb::new().await;
    register(&db, "acme").await;
    db.seed_tenant_product("acme", "SAVER", &["GBP"], true)
        .await;

    let res = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "disclosure".into(),
            payload: serde_json::json!({
                "product_code": "NOPE",
                "doc_type": "terms",
                "version": 1,
                "text": "Account terms.",
                "effective_from": "2026-02-01",
            }),
            maker: "alice".into(),
            why: "should be refused — product not offered by acme".into(),
        },
    )
    .await;
    assert!(
        res.is_err(),
        "a governance disclosure for an unknown product must be refused"
    );

    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM tenant_disclosures")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no disclosure row may be written on refusal");
}

#[tokio::test]
async fn governance_interest_terms_for_unknown_product_is_refused() {
    let db = TestDb::new().await;
    register(&db, "acme").await;
    db.seed_tenant_product("acme", "SAVER", &["GBP"], true)
        .await;

    let res = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "interest_terms".into(),
            payload: serde_json::json!({
                "product_code": "NOPE",
                "currency": "GBP",
                "annual_rate": "0.04",
                "effective_from": "2026-02-01",
            }),
            maker: "alice".into(),
            why: "should be refused — product not offered by acme".into(),
        },
    )
    .await;
    assert!(
        res.is_err(),
        "governance interest terms for an unknown product must be refused"
    );

    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM interest_terms")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no interest_terms row may be written on refusal");
}
