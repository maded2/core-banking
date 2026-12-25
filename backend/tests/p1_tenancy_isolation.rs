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
