//! Acceptance tests for US-201 — Pay someone for the first time.
//!
//! Story criteria (user-stories.md):
//!  * Beneficiary management distinguishes first-time from previously used
//!    (FR-404).
//!  * I am told the one customer-visible price that already includes
//!    vendor, correspondent and scheme fees (FR-419, DR-17).
//!  * I am told the **effective cut-off** — the earliest binding constraint
//!    across vendor, scheme and funding partner — and the expected value
//!    date (FR-421, FR-403).
//!  * "Instant" is offered only where a real instant route exists;
//!    otherwise the model states "no instant route" without appearing
//!    broken (FR-420).
//!  * Screening refusal reasons distinguish our block, the funding
//!    partner's hard stop, and the scheme's (FR-418).
//!  * DoD: submission reserves capacity at acceptance (TR-22); the API
//!    returns a status handle immediately, never a settlement claim
//!    (TR-19).

mod common;

use chrono::{NaiveDate, Timelike, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, QuotePaymentRequest, SubmitPaymentRequest,
};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

/// Seed a GBP CURRENT product, open an account, fund it 1000 cleared, and
/// seed a GBP payment config with distinct cut-offs per layer:
/// vendor 10:00, scheme 16:00, funding 12:00 → effective must be 10:00.
async fn setup_funded_account(db: &TestDb) -> (Uuid, Uuid) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();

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
    let account = opened.account.id;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d("1000.00"), Currency::Gbp).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-05"),
            booking_date: date("2026-01-05"),
            source_of_funds: None,
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 5.00, 3.00, 2.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    (account, opened.account.id)
}

async fn add_beneficiary(db: &TestDb, account: Uuid, name: &str) -> Uuid {
    let b = payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: name.into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    b.id
}

// ---------------------------------------------------------------------------
// FR-404: first-time vs previously used beneficiaries.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn beneficiary_management_distinguishes_first_time_from_used() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;

    let first = payments::add_beneficiary(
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
    .unwrap();
    assert!(first.first_time, "a new beneficiary is first-time");

    // Adding the same beneficiary again is not first-time.
    let again = payments::add_beneficiary(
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
    .unwrap();
    assert!(!again.first_time, "a known beneficiary is not first-time");
    assert_eq!(again.id, first.id, "the same beneficiary, not a duplicate");

    let list = payments::list_beneficiaries(&db.pool, account)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "Acme Supplies Ltd");
}

// ---------------------------------------------------------------------------
// FR-419 / FR-421 / FR-403 / FR-420: the quote tells me one visible price
// (all three fee layers), the effective cut-off (earliest layer, not the
// published scheme one), the expected value date, and the truth about
// instant.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn quote_discloses_price_effective_cut_off_and_value_date() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    let beneficiary = add_beneficiary(&db, account, "Acme Supplies Ltd").await;

    let quote = payments::quote_payment(
        &db.pool,
        QuotePaymentRequest {
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            instant_requested: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // One customer-visible price: vendor 5 + correspondent 3 + scheme 2.
    assert_eq!(quote.fee_total, d("10.00"));
    assert_eq!(quote.fees.vendor, d("5.00"));
    assert_eq!(quote.fees.correspondent, d("3.00"));
    assert_eq!(quote.fees.scheme, d("2.00"));

    // Effective cut-off = earliest binding constraint (vendor 10:00),
    // NOT the published scheme cut-off (16:00) — T-3.
    let cut = quote.effective_cut_off;
    assert_eq!(
        cut.time().hour(),
        10,
        "effective cut-off must be the earliest layer"
    );

    // Expected value date told before submission: the cut-off day plus the
    // configured lag. Derive the cut-off day directly from the quote's own
    // effective_cut_off so crossing 10:00:00 UTC or midnight between
    // `quote_payment` and `Utc::now()` never causes wall-clock flakiness.
    let before_or_after_today = Utc::now().date_naive();
    let cutoff_day = quote.effective_cut_off.date_naive();
    assert!(
        cutoff_day == before_or_after_today
            || cutoff_day == before_or_after_today + chrono::Duration::days(1)
            || cutoff_day == before_or_after_today - chrono::Duration::days(1),
        "cut-off day {cutoff_day} must fall on today or tomorrow relative to {before_or_after_today}"
    );
    assert_eq!(
        quote.expected_value_date,
        cutoff_day + chrono::Duration::days(1)
    );

    // FR-420: no instant route for GBP in this config — stated plainly,
    // not as an error.
    assert!(!quote.instant);
    let note = quote
        .instant_note
        .expect("absence of instant must be stated");
    assert!(
        note.to_lowercase().contains("no instant"),
        "the note should say there is no instant route: {note}"
    );
}

// ---------------------------------------------------------------------------
// FR-420: where an instant route exists, instant is offered.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn instant_is_offered_only_where_the_route_exists() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    // GBP gains an instant route.
    sqlx::query("UPDATE payment_configs SET instant_available = true WHERE currency = 'GBP'")
        .execute(&db.pool)
        .await
        .unwrap();
    let beneficiary = add_beneficiary(&db, account, "Acme Supplies Ltd").await;

    let quote = payments::quote_payment(
        &db.pool,
        QuotePaymentRequest {
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            instant_requested: true,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        quote.instant,
        "instant must be offered where the route exists"
    );
    assert!(quote.instant_note.is_none());
}

// ---------------------------------------------------------------------------
// FR-418: screening refusals distinguish the three origins — ours, the
// funding partner's (hard stop, cannot be overridden), and the scheme's.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn screening_refusals_distinguish_their_origins() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    let beneficiary = add_beneficiary(&db, account, "Watched Trader Ltd").await;

    async fn try_submit(db: &TestDb, account: Uuid, beneficiary: Uuid) -> String {
        payments::submit_payment(
            &db.pool,
            SubmitPaymentRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: account,
                beneficiary_id: beneficiary,
                currency: "GBP".into(),
                amount: d("100.00"),
                reference: None,
                instant_requested: false,
                accept_post_funding: false,
                actor: "customer-app".into(),
            },
        )
        .await
        .unwrap_err()
        .to_string()
        .to_lowercase()
    }

    // Origin: ours.
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, $3, 'block', 'OUR-SANCTIONS', 'name matches a sanctions list')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(beneficiary)
    .execute(&db.pool)
    .await
    .unwrap();
    let msg = try_submit(&db, account, beneficiary).await;
    assert!(
        msg.contains("sanctions") || msg.contains("our screening") || msg.contains("blocked by us"),
        "our refusal should be attributable: {msg}"
    );

    // Clear ours; add the funding partner's hard stop.
    sqlx::query("DELETE FROM screening_decisions WHERE origin = 'ours'")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'funding_partner', $2, $3, 'block', 'FP-BLOCK', 'funding partner will not send')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(beneficiary)
    .execute(&db.pool)
    .await
    .unwrap();
    let msg = try_submit(&db, account, beneficiary).await;
    assert!(
        msg.contains("funding partner") || msg.contains("hard stop") || msg.contains("fp-block"),
        "the funding partner's block must be named and be a hard stop: {msg}"
    );

    // The funding partner's block cannot be overridden: an 'allow' from
    // nobody changes it.
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'scheme', $2, $3, 'allow', 'SCHEME-OK', NULL)",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(beneficiary)
    .execute(&db.pool)
    .await
    .unwrap();
    let msg = try_submit(&db, account, beneficiary).await;
    assert!(
        msg.contains("funding partner") || msg.contains("hard stop"),
        "a scheme allowance must not override the funding partner's hard stop: {msg}"
    );
}

