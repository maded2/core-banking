//! WS 2.5 item 1 — the atomic cut-over commit (TR-14).
//!
//! commit_batch is one transaction or it is nothing: a mid-book failure
//! (here, the product a second source account needs is withdrawn between
//! staging and cut-over) must roll back every account, movement and
//! linkage — and the book stays staged, correctable and retryable. A
//! refused commit must never leave a partial book that a retry would
//! duplicate.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use rust_decimal::Decimal;
use uuid::Uuid;

use corebank_backend::service::migration::{
    self, OpenItemKind, ReceiveBookRequest, StageOpenItemRequest, StageOpeningRequest,
};
use corebank_backend::service::tenancy;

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

async fn receive(db: &TestDb, tenant: &str, source: &str, cutover: &str) -> Uuid {
    migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: tenant.into(),
            source_name: source.into(),
            cutover_date: date(cutover),
            mapping_version: "v1".into(),
            actor: "migration-lead".into(),
        },
    )
    .await
    .unwrap()
}

async fn stage_opening(
    db: &TestDb,
    batch: Uuid,
    source: &str,
    product: &str,
    owner: Uuid,
    ccy: &str,
    balance: &str,
) {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source.into(),
            product_code: product.into(),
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

async fn stage_item(
    db: &TestDb,
    batch: Uuid,
    kind: OpenItemKind,
    source: &str,
    payload: serde_json::Value,
) {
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
    .unwrap();
}

async fn owner_rows(db: &TestDb, owner: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*)::bigint FROM account_owners WHERE party_id = $1")
        .bind(owner)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// TR-14: the refusal moves nothing — and the corrected book commits clean.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_mid_book_refusal_rolls_the_whole_book_back() {
    let db = TestDb::new().await;
    seed_product(&db, "KEEPER", &["GBP"]).await;
    seed_product(&db, "DOOMED", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "platform", "Legacy Bank", "2026-01-31").await;
    stage_opening(&db, batch, "src-1", "KEEPER", owner, "GBP", "1000.00").await;
    stage_opening(&db, batch, "src-2", "DOOMED", owner, "GBP", "500.00").await;
    stage_item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "src-1",
        serde_json::json!({
            "source_beneficiary_id": "sb-1",
            "name": "Acme Supplies Ltd",
            "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "12345678"},
        }),
    )
    .await;
    stage_item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "src-1",
        serde_json::json!({
            "schedule_kind": "payment",
            "beneficiary_ref": "sb-1",
            "currency": "GBP",
            "amount": "50.00",
            "frequency": "monthly",
            "next_run_date": "2026-02-15",
        }),
    )
    .await;
    // A-14: the book carries no control totals — the declared exception
    // bounds the reconciliation so the commit reaches the book's body.
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();

    // The product the second source needs is withdrawn between staging and
    // cut-over: the commit must fail mid-book.
    sqlx::query("DELETE FROM products WHERE code = 'DOOMED'")
        .execute(&db.pool)
        .await
        .unwrap();

    let err = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("no product"),
        "the refusal names the gap: {err}"
    );

    // Nothing survives the refusal — the book is whole or nothing is.
    assert_eq!(owner_rows(&db, owner).await, 0, "no account survives");
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM migration_openings \
         WHERE batch_id = $1 AND account_id IS NOT NULL",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 0, "no opening is linked to an account");
    let openings: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements WHERE channel = 'migration-opening'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(openings, 0, "no opening movement survives");
    let status: String = sqlx::query_scalar("SELECT status FROM migration_batches WHERE id = $1")
        .bind(batch)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "staged", "the book stays staged — retryable");

    // Restore the product and commit clean: the whole book, exactly once.
    // A partial residue would duplicate the first group's account here.
    seed_product(&db, "DOOMED", &["GBP"]).await;
    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.accounts_created, 2);
    assert_eq!(result.openings_committed, 2);
    assert_eq!(result.open_items_committed, 2);
    assert_eq!(
        owner_rows(&db, owner).await,
        2,
        "the retry created exactly two accounts"
    );
}
async fn seed_tenant_product(
    db: &TestDb,
    tenant: &str,
    code: &str,
    currencies: &[&str],
    pays_interest: bool,
) {
    let eligible: Vec<String> = currencies.iter().map(|s| s.to_string()).collect();
    sqlx::query(
        "INSERT INTO products (id, tenant_key, code, name, pays_interest, \
         eligible_currencies, fee_schedule, min_balance) \
         VALUES ($1, $2, $3, $3, $4, $5, '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(code)
    .bind(pays_interest)
    .bind(&eligible)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn committed_account(db: &TestDb, batch: Uuid, source: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT account_id FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND account_id IS NOT NULL \
         LIMIT 1",
    )
    .bind(batch)
    .bind(source)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// FR-1109: a book is the batch tenant's — the product resolves within that
// tenant, and the account opens under the tenant's own terms. A same-coded
// platform product is a decoy, never the basis.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_tenant_book_opens_under_its_own_product_and_terms() {
    let db = TestDb::new().await;
    tenancy::register_tenant(&db.pool, "alpha", "Alpha Bank", "ops")
        .await
        .unwrap();
    // The decoy: the same product code in platform, on different terms.
    seed_product(&db, "TENANT_CUR", &["GBP"]).await;
    seed_tenant_product(&db, "alpha", "TENANT_CUR", &["GBP"], false).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "alpha", "Legacy Alpha", "2026-01-31").await;
    stage_opening(&db, batch, "src-1", "TENANT_CUR", owner, "GBP", "1000.00").await;
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();

    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let account_id = committed_account(&db, batch, "src-1").await;
    let snapshot: serde_json::Value =
        sqlx::query_scalar("SELECT terms_snapshot FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        snapshot["tenant_key"].as_str(),
        Some("alpha"),
        "the account opened under the batch's tenant, not the platform decoy"
    );
    assert_eq!(
        snapshot["pays_interest"].as_bool(),
        Some(false),
        "the tenant's own product terms govern"
    );
}

