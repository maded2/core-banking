//! Acceptance tests for US-005 — My money never disappears silently.
//!
//! Story criteria (user-stories.md):
//!  * Every state change affecting money or entitlement is permanently
//!    recorded with who/what/when/why (FR-901).
//!  * Corrections are new records; nothing is deleted or edited in place
//!    (FR-902).
//!  * Staff can explain any refusal I received with a reason they can act
//!    on (FR-806).
//!  * DoD: an auditor can take any period and reproduce the complete
//!    population of changes (S-13).

mod common;

use chrono::{NaiveDate, Utc};
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::audit::{self, TrailRequest};
use corebank_backend::service::deposits::{self, DepositRequest, ReverseRequest};
use corebank_backend::service::transfers::{self, TransferRequest};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

/// Seed a CURRENT product (GBP) and open an account owned by `owner`.
async fn open_account_owned_by(db: &TestDb, owner: Uuid) -> Uuid {
    let exists: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM products WHERE code = 'CURRENT'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    if exists == 0 {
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
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "CURRENT".into(),
            legal_owner: owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-05"),
            actor: "opener-1".into(),
        },
    )
    .await
    .unwrap();
    opened.account.id
}

// ---------------------------------------------------------------------------
// FR-901 / DoD: an auditor takes any period and reproduces the complete
// population of changes to an account — every lifecycle event, with
// who / what / when.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn trail_reproduces_the_complete_population_of_changes() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let account = open_account_owned_by(&db, me).await;
    let other = open_account_owned_by(&db, me).await;

    // A full lifecycle: deposit → clear → hold → release → transfer → reverse.
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("100.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-9".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "clearing-sys")
        .await
        .unwrap();
    deposits::hold_deposit(&db.pool, m.id, "cheque review", "risk-2")
        .await
        .unwrap();
    deposits::release_hold(&db.pool, m.id, "risk-2")
        .await
        .unwrap();

    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: account,
            to_account: other,
            money: gbp("40.00"),
            reference: Some("XFER".into()),
            idempotency_key: "u5-xfer".into(),
            value_date: date("2026-02-02"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let rev = deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m.id,
            amount: gbp("100.00"),
            reason: "sender recalled".into(),
            value_date: date("2026-02-03"),
            actor: "ops-5".into(),
        },
    )
    .await
    .unwrap();
    let _ = rev;

    let trail = audit::trail(
        &db.pool,
        TrailRequest {
            account_id: account,
            from: None,
            to: None,
        },
    )
    .await
    .unwrap();

    // The complete population: opening, deposit, clear, hold, release,
    // transfer, reversal — in recorded order.
    let actions: Vec<&str> = trail.iter().map(|e| e.action.as_str()).collect();
    for expected in [
        "account_opened",
        "deposit_recorded",
        "deposit_cleared",
        "deposit_held",
        "hold_released",
        "transfer_executed",
        "deposit_reversed",
    ] {
        assert!(
            actions.contains(&expected),
            "trail missing {expected}; got {actions:?}"
        );
    }

    // Who / what / when on every entry (FR-901).
    for entry in &trail {
        assert!(!entry.actor.is_empty(), "every entry has a who");
        assert!(!entry.action.is_empty(), "every entry has a what");
        assert!(entry.occurred_at <= Utc::now(), "every entry has a when");
    }

    // The reversal entry carries the why.
    let reversal = trail
        .iter()
        .find(|e| e.action == "deposit_reversed")
        .expect("reversal entry");
    assert_eq!(reversal.reason.as_deref(), Some("sender recalled"));
    assert_eq!(reversal.actor, "ops-5");
}

// ---------------------------------------------------------------------------
// DoD: the auditor can take *any period* — the trail filters by period and
// excludes what falls outside it.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn trail_filters_to_a_period() {
    let db = TestDb::new().await;
    let account = open_account_owned_by(&db, Uuid::now_v7()).await;

    deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("10.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-9".into(),
        },
    )
    .await
    .unwrap();

    let today = Utc::now().date_naive();

    // A period covering today includes the entries (all recorded now).
    let inside = audit::trail(
        &db.pool,
        TrailRequest {
            account_id: account,
            from: Some(today),
            to: Some(today),
        },
    )
    .await
    .unwrap();
    assert!(!inside.is_empty());

    // A period that has not happened yet excludes everything.
    let outside = audit::trail(
        &db.pool,
        TrailRequest {
            account_id: account,
            from: Some(today + chrono::Duration::days(1)),
            to: None,
        },
    )
    .await
    .unwrap();
    assert!(outside.is_empty());
}

