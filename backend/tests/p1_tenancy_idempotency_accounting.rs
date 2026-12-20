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
async fn suspended_tenant_cannot_execute_transfers_or_governance_changes() {
    let db = TestDb::new().await;
    tenancy::register_tenant(&db.pool, "acme", "Acme Bank", "ops")
        .await
        .unwrap();
    db.seed_tenant_product("acme", "CURRENT", &["GBP"], false)
        .await;

    let a1 = accounts::open_account_in_tenant(
        &db.pool,
        "acme",
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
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
    let a2 = accounts::open_account_in_tenant(
        &db.pool,
        "acme",
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;

    tenancy::set_tenant_status(&db.pool, "acme", "suspended", "regulator-ops")
        .await
        .unwrap();

    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a1,
            to_account: a2,
            money: gbp("100.00"),
            reference: None,
            idempotency_key: "susp-xfer-1".into(),
            value_date: date("2026-01-05"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        xfer.is_err(),
        "FR-1008: accounts under a suspended tenant must not move money"
    );

    let gov = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "disclosure".into(),
            payload: serde_json::json!({
                "doc_type": "terms",
                "version": 1,
                "text": "updated",
                "effective_from": "2026-02-01",
            }),
            maker: "acme-admin".into(),
            why: "update while suspended".into(),
        },
    )
    .await;
    assert!(
        gov.is_err(),
        "FR-1008: suspended tenants must not apply configuration changes"
    );
}

#[tokio::test]
async fn cross_tenant_residual_payout_and_cross_tenant_transfer_schedule_are_refused() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    tenancy::register_tenant(&db.pool, "acme", "Acme Bank", "ops")
        .await
        .unwrap();
    db.seed_tenant_product("acme", "CURRENT", &["GBP"], false)
        .await;

    let platform_acct = db.open_account("CURRENT").await;
    db.fund_cleared(platform_acct, Currency::Gbp, "250.00")
        .await;

    let acme_acct = accounts::open_account_in_tenant(
        &db.pool,
        "acme",
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;

    let cross_sched = payments::create_transfer_schedule(
        &db.pool,
        CreateTransferScheduleRequest {
            account_id: platform_acct,
            to_account: acme_acct,
            currency: "GBP".into(),
            amount: d("50.00"),
            frequency: "monthly".into(),
            next_run_date: date("2026-02-01"),
            reference: None,
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        cross_sched.is_err(),
        "TR-17: create_transfer_schedule must refuse cross-tenant destinations"
    );

    let cross_close = lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: platform_acct,
            residual_account: Some(acme_acct),
            actor: "ops".into(),
            on_date: date("2026-01-20"),
        },
    )
    .await;
    assert!(
        cross_close.is_err(),
        "TR-17/FR-1008: close_account must refuse paying residual across tenant boundaries"
    );
}

