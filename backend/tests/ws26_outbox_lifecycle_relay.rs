//! WS 2.6 — transactional outbox: payments, suspense, disputes, closure, fraud, and relay.
#![allow(unused_imports)]

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::conversion::{
    self, CrossCurrencyTransferRequest, ExecuteRequest, QuoteRequest,
};
use corebank_backend::service::credits::{self, ResolveSuspenseRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::disputes::{self, ProvisionalCreditRequest, RaiseDisputeRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest, WaiveFeeRequest};
use corebank_backend::service::interest::{
    self, AccrualRequest, CapitaliseRequest, ReversePostingRequest,
};
use corebank_backend::service::lifecycle::{self, CloseAccountRequest};
use corebank_backend::service::migration::{
    self, OpenItemKind, ReceiveBookRequest, StageOpenItemRequest, StageOpeningRequest,
};
use corebank_backend::service::outbox;
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordReturnRequest, RecordSchemeStatusRequest,
    SubmitPaymentRequest,
};
use corebank_backend::service::reimbursement::{
    self, DecideClaimRequest, Decision, FileClaimRequest, MarketConfig, PayClaimRequest,
};
use corebank_backend::service::transfers::{self, TransferRequest};

use common::outbox_helpers::{
    clear, d, date, deposit, open_acct, payloads, seed_interest_product, seed_product, seed_rate,
    xfer,
};

// ---------------------------------------------------------------------------
// TR-08: a payment's reservation rides the submitting transaction, linked
// to its payment; a return rides too.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn payment_reservations_and_returns_ride_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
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
         VALUES ('fps', 'ACSC', 'completed')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: b,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let res: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'payment-reservation'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(res["status"], "held");
    assert_eq!(
        res["payment_id"],
        serde_json::json!(sub.payment_id.to_string())
    );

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
    payments::record_payment_return(
        &db.pool,
        RecordReturnRequest {
            payment_id: sub.payment_id,
            reason: "beneficiary bank could not apply the payment".into(),
            occurred_at: Utc::now(),
            actor: "scheme-interface".into(),
        },
    )
    .await
    .unwrap();
    let ret: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM event_outbox WHERE event_type = 'payment-return'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(ret["direction"], "credit");
    assert_eq!(
        ret["payment_id"],
        serde_json::json!(sub.payment_id.to_string())
    );
}

// ---------------------------------------------------------------------------
// TR-08: resolving a held suspense entry rides the stream — the credit
// that lands is linked to the entry it resolves.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn suspense_resolution_rides_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let sid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO suspense (id, account_id, currency, amount, value_date, \
         reason, status) \
         VALUES ($1, $2, 'GBP', $3, $4, $5, 'held')",
    )
    .bind(sid)
    .bind(a)
    .bind(d("40.00"))
    .bind(date("2026-01-10"))
    .bind("unresolved incoming credit")
    .execute(&db.pool)
    .await
    .unwrap();
    credits::resolve_suspense(
        &db.pool,
        ResolveSuspenseRequest {
            suspense_id: sid,
            actor: "ops".into(),
            apply: true,
            on_date: date("2026-02-02"),
        },
    )
    .await
    .unwrap();
    let ev: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'suspense-resolution'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ev["suspense_id"], serde_json::json!(sid.to_string()));
    assert_eq!(ev["direction"], "credit");
}

// ---------------------------------------------------------------------------
// TR-08: a dispute's provisional credit rides the stream — linked to the
// dispute it answers.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_disputes_provisional_credit_rides_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let a = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let b = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    let t = xfer(&db, a, b, "200.00").await;
    let dispute_id = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: t.debit_movement_id,
            raised_by: "customer".into(),
            reason: "goods not received".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await
    .unwrap();
    disputes::issue_provisional_credit(
        &db.pool,
        ProvisionalCreditRequest {
            dispute_id,
            amount: d("100.00"),
            actor: "ops".into(),
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap();
    let ev: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox \
         WHERE event_type = 'dispute-provisional-credit'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ev["dispute_id"], serde_json::json!(dispute_id.to_string()));
    assert_eq!(ev["direction"], "credit");
}

