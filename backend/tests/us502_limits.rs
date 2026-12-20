//! Acceptance tests for US-502 — Limits that cannot be gamed by splitting.
//!
//! Story criteria (user-stories.md):
//!  * Limits apply across currencies on a defined basis (FR-803);
//!    thresholds expressed as single amounts have a defined currency and
//!    conversion basis (FR-208).
//!  * Customer-level limits apply across channels and accounts (FR-804).
//!  * A limit refusal carries a reason staff can act on (FR-806).
//!
//! Definition of done: **negotiable** — limit composition is Q-27; the
//! story decides that layered is the only composition that resists
//! cross-currency splitting. Our composition (layered):
//!   1. per-transaction cap (this story),
//!   2. customer-aggregated daily outflow, converted on the defined
//!      basis (this story),
//!   3. per-role mandate limits (US-501) — the third layer.
//!
//! Defined basis (FR-208): the reference currency named on the limit;
//! conversions are the directional `fx_rates` pair (movement currency →
//! reference currency); a missing rate fails closed with a refusal that
//! names the problem — a limit that cannot be evaluated is not evaluated
//! as zero.
//!
//! Documented boundaries:
//!  * Customer = the legal-owner party; membership = account_owners.
//!  * daily_out counts debits across every channel (transfer legs,
//!    payment reservations, deposit reversals); internal legs (same legal
//!    owner on both sides) and correction channels consume nothing.
//!  * Limits are evaluated at submission — the moment of action; an
//!    approval replay keeps its original value date.
//!  * Scheduled/batch payment orchestration keeps its existing checks
//!    (as with US-501); customer-facing submission entry points are
//!    gated.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::limits::{self, LimitScope, SetLimitRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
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

