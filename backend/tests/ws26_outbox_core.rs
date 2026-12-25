//! WS 2.6 — transactional outbox: core transfers, deposits, and rollback safety.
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
// TR-08/TR-09: a transfer records both legs — per account, in seq order,
// linked to each other — with the canonical attributes the GL posts from.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_transfer_records_both_legs_in_the_stream() {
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
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();

    let result = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: a,
            to_account: b,
            money: Money::new(d("100.00"), Currency::Gbp).unwrap(),
            reference: Some("T-OUTBOX-1".into()),
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: date("2026-01-06"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    let events: Vec<(i64, i32, String, String, Uuid, serde_json::Value)> = sqlx::query_as(
        "SELECT seq, schema_version, event_type, tenant_key, account_id, payload \
         FROM event_outbox WHERE event_type = 'transfer' ORDER BY seq",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(events.len(), 2, "one event per leg");

    // The debit leg first — insertion order inside the one transaction.
    let (seq0, ver0, etype0, tenant0, acct0, p0) = &events[0];
    assert_eq!(*etype0, "transfer");
    assert_eq!(*tenant0, "platform");
    assert_eq!(*acct0, a, "the debit leg is the sender's");
    assert_eq!(*ver0, 1, "the catalogue version (TR-10)");
    assert_eq!(
        p0["movement_id"],
        serde_json::json!(result.debit_movement_id.to_string())
    );
    assert_eq!(p0["direction"], "debit");
    assert_eq!(p0["amount"], "100.000000");
    assert_eq!(p0["currency"], "GBP");
    assert_eq!(p0["status"], "cleared");
    assert_eq!(
        p0["channel"],
        serde_json::Value::Null,
        "the leg is channel-less by design"
    );
    assert_eq!(p0["fee_breakdown"], serde_json::Value::Null);
    assert_eq!(p0["withholding_tax"], serde_json::Value::Null);
    assert_eq!(p0["fx_quote_id"], serde_json::Value::Null);
    assert_eq!(
        p0["counterpart_movement_id"],
        serde_json::json!(result.credit_movement_id.to_string()),
        "the legs are linked for double-entry derivation"
    );

    // The credit leg mirrors it.
    let (_, _, _, _, acct1, p1) = &events[1];
    assert_eq!(*acct1, b);
    assert_eq!(p1["direction"], "credit");
    assert_eq!(
        p1["counterpart_movement_id"],
        serde_json::json!(result.debit_movement_id.to_string())
    );
    assert!(seq0 < &events[1].0, "seq order preserves the leg order");
}

// ---------------------------------------------------------------------------
// TR-08: a deposit's lifecycle rides the stream — creation and clearing
// each record, the event type following the movement's channel.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_deposits_lifecycle_rides_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "500.00", "deposit").await;

    let events: Vec<(i64, String, serde_json::Value)> =
        sqlx::query_as("SELECT seq, event_type, payload FROM event_outbox ORDER BY seq")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(events.len(), 1, "the creation rides immediately");
    assert_eq!(events[0].1, "deposit");
    let p = &events[0].2;
    assert_eq!(p["movement_id"], serde_json::json!(m.to_string()));
    assert_eq!(p["status"], "received");
    assert_eq!(p["direction"], "credit");
    assert_eq!(p["amount"], "500.000000");
    assert_eq!(p["channel"], "deposit");
    assert_eq!(p["source_of_funds"], serde_json::Value::Null);
    assert_eq!(p["counterparty"], serde_json::Value::Null);

    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();
    let events: Vec<(i64, String, serde_json::Value)> =
        sqlx::query_as("SELECT seq, event_type, payload FROM event_outbox ORDER BY seq")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(events.len(), 2, "the clearing rides too");
    assert_eq!(events[1].1, "deposit", "the type follows the movement");
    assert_eq!(events[1].2["status"], "cleared");
    assert_eq!(events[1].2["movement_id"], serde_json::json!(m.to_string()));
    assert!(events[0].0 < events[1].0);
}

// ---------------------------------------------------------------------------
// TR-08: a reversal records its leg — linked to the original, so the GL
// unwinds its posting from the same stream.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_reversed_deposit_records_its_reversal() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "500.00", "deposit").await;
    deposits::clear_deposit(&db.pool, m, "sys").await.unwrap();
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m,
            amount: Money::new(d("200.00"), Currency::Gbp).unwrap(),
            reason: "duplicate credit".into(),
            value_date: date("2026-01-06"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let events: Vec<(String, serde_json::Value)> =
        sqlx::query_as("SELECT event_type, payload FROM event_outbox ORDER BY seq")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    // creation, clearing, reversal.
    assert_eq!(events.len(), 3);
    let (etype, p) = events.last().unwrap();
    assert_eq!(etype, "deposit-reversal");
    assert_eq!(p["direction"], "debit");
    assert_eq!(p["amount"], "200.000000");
    assert_eq!(p["status"], "cleared");
    assert_eq!(
        p["counterpart_movement_id"],
        serde_json::json!(m.to_string())
    );
}

// ---------------------------------------------------------------------------
// TR-08: the recorder rides the caller's transaction — a rolled-back
// movement leaves no event; a committed one leaves exactly one.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_rolled_back_movement_leaves_no_event() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    let mut tx = db.pool.begin().await.unwrap();
    let mid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '10.00', 'credit', '2026-01-05', '2026-01-05', \
         'cleared', 'transfer', 'system')",
    )
    .bind(mid)
    .bind(a)
    .execute(&mut *tx)
    .await
    .unwrap();
    outbox::record(&mut *tx, mid, "transfer", serde_json::json!({}))
        .await
        .unwrap();
    tx.rollback().await.unwrap();

    let n: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM event_outbox")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a rolled-back movement leaves no event");

    // The committed counterpart records exactly one.
    let mut tx2 = db.pool.begin().await.unwrap();
    let mid2 = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
         value_date, booking_date, status, channel, initiated_by) \
         VALUES ($1, $2, 'GBP', '10.00', 'credit', '2026-01-05', '2026-01-05', \
         'cleared', 'transfer', 'system')",
    )
    .bind(mid2)
    .bind(a)
    .execute(&mut *tx2)
    .await
    .unwrap();
    outbox::record(&mut *tx2, mid2, "transfer", serde_json::json!({}))
        .await
        .unwrap();
    tx2.commit().await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM event_outbox")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the committed movement records exactly one event");
}
