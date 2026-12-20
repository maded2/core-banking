//! Acceptance tests for implementation-plan workstream 2.2 — interest
//! engine & single-reversal guards.
//!
//! Verified against the code (2026-12-13), before writing these tests:
//!
//!  * `parse_tiers`' ascending-band check is **dead code**: `prev = Some(u)`
//!    sits inside `if let (Some(u), Some(p))` which requires `prev` to
//!    already be `Some` — `prev` starts `None` and is never updated, so
//!    "tier bands must ascend by threshold" never fires and descending
//!    configurations pass validation silently.
//!  * `accrued_interest()` reports every accrual up to `as_of`, including
//!    accruals already capitalised by a posting — the accrued-not-posted
//!    figure never resets after monthly capitalisation. `post_accrued()`
//!    conversely has **no migration-opening term** — a declared
//!    `opening_accrued` is reported on statements but never paid.
//!  * `reverse_posting` inserts a movement for `net` unconditionally; a
//!    posting that netted zero (withholding consumed the gross) violates
//!    `CHECK (amount > 0)` with a raw database error.
//!  * `reverse_deposit`'s "already been reversed" guard is dead: nothing
//!    in `src/` ever sets status `'reversed'`. The plan's partial-unique
//!    index cannot work as written — deposit reversals insert with a
//!    **NULL channel** (the `'deposit-reversal'` value does not exist in
//!    `src/`), and transfer-reversal legs point at **each other**, not at
//!    the original, so uniqueness on `counterpart_movement_id` cannot see
//!    a second reversal of the same original. Corrected design pinned
//!    here: lock the original `FOR UPDATE` and read the state off the
//!    audited reversal record — the record is what "was reversed" means,
//!    so the original's frozen content is never edited (three suites pin
//!    that philosophy); and FR-509 reads `available`, not `booked`.

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::interest::{
    self, AccrualRequest, CapitaliseRequest, ReversePostingRequest,
};
use corebank_backend::service::migration::{self, ReceiveBookRequest, StageOpeningRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use corebank_backend::service::transfers::{self, ReverseTransferRequest, TransferRequest};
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

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

async fn seed_product(db: &TestDb, code: &str) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, true, ARRAY['GBP','EUR'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_terms_wh(db: &TestDb, product: &str, ccy: &str, rate: &str, withholding: &str) {
    sqlx::query(
        "INSERT INTO interest_terms (id, product_code, currency, annual_rate, \
         day_count_basis, capitalisation, withholding_rate, effective_from) \
         VALUES ($1, $2, $3, $4, 'act_365_fixed', 'monthly', $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(product)
    .bind(ccy)
    .bind(Decimal::from_str_exact(rate).unwrap())
    .bind(Decimal::from_str_exact(withholding).unwrap())
    .bind(date("2026-01-01"))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_savings(db: &TestDb, product: &str) -> Uuid {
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

async fn fund(db: &TestDb, account: Uuid, amount: &str, value: &str) -> Uuid {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp(amount),
            channel: "opening".into(),
            counterparty: None,
            value_date: date(value),
            booking_date: date(value),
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

async fn accrue(db: &TestDb, account: Uuid, on: &str) -> Decimal {
    interest::accrue_day(
        &db.pool,
        AccrualRequest {
            account_id: account,
            currency: Currency::Gbp,
            on_date: date(on),
        },
    )
    .await
    .unwrap()
    .accrued_amount
}

async fn capitalise(db: &TestDb, account: Uuid, period_end: &str) -> Option<interest::Posting> {
    interest::capitalise_month(
        &db.pool,
        CapitaliseRequest {
            account_id: account,
            currency: Currency::Gbp,
            period_end: date(period_end),
            actor: "capitalisation-engine".into(),
        },
    )
    .await
    .unwrap()
}

async fn accrued_at(db: &TestDb, account: Uuid, on: &str) -> Decimal {
    interest::accrued_interest(&db.pool, account, Currency::Gbp, date(on))
        .await
        .unwrap()
}

async fn booked(db: &TestDb, account: Uuid) -> Decimal {
    deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap()
        .booked
}

async fn reverse_dep(
    db: &TestDb,
    movement: Uuid,
    amount: &str,
    reason: &str,
    on: &str,
    actor: &str,
) -> Result<Uuid, Error> {
    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: movement,
            amount: gbp(amount),
            reason: reason.into(),
            value_date: date(on),
            actor: actor.into(),
        },
    )
    .await
    .map(|m| m.id)
}

async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    amount: &str,
    on: &str,
    actor: &str,
) -> transfers::TransferResult {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: gbp(amount),
            reference: None,
            idempotency_key: format!("ws22-{}", Uuid::now_v7()),
            value_date: date(on),
            actor: actor.into(),
        },
    )
    .await
    .unwrap()
}

async fn reverse_xfer(
    db: &TestDb,
    original_debit: Uuid,
    reason: &str,
    on: NaiveDate,
) -> Result<transfers::ReversalResult, Error> {
    transfers::reverse_transfer(
        &db.pool,
        ReverseTransferRequest {
            original_debit_movement_id: original_debit,
            reason: reason.into(),
            value_date: on,
            actor: "ops-3".into(),
        },
    )
    .await
}

async fn receive_batch(db: &TestDb, tenant: &str, source: &str, cutover: &str) -> Uuid {
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: tenant.into(),
            source_name: source.into(),
            cutover_date: date(cutover),
            mapping_version: "v1".into(),
            actor: "migration-lead".into(),
        },
    )
    .await
    .unwrap();
    // The fixture book carries no control totals; the A-14 declaration
    // scopes the parity gate (FR-1111, WS 2.5).
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();
    batch
}

