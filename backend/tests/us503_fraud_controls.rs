//! Acceptance tests for US-503 — Fraud controls that explain themselves.
//!
//! Story criteria (user-stories.md):
//!  * Fraud controls include first-time beneficiary, velocity, unusual
//!    amount, and sanctions screening before release (FR-805).
//!  * Screening is the institution's obligation with exactly one
//!    decision-maker; the three refusal origins are distinguished by
//!    reason code, and the funding partner's block is a hard stop that
//!    cannot be overridden (FR-418).
//!  * Holds carry reason, amount, currency, expiry and authorising party
//!    (FR-304).
//!
//! Definition of done: freeze/restrict operations carry reason, scope,
//! duration and audit trail (FR-807).
//!
//! Defined choices (documented, negotiable where flagged):
//!  * Q-12 (hold maxima): risk-based within a disclosed cap — the cap is
//!    the `hold_expiry_hours` parameter (default 72h), disclosed on every
//!    hold row as `expires_at`. An expired hold lapses: it stops blocking
//!    and can no longer be released.
//!  * FR-805 controls are enabled by configuration — with no settings
//!    rows the checks are inert (the A-17 funding-gate precedent:
//!    deliverability of control policy is the institution's decision,
//!    never a silent platform default). The only always-on parameter is
//!    the expiry, because FR-304 requires every hold to carry one.
//!  * FR-805 screening-before-release: an unexpired fraud hold defers a
//!    completed scheme event — the payment stays pending until the hold
//!    is released (or lapses); the event is still recorded.
//!  * FR-418 override contrast: our/scheme blocks can be cleared by
//!    staff with a reason (audited); funding-partner blocks are a hard
//!    stop — the override itself is refused.
//!  * Velocity is per account in this story; unusual-amount thresholds
//!    are per currency; authorising party for machine checks is the
//!    institution's fraud engine.

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::fraud::{self, FreezeRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn setup_account(db: &TestDb) -> Uuid {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'SAVINGS', 'SAVINGS', true, ARRAY['GBP','EUR'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let account = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "SAVINGS".into(),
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
    .id;
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d("10000.00"), Currency::Gbp).unwrap(),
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
    account
}

async fn fund_more(db: &TestDb, account: Uuid, amount: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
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
    m.id
}

async fn add_benef(db: &TestDb, account: Uuid, name: &str) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: name.into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

async fn submit(
    db: &TestDb,
    account: Uuid,
    benef: Uuid,
    amount: &str,
) -> payments::PaymentSubmission {
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d(amount),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
}

async fn set_setting(db: &TestDb, key: &str, value: serde_json::Value) {
    fraud::set_fraud_setting(&db.pool, key, value, "risk-team")
        .await
        .unwrap();
}

#[derive(Debug)]
struct HoldView {
    kind: String,
    reason: String,
    amount: Decimal,
    currency: String,
    status: String,
    authorising_party: String,
    released_by: Option<String>,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

async fn hold_row(db: &TestDb, id: Uuid) -> HoldView {
    let row = sqlx::query(
        "SELECT kind, reason, amount, currency, status, authorising_party, \
         released_by, expires_at, created_at \
         FROM hold_details WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    HoldView {
        kind: row.try_get("kind").unwrap(),
        reason: row.try_get("reason").unwrap(),
        amount: row.try_get("amount").unwrap(),
        currency: row.try_get("currency").unwrap(),
        status: row.try_get("status").unwrap(),
        authorising_party: row.try_get("authorising_party").unwrap(),
        released_by: row.try_get("released_by").unwrap(),
        expires_at: row.try_get("expires_at").unwrap(),
        created_at: row.try_get("created_at").unwrap(),
    }
}

async fn hold_kinds(db: &TestDb, sub: &payments::PaymentSubmission) -> Vec<String> {
    let mut kinds = Vec::new();
    for id in &sub.fraud_holds {
        kinds.push(hold_row(db, *id).await.kind);
    }
    kinds
}

async fn seed_scheme_mappings(db: &TestDb) {
    for (code, state) in [
        ("ACSP", "pending"),
        ("ACSC", "completed"),
        ("RJCT", "failed"),
    ] {
        sqlx::query(
            "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
             VALUES ('fps', $1, $2)",
        )
        .bind(code)
        .bind(state)
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

async fn scheme_event(db: &TestDb, payment: Uuid, code: &str) -> String {
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: code.into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap()
    .state
}

async fn account_status(db: &TestDb, account: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn try_deposit(db: &TestDb, account: Uuid) -> Result<(), Error> {
    deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d("10.00"), Currency::Gbp).unwrap(),
            channel: "branch".into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------------------
// FR-805: a first-time beneficiary holds the payment for review — and the
// hold explains itself (FR-304 fields on every hold).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn first_time_beneficiary_payment_is_held() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    set_setting(&db, "first_time_beneficiary_hold", serde_json::json!(true)).await;
    let benef = add_benef(&db, account, "New Trader Ltd").await;

    // The first payment to this beneficiary is held — and the hold row
    // carries everything FR-304 requires.
    let sub = submit(&db, account, benef, "100.00").await;
    assert_eq!(sub.fraud_holds.len(), 1, "the payment is held: {sub:?}");
    let row = hold_row(&db, sub.fraud_holds[0]).await;
    assert_eq!(row.kind, "first_time_beneficiary");
    assert!(
        row.reason.to_lowercase().contains("first-time")
            || row.reason.to_lowercase().contains("first time"),
        "the reason explains the control: {}",
        row.reason
    );
    assert_eq!(row.amount, d("100.00"));
    assert_eq!(row.currency, "GBP");
    assert_eq!(row.status, "active");
    assert_eq!(row.authorising_party, "fraud-engine");
    assert!(row.expires_at > row.created_at, "the expiry is disclosed");

    // The same beneficiary paid again: history exists — no hold.
    let sub2 = submit(&db, account, benef, "100.00").await;
    assert!(
        sub2.fraud_holds.is_empty(),
        "a known beneficiary is not held"
    );
}

// ---------------------------------------------------------------------------
// FR-805: velocity and unusual-amount controls — each explains itself,
// and with no configuration rows the controls are inert (documented).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn velocity_and_unusual_amount_holds() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    set_setting(&db, "velocity_max_payments_per_day", serde_json::json!(3)).await;
    set_setting(
        &db,
        "unusual_amount_thresholds",
        serde_json::json!({"GBP": "50.00"}),
    )
    .await;
    // first_time_beneficiary_hold is NOT set: inert by default — the
    // first submission below proves it (only the unusual check fires).
    let benef = add_benef(&db, account, "Daily Trader Ltd").await;

    // 100 > 50 threshold: unusual only (velocity count 0 < 3; first-time off).
    let p1 = submit(&db, account, benef, "100.00").await;
    assert_eq!(
        hold_kinds(&db, &p1).await,
        vec!["unusual_amount".to_string()]
    );
    let row = hold_row(&db, p1.fraud_holds[0]).await;
    assert!(
        row.reason.contains("50"),
        "the threshold is in the reason: {}",
        row.reason
    );

    // 30 each: under both layers.
    assert!(
        submit(&db, account, benef, "30.00")
            .await
            .fraud_holds
            .is_empty()
    );
    assert!(
        submit(&db, account, benef, "30.00")
            .await
            .fraud_holds
            .is_empty()
    );

    // The fourth submission today: velocity (3 prior >= limit 3).
    let p4 = submit(&db, account, benef, "30.00").await;
    assert_eq!(hold_kinds(&db, &p4).await, vec!["velocity".to_string()]);
    let row = hold_row(&db, p4.fraud_holds[0]).await;
    assert!(
        row.reason.contains("3"),
        "the velocity numbers are in the reason: {}",
        row.reason
    );
}

// ---------------------------------------------------------------------------
// FR-805: screening before release — an unexpired hold defers a completed
// scheme event; releasing the hold lets it through.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn hold_blocks_completion_until_released() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    set_setting(&db, "first_time_beneficiary_hold", serde_json::json!(true)).await;
    let benef = add_benef(&db, account, "Watched Trader Ltd").await;
    let sub = submit(&db, account, benef, "100.00").await;
    assert_eq!(sub.fraud_holds.len(), 1);
    seed_scheme_mappings(&db).await;

    // The scheme says completed — the hold defers it; the payment waits.
    assert_eq!(scheme_event(&db, sub.payment_id, "ACSC").await, "pending");

    // Staff release the hold — audited, with the releasing party named.
    fraud::release_hold(&db.pool, sub.fraud_holds[0], "fraud-ops")
        .await
        .unwrap();
    let row = hold_row(&db, sub.fraud_holds[0]).await;
    assert_eq!(row.status, "released");
    assert_eq!(row.released_by.as_deref(), Some("fraud-ops"));

    // Releasing the hold finalises the deferred completion itself — the
    // payment completes at the scheme's reported time (WS 2.4 / FR-805);
    // re-reporting to a completed payment is refused as final.
    let status = payments::payment_status(&db.pool, sub.payment_id)
        .await
        .unwrap();
    assert_eq!(status.state, "completed");

    let deferred: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'completion_deferred_by_hold'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(deferred >= 1);
}

// ---------------------------------------------------------------------------
// FR-418: the three refusal origins stay attributable; our/scheme blocks
// can be cleared by staff with a reason — the funding partner's block is
// a hard stop the override itself cannot touch.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn screening_override_leaves_the_hard_stop() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    let benef = add_benef(&db, account, "Watched Trader Ltd").await;

    // Our screening blocks — attributed by reason code.
    let ours: Uuid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, $3, 'block', 'SANCTIONS-001', 'matches the watchlist')",
    )
    .bind(ours)
    .bind(account)
    .bind(benef)
    .execute(&db.pool)
    .await
    .unwrap();
    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("SANCTIONS-001"),
        "the reason code travels: {err}"
    );

    // Staff clear our block — with a reason, audited.
    fraud::clear_screening_block(&db.pool, ours, "compliance-ops", "verified false positive")
        .await
        .unwrap();
    let sub = submit(&db, account, benef, "100.00").await;
    assert_eq!(sub.status, "pending");

    // The funding partner's block: a hard stop.
    let fp: Uuid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'funding_partner', $2, $3, 'block', 'FP-ROUTE', 'route revoked')",
    )
    .bind(fp)
    .bind(account)
    .bind(benef)
    .execute(&db.pool)
    .await
    .unwrap();
    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.to_lowercase().contains("hard stop"),
        "the hard stop is named: {err}"
    );

    // The override itself is refused for a funding-partner block.
    let err = fraud::clear_screening_block(&db.pool, fp, "compliance-ops", "please")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("cannot be overridden")
            || err.to_lowercase().contains("hard stop"),
        "the hard stop refuses its own override: {err}"
    );

    // And the payment stays blocked.
    assert!(
        payments::submit_payment(
            &db.pool,
            SubmitPaymentRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: account,
                beneficiary_id: benef,
                currency: "GBP".into(),
                amount: d("100.00"),
                reference: None,
                instant_requested: false,
                accept_post_funding: false,
                actor: "customer-app".into(),
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-304: a deposit hold carries reason, amount, currency, expiry and
// authorising party — holds now have their own record, not just a status.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn deposit_hold_carries_fr304_fields() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    let movement = fund_more(&db, account, "500.00").await;

    deposits::hold_deposit(&db.pool, movement, "source-of-funds query", "ops-staff")
        .await
        .unwrap();

    let status: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(movement)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "held");

    let row: Uuid = sqlx::query_scalar(
        "SELECT id FROM hold_details WHERE movement_id = $1 AND status = 'active'",
    )
    .bind(movement)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let hold = hold_row(&db, row).await;
    assert_eq!(hold.kind, "deposit_hold");
    assert_eq!(hold.reason, "source-of-funds query");
    assert_eq!(hold.amount, d("500.00"));
    assert_eq!(hold.currency, "GBP");
    assert_eq!(hold.authorising_party, "ops-staff");
    // Default disclosed expiry: 72 hours (Q-12 — risk-based within a cap).
    let hours = (hold.expires_at - hold.created_at)
        .to_std()
        .unwrap()
        .as_secs()
        / 3600;
    assert!(
        (71..=73).contains(&hours),
        "the expiry is the disclosed default: {hours}h"
    );

    // Releasing the deposit hold releases its record too.
    deposits::release_hold(&db.pool, movement, "ops-staff-2")
        .await
        .unwrap();
    let hold = hold_row(&db, row).await;
    assert_eq!(hold.status, "released");
    assert_eq!(hold.released_by.as_deref(), Some("ops-staff-2"));
}

