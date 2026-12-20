//! Acceptance tests for US-702 — Dormancy is handled, not discovered.
//!
//! Story criteria (user-stories.md):
//!  * Dormancy trigger, notice, restrictions, fees, reactivation and
//!    escheatment are defined (FR-1005).
//!  * Dormancy is account-level even where activity exists in only one
//!    currency (FR-1005).
//!  * A credit arriving on a dormant account goes to suspense with a
//!    defined path (FR-312).
//!
//! Definition of done: **negotiable** — account type change (current ↔
//! savings) is Q-05; survivorship on joint accounts is Q-06. Neither is
//! built; both are noted as open.
//!
//! Defined policy (disclosed, configurable — the A-17 precedent: inert
//! until configured, never a silent platform default):
//!  * `trigger_inactive_months` — no movement in ANY currency for the
//!    period triggers the notice. Account-level: activity in one
//!    currency keeps the account out of dormancy (FR-1005).
//!  * `notice_period_days` — the warning window between notice and
//!    restrictions ("never frozen without warning").
//!  * Restrictions: the FR-107 matrix (US-501) — dormant permits inbound
//!    only; a deposit still arrives, an outbound is refused.
//!  * `dormant_fee` — a disclosed policy parameter; the charging engine
//!    arrives with US-703 (boundary documented there).
//!  * `escheat_after_months` — escheatment candidates are SURFACED with
//!    an audit trail, never silently moved ("never escheated without
//!    cause"); the transfer itself is a documented boundary.
//!  * Reactivation is a defined staff operation; a customer deposit
//!    credits the balance per the matrix but does not silently reopen.
//!
//! The suspense path (FR-312): a credit on a non-open account waits in
//! suspense with the reason stated; `resolve_suspense` applies it once
//! the account is open again, or returns it.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::credits::{self, CreditOutcome, CreditRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::lifecycle::{self, ReactivateRequest};
use corebank_backend::service::transfers::{self, TransferRequest};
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