#[allow(clippy::too_many_arguments)]
async fn stage_opening(
    db: &TestDb,
    batch: Uuid,
    source_acct: &str,
    product: &str,
    owner: Uuid,
    ccy: &str,
    balance: &str,
    accrued: Option<&str>,
    disclosure: Option<&str>,
) -> Result<(), Error> {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source_acct.into(),
            product_code: product.into(),
            legal_owner: owner,
            currency: ccy.into(),
            opening_balance: d(balance),
            opening_accrued: accrued.map(d),
            accrued_disclosure: disclosure.map(|t| t.into()),
        },
    )
    .await
}

async fn committed_account(db: &TestDb, batch: Uuid, source_acct: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT account_id FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND account_id IS NOT NULL \
         LIMIT 1",
    )
    .bind(batch)
    .bind(source_acct)
    .fetch_one(&db.pool)
    .await
    .unwrap()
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

async fn submit_payment(db: &TestDb, account: Uuid, benef: Uuid, ccy: &str, amount: &str) {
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

// ---------------------------------------------------------------------------
// WS 2.2 item 2 — accrued-not-posted resets cleanly after capitalisation,
// while time travel stays honest: the watermark is the latest posting
// period_end at or before the view date, so a back-dated view still shows
// accruals that had not been capitalised as of that date.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn accrued_resets_after_capitalisation() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms_wh(&db, "SAVINGS", "GBP", "0.0365", "0").await;
    let account = open_savings(&db, "SAVINGS").await;
    fund(&db, account, "36500.00", "2026-01-01").await;

    assert_eq!(accrue(&db, account, "2026-01-10").await, d("3.65"));
    assert_eq!(accrue(&db, account, "2026-01-31").await, d("3.65"));

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .expect("January accrued");
    assert_eq!(posting.accrued_total, d("7.30"));

    // As of Jan 15 the capitalisation had not happened — the Jan 10
    // accrual is still accrued-not-posted.
    assert_eq!(accrued_at(&db, account, "2026-01-15").await, d("3.65"));
    // As of the capitalisation date itself — and after — those accruals
    // are principal: the figure resets to zero, never re-reports them.
    assert_eq!(accrued_at(&db, account, "2026-01-31").await, Decimal::ZERO);
    assert_eq!(accrued_at(&db, account, "2026-02-15").await, Decimal::ZERO);
}

