//! R4 — transactional, tenant-validated config setters (ATDD RED phase).
//!
//! User story: "As a tenant admin, I want configuration changes (limits, fee
//! policies, fraud settings, dispute clocks, reimbursement markets) to be
//! tenant-validated and audited atomically so a crash can never leave an
//! un-audited or cross-tenant change."
//!
//! Acceptance criteria:
//!  1. `set_limit` with a `customer_id` that has no account in the tenant is
//!     refused before any write.
//!  2. `set_fee_policy` with a `product_code` that does not exist in the
//!     tenant is refused before any write.
//!  3. `set_reimbursement_market_in_tenant` writes its audit row in the same
//!     transaction (a failure after the market write must roll it back).

mod common;

use chrono::NaiveDate;
use common::{TestDb, d};
use corebank_backend::money::Currency;
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::reimbursement::{self, MarketConfig};
use uuid::Uuid;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn register_tenant(db: &TestDb, tenant: &str) {
    sqlx::query("INSERT INTO tenants (tenant_key, name, actor) VALUES ($1, $1, 'test')")
        .bind(tenant)
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn set_limit_refuses_a_customer_outside_the_tenant() {
    let db = TestDb::new().await;
    register_tenant(&db, "tenant-a").await;
    register_tenant(&db, "tenant-b").await;
    // A customer that belongs to tenant-b (has an account there).
    let prod_b = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, 'tenant-b', 'CUR', 'Current', false, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(prod_b)
    .execute(&db.pool)
    .await
    .unwrap();
    let foreign_customer = Uuid::now_v7();
    let acct_b = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts (id, identifier, product_id, opened_on) VALUES ($1, $2, $3, '2026-01-01')")
        .bind(acct_b)
        .bind(format!("CB-{acct_b}"))
        .bind(prod_b)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_owners (account_id, party_id, role) VALUES ($1, $2, 'legal_owner')",
    )
    .bind(acct_b)
    .bind(foreign_customer)
    .execute(&db.pool)
    .await
    .unwrap();

    let res = limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: "tenant-a".into(),
            customer_id: foreign_customer,
            scope: LimitScope::DailyOut,
            reference_currency: Currency::Gbp,
            limit_amount: d("1000.00"),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "admin".into(),
        },
    )
    .await;
    assert!(
        res.is_err(),
        "a tenant must not be able to set a limit for another tenant's customer"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM customer_limits")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no limit row may be written on refusal");
}

#[tokio::test]
async fn set_fee_policy_refuses_a_product_not_offered_by_the_tenant() {
    let db = TestDb::new().await;
    register_tenant(&db, "tenant-a").await;
    let res = fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "tenant-a".into(),
            product_code: "NO-SUCH".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Periodic,
            amount: d("5.00"),
            event_name: None,
            condition_below: None,
            disclosure_text: "Monthly account fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "admin".into(),
        },
    )
    .await;
    assert!(res.is_err(), "unknown product code must be refused");
    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM fee_policies")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no fee policy row may be written on refusal");
}

#[tokio::test]
async fn reimbursement_market_setter_is_atomic() {
    let db = TestDb::new().await;
    register_tenant(&db, "tenant-a").await;
    // Force the audit insert to fail — the market write must not commit.
    sqlx::query(
        "CREATE FUNCTION fail_audit() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'audit down'; END $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER audit_fail BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_audit()",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let cfg = MarketConfig {
        market: "UK".into(),
        enabled: true,
        cap: Some(d("100.00")),
        deadline_days: 30,
        interest_rate: d("0.01"),
    };
    let res =
        reimbursement::set_reimbursement_market_in_tenant(&db.pool, "tenant-a", &cfg, "admin")
            .await;
    assert!(res.is_err(), "the audit failure must surface");
    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM reimbursement_markets")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a market write with a failed audit must roll back");
}
