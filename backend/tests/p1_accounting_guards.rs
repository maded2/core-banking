#![allow(unused_imports, dead_code)]
//! ATDD Red Suite — Phase 2 / WS 2.1, WS 2.2 & WS 2.3: Multi-tenancy active
//! gate & fail-closed config isolation, idempotency cross-account/divergence &
//! concurrent-replay safety, half-spent batch resume, effective-date ordering
//! tie-breaks, tiered interest & restatement rules, joint-account limits,
//! dormancy reactivation, minor-unit precision, and statement integrity.

mod common;

use std::sync::Arc;

use common::{TestDb, d, date, gbp};
use corebank_backend::money::Currency;
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::batches::{self, BatchItemRequest, SubmitBatchRequest};
use corebank_backend::service::change_authority::{self, SubmitChangeRequest};
use corebank_backend::service::conversion::{self, QuoteRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::fees::{self, EventFeeRequest, FeeKind, SetFeePolicyRequest};
use corebank_backend::service::fraud::{self, FreezeRequest};
use corebank_backend::service::interest::{
    self, AccrualRequest, CapitaliseRequest, RestateRequest, ReversePostingRequest,
};
use corebank_backend::service::lifecycle::{self, CloseAccountRequest, ReactivateRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, CreateTransferScheduleRequest, SubmitPaymentRequest,
};
use corebank_backend::service::statements::{self, StatementRequest};
use corebank_backend::service::tenancy;
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use tokio::sync::Barrier;
use uuid::Uuid;

async fn seed_gbp_payment_rail(db: &TestDb) {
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

#[tokio::test]
async fn same_day_fee_policy_override_selects_latest_and_frozen_accounts_refuse_event_fees() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "500.00").await;

    // Older policy: 5.00 effective 2026-01-01.
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "CURRENT".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Periodic,
            amount: d("5.00"),
            event_name: None,
            condition_below: None,
            disclosure_text: "old monthly fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();

    // Appended override on the same effective_from date: 12.00 (FR-1002).
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "CURRENT".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Periodic,
            amount: d("12.00"),
            event_name: None,
            condition_below: None,
            disclosure_text: "corrected monthly fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();

    let sweep = fees::run_fee_sweep(&db.pool, date("2026-01-31"), "fee-engine")
        .await
        .unwrap();
    assert_eq!(
        sweep.charged[0].amount_settled,
        d("12.00"),
        "same-date fee policy override must pick newest UUIDv7 (id DESC), not oldest (id ASC)"
    );

    // Event fees must respect FR-107 lifecycle: frozen accounts are never charged.
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "CURRENT".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Event,
            amount: d("25.00"),
            event_name: Some("wire_copy".into()),
            condition_below: None,
            disclosure_text: "wire copy fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();

    fraud::freeze_account(
        &db.pool,
        FreezeRequest {
            account_id: acct,
            reason: "compliance freeze".into(),
            scope: "full".into(),
            duration_hours: 48,
            actor: "compliance".into(),
        },
    )
    .await
    .unwrap();

    let frozen_fee = fees::charge_event_fee(
        &db.pool,
        EventFeeRequest {
            account_id: acct,
            event_name: "wire_copy".into(),
            actor: "ops".into(),
            on_date: date("2026-02-01"),
        },
    )
    .await;
    assert!(
        frozen_fee.is_err() || frozen_fee.unwrap().is_none(),
        "FR-107: frozen accounts must not be charged event fees"
    );
}

