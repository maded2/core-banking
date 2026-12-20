//! Acceptance tests for US-902 — Change authority over my configuration.
//!
//! Story criteria (user-stories.md):
//!  * Change authority (single approver / maker-checker / committee /
//!    automatic passthrough) is configurable per tenant (FR-1002,
//!    NFR-15; negotiable: Q-31).
//!  * Every configuration change is recorded who/what/when/why
//!    (FR-901).
//!  * No change is retroactive to calculated interest, fees or issued
//!    statements (FR-1002).
//!
//! Definition of done: jurisdictional scope of disclosures and
//! tax/dormancy rules is configurable per tenant (negotiable: Q-29 —
//! one entity / EEA+UK / US+EU+UK / multi-entity). The scope is
//! configurable and tenant-isolated here; its composition semantics and
//! the tax/dormancy overlay land with Q-29's answer (R-09).
//!
//! Defined mechanics (documented):
//!  * Q-31 is negotiable; our semantics: 'automatic' applies a change on
//!    submission (still fully audited — never silent); 'single' and
//!    'maker_checker' apply on one approval by an authorized approver who
//!    is not the maker; 'committee' applies at its quorum of distinct
//!    approvers. A tenant without configured authority passes through
//!    automatically — until it chooses otherwise.
//!  * Change classes: interest_terms (rates), customer_limit (limits),
//!    disclosure — the story's "rates, limits and disclosures". A change
//!    applies as an effective-dated configuration row, so nothing is ever
//!    retroactive (FR-1002, NFR-15: reversible without corrupting
//!    history — a correction is a new effective-dated row).
//!  * A malformed payload or a reasonless change fails (FR-1112's rule).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::change_authority::{
    self, ApproveChangeRequest, SetAuthorityRequest, SubmitChangeRequest,
};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::tenancy;
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn register(db: &TestDb, key: &str) {
    tenancy::register_tenant(&db.pool, key, key, "ops")
        .await
        .unwrap();
}

async fn authority(db: &TestDb, tenant: &str, mode: &str, rules: serde_json::Value) {
    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: tenant.into(),
            mode: mode.into(),
            rules,
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();
}

async fn submit(
    db: &TestDb,
    tenant: &str,
    class: &str,
    payload: serde_json::Value,
    maker: &str,
    why: &str,
) -> Result<Uuid, Error> {
    change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: tenant.into(),
            change_class: class.into(),
            payload,
            maker: maker.into(),
            why: why.into(),
        },
    )
    .await
}

fn terms_payload(product: &str, ccy: &str, rate: &str, from: &str) -> serde_json::Value {
    serde_json::json!({
        "product_code": product,
        "currency": ccy,
        "annual_rate": rate,
        "effective_from": from,
    })
}

