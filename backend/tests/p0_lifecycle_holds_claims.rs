//! ATDD Red Suite — Phase 1 / WS 1.3: Account closure fund-destruction &
//! double-payout races, multi-hold & movement-hold release bugs, reimbursement
//! cap-splitting / failed-payment claims, dispute multiplication, and parallel
//! interest-reversal / fee-waiver races.

mod common;

use std::sync::Arc;

use chrono::Utc;
use common::{TestDb, d, date, gbp};
use corebank_backend::money::Currency;
use corebank_backend::service::deposits;
use corebank_backend::service::disputes::{self, ProvisionalCreditRequest, RaiseDisputeRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest, WaiveFeeRequest};
use corebank_backend::service::fraud::{self, FreezeRequest};
use corebank_backend::service::interest::{
    self, AccrualRequest, CapitaliseRequest, ReversePostingRequest,
};
use corebank_backend::service::lifecycle::{self, CloseAccountRequest};
use corebank_backend::service::migration::{
    self, OpenItemKind, ReceiveBookRequest, StageOpenItemRequest, StageOpeningRequest,
};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};
use corebank_backend::service::reimbursement::{
    self, DecideClaimRequest, Decision, FileClaimRequest, MarketConfig, PayClaimRequest,
};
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
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed'), ('fps', 'RJCT', 'failed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn migrate_account_with_hold(db: &TestDb, opening: &str, hold: &str) -> (Uuid, Uuid) {
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy Core".into(),
            cutover_date: date("2026-01-15"),
            mapping_version: "v1".into(),
            actor: "migration-ops".into(),
        },
    )
    .await
    .unwrap();

    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-HOLD-1".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d(opening),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();

    migration::stage_open_item(
        &db.pool,
        StageOpenItemRequest {
            batch_id: batch,
            kind: OpenItemKind::Hold,
            source_account_id: "SRC-HOLD-1".into(),
            payload: serde_json::json!({
                "currency": "GBP",
                "amount": hold,
                "reason": "carried compliance hold",
                "expiry_days": 3650,
            }),
        },
    )
    .await
    .unwrap();

    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "source did not supply control totals",
        "migration-ops",
    )
    .await
    .unwrap();

    migration::commit_batch(&db.pool, batch, "migration-ops")
        .await
        .unwrap();

    let acct_id: Uuid = sqlx::query_scalar(
        "SELECT account_id FROM migration_openings WHERE batch_id = $1 AND source_account_id = 'SRC-HOLD-1'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let hold_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM hold_details WHERE account_id = $1 AND kind = 'migration_hold'",
    )
    .bind(acct_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    (acct_id, hold_id)
}

#[tokio::test]
async fn closing_account_with_carried_migration_hold_cancels_debit_and_pays_full_residual() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let (migrated_acct, _) = migrate_account_with_hold(&db, "1000.00", "300.00").await;
    let receiver = db.open_account("CURRENT").await;

    let before = deposits::balance_view(&db.pool, migrated_acct, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(before.booked, d("1000.00"));
    assert_eq!(before.available, d("700.00"));

    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: migrated_acct,
            residual_account: Some(receiver),
            actor: "ops".into(),
            on_date: date("2026-01-20"),
        },
    )
    .await
    .unwrap();

    let receiver_view = deposits::balance_view(&db.pool, receiver, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        receiver_view.booked,
        d("1000.00"),
        "releasing a migration_hold debit on closure must cancel it, paying the full 1000.00 booked residual (not 700.00)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_account_closures_pay_residual_once_and_restore_pending_payment_funding() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    sqlx::query(
        "INSERT INTO funding_positions (currency, route_confirmed, partner, available) \
         VALUES ('GBP', true, 'ClearBank', '1000.00')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let closing = db.open_account("CURRENT").await;
    let receiver = db.open_account("CURRENT").await;
    db.fund_cleared(closing, Currency::Gbp, "1000.00").await;

    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: closing,
            name: "Payee".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: closing,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("250.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "close-fund-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    db.warm_connections(6).await;
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for i in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            lifecycle::close_account(
                &pool,
                CloseAccountRequest {
                    account_id: closing,
                    residual_account: Some(receiver),
                    actor: format!("ops-{i}"),
                    on_date: date("2026-01-20"),
                },
            )
            .await
        }));
    }

    let mut oks = 0;
    for h in handles {
        if h.await.unwrap().is_ok() {
            oks += 1;
        }
    }
    assert_eq!(oks, 1, "only one concurrent close_account call may succeed");

    let receiver_booked = deposits::balance_view(&db.pool, receiver, Currency::Gbp)
        .await
        .unwrap()
        .booked;
    assert_eq!(
        receiver_booked,
        d("1000.00"),
        "residual must be paid out exactly once"
    );

    let funded: Decimal =
        sqlx::query_scalar("SELECT available FROM funding_positions WHERE currency = 'GBP'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        funded,
        d("1000.00"),
        "failing pending payments during close_account must restore reserved treasury funding"
    );
}

