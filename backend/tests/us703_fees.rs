//! Acceptance tests for US-703 — Fees I can predict.
//!
//! Story criteria (user-stories.md):
//!  * Fees are configurable per currency with a defined settlement
//!    currency (FR-1006).
//!  * A fee in a currency I don't hold has a defined outcome (FR-209).
//!  * Pricing by segment/household; refunds and waivers are auditable
//!    operations (FR-1007).
//!
//! Definition of done: disclosure text is per tenant and per
//! jurisdiction, versioned with the product (FR-1009, DR-07).
//!
//! Defined mechanics (documented):
//!  * A fee policy is an effective-dated, append-only row (the FR-1002
//!    pattern): versioning with the product IS the effective dating, and
//!    the disclosure text travels with it. Per-tenant and per-jurisdiction
//!    overlays are the US-901 boundary; householding (FR-110) is a
//!    documented boundary — segment pricing is per product here.
//!  * Kinds: periodic and conditional are charged by the monthly sweep;
//!    event fees are charged at the event; an undeclared event is free —
//!    fee income never arrives as a surprise.
//!  * Applicability: a periodic/conditional policy applies to accounts of
//!    the product that have activity (movements) in the charge currency.
//!  * FR-209 defined outcome: the fee settles in the declared settlement
//!    currency (converted on the fx_rates basis, FR-208 — a missing rate
//!    skips with a reason rather than guessing). If the account lacks the
//!    settlement balance but the product offers the currency, the balance
//!    is auto-created — recorded and audited (DR-04/FR-201c) — and the
//!    fee debits it; a currency the product does not offer is skipped
//!    with a reason, never forced into another balance (DR-03).
//!  * Waivers and refunds are the same auditable operation in an
//!    append-only ledger: a compensating movement, linked and identified.
//!  * The dormant fee (US-702's disclosed parameter) is charged here —
//!    the boundary US-702 documented is closed.
//!  * Frozen and closed accounts are never charged (FR-107).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest, WaiveFeeRequest};
use corebank_backend::service::lifecycle;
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

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
    accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: Uuid::now_v7(),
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str, on: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date(on),
            booking_date: date(on),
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