#[tokio::test]
async fn tiered_interest_rejects_negative_band_and_restate_accrual_refuses_capitalised_month() {
    let db = TestDb::new().await;
    db.seed_product("TIER_NEG", &["GBP"], true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, tier_mode, tiers, effective_from) \
         VALUES ($1, 'TIER_NEG', 'GBP', '0.0365', 'act_365_fixed', 'monthly', 'marginal', $2, '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .bind(serde_json::json!([
        {"up_to": "-100.00", "rate": "0.01000000"},
        {"up_to": null, "rate": "0.03650000"}
    ]))
    .execute(&db.pool)
    .await
    .unwrap();

    let neg_acct = db.open_account("TIER_NEG").await;
    db.fund_cleared(neg_acct, Currency::Gbp, "1000.00").await;
    let neg_accrual = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: neg_acct,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await;
    assert!(
        neg_accrual.is_err(),
        "negative tier 'up_to' must be refused instead of fabricating extra principal"
    );

    // Restating an accrual inside an already-capitalised month must be refused
    // until `reverse_posting` unwinds that posting.
    db.seed_product("SAVINGS", &["GBP"], true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', '0.0365', 'act_365_fixed', 'monthly', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let sav = db.open_account("SAVINGS").await;
    db.fund_cleared(sav, Currency::Gbp, "10000.00").await;
    let jan_acc = interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: sav,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: sav,
            currency: Currency::Gbp,
            period_end: date("2026-01-31"),
            actor: "interest-engine".into(),
        },
    )
    .await
    .unwrap();

    let orphaned_restate = interest::restate_accrual(
        &db.pool,
        RestateRequest {
            account_id: sav,
            currency: Currency::Gbp,
            target_accrual_id: jan_acc.id,
            delta: d("0.50"),
            reason: "backdated deposit".into(),
            actor: "interest-ops".into(),
        },
    )
    .await;
    assert!(
        orphaned_restate.is_err(),
        "restate_accrual on an already-capitalised month must refuse until reverse_posting runs"
    );
}

#[tokio::test]
async fn joint_account_enforces_all_legal_owners_limits_and_excludes_beneficial_only_usage() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;

    let owner_1 = Uuid::now_v7();
    let owner_2 = Uuid::now_v7();

    // Open joint account with owner_1, then add owner_2 as second legal_owner.
    let joint = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner_1,
            beneficial_owners: vec![],
            initial_funding: Some(gbp("1000.00")),
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    sqlx::query(
        "INSERT INTO account_owners (account_id, party_id, role) VALUES ($1, $2, 'legal_owner')",
    )
    .bind(joint)
    .bind(owner_2)
    .execute(&db.pool)
    .await
    .unwrap();

    let dest = db.open_account("CURRENT").await;

    // Cap BOTH owner_1 (1000) and owner_2 (100) — whichever DB heap order
    // returns first, a 250.00 transfer must hit owner_2's 100.00 limit!
    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: "platform".into(),
            customer_id: owner_1,
            scope: LimitScope::PerTransaction,
            reference_currency: Currency::Gbp,
            limit_amount: d("1000.00"),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "risk".into(),
        },
    )
    .await
    .unwrap();
    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: "platform".into(),
            customer_id: owner_2,
            scope: LimitScope::PerTransaction,
            reference_currency: Currency::Gbp,
            limit_amount: d("100.00"),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "risk".into(),
        },
    )
    .await
    .unwrap();

    let joint_over = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: joint,
            to_account: dest,
            money: gbp("250.00"),
            reference: None,
            idempotency_key: "joint-limit-1".into(),
            value_date: date("2026-01-10"),
            actor: "owner-1".into(),
        },
    )
    .await;
    assert!(
        joint_over.is_err(),
        "FR-803: joint account outflow must enforce every legal co-owner's limit, not just one arbitrary row"
    );

    // Beneficial-only ownership must NOT consume a customer's daily_out limit.
    let ben_party = Uuid::now_v7();
    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: "platform".into(),
            customer_id: ben_party,
            scope: LimitScope::DailyOut,
            reference_currency: Currency::Gbp,
            limit_amount: d("100.00"),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "risk".into(),
        },
    )
    .await
    .unwrap();

    let trust_acct = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![ben_party],
            initial_funding: Some(gbp("500.00")),
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let personal_acct = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: ben_party,
            beneficial_owners: vec![],
            initial_funding: Some(gbp("500.00")),
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;

    // Trust account (different legal owner) sends 90.00 GBP.
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: trust_acct,
            to_account: dest,
            money: gbp("90.00"),
            reference: None,
            idempotency_key: "trust-out-90".into(),
            value_date: date("2026-01-10"),
            actor: "trustee".into(),
        },
    )
    .await
    .unwrap();

    // `ben_party`'s own personal account should still have its full 100.00 daily limit!
    let personal_out = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: personal_acct,
            to_account: dest,
            money: gbp("80.00"),
            reference: None,
            idempotency_key: "personal-out-80".into(),
            value_date: date("2026-01-10"),
            actor: "ben".into(),
        },
    )
    .await;
    assert!(
        personal_out.is_ok(),
        "debits from an account where customer is only beneficial_owner must not consume their legal_owner daily_out"
    );
}