// ---------------------------------------------------------------------------
// TR-08: closure payouts ride the stream — both legs for an open receiver,
// and the dormant route names the suspense entry it lands in (FR-312).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn closure_payouts_and_dormant_routing_ride_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let r = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "500.00", "opening").await;
    clear(&db, m).await;
    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: a,
            residual_account: Some(r),
            actor: "ops".into(),
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    let evs: Vec<serde_json::Value> = payloads(
        &db,
        "SELECT payload::text FROM event_outbox \
         WHERE event_type = 'account-closure' ORDER BY seq",
    )
    .await;
    assert_eq!(evs.len(), 2, "debit and credit legs");
    assert_eq!(evs[0]["direction"], "debit");
    assert_eq!(evs[1]["direction"], "credit");
    assert_eq!(evs[0]["counterpart_movement_id"], evs[1]["movement_id"]);
    assert_eq!(evs[1]["counterpart_movement_id"], evs[0]["movement_id"]);

    // The dormant route: the residual leaves through suspense, and the
    // event names the entry it lands in.
    let a2 = open_acct(&db, "CURRENT").await;
    let r2 = open_acct(&db, "CURRENT").await;
    let m2 = deposit(&db, a2, "300.00", "opening").await;
    clear(&db, m2).await;
    sqlx::query("UPDATE accounts SET status = 'dormant' WHERE id = $1")
        .bind(r2)
        .execute(&db.pool)
        .await
        .unwrap();
    lifecycle::close_account(
        &db.pool,
        CloseAccountRequest {
            account_id: a2,
            residual_account: Some(r2),
            actor: "ops".into(),
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    let routed: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox \
         WHERE event_type = 'account-closure' AND payload ? 'suspense_id'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(routed["direction"], "debit");
    assert!(routed["suspense_id"].as_str().is_some());
    assert!(routed["receiving_account"].as_str().is_some());
}

// ---------------------------------------------------------------------------
// TR-08: a fraud reimbursement rides the stream — linked to the claim it
// pays out.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn fraud_reimbursement_rides_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP"]).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "SAVINGS").await;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: b,
            currency: "GBP".into(),
            amount: d("800.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
         VALUES ('fps', 'ACSC', 'completed') ON CONFLICT (scheme, scheme_code) DO NOTHING",
    )
    .execute(&db.pool)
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
    reimbursement::set_reimbursement_market(
        &db.pool,
        &MarketConfig {
            market: "uk".into(),
            enabled: true,
            cap: Some(d("1000.00")),
            deadline_days: 30,
            interest_rate: Decimal::ZERO,
        },
        "policy-team",
    )
    .await
    .unwrap();
    let claim_id = reimbursement::file_claim(
        &db.pool,
        FileClaimRequest {
            market: "uk".into(),
            account_id: a,
            payment_id: sub.payment_id,
            amount_claimed: d("800.00"),
            vulnerability_indicators: vec!["elderly customer".into()],
            raised_by: "customer".into(),
            on_date: date("2026-01-20"),
        },
    )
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
            on_date: date("2026-01-21"),
        },
    )
    .await
    .unwrap();
    let ev: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'fraud-reimbursement'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ev["claim_id"], serde_json::json!(claim_id.to_string()));
    assert_eq!(ev["direction"], "credit");
}