async fn set_limit(
    db: &TestDb,
    customer: Uuid,
    scope: LimitScope,
    ref_ccy: Currency,
    amount: &str,
    from: &str,
    to: Option<&str>,
) {
    limits::set_limit(
        &db.pool,
        SetLimitRequest {
            tenant_key: "platform".into(),
            customer_id: customer,
            scope,
            reference_currency: ref_ccy,
            limit_amount: d(amount),
            effective_from: date(from),
            effective_to: to.map(date),
            actor: "risk-team".into(),
        },
    )
    .await
    .unwrap();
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

// ---------------------------------------------------------------------------
// FR-803 / FR-208: the customer daily outflow limit spans currencies on a
// defined conversion basis — EUR out is GBP-equivalent, not invisible.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn customer_daily_limit_spans_currencies() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "20000.00").await;
    fund(&db, a, Currency::Eur, "20000.00").await;
    fund(&db, b, Currency::Eur, "10000.00").await;
    seed_rate(&db, "EUR", "GBP", "0.9").await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    // GBP out: 6000 used.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "6000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    // EUR out: 4000 × 0.9 = 3600 equivalent → 9600 used, still under.
    assert!(
        xfer(&db, b, ext, Currency::Eur, "4000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    // Another 1000 GBP would make 10600 — refused, and the reason carries
    // the numbers staff can act on (FR-806).
    let err = xfer(&db, a, ext, Currency::Gbp, "1000.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("10000"), "the limit is in the reason: {msg}");
    assert!(msg.contains("9600"), "the usage is in the reason: {msg}");
    assert!(
        msg.to_lowercase().contains("limit"),
        "names the control: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-804: the limit is customer-level — splitting the same money across two
// accounts of the same customer does not circumvent it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn splitting_across_accounts_cannot_circumvent() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let c = open_acct(&db, "CURRENT", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "20000.00").await;
    fund(&db, c, Currency::Gbp, "20000.00").await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    assert!(
        xfer(&db, a, ext, Currency::Gbp, "6000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    // The same 6000 from the customer's *other* account: still over.
    let err = xfer(&db, c, ext, Currency::Gbp, "6000.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("10000"), "the limit is in the reason: {msg}");
    assert!(
        msg.contains("12000"),
        "the projection is in the reason: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-804 (defined exclusion): moving a customer's own money between their
// own accounts is not an outflow — it consumes nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn internal_transfers_do_not_consume_the_limit() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "30000.00").await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    // Internal: 5000 between the customer's own accounts — consumes nothing.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "5000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    // Out: 9000 — under, *because* the internal leg is excluded.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "9000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    // Out: 2000 more — over (11000).
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "2000.00", "2026-01-15", "alice")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-208: the conversion basis is defined — and a limit that cannot be
// evaluated fails closed with a reason, never silently as zero.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn conversion_basis_is_defined_and_fail_closed() {
    let db = TestDb::new().await;
    seed_product(&db, "USDACC", &["USD"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let u = open_acct(&db, "USDACC", x).await;
    let ext = open_acct(&db, "USDACC", y).await;
    fund(&db, u, Currency::Usd, "1000.00").await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    // No USD→GBP rate exists: the limit cannot be evaluated — refused.
    let err = xfer(&db, u, ext, Currency::Usd, "100.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("rate") || msg.contains("fx_rates") || msg.contains("conversion"),
        "the refusal names the missing basis: {err}"
    );

    // With the defined basis in place, the same movement evaluates.
    seed_rate(&db, "USD", "GBP", "0.75").await;
    assert!(
        xfer(&db, u, ext, Currency::Usd, "100.00", "2026-01-16", "alice")
            .await
            .is_ok()
    );
}

// ---------------------------------------------------------------------------
// Q-27 (the story's decision): layered composition — a per-transaction cap
// and a customer-aggregated daily limit are separate layers, and both bite.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn layered_limits_per_transaction_and_daily() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "30000.00").await;
    set_limit(
        &db,
        x,
        LimitScope::PerTransaction,
        Currency::Gbp,
        "5000.00",
        "2026-01-01",
        None,
    )
    .await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    // Over the per-transaction cap — refused by the first layer.
    let err = xfer(&db, a, ext, Currency::Gbp, "6000.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("5000"),
        "the per-transaction cap is in the reason: {err}"
    );

    // Under both layers, twice.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "4000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "3999.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );

    // The daily layer bites: 7999 + 3000 = 10999.
    let err = xfer(&db, a, ext, Currency::Gbp, "3000.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("10000"),
        "the daily limit is in the reason: {err}"
    );
}

// ---------------------------------------------------------------------------
// FR-804: limits apply across channels — a payment reservation consumes the
// same customer limit as a transfer leg.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn limits_apply_across_channels() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "20000.00").await;
    let benef = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: a,
            name: "Acme Supplies Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-01-01",
        None,
    )
    .await;

    // A payment of 7000 reserves 7010 (amount + disclosed fees) against the
    // customer's daily outflow limit. The reservation lands on today's
    // value date, so the transfers that must see it run today too.
    let today = chrono::Utc::now().date_naive().to_string();
    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d("7000.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "alice".into(),
        },
    )
    .await;
    assert!(sub.is_ok(), "the payment submits: {sub:?}");

    // A transfer leg now consumes the same limit: 7010 + 4000 is over.
    let err = xfer(&db, a, ext, Currency::Gbp, "4000.00", &today, "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("10000"),
        "the shared limit is in the reason: {err}"
    );

    // A small transfer still fits.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "500.00", &today, "alice")
            .await
            .is_ok()
    );
}

// ---------------------------------------------------------------------------
// FR-1002 pattern: limits are effective-dated parameters, append-only, and
// audited — a limit change is a new row, never an edit.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn limits_are_effective_dated_append_only_and_audited() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let ext = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "25000.00").await;
    set_limit(
        &db,
        x,
        LimitScope::DailyOut,
        Currency::Gbp,
        "10000.00",
        "2026-02-01",
        None,
    )
    .await;

    // January: the limit is not yet in force.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "9000.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );

    // Editing a limit row is refused — configuration history is append-only.
    let upd = sqlx::query("UPDATE customer_limits SET limit_amount = 1")
        .execute(&db.pool)
        .await;
    assert!(upd.is_err(), "limit rows must be immutable");

    // The change is audited.
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'customer_limit_set'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(audited >= 1);

    // February: the limit binds.
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "9000.00", "2026-02-01", "alice")
            .await
            .is_ok()
    );
    assert!(
        xfer(&db, a, ext, Currency::Gbp, "2000.00", "2026-02-01", "alice")
            .await
            .is_err()
    );
}
