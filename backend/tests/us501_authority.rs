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

async fn xfer(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    ccy: Currency,
    amount: &str,
    on: &str,
    actor: &str,
) -> Result<transfers::TransferResult, Error> {
    transfers::transfer(
        &db.pool,
        TransferRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), ccy).unwrap(),
            reference: None,
            idempotency_key: format!("xfer-{from}-{to}-{amount}-{on}-{actor}"),
            value_date: date(on),
            actor: actor.into(),
        },
    )
    .await
}

async fn grant(
    db: &TestDb,
    account: Uuid,
    principal: &str,
    role: MandateRole,
    limits: serde_json::Value,
    on: &str,
    by: &str,
) {
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: account,
            principal: principal.into(),
            role,
            limits,
            granted_on: date(on),
            granted_by: by.into(),
        },
    )
    .await
    .unwrap();
}

async fn submit_approval(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    ccy: Currency,
    amount: &str,
    on: &str,
    by: &str,
) -> Uuid {
    authority::submit_for_approval(
        &db.pool,
        authority::SubmitApprovalRequest {
            from_account: from,
            to_account: to,
            money: Money::new(d(amount), ccy).unwrap(),
            reference: None,
            value_date: date(on),
            initiated_by: by.into(),
        },
    )
    .await
    .unwrap()
}

async fn decide(
    db: &TestDb,
    id: Uuid,
    decision: Decision,
    by: &str,
    on: &str,
) -> Result<authority::DecidedApproval, Error> {
    authority::decide_approval(
        &db.pool,
        authority::DecideApprovalRequest {
            request_id: id,
            decision,
            decided_by: by.into(),
            on_date: date(on),
            reason: None,
        },
    )
    .await
}

/// Booked balance straight from the movements — the ground truth.
async fn booked(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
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

async fn movement_actors(db: &TestDb, id: Uuid) -> (Option<String>, Option<String>) {
    let row = sqlx::query("SELECT initiated_by, approved_by FROM movements WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    (
        row.try_get("initiated_by").unwrap(),
        row.try_get("approved_by").unwrap(),
    )
}

async fn approval_status(db: &TestDb, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-104: mandate roles gate who can act — view reads nothing that moves,
// initiate moves, administer administers, and one principal holds one role.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mandate_roles_gate_who_can_act() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let a = open_savings(&db, "SAVINGS").await;
    let b = open_savings(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "10000.00").await;

    // Activation: the first mandate is open to the setup staff, audited.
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
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        a,
        "bob",
        MandateRole::View,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        b,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;

    // View cannot initiate.
    let err = xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-15", "bob")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("initiate")
            || format!("{err}").to_lowercase().contains("mandate"),
        "names the missing authority: {err}"
    );

    // A principal with no mandate at all cannot initiate.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-16", "dave")
            .await
            .is_err()
    );

    // Administer does not imply initiate — one role per principal.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-17", "carol")
            .await
            .is_err()
    );

    // Initiate can.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );

    // Only an administer mandate holder can grant.
    let err = authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: a,
            principal: "erin".into(),
            role: MandateRole::Initiate,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-10"),
            granted_by: "alice".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("administer"),
        "names the required role: {err}"
    );

    // Carol grants Erin; Erin acts; Carol revokes; Erin is out.
    grant(
        &db,
        a,
        "erin",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-10",
        "carol",
    )
    .await;
    assert!(
        xfer(&db, a, b, Currency::Gbp, "50.00", "2026-01-15", "erin")
            .await
            .is_ok()
    );
    authority::revoke_mandate(&db.pool, a, "erin", date("2026-01-20"), "carol")
        .await
        .unwrap();
    assert!(
        xfer(&db, a, b, Currency::Gbp, "50.00", "2026-01-25", "erin")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-104 / FR-806: a mandate limit refuses with a reason staff can act on.
// Per-operation, per-currency here; composition is US-502 (Q-27).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mandate_limits_refuse_with_actionable_reason() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let a = open_savings(&db, "SAVINGS").await;
    let b = open_savings(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "10000.00").await;
    fund(&db, a, Currency::Eur, "10000.00").await;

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
        "alice",
        MandateRole::Initiate,
        serde_json::json!({"GBP": "1000.00"}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        b,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;

    // Over the cap: refused, and the reason carries the numbers.
    let err = xfer(&db, a, b, Currency::Gbp, "1500.00", "2026-01-15", "alice")
        .await
        .unwrap_err();
    let msg = format!("{err}").to_lowercase();
    assert!(
        msg.contains("1000") && msg.contains("1500"),
        "actionable reason: {err}"
    );

    // Under the cap: fine — the cap is per operation, not yet aggregated.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "800.00", "2026-01-16", "alice")
            .await
            .is_ok()
    );

    // A currency absent from the limits map is uncapped for this mandate.
    assert!(
        xfer(&db, a, b, Currency::Eur, "9000.00", "2026-01-17", "alice")
            .await
            .is_ok()
    );
}

// ---------------------------------------------------------------------------
// FR-105 / Q-04 (our binding choice): authority is enforced at the moment
// of action. Revocation binds immediately for actions not yet irrevocably
// committed — committed movements stand, and a revocation before the point
// of irrevocability (movement creation) voids a pending approval.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn revocation_binds_at_the_moment_of_action() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS").await;
    let a = open_savings(&db, "SAVINGS").await;
    let b = open_savings(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "10000.00").await;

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
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        b,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;

    // A committed movement stands.
    assert!(
        xfer(&db, a, b, Currency::Gbp, "100.00", "2026-01-15", "alice")
            .await
            .is_ok()
    );
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("9900.00"));

    // Revocation binds the next moment of action — nothing retroactive.
    authority::revoke_mandate(&db.pool, a, "alice", date("2026-01-20"), "carol")
        .await
        .unwrap();
    let err = xfer(&db, a, b, Currency::Gbp, "100.00", "2026-02-02", "alice")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("mandate"),
        "reason: {err}"
    );
    assert_eq!(booked(&db, a, Currency::Gbp).await, d("9900.00"));

    // A pending approval whose initiator is revoked before the point of
    // irrevocability is void — the approver cannot rescue it.
    let c = open_savings(&db, "SAVINGS").await;
    fund(&db, c, Currency::Gbp, "500.00").await;
    authority::set_operating_instructions(&db.pool, c, "all", "ops")
        .await
        .unwrap();
    grant(
        &db,
        c,
        "carol",
        MandateRole::Administer,
        serde_json::json!({}),
        "2026-01-01",
        "ops",
    )
    .await;
    grant(
        &db,
        c,
        "alice",
        MandateRole::Initiate,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;
    grant(
        &db,
        c,
        "bob",
        MandateRole::Approve,
        serde_json::json!({}),
        "2026-01-05",
        "carol",
    )
    .await;

    let req_id = submit_approval(&db, c, b, Currency::Gbp, "100.00", "2026-01-15", "alice").await;
    authority::revoke_mandate(&db.pool, c, "alice", date("2026-01-20"), "carol")
        .await
        .unwrap();
    let err = decide(&db, req_id, Decision::Approved, "bob", "2026-02-02")
        .await
        .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("revoked"),
        "the void reason names the revocation: {err}"
    );
    assert_eq!(approval_status(&db, req_id).await, "cancelled");
    assert_eq!(booked(&db, c, Currency::Gbp).await, d("500.00"));
}

// ---------------------------------------------------------------------------
// FR-106: joint-account operating instructions are enforced on every
// movement — under 'all', money out only moves through the approval rail,
// with initiator and approver identified (FR-801).
// ---------------------------------------------------------------------------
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
