//! Acceptance tests for implementation-plan workstream 2.3 (part 2) —
//! universal tenant-scoped idempotency (TR-14, TR-21) and resumable
//! batches. Plan item 2:
//!
//!  * `operations` is re-keyed to `PRIMARY KEY (tenant_key,
//!    idempotency_key)` — the same key under two tenants is two commands.
//!  * `SubmitPaymentRequest`, `DepositRequest`, `CreditRequest` and
//!    `ExecuteRequest` carry an `idempotency_key`; a replay returns the
//!    original outcome and moves no money (FR-411).
//!  * `batches::submit_batch` resumes unprocessed `payment_batch_items`
//!    (`outcome = 'pending'`) when recovering an `"in_progress"` batch,
//!    instead of refusing to run twice.
//!
//! RED expectation (2026-12-13, before the fix): this file does not
//! compile — the four request structs have no `idempotency_key` field,
//! `PaymentSubmission`/`ConversionResult` have no `duplicated` flag, and
//! the `operations` table has no `tenant_key` column (the staged
//! in-progress batch insert fails). Every assertion below then pins the
//! rail once it exists.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::money::{Currency, Money};
use corebank_backend::service::accounts::{self, OpenAccountRequest};
use corebank_backend::service::batches::{self, BatchItemRequest, SubmitBatchRequest};
use corebank_backend::service::conversion::{self, ExecuteRequest, QuoteRequest};
use corebank_backend::service::credits::{self, CreditOutcome, CreditRequest};
use corebank_backend::service::deposits::{self, DepositRequest};
use corebank_backend::service::payments::{self, AddBeneficiaryRequest, SubmitPaymentRequest};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn gbp(s: &str) -> Money {
    Money::new(d(s), Currency::Gbp).unwrap()
}

async fn seed_product(db: &TestDb, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, $2, $2, false, $3, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn seed_tenant_product(db: &TestDb, tenant: &str, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, false, $4, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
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

async fn fund(db: &TestDb, account: Uuid, ccy: Currency, amount: &str) {
    let m = deposits::deposit(
        &db.pool,
        DepositRequest {
            account_id: account,
            money: Money::new(d(amount), ccy).unwrap(),
            channel: "opening".into(),
            counterparty: None,
            value_date: date("2026-01-01"),
            booking_date: date("2026-01-01"),
            source_of_funds: None,
            idempotency_key: Uuid::now_v7().to_string(),
            actor: "test".into(),
        },
    )
    .await
    .unwrap();
    deposits::clear_deposit(&db.pool, m.id, "sys")
        .await
        .unwrap();
}

async fn beneficiary(db: &TestDb, account: Uuid) -> Uuid {
    payments::add_beneficiary(
        &db.pool,
        AddBeneficiaryRequest {
            account_id: account,
            name: "Supplier Ltd".into(),
            currency: "GBP".into(),
            scheme_details: serde_json::json!({"sort_code": "40-01-20", "account": "12345678"}),
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap()
    .id
}

async fn count(db: &TestDb, sql: &str, account: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// FR-411 / TR-14: a replayed payment returns the original submission — the
// reservation is made once, never twice.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_replayed_payment_returns_the_original_submission_without_reserving_twice() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "5000.00").await;
    let b = beneficiary(&db, a).await;

    let req = || SubmitPaymentRequest {
        account_id: a,
        beneficiary_id: b,
        currency: "GBP".into(),
        amount: d("300.00"),
        reference: Some("INV-REPLAY".into()),
        instant_requested: false,
        accept_post_funding: false,
        idempotency_key: "pay-replay-1".into(),
        actor: "customer".into(),
    };

    let sub1 = payments::submit_payment(&db.pool, req()).await.unwrap();
    assert!(!sub1.duplicated);
    let sub2 = payments::submit_payment(&db.pool, req()).await.unwrap();
    assert!(sub2.duplicated, "the replay must be recognised");
    assert_eq!(sub2.payment_id, sub1.payment_id);
    assert_eq!(sub2.reservation_movement_id, sub1.reservation_movement_id);
    assert_eq!(sub2.fee_total, sub1.fee_total);

    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM payments WHERE account_id = $1",
            a
        )
        .await,
        1,
        "the payment exists exactly once"
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND channel = 'payment-reservation'",
            a
        )
        .await,
        1,
        "the capacity reservation is made once"
    );
}

// ---------------------------------------------------------------------------
// A replayed deposit returns the original movement — the ledger records it
// once. (Movement is the core ledger struct; the rail returns the stored
// record itself rather than wrapping it in a new type.)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_replayed_deposit_returns_the_original_movement() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    let dep = |key: &str| DepositRequest {
        account_id: a,
        money: gbp("500.00"),
        channel: "branch-cash".into(),
        counterparty: None,
        value_date: date("2026-02-01"),
        booking_date: date("2026-02-01"),
        source_of_funds: None,
        idempotency_key: key.into(),
        actor: "teller".into(),
    };

    let m1 = deposits::deposit(&db.pool, dep("dep-replay-1"))
        .await
        .unwrap();
    let m2 = deposits::deposit(&db.pool, dep("dep-replay-1"))
        .await
        .unwrap();
    assert_eq!(m2.id, m1.id, "the replay returns the original movement");
    assert_eq!(m2.amount, m1.amount);

    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND channel = 'branch-cash'",
            a
        )
        .await,
        1,
        "the deposit is recorded exactly once"
    );
}

