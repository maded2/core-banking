//! Acceptance tests for implementation-plan workstream 2.1 — canonical
//! sub-ledger balance & statement math.
//!
//! Verified divergence (2026-12-13): `statements::snapshot` and
//! `deposits::balance_view` computed booked/available differently. A
//! payment reservation is a held debit (TR-22): balance_view excludes held
//! debits from booked; snapshot included them in the debit sum and then
//! subtracted `held` again — the reservation was counted against available
//! twice (funded 1000, reservation 110: view booked 1000 / available 890;
//! snapshot said booked 890 / available 780).
//!
//! Canonical formula (one truth, shared helper):
//!   booked    = credits not failed/cancelled
//!             − debits not failed/cancelled/held/received
//!   available = booked − held − pending credits − pending debits
//! Held and received debits reduce availability only — they are not booked.
//! Each bucket is subtracted exactly once.
//!
//! Also pinned here (plan item 2): statement fees are scoped to the
//! statement currency and net fee-engine charges against waivers; JPY fee
//! settlement never writes fractional yen (BR-04).

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use corebank_backend::model::{Direction, MovementStatus};
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::fees::{self, FeeKind, SetFeePolicyRequest, WaiveFeeRequest};
use corebank_backend::service::interest::{self, AccrualRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::statements::{self, StatementRequest};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    Utc::now().date_naive()
}

async fn seed_product(db: &TestDb, code: &str, pays_interest: bool, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, $3, $4, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(pays_interest)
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

async fn payment_config(db: &TestDb, ccy: &str, vendor: &str, correspondent: &str, scheme: &str) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ($1, '10:00', '16:00', '12:00', false, 1, $2, $3, $4)",
    )
    .bind(ccy)
    .bind(Decimal::from_str_exact(vendor).unwrap())
    .bind(Decimal::from_str_exact(correspondent).unwrap())
    .bind(Decimal::from_str_exact(scheme).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn beneficiary(db: &TestDb, account: Uuid, ccy: &str, name: &str) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: name.into(),
            currency: ccy.into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

async fn submit(db: &TestDb, account: Uuid, benef: Uuid, ccy: &str, amount: &str) {
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: ccy.into(),
            amount: d(amount),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn policy(
    db: &TestDb,
    product: &str,
    charge: &str,
    settle: &str,
    kind: FeeKind,
    amount: &str,
    below: Option<&str>,
    disclosure: &str,
) {
    fees::set_fee_policy(
        &db.pool,
        SetFeePolicyRequest {
            tenant_key: "platform".into(),
            product_code: product.into(),
            currency: charge.into(),
            settlement_currency: settle.into(),
            kind,
            amount: d(amount),
            event_name: None,
            condition_below: below.map(d),
            disclosure_text: disclosure.into(),
            effective_from: date("2026-01-01"),
            effective_to: None,
            actor: "pricing".into(),
        },
    )
    .await
    .unwrap();
}

async fn sweep(db: &TestDb, on: &str) -> fees::FeeSweepResult {
    fees::run_fee_sweep(&db.pool, date(on), "fee-engine")
        .await
        .unwrap()
}

async fn waive(db: &TestDb, movement: Uuid, reason: &str, on: &str) {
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
    .unwrap();
}

async fn accrue(db: &TestDb, account: Uuid, ccy: Currency, on: &str) -> Decimal {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: ccy,
            on_date: date(on),
        },
    )
    .await
    .unwrap()
    .accrued_amount
}

