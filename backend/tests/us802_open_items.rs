//! Acceptance tests for US-802 — Open items continue across the seam.
//!
//! Story criteria (user-stories.md):
//!  * Migration carries open items: holds, in-flight payments,
//!    scheduled/recurring instructions, beneficiaries (FR-1103).
//!  * Items in flight at a scheme or correspondent are shadowed until
//!    settled, then reconciled (FR-1106, DR-17).
//!  * Any imported date is reconstructible exactly as shown (FR-1105).
//!
//! Definition of done: top risk R-21 (in-flight at cut-over) is the
//! acceptance test — the most likely visible incident in a migration has
//! a defined, exercised path. That path, here: the in-flight item is
//! imported as a shadow (never re-sent — the system knows it is in
//! flight), the scheme's outcome settles the shadow, and the settlement
//! is reconciled in the audit trail.
//!
//! Defined mechanics (documented):
//!  * Every open item is staged against a source account the book
//!    carries — an item naming an unknown account fails at staging
//!    (FR-1112's rule). Malformed payloads fail too: no implicit
//!    defaults.
//!  * Beneficiaries are staged before the instructions that reference
//!    them; a transfer schedule's destination must be an account the
//!    book carries.
//!  * A carried hold attaches to the opening movement of its currency
//!    (booked unchanged, availability reduced — the ledger's own hold
//!    semantics), one hold per source account and currency, expiry =
//!    cutover + expiry_days.
//!  * A shadow settlement records the outcome and reconciles in the
//!    audit; balance effects against the source's control totals are
//!    US-804's reconciliation job — the shadow never invents money.

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::Currency;
use corebank_backend::service::deposits;
use corebank_backend::service::migration::{
    self, OpenItemKind, ReceiveBookRequest, StageOpenItemRequest, StageOpeningRequest,
};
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