// ---------------------------------------------------------------------------
// WS 2.2 item 2 — a declared migration opening accrual is reported from
// the cut-over and paid exactly once: at the first posting (month-end or
// closure), never re-paid in a later period.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn migrated_opening_accrual_is_paid_once() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms_wh(&db, "SAVINGS", "GBP", "0.0365", "0").await;

    let batch = receive_batch(&db, "platform", "legacy-bank", "2026-03-01").await;
    stage_opening(
        &db,
        batch,
        "SRC-1",
        "SAVINGS",
        Uuid::now_v7(),
        "GBP",
        "100.00",
        Some("2.25"),
        Some("source-stated monthly simple"),
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    let account = committed_account(&db, batch, "SRC-1").await;

    // Reported from the cut-over, before any posting exists.
    assert_eq!(accrued_at(&db, account, "2026-03-15").await, d("2.25"));

    // The first posting pays the opening figure once — alongside the
    // month's own accrual (100 × 0.0365 / 365 = 0.01).
    assert_eq!(accrue(&db, account, "2026-03-31").await, d("0.01"));
    let first = capitalise(&db, account, "2026-03-31")
        .await
        .expect("March accrued");
    assert_eq!(
        first.accrued_total,
        d("2.26"),
        "the opening figure is paid once"
    );

    // The next period pays only what accrued in it — never the opening.
    accrue(&db, account, "2026-04-30").await;
    let second = capitalise(&db, account, "2026-04-30")
        .await
        .expect("April accrued");
    assert!(
        second.accrued_total < d("0.05"),
        "the opening figure is not re-paid: {}",
        second.accrued_total
    );
}

// ---------------------------------------------------------------------------
// WS 2.2 item 2 — a posting that netted zero (withholding consumed the
// gross) has nothing to reverse: a plain-language refusal, never a
// CHECK (amount > 0) constraint violation.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn zero_net_posting_cannot_be_reversed_cleanly() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_terms_wh(&db, "SAVINGS", "GBP", "0.0365", "1.000000").await;
    let account = open_savings(&db, "SAVINGS").await;
    fund(&db, account, "36500.00", "2026-01-01").await;
    accrue(&db, account, "2026-01-31").await;

    let posting = capitalise(&db, account, "2026-01-31")
        .await
        .expect("January accrued");
    assert_eq!(posting.net, Decimal::ZERO, "withholding consumed the gross");
    assert!(posting.movement_id.is_none(), "nothing was paid in");

    let err = interest::reverse_posting(
        &db.pool,
        ReversePostingRequest {
            posting_id: posting.id,
            value_date: date("2026-02-01"),
            reason: "wrong period".into(),
            actor: "ops-2".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("nothing"),
        "a plain-language refusal, not a constraint violation: {err}"
    );
}

// ---------------------------------------------------------------------------
// WS 2.2 item 3 — a deposit is reversed once. The guard existed but was
// dead code (nothing could ever see a prior reversal); the corrected
// design locks the original FOR UPDATE and reads the state off the
// audited reversal record — the original itself is never edited.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_deposit_cannot_be_reversed_twice() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT").await;
    let account = open_savings(&db, "CURRENT").await;
    let m = fund(&db, account, "300.00", "2026-02-01").await;

    reverse_dep(
        &db,
        m,
        "300.00",
        "sender recalled the payment",
        "2026-02-03",
        "ops-3",
    )
    .await
    .expect("the first reversal posts");

    let err = reverse_dep(&db, m, "300.00", "again", "2026-02-04", "ops-4")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("already"),
        "names the rail: {err}"
    );

    // Exactly one reversal exists; the original carries the stamp; the
    // balance nets to zero.
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE counterpart_movement_id = $1",
    )
    .bind(m)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(m)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    // The original is never edited — the reversal record is the trace.
    assert_eq!(status, "cleared");
    assert_eq!(booked(&db, account).await, Decimal::ZERO);
}

