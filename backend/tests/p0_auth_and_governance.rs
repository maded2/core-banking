//! ATDD Red Suite — Phase 1 / WS 1.4: FX conversion & cross-currency transfer
//! lifecycle/mandate/ownership bypasses, whitespace maker-checker & committee
//! quorum bypasses, unauthorized change rejection, parallel committee quorum
//! lost-update race, approver mandate caps, fail-open JSON caps, and mandate
//! admin lockout guards.

mod common;

use std::sync::Arc;

use common::{TestDb, d, date, gbp};
use corebank_backend::money::Currency;
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::authority::{
    self, DecideApprovalRequest, Decision, GrantMandateRequest, MandateRole, SubmitApprovalRequest,
};
use corebank_backend::service::change_authority::{
    self, ApproveChangeRequest, SetAuthorityRequest, SubmitChangeRequest,
};
use corebank_backend::service::conversion::{
    self, CrossCurrencyTransferRequest, ExecuteRequest, QuoteRequest,
};
use corebank_backend::service::fraud::{self, FreezeRequest};
use corebank_backend::service::tenancy;
use corebank_backend::service::transfers::{self, TransferRequest};
use rust_decimal::Decimal;
use tokio::sync::Barrier;
use uuid::Uuid;

async fn seed_fx(db: &TestDb, from: &str, to: &str, rate: &str) {
    sqlx::query(
        "INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_key, from_ccy, to_ccy) DO UPDATE SET rate = EXCLUDED.rate",
    )
    .bind(from)
    .bind(to)
    .bind(d(rate))
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn conversion_refuses_frozen_accounts_and_unauthorised_mandate_principals() {
    let db = TestDb::new().await;
    db.seed_product("MULTI", &["GBP", "EUR"], false).await;
    seed_fx(&db, "GBP", "EUR", "1.18").await;

    // 1. Account frozen after quote must not execute conversion (FR-107).
    let frozen_acct = db.open_account("MULTI").await;
    db.fund_cleared(frozen_acct, Currency::Gbp, "1000.00").await;
    let q_frozen = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: frozen_acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: Decimal::ZERO,
            actor: "customer".into(),
        },
    )
    .await
    .unwrap();

    fraud::freeze_account(
        &db.pool,
        FreezeRequest {
            account_id: frozen_acct,
            reason: "ATO suspected".into(),
            scope: "full".into(),
            duration_hours: 24,
            actor: "fraud-ops".into(),
        },
    )
    .await
    .unwrap();

    let exec_frozen = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q_frozen.id,
            idempotency_key: "conv-frozen-1".into(),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        exec_frozen.is_err(),
        "execute_conversion must refuse frozen accounts"
    );

    // 2. Mandate-controlled account: a 'view' principal or outsider must not execute conversions.
    let mandated = db.open_account("MULTI").await;
    db.fund_cleared(mandated, Currency::Gbp, "1000.00").await;
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: mandated,
            principal: "admin".into(),
            role: MandateRole::Administer,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await
    .unwrap();
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: mandated,
            principal: "viewer".into(),
            role: MandateRole::View,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await
    .unwrap();

    let q_mandated = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: mandated,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: Decimal::ZERO,
            actor: "viewer".into(),
        },
    )
    .await
    .unwrap();

    let exec_viewer = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: q_mandated.id,
            idempotency_key: "conv-viewer-1".into(),
            actor: "viewer".into(),
        },
    )
    .await;
    assert!(
        exec_viewer.is_err(),
        "FR-104/FR-105: 'view' mandate holder must be refused on execute_conversion"
    );
}