// ---------------------------------------------------------------------------
// A replayed credit applies once — the stored Applied outcome (movement,
// balance-creation disclosure, fee treatment) comes back unchanged.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_replayed_credit_applies_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;

    let cred = |key: &str| CreditRequest {
        account_id: a,
        money: gbp("300.00"),
        channel: "inbound-message".into(),
        counterparty: None,
        value_date: date("2026-02-01"),
        booking_date: date("2026-02-01"),
        reference: None,
        idempotency_key: key.into(),
        actor: "message-router".into(),
    };

    let o1 = credits::credit(&db.pool, cred("credit-replay-1"))
        .await
        .unwrap();
    let o2 = credits::credit(&db.pool, cred("credit-replay-1"))
        .await
        .unwrap();
    match (&o1, &o2) {
        (
            CreditOutcome::Applied {
                movement_id: m1,
                balance_created: b1,
                fee_treatment: f1,
            },
            CreditOutcome::Applied {
                movement_id: m2,
                balance_created: b2,
                fee_treatment: f2,
            },
        ) => {
            assert_eq!(m1, m2, "the credit applied exactly once");
            assert_eq!(b1, b2);
            assert_eq!(f1, f2, "the disclosed fee treatment is stable");
        }
        other => panic!("expected Applied, got {other:?}"),
    }

    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements WHERE account_id = $1",
            a
        )
        .await,
        1
    );
}

// ---------------------------------------------------------------------------
// A replayed credit on a frozen account suspends once — the suspense entry
// is not duplicated by the replay.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_replayed_credit_on_a_frozen_account_suspends_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let a = open_acct(&db, "CURRENT").await;
    sqlx::query("UPDATE accounts SET status = 'frozen' WHERE id = $1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    let cred = |key: &str| CreditRequest {
        account_id: a,
        money: gbp("200.00"),
        channel: "inbound-message".into(),
        counterparty: None,
        value_date: date("2026-02-01"),
        booking_date: date("2026-02-01"),
        reference: None,
        idempotency_key: key.into(),
        actor: "message-router".into(),
    };

    let o1 = credits::credit(&db.pool, cred("credit-susp-1"))
        .await
        .unwrap();
    let o2 = credits::credit(&db.pool, cred("credit-susp-1"))
        .await
        .unwrap();
    match (&o1, &o2) {
        (
            CreditOutcome::Suspended {
                suspense_id: s1,
                reason: r1,
            },
            CreditOutcome::Suspended {
                suspense_id: s2,
                reason: r2,
            },
        ) => {
            assert_eq!(s1, s2, "the suspense entry exists exactly once");
            assert_eq!(r1, r2, "the stated reason is stable");
        }
        other => panic!("expected Suspended, got {other:?}"),
    }

    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM suspense WHERE account_id = $1",
            a
        )
        .await,
        1
    );
}

// ---------------------------------------------------------------------------
// A replayed conversion executes once — the legs exist once, the quote is
// executed once, and the replay returns the stored outcome.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_replayed_conversion_executes_once() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP", "EUR"]).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    sqlx::query("INSERT INTO fx_rates (from_ccy, to_ccy, rate) VALUES ('GBP', 'EUR', 1.16)")
        .execute(&db.pool)
        .await
        .unwrap();

    let quote = conversion::quote_conversion(
        &db.pool,
        QuoteRequest {
            account_id: a,
            from_currency: Currency::Gbp,
            to_currency: Currency::Eur,
            amount_from: d("100.00"),
            ttl_seconds: 3600,
            spread: Decimal::ZERO,
            actor: "customer-app".into(),
        },
    )
    .await
    .unwrap();

    let ex = || ExecuteRequest {
        quote_id: quote.id,
        idempotency_key: "conv-replay-1".into(),
        actor: "customer-app".into(),
    };

    let r1 = conversion::execute_conversion(&db.pool, ex())
        .await
        .unwrap();
    assert!(!r1.duplicated);
    let r2 = conversion::execute_conversion(&db.pool, ex())
        .await
        .unwrap();
    assert!(r2.duplicated, "the replay must be recognised");
    assert_eq!(r2.debit_movement_id, r1.debit_movement_id);
    assert_eq!(r2.credit_movement_id, r1.credit_movement_id);
    assert_eq!(r2.amount_from, r1.amount_from);
    assert_eq!(r2.amount_to, r1.amount_to);

    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND direction = 'debit' AND channel = 'conversion'",
            a
        )
        .await,
        1,
        "the conversion moved money exactly once"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM fx_quotes WHERE id = $1")
        .bind(quote.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "executed");
}