// ---------------------------------------------------------------------------
// FR-1109: staging resolves the product within the batch tenant — a product
// another tenant carries is not offered here, and the book says so.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn staging_refuses_products_the_batch_tenant_does_not_offer() {
    let db = TestDb::new().await;
    tenancy::register_tenant(&db.pool, "beta", "Beta Bank", "ops")
        .await
        .unwrap();
    seed_product(&db, "PLATFORM_ONLY", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "beta", "Legacy Beta", "2026-01-31").await;

    let err = migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "src-1".into(),
            product_code: "PLATFORM_ONLY".into(),
            legal_owner: owner,
            currency: "GBP".into(),
            opening_balance: d("100.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("tenant"),
        "the refusal names the scoping: {err}"
    );
}

// ---------------------------------------------------------------------------
// DR-14 (WS 2.5 item 3): a zero opening carries no movement — the balance
// row opened at account opening IS the zero, matching open_account.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn zero_opening_carries_the_balance_row_and_no_movement() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "platform", "Legacy Bank", "2026-01-31").await;
    stage_opening(&db, batch, "src-1", "CURRENT", owner, "GBP", "0.00").await;
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(
        result.openings_committed, 1,
        "the zero opening is still committed"
    );
    let account_id = committed_account(&db, batch, "src-1").await;
    let movements: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM movements \
         WHERE account_id = $1 AND channel = 'migration-opening'",
    )
    .bind(account_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(movements, 0, "a zero opening creates no movement");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM balances \
         WHERE account_id = $1 AND currency = 'GBP'",
    )
    .bind(account_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "the balance row stands, as at any opening");
}