// ---------------------------------------------------------------------------
// WS 2.2 item 3 — a transfer is reversed once. The plan's unique-index
// design cannot see a second reversal (the legs point at each other, not
// at the original), so the audited reversal record is the rail — and the
// recoverability check reads availability, not booked.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_transfer_cannot_be_reversed_twice() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT").await;
    let a = open_savings(&db, "CURRENT").await;
    let b = open_savings(&db, "CURRENT").await;
    fund(&db, a, "1000.00", "2026-01-01").await;
    fund(&db, b, "500.00", "2026-01-01").await;

    let t = xfer(&db, a, b, "100.00", "2026-02-01", "alice").await;
    let rev = reverse_xfer(&db, t.debit_movement_id, "sent in error", today())
        .await
        .expect("the first reversal posts");
    assert_eq!(rev.amount, d("100.00"));

    // B still holds the funds, so the booked lens would allow a second
    // reversal — the record guard must refuse it.
    let err = reverse_xfer(&db, t.debit_movement_id, "again", today())
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("already"),
        "names the rail: {err}"
    );

    assert_eq!(booked(&db, a).await, d("1000.00"));
    assert_eq!(booked(&db, b).await, d("500.00"));
    let status: String = sqlx::query_scalar("SELECT status FROM movements WHERE id = $1")
        .bind(t.debit_movement_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    // The original leg is never edited — the reversal record is the trace.
    assert_eq!(status, "cleared");
}

// ---------------------------------------------------------------------------
// WS 2.2 item 3 — the race: two concurrent reversals of the same deposit
// serialise on the row lock; exactly one posts.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn concurrent_deposit_reversals_serialise() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT").await;
    let account = open_savings(&db, "CURRENT").await;
    let m = fund(&db, account, "300.00", "2026-02-01").await;

    let (r1, r2) = tokio::join!(
        reverse_dep(&db, m, "300.00", "recall one", "2026-02-03", "ops-1"),
        reverse_dep(&db, m, "300.00", "recall two", "2026-02-03", "ops-2"),
    );
    let results = [r1, r2];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "exactly one concurrent reversal may post");
    let refused = results
        .iter()
        .find_map(|r| r.as_ref().err())
        .expect("the loser is refused");
    assert!(
        format!("{refused}").to_lowercase().contains("already"),
        "the loser hears why: {refused}"
    );
    assert_eq!(booked(&db, account).await, Decimal::ZERO);
}

// ---------------------------------------------------------------------------
// WS 2.2 item 3 — FR-509 speaks in availability: the destination's booked
// figure still covers the transfer, but 30 of it is reserved by a payment,
// so reversing would take availability below zero — refuse.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_reversal_needs_available_not_booked() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT").await;
    let a = open_savings(&db, "CURRENT").await;
    let b = open_savings(&db, "CURRENT").await;
    fund(&db, a, "1000.00", "2026-01-01").await;

    let t = xfer(&db, a, b, "100.00", "2026-02-01", "alice").await;

    // B commits 30 of the received 100 to a payment reservation (held
    // debit): booked still reads 100, availability is 70.
    payment_config(&db, "GBP", "5.00", "3.00", "2.00").await;
    let benef = beneficiary(&db, b, "GBP", "Acme Supplies Ltd").await;
    submit_payment(&db, b, benef, "GBP", "20.00").await;

    let err = reverse_xfer(&db, t.debit_movement_id, "sent in error", today())
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("recoverable"),
        "FR-509 speaks in availability: {err}"
    );
    // Nothing moved.
    assert_eq!(booked(&db, a).await, d("900.00"));
    assert_eq!(booked(&db, b).await, d("100.00"));
}