async fn booked_ccy(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
    sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND currency = $2 \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account)
    .bind(ccy.code())
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn sweep(db: &TestDb, on: &str) -> fees::FeeSweepResult {
    fees::run_fee_sweep(&db.pool, date(on), "fee-engine")
        .await
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn policy(
    db: &TestDb,
    product: &str,
    currency: &str,
    settlement: &str,
    kind: FeeKind,
    amount: &str,
    disclosure: &str,
    from: &str,
) -> Uuid {
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: product.into(),
            currency: currency.into(),
            settlement_currency: settlement.into(),
            kind,
            amount: d(amount),
            event_name: None,
            condition_below: None,
            disclosure_text: disclosure.into(),
            effective_from: date(from),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn event_policy(
    db: &TestDb,
    product: &str,
    currency: &str,
    settlement: &str,
    event: &str,
    amount: &str,
    disclosure: &str,
    from: &str,
) -> Uuid {
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: product.into(),
            currency: currency.into(),
            settlement_currency: settlement.into(),
            kind: FeeKind::Event,
            amount: d(amount),
            event_name: Some(event.into()),
            condition_below: None,
            disclosure_text: disclosure.into(),
            effective_from: date(from),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap()
}

async fn charge_event(
    db: &TestDb,
    account: Uuid,
    event: &str,
    on: &str,
) -> Result<Option<fees::ChargedFee>, Error> {
    fees::charge_event_fee(
        &db.pool,
        fees::EventFeeRequest {
            account_id: account,
            event_name: event.into(),
            actor: "ops".into(),
            on_date: date(on),
        },
    )
    .await
}

async fn waive(db: &TestDb, movement: Uuid, reason: &str, on: &str) -> Result<Uuid, Error> {
    fees::waive_fee(
        &db.pool,
        WaiveFeeRequest {
            fee_movement_id: movement,
            actor: "ops".into(),
            reason: reason.into(),
            on_date: date(on),
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// FR-1006: periodic fees are configurable per currency, with the defined
// settlement currency — and the sweep is monthly-idempotent. Segment
// pricing is per product: a product without a policy is never charged.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn periodic_fees_are_configurable_per_currency() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    policy(
        &db,
        "SAVINGS",
        "GBP",
        "GBP",
        FeeKind::Periodic,
        "5.00",
        "Monthly GBP account fee",
        "2026-01-01",
    )
    .await;
    policy(
        &db,
        "SAVINGS",
        "EUR",
        "EUR",
        FeeKind::Periodic,
        "3.00",
        "Monthly EUR account fee",
        "2026-01-01",
    )
    .await;

    let a = open_acct(&db, "SAVINGS").await;
    let c = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "500.00", "2026-01-01").await;
    fund(&db, a, Currency::Eur, "300.00", "2026-01-01").await;
    fund(&db, c, Currency::Gbp, "500.00", "2026-01-01").await;

    // January sweep: both currency fees charge; the unpoliced product does not.
    let r = sweep(&db, "2026-01-31").await;
    assert_eq!(r.charged.len(), 2);
    let gbp = r
        .charged
        .iter()
        .find(|f| f.charge_currency == Currency::Gbp)
        .unwrap();
    assert_eq!(gbp.amount_settled, d("5.00"));
    assert_eq!(gbp.settlement_currency, Currency::Gbp);
    let eur = r
        .charged
        .iter()
        .find(|f| f.charge_currency == Currency::Eur)
        .unwrap();
    assert_eq!(eur.amount_settled, d("3.00"));
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("495.00"));
    assert_eq!(booked_ccy(&db, a, Currency::Eur).await, d("297.00"));
    assert_eq!(booked_ccy(&db, c, Currency::Gbp).await, d("500.00"));

    // The fee movement is identified: channel, disclosure text, initiator.
    let row =
        sqlx::query("SELECT channel, reason, initiated_by, direction FROM movements WHERE id = $1")
            .bind(gbp.movement_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.try_get::<String, _>("channel").unwrap(), "fee");
    assert_eq!(
        row.try_get::<String, _>("reason").unwrap(),
        "Monthly GBP account fee"
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("fee-engine")
    );
    assert_eq!(row.try_get::<String, _>("direction").unwrap(), "debit");

    // February: the monthly rail charges again...
    let r = sweep(&db, "2026-02-15").await;
    assert_eq!(r.charged.len(), 2);
    // ...but a second sweep in the same month charges nothing twice.
    let r = sweep(&db, "2026-02-20").await;
    assert!(r.charged.is_empty());
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("490.00"));
}

// ---------------------------------------------------------------------------
// FR-1006/FR-1005: conditional fees bite below the disclosed threshold,
// and the dormant fee — US-702's disclosed parameter — is charged here.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn conditional_and_dormancy_fees() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: "SAVINGS".into(),
            currency: "GBP".into(),
            settlement_currency: "GBP".into(),
            kind: FeeKind::Conditional,
            amount: d("2.50"),
            event_name: None,
            condition_below: Some(d("100.00")),
            disclosure_text: "Low-balance fee".into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();

    let low = open_acct(&db, "SAVINGS").await;
    let high = open_acct(&db, "SAVINGS").await;
    let sleeping = open_acct(&db, "SAVINGS").await;
    fund(&db, low, Currency::Gbp, "50.00", "2026-01-01").await;
    fund(&db, high, Currency::Gbp, "500.00", "2026-01-01").await;
    fund(&db, sleeping, Currency::Gbp, "200.00", "2026-01-01").await;

    // Below the threshold: charged. Above: never.
    let r = sweep(&db, "2026-01-31").await;
    assert_eq!(r.charged.len(), 1);
    assert_eq!(r.charged[0].account_id, low);
    assert_eq!(r.charged[0].kind, "conditional");
    assert_eq!(r.charged[0].amount_settled, d("2.50"));
    assert_eq!(booked_ccy(&db, high, Currency::Gbp).await, d("500.00"));

    // US-702's disclosed dormant fee: charged by this engine.
    lifecycle::set_dormancy_setting(
        &db.pool,
        "trigger_inactive_months",
        serde_json::json!(3),
        "policy-team",
    )
    .await
    .unwrap();
    lifecycle::set_dormancy_setting(
        &db.pool,
        "notice_period_days",
        serde_json::json!(30),
        "policy-team",
    )
    .await
    .unwrap();
    lifecycle::set_dormancy_setting(
        &db.pool,
        "dormant_fee",
        serde_json::json!({"amount": "5.00", "currency": "GBP"}),
        "policy-team",
    )
    .await
    .unwrap();
    lifecycle::scan_dormancy(&db.pool, date("2026-04-03"), "system")
        .await
        .unwrap();
    lifecycle::scan_dormancy(&db.pool, date("2026-05-04"), "system")
        .await
        .unwrap();
    let sleeping_status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(sleeping)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(sleeping_status, "dormant");

    let r = sweep(&db, "2026-05-05").await;
    let dormancy = r
        .charged
        .iter()
        .find(|f| f.kind == "dormancy" && f.account_id == sleeping)
        .expect("the dormant fee is charged");
    assert_eq!(dormancy.amount_settled, d("5.00"));
    assert_eq!(booked_ccy(&db, sleeping, Currency::Gbp).await, d("195.00"));
    // A sweep in the same month charges the dormancy fee once.
    let r = sweep(&db, "2026-05-20").await;
    assert!(
        r.charged
            .iter()
            .all(|f| f.account_id != sleeping || f.kind != "dormancy")
    );
}