#[tokio::test]
async fn reactivated_dormant_account_is_not_immediately_renoticed_and_fractional_jpy_payment_is_rejected()
 {
    let db = TestDb::new().await;
    db.seed_product("MULTI", &["GBP", "JPY"], false).await;

    // 1. Dormancy reactivation restarts the episode clock.
    lifecycle::set_dormancy_setting(
        &db.pool,
        "trigger_inactive_months",
        serde_json::json!(12),
        "policy",
    )
    .await
    .unwrap();
    lifecycle::set_dormancy_setting(
        &db.pool,
        "notice_period_days",
        serde_json::json!(30),
        "policy",
    )
    .await
    .unwrap();

    let acct = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "MULTI".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2025-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;

    let s1 = lifecycle::scan_dormancy(&db.pool, date("2026-02-01"), "dormancy-job")
        .await
        .unwrap();
    assert!(s1.noticed.contains(&acct));

    let s2 = lifecycle::scan_dormancy(&db.pool, date("2026-03-10"), "dormancy-job")
        .await
        .unwrap();
    assert!(s2.made_dormant.contains(&acct));

    lifecycle::reactivate_account(
        &db.pool,
        ReactivateRequest {
            account_id: acct,
            actor: "customer-kyc".into(),
            reason: "customer verified identity".into(),
            on_date: date("2026-03-15"),
        },
    )
    .await
    .unwrap();

    let s3 = lifecycle::scan_dormancy(&db.pool, date("2026-03-16"), "dormancy-job")
        .await
        .unwrap();
    assert!(
        !s3.noticed.contains(&acct),
        "FR-1005: reactivating on 2026-03-15 must restart the dormancy clock, not re-notice the next day"
    );

    // 2. Minor-unit precision on raw-Decimal payment API: JPY allows 0 decimal places (FR-206).
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('JPY', '10:00', '15:00', '12:00', false, 1, 0, 0, 0)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.fund_cleared(acct, Currency::Jpy, "10000").await;
    let jpy_benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Tokyo Supplier".into(),
            currency: "JPY".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    let frac_jpy = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: jpy_benef,
            currency: "JPY".into(),
            amount: d("100.5"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "frac-jpy-1".into(),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        frac_jpy.is_err(),
        "FR-206/BR-01: fractional JPY payment amount (100.5) must be rejected"
    );
}

#[tokio::test]
async fn statements_reject_inverted_dates_unknown_accounts_and_exclude_reversed_withholding() {
    let db = TestDb::new().await;
    db.seed_product("SAVINGS", &["GBP"], true).await;

    // 1. Unknown account must return NotFound, not an empty statement.
    let ghost = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: Uuid::now_v7(),
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await;
    assert!(
        ghost.is_err(),
        "statement() for a nonexistent account_id must return Err(NotFound)"
    );

    let acct = db.open_account("SAVINGS").await;
    db.fund_cleared(acct, Currency::Gbp, "10000.00").await;

    // 2. Inverted period (`from > to`) must be rejected.
    let inverted = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: acct,
            currency: Currency::Gbp,
            from: date("2026-01-31"),
            to: date("2026-01-01"),
        },
    )
    .await;
    assert!(
        inverted.is_err(),
        "statement() with from > to must return Err(Validation)"
    );

    // 3. Reversed interest posting must not remain in `statement.tax_withheld`.
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', '0.0365', 'act_365_fixed', 'monthly', '0.20', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: acct,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    let posting = interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: acct,
            currency: Currency::Gbp,
            period_end: date("2026-01-31"),
            actor: "interest-engine".into(),
        },
    )
    .await
    .unwrap()
    .unwrap();

    interest::reverse_posting(
        &db.pool,
        ReversePostingRequest {
            posting_id: posting.id,
            value_date: date("2026-01-31"),
            reason: "erroneous posting".into(),
            actor: "interest-ops".into(),
        },
    )
    .await
    .unwrap();

    let stmt = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: acct,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        stmt.tax_withheld,
        Decimal::ZERO,
        "reversed interest posting's withholding tax must not remain in statement.tax_withheld"
    );
}