// ---------------------------------------------------------------------------
// FR-807 (definition of done): freeze/restrict carries reason, scope,
// duration and audit trail — and the US-501 matrix makes it bite.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn freeze_carries_reason_scope_duration_and_audit() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;

    let freeze_id = fraud::freeze_account(
        &db.pool,
        FreezeRequest {
            account_id: account,
            reason: "regulatory review".into(),
            scope: "full".into(),
            duration_hours: 48,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(account_status(&db, account).await, "frozen");
    // The US-501 matrix: a frozen account accepts nothing.
    assert!(try_deposit(&db, account).await.is_err());

    let row = sqlx::query(
        "SELECT reason, scope, requested_by, created_at, expires_at, ended_at, end_reason \
         FROM account_freezes WHERE id = $1",
    )
    .bind(freeze_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        row.try_get::<String, _>("reason").unwrap(),
        "regulatory review"
    );
    assert_eq!(row.try_get::<String, _>("scope").unwrap(), "full");
    assert_eq!(
        row.try_get::<String, _>("requested_by").unwrap(),
        "compliance"
    );
    assert!(
        row.try_get::<Option<DateTime<Utc>>, _>("ended_at")
            .unwrap()
            .is_none()
    );
    let created: DateTime<Utc> = row.try_get("created_at").unwrap();
    let expires: DateTime<Utc> = row.try_get("expires_at").unwrap();
    let hours = (expires - created).to_std().unwrap().as_secs() / 3600;
    assert!(
        (47..=49).contains(&hours),
        "the duration is recorded: {hours}h"
    );

    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'account_frozen'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(audited >= 1);

    // A second freeze while frozen is refused; a reasonless freeze is not.
    assert!(
        fraud::freeze_account(
            &db.pool,
            FreezeRequest {
                account_id: account,
                reason: "again".into(),
                scope: "full".into(),
                duration_hours: 24,
                actor: "compliance".into(),
            },
        )
        .await
        .is_err()
    );
    assert!(
        fraud::freeze_account(
            &db.pool,
            FreezeRequest {
                account_id: account,
                reason: "   ".into(),
                scope: "full".into(),
                duration_hours: 24,
                actor: "compliance".into(),
            },
        )
        .await
        .is_err()
    );

    // Unfreeze: back to open, the freeze record ended, audited.
    fraud::unfreeze_account(&db.pool, account, "compliance", "review concluded")
        .await
        .unwrap();
    assert_eq!(account_status(&db, account).await, "open");
    let row = sqlx::query("SELECT ended_at, end_reason FROM account_freezes WHERE id = $1")
        .bind(freeze_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        row.try_get::<Option<DateTime<Utc>>, _>("ended_at")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("end_reason")
            .unwrap()
            .as_deref(),
        Some("review concluded")
    );
    assert!(try_deposit(&db, account).await.is_ok());

    // Unfreezing an open account is refused.
    assert!(
        fraud::unfreeze_account(&db.pool, account, "compliance", "why")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// Q-12 (hold maxima — our choice): risk-based within a disclosed cap. The
// expiry is disclosed on the hold; an expired hold lapses — release is
// refused, and the lapse no longer blocks completion.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn hold_expiry_is_disclosed_and_binding() {
    let db = TestDb::new().await;
    let account = setup_account(&db).await;
    set_setting(&db, "first_time_beneficiary_hold", serde_json::json!(true)).await;
    set_setting(&db, "hold_expiry_hours", serde_json::json!(48)).await;
    let benef = add_benef(&db, account, "Expiry Trader Ltd").await;
    let sub = submit(&db, account, benef, "100.00").await;
    seed_scheme_mappings(&db).await;

    // The disclosed cap: 48 hours on the row.
    let hold = hold_row(&db, sub.fraud_holds[0]).await;
    let hours = (hold.expires_at - hold.created_at)
        .to_std()
        .unwrap()
        .as_secs()
        / 3600;
    assert!((47..=49).contains(&hours), "the cap is disclosed: {hours}h");

    // Backdate past the expiry (no clock games in the suite).
    sqlx::query(
        "UPDATE hold_details \
         SET created_at = created_at - interval '72 hours', \
             expires_at = expires_at - interval '72 hours' \
         WHERE id = $1",
    )
    .bind(sub.fraud_holds[0])
    .execute(&db.pool)
    .await
    .unwrap();

    // The lapsed hold can no longer be released...
    let err = fraud::release_hold(&db.pool, sub.fraud_holds[0], "fraud-ops")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("expir"),
        "the lapse is explained: {err}"
    );
    assert_eq!(hold_row(&db, sub.fraud_holds[0]).await.status, "expired");

    // ...and no longer blocks: the scheme's completed event goes through.
    assert_eq!(scheme_event(&db, sub.payment_id, "ACSC").await, "completed");
}