#[tokio::test]
async fn cross_currency_transfer_enforces_same_owner_and_rejects_wrong_quote_rail() {
    let db = TestDb::new().await;
    db.seed_product("MULTI", &["GBP", "EUR"], false).await;
    seed_fx(&db, "GBP", "EUR", "1.18").await;

    let alice_owner = Uuid::now_v7();
    let bob_owner = Uuid::now_v7();

    let alice_a = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "MULTI".into(),
            legal_owner: alice_owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let alice_b = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "MULTI".into(),
            legal_owner: alice_owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    let bob_acct = accounts::open_account(
        &db.pool,
        OpenAccountRequest {
            product_code: "MULTI".into(),
            legal_owner: bob_owner,
            beneficial_owners: vec![],
            initial_funding: None,
            opened_on: date("2026-01-01"),
            actor: "onboarding".into(),
        },
    )
    .await
    .unwrap()
    .account
    .id;
    db.fund_cleared(alice_a, Currency::Gbp, "1000.00").await;

    // 1. Cross-currency own-account quote must NOT execute via single-account `execute_conversion`.
    let own_quote = conversion::quote_cross_currency_transfer(
        &db.pool,
        CrossCurrencyTransferRequest {
            from_account: alice_a,
            to_account: alice_b,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: Decimal::ZERO,
            actor: "alice".into(),
        },
    )
    .await
    .unwrap();

    let wrong_rail = conversion::execute_conversion(
        &db.pool,
        ExecuteRequest {
            quote_id: own_quote.quote_id,
            idempotency_key: "wrong-rail-1".into(),
            actor: "alice".into(),
        },
    )
    .await;
    assert!(
        wrong_rail.is_err(),
        "execute_conversion must refuse quotes that target a separate credit_account"
    );

    // 2. FR-504: cross-currency transfers are own-account only — third-party must be refused.
    let third_party_attempt = async {
        let q = conversion::quote_cross_currency_transfer(
            &db.pool,
            CrossCurrencyTransferRequest {
                from_account: alice_a,
                to_account: bob_acct,
                from_currency: Currency::Gbp,
                to_currency: Currency::Eur,
                amount_from: d("100.00"),
                ttl_seconds: 300,
                spread: Decimal::ZERO,
                actor: "alice".into(),
            },
        )
        .await?;
        conversion::execute_cross_currency_transfer(&db.pool, q.quote_id, "alice").await
    }
    .await;
    assert!(
        third_party_attempt.is_err(),
        "FR-504: cross-currency transfer between distinct legal owners must be refused"
    );
}

#[tokio::test]
async fn conversion_quotes_reject_negative_spread_nonpositive_ttl_and_zero_rounded_output() {
    let db = TestDb::new().await;
    db.seed_product("MULTI", &["GBP", "JPY"], false).await;
    seed_fx(&db, "GBP", "JPY", "190.00").await;
    seed_fx(&db, "JPY", "GBP", "0.0040").await;

    let acct = db.open_account("MULTI").await;
    db.fund_cleared(acct, Currency::Gbp, "1000.00").await;
    db.fund_cleared(acct, Currency::Jpy, "1000").await;

    let neg_spread = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Jpy,
            amount_from: d("100.00"),
            ttl_seconds: 300,
            spread: d("-0.05"),
            actor: "customer".into(),
        },
    )
    .await;
    assert!(neg_spread.is_err(), "negative spread must be rejected");

    let bad_ttl = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Gbp,
            to_currency: Currency::Jpy,
            amount_from: d("100.00"),
            ttl_seconds: 0,
            spread: Decimal::ZERO,
            actor: "customer".into(),
        },
    )
    .await;
    assert!(bad_ttl.is_err(), "non-positive quote TTL must be rejected");

    // 1 JPY * 0.0052 = 0.0052 GBP -> rounds to 0.00 GBP!
    let zero_out = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: acct,
            from_currency: Currency::Jpy,
            to_currency: Currency::Gbp,
            amount_from: d("1"),
            ttl_seconds: 300,
            spread: Decimal::ZERO,
            actor: "customer".into(),
        },
    )
    .await;
    assert!(
        zero_out.is_err(),
        "quote whose rounded amount_to is 0 must be rejected before committing a broken quote"
    );
}

