#![allow(unused_imports)]
//! Acceptance tests for US-501 — Act on an account only within my
//! authority.
//!
//! Story criteria (user-stories.md):
//!  * Mandate roles (view, initiate, approve, administer) with limits
//!    (FR-104).
//!  * Authority is enforced at the moment of action; revocation semantics
//!    are keyed to the order's point of irrevocability (FR-105; Q-04 is
//!    negotiable — our binding choice: the point of irrevocability for an
//!    internal transfer is movement creation, so a revocation before that
//!    point voids a pending approval; committed movements stand).
//!  * Joint-account operating instructions are enforced on every movement
//!    (FR-106) — 'all' routes money out through the approval rail.
//!  * Every movement has an identified initiator and, where required, an
//!    approver; segregation of duties is enforceable (FR-801, FR-802).
//!
//! Definition of done: account lifecycle states each define which
//! operations are permitted (FR-107). The matrix (authority.rs):
//! open = everything; frozen = nothing; dormant = inbound only;
//! closed = nothing. Dormancy transitions themselves are US-702's.
//!
//! Documented boundaries:
//!  * Mandate control activates per account when the first mandate is
//!    granted; before that, account-opening behaviour governs (the
//!    activation grant is open and audited). Lifecycle and joint
//!    instructions are enforced unconditionally.
//!  * One role per principal keeps segregation of duties structural.
//!  * The approval rail covers internal transfers in this story; payment
//!    approval composition lands with US-503/US-202 surfaces.
//!  * Limits are per-operation and per-currency here; cross-currency and
//!    aggregated composition is US-502 (Q-27).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::authority::{self, Decision, GrantMandateRequest, MandateRole};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use common::authority_helpers::{
    approval_status, booked, d, date, decide, fund, grant, movement_actors, open_savings,
    seed_product, submit_approval, xfer,
};

#[tokio::test]
async fn joint_instructions_all_require_a_second_holder() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let j = open_savings(&db, "SAVINGS").await;
    let k = open_savings(&db, "SAVINGS").await;
    fund(&db, j, Currency::Gbp, "5000.00").await;

    // Under 'any' (the default), a single holder moves money directly.
    assert!(
        xfer(&db, j, k, Currency::Gbp, "100.00", "2026-01-10", "alice")
            .await
            .is_ok()
    );
    assert_eq!(booked(&db, j, Currency::Gbp).await, d("4900.00"));

    // The instruction changes — setup staff, audited.
    authority::set_operating_instructions(&db.pool, j, "all", "ops")
        .await
        .unwrap();

    // Direct movement is now refused, and says why.
    let err = xfer(&db, j, k, Currency::Gbp, "100.00", "2026-01-11", "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("approval"),
        "points at the workflow: {err}"
    );
    assert_eq!(booked(&db, j, Currency::Gbp).await, d("4900.00"));

    // The approval rail: submit, then a second holder approves.
    let req_id = submit_approval(&db, j, k, Currency::Gbp, "100.00", "2026-01-15", "alice").await;
    assert_eq!(approval_status(&db, req_id).await, "pending");
    assert_eq!(booked(&db, j, Currency::Gbp).await, d("4900.00"));

    let decided = decide(&db, req_id, Decision::Approved, "bob", "2026-01-16")
        .await
        .unwrap();
    assert_eq!(decided.status, "approved");
    // Money moves only on approval, and both legs carry initiator + approver.
    assert_eq!(booked(&db, j, Currency::Gbp).await, d("4800.00"));
    let (initiator, approver) = movement_actors(&db, decided.debit_movement_id.unwrap()).await;
    assert_eq!(initiator.as_deref(), Some("alice"));
    assert_eq!(approver.as_deref(), Some("bob"));
    let (initiator, approver) = movement_actors(&db, decided.credit_movement_id.unwrap()).await;
    assert_eq!(initiator.as_deref(), Some("alice"));
    assert_eq!(approver.as_deref(), Some("bob"));
    assert_eq!(approval_status(&db, req_id).await, "approved");
}

// ---------------------------------------------------------------------------
// FR-802: segregation of duties is structural — the initiator can never be
// the approver of their own request.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn self_approval_is_refused() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let j = open_savings(&db, "SAVINGS").await;
    let k = open_savings(&db, "SAVINGS").await;
    fund(&db, j, Currency::Gbp, "1000.00").await;
    authority::set_operating_instructions(&db.pool, j, "all", "ops")
        .await
        .unwrap();

    let req_id = submit_approval(&db, j, k, Currency::Gbp, "100.00", "2026-01-15", "alice").await;
    let err = decide(&db, req_id, Decision::Approved, "alice", "2026-01-16")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("initiator")
            || format!("{err}").to_lowercase().contains("own"),
        "segregation of duties, named: {err}"
    );
    // The request is untouched and still pending.
    assert_eq!(approval_status(&db, req_id).await, "pending");
    assert_eq!(booked(&db, j, Currency::Gbp).await, d("1000.00"));

    // Someone else can.
    assert!(
        decide(&db, req_id, Decision::Approved, "bob", "2026-01-16")
            .await
            .is_ok()
    );
}

