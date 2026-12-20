//! Acceptance tests for US-602 — Dispute a transaction with tracked clocks.
//!
//! Story criteria (user-stories.md):
//!  * Dispute handling links claim, movement, investigation, outcome and
//!    any provisional credit (FR-905).
//!  * A single dispute can carry multiple concurrent deadlines, each
//!    tracked separately (FR-911).
//!
//! Definition of done: operational reconciliation against schemes,
//! correspondents and the ledger surfaces breaks with context (FR-906) —
//! support can always see where money and records disagree.
//!
//! **Negotiable:** the dispute clocks themselves (60-day / 13-month /
//! 5-day reimbursement) are Q-30, which depends on the unresolved Q-36 —
//! so the clocks are configuration (`dispute_clock_settings`), never
//! hard-coded. Deadlines are materialised at raise time from the
//! configured clocks; an open deadline past its due date is surfaced as
//! breached at read time (no sweeper in the skeleton); resolving a
//! dispute settles its open deadlines — a late one records its breach on
//! the way out (FR-911 / WS 2.4), never rewritten into on-time.
//!
//! Documented boundaries:
//!  * A provisional credit is a real cleared credit movement, linked to
//!    the dispute, capped at the disputed amount cumulatively.
//!  * Reconciliation compares the payment records (scheme side) against
//!    the ledger: completed-but-uncaptured reservations, failed-but-held
//!    reservations, and pending payments past their expected-by.

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::disputes::{
    self, InvestigationNoteRequest, Outcome, ProvisionalCreditRequest, RaiseDisputeRequest,
    ResolveDisputeRequest,
};
use corebank_backend::service::payments::{
    self, AddBeneficiaryRequest, RecordSchemeStatusRequest, SubmitPaymentRequest,
};
use corebank_backend::service::reconciliation::{self, DisputeBreak};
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

async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    amount: &str,
    on: &str,
) -> transfers::TransferResult {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), Currency::Gbp).unwrap(),
            reference: None,
            idempotency_key: format!("xfer-{from}-{to}-{amount}-{on}"),
            value_date: date(on),
            actor: "alice".into(),
        },
    )
    .await
    .unwrap()
}

async fn booked(db: &TestDb, account: Uuid) -> Decimal {
    sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn seed_clocks(db: &TestDb, clocks: &[(&str, i32)]) {
    for (clock, days) in clocks {
        disputes::set_dispute_clock(&db.pool, clock, *days, "risk-team")
            .await
            .unwrap();
    }
}

async fn raise(db: &TestDb, account: Uuid, movement: Uuid, on: &str) -> Uuid {
    disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: account,
            movement_id: movement,
            raised_by: "customer".into(),
            reason: "goods not received".into(),
            on_date: date(on),
        },
    )
    .await
    .unwrap()
}

async fn note(db: &TestDb, dispute: Uuid, actor: &str, text: &str) {
    disputes::add_investigation_note(
        &db.pool,
        InvestigationNoteRequest {
            dispute_id: dispute,
            actor: actor.into(),
            note: text.into(),
        },
    )
    .await
    .unwrap();
}

async fn resolve(db: &TestDb, dispute: Uuid, outcome: Outcome, actor: &str, reason: &str) {
    disputes::resolve_dispute(
        &db.pool,
        ResolveDisputeRequest {
            dispute_id: dispute,
            outcome,
            actor: actor.into(),
            reason: reason.into(),
        },
    )
    .await
    .unwrap();
}