async fn seed_tenant_product(
    db: &TestDb,
    tenant: &str,
    code: &str,
    ccy: &str,
    pays_interest: bool,
) {
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, $4, ARRAY[$5], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(pays_interest)
    .bind(ccy)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn request_status(db: &TestDb, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM tenant_change_requests WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// NFR-15/FR-901: automatic passthrough — the change applies on submission
// and the record carries who/what/when/why. A malformed payload or a
// reasonless change fails.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn automatic_passthrough_applies_and_records_why() {
    let db = TestDb::new().await;
    register(&db, "alpha").await;
    authority(&db, "alpha", "automatic", serde_json::json!({})).await;
    seed_tenant_product(&db, "alpha", "SAVINGS", "GBP", true).await;

    let req = submit(
        &db,
        "alpha",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.07", "2026-03-01"),
        "alice",
        "repricing per the board",
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "applied");

    // The change exists as an effective-dated row — never retroactive.
    let row: (String, Decimal, NaiveDate) = sqlx::query_as(
        "SELECT currency, annual_rate, effective_from FROM interest_terms \
         WHERE tenant_key = 'alpha' AND product_code = 'SAVINGS'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "GBP");
    assert_eq!(row.1, d("0.07"));
    assert_eq!(row.2, date("2026-03-01"));

    // Who/what/when/why — all recorded (FR-901).
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'change_applied' \
         AND entity_id = $1",
    )
    .bind(req.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(detail["why"], serde_json::json!("repricing per the board"));
    assert_eq!(detail["maker"], serde_json::json!("alice"));
    assert_eq!(detail["change_class"], serde_json::json!("interest_terms"));

    // Malformed payloads fail; so do reasonless changes.
    assert!(
        submit(
            &db,
            "alpha",
            "interest_terms",
            terms_payload("SAVINGS", "GBP", "abc", "2026-03-01"),
            "alice",
            "why",
        )
        .await
        .is_err()
    );
    assert!(
        submit(
            &db,
            "alpha",
            "interest_terms",
            terms_payload("SAVINGS", "GBP", "0.07", "2026-03-01"),
            "alice",
            "   ",
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Q-31 (our semantics): single approver — the maker cannot approve their
// own change, an unauthorized approver cannot approve at all, and one
// authorized approval applies it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn single_approver_needs_a_second_pair_of_eyes() {
    let db = TestDb::new().await;
    register(&db, "beta").await;
    authority(
        &db,
        "beta",
        "single",
        serde_json::json!({"approvers": ["carol"]}),
    )
    .await;
    seed_tenant_product(&db, "beta", "SAVINGS", "GBP", true).await;

    let req = submit(
        &db,
        "beta",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.05", "2026-01-01"),
        "alice",
        "launch rates",
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "pending");

    // Nothing applied yet.
    let terms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM interest_terms WHERE tenant_key = 'beta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(terms, 0);

    // The maker cannot approve their own change...
    assert!(
        change_authority::approve_change(
            &db.pool,
            &ApproveChangeRequest {
                request_id: req,
                approver: "alice".into()
            },
        )
        .await
        .is_err()
    );
    // ...nor can an unauthorized approver.
    let err = change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req,
            approver: "dave".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("approver")
            || format!("{err}").to_lowercase().contains("authority"),
        "names the authority: {err}"
    );

    // One authorized approval applies it.
    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req,
            approver: "carol".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "applied");
    let terms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM interest_terms WHERE tenant_key = 'beta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(terms, 1);
    assert!(audit_count(&db, "change_approved").await >= 1);
    assert!(audit_count(&db, "change_applied").await >= 1);

    // A decided request is not approvable again.
    assert!(
        change_authority::approve_change(
            &db.pool,
            &ApproveChangeRequest {
                request_id: req,
                approver: "carol".into()
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Q-31: committee — the change applies at its quorum of distinct
// approvers, not before.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn committee_reaches_quorum() {
    let db = TestDb::new().await;
    register(&db, "gamma").await;
    authority(
        &db,
        "gamma",
        "committee",
        serde_json::json!({"approvers": ["carol", "dave", "erin"], "quorum": 2}),
    )
    .await;
    seed_tenant_product(&db, "gamma", "SAVINGS", "GBP", true).await;

    let req = submit(
        &db,
        "gamma",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.04", "2026-02-01"),
        "alice",
        "q1 rates",
    )
    .await
    .unwrap();

    // One approval: below quorum — still pending, nothing applied.
    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req,
            approver: "carol".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "pending");

    // The maker cannot approve toward the quorum.
    assert!(
        change_authority::approve_change(
            &db.pool,
            &ApproveChangeRequest {
                request_id: req,
                approver: "alice".into()
            },
        )
        .await
        .is_err()
    );

    // The second distinct approval reaches quorum — applied.
    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req,
            approver: "dave".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "applied");
    let terms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM interest_terms WHERE tenant_key = 'gamma'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(terms, 1);
}

async fn audit_count(db: &TestDb, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
        .bind(action)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-1002/NFR-15: no change is retroactive — the figure in force at a
// past date is the figure that was in force; a correction is a new
// effective-dated row, never an edit of history.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn no_change_is_retroactive() {
    let db = TestDb::new().await;
    register(&db, "delta").await;
    authority(&db, "delta", "automatic", serde_json::json!({})).await;
    seed_tenant_product(&db, "delta", "SAVINGS", "GBP", true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, tenant_key, product_code, currency, annual_rate, \
         day_count_basis, effective_from) \
         VALUES ($1, 'delta', 'SAVINGS', 'GBP', 0.05, 'act_365_fixed', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let x = Uuid::now_v7();
    let account = accounts::open_account_in_tenant(
        &db.pool,
        "delta",
        OpenAccountRequest {
            product_code: "SAVINGS".into(),
            legal_owner: x,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d("36500.00"), Currency::Gbp).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();

    // A change to 0.07 from March — applied under automatic authority.
    let req = submit(
        &db,
        "delta",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.07", "2026-03-01"),
        "alice",
        "q1 repricing",
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "applied");

    // The January accrual is governed by the January terms — the change
    // never reaches back.
    let jan = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-01-20"),
        },
    )
    .await
    .unwrap()
    .accrued_amount;
    assert_eq!(jan, d("5.00"), "36500 × 0.05 / 365");

    // From March, the new terms govern.
    let mar = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date("2026-03-05"),
        },
    )
    .await
    .unwrap()
    .accrued_amount;
    assert_eq!(mar, d("7.00"), "36500 × 0.07 / 365");
}

// ---------------------------------------------------------------------------
// The story's scope: rates, limits AND disclosures follow the tenant's
// chosen process — each applies as its effective-dated configuration row.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn limit_and_disclosure_changes_follow_the_process() {
    let db = TestDb::new().await;
    register(&db, "epsilon").await;
    authority(
        &db,
        "epsilon",
        "single",
        serde_json::json!({"approvers": ["carol"]}),
    )
    .await;

    // A limit change.
    let c = Uuid::now_v7();
    let req = submit(
        &db,
        "epsilon",
        "customer_limit",
        serde_json::json!({
            "customer_id": c.to_string(),
            "scope": "daily_out",
            "reference_currency": "GBP",
            "limit_amount": "500.00",
            "effective_from": "2026-01-01",
        }),
        "alice",
        "risk policy update",
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "pending");
    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req,
            approver: "carol".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "applied");
    let limit: (String, Decimal) = sqlx::query_as(
        "SELECT scope, limit_amount FROM customer_limits WHERE tenant_key = 'epsilon'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(limit.0, "daily_out");
    assert_eq!(limit.1, d("500.00"));

    // A disclosure change.
    let req2 = submit(
        &db,
        "epsilon",
        "disclosure",
        serde_json::json!({
            "doc_type": "interest_terms",
            "version": 1,
            "text": "Epsilon rates disclosure",
            "effective_from": "2026-01-01",
        }),
        "alice",
        "launch disclosure",
    )
    .await
    .unwrap();
    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req2,
            approver: "carol".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req2).await, "applied");
    let text: String =
        sqlx::query_scalar("SELECT text FROM tenant_disclosures WHERE tenant_key = 'epsilon'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(text, "Epsilon rates disclosure");
}