async fn open_acct(db: &TestDb, product: &str) -> Uuid {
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str, on: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date(on),
            booking_date: date(on),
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

async fn xfer_res(
    db: &TestDb,
    from: Uuid,
    to: Uuid,
    amount: &str,
    on: &str,
) -> Result<transfers::TransferResult, Error> {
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
}

async fn set_setting(db: &TestDb, key: &str, value: serde_json::Value) {
    lifecycle::set_dormancy_setting(&db.pool, key, value, "policy-team")
        .await
        .unwrap();
}

async fn scan(db: &TestDb, as_of: &str) -> lifecycle::DormancyScanResult {
    lifecycle::scan_dormancy(&db.pool, date(as_of), "system")
        .await
        .unwrap()
}

async fn account_status(db: &TestDb, account: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn booked_ccy(db: &TestDb, account: Uuid, ccy: Currency) -> Decimal {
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

async fn audit_count(db: &TestDb, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
        .bind(action)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn dormant_since(db: &TestDb, account: Uuid) -> Option<NaiveDate> {
    sqlx::query_scalar("SELECT dormant_since FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Drive an account to dormancy under a 3-month trigger / 30-day notice.
async fn make_dormant(db: &TestDb, account: Uuid, last_activity: &str) {
    set_setting(db, "trigger_inactive_months", serde_json::json!(3)).await;
    set_setting(db, "notice_period_days", serde_json::json!(30)).await;
    let scan1 = date(last_activity) + chrono::Duration::days(92); // ~3 months
    let r1 = scan(db, &scan1.format("%Y-%m-%d").to_string()).await;
    assert!(r1.noticed.contains(&account), "the notice is issued first");
    let scan2 = scan1 + chrono::Duration::days(31);
    let r2 = scan(db, &scan2.format("%Y-%m-%d").to_string()).await;
    assert!(r2.made_dormant.contains(&account), "then the restrictions");
}

// ---------------------------------------------------------------------------
// FR-1005: trigger → notice → restrictions → reactivation, all under the
// disclosed policy. Never frozen without warning.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dormancy_follows_the_disclosed_policy() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    set_setting(&db, "trigger_inactive_months", serde_json::json!(3)).await;
    set_setting(&db, "notice_period_days", serde_json::json!(30)).await;
    set_setting(
        &db,
        "dormant_fee",
        serde_json::json!({"amount": "5.00", "currency": "GBP"}),
    )
    .await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "1000.00", "2026-01-01").await;

    // Two months of silence: nothing.
    let r = scan(&db, "2026-03-15").await;
    assert!(r.noticed.is_empty() && r.made_dormant.is_empty());
    assert_eq!(account_status(&db, a).await, "open");

    // Three months: the notice — the warning comes first.
    let r = scan(&db, "2026-04-01").await;
    assert!(r.noticed.contains(&a));
    assert_eq!(
        account_status(&db, a).await,
        "open",
        "notice, not restriction"
    );
    let notice_text: String =
        sqlx::query_scalar("SELECT notice_text FROM dormancy_notices WHERE account_id = $1")
            .bind(a)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        notice_text.to_lowercase().contains("dormancy"),
        "the notice states the disclosed policy: {notice_text}"
    );
    assert!(audit_count(&db, "dormancy_notice_issued").await >= 1);

    // Nineteen days into the notice window: still open.
    let r = scan(&db, "2026-04-20").await;
    assert!(r.made_dormant.is_empty());
    assert_eq!(account_status(&db, a).await, "open");

    // Past the window: dormant, with the date recorded.
    let r = scan(&db, "2026-05-02").await;
    assert!(r.made_dormant.contains(&a));
    assert_eq!(account_status(&db, a).await, "dormant");
    assert_eq!(dormant_since(&db, a).await, Some(date("2026-05-02")));
    assert!(audit_count(&db, "account_dormant").await >= 1);

    // The FR-107 matrix bites: outbound refused, inbound still arrives.
    // (b is opened only now — the scans above see account a alone.)
    let b = open_acct(&db, "SAVINGS").await;
    fund(&db, b, Currency::Gbp, "500.00", "2026-01-01").await;
    assert!(xfer_res(&db, a, b, "50.00", "2026-05-03").await.is_err());
    assert!(
        deposits::deposit(
            &db.pool,
            DepositRequest {
                idempotency_key: Uuid::now_v7().to_string(),
                account_id: a,
                money: Money::new(d("25.00"), Currency::Gbp).unwrap(),
                channel: "branch".into(),
                counterparty: None,
                value_date: date("2026-05-03"),
                booking_date: date("2026-05-03"),
                source_of_funds: None,
                actor: "alice".into(),
            },
        )
        .await
        .is_ok()
    );

    // Every policy change is audited — the fee parameter is disclosed
    // policy; charging arrives with the US-703 fee engine.
    assert!(audit_count(&db, "dormancy_setting_set").await >= 3);
}

// ---------------------------------------------------------------------------
// FR-1005: dormancy is ACCOUNT-level — activity in one currency keeps the
// account out of dormancy even where another currency is silent.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dormancy_is_account_level_even_with_single_currency_activity() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    set_setting(&db, "trigger_inactive_months", serde_json::json!(3)).await;
    set_setting(&db, "notice_period_days", serde_json::json!(30)).await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "1000.00", "2026-01-01").await;
    fund(&db, a, Currency::Eur, "500.00", "2026-02-01").await;

    // GBP has been silent four months — but EUR moved on Feb 1, and the
    // trigger is account-level: the clock reads from Feb 1.
    let r = scan(&db, "2026-05-01").await;
    assert!(r.noticed.contains(&a), "three months from the EUR activity");
    assert_eq!(account_status(&db, a).await, "open");
    let text: String =
        sqlx::query_scalar("SELECT notice_text FROM dormancy_notices WHERE account_id = $1")
            .bind(a)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        text.contains("2026-02-01"),
        "the notice reads the clock from the latest activity: {text}"
    );

    // Silence from Feb 1 for three months: now the notice matures.
    let r = scan(&db, "2026-06-02").await;
    assert!(r.made_dormant.contains(&a));
}