async fn seed_terms_min(db: &TestDb, product: &str, ccy: &str, rate: &str, min: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, min_balance, effective_from) \
         VALUES ($1, $2, $3, $4, 'act_365_fixed', 'monthly', 0, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(product)
    .bind(ccy)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(Decimal::from_str_exact(min).unwrap())
    .bind(date("2026-01-01"))
    .execute(&db.pool)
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
// WS 2.1 item 1 — one canonical balance formula. A payment reservation is
// a held debit (TR-22): it reduces availability only — it is never booked,
// and it is never subtracted twice.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn temporal_snapshot_agrees_with_balance_view_with_held_debits() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", false, &["GBP"]).await;
    let account = open_acct(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "1000.00").await;

    payment_config(&db, "GBP", "5.00", "3.00", "2.00").await;
    let benef = beneficiary(&db, account, "GBP", "Acme Supplies Ltd").await;
    submit(&db, account, benef, "GBP", "100.00").await; // reservation: held debit 110, today

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        view.booked,
        d("1000.00"),
        "a held reservation debit is not booked"
    );
    assert_eq!(view.held, d("110.00"));
    assert_eq!(view.available, d("890.00"));
    assert_eq!(view.pending, Decimal::ZERO);
    assert_eq!(view.pending_debits, Decimal::ZERO);

    let snap = statements::balance_as_of(&db.pool, account, Currency::Gbp, today())
        .await
        .unwrap();
    assert_eq!(
        snap.booked, view.booked,
        "temporal booked agrees with the current view"
    );
    assert_eq!(
        snap.available, view.available,
        "temporal available agrees — no double subtraction"
    );
    assert_eq!(snap.held, view.held);
    assert_eq!(snap.pending, view.pending);
}

#[tokio::test]
async fn statement_closing_and_lines_use_canonical_booked() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", false, &["GBP"]).await;
    let account = open_acct(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "1000.00").await;

    payment_config(&db, "GBP", "5.00", "3.00", "2.00").await;
    let benef = beneficiary(&db, account, "GBP", "Acme Supplies Ltd").await;
    submit(&db, account, benef, "GBP", "100.00").await;

    let t = today();
    let st = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: t - chrono::Duration::days(1),
            to: t + chrono::Duration::days(1),
        },
    )
    .await
    .unwrap();

    assert_eq!(st.opening.booked, d("1000.00"));
    assert_eq!(
        st.closing.booked,
        d("1000.00"),
        "the reservation is not booked"
    );
    assert_eq!(
        st.closing.available,
        d("890.00"),
        "but it reduces availability (TR-22)"
    );
    assert_eq!(st.closing.held, d("110.00"));

    // The reservation line: shown, availability-only — never counted in booked.
    let reservation = st
        .lines
        .iter()
        .find(|l| {
            matches!(l.movement.status, MovementStatus::Held)
                && matches!(l.movement.direction, Direction::Debit)
        })
        .expect("the reservation line is shown");
    assert!(
        !reservation.affects_booked,
        "held debits do not affect booked"
    );

    // FR-703: the running booked figure reconciles line by line to the closing.
    let last = st.lines.last().expect("lines exist");
    assert_eq!(
        last.running_booked, st.closing.booked,
        "the reconciliation rail holds"
    );
}

// ---------------------------------------------------------------------------
// WS 2.1 item 2 — statement fees are scoped to the statement currency and
// net fee-engine charges against waivers.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn statement_fees_are_scoped_to_the_statement_currency() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", false, &["GBP", "EUR"]).await;
    let account = open_acct(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "1000.00").await;
    fund(&db, account, Currency::Eur, "500.00").await;

    payment_config(&db, "GBP", "5.00", "3.00", "2.00").await; // fee_total 10.00
    payment_config(&db, "EUR", "1.00", "0.50", "0.25").await; // fee_total 1.75
    let gbp_b = beneficiary(&db, account, "GBP", "Acme Supplies Ltd").await;
    let eur_b = beneficiary(&db, account, "EUR", "Euro Trader BV").await;
    submit(&db, account, gbp_b, "GBP", "100.00").await;
    submit(&db, account, eur_b, "EUR", "50.00").await;

    let t = today();
    let from = t - chrono::Duration::days(1);
    let to = t + chrono::Duration::days(1);
    let gbp = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from,
            to,
        },
    )
    .await
    .unwrap();
    let eur = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Eur,
            from,
            to,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        gbp.fees,
        d("10.00"),
        "the GBP statement discloses GBP payment fees only"
    );
    assert_eq!(
        eur.fees,
        d("1.75"),
        "the EUR statement discloses EUR payment fees only"
    );
}