// ---------------------------------------------------------------------------
// Definition of done (Q-29 — negotiable): the jurisdictional scope is
// configurable per tenant and tenant-isolated. Its composition semantics
// land with Q-29's answer (R-09).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn jurisdiction_scope_is_configurable_per_tenant() {
    let db = TestDb::new().await;
    register(&db, "zeta").await;
    register(&db, "eta").await;
    register(&db, "theta").await;

    change_authority::set_tenant_jurisdiction_scope(
        &db.pool,
        "zeta",
        vec!["UK".into(), "EEA".into()],
        "compliance",
    )
    .await
    .unwrap();
    change_authority::set_tenant_jurisdiction_scope(
        &db.pool,
        "eta",
        vec!["US".into()],
        "compliance",
    )
    .await
    .unwrap();

    let zeta: serde_json::Value =
        sqlx::query_scalar("SELECT jurisdiction_scope FROM tenants WHERE tenant_key = 'zeta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(zeta, serde_json::json!(["UK", "EEA"]));
    let eta: serde_json::Value =
        sqlx::query_scalar("SELECT jurisdiction_scope FROM tenants WHERE tenant_key = 'eta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(eta, serde_json::json!(["US"]));

    // Empty until configured — the scope is a tenant's own choice.
    let theta: serde_json::Value =
        sqlx::query_scalar("SELECT jurisdiction_scope FROM tenants WHERE tenant_key = 'theta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(theta, serde_json::json!([]));

    // Malformed entries are refused; the change is audited.
    assert!(
        change_authority::set_tenant_jurisdiction_scope(
            &db.pool,
            "zeta",
            vec!["UK".into(), "   ".into()],
            "compliance",
        )
        .await
        .is_err()
    );
    assert!(audit_count(&db, "tenant_jurisdiction_scope_set").await >= 2);
}

// ---------------------------------------------------------------------------
// Q-31/FR-901: a rejection is a decision on the record — who rejected,
// why, and what the request was. A rejected change applies nothing, and
// the guards keep the maker, the reason and the decision itself honest.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rejection_is_a_recorded_decision_that_applies_nothing() {
    let db = TestDb::new().await;
    register(&db, "eta").await;
    authority(
        &db,
        "eta",
        "single",
        serde_json::json!({"approvers": ["carol"]}),
    )
    .await;
    seed_tenant_product(&db, "eta", "SAVINGS", "GBP", true).await;

    let req = submit(
        &db,
        "eta",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.09", "2026-04-01"),
        "alice",
        "aggressive repricing proposal",
    )
    .await
    .unwrap();
    assert_eq!(request_status(&db, req).await, "pending");

    change_authority::reject_change(&db.pool, req, "carol", "the rate exceeds the board mandate")
        .await
        .unwrap();
    assert_eq!(request_status(&db, req).await, "rejected");

    // A rejected change applies nothing — no configuration row exists.
    let terms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM interest_terms WHERE tenant_key = 'eta'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(terms, 0);

    // Who/what/when/why of the rejection (FR-901).
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'change_rejected' \
         AND entity_id = $1",
    )
    .bind(req.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(detail["rejector"], serde_json::json!("carol"));
    assert_eq!(
        detail["reason"],
        serde_json::json!("the rate exceeds the board mandate")
    );
    assert_eq!(detail["maker"], serde_json::json!("alice"));
    assert_eq!(
        detail["why"],
        serde_json::json!("aggressive repricing proposal")
    );

    // The request row carries the decision.
    let decided_by: Option<String> =
        sqlx::query_scalar("SELECT decided_by FROM tenant_change_requests WHERE id = $1")
            .bind(req)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(decided_by.as_deref(), Some("carol"));
    let reject_reason: Option<String> =
        sqlx::query_scalar("SELECT reject_reason FROM tenant_change_requests WHERE id = $1")
            .bind(req)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        reject_reason.as_deref(),
        Some("the rate exceeds the board mandate")
    );
}