// ---------------------------------------------------------------------------
// FR-1005: reactivation is a defined operation — the account returns to
// open, the notice closes, and the episode clock restarts honestly.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn reactivation_restores_the_account() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "1000.00", "2026-01-01").await;
    make_dormant(&db, a, "2026-01-01").await;
    assert_eq!(account_status(&db, a).await, "dormant");

    lifecycle::reactivate_account(
        &db.pool,
        ReactivateRequest {
            account_id: a,
            actor: "ops".into(),
            reason: "customer contacted".into(),
            on_date: date("2026-05-10"),
        },
    )
    .await
    .unwrap();
    assert_eq!(account_status(&db, a).await, "open");
    assert_eq!(dormant_since(&db, a).await, None);
    let closed: Option<NaiveDate> =
        sqlx::query_scalar("SELECT closed_on FROM dormancy_notices WHERE account_id = $1")
            .bind(a)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(closed, Some(date("2026-05-10")));
    assert!(audit_count(&db, "account_reactivated").await >= 1);

    // Life resumes: outbound works again. (b is opened now and funded
    // today, so the final scan sees fresh activity on both accounts.)
    let b = open_acct(&db, "SAVINGS").await;
    fund(&db, b, Currency::Gbp, "500.00", "2026-05-10").await;
    assert!(xfer_res(&db, a, b, "50.00", "2026-05-10").await.is_ok());

    // Reactivating an open account is refused.
    assert!(
        lifecycle::reactivate_account(
            &db.pool,
            ReactivateRequest {
                account_id: a,
                actor: "ops".into(),
                reason: "again".into(),
                on_date: date("2026-05-11"),
            },
        )
        .await
        .is_err()
    );

    // The transfer just moved the account — a fresh scan stays quiet.
    let r = scan(&db, "2026-05-11").await;
    assert!(r.noticed.is_empty() && r.made_dormant.is_empty());
}

