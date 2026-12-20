//! Acceptance tests for US-301 — Transfer to someone else's account at
//! our bank.
//!
//! Story criteria (user-stories.md):
//!  * Transfers work between any two accounts held, same or different
//!    beneficial owner (FR-501).
//!  * Ownership relationship (same-owner / related-party / third-party)
//!    derived from the KYC ownership graph corroborated by registry
//!    verification, timestamped and versioned; fail closed to
//!    third-party where not evidenced (FR-502, DR-02).
//!  * Third-party internal transfers carry the same fraud, limit and
//!    verification expectations as external payments, adjusted for
//!    reduced settlement risk (FR-506).
//!  * A refusal is explained without disclosing another person's data
//!    (FR-513 — contestability lands with the Epic 6 dispute stories;
//!    the non-disclosure half is tested here).
//!  * DoD: the ownership graph refreshes on a defined cadence; a stale
//!    graph degrades to third-party rather than persisting a stale
//!    exemption (FR-514).

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'CURRENT', 'Current', false, ARRAY['GBP'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn open_owned(db: &TestDb, owner: Uuid) -> Uuid {
    let opened = accounts::open_account(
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
    .unwrap();
    opened.account.id
}

async fn fund(db: &TestDb, account: Uuid, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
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
}

fn transfer_req(from: Uuid, to: Uuid, amount: &str, key: &str) -> TransferRequest {
    TransferRequest {
        from_account: from,
        to_account: to,
        money: Money::new(d(amount), Currency::Gbp).unwrap(),
        reference: Some("XFER".into()),
        idempotency_key: key.into(),
        value_date: date("2026-02-01"),
        actor: "customer-app".into(),
    }
}

async fn classes(db: &TestDb, result: &transfers::TransferResult) -> Vec<String> {
    sqlx::query_scalar("SELECT ownership_class FROM movements WHERE id = ANY($1)")
        .bind([result.debit_movement_id, result.credit_movement_id])
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

async fn booked(db: &TestDb, account: Uuid) -> Decimal {
    deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap()
        .booked
}

/// Seed registry-corroborated ownership evidence between two accounts.
async fn seed_relationship(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    valid_until: Option<DateTime<Utc>>,
    version: i32,
) {
    sqlx::query(
        "INSERT INTO ownership_relationships (id, from_account, to_account, relationship, \
         evidence_source, verified_at, valid_until, version) \
         VALUES ($1, $2, $3, 'related_party', 'registry-verification', $4, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(from)
    .bind(to)
    .bind(Utc::now())
    .bind(valid_until)
    .bind(version)
    .execute(&db.pool)
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------
// FR-501 / FR-502 / DR-02: unrelated accounts — no evidence — proceed as
// third-party treatment (fail closed), classification recorded.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_between_unrelated_accounts_proceeds_as_third_party() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let alice = open_owned(&db, Uuid::now_v7()).await;
    let bob = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "u301-1"))
        .await
        .unwrap();

    assert_eq!(classes(&db, &result).await, vec!["third_party"; 2]);
    assert_eq!(booked(&db, alice).await, d("90.00"));
    assert_eq!(booked(&db, bob).await, d("10.00"));
}

// ---------------------------------------------------------------------------
// FR-502: registry-corroborated, timestamped, current evidence classifies
// the transfer as related-party.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn corroborated_current_evidence_classifies_related_party() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let alice = open_owned(&db, Uuid::now_v7()).await;
    let bob = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    seed_relationship(
        &db,
        alice,
        bob,
        Some(Utc::now() + chrono::Duration::days(30)),
        1,
    )
    .await;

    let result = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "u301-2"))
        .await
        .unwrap();
    assert_eq!(classes(&db, &result).await, vec!["related_party"; 2]);
}

// ---------------------------------------------------------------------------
// FR-514 DoD: stale evidence degrades to third-party — the graph does not
// persist a stale exemption.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn stale_evidence_degrades_to_third_party() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let alice = open_owned(&db, Uuid::now_v7()).await;
    let bob = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    // Expired a day ago.
    seed_relationship(
        &db,
        alice,
        bob,
        Some(Utc::now() - chrono::Duration::days(1)),
        1,
    )
    .await;

    let result = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "u301-3"))
        .await
        .unwrap();
    assert_eq!(
        classes(&db, &result).await,
        vec!["third_party"; 2],
        "expired evidence must not exempt the transfer"
    );
}

