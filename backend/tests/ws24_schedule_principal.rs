//! Acceptance tests for implementation-plan workstream 2.4 (item 2, part c) —
//! the schedule's authorising principal.
//!
//! Verified gaps before the fix (2026-12-13, by reading the code):
//!  * `create_schedule` never validated `require_initiate` — any principal
//!    could create a payment schedule on a mandate-controlled account;
//!  * `run_due_schedules` executed every schedule as the hardcoded
//!    "schedule-engine", which holds no mandate — on a controlled account
//!    the run aborted the whole sweep instead of executing under the
//!    principal stored in `created_by`.
//!
//! The fix: creation validates the creator's authority at the moment of
//! creation, and execution attributes to (and checks) the stored principal —
//! a mandate revoked between creation and run is caught at the run, because
//! authority is checked at the moment of action.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::authority::{self, GrantMandateRequest, MandateRole};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, CreateScheduleRequest};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, false, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_payment_config(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id
}

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

async fn beneficiary(db: &TestDb, account: Uuid) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Supplier Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn schedules_run_under_their_authorising_principal() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let benef = beneficiary(&db, a).await;

    // Mandate control: the first grant bootstraps, then administer grants
    // initiate — the account is controlled from here on.
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: a,
            principal: "alice".into(),
            role: MandateRole::Administer,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "alice".into(),
        },
    )
    .await
    .unwrap();
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: a,
            principal: "sched-p".into(),
            role: MandateRole::Initiate,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "alice".into(),
        },
    )
    .await
    .unwrap();

    // The mandate holder may create the schedule.
    payments::create_schedule(
        &db.pool,
        CreateScheduleRequest {
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            frequency: "monthly".into(),
            next_run_date: date("2026-01-15"),
            reference: None,
            actor: "sched-p".into(),
        },
    )
    .await
    .expect("the mandate holder may create the schedule");

    // A principal with no mandate cannot.
    let bad = payments::create_schedule(
        &db.pool,
        CreateScheduleRequest {
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            frequency: "monthly".into(),
            next_run_date: date("2026-01-15"),
            reference: None,
            actor: "outsider".into(),
        },
    )
    .await;
    let err = bad.expect_err("a principal with no mandate cannot create the schedule (FR-104)");
    assert!(
        err.to_string().contains("FR-104"),
        "the refusal names the rule: {err}"
    );

    // Execution attributes to the stored principal — the sweep completes
    // and the payment is submitted under the mandate holder's authority.
    let report = payments::run_due_schedules(&db.pool, date("2026-02-01"))
        .await
        .expect("the schedule runs under its authorising principal");
    assert_eq!(report.schedules_due, 1);
    assert_eq!(report.payments_submitted, 1);
    let outcome: String =
        sqlx::query_scalar("SELECT outcome FROM schedule_runs WHERE run_date = date('2026-01-15')")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(outcome, "submitted");
}
