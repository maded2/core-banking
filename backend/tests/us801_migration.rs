//! Acceptance tests for US-801 — My book arrives from an unknown source
//! and just works.
//!
//! Story criteria (user-stories.md):
//!  * Receiving a book is repeatable, per tenant, at any time (FR-1101).
//!  * Each currency balance is carried separately; accrued-to-date is an
//!    opening figure; pre-migration accrual is never recomputed under
//!    the new convention (FR-1102).
//!  * Where the source lacks per-currency accrued interest, the opening
//!    figure is declared and disclosed, or zero (FR-1114; A-15).
//!  * The account/balance/movement model is independent of any source
//!    system (FR-1110, DR-08).
//!
//! Definition of done: migrated data is isolated per tenant, including
//! history, statements and recovery (FR-1109). Skeleton boundary: the
//! tenant dimension is carried on every batch and every query is
//! tenant-scoped here; platform-level isolation guarantees land with
//! US-901 (Epic 9).
//!
//! Defined mechanics (documented):
//!  * A book is received as a staged batch (tenant, source, cutover
//!    date, mapping version) and committed once — committing is the
//!    moment accounts and opening movements come into being.
//!  * Opening balances are opening movements in the ledger's own model
//!    (channel 'migration-opening', the cutover date, the source's
//!    labels in the reference) — the model never bends to the source
//!    (FR-1110, DR-08), and imported dates stay exact (FR-1105).
//!  * The declared accrued-to-date is an opening figure carried by the
//!    batch and disclosed with the seam (FR-1108); the interest engine
//!    reports it without recomputing it (FR-1102). No declaration means
//!    zero (FR-1114, A-15). A declared figure without its disclosure is
//!    refused.
//!  * Currency not offered by the mapped product fails the stage — no
//!    default currency, no implicit zero (FR-1112's rule, from here).

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::Currency;
use corebank_backend::service::interest;
use corebank_backend::service::migration::{self, ReceiveBookRequest, StageOpeningRequest};
use corebank_backend::service::statements::{self, StatementRequest};
use corebank_backend::service::tenancy;
use rust_decimal::Decimal;
use sqlx::Row;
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

async fn seed_tenant_product(db: &TestDb, tenant: &str, code: &str, currencies: &[&str]) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, true, $4, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn receive(db: &TestDb, tenant: &str, source: &str, cutover: &str, mapping: &str) -> Uuid {
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: tenant.into(),
            source_name: source.into(),
            cutover_date: date(cutover),
            mapping_version: mapping.into(),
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

#[allow(clippy::too_many_arguments)]
async fn stage(
    db: &TestDb,
    batch: Uuid,
    source_acct: &str,
    product: &str,
    owner: Uuid,
    ccy: &str,
    balance: &str,
    accrued: Option<&str>,
    disclosure: Option<&str>,
) -> Result<(), Error> {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source_acct.into(),
            product_code: product.into(),
            legal_owner: owner,
            currency: ccy.into(),
            opening_balance: d(balance),
            opening_accrued: accrued.map(d),
            accrued_disclosure: disclosure.map(|t| t.into()),
        },
    )
    .await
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

async fn committed_account(db: &TestDb, batch: Uuid, source_acct: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT account_id FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND account_id IS NOT NULL \
         LIMIT 1",
    )
    .bind(batch)
    .bind(source_acct)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-1101/FR-1102: the book arrives, the balances carry over separately,
// the accrued-to-date is an opening figure — and the statements show it
// as issued (FR-1105/FR-1108).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_book_arrives_and_just_works() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR", "USD"]).await;
    let x = Uuid::now_v7();
    let batch = receive(&db, "platform", "legacy-bank", "2026-03-01", "v1").await;

    stage(
        &db,
        batch,
        "SRC-1",
        "SAVINGS",
        x,
        "GBP",
        "1000.50",
        Some("2.25"),
        Some("source-stated simple monthly accrual"),
    )
    .await
    .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.accounts_created, 1);
    assert_eq!(result.openings_committed, 1);

    let account = committed_account(&db, batch, "SRC-1").await;
    let status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "open");

    // FR-1102: the balance carried, separately and exactly.
    assert_eq!(booked_ccy(&db, account, Currency::Gbp).await, d("1000.50"));

    // FR-1102: the accrued-to-date is an opening figure — reported, not
    // recomputed under the new convention.
    let at_cutover =
        interest::accrued_interest(&db.pool, account, Currency::Gbp, date("2026-03-01"))
            .await
            .unwrap();
    assert_eq!(at_cutover, d("2.25"));
    let before = interest::accrued_interest(&db.pool, account, Currency::Gbp, date("2026-02-28"))
        .await
        .unwrap();
    assert_eq!(before, Decimal::ZERO, "the figure exists from the seam");

    // FR-1105/FR-1108: the opening movement is the ledger's own model,
    // on the exact imported date, with the source's labels.
    let st = statements::statement(
        &db.pool,
        StatementRequest {
            account_id: account,
            currency: Currency::Gbp,
            from: date("2026-03-01"),
            to: date("2026-03-01"),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.lines.len(), 1);
    let row = sqlx::query(
        "SELECT channel, value_date, initiated_by, amount, reason FROM movements WHERE id = $1",
    )
    .bind(st.lines[0].movement.id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        row.try_get::<String, _>("channel").unwrap(),
        "migration-opening"
    );
    assert_eq!(
        row.try_get::<NaiveDate, _>("value_date").unwrap(),
        date("2026-03-01")
    );
    assert_eq!(
        row.try_get::<Option<String>, _>("initiated_by")
            .unwrap()
            .as_deref(),
        Some("migration-lead")
    );
    assert_eq!(row.try_get::<Decimal, _>("amount").unwrap(), d("1000.50"));
}