// ---------------------------------------------------------------------------
// FR-312: a credit on a dormant account waits in suspense with the reason
// stated — and the defined path resolves it once the account is open.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn credit_to_dormant_account_waits_in_suspense_and_resolves() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "SAVINGS").await;
    make_dormant(&db, a, "2026-01-01").await;

    let outcome = credits::credit(
        &db.pool,
        CreditRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("75.00"), Currency::Gbp).unwrap(),
            channel: "scheme-credit".into(),
            counterparty: Some("external payer".into()),
            value_date: date("2026-05-05"),
            booking_date: date("2026-05-05"),
            reference: Some("INV-702".into()),
            actor: "system".into(),
        },
    )
    .await
    .unwrap();
    let CreditOutcome::Suspended {
        suspense_id,
        reason,
    } = outcome
    else {
        panic!("a dormant account does not take the credit");
    };
    assert!(
        reason.to_lowercase().contains("dormant"),
        "the reason states the state: {reason}"
    );
    let s_status: String = sqlx::query_scalar("SELECT status FROM suspense WHERE id = $1")
        .bind(suspense_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(s_status, "held");

    // The return path is queued while the account is dormant too.
    let outcome2 = credits::credit(
        &db.pool,
        CreditRequest {
            idempotency_key: Uuid::now_v7().to_string(),
            account_id: a,
            money: Money::new(d("40.00"), Currency::Gbp).unwrap(),
            channel: "scheme-credit".into(),
            counterparty: Some("external payer".into()),
            value_date: date("2026-05-05"),
            booking_date: date("2026-05-05"),
            reference: Some("INV-703".into()),
            actor: "system".into(),
        },
    )
    .await
    .unwrap();
    let CreditOutcome::Suspended {
        suspense_id: sid2, ..
    } = outcome2
    else {
        panic!("the second credit should also wait");
    };

    // The defined path: not before the account is open again.
    assert!(
        credits::resolve_suspense(
            &db.pool,
            credits::ResolveSuspenseRequest {
                suspense_id,
                actor: "ops".into(),
                apply: true,
                on_date: date("2026-05-06"),
            },
        )
        .await
        .is_err()
    );

    // Reactivate — then the credit applies.
    lifecycle::reactivate_account(
        &db.pool,
        ReactivateRequest {
            account_id: a,
            actor: "ops".into(),
            reason: "suspense credit".into(),
            on_date: date("2026-05-07"),
        },
    )
    .await
    .unwrap();
    let resolved = credits::resolve_suspense(
        &db.pool,
        credits::ResolveSuspenseRequest {
            suspense_id,
            actor: "ops".into(),
            apply: true,
            on_date: date("2026-05-07"),
        },
    )
    .await
    .unwrap();
    assert_eq!(resolved.status, "resolved");
    assert!(resolved.movement_id.is_some());
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("75.00"));
    assert!(audit_count(&db, "suspense_resolved").await >= 1);

    // The return path: returned instead of applied — no movement.
    let resolved2 = credits::resolve_suspense(
        &db.pool,
        credits::ResolveSuspenseRequest {
            suspense_id: sid2,
            actor: "ops".into(),
            apply: false,
            on_date: date("2026-05-08"),
        },
    )
    .await
    .unwrap();
    assert_eq!(resolved2.status, "returned");
    assert!(resolved2.movement_id.is_none());
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("75.00"));

    // Resolving twice is refused.
    assert!(
        credits::resolve_suspense(
            &db.pool,
            credits::ResolveSuspenseRequest {
                suspense_id: sid2,
                actor: "ops".into(),
                apply: true,
                on_date: date("2026-05-09"),
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// FR-1005: escheatment candidates are surfaced with an audit trail —
// never silently moved ("never escheated without cause").
// ---------------------------------------------------------------------------
#[tokio::test]
async fn escheatment_is_surfaced_never_silent() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    set_setting(&db, "trigger_inactive_months", serde_json::json!(1)).await;
    set_setting(&db, "notice_period_days", serde_json::json!(10)).await;
    set_setting(&db, "escheat_after_months", serde_json::json!(2)).await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "300.00", "2026-01-01").await;

    // Notice Feb 1, dormant Feb 12.
    let r = scan(&db, "2026-02-01").await;
    assert!(r.noticed.contains(&a));
    let r = scan(&db, "2026-02-12").await;
    assert!(r.made_dormant.contains(&a));

    // One month dormant: no candidate yet.
    let r = scan(&db, "2026-03-20").await;
    assert!(r.escheat_candidates.is_empty());

    // Two months dormant since Feb 12: surfaced with the cause, and the
    // account is untouched.
    let r = scan(&db, "2026-04-13").await;
    assert!(r.escheat_candidates.contains(&a));
    assert!(audit_count(&db, "escheatment_candidate").await >= 1);
    assert_eq!(account_status(&db, a).await, "dormant");
    assert_eq!(booked_ccy(&db, a, Currency::Gbp).await, d("300.00"));
}

// ---------------------------------------------------------------------------
// The A-17 precedent: the policy is disclosed configuration — inert
// until configured, and a partial policy never half-works.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn dormancy_is_inert_until_configured() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "SAVINGS").await;
    fund(&db, a, Currency::Gbp, "100.00", "2020-01-01").await; // ancient silence

    // No policy: nothing happens — no silent dormancy.
    let r = scan(&db, "2026-05-01").await;
    assert!(r.noticed.is_empty());
    assert!(r.made_dormant.is_empty());
    assert!(r.escheat_candidates.is_empty());
    assert_eq!(account_status(&db, a).await, "open");

    // A partial policy is still inert — the notice window is part of it.
    set_setting(&db, "trigger_inactive_months", serde_json::json!(3)).await;
    let r = scan(&db, "2026-05-01").await;
    assert!(r.noticed.is_empty());

    // The full policy engages.
    set_setting(&db, "notice_period_days", serde_json::json!(30)).await;
    let r = scan(&db, "2026-05-01").await;
    assert!(r.noticed.contains(&a));
    assert_eq!(account_status(&db, a).await, "open");
}