#[tokio::test]
async fn releasing_multiple_fraud_holds_completes_deferred_payment_and_releasing_migration_hold_restores_availability()
 {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;

    // 1. Multi-hold deferred payment completion.
    fraud::set_fraud_setting(
        &db.pool,
        "first_time_beneficiary_hold",
        serde_json::json!(true),
        "risk-ops",
    )
    .await
    .unwrap();
    fraud::set_fraud_setting(
        &db.pool,
        "unusual_amount_thresholds",
        serde_json::json!({"GBP": "100.00"}),
        "risk-ops",
    )
    .await
    .unwrap();

    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "High Value First Time".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("500.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "multi-hold-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        sub.fraud_holds.len(),
        2,
        "two distinct fraud holds must fire"
    );

    // Scheme settles while both holds are active -> completion is deferred.
    let deferred = payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(deferred.state, "pending");

    fraud::release_hold(&db.pool, sub.fraud_holds[0], "fraud-analyst-1")
        .await
        .unwrap();
    fraud::release_hold(&db.pool, sub.fraud_holds[1], "fraud-analyst-2")
        .await
        .unwrap();

    let pay_status: String = sqlx::query_scalar("SELECT status FROM payments WHERE id = $1")
        .bind(sub.payment_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        pay_status, "completed",
        "releasing the final hold on a multi-hold payment must finalize deferred completion"
    );

    // 2. Releasing a movement-linked migration_hold via `fraud::release_hold`
    // must restore available balance.
    let (mig_acct, mig_hold_id) = migrate_account_with_hold(&db, "1000.00", "200.00").await;
    fraud::release_hold(&db.pool, mig_hold_id, "compliance-ops")
        .await
        .unwrap();
    let after = deposits::balance_view(&db.pool, mig_acct, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        after.available,
        d("1000.00"),
        "releasing a migration_hold must cancel the held debit movement and restore availability"
    );
}

#[tokio::test]
async fn first_time_beneficiary_hold_not_bypassed_by_failed_probe_and_freeze_refuses_closed_account()
 {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    fraud::set_fraud_setting(
        &db.pool,
        "first_time_beneficiary_hold",
        serde_json::json!(true),
        "risk-ops",
    )
    .await
    .unwrap();

    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "2000.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Untrusted Payee".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    // Attacker sends 1.00 probe payment which fails ('RJCT'),
    // then immediately sends 900.00 — a failed payment must NOT clear first_time_beneficiary.
    let probe = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("1.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "probe-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: probe.payment_id,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: Utc::now(),
            reason: Some("probe failed".into()),
        },
    )
    .await
    .unwrap();

    let main_pay = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("900.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "attack-900".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        !main_pay.fraud_holds.is_empty(),
        "an uncompleted/held probe payment must not clear first-time-beneficiary status"
    );

    // Closed account cannot be frozen (and later unfrozen back to 'open').
    let empty_acct = db.open_account("CURRENT").await;
    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: empty_acct,
            residual_account: None,
            actor: "ops".into(),
            on_date: date("2026-01-10"),
        },
    )
    .await
    .unwrap();

    let freeze_closed = fraud::freeze_account(
        &db.pool,
        FreezeRequest {
            account_id: empty_acct,
            reason: "late alert".into(),
            scope: "full".into(),
            duration_hours: 24,
            actor: "risk-ops".into(),
        },
    )
    .await;
    assert!(
        freeze_closed.is_err(),
        "closed accounts are terminal and must not transition to frozen"
    );
}

#[tokio::test]
async fn reimbursement_refuses_failed_payments_and_prevents_duplicate_claim_cap_splitting() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;

    reimbursement::set_reimbursement_market(
        &db.pool,
        &MarketConfig {
            market: "uk".into(),
            enabled: true,
            cap: Some(d("500.00")),
            deadline_days: 5,
            interest_rate: Decimal::ZERO,
        },
        "policy",
    )
    .await
    .unwrap();

    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "2000.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: acct,
            name: "Scammer".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id;

    // 1. Failed payment never settled — cannot be reimbursed!
    let failed_sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("400.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "failed-claim-pay".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: failed_sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: Utc::now(),
            reason: Some("rejected".into()),
        },
    )
    .await
    .unwrap();

    let failed_claim = reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: "uk".into(),
            account_id: acct,
            payment_id: failed_sub.payment_id,
            amount_claimed: d("400.00"),
            vulnerability_indicators: vec![],
            raised_by: "customer".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await;
    assert!(
        failed_claim.is_err(),
        "reimbursement::file_claim must refuse payments that are not completed"
    );

    // 2. Completed 800.00 payment under a 500.00 market cap: filing two
    // 500.00 claims must not pay out 1000.00!
    let completed_sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("800.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "completed-claim-pay".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: completed_sub.payment_id,
            scheme: "fps".into(),
            scheme_code: "ACSC".into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap();

    let c1 = reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: "uk".into(),
            account_id: acct,
            payment_id: completed_sub.payment_id,
            amount_claimed: d("500.00"),
            vulnerability_indicators: vec![],
            raised_by: "customer".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await
    .unwrap();
    reimbursement::decide_claim(
        &db.pool,
        DecideClaimRequest {
            claim_id: c1,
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
            claim_id: c1,
            actor: "fraud-ops".into(),
            on_date: date("2026-01-13"),
        },
    )
    .await
    .unwrap();

    let second_claim = reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: "uk".into(),
            account_id: acct,
            payment_id: completed_sub.payment_id,
            amount_claimed: d("500.00"),
            vulnerability_indicators: vec![],
            raised_by: "customer".into(),
            on_date: date("2026-01-13"),
        },
    )
    .await;
    assert!(
        second_claim.is_err(),
        "S-13: duplicate claims on the same payment must not split around the market cap or over-reimburse"
    );
}