// ---------------------------------------------------------------------------
// FR-1102: each currency balance is carried separately — one source
// account, three currencies, no netting and no conversion.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn each_currency_is_carried_separately() {
    let db = TestDb::new().await;
    seed_product(&db, "MULTI", &["GBP", "EUR", "USD"]).await;
    let x = Uuid::now_v7();
    let batch = receive(&db, "platform", "legacy-bank", "2026-03-01", "v1").await;

    stage(
        &db, batch, "SRC-1", "MULTI", x, "GBP", "1000.00", None, None,
    )
    .await
    .unwrap();
    stage(&db, batch, "SRC-1", "MULTI", x, "EUR", "500.00", None, None)
        .await
        .unwrap();
    stage(&db, batch, "SRC-1", "MULTI", x, "USD", "100.00", None, None)
        .await
        .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(
        result.accounts_created, 1,
        "one source account is one account"
    );
    assert_eq!(result.openings_committed, 3);

    let account = committed_account(&db, batch, "SRC-1").await;
    assert_eq!(booked_ccy(&db, account, Currency::Gbp).await, d("1000.00"));
    assert_eq!(booked_ccy(&db, account, Currency::Eur).await, d("500.00"));
    assert_eq!(booked_ccy(&db, account, Currency::Usd).await, d("100.00"));
}

// ---------------------------------------------------------------------------
// FR-1114/A-15: where the source lacks accrued interest, the opening
// figure is declared and disclosed, or zero. A declaration without its
// disclosure is refused (FR-1108).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn opening_accrual_declared_or_zero() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR", "USD"]).await;
    let x = Uuid::now_v7();
    let batch = receive(&db, "platform", "legacy-bank", "2026-03-01", "v1").await;

    // Declared but not disclosed: refused.
    let err = stage(
        &db,
        batch,
        "SRC-D",
        "SAVINGS",
        x,
        "GBP",
        "100.00",
        Some("3.00"),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("disclos"),
        "the missing disclosure is named: {err}"
    );

    // Declared and disclosed: carried.
    stage(
        &db,
        batch,
        "SRC-D",
        "SAVINGS",
        x,
        "GBP",
        "100.00",
        Some("2.25"),
        Some("source-stated monthly simple"),
    )
    .await
    .unwrap();
    // No declaration: zero, and that is fine (A-15).
    stage(
        &db, batch, "SRC-Z", "SAVINGS", x, "GBP", "50.00", None, None,
    )
    .await
    .unwrap();

    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let declared = committed_account(&db, batch, "SRC-D").await;
    let zeroed = committed_account(&db, batch, "SRC-Z").await;
    assert_eq!(
        interest::accrued_interest(&db.pool, declared, Currency::Gbp, date("2026-03-01"))
            .await
            .unwrap(),
        d("2.25")
    );
    assert_eq!(
        interest::accrued_interest(&db.pool, zeroed, Currency::Gbp, date("2026-03-01"))
            .await
            .unwrap(),
        Decimal::ZERO
    );
    // FR-1108: the disclosure is stored with the opening.
    let text: String = sqlx::query_scalar(
        "SELECT accrued_disclosure FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = 'SRC-D'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(text, "source-stated monthly simple");
}

