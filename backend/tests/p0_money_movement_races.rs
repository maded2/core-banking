//! ATDD Red Suite — Phase 1 / WS 1.2: Global lock ordering, outbound payment
//! double-spend & settlement/return races, deposit transition guards, transfer
//! reversal TOCTOU, and atomic credit handling.

mod common;

use std::sync::Arc;

use chrono::Utc;
use common::{TestDb, d, date, gbp};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::credits::{self, CreditOutcome, CreditRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordReturnRequest, RecordSchemeStatusRequest,
    SubmitPaymentRequest,
};
use corebank_backend::service::transfers::{self, ReverseTransferRequest, TransferRequest};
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

async fn add_benef(db: &TestDb, account_id: Uuid) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id,
            name: "Vendor Co".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "20-00-00", "account": "11112222"}),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap()
    .id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_payment_submissions_cannot_overspend_available_balance() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = add_benef(&db, acct).await;

    db.warm_connections(6).await;
    let barrier = Arc::new(Barrier::new(3));
    let mut tasks = Vec::new();
    for i in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            payments::submit_payment(
                &pool,
                SubmitPaymentRequest {
                    account_id: acct,
                    beneficiary_id: benef,
                    currency: "GBP".into(),
                    amount: d("600.00"),
                    reference: Some(format!("RACE-{i}")),
                    instant_requested: false,
                    accept_post_funding: false,
                    idempotency_key: format!("pay-race-{i}"),
                    actor: "customer".into(),
                },
            )
            .await
        }));
    }

    let mut oks = 0;
    for t in tasks {
        if t.await.unwrap().is_ok() {
            oks += 1;
        }
    }
    let view = deposits::balance_view(&db.pool, acct, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        oks, 1,
        "3 × 600.00 against 1000.00 available — only one payment may be accepted"
    );
    assert!(
        view.available >= Decimal::ZERO,
        "available balance must never go negative ({})",
        view.available
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_payment_failures_do_not_double_restore_funding_position() {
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

    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = add_benef(&db, acct).await;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("400.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "fund-race-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    db.warm_connections(4).await;
    let barrier = Arc::new(Barrier::new(2));
    let pool1 = db.pool.clone();
    let b1 = barrier.clone();
    let t1 = tokio::spawn(async move {
        b1.wait().await;
        payments::record_scheme_status(
            &pool1,
            RecordSchemeStatusRequest {
                payment_id: sub.payment_id,
                scheme: "fps".into(),
                scheme_code: "RJCT".into(),
                occurred_at: Utc::now(),
                reason: Some("beneficiary bank rejected".into()),
            },
        )
        .await
        .map(|_| ())
    });

    let pool2 = db.pool.clone();
    let b2 = barrier.clone();
    let t2 = tokio::spawn(async move {
        b2.wait().await;
        payments::fail_payment_for_funding(
            &pool2,
            sub.payment_id,
            "intraday funding withdrawn",
            "treasury-ops",
        )
        .await
    });

    let (r1, r2) = tokio::join!(t1, t2);
    let _ = (r1.unwrap(), r2.unwrap());

    let funded: Decimal =
        sqlx::query_scalar("SELECT available FROM funding_positions WHERE currency = 'GBP'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        funded,
        d("1000.00"),
        "400.00 reserved from 1000.00 must be restored at most once (got {funded})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_payment_returns_credit_account_once() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    let acct = db.open_account("CURRENT").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    let benef = add_benef(&db, acct).await;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: acct,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("300.00"),
            reference: Some("RET-1".into()),
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "pay-ret-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();
    payments::record_scheme_status(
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

    db.warm_connections(6).await;
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for i in 0..3 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            payments::record_payment_return(
                &pool,
                RecordReturnRequest {
                    payment_id: sub.payment_id,
                    reason: format!("account closed at receiver ({i})"),
                    occurred_at: Utc::now(),
                    actor: "scheme-gateway".into(),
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
    let view = deposits::balance_view(&db.pool, acct, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(oks, 1, "only one return may credit the customer");
    assert_eq!(
        view.booked,
        d("1000.00"),
        "duplicate return fabricated money"
    );
}

#[tokio::test]
async fn deposit_hold_and_release_refuse_debit_movements_and_payment_reservations() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    seed_gbp_payment_rail(&db).await;
    let a = db.open_account("CURRENT").await;
    let b = db.open_account("CURRENT").await;
    db.fund_cleared(a, Currency::Gbp, "1000.00").await;
    let benef = add_benef(&db, a).await;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("200.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            idempotency_key: "res-guard-1".into(),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    // Releasing a payment's held debit reservation via `deposits::release_hold`
    // must be refused — otherwise it flips the debit to 'cleared' while the
    // payment is still 'pending'.
    let release_res = deposits::release_hold(&db.pool, sub.reservation_movement_id, "ops").await;
    assert!(
        release_res.is_err(),
        "deposits::release_hold must refuse debit payment-reservation movements"
    );

    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("100.00"),
            reference: None,
            idempotency_key: "xfer-guard-1".into(),
            value_date: date("2026-01-05"),
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    // Holding a cleared transfer debit via `deposits::hold_deposit` must be
    // refused — otherwise moving a cleared debit to 'held' excludes it from
    // booked debits and inflates `booked` by +100.00.
    let hold_debit = deposits::hold_deposit(&db.pool, xfer.debit_movement_id, "test", "ops").await;
    assert!(
        hold_debit.is_err(),
        "deposits::hold_deposit must refuse debit movements"
    );
}

#[tokio::test]
async fn deposit_reversal_refuses_unsettled_and_transfer_credit_movements() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let a = db.open_account("CURRENT").await;
    let b = db.open_account("CURRENT").await;
    db.fund_cleared(a, Currency::Gbp, "1000.00").await;

    // 1. Failed deposit never added to booked balance — cannot be reversed.
    let failed_dep_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO balances (account_id, currency, origin, created_on) \
         VALUES ($1, 'GBP', 'opened', '2026-01-05') ON CONFLICT DO NOTHING",
    )
    .bind(b)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '250.00', 'credit', '2026-01-05', '2026-01-05', \
                 'failed', 'cheque', 'teller')",
    )
    .bind(failed_dep_id)
    .bind(b)
    .execute(&db.pool)
    .await
    .unwrap();

    let rev_failed = deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: failed_dep_id,
            amount: gbp("250.00"),
            reason: "cheque bounced".into(),
            value_date: date("2026-01-06"),
            actor: "ops".into(),
        },
    )
    .await;
    assert!(
        rev_failed.is_err(),
        "reverse_deposit must refuse failed/cancelled deposits"
    );

    // 2. Transfer credit leg must be reversed through `reverse_transfer`,
    // never `reverse_deposit`.
    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("150.00"),
            reference: None,
            idempotency_key: "xfer-leg-1".into(),
            value_date: date("2026-01-05"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    let rev_transfer_leg = deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: xfer.credit_movement_id,
            amount: gbp("150.00"),
            reason: "wrong rail".into(),
            value_date: date("2026-01-06"),
            actor: "ops".into(),
        },
    )
    .await;
    assert!(
        rev_transfer_leg.is_err(),
        "reverse_deposit must refuse reversing an internal transfer's credit leg"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfer_reversal_cannot_drive_destination_negative_under_concurrent_spend_or_reverse_a_reversal()
 {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let a = db.open_account("CURRENT").await;
    let b = db.open_account("CURRENT").await;
    let c = db.open_account("CURRENT").await;
    db.fund_cleared(a, Currency::Gbp, "1000.00").await;

    let xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("500.00"),
            reference: None,
            idempotency_key: "orig-xfer-1".into(),
            value_date: date("2026-01-05"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    // Race: `b` spends all 500.00 to `c` while ops reverses `a -> b` (500.00).
    db.warm_connections(4).await;
    let barrier = Arc::new(Barrier::new(2));
    let pool_spend = db.pool.clone();
    let b1 = barrier.clone();
    let spend_task = tokio::spawn(async move {
        b1.wait().await;
        transfers::transfer(
            &pool_spend,
            TransferRequest {
                from_account: b,
                to_account: c,
                money: gbp("500.00"),
                reference: None,
                idempotency_key: "b-spend-500".into(),
                value_date: date("2026-01-06"),
                actor: "bob".into(),
            },
        )
        .await
    });

    let pool_rev = db.pool.clone();
    let b2 = barrier.clone();
    let orig_debit = xfer.debit_movement_id;
    let rev_task = tokio::spawn(async move {
        b2.wait().await;
        transfers::reverse_transfer(
            &pool_rev,
            ReverseTransferRequest {
                original_debit_movement_id: orig_debit,
                reason: "mistaken transfer".into(),
                value_date: date("2026-01-06"),
                actor: "ops".into(),
            },
        )
        .await
    });

    let (spend_res, rev_res) = tokio::join!(spend_task, rev_task);
    let spend_ok = spend_res.unwrap().is_ok();
    let rev_out = rev_res.unwrap();
    assert!(
        !(spend_ok && rev_out.is_ok()),
        "destination spend and full transfer reversal cannot both succeed on 500.00"
    );

    let b_view = deposits::balance_view(&db.pool, b, Currency::Gbp)
        .await
        .unwrap();
    assert!(
        b_view.booked >= Decimal::ZERO && b_view.available >= Decimal::ZERO,
        "FR-509: destination balance must never go negative (booked={}, available={})",
        b_view.booked,
        b_view.available
    );

    // Also verify a reversal movement cannot itself be reversed again.
    let xfer2 = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: gbp("100.00"),
            reference: None,
            idempotency_key: "orig-xfer-2".into(),
            value_date: date("2026-01-07"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();
    let rev2 = transfers::reverse_transfer(
        &db.pool,
        ReverseTransferRequest {
            original_debit_movement_id: xfer2.debit_movement_id,
            reason: "duplicate".into(),
            value_date: date("2026-01-07"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let rev_of_rev = transfers::reverse_transfer(
        &db.pool,
        ReverseTransferRequest {
            original_debit_movement_id: rev2.reversal_debit_id,
            reason: "reversing the reversal".into(),
            value_date: date("2026-01-08"),
            actor: "ops".into(),
        },
    )
    .await;
    assert!(
        rev_of_rev.is_err(),
        "a transfer-reversal movement must not be reversible again"
    );
}

#[tokio::test]
async fn self_transfer_is_refused_and_deposit_ensures_balance_row_exists() {
    let db = TestDb::new().await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let a = db.open_account("CURRENT").await;
    db.fund_cleared(a, Currency::Gbp, "500.00").await;

    let self_xfer = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: a,
            money: gbp("50.00"),
            reference: None,
            idempotency_key: "self-xfer-1".into(),
            value_date: date("2026-01-05"),
            actor: "alice".into(),
        },
    )
    .await;
    assert!(
        self_xfer.is_err(),
        "transfer from an account to itself must be refused"
    );

    // Product expands to EUR after opening; depositing EUR must create the
    // `balances` row so `SELECT 1 FROM balances ... FOR UPDATE` locks it.
    sqlx::query(
        "UPDATE products SET eligible_currencies = ARRAY['GBP', 'EUR'] WHERE code = 'CURRENT'",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let eur_dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: a,
            money: Money::new(d("200.00"), Currency::Eur).unwrap(),
            channel: "wire".into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            idempotency_key: "eur-post-expand".into(),
            actor: "teller".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, eur_dep.id, "sys")
        .await
        .unwrap();

    let bal_rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM balances WHERE account_id = $1 AND currency = 'EUR'",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        bal_rows, 1,
        "deposits::deposit must ensure a balances row exists for FOR UPDATE serialization"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credit_preserves_reference_and_concurrent_autocreate_credits_do_not_crash() {
    let db = TestDb::with_max_connections(12).await;
    db.seed_product("CURRENT", &["GBP"], false).await;
    let a = db.open_account("CURRENT").await;

    // 1. Remittance reference must survive `credits::credit` (FR-412).
    let outcome = credits::credit(
        &db.pool,
        CreditRequest {
            account_id: a,
            money: gbp("125.00"),
            channel: "inbound-fps".into(),
            counterparty: Some("Employer".into()),
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            reference: Some("PAYROLL-JAN".into()),
            idempotency_key: "cred-ref-1".into(),
            actor: "router".into(),
        },
    )
    .await
    .unwrap();

    let mid = match outcome {
        CreditOutcome::Applied { movement_id, .. } => movement_id,
        other => panic!("expected Applied, got {other:?}"),
    };
    let stored_ref: Option<String> =
        sqlx::query_scalar("SELECT reference FROM movements WHERE id = $1")
            .bind(mid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        stored_ref.as_deref(),
        Some("PAYROLL-JAN"),
        "FR-412: credits::credit must persist CreditRequest.reference on the movement"
    );

    // 2. Concurrent credits auto-creating EUR balance must both succeed without PK crash.
    sqlx::query(
        "UPDATE products SET eligible_currencies = ARRAY['GBP', 'EUR'] WHERE code = 'CURRENT'",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    db.warm_connections(4).await;
    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    for i in 0..2 {
        let pool = db.pool.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            credits::credit(
                &pool,
                CreditRequest {
                    account_id: a,
                    money: Money::new(d("50.00"), Currency::Eur).unwrap(),
                    channel: "sepa".into(),
                    counterparty: None,
                    value_date: date("2026-01-11"),
                    booking_date: date("2026-01-11"),
                    reference: Some(format!("SEPA-{i}")),
                    idempotency_key: format!("eur-auto-{i}"),
                    actor: "router".into(),
                },
            )
            .await
        }));
    }

    for t in tasks {
        let res = t.await.unwrap();
        assert!(
            res.is_ok(),
            "concurrent auto-create balance credits must not fail with PK collision: {res:?}"
        );
    }
}