// ---------------------------------------------------------------------------
// TR-14: the idempotency rail is tenant-scoped — the same key under two
// tenants is two commands, not a collision.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn the_same_key_under_two_tenants_is_two_commands() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO tenants (tenant_key, name, actor) VALUES ('acme', 'Acme Bank', 'test')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_tenant_product(&db, "acme", "ACME-CURRENT", &["GBP"]).await;
    let platform_acct = open_acct(&db, "CURRENT").await;
    let acme_acct = accounts::open_account_in_tenant(
        &db.pool,
        "acme",
        OpenAccountRequest {
            product_code: "ACME-CURRENT".into(),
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
    .id;

    let dep = |acct: Uuid| DepositRequest {
        account_id: acct,
        money: gbp("100.00"),
        channel: "branch-cash".into(),
        counterparty: None,
        value_date: date("2026-02-01"),
        booking_date: date("2026-02-01"),
        source_of_funds: None,
        idempotency_key: "shared-key".into(),
        actor: "teller".into(),
    };

    let m1 = deposits::deposit(&db.pool, dep(platform_acct))
        .await
        .unwrap();
    let m2 = deposits::deposit(&db.pool, dep(acme_acct)).await.unwrap();
    assert_ne!(
        m1.id, m2.id,
        "the same key under two tenants is two commands"
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND channel = 'branch-cash'",
            platform_acct
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM movements \
             WHERE account_id = $1 AND channel = 'branch-cash'",
            acme_acct
        )
        .await,
        1
    );
}

// ---------------------------------------------------------------------------
// TR-21: an interrupted batch resumes — the pending item goes out under its
// deterministic per-item key, the rejected item stays rejected, the batch
// closes, and the completed outcome replays from then on.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn an_interrupted_batch_resumes_its_pending_items() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    seed_payment_config(&db).await;
    let a = open_acct(&db, "CURRENT").await;
    fund(&db, a, Currency::Gbp, "1000.00").await;
    let b = beneficiary(&db, a).await;

    // Stage an interrupted batch: the key was claimed, the batch was
    // created, item 0 was rejected by the scheme — and the process died
    // before item 1 ever went out.
    let batch_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO operations (tenant_key, idempotency_key, kind, result) \
         VALUES ('platform', 'resume-1', 'payment_batch', \
                 jsonb_build_object('status', 'in_progress', 'batch_id', $1::text))",
    )
    .bind(batch_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_batches (id, account_id, currency, status, item_count, created_by) \
         VALUES ($1, $2, 'GBP', 'open', 2, 'ops-1')",
    )
    .bind(batch_id)
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_batch_items \
         (id, batch_id, seq, beneficiary_id, amount, reference, outcome, rejection_reason) \
         VALUES ($1, $2, 0, $3, '100.00', NULL, 'rejected', 'scheme refused')",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(b)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payment_batch_items (id, batch_id, seq, beneficiary_id, amount, outcome) \
         VALUES ($1, $2, 1, $3, '200.00', 'pending')",
    )
    .bind(Uuid::now_v7())
    .bind(batch_id)
    .bind(b)
    .execute(&db.pool)
    .await
    .unwrap();

    let req = || SubmitBatchRequest {
        account_id: a,
        currency: "GBP".into(),
        idempotency_key: "resume-1".into(),
        items: vec![
            BatchItemRequest {
                beneficiary_id: b,
                amount: d("100.00"),
                reference: None,
            },
            BatchItemRequest {
                beneficiary_id: b,
                amount: d("200.00"),
                reference: None,
            },
        ],
        actor: "corporate-app".into(),
    };

    let result = batches::submit_batch(&db.pool, req()).await.unwrap();
    assert!(
        !result.duplicated,
        "the resume did the submission work itself"
    );
    assert_eq!(result.item_count, 2);
    assert_eq!(result.submitted_count, 1);
    assert_eq!(result.rejected_count, 1);
    assert_eq!(result.total_amount, d("200.00"));
    assert!(result.items[1].submitted);
    assert!(result.items[1].payment_id.is_some());
    assert!(!result.items[0].submitted);
    assert_eq!(result.items[0].reason.as_deref(), Some("scheme refused"));

    // The batch is closed and the key now carries the completed outcome.
    let status: String = sqlx::query_scalar("SELECT status FROM payment_batches WHERE id = $1")
        .bind(batch_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "closed");
    let op_status: String = sqlx::query_scalar(
        "SELECT result->>'status' FROM operations \
         WHERE tenant_key = 'platform' AND idempotency_key = 'resume-1'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(op_status, "complete");

    // Only the pending item ever went out.
    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM payments WHERE account_id = $1",
            a
        )
        .await,
        1
    );

    // A third call replays the stored outcome — nothing re-runs.
    let replay = batches::submit_batch(&db.pool, req()).await.unwrap();
    assert!(replay.duplicated);
    assert_eq!(replay.submitted_count, 1);
    assert_eq!(replay.rejected_count, 1);
    assert_eq!(
        count(
            &db,
            "SELECT count(*)::bigint FROM payments WHERE account_id = $1",
            a
        )
        .await,
        1
    );
}
