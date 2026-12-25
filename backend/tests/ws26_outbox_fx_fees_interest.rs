//! WS 2.6 — transactional outbox: fees, interest, FX conversions, and migration.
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
// TR-08: a fee charge and its waiver ride the stream — the waiver linked
// to the fee it waives.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_fee_charge_and_waiver_ride_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "500.00", "deposit").await;
    clear(&db, m).await;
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
            disclosure_text: "monthly account fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();
    fees::run_fee_sweep(&db.pool, date("2026-01-31"), "fee-engine")
        .await
        .unwrap();

    let ev: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'fee' ORDER BY seq LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ev["direction"], "debit");
    assert_eq!(ev["amount"], "5.000000");

    let fee_movement: Uuid =
        sqlx::query_scalar("SELECT id FROM movements WHERE account_id = $1 AND channel = 'fee'")
            .bind(a)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    fees::waive_fee(
        &db.pool,
        WaiveFeeRequest {
            fee_movement_id: fee_movement,
            actor: "ops".into(),
            reason: "goodwill".into(),
            on_date: date("2026-02-01"),
        },
    )
    .await
    .unwrap();
    let waiver: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM event_outbox WHERE event_type = 'fee-waiver'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        waiver["counterpart_movement_id"],
        serde_json::json!(fee_movement.to_string()),
        "the waiver is linked to the fee it waives"
    );
}

// ---------------------------------------------------------------------------
// TR-08: an interest posting rides the stream with the withholding tax
// the GL books; its reversal is linked to the posting it pays back.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn interest_settlement_and_reversal_ride_the_stream() {
    let db = TestDb::new().await;
    seed_interest_product(&db, "SAVINGS", &["GBP"]).await;
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from, effective_to) \
         VALUES ($1, 'SAVINGS', 'GBP', $2, 'act_365_fixed', 'monthly', $3, $4, NULL)",
    )
    .bind(Uuid::now_v7())
    .bind(d("0.0365"))
    .bind(d("0.20"))
    .bind(date("2026-01-01"))
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "SAVINGS").await;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: a,
            currency: Currency::Gbp,
            on_date: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    let posting = interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: a,
            currency: Currency::Gbp,
            period_end: date("2026-01-31"),
            actor: "interest-engine".into(),
        },
    )
    .await
    .unwrap()
    .unwrap();

    let ev: (String, serde_json::Value) = sqlx::query_as(
        "SELECT event_type, payload FROM event_outbox \
         WHERE event_type LIKE 'interest-%' ORDER BY seq LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ev.0, "interest-capitalisation");
    assert_ne!(
        ev.1["withholding_tax"],
        serde_json::Value::Null,
        "the withholding rides with the posting"
    );

    interest::reverse_posting(
        &db.pool,
        ReversePostingRequest {
            posting_id: posting.id,
            value_date: date("2026-02-02"),
            reason: "period restated".into(),
            actor: "interest-engine".into(),
        },
    )
    .await
    .unwrap();
    let rev: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'interest-reversal'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rev["reversed_posting_id"],
        serde_json::json!(posting.id.to_string())
    );
}

// ---------------------------------------------------------------------------
// TR-08: a conversion records both legs with the quote's disclosed rate
// and spread — the GL derives its FX position from the event, not a join.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_conversion_records_its_fx_attributes() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "CURRENT").await;
    let m = deposit(&db, a, "1000.00", "opening").await;
    clear(&db, m).await;
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: a,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0050"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            quote_id: quote.id,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let evs: Vec<serde_json::Value> = payloads(
        &db,
        "SELECT payload::text FROM event_outbox WHERE event_type = 'conversion' ORDER BY seq",
    )
    .await;
    assert_eq!(evs.len(), 2, "both legs ride");
    for ev in &evs {
        assert_eq!(ev["fx_quote_id"], serde_json::json!(quote.id.to_string()));
        assert_ne!(ev["rate"], serde_json::Value::Null, "the rate rides");
        assert_ne!(ev["spread"], serde_json::Value::Null, "the spread rides");
        assert!(ev["counterpart_movement_id"].as_str().is_some());
    }
    assert_eq!(evs[0]["direction"], "debit");
    assert_eq!(evs[1]["direction"], "credit");
    assert_ne!(
        evs[0]["counterpart_movement_id"], evs[1]["counterpart_movement_id"],
        "the legs are linked to each other"
    );
}

// ---------------------------------------------------------------------------
// TR-08: a cross-currency transfer rides the stream the same way — both
// legs, the quote disclosure, linked.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn cross_currency_transfers_ride_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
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
    seed_rate(&db, "GBP", "EUR", "1.1750").await;

    let quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: a,
            to_account: b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("0.0050"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    conversion::execute_cross_currency_transfer(&db.pool, quote.quote_id, "customer-app")
        .await
        .unwrap();

    let evs: Vec<serde_json::Value> = payloads(
        &db,
        "SELECT payload::text FROM event_outbox \
         WHERE event_type = 'cross-currency-transfer' ORDER BY seq",
    )
    .await;
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0]["direction"], "debit");
    assert_eq!(evs[1]["direction"], "credit");
    assert_eq!(
        evs[0]["fx_quote_id"],
        serde_json::json!(quote.quote_id.to_string())
    );
    assert_ne!(evs[0]["rate"], serde_json::Value::Null);
    assert_ne!(
        evs[0]["counterpart_movement_id"],
        evs[1]["counterpart_movement_id"]
    );
}

// ---------------------------------------------------------------------------
// TR-08: a migration book rides the stream — the carried opening and the
// carried hold each record, with their provenance.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_migration_book_rides_the_stream() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
            source_name: "Legacy Bank".into(),
            cutover_date: date("2026-01-31"),
            mapping_version: "v1".into(),
            actor: "migration-lead".into(),
        },
    )
    .await
    .unwrap();
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "src-1".into(),
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d("1000.00"),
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
            source_account_id: "src-1".into(),
            payload: serde_json::json!({
                "currency": "GBP",
                "amount": "100.00",
                "reason": "source-of-funds query",
                "expiry_days": 30,
            }),
        },
    )
    .await
    .unwrap();
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let opening: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM event_outbox WHERE event_type = 'migration-opening'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(opening["source_account_id"], "src-1");
    assert!(opening["batch_id"].as_str().is_some());
    let hold: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM event_outbox WHERE event_type = 'migration-hold'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(hold["status"], "held");
    assert_eq!(hold["source_account_id"], "src-1");
}
