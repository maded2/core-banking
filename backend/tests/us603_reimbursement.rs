//! Acceptance tests for US-603 — Fraud reimbursement where the law
//! requires it.
//!
//! Story criteria (user-stories.md):
//!  * The system supports a claim, a decision, a payment out, and the
//!    deadline clock (FR-909, DR-09).
//!  * A claim records vulnerability indicators and the basis for any
//!    excess or refusal (FR-910).
//!
//! Definition of done: reimbursement decisions are auditable (S-13/S-14).
//!
//! **Blocking dependency (the story's own words):** Q-36 — which markets,
//! what cap, what excess, what evidence — is mandatory and unresolved,
//! and the story cannot be *accepted* until Q-36 and Q-30 are answered.
//! The machinery is therefore delivered configuration-driven and inert:
//! a market without a configured reimbursement obligation carries none
//! (the A-17 precedent), and when Q-36 is answered it is pure
//! configuration. Acceptance of this story remains blocked on Q-36/Q-30.
//!
//! Defined choices (documented):
//!  * A claim is linked to an actual push payment (FR-909 is about
//!    authorised push payments); the claimed amount cannot exceed it.
//!  * Excess = claimed − reimbursed when the market cap bites; a basis
//!    is required for any excess (FR-910) and for every refusal.
//!  * The deadline clock: filed date + the market's configured
//!    deadline_days; claims unresolved (or unpaid) past the deadline
//!    surface in `overdue_claims` — S-14's "unreimbursed fraud" made
//!    visible. A late payment is audited as late.
//!  * S-14 interest: the market's interest_rate is a declared parameter;
//!    the computation machinery awaits Q-36's answer — the skeleton
//!    records lateness, never invents a regime.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::reimbursement::{
    self, DecideClaimRequest, Decision, FileClaimRequest, MarketConfig, PayClaimRequest,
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

async fn setup(db: &TestDb) -> (Uuid, Uuid) {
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
    (account, m.id)
}

async fn app_payment(db: &TestDb, account: Uuid, amount: &str) -> Uuid {
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Fraudster Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let payment_id = payments::submit_payment(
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
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .payment_id;
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed') ON CONFLICT (scheme, scheme_code) DO NOTHING",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        payments::RecordSchemeStatusRequest {
            payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: chrono::Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();
    payment_id
}

async fn set_market(db: &TestDb, cfg: MarketConfig) {
    reimbursement::set_reimbursement_market(&db.pool, &cfg, "policy-team")
        .await
        .unwrap();
}

async fn file(
    db: &TestDb,
    market: &str,
    account: Uuid,
    payment: Uuid,
    amount: &str,
    on: &str,
) -> Result<Uuid, Error> {
    reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: market.into(),
            account_id: account,
            payment_id: payment,
            amount_claimed: d(amount),
            vulnerability_indicators: vec!["elderly customer".into(), "recent payee change".into()],
            raised_by: "customer".into(),
            on_date: date(on),
        },
    )
    .await
}

async fn booked(db: &TestDb, account: Uuid) -> Decimal {
    sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

fn uk_market() -> MarketConfig {
    MarketConfig {
        market: "uk".into(),
        enabled: true,
        cap: Some(d("1000.00")),
        deadline_days: 30,
        interest_rate: Decimal::ZERO,
    }
}

// ---------------------------------------------------------------------------
// FR-909: claim → decision → payment out → the deadline clock.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn claim_decision_payout_deadline_clock() {
    let db = TestDb::new().await;
    let (account, _) = setup(&db).await;
    set_market(&db, uk_market()).await;
    let payment = app_payment(&db, account, "800.00").await;

    // The claim: filed, indicators recorded, deadline clock started.
    let claim_id = file(&db, "uk", account, payment, "800.00", "2026-01-10")
        .await
        .unwrap();
    let view = reimbursement::claim_view(&db.pool, claim_id).await.unwrap();
    assert_eq!(view.status, "filed");
    assert_eq!(view.market, "uk");
    assert_eq!(view.payment_id, payment);
    assert_eq!(view.currency, "GBP");
    assert_eq!(view.amount_claimed, d("800.00"));
    assert_eq!(view.deadline, date("2026-02-09"), "filed + 30 days");
    assert_eq!(
        view.vulnerability_indicators,
        vec![
            "elderly customer".to_string(),
            "recent payee change".to_string()
        ],
        "FR-910: the indicators are recorded with the claim"
    );

    // The decision: upheld within the cap — no excess, basis optional.
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id,
            outcome: Decision::Upheld,
            decision_basis: None,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();
    let view = reimbursement::claim_view(&db.pool, claim_id).await.unwrap();
    assert_eq!(view.status, "decided_upheld");
    assert_eq!(view.reimbursed_amount, Some(d("800.00")));
    assert!(view.excess_amount.is_none());

    // The payment out: real money, linked and identified.
    let before = booked(&db, account).await;
    let movement_id = reimbursement::pay_claim(
        &db.pool,
        PayClaimRequest {
            claim_id,
            actor: "fraud-ops".into(),
            on_date: date("2026-01-20"),
        },
    )
    .await
    .unwrap();
    assert_eq!(booked(&db, account).await, before + d("800.00"));
    let view = reimbursement::claim_view(&db.pool, claim_id).await.unwrap();
    assert_eq!(view.status, "paid");
    assert_eq!(view.paid_movement_id, Some(movement_id));
    assert!(view.paid_at.is_some());
    let row = sqlx::query("SELECT channel, initiated_by, amount FROM movements WHERE id = $1")
        .bind(movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("channel").unwrap(),
        "fraud-reimbursement"
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("fraud-ops")
    );
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("800.00"));
}