// ---------------------------------------------------------------------------
// FR-902 / TR-13: corrections are new records — nothing is deleted or
// edited in place. The database itself refuses, not just the application.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_database_refuses_edits_and_deletions_of_money_records() {
    let db = TestDb::new().await;
    let account = open_account_owned_by(&db, Uuid::now_v7()).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("100.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-9".into(),
        },
    )
    .await
    .unwrap();

    // Editing the money on a movement: refused by the database.
    let edit = sqlx::query("UPDATE movements SET amount = amount + 1 WHERE id = $1")
        .bind(m.id)
        .execute(&db.pool)
        .await;
    assert!(edit.is_err(), "amount edit must be refused by the database");

    // Deleting a movement: refused.
    let delete = sqlx::query("DELETE FROM movements WHERE id = $1")
        .bind(m.id)
        .execute(&db.pool)
        .await;
    assert!(delete.is_err(), "movement deletion must be refused");

    // Editing the audit trail: refused.
    let audit_edit = sqlx::query("UPDATE audit_log SET actor = 'someone-else'")
        .execute(&db.pool)
        .await;
    assert!(audit_edit.is_err(), "audit edits must be refused");

    // Deleting the audit trail: refused.
    let audit_delete = sqlx::query("DELETE FROM audit_log").execute(&db.pool).await;
    assert!(audit_delete.is_err(), "audit deletion must be refused");

    // A lifecycle status change is *not* an edit — it is permitted
    // (FR-302), and the money fields are untouched.
    deposits::clear_deposit(&db.pool, m.id, "clearing-sys")
        .await
        .unwrap();
    let row = sqlx::query("SELECT amount, status FROM movements WHERE id = $1")
        .bind(m.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    use sqlx::Row;
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("100.00"));
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "cleared");
}

// ---------------------------------------------------------------------------
// FR-902: a correction is a *new record* — the reversal leaves the original
// byte-identical and adds a linked movement.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_correction_is_a_new_record_leaving_the_original_untouched() {
    let db = TestDb::new().await;
    let account = open_account_owned_by(&db, Uuid::now_v7()).await;

    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("80.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-9".into(),
        },
    )
    .await
    .unwrap();

    let before: (Decimal, String) =
        sqlx::query_as("SELECT amount, status FROM movements WHERE id = $1")
            .bind(m.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();

    deposits::reverse_deposit(
        &db.pool,
        ReverseRequest {
            movement_id: m.id,
            amount: gbp("80.00"),
            reason: "wrong amount taken".into(),
            value_date: date("2026-02-02"),
            actor: "ops-5".into(),
        },
    )
    .await
    .unwrap();

    // The original is byte-identical after the correction.
    let after: (Decimal, String) =
        sqlx::query_as("SELECT amount, status FROM movements WHERE id = $1")
            .bind(m.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(before, after);

    // The correction exists as its own movement, linked to the original.
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements \
         WHERE counterpart_movement_id = $1 AND direction = 'debit'",
    )
    .bind(m.id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 1);
}

// ---------------------------------------------------------------------------
// FR-806: every refusal carries a reason staff can act on — in plain
// language, naming the problem.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn every_refusal_carries_an_actionable_reason() {
    let db = TestDb::new().await;
    let me = Uuid::now_v7();
    let account = open_account_owned_by(&db, me).await;
    let stranger = open_account_owned_by(&db, Uuid::now_v7()).await;

    // Refusal 1: deposit into a closed account.
    sqlx::query("UPDATE accounts SET status = 'closed' WHERE id = $1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let err = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: gbp("10.00"),
            channel: "cash".into(),
            counterparty: None,
            value_date: date("2026-02-01"),
            booking_date: date("2026-02-01"),
            source_of_funds: None,
            actor: "teller-9".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.len() > 10,
        "refusal must be a real sentence, got: {msg}"
    );
    assert!(
        msg.to_lowercase().contains("closed"),
        "names the problem: {msg}"
    );

    // Refusal 2: transfer beyond the available balance — the account is
    // empty, so the refusal names the funds problem (FR-806). Note: US-301
    // superseded the old ownership-evidence refusal — missing evidence now
    // fails closed to third-party *treatment*, not to refusal.
    sqlx::query("UPDATE accounts SET status = 'open' WHERE id = $1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let err = transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: account,
            to_account: stranger,
            money: gbp("10.00"),
            reference: None,
            idempotency_key: "u5-refuse".into(),
            value_date: date("2026-02-01"),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("insufficient") || msg.contains("available") || msg.contains("balance"),
        "names the problem: {msg}"
    );
}