#[tokio::test]
async fn rejection_guards_the_maker_the_reason_and_the_decision() {
    let db = TestDb::new().await;
    register(&db, "theta").await;
    authority(
        &db,
        "theta",
        "single",
        serde_json::json!({"approvers": ["carol"]}),
    )
    .await;
    seed_tenant_product(&db, "theta", "SAVINGS", "GBP", true).await;

    let req = submit(
        &db,
        "theta",
        "interest_terms",
        terms_payload("SAVINGS", "GBP", "0.05", "2026-01-01"),
        "alice",
        "repricing per the board",
    )
    .await
    .unwrap();

    // The maker cannot reject their own request.
    let err = change_authority::reject_change(&db.pool, req, "alice", "changed my mind")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("maker"),
        "names the maker rule: {err}"
    );

    // A rejection carries its reason (FR-901).
    let err = change_authority::reject_change(&db.pool, req, "carol", "   ")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("reason"),
        "names the reason rule: {err}"
    );

    // Neither guard decided anything — the request is still pending.
    assert_eq!(request_status(&db, req).await, "pending");

    // An approver decides it.
    change_authority::reject_change(&db.pool, req, "carol", "not in the customer's interest")
        .await
        .unwrap();
    assert_eq!(request_status(&db, req).await, "rejected");

    // A decided request is not decided again.
    let err = change_authority::reject_change(&db.pool, req, "carol", "once more")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("already"),
        "refuses a second decision: {err}"
    );

    // An unknown request is not found.
    let err = change_authority::reject_change(&db.pool, Uuid::now_v7(), "carol", "why")
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::NotFound(_)),
        "unknown request is NotFound: {err}"
    );
}