// ---------------------------------------------------------------------------
// FR-910: the basis for any excess or refusal is recorded — and required.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn excess_and_refusal_record_their_basis() {
    let db = TestDb::new().await;
    let (account, _) = setup(&db).await;
    set_market(&db, uk_market()).await; // cap 1000
    let big = app_payment(&db, account, "1500.00").await;
    let small = app_payment(&db, account, "200.00").await;

    // Excess: the claim outruns the cap — a basis is required...
    let claim_a = file(&db, "uk", account, big, "1500.00", "2026-01-10")
        .await
        .unwrap();
    let err = reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id: claim_a,
            outcome: Decision::Upheld,
            decision_basis: None,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("basis"),
        "the missing basis is named: {err}"
    );
    // ...and with one, the cap bites and the excess is recorded.
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id: claim_a,
            outcome: Decision::Upheld,
            decision_basis: Some("cap applied per the market regime".into()),
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();
    let view = reimbursement::claim_view(&db.pool, claim_a).await.unwrap();
    assert_eq!(view.status, "decided_upheld");
    assert_eq!(view.reimbursed_amount, Some(d("1000.00")));
    assert_eq!(view.excess_amount, Some(d("500.00")));
    assert_eq!(
        view.decision_basis.as_deref(),
        Some("cap applied per the market regime")
    );

    // Refusal: a basis is required, always.
    let claim_b = file(&db, "uk", account, small, "200.00", "2026-01-11")
        .await
        .unwrap();
    assert!(
        reimbursement::decide_claim(
            &db.pool,
            DecideClaimRequest {
                claim_id: claim_b,
                outcome: Decision::Refused,
                decision_basis: None,
                actor: "fraud-ops".into(),
            },
        )
        .await
        .is_err()
    );
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id: claim_b,
            outcome: Decision::Refused,
            decision_basis: Some("insufficient evidence of fraud".into()),
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();
    let view = reimbursement::claim_view(&db.pool, claim_b).await.unwrap();
    assert_eq!(view.status, "decided_refused");
    assert_eq!(
        view.decision_basis.as_deref(),
        Some("insufficient evidence of fraud")
    );
    // A refused claim is never paid.
    assert!(
        reimbursement::pay_claim(
            &db.pool,
            PayClaimRequest {
                claim_id: claim_b,
                actor: "fraud-ops".into(),
                on_date: date("2026-01-20")
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// The story's blocking dependency, honoured: Q-36 unresolved — a market
// without a configured obligation carries none, and the machinery stays
// inert until the answer arrives (pure configuration).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unconfigured_market_carries_no_obligation() {
    let db = TestDb::new().await;
    let (account, _) = setup(&db).await;
    let payment = app_payment(&db, account, "300.00").await;

    // Unconfigured market: no obligation — and the refusal says why.
    let err = file(&db, "zz", account, payment, "300.00", "2026-01-10")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("q-36") || err.to_lowercase().contains("no reimbursement"),
        "the refusal names the blocked regime: {err}"
    );

    // Configured but disabled: still no obligation.
    set_market(
        &db,
        MarketConfig {
            market: "fr".into(),
            enabled: false,
            cap: Some(d("500.00")),
            deadline_days: 30,
            interest_rate: Decimal::ZERO,
        },
    )
    .await;
    assert!(
        file(&db, "fr", account, payment, "300.00", "2026-01-10")
            .await
            .is_err()
    );

    // Enabled: the obligation exists.
    set_market(
        &db,
        MarketConfig {
            market: "fr".into(),
            enabled: true,
            cap: Some(d("500.00")),
            deadline_days: 30,
            interest_rate: Decimal::ZERO,
        },
    )
    .await;
    assert!(
        file(&db, "fr", account, payment, "300.00", "2026-01-10")
            .await
            .is_ok()
    );

    // Nonsense durations and rates are refused.
    assert!(
        reimbursement::set_reimbursement_market(
            &db.pool,
            &MarketConfig {
                market: "de".into(),
                enabled: true,
                cap: None,
                deadline_days: 0,
                interest_rate: Decimal::ZERO
            },
            "policy-team",
        )
        .await
        .is_err()
    );
    assert!(
        reimbursement::set_reimbursement_market(
            &db.pool,
            &MarketConfig {
                market: "de".into(),
                enabled: true,
                cap: None,
                deadline_days: 30,
                interest_rate: d("-0.1")
            },
            "policy-team",
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// S-14: unreimbursed fraud made visible — the deadline clock surfaces
// unresolved claims, and a late payment is audited as late.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn overdue_claims_surface_and_late_payment_is_audited() {
    let db = TestDb::new().await;
    let (account, _) = setup(&db).await;
    set_market(
        &db,
        MarketConfig {
            market: "uk".into(),
            enabled: true,
            cap: Some(d("2000.00")),
            deadline_days: 5,
            interest_rate: Decimal::ZERO,
        },
    )
    .await;
    let payment = app_payment(&db, account, "500.00").await;
    // Filed 2026-01-01 with a 5-day clock: deadline 2026-01-06.
    let claim_id = file(&db, "uk", account, payment, "500.00", "2026-01-01")
        .await
        .unwrap();

    // Before the deadline: nothing overdue.
    assert!(
        reimbursement::overdue_claims(&db.pool, date("2026-01-03"))
            .await
            .unwrap()
            .is_empty()
    );

    // Past it: the unresolved claim surfaces.
    let overdue = reimbursement::overdue_claims(&db.pool, date("2026-01-10"))
        .await
        .unwrap();
    assert_eq!(overdue.len(), 1);
    assert_eq!(overdue[0].id, claim_id);

    // Deciding does not settle the clock while the money is unpaid.
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id,
            outcome: Decision::Upheld,
            decision_basis: None,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        reimbursement::overdue_claims(&db.pool, date("2026-01-10"))
            .await
            .unwrap()
            .len(),
        1
    );

    // Paid late — and the lateness is in the audit (14 days).
    reimbursement::pay_claim(
        &db.pool,
        PayClaimRequest {
            claim_id,
            actor: "fraud-ops".into(),
            on_date: date("2026-01-20"),
        },
    )
    .await
    .unwrap();
    assert!(
        reimbursement::overdue_claims(&db.pool, date("2026-01-25"))
            .await
            .unwrap()
            .is_empty()
    );
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'reimbursement_claim_paid'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(detail["late"], serde_json::json!(true));
    assert_eq!(detail["days_late"], serde_json::json!(14));
}

// ---------------------------------------------------------------------------
// Definition of done (S-13): reimbursement decisions are auditable, and
// the evidence is immutable — nothing re-decides or re-pays.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn decisions_are_auditable_and_immutable() {
    let db = TestDb::new().await;
    let (account, _) = setup(&db).await;
    set_market(&db, uk_market()).await;
    let payment = app_payment(&db, account, "400.00").await;
    let claim_id = file(&db, "uk", account, payment, "400.00", "2026-01-10")
        .await
        .unwrap();
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id,
            outcome: Decision::Upheld,
            decision_basis: None,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();
    reimbursement::pay_claim(
        &db.pool,
        PayClaimRequest {
            claim_id,
            actor: "fraud-ops".into(),
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap();

    // Every step is auditable — the regulator can see the whole decision.
    for action in [
        "reimbursement_market_set",
        "reimbursement_claim_filed",
        "reimbursement_claim_decided",
        "reimbursement_claim_paid",
    ] {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
            .bind(action)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(n >= 1, "{action} is audited");
    }

    // S-13: immutable evidence — the decision stands; nothing re-decides
    // or re-pays.
    assert!(
        reimbursement::decide_claim(
            &db.pool,
            DecideClaimRequest {
                claim_id,
                outcome: Decision::Refused,
                decision_basis: Some("second thoughts".into()),
                actor: "fraud-ops".into(),
            },
        )
        .await
        .is_err()
    );
    assert!(
        reimbursement::pay_claim(
            &db.pool,
            PayClaimRequest {
                claim_id,
                actor: "fraud-ops".into(),
                on_date: date("2026-01-16")
            },
        )
        .await
        .is_err()
    );
    let view = reimbursement::claim_view(&db.pool, claim_id).await.unwrap();
    assert_eq!(view.status, "paid");
}