async fn book(db: &TestDb, tenant: &str) -> Uuid {
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: tenant.into(),
            source_name: "legacy-bank".into(),
            cutover_date: date("2026-03-01"),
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

async fn opening(db: &TestDb, batch: Uuid, source: &str, owner: Uuid, ccy: &str, balance: &str) {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source.into(),
            product_code: "SAVINGS".into(),
            legal_owner: owner,
            currency: ccy.into(),
            opening_balance: d(balance),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
}

async fn item(
    db: &TestDb,
    batch: Uuid,
    kind: OpenItemKind,
    source: &str,
    payload: serde_json::Value,
) -> Result<(), Error> {
    migration::stage_open_item(
        &db.pool,
        StageOpenItemRequest {
            batch_id: batch,
            kind,
            source_account_id: source.into(),
            payload,
        },
    )
    .await
}

async fn account_of(db: &TestDb, batch: Uuid, source: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT account_id FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND account_id IS NOT NULL LIMIT 1",
    )
    .bind(batch)
    .bind(source)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-1103: holds, in-flight payments, schedules and beneficiaries all
// continue across the seam — and nothing in flight is ever re-sent.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn open_items_continue_across_the_seam() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let batch = book(&db, "platform").await;
    opening(&db, batch, "SRC-1", x, "GBP", "1000.00").await;

    item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "SRC-1",
        serde_json::json!({
            "source_beneficiary_id": "SB-1",
            "name": "Acme Supplies Ltd",
            "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "12345678"},
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "SRC-1",
        serde_json::json!({
            "schedule_kind": "payment",
            "currency": "GBP",
            "amount": "50.00",
            "frequency": "monthly",
            "next_run_date": "2026-03-15",
            "beneficiary_ref": "SB-1",
            "reference": "Monthly standing order",
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Hold,
        "SRC-1",
        serde_json::json!({
            "currency": "GBP",
            "amount": "200.00",
            "reason": "source investigation",
            "expiry_days": 5,
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::InflightPayment,
        "SRC-1",
        serde_json::json!({
            "source_payment_ref": "SRC-PAY-9",
            "currency": "GBP",
            "amount": "300.00",
            "in_flight_at": "scheme",
        }),
    )
    .await
    .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.accounts_created, 1);
    let account = account_of(&db, batch, "SRC-1").await;

    // The beneficiary continues.
    let benef_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM beneficiaries WHERE account_id = $1 AND name = 'Acme Supplies Ltd'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(benef_count, 1);

    // The schedule continues — active, exact.
    let sched: (String, Decimal, NaiveDate, Option<Uuid>, String) = sqlx::query_as(
        "SELECT status, amount, next_run_date, beneficiary_id, created_by \
         FROM payment_schedules WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(sched.0, "active");
    assert_eq!(sched.1, d("50.00"));
    assert_eq!(sched.2, date("2026-03-15"));
    assert!(
        sched.3.is_some(),
        "the payment schedule is linked to the carried beneficiary"
    );
    assert_eq!(sched.4, "migration-lead");

    // The hold continues — the ledger's own hold semantics: booked
    // unchanged, availability reduced.
    let view = deposits::balance_view(&db.pool, account, Currency::Gbp)
        .await
        .unwrap();
    assert_eq!(view.booked, d("1000.00"));
    assert_eq!(view.available, d("800.00"));
    let hold: (String, Decimal, String) = sqlx::query_as(
        "SELECT kind, amount, reason FROM hold_details WHERE account_id = $1 AND status = 'active'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(hold.0, "migration_hold");
    assert_eq!(hold.1, d("200.00"));
    assert!(hold.2.contains("source investigation"));

    // The in-flight payment is shadowed — never re-sent.
    let shadow_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM payments WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        shadow_count, 0,
        "an in-flight source payment is never re-sent"
    );
    let shadow: (String, Decimal, String, String) = sqlx::query_as(
        "SELECT state, amount, source_payment_ref, in_flight_at FROM migration_shadows \
         WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(shadow.0, "shadowed");
    assert_eq!(shadow.1, d("300.00"));
    assert_eq!(shadow.2, "SRC-PAY-9");
    assert_eq!(shadow.3, "scheme");
}

// ---------------------------------------------------------------------------
// FR-1106 / DR-17 + R-21 (the acceptance test): the in-flight item at
// cut-over has a defined, exercised path — shadowed, settled, reconciled.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn inflight_shadow_settles_then_reconciles() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let batch = book(&db, "platform").await;
    opening(&db, batch, "SRC-1", x, "GBP", "1000.00").await;
    item(
        &db,
        batch,
        OpenItemKind::InflightPayment,
        "SRC-1",
        serde_json::json!({
            "source_payment_ref": "SRC-PAY-9",
            "currency": "GBP",
            "amount": "300.00",
            "in_flight_at": "scheme",
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::InflightPayment,
        "SRC-1",
        serde_json::json!({
            "source_payment_ref": "SRC-PAY-10",
            "currency": "GBP",
            "amount": "120.00",
            "in_flight_at": "correspondent",
        }),
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let shadows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM migration_shadows WHERE batch_id = $1 ORDER BY source_payment_ref",
    )
    .bind(batch)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(shadows.len(), 2);

    // The scheme's outcome settles the first shadow...
    migration::record_shadow_settlement(
        &db.pool,
        shadows[0],
        "completed",
        Some("ACSC received from fps"),
        "scheme-interface",
    )
    .await
    .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM migration_shadows WHERE id = $1")
        .bind(shadows[0])
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(state, "settled_completed");

    // ...reconciliation happens once, and is audited.
    let err = migration::record_shadow_settlement(
        &db.pool,
        shadows[0],
        "failed",
        None,
        "scheme-interface",
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("settled"),
        "the rail is explained: {err}"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'migration_shadow_settled'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(audited >= 1);

    // The correspondent's item settles as failed.
    migration::record_shadow_settlement(
        &db.pool,
        shadows[1],
        "failed",
        Some("RJCT from correspondent"),
        "scheme-interface",
    )
    .await
    .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM migration_shadows WHERE id = $1")
        .bind(shadows[1])
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(state, "settled_failed");

    // An unknown shadow is not found.
    assert!(
        migration::record_shadow_settlement(&db.pool, Uuid::now_v7(), "completed", None, "ops",)
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1105: every imported date is reconstructible exactly as shown — the
// schedule's run date, the hold's expiry, the opening date.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn imported_dates_reconstructible() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let batch = book(&db, "platform").await;
    opening(&db, batch, "SRC-1", x, "GBP", "1000.00").await;
    item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "SRC-1",
        serde_json::json!({
            "source_beneficiary_id": "SB-1",
            "name": "Acme Supplies Ltd",
            "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "12345678"},
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "SRC-1",
        serde_json::json!({
            "schedule_kind": "payment",
            "currency": "GBP",
            "amount": "50.00",
            "frequency": "monthly",
            "next_run_date": "2026-04-01",
            "beneficiary_ref": "SB-1",
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Hold,
        "SRC-1",
        serde_json::json!({
            "currency": "GBP",
            "amount": "100.00",
            "reason": "carried investigation",
            "expiry_days": 5,
        }),
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    let account = account_of(&db, batch, "SRC-1").await;

    // The schedule's next run date, exactly as the source showed it.
    let next_run: NaiveDate =
        sqlx::query_scalar("SELECT next_run_date FROM payment_schedules WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(next_run, date("2026-04-01"));

    // The hold's expiry: cutover + expiry_days, exactly.
    let expires: DateTime<Utc> =
        sqlx::query_scalar("SELECT expires_at FROM hold_details WHERE account_id = $1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(expires.date_naive(), date("2026-03-06"));

    // The opening movement sits on the exact cutover date.
    let opening_date: NaiveDate = sqlx::query_scalar(
        "SELECT value_date FROM movements \
         WHERE account_id = $1 AND channel = 'migration-opening'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(opening_date, date("2026-03-01"));
}

// ---------------------------------------------------------------------------
// FR-1112/FR-1103: an unmapped or malformed open item FAILS — no default,
// no implicit zero, no item for an account the book does not carry.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unmapped_open_items_fail() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let batch = book(&db, "platform").await;
    opening(&db, batch, "SRC-1", x, "GBP", "1000.00").await;

    // An item for an account the book does not carry fails.
    let err = item(
        &db,
        batch,
        OpenItemKind::Hold,
        "SRC-9",
        serde_json::json!({"currency": "GBP", "amount": "10.00", "reason": "r", "expiry_days": 1}),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("carry"),
        "names the problem: {err}"
    );

    // A hold on a currency the book does not carry fails.
    assert!(item(
        &db, batch, OpenItemKind::Hold, "SRC-1",
        serde_json::json!({"currency": "EUR", "amount": "10.00", "reason": "r", "expiry_days": 1}),
    )
    .await
    .is_err());

    // A hold exceeding the carried balance fails.
    assert!(item(
        &db, batch, OpenItemKind::Hold, "SRC-1",
        serde_json::json!({"currency": "GBP", "amount": "2000.00", "reason": "r", "expiry_days": 1}),
    )
    .await
    .is_err());

    // One hold per source account and currency.
    item(
        &db,
        batch,
        OpenItemKind::Hold,
        "SRC-1",
        serde_json::json!({"currency": "GBP", "amount": "100.00", "reason": "r", "expiry_days": 1}),
    )
    .await
    .unwrap();
    assert!(item(
        &db, batch, OpenItemKind::Hold, "SRC-1",
        serde_json::json!({"currency": "GBP", "amount": "50.00", "reason": "r2", "expiry_days": 1}),
    )
    .await
    .is_err());

    // A transfer destination the book does not carry fails.
    assert!(
        item(
            &db,
            batch,
            OpenItemKind::Schedule,
            "SRC-1",
            serde_json::json!({
                "schedule_kind": "transfer", "currency": "GBP", "amount": "10.00",
                "frequency": "weekly", "next_run_date": "2026-03-08", "to_account_ref": "SRC-9",
            }),
        )
        .await
        .is_err()
    );

    // A schedule referencing a beneficiary the book does not carry fails —
    // beneficiaries are staged before the instructions that use them.
    assert!(
        item(
            &db,
            batch,
            OpenItemKind::Schedule,
            "SRC-1",
            serde_json::json!({
                "schedule_kind": "payment", "currency": "GBP", "amount": "10.00",
                "frequency": "weekly", "next_run_date": "2026-03-08", "beneficiary_ref": "SB-9",
            }),
        )
        .await
        .is_err()
    );

    // Malformed payloads fail: no implicit defaults.
    assert!(
        item(
            &db,
            batch,
            OpenItemKind::Schedule,
            "SRC-1",
            serde_json::json!({
                "schedule_kind": "payment", "currency": "GBP", "amount": "10.00",
                "frequency": "weekly", "beneficiary_ref": "SB-1",
            }),
        )
        .await
        .is_err(),
        "a schedule without a run date fails (FR-1105)"
    );
    assert!(item(
        &db, batch, OpenItemKind::Hold, "SRC-1",
        serde_json::json!({"currency": "GBP", "amount": "0.00", "reason": "r", "expiry_days": 1}),
    )
    .await
    .is_err());
    assert!(
        item(
            &db,
            batch,
            OpenItemKind::InflightPayment,
            "SRC-1",
            serde_json::json!({
                "source_payment_ref": "SRC-PAY-1", "currency": "GBP",
                "amount": "10.00", "in_flight_at": "bank",
            }),
        )
        .await
        .is_err()
    );
    assert!(item(
        &db, batch, OpenItemKind::Beneficiary, "SRC-1",
        serde_json::json!({"source_beneficiary_id": "SB-1", "currency": "GBP", "scheme_details": {}}),
    )
    .await
    .is_err(), "a beneficiary without a name fails");

    // The valid items still commit.
    item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "SRC-1",
        serde_json::json!({
            "source_beneficiary_id": "SB-2", "name": "Valid Trader", "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "87654321"},
        }),
    )
    .await
    .unwrap();
    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(
        result.open_items_committed, 2,
        "one hold and one beneficiary"
    );
}

// ---------------------------------------------------------------------------
// FR-1103: a transfer schedule continues too — to an account the book
// carries — and the staging order (beneficiaries first) is the rule.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn transfer_schedule_and_ordering() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let x = Uuid::now_v7();
    let batch = book(&db, "platform").await;
    opening(&db, batch, "SRC-1", x, "GBP", "1000.00").await;
    opening(&db, batch, "SRC-2", x, "GBP", "500.00").await;

    // The order rule: a schedule referencing a beneficiary that has not
    // been staged yet fails.
    assert!(
        item(
            &db,
            batch,
            OpenItemKind::Schedule,
            "SRC-1",
            serde_json::json!({
                "schedule_kind": "payment", "currency": "GBP", "amount": "25.00",
                "frequency": "weekly", "next_run_date": "2026-03-08", "beneficiary_ref": "SB-1",
            }),
        )
        .await
        .is_err()
    );

    item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "SRC-1",
        serde_json::json!({
            "source_beneficiary_id": "SB-1", "name": "Weekly Grocer", "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "11223344"},
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "SRC-1",
        serde_json::json!({
            "schedule_kind": "payment", "currency": "GBP", "amount": "25.00",
            "frequency": "weekly", "next_run_date": "2026-03-08", "beneficiary_ref": "SB-1",
        }),
    )
    .await
    .unwrap();
    item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "SRC-1",
        serde_json::json!({
            "schedule_kind": "transfer", "currency": "GBP", "amount": "75.00",
            "frequency": "weekly", "next_run_date": "2026-03-08", "to_account_ref": "SRC-2",
        }),
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let a1 = account_of(&db, batch, "SRC-1").await;
    let a2 = account_of(&db, batch, "SRC-2").await;
    let rows: Vec<(String, Option<Uuid>, Option<Uuid>, Decimal)> = sqlx::query_as(
        "SELECT kind, beneficiary_id, to_account, amount FROM payment_schedules \
         WHERE account_id = $1 ORDER BY amount",
    )
    .bind(a1)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        ("payment".to_string(), rows[0].1, None, d("25.00"))
    );
    assert!(rows[0].1.is_some(), "the payment schedule is linked");
    assert_eq!(
        rows[1],
        ("transfer".to_string(), None, Some(a2), d("75.00"))
    );
}