#[tokio::test]
async fn maker_checker_and_committee_quorum_block_whitespace_padding_and_unauthorised_rejector() {
    let db = TestDb::new().await;
    tenancy::register_tenant(&db.pool, "acme", "Acme", "ops")
        .await
        .unwrap();
    db.seed_tenant_product("acme", "SAVINGS", &["GBP"], true)
        .await;

    // 1. Self-approval via trailing whitespace ("alice " approving "alice").
    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: "acme".into(),
            mode: "maker_checker".into(),
            rules: serde_json::json!({}),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let req1 = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "interest_terms".into(),
            payload: serde_json::json!({
                "product_code": "SAVINGS",
                "currency": "GBP",
                "annual_rate": "0.04",
                "effective_from": "2026-02-01",
            }),
            maker: "alice".into(),
            why: "rate hike".into(),
        },
    )
    .await
    .unwrap();

    let self_padded = change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req1,
            approver: "alice ".into(),
        },
    )
    .await;
    assert!(
        self_padded.is_err(),
        "maker 'alice' must not self-approve by passing trailing whitespace 'alice '"
    );

    // 2. Unauthorized rejector when explicit approvers list is configured.
    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: "acme".into(),
            mode: "maker_checker".into(),
            rules: serde_json::json!({"approvers": ["carol"]}),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let unauth_reject =
        change_authority::reject_change(&db.pool, req1, "intruder", "blocking legitimate rate")
            .await;
    assert!(
        unauth_reject.is_err(),
        "reject_change must verify the rejector is an authorized approver for the tenant"
    );

    // 3. Committee quorum stuffing with whitespace variants of one user ("bob", "bob ").
    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: "acme".into(),
            mode: "committee".into(),
            rules: serde_json::json!({"quorum": 2}),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    let req2 = change_authority::submit_change(
        &db.pool,
        &SubmitChangeRequest {
            tenant_key: "acme".into(),
            change_class: "interest_terms".into(),
            payload: serde_json::json!({
                "product_code": "SAVINGS",
                "currency": "GBP",
                "annual_rate": "0.045",
                "effective_from": "2026-03-01",
            }),
            maker: "alice".into(),
            why: "march rate".into(),
        },
    )
    .await
    .unwrap();

    change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req2,
            approver: "bob".into(),
        },
    )
    .await
    .unwrap();
    let _ = change_authority::approve_change(
        &db.pool,
        &ApproveChangeRequest {
            request_id: req2,
            approver: "bob ".into(),
        },
    )
    .await;

    let status2: String =
        sqlx::query_scalar("SELECT status FROM tenant_change_requests WHERE id = $1")
            .bind(req2)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        status2, "pending",
        "one person ('bob' / 'bob ') must never satisfy a committee quorum of 2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_committee_quorum_approvals_apply_the_change_instead_of_stranding_pending() {
    let db = TestDb::with_max_connections(12).await;
    tenancy::register_tenant(&db.pool, "acme", "Acme", "ops")
        .await
        .unwrap();
    db.seed_tenant_product("acme", "SAVINGS", &["GBP"], true)
        .await;

    change_authority::set_change_authority(
        &db.pool,
        &SetAuthorityRequest {
            tenant_key: "acme".into(),
            mode: "committee".into(),
            rules: serde_json::json!({
                "approvers": ["b1", "b2", "b3", "b4"],
                "quorum": 4
            }),
            actor: "ops".into(),
        },
    )
    .await
    .unwrap();

    db.warm_connections(8).await;
    for round in 1..=5 {
        let req_id = change_authority::submit_change(
            &db.pool,
            &SubmitChangeRequest {
                tenant_key: "acme".into(),
                change_class: "interest_terms".into(),
                payload: serde_json::json!({
                    "product_code": "SAVINGS",
                    "currency": "GBP",
                    "annual_rate": "0.05",
                    "effective_from": format!("2026-02-0{round}"),
                }),
                maker: "alice".into(),
                why: format!("committee approved rate {round}"),
            },
        )
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for approver in ["b1", "b2", "b3", "b4"] {
            let pool = db.pool.clone();
            let b = barrier.clone();
            handles.push(tokio::spawn(async move {
                b.wait().await;
                change_authority::approve_change(
                    &pool,
                    &ApproveChangeRequest {
                        request_id: req_id,
                        approver: approver.into(),
                    },
                )
                .await
            }));
        }

        for h in handles {
            h.await
                .unwrap()
                .expect("concurrent committee approvals must succeed");
        }

        let status: String =
            sqlx::query_scalar("SELECT status FROM tenant_change_requests WHERE id = $1")
                .bind(req_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            status, "applied",
            "round {round}: reaching quorum=4 concurrently must apply the change instead of stranding it in 'pending'"
        );
    }
}