// ---------------------------------------------------------------------------
// FR-1101 + FR-1109 (DoD): receiving is repeatable per tenant at any
// time, and each tenant's data stands on its own. (Platform-level
// isolation lands with US-901; here every batch carries its tenant and
// every query is tenant-scoped.)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn repeatable_per_tenant_and_isolated() {
    let db = TestDb::new().await;
    tenancy::register_tenant(&db.pool, "tenant-a", "Tenant A", "ops")
        .await
        .unwrap();
    tenancy::register_tenant(&db.pool, "tenant-b", "Tenant B", "ops")
        .await
        .unwrap();
    seed_tenant_product(&db, "tenant-a", "SAVINGS", &["GBP", "EUR", "USD"]).await;
    seed_tenant_product(&db, "tenant-b", "SAVINGS", &["GBP", "EUR", "USD"]).await;
    let x = Uuid::now_v7();
    let y = Uuid::now_v7();

    // tenant-a: two books, at different times — repeatable.
    let a1 = receive(&db, "tenant-a", "legacy-one", "2026-03-01", "v1").await;
    stage(&db, a1, "SRC-A1", "SAVINGS", x, "GBP", "100.00", None, None)
        .await
        .unwrap();
    migration::commit_batch(&db.pool, a1, "migration-lead")
        .await
        .unwrap();

    let a2 = receive(&db, "tenant-a", "legacy-two", "2026-06-01", "v2").await;
    stage(&db, a2, "SRC-A2", "SAVINGS", x, "GBP", "200.00", None, None)
        .await
        .unwrap();
    migration::commit_batch(&db.pool, a2, "migration-lead")
        .await
        .unwrap();

    // tenant-b: its own book.
    let b1 = receive(&db, "tenant-b", "other-bank", "2026-04-01", "v1").await;
    stage(&db, b1, "SRC-B1", "SAVINGS", y, "EUR", "300.00", None, None)
        .await
        .unwrap();
    migration::commit_batch(&db.pool, b1, "migration-lead")
        .await
        .unwrap();

    // The batch views are tenant-scoped and carry their provenance.
    let ta = migration::list_batches(&db.pool, "tenant-a").await.unwrap();
    assert_eq!(ta.len(), 2);
    assert!(ta.iter().all(|b| b.tenant == "tenant-a"));
    assert!(ta.iter().all(|b| b.status == "committed"));
    assert!(
        ta.iter()
            .any(|b| b.source_name == "legacy-one" && b.mapping_version == "v1")
    );
    let tb = migration::list_batches(&db.pool, "tenant-b").await.unwrap();
    assert_eq!(tb.len(), 1);
    assert_eq!(tb[0].cutover_date, date("2026-04-01"));

    // Each book's money stands on its own accounts.
    let acc_a1 = committed_account(&db, a1, "SRC-A1").await;
    let acc_a2 = committed_account(&db, a2, "SRC-A2").await;
    let acc_b1 = committed_account(&db, b1, "SRC-B1").await;
    assert_eq!(booked_ccy(&db, acc_a1, Currency::Gbp).await, d("100.00"));
    assert_eq!(booked_ccy(&db, acc_a2, Currency::Gbp).await, d("200.00"));
    assert_eq!(booked_ccy(&db, acc_b1, Currency::Eur).await, d("300.00"));
    assert_ne!(acc_a1, acc_b1);
}

// ---------------------------------------------------------------------------
// The commit rules and the FR-1112 failure behaviour: committing is
// once, staging is only while staged, and an unmapped field fails — no
// default currency, no implicit zero.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn commit_rules_and_validation() {
    let db = TestDb::new().await;
    seed_product(&db, "SAVINGS", &["GBP", "EUR", "USD"]).await;
    let x = Uuid::now_v7();

    // An empty tenant is refused at reception.
    assert!(
        migration::receive_book(
            &db.pool,
            ReceiveBookRequest {
                tenant: "  ".into(),
                source_name: "legacy".into(),
                cutover_date: date("2026-03-01"),
                mapping_version: "v1".into(),
                actor: "migration-lead".into(),
            },
        )
        .await
        .is_err()
    );

    let batch = receive(&db, "platform", "legacy", "2026-03-01", "v1").await;

    // An unknown product fails the stage.
    assert!(
        stage(&db, batch, "SRC-1", "NOPE", x, "GBP", "10.00", None, None)
            .await
            .is_err()
    );
    // A currency the mapped product does not offer fails — never defaulted.
    let err = stage(
        &db, batch, "SRC-1", "SAVINGS", x, "CHF", "10.00", None, None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").to_lowercase().contains("offer")
            || format!("{err}").to_lowercase().contains("chf"),
        "names the unoffered currency: {err}"
    );
    // The same source account in two currencies is fine; the same
    // currency twice is not.
    stage(
        &db, batch, "SRC-1", "SAVINGS", x, "GBP", "10.00", None, None,
    )
    .await
    .unwrap();
    assert!(
        stage(
            &db, batch, "SRC-1", "SAVINGS", x, "GBP", "99.00", None, None
        )
        .await
        .is_err()
    );
    // One source account, one product and owner — a split mapping fails.
    let y = Uuid::now_v7();
    assert!(
        stage(
            &db, batch, "SRC-1", "SAVINGS", y, "EUR", "10.00", None, None
        )
        .await
        .is_err()
    );

    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    // Committing is once.
    assert!(
        migration::commit_batch(&db.pool, batch, "migration-lead")
            .await
            .is_err()
    );
    // Staging is only while staged.
    assert!(
        stage(
            &db, batch, "SRC-2", "SAVINGS", x, "GBP", "10.00", None, None
        )
        .await
        .is_err()
    );

    // An empty book does not commit.
    let empty = receive(&db, "platform", "legacy-empty", "2026-03-01", "v1").await;
    assert!(
        migration::commit_batch(&db.pool, empty, "migration-lead")
            .await
            .is_err()
    );
}