// ---------------------------------------------------------------------------
// FR-104: under mandate control, approving requires the approve role —
// administering is not approving, and initiating is not approving.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn approval_requires_the_approve_role_when_mandates_exist() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let j = open_savings(&db, "SAVINGS").await;
    let k = open_savings(&db, "SAVINGS").await;
    fund(&db, j, Currency::Gbp, "1000.00").await;

    grant(
        &db,
        j,
        "carol",
        MandateRole::Administer,
        serde_json::json!({}),
        "2026-01-01",
        "ops",
    )
    .await;
    authority::set_operating_instructions(&db.pool, j, "all", "carol")
        .await
        .unwrap();
    grant(
        &db,
        j,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        j,
        "bob",
        MandateRole::Approve,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;

    let req_id = submit_approval(&db, j, k, Currency::Gbp, "100.00", "2026-01-15", "alice").await;

    // The administer role cannot approve.
    let err = decide(&db, req_id, Decision::Approved, "carol", "2026-01-16")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("approve"),
        "names the role: {err}"
    );
    assert_eq!(approval_status(&db, req_id).await, "pending");

    // The initiator cannot approve their own request.
    assert!(
        decide(&db, req_id, Decision::Approved, "alice", "2026-01-16")
            .await
            .is_err()
    );

    // The approve role can.
    assert!(
        decide(&db, req_id, Decision::Approved, "bob", "2026-01-16")
            .await
            .is_ok()
    );
    assert_eq!(approval_status(&db, req_id).await, "approved");
}

// ---------------------------------------------------------------------------
// FR-801: every movement has an identified initiator; an approver is
// recorded where one was required.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn movements_record_initiator_and_approver() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;

    // Opening funding: the opener is the identified initiator.
    let opened = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            beneficial_owners: vec![],
            initial_funding: Some(Money::new(d("250.00"), Currency::Gbp).unwrap()),
            opened_on: date("2026-01-01"),
            actor: "ops-opener".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let row = sqlx::query("SELECT initiated_by, approved_by FROM movements WHERE account_id = $1")
        .bind(opened)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("ops-opener")
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("approved_by").unwrap(),
        None
    );

    // A deposit: the depositor is identified.
    let a = open_savings(&db, "SAVINGS").await;
    let b = open_savings(&db, "SAVINGS").await;
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("1000.00"), Currency::Gbp).unwrap(),
            channel: "branch".into(),
            counterparty: None,
            value_date: date("2026-01-10"),
            booking_date: date("2026-01-10"),
            source_of_funds: None,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
    let (initiator, approver) = movement_actors(&db, m.id).await;
    assert_eq!(initiator.as_deref(), Some("alice"));
    assert_eq!(approver, None);

    // A transfer: both legs carry the initiator; no approver was required.
    let t = xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-15", "alice")
        .await
        .unwrap();
    for mid in [t.debit_movement_id, t.credit_movement_id] {
        let (initiator, approver) = movement_actors(&db, mid).await;
        assert_eq!(initiator.as_deref(), Some("alice"));
        assert_eq!(approver, None);
    }

    // A reversal carries the reversing actor.
    let rev = transfers::reverse_transfer(
        &db.pool,
        transfers::ReverseTransferRequest {
            original_debit_movement_id: t.debit_movement_id,
            reason: "test reversal".into(),
            value_date: date("2026-01-16"),
            actor: "bob".into(),
        },
    )
    .await
    .unwrap();
    let (initiator, _) = movement_actors(&db, rev.reversal_debit_id).await;
    assert_eq!(initiator.as_deref(), Some("bob"));
}