// ---------------------------------------------------------------------------
// FR-502 versioning + FR-514: the *latest* evidence version decides —
// a superseded-but-valid older version cannot rescue expired newer
// evidence, and a current newer version overrides expired older ones.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_latest_evidence_version_decides_freshness() {
    let db = TestDb::new().await;
    seed_product(&db).await;

    // Pair 1: v1 valid, v2 expired → the graph is stale → third-party.
    let a1 = open_owned(&db, Uuid::now_v7()).await;
    let b1 = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, a1, "100.00").await;
    seed_relationship(
        &db,
        a1,
        b1,
        Some(Utc::now() + chrono::Duration::days(30)),
        1,
    )
    .await;
    seed_relationship(&db, a1, b1, Some(Utc::now() - chrono::Duration::days(1)), 2).await;

    let r1 = transfers::transfer(&db.pool, transfer_req(a1, b1, "10.00", "u301-4a"))
        .await
        .unwrap();
    assert_eq!(
        classes(&db, &r1).await,
        vec!["third_party"; 2],
        "the latest version is expired; the stale exemption must not persist"
    );

    // Pair 2: v1 expired, v2 current → related-party.
    let a2 = open_owned(&db, Uuid::now_v7()).await;
    let b2 = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, a2, "100.00").await;
    seed_relationship(&db, a2, b2, Some(Utc::now() - chrono::Duration::days(1)), 1).await;
    seed_relationship(
        &db,
        a2,
        b2,
        Some(Utc::now() + chrono::Duration::days(30)),
        2,
    )
    .await;

    let r2 = transfers::transfer(&db.pool, transfer_req(a2, b2, "10.00", "u301-4b"))
        .await
        .unwrap();
    assert_eq!(classes(&db, &r2).await, vec!["related_party"; 2]);
}

// ---------------------------------------------------------------------------
// FR-506: third-party internal transfers carry the fraud expectations of
// external payments — an account-scoped screening block on the
// destination refuses the transfer, attributably, and moves nothing.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn third_party_transfer_is_screened_like_an_external_payment() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let alice = open_owned(&db, Uuid::now_v7()).await;
    let bob = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    // Account-scoped block on the destination (no beneficiary involved —
    // this is an internal transfer).
    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, NULL, 'block', 'OUR-FRAUD', 'unusual activity on the account')",
    )
    .bind(Uuid::now_v7())
    .bind(bob)
    .execute(&db.pool)
    .await
    .unwrap();

    let err = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "u301-5"))
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("fraud") || msg.contains("screening") || msg.contains("blocked"),
        "the refusal must be attributable: {msg}"
    );

    // Nothing moved.
    assert_eq!(booked(&db, alice).await, d("100.00"));
    assert_eq!(booked(&db, bob).await, d("0.00"));
}

// ---------------------------------------------------------------------------
// FR-502 contrast: a shared evidenced owner classifies same-owner — and
// the third-party screening expectation does not apply to it (DR-02/T-1:
// own-account transfers are not screened as external payments; the
// customer-facing cost of that is Q-17, open).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn shared_owner_classifies_same_owner() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let me = Uuid::now_v7();
    let current = open_owned(&db, me).await;
    let savings = open_owned(&db, me).await;
    fund(&db, current, "100.00").await;

    let result = transfers::transfer(&db.pool, transfer_req(current, savings, "10.00", "u301-6"))
        .await
        .unwrap();
    assert_eq!(classes(&db, &result).await, vec!["same_owner"; 2]);
}

// ---------------------------------------------------------------------------
// FR-513: a refusal explains itself without disclosing another person's
// data — the destination account's identifier never appears in the
// refusal the customer sees.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn third_party_refusal_does_not_disclose_counterparty_data() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let alice = open_owned(&db, Uuid::now_v7()).await;
    let bob = open_owned(&db, Uuid::now_v7()).await;
    fund(&db, alice, "100.00").await;

    let bob_identifier: String =
        sqlx::query_scalar("SELECT identifier FROM accounts WHERE id = $1")
            .bind(bob)
            .fetch_one(&db.pool)
            .await
            .unwrap();

    sqlx::query(
        "INSERT INTO screening_decisions (id, origin, account_id, beneficiary_id, \
         decision, reason_code, reason) \
         VALUES ($1, 'ours', $2, NULL, 'block', 'OUR-SANCTIONS', 'name matches a list')",
    )
    .bind(Uuid::now_v7())
    .bind(bob)
    .execute(&db.pool)
    .await
    .unwrap();

    let err = transfers::transfer(&db.pool, transfer_req(alice, bob, "10.00", "u301-7"))
        .await
        .unwrap_err();
    let msg = format!("{err}");
    assert!(
        !msg.contains(&bob_identifier),
        "the refusal must not disclose the counterparty's identifier: {msg}"
    );
    // …but it does explain itself.
    assert!(msg.to_lowercase().contains("sanctions") || msg.to_lowercase().contains("blocked"));
}