#[tokio::test]
async fn statement_fees_net_fee_engine_charges_against_waivers() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", false, &["GBP"]).await;
    let account = open_acct(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "100.00").await;
    policy(
        &db,
        "CURRENT",
        "GBP",
        "GBP",
        FeeKind::Periodic,
        "5.00",
        None,
        "Monthly GBP account fee",
    )
    .await;

    let r = sweep(&db, "2026-02-15").await;
    assert_eq!(r.charged.len(), 1);

    let st = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-02-01"),
            to: date("2026-02-28"),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.fees, d("5.00"), "a fee-engine charge is disclosed");

    waive(&db, r.charged[0].movement_id, "goodwill", "2026-02-20").await;
    let st2 = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-02-01"),
            to: date("2026-02-28"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        st2.fees,
        Decimal::ZERO,
        "the waiver nets the charge to zero"
    );
}

#[tokio::test]
async fn jpy_fee_settlement_rounds_to_whole_yen() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", false, &["GBP", "JPY"]).await;
    let account = open_acct(&db, "CURRENT").await;
    fund(&db, account, Currency::Gbp, "100.00").await;
    policy(
        &db,
        "CURRENT",
        "GBP",
        "JPY",
        FeeKind::Periodic,
        "1.00",
        None,
        "GBP fee settled in yen",
    )
    .await;
    seed_rate(&db, "GBP", "JPY", "123.456").await;

    let r = sweep(&db, "2026-02-15").await;
    assert_eq!(r.charged.len(), 1);
    let f = &r.charged[0];
    assert_eq!(f.settlement_currency, Currency::Jpy);
    // BR-04: whole yen only — 1.00 GBP × 123.456 settles as 123 JPY.
    assert_eq!(f.amount_settled, d("123"));

    let stored: Decimal = sqlx::query_scalar("SELECT amount FROM movements WHERE id = $1")
        .bind(f.movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored, d("123"), "the movement stores whole yen");
}

// ---------------------------------------------------------------------------
// WS 2.1 item 1 (consumers) — the interest basis and the conditional-fee
// threshold read the same canonical booked figure: a held reservation debit
// is not booked, so min_balance 950 is met by the 1000 and the conditional
// fee (below 950) does not bite.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn interest_and_conditional_fee_use_canonical_booked() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", true, &["GBP"]).await;
    seed_terms_min(&db, "SAVINGS", "GBP", "0.0365", "950.00").await;
    let account = open_acct(&db, "SAVINGS").await;
    fund(&db, account, Currency::Gbp, "1000.00").await;

    payment_config(&db, "GBP", "5.00", "3.00", "2.00").await;
    let benef = beneficiary(&db, account, "GBP", "Acme Supplies Ltd").await;
    submit(&db, account, benef, "GBP", "100.00").await; // held debit 110, today

    let t = today();
    // Canonical booked = 1000 (the reservation is not booked): min_balance
    // 950 is met → the accrual lands. The old basis (890) suppressed it.
    let a = accrue(&db, account, Currency::Gbp, &t.to_string()).await;
    assert_eq!(
        a,
        d("0.10"),
        "1000 × 0.0365 / 365 — the reservation does not suppress"
    );

    // Conditional fee: same basis — booked 1000 is above the 950 threshold.
    policy(
        &db,
        "SAVINGS",
        "GBP",
        "GBP",
        FeeKind::Conditional,
        "2.00",
        Some("950.00"),
        "Below-minimum account fee",
    )
    .await;
    let r = sweep(&db, &t.to_string()).await;
    assert!(
        r.charged.is_empty(),
        "booked 1000 is above the 950 threshold — no fee"
    );
}
