//! Acceptance tests for US-601 — Statements I can rely on, per currency
//! and consolidated.
//!
//! Story criteria (user-stories.md):
//!  * Statements for any period and currency: opening, closing, all
//!    movements including failed/cancelled/reversed, accrued interest,
//!    fees, tax withheld (FR-903).
//!  * Per-currency and consolidated views, with the consolidation basis
//!    stated (FR-210).
//!  * **Negotiable:** statement immutability model (immutable+corrections
//!    / reissue / erratum) is Q-25 — our choice: immutable + corrections.
//!    A statement is a derived view, never stored or edited; a correction
//!    is a new linked movement, so history omits nothing.
//!
//! Definition of done:
//!  * Customer-initiated search and export of transactions (FR-908) —
//!    every filter optional, every outcome retrievable.
//!  * Retention per law and dispute windows, retrievable in usable form
//!    (FR-907) — movements are append-only and never purged in this
//!    skeleton; search/export prove retrievability. Dispute windows link
//!    in US-602.
//!
//! Documented boundaries:
//!  * FR-904 per-jurisdiction and per-tenant disclosure overlays are
//!    deferred: the baseline disclosure set (the FR-903 fields, the
//!    stated basis, every outcome shown) is what this story guarantees;
//!    tenant scope lands with US-901 (Epic 9), jurisdiction config with
//!    the tenant configuration surface.
//!  * Fees disclosed = every payment whose capacity reservation is
//!    value-dated in the period, whatever the payment's outcome.
//!  * Tax withheld = the withholding of every capitalisation whose period
//!    ends inside the window.
//!  * Consolidation (FR-210/FR-208): each currency's closing booked
//!    balance converted at the directional fx_rates rate as of the
//!    period end; a missing rate fails closed — a consolidated figure
//!    never hides an unevaluable currency.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::model::Direction;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::interest::{self, AccrualRequest, CapitaliseRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::statements::{self, SearchRequest, StatementRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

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
         VALUES ($1, $2, $2, true, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_acct(db: &TestDb, product: &str, owner: Uuid) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id
}

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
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
    m.id
}

async fn seed_rate(db: &TestDb, from: &str, to: &str, rate: &str) {
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ($1, $2, $3)")
        .bind(from)
        .bind(to)
        .bind(Decimal::from_str_exact(rate).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn seed_terms_wh(db: &TestDb, product: &str, ccy: &str, rate: &str, wh: &str, from: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, $2, $3, $4, 'act_365_fixed', 'monthly', $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(product)
    .bind(ccy)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(Decimal::from_str_exact(wh).unwrap())
    .bind(date(from))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn accrue(db: &TestDb, account: Uuid, ccy: Currency, on: &str) {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: ccy,
            on_date: date(on),
        },
    )
    .await
    .unwrap();
}

async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    ccy: Currency,
    amount: &str,
    on: &str,
    actor: &str,
) -> Result<transfers::TransferResult, Error> {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), ccy).unwrap(),
            reference: None,
            idempotency_key: format!("xfer-{from}-{to}-{amount}-{on}-{actor}"),
            value_date: date(on),
            actor: actor.into(),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// FR-903: the statement discloses fees and tax withheld alongside the
// balances — a document set for tax as well as peace of mind.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_discloses_fees_and_tax_withheld() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_terms_wh(&db, "SAVINGS", "GBP", "0.0365", "0.2", "2026-01-01").await;
    let account = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, account, Currency::Gbp, "36500.00").await;

    // Three accrual days at exactly 3.65 each.
    for day in ["2026-01-01", "2026-01-15", "2026-01-31"] {
        accrue(&db, account, Currency::Gbp, day).await;
    }
    // Capitalise at the month end: gross 10.95, withholding 2.19, net 8.76.
    let posting = interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: account,
            currency: Currency::Gbp,
            period_end: date("2026-01-31"),
            actor: "sys".into(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(posting.withholding, d("2.19"));

    let st = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.tax_withheld, d("2.19"));
    assert_eq!(st.fees, Decimal::ZERO);

    // Fees: a payment submitted today — its reservation is value-dated
    // today, so it is disclosed in today's window.
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    let today = Utc::now().date_naive();
    let st2 = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: today - chrono::Duration::days(1),
            to: today + chrono::Duration::days(1),
        },
    )
    .await
    .unwrap();
    assert_eq!(st2.fees, d("10.00"));
}

// ---------------------------------------------------------------------------
// FR-210: the consolidated view states its basis — never implicit.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn consolidated_view_states_its_basis() {
    let db = TestDb::new().await;
    seed_product(&db, "MULTI", &["GBP", "EUR", "USD"]).await;
    let account = open_acct(&db, "MULTI", Uuid::now_v7()).await;
    fund(&db, account, Currency::Gbp, "1000.00").await;
    fund(&db, account, Currency::Eur, "500.00").await;
    seed_rate(&db, "EUR", "GBP", "0.9").await;

    let cons = statements::consolidated_statement(
        &db.pool,
        account,
        date("2026-01-01"),
        date("2026-01-31"),
        Currency::Gbp,
    )
    .await
    .unwrap();
    assert_eq!(cons.per_currency.len(), 2);
    // 1000 GBP + 500 EUR × 0.9 = 1450.
    assert_eq!(cons.booked_total, d("1450.00"));
    assert!(
        cons.basis.contains("fx_rates"),
        "the basis is stated: {}",
        cons.basis
    );
    assert!(
        cons.basis.contains("2026-01-31"),
        "the basis date is stated: {}",
        cons.basis
    );
    // The consolidation currency itself needs no conversion.
    let gbp = cons
        .per_currency
        .iter()
        .find(|s| s.currency.code() == "GBP")
        .unwrap();
    assert_eq!(gbp.closing.booked, d("1000.00"));
}