// ---------------------------------------------------------------------------
// DR-14 (WS 2.5 item 3): a negative opening is representable — a debit of
// the absolute figure, so the debt stays on the ledger's own terms.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn negative_opening_is_a_debit_of_the_absolute_figure() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "platform", "Legacy Bank", "2026-01-31").await;
    stage_opening(&db, batch, "src-1", "CURRENT", owner, "GBP", "-100.00").await;
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();

    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    let account_id = committed_account(&db, batch, "src-1").await;
    let (direction, amount): (String, Decimal) = sqlx::query_as(
        "SELECT direction, amount FROM movements \
         WHERE account_id = $1 AND channel = 'migration-opening'",
    )
    .bind(account_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(direction, "debit", "DR-14: a negative opening is a debit");
    assert_eq!(amount, d("100.00"), "the absolute figure");
    let booked: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(CASE WHEN direction = 'credit' THEN amount \
         ELSE -amount END), 0) \
         FROM movements WHERE account_id = $1 AND currency = 'GBP' \
           AND status NOT IN ('failed', 'cancelled')",
    )
    .bind(account_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        booked,
        d("-100.00"),
        "the negative balance is representable"
    );
}

// ---------------------------------------------------------------------------
// FR-1112 (WS 2.5 item 4): beneficiary references are scoped per source
// account — two sources may carry the same source-side id, and a schedule
// resolves against its own source's beneficiary, never another's.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn beneficiary_references_never_cross_source_accounts() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let batch = receive(&db, "platform", "Legacy Bank", "2026-01-31").await;
    stage_opening(
        &db,
        batch,
        "src-A",
        "CURRENT",
        Uuid::now_v7(),
        "GBP",
        "500.00",
    )
    .await;
    stage_opening(
        &db,
        batch,
        "src-B",
        "CURRENT",
        Uuid::now_v7(),
        "GBP",
        "500.00",
    )
    .await;
    // Both sources carry the SAME source-side beneficiary id — legal on the
    // source system, and the book must keep them apart.
    stage_item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "src-A",
        serde_json::json!({
            "source_beneficiary_id": "sb-1",
            "name": "A Supplies Ltd",
            "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "11111111"},
        }),
    )
    .await;
    stage_item(
        &db,
        batch,
        OpenItemKind::Beneficiary,
        "src-B",
        serde_json::json!({
            "source_beneficiary_id": "sb-1",
            "name": "B Supplies Ltd",
            "currency": "GBP",
            "scheme_details": {"sort_code": "40-01-20", "account": "22222222"},
        }),
    )
    .await;
    stage_item(
        &db,
        batch,
        OpenItemKind::Schedule,
        "src-A",
        serde_json::json!({
            "schedule_kind": "payment",
            "beneficiary_ref": "sb-1",
            "currency": "GBP",
            "amount": "50.00",
            "frequency": "monthly",
            "next_run_date": "2026-02-15",
        }),
    )
    .await;
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();

    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let acct_a = committed_account(&db, batch, "src-A").await;
    let acct_b = committed_account(&db, batch, "src-B").await;
    assert_ne!(acct_a, acct_b);
    let ben_account: Uuid = sqlx::query_scalar(
        "SELECT b.account_id FROM payment_schedules s \
         JOIN beneficiaries b ON b.id = s.beneficiary_id \
         WHERE s.account_id = $1",
    )
    .bind(acct_a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        ben_account, acct_a,
        "the schedule resolved its own source's beneficiary"
    );
}

// ---------------------------------------------------------------------------
// FR-1111 (WS 2.5 item 5): parity or an explicit A-14 exception scopes the
// cut-over — a book carrying neither is refused before anything moves, and
// the declaration opens the way.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn commit_requires_parity_or_an_exception() {
    let db = TestDb::new().await;
    seed_product(&db, "CURRENT", &["GBP"]).await;
    let owner = Uuid::now_v7();
    let batch = receive(&db, "platform", "Legacy Bank", "2026-01-31").await;
    stage_opening(&db, batch, "src-1", "CURRENT", owner, "GBP", "100.00").await;

    // No control totals, no declared exception: the cut-over is refused.
    let err = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.to_lowercase().contains("control totals"),
        "the refusal is actionable: {err}"
    );
    assert_eq!(owner_rows(&db, owner).await, 0, "the refusal moved nothing");

    // The A-14 declaration scopes the parity gate — and the book commits.
    migration::declare_migration_exception(
        &db.pool,
        batch,
        "control_totals",
        "the source supplied no control totals",
        "migration-lead",
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
}