// ---------------------------------------------------------------------------
// FR-209: a fee in a currency the account does not hold has a DEFINED
// outcome — auto-created and recorded when the product offers the
// currency, skipped with a reason when it does not. Never forced, and an
// undeclared event is free.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn fee_in_unheld_currency_has_a_defined_outcome() {
    let db = TestDb::new().await;
    // The product starts GBP-only.
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'MULTI', 'MULTI', true, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    let a = open_acct(&db, "MULTI").await;
    fund(&db, a, Currency::Gbp, "100.00", "2026-01-01").await;
    event_policy(
        &db,
        "MULTI",
        "EUR",
        "EUR",
        "account_maintenance",
        "10.00",
        "Account maintenance fee",
        "2026-01-01",
    )
    .await;

    // The product does not offer EUR yet: the fee is skipped with a
    // reason, never forced into another balance.
    let out = charge_event(&db, a, "account_maintenance", "2026-01-15")
        .await
        .unwrap();
    assert!(out.is_none());
    assert_eq!(booked_ccy(&db, a, Currency::Eur).await, Decimal::ZERO);
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'fee_skipped'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(audited >= 1);

    // The product gains EUR: the defined outcome is the recorded, notified
    // auto-creation (DR-04/FR-201c), and the fee debits it.
    sqlx::query(
        "UPDATE products SET eligible_currencies = ARRAY['GBP','EUR'] WHERE code = 'MULTI'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let out = charge_event(&db, a, "account_maintenance", "2026-01-15")
        .await
        .unwrap();
    let charged = out.expect("the fee now charges");
    assert!(charged.balance_created);
    assert_eq!(charged.amount_settled, d("10.00"));
    assert_eq!(booked_ccy(&db, a, Currency::Eur).await, d("-10.00"));
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM balances WHERE account_id = $1 AND currency = 'EUR'",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(origin, "auto_created");
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'balance_auto_created'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(audited >= 1);

    // An undeclared event is free — fee income never arrives as a surprise.
    assert!(
        charge_event(&db, a, "unknown_event", "2026-01-20")
            .await
            .unwrap()
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// FR-1006: the defined settlement currency — the fee converts on the
// fx_rates basis (FR-208); a missing rate skips with a reason rather
// than guessing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn settlement_currency_conversion() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    seed_product(&db, "XTRA", &["EUR", "GBP"]).await;
    policy(
        &db,
        "SAVINGS",
        "EUR",
        "GBP",
        FeeKind::Periodic,
        "10.00",
        "EUR fee settled in GBP",
        "2026-01-01",
    )
    .await;
    policy(
        &db,
        "XTRA",
        "EUR",
        "USD",
        FeeKind::Periodic,
        "10.00",
        "XTRA fee settled in USD",
        "2026-01-01",
    )
    .await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('EUR', 'GBP', 0.9)")
        .execute(&db.pool)
        .await
        .unwrap();

    let a = open_acct(&db, "SAVINGS").await;
    let b = open_acct(&db, "XTRA").await;
    fund(&db, a, Currency::Eur, "100.00", "2026-01-01").await;
    fund(&db, a, Currency::Gbp, "500.00", "2026-01-01").await;
    fund(&db, b, Currency::Eur, "100.00", "2026-01-01").await;

    let r = sweep(&db, "2026-01-31").await;
    // EUR 10.00 settles as GBP 9.00 on the defined basis.
    assert_eq!(r.charged.len(), 1);
    let f = &r.charged[0];
    assert_eq!(f.charge_currency, Currency::Eur);
    assert_eq!(f.settlement_currency, Currency::Gbp);
    assert_eq!(f.amount_settled, d("9.00"));
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("491.00"));
    assert_eq!(booked_ccy(&db, a, Currency::Eur).await, d("100.00"));

    // No EUR→USD rate: skipped with the reason stated — never guessed.
    assert_eq!(r.skipped.len(), 1);
    assert_eq!(r.skipped[0].account_id, b);
    assert!(
        r.skipped[0].reason.to_lowercase().contains("rate")
            || r.skipped[0].reason.contains("fx_rates"),
        "the reason names the missing basis: {}",
        r.skipped[0].reason
    );
    assert_eq!(booked_ccy(&db, b, Currency::Eur).await, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-1007: refunds and waivers are auditable operations — in an
// append-only ledger, a waiver is a compensating movement, linked and
// identified. (A refund is the same mechanism; documented.)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn waivers_are_auditable_operations() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    policy(
        &db,
        "SAVINGS",
        "GBP",
        "GBP",
        FeeKind::Periodic,
        "5.00",
        "Monthly GBP account fee",
        "2026-01-01",
    )
    .await;
    let a = open_acct(&db, "SAVINGS").await;
    let deposit = fund(&db, a, Currency::Gbp, "500.00", "2026-01-01").await;

    let r = sweep(&db, "2026-01-31").await;
    let fee = r.charged[0].movement_id;
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("495.00"));

    let waiver = waive(&db, fee, "goodwill", "2026-02-01").await.unwrap();
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("500.00"));
    let row = sqlx::query(
        "SELECT channel, direction, amount, counterpart_movement_id, initiated_by, reason \
         FROM movements WHERE id = $1",
    )
    .bind(waiver)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("channel").unwrap(), "fee-waiver");
    assert_eq!(row.try_get::<String, _>("direction").unwrap(), "credit");
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("5.00"));
    let counterpart: Uuid = row.try_get("counterpart_movement_id").unwrap();
    assert_eq!(counterpart, fee);
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("ops")
    );
    assert!(
        row.try_get::<String, _>("reason")
            .unwrap()
            .contains("goodwill")
    );
    let waived: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'fee_waived'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(waived >= 1);

    // A fee is waived once; a non-fee movement is not waivable.
    assert!(waive(&db, fee, "again", "2026-02-02").await.is_err());
    assert!(
        waive(&db, deposit, "not a fee", "2026-02-02")
            .await
            .is_err()
    );
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("500.00"));
}