// ---------------------------------------------------------------------------
// FR-208/FR-210: a currency that cannot be converted fails the
// consolidation closed — an unevaluable currency is never hidden.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn consolidated_fails_closed_without_rate() {
    let db = TestDb::new().await;
    seed_product(&db, "MULTI", &["GBP", "EUR", "USD"]).await;
    let account = open_acct(&db, "MULTI", Uuid::now_v7()).await;
    fund(&db, account, Currency::Gbp, "1000.00").await;
    fund(&db, account, Currency::Usd, "100.00").await;
    seed_rate(&db, "EUR", "GBP", "0.9").await;
    // No USD→GBP rate exists.

    let err = statements::consolidated_statement(
        &db.pool,
        account,
        date("2026-01-01"),
        date("2026-01-31"),
        Currency::Gbp,
    )
    .await
    .unwrap_err()
    .to_string()
    .to_lowercase();
    assert!(
        err.contains("rate") || err.contains("conversion") || err.contains("fx_rates"),
        "the refusal names the missing basis: {err}"
    );
}

// ---------------------------------------------------------------------------
// FR-908 / FR-907: customer-initiated search and export — every filter
// optional, every outcome retrievable, in usable form, long after.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn search_and_export_transactions() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    let b = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    // WS 2.4: cleared is a dead end — a failed item is a deposit that never
    // cleared (received → failed), the cheque-return shape us004 uses.
    let failed = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("50.00"), Currency::Gbp).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap()
    .id;
    sqlx::query("UPDATE movements SET status = 'failed' WHERE id = $1")
        .bind(failed)
        .execute(&db.pool)
        .await
        .unwrap();
    let t = xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-15", "alice")
        .await
        .unwrap();

    // Search: every filter optional; outcomes omitted by nothing.
    let all = statements::search_transactions(
        &db.pool,
        SearchRequest {
            account_id: a,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
            currency: None,
            direction: None,
            status: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(all.len(), 3);

    let credits = statements::search_transactions(
        &db.pool,
        SearchRequest {
            account_id: a,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
            currency: Some(Currency::Gbp),
            direction: Some(Direction::Credit),
            status: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(credits.len(), 2, "the failed deposit is still retrievable");

    let failed_only = statements::search_transactions(
        &db.pool,
        SearchRequest {
            account_id: a,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
            currency: None,
            direction: None,
            status: Some("failed".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(failed_only.len(), 1);
    assert_eq!(failed_only[0].id, failed);

    let mid = statements::search_transactions(
        &db.pool,
        SearchRequest {
            account_id: a,
            from: date("2026-01-10"),
            to: date("2026-01-20"),
            currency: None,
            direction: None,
            status: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(mid.len(), 1);
    assert_eq!(mid[0].id, t.debit_movement_id);

    // Export: machine-readable, complete, and the failed line is in it.
    let json = statements::export_statement(
        &db.pool,
        StatementRequest {
            account_id: a,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(json["account_id"], serde_json::json!(a.to_string()));
    assert_eq!(json["currency"], serde_json::json!("GBP"));
    assert_eq!(json["lines"].as_array().unwrap().len(), 3);
    assert!(!json["basis"].as_str().unwrap().is_empty());
    assert!(json["fees"].is_string() && json["tax_withheld"].is_string());
    assert!(json["opening"]["booked"].is_string());
    let statuses: Vec<String> = json["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["status"].as_str().unwrap().to_string())
        .collect();
    assert!(
        statuses.contains(&"failed".to_string()),
        "the failed item is exportable: {statuses:?}"
    );
}

// ---------------------------------------------------------------------------
// Q-25 (our choice): immutable + corrections. The statement is a derived
// view — never stored, never edited; a correction is a new linked
// movement, and history omits nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_shows_corrections_without_editing_history() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    let b = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;

    let t = xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-10", "alice")
        .await
        .unwrap();
    let rev = transfers::reverse_transfer(
        &db.pool,
        transfers::ReverseTransferRequest {
            original_debit_movement_id: t.debit_movement_id,
            reason: "test correction".into(),
            value_date: date("2026-01-12"),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let st = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: a,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    // Opening deposit, transfer debit, reversal credit — all shown.
    assert_eq!(st.lines.len(), 3);
    assert_eq!(st.closing.booked, d("1000.00")); // 1000 - 100 + 100

    // The original movement is untouched — corrections never edit.
    let row = sqlx::query("SELECT amount, status, reason FROM movements WHERE id = $1")
        .bind(t.debit_movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("100.00"));
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "cleared");
    assert_eq!(row.try_get::<Option<String>, _>("reason").unwrap(), None);

    // The statement is derived: run it twice, the same story.
    let st2 = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: a,
            currency: Currency::Gbp,
            from: date("2026-01-01"),
            to: date("2026-01-31"),
        },
    )
    .await
    .unwrap();
    assert_eq!(st2.lines.len(), st.lines.len());
    assert_eq!(st2.closing.booked, st.closing.booked);

    // The reversal leg is on the statement, linked and identified.
    let line_ids: Vec<Uuid> = st.lines.iter().map(|l| l.movement.id).collect();
    assert!(line_ids.contains(&rev.reversal_credit_id));
}