#[tokio::test]
async fn non_platform_tenant_fails_closed_without_own_fx_rates_and_payment_configs() {
    let db = TestDb::new().await;
    // Seed FX rate and payment config ONLY on the implicit 'platform' tenant.
    seed_gbp_payment_rail(&db).await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', '1.17')")
        .execute(&db.pool)
        .await
        .unwrap();

    tenancy::register_tenant(&db.pool, "baas-1", "BaaS Partner 1", "ops")
        .await
        .unwrap();
    db.seed_tenant_product("baas-1", "WALLET", &["GBP", "EUR"], false)
        .await;

    let baas_acct = accounts::open_account_in_tenant(
        &db.pool,
        "baas-1",
        OpenAccountRequest {
            product_code: "WALLET".into(),
            legal_owner: Uuid::now_v7(),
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

    let fx_leak = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: baas_acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: Decimal::ZERO,
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        fx_leak.is_err(),
        "FR-1008: tenant 'baas-1' must not silently inherit 'platform' fx_rates"
    );

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: baas_acct,
            name: "Merchant".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    let pay_leak = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: baas_acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("50.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "baas-pay-1".into(),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        pay_leak.is_err(),
        "FR-1008: tenant 'baas-1' must not silently inherit 'platform' payment_configs"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idempotency_rejects_cross_account_reuse_and_payload_divergence_while_replaying_concurrent_duplicates()
 {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let acct_a = db.open_account("CURRENT").await;
    let acct_b = db.open_account("CURRENT").await;

    let _m1 = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct_a,
            money: gbp("100.00"),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "shared-idem-key".into(),
            actor: "teller".into(),
        },
    )
    .await
    .unwrap();

    // 1. Different account in same tenant reusing the key must be refused (no cross-account data leak).
    let cross_acct = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct_b,
            money: gbp("100.00"),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "shared-idem-key".into(),
            actor: "teller".into(),
        },
    )
    .await;
    assert!(
        cross_acct.is_err(),
        "reusing another account's idempotency_key must be refused, not leak acct_a's movement"
    );

    // 2. Same account, same key, DIFFERENT amount must be refused.
    let divergent = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: acct_a,
            money: gbp("999.00"),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            idempotency_key: "shared-idem-key".into(),
            actor: "teller".into(),
        },
    )
    .await;
    assert!(
        divergent.is_err(),
        "replaying an idempotency_key with a different amount must be refused"
    );

    // 3. Simultaneous identical requests must all succeed with the same movement ID (no 23505 Error::Db).
    db.warm_connections(6).await;
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            deposits::deposit(
                &pool,
                DepositRequest {
                    account_id: acct_a,
                    money: gbp("250.00"),
                    channel: "wire".into(),
                    counterparty: None,
                    value_date: date("2026-01-11"),
                    booking_date: date("2026-01-11"),
                    source_of_funds: None,
                    idempotency_key: "concurrent-exact-replay".into(),
                    actor: "teller".into(),
                },
            )
            .await
        }));
    }

    let mut ids = Vec::new();
    for h in handles {
        let m = h
            .await
            .unwrap()
            .expect("concurrent duplicate idempotent requests must replay cleanly instead of failing with 23505");
        ids.push(m.id);
    }
    assert!(ids.windows(2).all(|w| w[0] == w[1]));
}

#[tokio::test]
async fn interrupted_half_spent_payment_batch_resumes_remaining_items_without_whole_batch_balance_refusal()
 {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;

    let acct = db.open_account("CURRENT").await;
    // Account starts with 300.00 GBP — exact coverage for [200.00, 100.00].
    db.fund_cleared(acct, Currency::Gbp, "300.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Payroll Recipient".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "corp".into(),
        },
    )
    .await
    .unwrap()
    .id;

    let batch_id = Uuid::now_v7();
    // Simulate crash after item 0 (200.00) was submitted (leaving 100.00 available)
    // while item 1 (100.00) is still 'pending'.
    let sub0 = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("200.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: format!("batch-item-{batch_id}-0"),
            actor: "corp".into(),
        },
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO operations (tenant_key, idempotency_key, kind, result) \
         VALUES ('platform', 'half-spent-batch', 'payment_batch', \
                 jsonb_build_object('status', 'in_progress', 'batch_id', $1::text))",
    )
    .bind(batch_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_batches (id, account_id, currency, status, item_count, created_by) \
         VALUES ($1, $2, 'GBP', 'open', 2, 'corp')",
    )
    .bind(batch_id)
    .bind(acct)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_batch_items (id, batch_id, seq, beneficiary_id, amount, outcome, payment_id) \
         VALUES ($1, $2, 0, $3, '200.00', 'submitted', $4), \
                ($5, $2, 1, $3, '100.00', 'pending', NULL)",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(benef)
    .bind(sub0.payment_id)
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let resumed = batches::submit_batch(
        &db.pool,
        SubmitBatchRequest {
            account_id: acct,
            currency: "GBP".into(),
            idempotency_key: "half-spent-batch".into(),
            items: vec![
                BatchItemRequest {
                    beneficiary_id: benef,
                    amount: d("200.00"),
                    reference: None,
                },
                BatchItemRequest {
                    beneficiary_id: benef,
                    amount: d("100.00"),
                    reference: None,
                },
            ],
            actor: "corp".into(),
        },
    )
    .await
    .expect(
        "TR-14/TR-21: resuming a half-spent batch must check operations before whole-batch funds",
    );

    assert_eq!(resumed.submitted_count, 2);
    assert_eq!(resumed.total_amount, d("300.00"));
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