// ---------------------------------------------------------------------------
// TR-08: the state flips ride the stream too — a reservation capture and
// release each record, so the GL sees the lifecycle, not just creation.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reservation_flips_ride_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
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
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;

    // Capture: the scheme completes — the held reservation becomes cleared.
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: b,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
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
    let captured: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox \
         WHERE payload->>'movement_id' = $1 AND payload->>'status' = 'cleared'",
    )
    .bind(sub.reservation_movement_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(captured, 1, "the capture flip rides the stream");
    let lifecycle: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox \
         WHERE payload->>'movement_id' = $1",
    )
    .bind(sub.reservation_movement_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle, 2, "creation and capture — the full lifecycle");

    // Release: a second payment fails at the scheme — the reservation is
    // cancelled, and that flip rides too.
    let sub2 = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: b,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: sub2.payment_id,
            scheme: "fps".into(),
            scheme_code: "RJCT".into(),
            occurred_at: Utc::now(),
            reason: Some("rejected by the receiving bank".into()),
        },
    )
    .await
    .unwrap();
    let released: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM event_outbox \
         WHERE payload->>'movement_id' = $1 AND payload->>'status' = 'cancelled'",
    )
    .bind(sub2.reservation_movement_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(released, 1, "the release flip rides the stream");
}

// ---------------------------------------------------------------------------
// Decision (a): the publish seam drains in seq order — the per-account
// order the relay's partition key promises — marks published, and never
// re-offers a marked row.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_publish_seam_drains_in_order_and_marks() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let a = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let b = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    // Two transfers: four leg events across the two accounts.
    xfer(&db, a, b, "100.00").await;
    xfer(&db, a, b, "200.00").await;

    let mut publisher = outbox::RecordingPublisher::default();
    let count = outbox::publish_pending(&db.pool, &mut publisher, 10)
        .await
        .unwrap();
    // Deposit creation + clearing + four transfer legs.
    assert_eq!(count, 6);
    assert_eq!(publisher.published.len(), 6);
    // The drain offers rows in seq order — the per-account order the
    // partition key promises (TR-09).
    let seqs: Vec<i64> = publisher.published.iter().map(|e| e.seq).collect();
    let mut sorted = seqs.clone();
    sorted.sort();
    assert_eq!(seqs, sorted, "the drain offers rows in seq order");
    assert!(
        publisher
            .published
            .iter()
            .all(|e| e.tenant_key == "platform")
    );
    assert!(publisher.published.iter().all(|e| e.schema_version == 1));

    // Marked published — a second drain finds nothing.
    let again = outbox::publish_pending(&db.pool, &mut publisher, 10)
        .await
        .unwrap();
    assert_eq!(again, 0, "published rows are not re-offered");
    let unpublished: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM event_outbox WHERE published_at IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(unpublished, 0);
}

// ---------------------------------------------------------------------------
// TR-08: divergence is detectable — a committed movement with no event, or
// an event with no movement behind it. Zero on both sides is the normal
// state; the reconciliation surface finds the rest.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn divergence_is_detectable() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "100.00", "opening").await;
    clear(&db, m).await;
    let div = outbox::detect_divergence(&db.pool).await.unwrap();
    assert_eq!(div.movements_without_events, 0);
    assert_eq!(div.events_without_movements, 0, "the normal state is clean");

    // A movement recorded without its event.
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '10.00', 'credit', '2026-01-05', '2026-01-05', \
         'cleared', 'transfer', 'system')",
    )
    .bind(Uuid::now_v7())
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    let div = outbox::detect_divergence(&db.pool).await.unwrap();
    assert_eq!(
        div.movements_without_events, 1,
        "the missing event is found"
    );

    // An event with no movement behind it.
    sqlx::query(
        "INSERT INTO event_outbox (event_id, tenant_key, account_id, currency, \
         event_type, schema_version, payload) \
         VALUES ($1, 'platform', $2, 'GBP', 'transfer', 1, \
                 '{\"movement_id\": \"00000000-0000-0000-0000-000000000000\"}'::jsonb)",
    )
    .bind(Uuid::now_v7())
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    let div = outbox::detect_divergence(&db.pool).await.unwrap();
    assert_eq!(
        div.events_without_movements, 1,
        "the phantom event is found"
    );
}
