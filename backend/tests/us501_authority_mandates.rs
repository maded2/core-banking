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