#[tokio::test]
async fn disputes_refuse_credit_movements_and_duplicate_disputes_on_same_debit() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let a = db.open_account("CURRENT").await;
    let b = db.open_account("CURRENT").await;
    let credit_mov = db.fund_cleared(a, Currency::Gbp, "500.00").await;

    let credit_dispute = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: credit_mov,
            raised_by: "customer".into(),
            reason: "disputing my own deposit".into(),
            on_date: date("2026-01-10"),
        },
    )
    .await;
    assert!(
        credit_dispute.is_err(),
        "raise_dispute must refuse credit movements"
    );

    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("200.00"),
            reference: None,
            idempotency_key: "disp-xfer-1".into(),
            value_date: date("2026-01-10"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    let d1 = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: xfer.debit_movement_id,
            raised_by: "customer".into(),
            reason: "unauthorised transfer".into(),
            on_date: date("2026-01-11"),
        },
    )
    .await
    .unwrap();
    disputes::issue_provisional_credit(
        &db.pool,
        ProvisionalCreditRequest {
            dispute_id: d1,
            amount: d("200.00"),
            actor: "disputes-ops".into(),
            on_date: date("2026-01-11"),
        },
    )
    .await
    .unwrap();

    let dup_dispute = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: xfer.debit_movement_id,
            raised_by: "customer".into(),
            reason: "second dispute for double provisional credit".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await;
    assert!(
        dup_dispute.is_err(),
        "raising a second active dispute on the same debit movement must be refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_interest_posting_reversals_and_parallel_fee_waivers_execute_once() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("SAVINGS", &["GBP"], true).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, 'SAVINGS', 'GBP', '0.0365', 'act_365_fixed', 'monthly', '0', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

    let acct = db.open_account("SAVINGS").await;
    db.fund_cleared(acct, Currency::Gbp, "10000.00").await;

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

    db.warm_connections(6).await;
    let barrier = Arc::new(Barrier::new(3));
    let mut rev_tasks = Vec::new();
    for i in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        let pid = posting.id;
        rev_tasks.push(tokio::spawn(async move {
            b.wait().await;
            interest::reverse_posting(
                &pool,
                ReversePostingRequest {
                    posting_id: pid,
                    value_date: date("2026-02-01"),
                    reason: format!("restatement-{i}"),
                    actor: "interest-ops".into(),
                },
            )
            .await
        }));
    }
    let mut rev_oks = 0;
    for t in rev_tasks {
        if t.await.unwrap().is_ok() {
            rev_oks += 1;
        }
    }
    assert_eq!(
        rev_oks, 1,
        "parallel interest::reverse_posting must debit at most once"
    );

    // Parallel fee waivers on one charged fee.
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "SAVINGS".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Periodic,
            amount: d("10.00"),
            event_name: None,
            condition_below: None,
            disclosure_text: "monthly fee".into(),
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
    let fee_mid = sweep.charged[0].movement_id;

    db.warm_connections(6).await;
    let barrier2 = Arc::new(Barrier::new(3));
    let mut waive_tasks = Vec::new();
    for i in 0..3 {
        let pool = db.pool.clone();
        let b = barrier2.clone();
        waive_tasks.push(tokio::spawn(async move {
            b.wait().await;
            fees::waive_fee(
                &pool,
                WaiveFeeRequest {
                    fee_movement_id: fee_mid,
                    actor: format!("ops-{i}"),
                    reason: "goodwill".into(),
                    on_date: date("2026-02-02"),
                },
            )
            .await
        }));
    }
    let mut waive_oks = 0;
    for t in waive_tasks {
        if t.await.unwrap().is_ok() {
            waive_oks += 1;
        }
    }
    assert_eq!(
        waive_oks, 1,
        "parallel fees::waive_fee must credit at most once"
    );
}