// ---------------------------------------------------------------------------
// FR-1009 (definition of done, skeleton boundary): the disclosure text is
// versioned with the product — effective-dated append-only rows ARE the
// versioning. Per-tenant/per-jurisdiction overlays land with US-901;
// householding (FR-110) is a documented boundary.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn disclosure_text_versions_with_the_product() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    policy(
        &db,
        "SAVINGS",
        "GBP",
        "GBP",
        FeeKind::Periodic,
        "5.00",
        "Monthly GBP account fee v1",
        "2026-01-01",
    )
    .await;
    policy(
        &db,
        "SAVINGS",
        "GBP",
        "GBP",
        FeeKind::Periodic,
        "7.00",
        "Monthly GBP account fee v2",
        "2026-02-01",
    )
    .await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "500.00", "2026-01-01").await;

    let r = sweep(&db, "2026-01-31").await;
    let jan = sqlx::query("SELECT amount, reason FROM movements WHERE id = $1")
        .bind(r.charged[0].movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(jan.try_get::<Decimal, _>("amount").unwrap(), d("5.00"));
    assert_eq!(
        jan.try_get::<String, _>("reason").unwrap(),
        "Monthly GBP account fee v1"
    );

    let r = sweep(&db, "2026-02-28").await;
    let feb = sqlx::query("SELECT amount, reason FROM movements WHERE id = $1")
        .bind(r.charged[0].movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(feb.try_get::<Decimal, _>("amount").unwrap(), d("7.00"));
    assert_eq!(
        feb.try_get::<String, _>("reason").unwrap(),
        "Monthly GBP account fee v2"
    );

    // The policy history is append-only — a version is never edited.
    assert!(
        sqlx::query("UPDATE fee_policies SET amount = 99")
            .execute(&db.pool)
            .await
            .is_err()
    );
    let policies_set: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'fee_policy_set'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(policies_set >= 2);
}
