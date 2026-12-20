//! WS 2.6 — the transactional outbox (TR-06, TR-08, TR-09, TR-10, DR-21).
//!
//! Every movements write records its event inside the same transaction: a
//! committed movement is never missing from the stream, a rolled-back one
//! leaves no event, and the payload carries the canonical accounting
//! attributes the downstream GL derives its postings from. Decision (a):
//! recording lives in the ledger; publishing is a seam.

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

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, false, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_interest_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, true, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    opened.account.id
}

async fn deposit(db: &TestDb, account: Uuid, amount: &str, channel: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            channel: channel.into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    m.id
}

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
async fn clear(db: &TestDb, movement: Uuid) {
    deposits::clear_deposit(&db.pool, movement, "sys")
        .await
        .unwrap();
}

async fn xfer(db: &TestDb, from: Uuid, to: Uuid, amount: &str) -> transfers::TransferResult {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            reference: None,
            idempotency_key: Uuid::now_v7().to_string(),
            value_date: date("2026-01-10"),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap()
}

async fn seed_rate(db: &TestDb, from: &str, to: &str, rate: &str) {
    sqlx::query(
        "INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = EXCLUDED.rate",
    )
    .bind(from)
    .bind(to)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn payloads(db: &TestDb, sql: &str) -> Vec<serde_json::Value> {
    let texts: Vec<String> = sqlx::query_scalar(sql).fetch_all(&db.pool).await.unwrap();
    texts
        .iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect()
}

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