#[tokio::test]
async fn mandate_enforces_approver_caps_rejects_fail_open_json_caps_and_prevents_admin_lockout() {
    let db = TestDb::new().await;
    db.seed_product("CORP", &["GBP"], false).await;

    // 1. First mandate grant on an account cannot leave zero 'administer' holders.
    let lockout_acct = db.open_account("CORP").await;
    let non_admin_first = authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: lockout_acct,
            principal: "viewer-only".into(),
            role: MandateRole::View,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "viewer-only".into(),
        },
    )
    .await;
    assert!(
        non_admin_first.is_err(),
        "activating mandate control without an 'administer' holder permanently locks out the account"
    );

    // 2. Numeric JSON limit (`{"GBP": 100}`) must not silently fail open to uncapped,
    // and approver per-currency limits must be enforced on `decide_approval`.
    let corp = db.open_account("CORP").await;
    let dest = db.open_account("CORP").await;
    db.fund_cleared(corp, Currency::Gbp, "2000.00").await;

    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: corp,
            principal: "admin".into(),
            role: MandateRole::Administer,
            limits: serde_json::json!({}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await
    .unwrap();

    // Grant initiator with numeric JSON cap `{"GBP": 100}` — must either reject at
    // grant time or enforce the 100 cap (never fail open on a 500 transfer!).
    let numeric_grant = authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: corp,
            principal: "num-init".into(),
            role: MandateRole::Initiate,
            limits: serde_json::json!({"GBP": 100}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await;
    if numeric_grant.is_ok() {
        let over_cap = transfers::transfer(
            &db.pool,
            TransferRequest {
                from_account: corp,
                to_account: dest,
                money: gbp("500.00"),
                reference: None,
                idempotency_key: "num-cap-bypass".into(),
                value_date: date("2026-01-05"),
                actor: "num-init".into(),
            },
        )
        .await;
        assert!(
            over_cap.is_err(),
            "numeric JSON mandate limit must never fail open to uncapped"
        );
    }

    // Joint/corporate 'all' approval rail: approver capped at 100.00 GBP must
    // not be able to approve a 500.00 GBP transfer!
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: corp,
            principal: "maker".into(),
            role: MandateRole::Initiate,
            limits: serde_json::json!({"GBP": "1000.00"}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await
    .unwrap();
    authority::grant_mandate(
        &db.pool,
        GrantMandateRequest {
            account_id: corp,
            principal: "junior-approver".into(),
            role: MandateRole::Approve,
            limits: serde_json::json!({"GBP": "100.00"}),
            granted_on: date("2026-01-01"),
            granted_by: "admin".into(),
        },
    )
    .await
    .unwrap();
    authority::set_operating_instructions(&db.pool, corp, "all", "admin")
        .await
        .unwrap();

    let approval_id = authority::submit_for_approval(
        &db.pool,
        SubmitApprovalRequest {
            from_account: corp,
            to_account: dest,
            money: gbp("500.00"),
            reference: None,
            value_date: date("2026-01-05"),
            initiated_by: "maker".into(),
        },
    )
    .await
    .unwrap();

    let junior_decision = authority::decide_approval(
        &db.pool,
        DecideApprovalRequest {
            request_id: approval_id,
            decision: Decision::Approved,
            decided_by: "junior-approver".into(),
            on_date: date("2026-01-05"),
            reason: Some("looks fine".into()),
        },
    )
    .await;
    assert!(
        junior_decision.is_err(),
        "FR-104: approver with 100.00 GBP mandate cap must be refused when approving 500.00 GBP"
    );
}