async fn seed_payment_config(db: &TestDb) {
    sqlx::query(
        "INSERT INTO payment_configs (currency, vendor_cut_off, scheme_cut_off, \
         funding_cut_off, instant_available, value_date_lag_days, \
         fee_vendor, fee_correspondent, fee_scheme) \
         VALUES ('GBP', '10:00', '16:00', '12:00', false, 1, 0.00, 0.00, 0.00)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn add_benef(db: &TestDb, account: Uuid) -> Uuid {
    payments::add_beneficiary(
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
    .id
}

async fn submit(db: &TestDb, account: Uuid, benef: Uuid, amount: &str) -> Uuid {
    payments::submit_payment(
        &db.pool,
        SubmitPaymentRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            beneficiary_id: benef,
            currency: "GBP".into(),
            amount: d(amount),
            reference: None,
            instant_requested: false,
            accept_post_funding: false,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap()
    .payment_id
}

async fn seed_scheme_mappings(db: &TestDb) {
    for (code, state) in [
        ("ACSP", "pending"),
        ("ACSC", "completed"),
        ("RJCT", "failed"),
    ] {
        sqlx::query(
            "INSERT INTO scheme_status_mappings (scheme, scheme_code, customer_state) \
             VALUES ('fps', $1, $2)",
        )
        .bind(code)
        .bind(state)
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

async fn scheme_event(db: &TestDb, payment: Uuid, code: &str) -> String {
    payments::record_scheme_status(
        &db.pool,
        RecordSchemeStatusRequest {
            payment_id: payment,
            scheme: "fps".into(),
            scheme_code: code.into(),
            occurred_at: Utc::now(),
            reason: None,
        },
    )
    .await
    .unwrap()
    .state
}

// ---------------------------------------------------------------------------
// FR-905: the dispute links claim, movement, investigation and outcome —
// and only movements on the account itself can be disputed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dispute_links_claim_movement_investigation_and_outcome() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_clocks(
        &db,
        &[("investigation_days", 5), ("reimbursement_days", 10)],
    )
    .await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let t = xfer(&db, a, b, "200.00", "2026-01-10").await;

    // The claim is linked to the movement it disputes.
    let dispute_id = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: t.debit_movement_id,
            raised_by: "customer".into(),
            reason: "goods not received".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await
    .unwrap();
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-12"))
        .await
        .unwrap();
    assert_eq!(view.movement_id, t.debit_movement_id);
    assert_eq!(view.amount, d("200.00"));
    assert_eq!(view.currency, "GBP");
    assert_eq!(view.status, "open");
    assert_eq!(view.raised_by, "customer");
    assert_eq!(view.reason, "goods not received");

    // A movement on another account cannot be disputed.
    let err: Error = disputes::raise_dispute(
        &db.pool,
        RaiseDisputeRequest {
            account_id: a,
            movement_id: t.credit_movement_id,
            raised_by: "customer".into(),
            reason: "not mine".into(),
            on_date: date("2026-01-12"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("account"),
        "the refusal explains the link: {err}"
    );

    // The investigation is recorded and linked.
    note(
        &db,
        dispute_id,
        "investigator",
        "asked the merchant for proof",
    )
    .await;
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-13"))
        .await
        .unwrap();
    assert_eq!(view.status, "investigating");
    assert!(
        view.events
            .iter()
            .any(|e| e.kind == "investigation_note" && e.actor == "investigator")
    );

    // The outcome resolves the dispute and is linked.
    resolve(
        &db,
        dispute_id,
        Outcome::Upheld,
        "ops",
        "merchant could not confirm delivery",
    )
    .await;
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-20"))
        .await
        .unwrap();
    assert_eq!(view.status, "resolved_upheld");
    assert!(view.resolved_at.is_some());
    assert!(view.events.iter().any(|e| e.kind == "outcome"));

    // Resolving twice is refused — the outcome stands.
    assert!(
        disputes::resolve_dispute(
            &db.pool,
            ResolveDisputeRequest {
                dispute_id,
                outcome: Outcome::Rejected,
                actor: "ops".into(),
                reason: "changed mind".into(),
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-911: one dispute, multiple concurrent deadlines — each tracked
// separately, each surfaced by its own state.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn multiple_deadlines_are_tracked_separately() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_clocks(
        &db,
        &[("investigation_days", 5), ("reimbursement_days", 10)],
    )
    .await;
    let a = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    let b = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let t1 = xfer(&db, a, b, "100.00", "2026-01-09").await;
    let dispute_id = raise(&db, a, t1.debit_movement_id, "2026-01-10").await;

    // Two concurrent deadlines, from the configured clocks: due +5 and +10.
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-12"))
        .await
        .unwrap();
    assert_eq!(view.deadlines.len(), 2);
    let inv = view
        .deadlines
        .iter()
        .find(|x| x.kind == "investigation_days")
        .unwrap();
    let reb = view
        .deadlines
        .iter()
        .find(|x| x.kind == "reimbursement_days")
        .unwrap();
    assert_eq!(inv.due_on, date("2026-01-15"));
    assert_eq!(reb.due_on, date("2026-01-20"));
    assert_eq!(inv.status, "open");
    assert_eq!(reb.status, "open");

    // Mid-window: both still open.
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-14"))
        .await
        .unwrap();
    assert!(view.deadlines.iter().all(|x| x.status == "open"));

    // After the investigation deadline but before the reimbursement one:
    // the first is breached, the second is still open — separately.
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-17"))
        .await
        .unwrap();
    let inv = view
        .deadlines
        .iter()
        .find(|x| x.kind == "investigation_days")
        .unwrap();
    let reb = view
        .deadlines
        .iter()
        .find(|x| x.kind == "reimbursement_days")
        .unwrap();
    assert_eq!(inv.status, "breached");
    assert_eq!(reb.status, "open");

    // Past both: both breached.
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-25"))
        .await
        .unwrap();
    assert!(view.deadlines.iter().all(|x| x.status == "breached"));

    // Resolving settles the open deadlines — and tells the truth: both
    // due dates (2026-01-15/20) lie before any real resolution date, so
    // both record their breach (FR-911 / WS 2.4).
    resolve(&db, dispute_id, Outcome::Upheld, "ops", "refund agreed").await;
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-26"))
        .await
        .unwrap();
    assert!(view.deadlines.iter().all(|x| x.status == "breached"));
    assert!(view.deadlines.iter().all(|x| x.settled_at.is_some()));
}

// ---------------------------------------------------------------------------
// FR-905: a provisional credit is real money — a cleared credit movement
// linked to the dispute — capped cumulatively at the disputed amount.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn provisional_credit_moves_money_and_links() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_clocks(&db, &[("investigation_days", 5)]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();
    let a = open_acct(&db, "SAVINGS", x).await;
    let b = open_acct(&db, "SAVINGS", y).await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let t = xfer(&db, a, b, "200.00", "2026-01-10").await;
    assert_eq!(booked(&db, a).await, d("800.00"));
    let dispute_id = raise(&db, a, t.debit_movement_id, "2026-01-12").await;

    // The credit: real money, linked, and its initiator identified (FR-801).
    let movement_id = disputes::issue_provisional_credit(
        &db.pool,
        ProvisionalCreditRequest {
            dispute_id,
            amount: d("200.00"),
            actor: "ops".into(),
            on_date: date("2026-01-15"),
        },
    )
    .await
    .unwrap();
    assert_eq!(booked(&db, a).await, d("1000.00"));
    let view = disputes::dispute_view(&db.pool, dispute_id, date("2026-01-15"))
        .await
        .unwrap();
    let credit_event = view
        .events
        .iter()
        .find(|e| e.kind == "provisional_credit")
        .expect("the credit is linked to the dispute");
    assert_eq!(credit_event.movement_id, Some(movement_id));
    let row = sqlx::query(
        "SELECT channel, direction, status, initiated_by, currency, amount \
         FROM movements WHERE id = $1",
    )
    .bind(movement_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        row.try_get::<String, _>("channel").unwrap(),
        "dispute-provisional-credit"
    );
    assert_eq!(row.try_get::<String, _>("direction").unwrap(), "credit");
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "cleared");
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("ops")
    );

    // Cumulative cap: 200 already credited against a 200 dispute — refused,
    // and no money moves.
    let err = disputes::issue_provisional_credit(
        &db.pool,
        ProvisionalCreditRequest {
            dispute_id,
            amount: d("100.00"),
            actor: "ops".into(),
            on_date: date("2026-01-16"),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("exceed"),
        "the cap is explained: {err}"
    );
    assert_eq!(booked(&db, a).await, d("1000.00"));

    // A resolved dispute takes no more provisional credit.
    resolve(&db, dispute_id, Outcome::Upheld, "ops", "done").await;
    assert!(
        disputes::issue_provisional_credit(
            &db.pool,
            ProvisionalCreditRequest {
                dispute_id,
                amount: d("50.00"),
                actor: "ops".into(),
                on_date: date("2026-01-17"),
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Q-30 (negotiable, depends on unresolved Q-36): the clocks themselves
// are configuration — never hard-coded. Changing a clock affects new
// disputes; materialised deadlines never move.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dispute_clocks_are_configurable() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let a = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    let b = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, a, Currency::Gbp, "2000.00").await;
    let m1 = xfer(&db, a, b, "100.00", "2026-01-09")
        .await
        .debit_movement_id;
    let m2 = xfer(&db, a, b, "200.00", "2026-01-10")
        .await
        .debit_movement_id;

    disputes::set_dispute_clock(&db.pool, "investigation_days", 3, "risk-team")
        .await
        .unwrap();
    let d1 = raise(&db, a, m1, "2026-01-10").await;
    let view = disputes::dispute_view(&db.pool, d1, date("2026-01-10"))
        .await
        .unwrap();
    assert_eq!(view.deadlines.len(), 1);
    assert_eq!(view.deadlines[0].due_on, date("2026-01-13"));

    // A new clock value affects NEW disputes only.
    disputes::set_dispute_clock(&db.pool, "investigation_days", 30, "risk-team")
        .await
        .unwrap();
    let d2 = raise(&db, a, m2, "2026-01-11").await;
    let v1 = disputes::dispute_view(&db.pool, d1, date("2026-01-11"))
        .await
        .unwrap();
    assert_eq!(v1.deadlines[0].due_on, date("2026-01-13"));
    let v2 = disputes::dispute_view(&db.pool, d2, date("2026-01-11"))
        .await
        .unwrap();
    assert_eq!(v2.deadlines[0].due_on, date("2026-02-10"));

    // Every change is audited; nonsense durations are refused.
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'dispute_clock_set'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(audited >= 2);
    assert!(
        disputes::set_dispute_clock(&db.pool, "investigation_days", 0, "risk-team")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-906 (definition of done): operational reconciliation surfaces
// breaks with context — support can always see where money and records
// disagree.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reconciliation_surfaces_breaks_with_context() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    seed_payment_config(&db).await;
    seed_scheme_mappings(&db).await;
    let a = open_acct(&db, "SAVINGS", Uuid::now_v7()).await;
    fund(&db, a, Currency::Gbp, "10000.00").await;
    let benef = add_benef(&db, a).await;

    // A clean payment: submitted, completed by the scheme, reservation captured.
    let p1 = submit(&db, a, benef, "100.00").await;
    assert_eq!(scheme_event(&db, p1, "ACSC").await, "completed");

    // Break 1: the scheme says completed, the ledger never captured.
    let p2 = submit(&db, a, benef, "50.00").await;
    sqlx::query("UPDATE payments SET status = 'completed', completed_at = now() WHERE id = $1")
        .bind(p2)
        .execute(&db.pool)
        .await
        .unwrap();

    // Break 2: failed, but the reservation is still held.
    let p3 = submit(&db, a, benef, "25.00").await;
    sqlx::query(
        "UPDATE payments SET status = 'failed', failed_at = now(), failure_reason = 'x' WHERE id = $1",
    )
    .bind(p3)
    .execute(&db.pool)
    .await
    .unwrap();

    // Break 3: pending past its expected-by.
    let p4 = submit(&db, a, benef, "10.00").await;

    let as_of: DateTime<Utc> = Utc::now() + chrono::Duration::days(2);
    let breaks: Vec<DisputeBreak> = reconciliation::reconcile(&db.pool, as_of).await.unwrap();

    let kinds: Vec<(Uuid, &str)> = breaks
        .iter()
        .map(|b| (b.payment_id, b.kind.as_str()))
        .collect();
    assert!(
        kinds.contains(&(p2, "reservation_not_captured")),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(p3, "reservation_not_released")),
        "{kinds:?}"
    );
    assert!(kinds.contains(&(p4, "overdue_pending")), "{kinds:?}");
    assert!(
        !kinds.iter().any(|(id, _)| *id == p1),
        "the clean payment surfaces no break"
    );

    // Every break carries the context support needs.
    let b2 = breaks.iter().find(|b| b.payment_id == p2).unwrap();
    assert_eq!(b2.currency, "GBP");
    assert!(
        b2.context.contains("50"),
        "the amount is in the context: {}",
        b2.context
    );
}