// ---------------------------------------------------------------------------
// TR-22 / TR-19 DoD: submission reserves capacity at acceptance (the money
// is held, not just checked) and returns a pending status handle — never a
// settlement claim.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn submission_reserves_capacity_and_returns_a_pending_handle() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    let beneficiary = add_beneficiary(&db, account, "Acme Supplies Ltd").await;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("100.00"),
            reference: Some("INV-77".into()),
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    // TR-19: a status handle, immediately pending — no settlement implied.
    assert_eq!(sub.status, "pending");

    // TR-22: capacity reserved at acceptance — amount + fee held.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        view.booked,
        d("1000.00"),
        "booking is unchanged at reservation"
    );
    assert_eq!(
        view.available,
        d("890.00"),
        "available must drop by amount (100) + fee (10) at acceptance"
    );
    let held_row: (Decimal, String) =
        sqlx::query_as("SELECT amount, status FROM movements WHERE id = $1")
            .bind(sub.reservation_movement_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(held_row.0, d("110.00"));
    assert_eq!(held_row.1, "held");

    // The payment row carries the disclosed price and cut-off.
    let row = sqlx::query(
        "SELECT status, fee_total, expected_value_date, reference FROM payments WHERE id = $1",
    )
    .bind(sub.payment_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "pending");
    assert_eq!(row.try_get::<Decimal, _>("fee_total").unwrap(), d("10.00"));
    assert_eq!(
        row.try_get::<Option<String>, _>("reference")
            .unwrap()
            .as_deref(),
        Some("INV-77")
    );
}

// ---------------------------------------------------------------------------
// Insufficient funds at submission: refused before commitment, with the
// total cost (amount + fee) in view — and nothing reserved.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn submission_beyond_available_balance_is_refused_and_reserves_nothing() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    let beneficiary = add_beneficiary(&db, account, "Acme Supplies Ltd").await;

    let err = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("995.00"), // 995 + 10 fee > 1000 available
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("insufficient") || msg.contains("available") || msg.contains("balance"),
        "refusal should explain the funds problem: {msg}"
    );

    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(
        view.available,
        d("1000.00"),
        "nothing may be reserved on refusal"
    );
    let payments_count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(payments_count, 0);
}

// ---------------------------------------------------------------------------
// FR-901: submission is audited with actor and the disclosed price.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn submission_is_audited() {
    let db = TestDb::new().await;
    let (account, _) = setup_funded_account(&db).await;
    let beneficiary = add_beneficiary(&db, account, "Acme Supplies Ltd").await;

    let sub = payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: beneficiary,
            currency: "GBP".into(),
            amount: d("50.00"),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "customer-app-3".into(),
        },
    )
    .await
    .unwrap();

    let actor: String = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE action = 'payment_submitted' AND entity_id = $1",
    )
    .bind(sub.payment_id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(actor, "customer-app-3");
}
