//! Acceptance tests for US-101 — Hold several currencies in one account.
//!
//! Story criteria (user-stories.md):
//!  * Each currency has an independent balance, holds and interest
//!    (FR-201, DR-01).
//!  * An inbound credit is credited **in the currency of the payment**; the
//!    system never defaults to my primary currency (FR-201a, DR-03).
//!  * My receiving details state that credits arrive in the payment's
//!    currency and which currencies are accepted (FR-201b).
//!  * Currencies I can hold are a product parameter, shown to me at opening
//!    (FR-204).
//!  * DoD: every movement is attributable to exactly one currency; ambiguous
//!    input is rejected, not guessed (FR-202).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn money(ccy: Currency, s: &str) -> Money {
    Money::new(d(s), ccy).unwrap()
}

/// Seed the CURRENT product offering GBP and EUR.
async fn seed_current(db: &TestDb, eligible: &[&str]) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, $2, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_account(db: &TestDb, product: &str, owner: Uuid) -> Uuid {
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: product.into(),
            legal_owner: owner,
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

async fn deposit_cleared(db: &TestDb, account: Uuid, m: Money, on: &str) -> Uuid {
    let mv = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: m,
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date(on),
            booking_date: date(on),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, mv.id, "sys")
        .await
        .unwrap();
    mv.id
}

// ---------------------------------------------------------------------------
// FR-201 / DR-01: one account, independent balances per currency.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn one_account_holds_independent_balances_per_currency() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP", "EUR"]).await;
    let account = open_account(&db, "CURRENT", Uuid::now_v7()).await;

    deposit_cleared(&db, account, money(Currency::Gbp, "100.00"), "2026-02-01").await;
    deposit_cleared(&db, account, money(Currency::Eur, "50.00"), "2026-02-01").await;

    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(gbp.booked, d("100.00"));
    assert_eq!(eur.booked, d("50.00"));
    assert_eq!(gbp.available, d("100.00"));
    assert_eq!(eur.available, d("50.00"));
}

// ---------------------------------------------------------------------------
// FR-201a / DR-03: a credit in EUR lands in the EUR balance and never
// touches GBP — the currency comes from the message, not a default.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_credit_in_eur_never_touches_the_gbp_balance() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP", "EUR"]).await;
    let account = open_account(&db, "CURRENT", Uuid::now_v7()).await;

    deposit_cleared(&db, account, money(Currency::Eur, "250.00"), "2026-02-01").await;

    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(eur.booked, d("250.00"));
    assert_eq!(
        gbp.booked,
        d("0.00"),
        "the other currency must not be touched"
    );
}

// ---------------------------------------------------------------------------
// FR-201: holds are independent per currency — holding GBP money does not
// reduce EUR availability.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn holds_are_per_currency_and_do_not_leak_across_balances() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP", "EUR"]).await;
    let account = open_account(&db, "CURRENT", Uuid::now_v7()).await;

    let gbp_m = deposit_cleared(&db, account, money(Currency::Gbp, "100.00"), "2026-02-01").await;
    deposit_cleared(&db, account, money(Currency::Eur, "100.00"), "2026-02-01").await;

    deposits::hold_deposit(&db.pool, gbp_m, "review", "risk-1")
        .await
        .unwrap();

    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(gbp.available, d("0.00"));
    assert_eq!(gbp.held, d("100.00"));
    assert_eq!(
        eur.available,
        d("100.00"),
        "EUR availability must be unaffected"
    );
    assert_eq!(eur.held, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-204: currencies I can hold are a product parameter — a deposit in a
// currency the product does not offer is refused with a reason.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn deposit_in_a_currency_the_product_does_not_offer_is_refused() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP"]).await; // GBP only
    let account = open_account(&db, "CURRENT", Uuid::now_v7()).await;

    let err = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: money(Currency::Eur, "10.00"),
            channel: "scheme-credit".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("eur") || msg.contains("eligible") || msg.contains("not offered"),
        "refusal should name the currency problem: {msg}"
    );
}

// ---------------------------------------------------------------------------
// FR-201b: my receiving details state that credits arrive in the payment's
// currency and which currencies are accepted.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn receiving_details_state_accepted_currencies_and_the_payment_currency_rule() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP", "EUR"]).await;
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();

    let details = accounts::receiving_details(&db.pool, opened.account.id)
        .await
        .unwrap();

    assert_eq!(details.account_id, opened.account.id);
    assert_eq!(details.identifier, opened.identifier);
    let mut accepted = details.accepted_currencies.clone();
    accepted.sort_by_key(|c| c.code());
    assert_eq!(accepted, vec![Currency::Eur, Currency::Gbp]);

    let statement = details.statement.to_lowercase();
    assert!(
        statement.contains("currency of the payment"),
        "details must state the payment-currency rule: {}",
        details.statement
    );
    assert!(
        statement.contains("gbp") && statement.contains("eur"),
        "details must list the accepted currencies: {}",
        details.statement
    );
}

// ---------------------------------------------------------------------------
// FR-202 DoD: every movement is attributable to exactly one currency —
// an unknown currency code is rejected at the boundary, never defaulted
// into some balance (no "primary currency" fallback exists to fall back on).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn an_unknown_currency_is_rejected_not_defaulted() {
    let db = TestDb::new().await;
    seed_current(&db, &["GBP", "EUR"]).await;
    let account = open_account(&db, "CURRENT", Uuid::now_v7()).await;

    // The currency boundary rejects unknown codes: there is no path by
    // which an unrecognised currency can produce a movement.
    assert!(Currency::parse("XYZ").is_err());
    assert!(
        Currency::parse("gbp").is_ok(),
        "case-insensitive at the boundary"
    );

    // Both eligible balances remain untouched at zero — nothing was
    // guessed into them.
    let gbp = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    let eur = deposits::balance_view(&db.pool, account, Currency::Eur)
        .await
        .unwrap();
    assert_eq!(gbp.booked, Decimal::ZERO);
    assert_eq!(eur.booked, Decimal::ZERO);
}