// ---------------------------------------------------------------------------
// FR-107: each lifecycle state defines which operations are permitted.
// Matrix: open = everything; dormant = inbound only; frozen = nothing;
// closed = nothing. (Dormancy transitions are US-702's.)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn lifecycle_states_define_permitted_operations() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let l = open_savings(&db, "SAVINGS").await;
    let l2 = open_savings(&db, "SAVINGS").await;
    fund(&db, l, Currency::Gbp, "1000.00").await;

    // Open: everything.
    assert!(
        xfer(&db, l, l2, Currency::Gbp, "100.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );

    async fn set_status(db: &TestDb, account: Uuid, status: &str) {
        sqlx::query("UPDATE accounts SET status = $2 WHERE id = $1")
            .bind(account)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
    }

    // Dormant: inbound only.
    set_status(&db, l, "dormant").await;
    let dep = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: l,
            money: Money::new(d("50.00"), Currency::Gbp).unwrap(),
            channel: "branch".into(),
            counterparty: None,
            value_date: date("2026-01-20"),
            booking_date: date("2026-01-20"),
            source_of_funds: None,
            actor: "alice".into(),
        },
    )
    .await;
    assert!(dep.is_ok(), "a dormant account still accepts inbound value");
    let err = xfer(&db, l, l2, Currency::Gbp, "100.00", "2026-01-21", "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("dormant"),
        "reason names the state: {err}"
    );
    // Administering a dormant account is not permitted.
    assert!(
        authority::grant_mandate(
            &db.pool,
            GrantMandateRequest {
                account_id: l,
                principal: "erin".into(),
                role: MandateRole::View,
                limits: serde_json::json!({}),
                granted_on: date("2026-01-22"),
                granted_by: "ops".into(),
            },
        )
        .await
        .is_err()
    );

    // Frozen: nothing.
    set_status(&db, l, "frozen").await;
    assert!(
        deposits::deposit(
            &db.pool,
            DepositRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: l,
                money: Money::new(d("50.00"), Currency::Gbp).unwrap(),
                channel: "branch".into(),
                counterparty: None,
                value_date: date("2026-01-25"),
                booking_date: date("2026-01-25"),
                source_of_funds: None,
                actor: "alice".into(),
            },
        )
        .await
        .is_err()
    );
    assert!(
        xfer(&db, l, l2, Currency::Gbp, "100.00", "2026-01-26", "alice")
            .await
            .is_err()
    );

    // Closed: nothing.
    set_status(&db, l, "closed").await;
    assert!(
        xfer(&db, l, l2, Currency::Gbp, "100.00", "2026-01-27", "alice")
            .await
            .is_err()
    );
    assert!(
        deposits::deposit(
            &db.pool,
            DepositRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: l,
                money: Money::new(d("50.00"), Currency::Gbp).unwrap(),
                channel: "branch".into(),
                counterparty: None,
                value_date: date("2026-01-28"),
                booking_date: date("2026-01-28"),
                source_of_funds: None,
                actor: "alice".into(),
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-104: the mandate register as staff see it — who holds what, with
// which limits, granted by whom and when. Revocation stamps the row;
// the register is history and never loses a grant.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn list_mandates_shows_the_register_and_revocation_stamps() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let a = open_savings(&db, "SAVINGS").await;
    let b = open_savings(&db, "SAVINGS").await;

    // An account without mandates lists empty — not an error.
    assert!(
        authority::list_mandates(&db.pool, b)
            .await
            .unwrap()
            .is_empty()
    );

    // Activation grant, then carol grants two more on different days.
    grant(
        &db,
        a,
        "carol",
        MandateRole::Administer,
        serde_json::json!({}),
        "2026-01-01",
        "ops",
    )
    .await;
    grant(
        &db,
        a,
        "bob",
        MandateRole::View,
        serde_json::json!({}),
        "2026-01-03",
        "carol",
    )
    .await;
    grant(
        &db,
        a,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({"per_transaction": "500.00"}),
        "2026-01-05",
        "carol",
    )
    .await;

    let mandates = authority::list_mandates(&db.pool, a).await.unwrap();
    // Ordered by granted_on, then principal.
    assert_eq!(mandates.len(), 3);
    assert_eq!(mandates[0].principal, "carol");
    assert_eq!(mandates[0].role, MandateRole::Administer.as_str());
    assert_eq!(mandates[0].granted_on, date("2026-01-01"));
    assert_eq!(mandates[0].granted_by.as_deref(), Some("ops"));
    assert_eq!(mandates[1].principal, "bob");
    assert_eq!(mandates[1].role, MandateRole::View.as_str());
    assert_eq!(mandates[2].principal, "alice");
    assert_eq!(mandates[2].role, MandateRole::Initiate.as_str());
    // Limits round-trip exactly as granted.
    assert_eq!(
        mandates[2].limits,
        serde_json::json!({"per_transaction": "500.00"})
    );
    assert!(mandates.iter().all(|m| m.revoked_on.is_none()));

    // Revocation stamps the row — the grant is never deleted or edited.
    authority::revoke_mandate(&db.pool, a, "bob", date("2026-01-10"), "carol")
        .await
        .unwrap();
    let mandates = authority::list_mandates(&db.pool, a).await.unwrap();
    assert_eq!(mandates.len(), 3);
    let bob = mandates.iter().find(|m| m.principal == "bob").unwrap();
    assert_eq!(bob.revoked_on, Some(date("2026-01-10")));
    assert_eq!(bob.granted_on, date("2026-01-03"));
}
