//! Acceptance tests for US-803 — History and documents carry over as
//! issued.
//!
//! Story criteria (user-stories.md):
//!  * Migration carries history to a stated depth, including documents
//!    as issued, not only transactions (FR-1104).
//!  * Retention and retrievability obligations extend to migrated
//!    documents (FR-907).
//!  * The seam is disclosed: what the opening balance includes and how
//!    pre-migration interest was calculated (FR-1108).
//!
//! Definition of done: assumption A-14 — sources can supply per-currency
//! balances and control totals; if a source cannot, that tenant's
//! migration is bounded accordingly (declared exception), not silently
//! absorbed. The control-total reconciliation and the declared-exception
//! machinery are US-804's; this story carries the history, the documents
//! and the seam.
//!
//! Defined mechanics (documented):
//!  * Imported history is carried as issued records — exact dates,
//!    amounts, statuses and references — bound to the mapped account
//!    and retrievable through the history surface. The new ledger's
//!    movements carry the balances forward (FR-1110 model
//!    independence); re-presenting legacy transactions inside the new
//!    ledger's statements is a product decision beyond this story — the
//!    seam disclosure tells the customer exactly where the seam is.
//!  * Documents carry as issued: type, title, issued date, content.
//!    Both history and documents are append-only — issued records are
//!    never edited (FR-907 retention: they are never purged here).
//!  * The seam disclosure is generated at commit, retained as a
//!    document, and states: the cutover, what the opening balances
//!    include, how pre-migration interest was calculated (the source's
//!    disclosure, or zero under FR-1114/A-15), and the history depth.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use corebank_backend::error::Error;
use corebank_backend::money::Currency;
use corebank_backend::service::migration::{
    self, ReceiveBookRequest, StageDocumentRequest, StageHistoryRequest, StageOpeningRequest,
};
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

async fn seed_product(db: &TestDb) {
    sqlx::query(
        "INSERT INTO products (id, code, name, pays_interest, eligible_currencies, \
         fee_schedule, min_balance) \
         VALUES ($1, 'SAVINGS', 'SAVINGS', true, ARRAY['GBP','EUR','USD'], '{}', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn book(db: &TestDb, source: &str, cutover: &str, mapping: &str) -> Uuid {
    let batch = migration::receive_book(
        &db.pool,
        ReceiveBookRequest {
            tenant: "platform".into(),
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

async fn opening(db: &TestDb, batch: Uuid, source: &str, ccy: &str, balance: &str) {
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: source.into(),
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            currency: ccy.into(),
            opening_balance: d(balance),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
}

async fn history(
    db: &TestDb,
    batch: Uuid,
    source: &str,
    direction: &str,
    amount: &str,
    value_date: &str,
    status: Option<&str>,
) -> Result<(), Error> {
    migration::stage_history(
        &db.pool,
        StageHistoryRequest {
            batch_id: batch,
            source_account_id: source.into(),
            currency: "GBP".into(),
            direction: direction.into(),
            amount: d(amount),
            value_date: date(value_date),
            booking_date: None,
            status: status.map(str::to_string),
            channel: Some("fps".into()),
            counterparty: Some("Alice".into()),
            reference: None,
            reason: None,
        },
    )
    .await
}

async fn account_of(db: &TestDb, batch: Uuid, source: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT account_id FROM migration_openings \
         WHERE batch_id = $1 AND source_account_id = $2 AND account_id IS NOT NULL LIMIT 1",
    )
    .bind(batch)
    .bind(source)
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

// ---------------------------------------------------------------------------
// FR-1104: history carries over as issued — exact dates, amounts,
// statuses and references — to a stated depth, and stays retrievable.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn history_carries_as_issued_to_a_stated_depth() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "legacy-bank", "2026-03-01", "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00").await;

    migration::stage_history(
        &db.pool,
        StageHistoryRequest {
            batch_id: batch,
            source_account_id: "SRC-1".into(),
            currency: "GBP".into(),
            direction: "credit".into(),
            amount: d("100.00"),
            value_date: date("2025-12-01"),
            booking_date: Some(date("2025-12-01")),
            status: Some("cleared".into()),
            channel: Some("fps".into()),
            counterparty: Some("Alice".into()),
            reference: Some("LEG-1".into()),
            reason: None,
        },
    )
    .await
    .unwrap();
    history(&db, batch, "SRC-1", "debit", "40.00", "2026-01-15", None)
        .await
        .unwrap();
    history(
        &db,
        batch,
        "SRC-1",
        "credit",
        "60.00",
        "2026-02-01",
        Some("cleared"),
    )
    .await
    .unwrap();
    migration::stage_history(
        &db.pool,
        StageHistoryRequest {
            batch_id: batch,
            source_account_id: "SRC-1".into(),
            currency: "GBP".into(),
            direction: "debit".into(),
            amount: d("10.00"),
            value_date: date("2026-02-10"),
            booking_date: None,
            status: Some("failed".into()),
            channel: None,
            counterparty: None,
            reference: None,
            reason: Some("rejected by payee".into()),
        },
    )
    .await
    .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.history_committed, 4);
    let account = account_of(&db, batch, "SRC-1").await;

    // The history is retrievable, exactly as issued.
    let hist = migration::migration_history_for(&db.pool, account)
        .await
        .unwrap();
    assert_eq!(hist.len(), 4);
    assert_eq!(hist[0].value_date, date("2025-12-01"));
    assert_eq!(hist[0].amount, d("100.00"));
    assert_eq!(hist[0].reference.as_deref(), Some("LEG-1"));
    assert_eq!(hist[0].counterparty.as_deref(), Some("Alice"));
    assert_eq!(hist[0].channel.as_deref(), Some("fps"));
    assert_eq!(hist[0].status, "cleared");
    assert_eq!(hist[3].status, "failed");
    assert_eq!(hist[3].reason.as_deref(), Some("rejected by payee"));
    // FR-1105: dates exact, in order.
    assert!(hist.windows(2).all(|w| w[0].value_date <= w[1].value_date));

    // The new ledger's balances carry forward unchanged — the history is
    // carried as records, not re-posted as movements (documented).
    assert_eq!(booked_ccy(&db, account, Currency::Gbp).await, d("1000.00"));

    // Issued records are never edited (FR-907 retention).
    assert!(
        sqlx::query("UPDATE migration_history SET amount = 1")
            .execute(&db.pool)
            .await
            .is_err()
    );

    // The stated depth: the seam reports the carried range and count.
    let disc = migration::seam_disclosure(&db.pool, batch).await.unwrap();
    let depth = &disc["history_depth"];
    assert_eq!(depth["from"], serde_json::json!("2025-12-01"));
    assert_eq!(depth["to"], serde_json::json!("2026-02-10"));
    assert_eq!(depth["count"], serde_json::json!(4));
}

// ---------------------------------------------------------------------------
// FR-1104/FR-907: documents carry as issued — type, title, issued date,
// content — and stay retrievable; the seam disclosure itself is retained.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn documents_carry_as_issued_and_stay_retrievable() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "legacy-bank", "2026-03-01", "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00").await;

    migration::stage_document(
        &db.pool,
        StageDocumentRequest {
            batch_id: batch,
            source_account_id: Some("SRC-1".into()),
            doc_type: "statement".into(),
            title: "January 2026 statement".into(),
            issued_on: Some(date("2026-01-31")),
            content: serde_json::json!({"pages": 2, "closing": "1000.00"}),
        },
    )
    .await
    .unwrap();
    migration::stage_document(
        &db.pool,
        StageDocumentRequest {
            batch_id: batch,
            source_account_id: Some("SRC-1".into()),
            doc_type: "statement".into(),
            title: "February 2026 statement".into(),
            issued_on: Some(date("2026-02-28")),
            content: serde_json::json!({"pages": 2, "closing": "1000.00"}),
        },
    )
    .await
    .unwrap();
    // A batch-level document — no source account.
    migration::stage_document(
        &db.pool,
        StageDocumentRequest {
            batch_id: batch,
            source_account_id: None,
            doc_type: "agreement".into(),
            title: "Account terms".into(),
            issued_on: None,
            content: serde_json::json!({"version": 3}),
        },
    )
    .await
    .unwrap();

    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.documents_committed, 3);
    let account = account_of(&db, batch, "SRC-1").await;

    let docs = migration::documents_for(&db.pool, account).await.unwrap();
    assert_eq!(docs.len(), 2, "the account carries its own documents");
    assert_eq!(docs[0].title, "January 2026 statement");
    assert_eq!(docs[0].issued_on, Some(date("2026-01-31")));
    assert_eq!(docs[0].doc_type, "statement");
    assert_eq!(docs[0].content["closing"], serde_json::json!("1000.00"));
    assert_eq!(docs[1].issued_on, Some(date("2026-02-28")));

    // Issued documents are never edited — and never purged here (FR-907).
    assert!(
        sqlx::query("UPDATE migration_documents SET title = 'x'")
            .execute(&db.pool)
            .await
            .is_err()
    );

    // The seam disclosure is retained with the batch.
    let retained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM migration_documents \
         WHERE batch_id = $1 AND doc_type = 'seam_disclosure'",
    )
    .bind(batch)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(retained, 1);
}

// ---------------------------------------------------------------------------
// FR-1108: the seam is disclosed — what the opening balance includes and
// how pre-migration interest was calculated.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn seam_is_disclosed() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "legacy-bank", "2026-03-01", "v7").await;

    // A declared opening figure, with its disclosure.
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-1".into(),
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            currency: "GBP".into(),
            opening_balance: d("1000.00"),
            opening_accrued: Some(d("2.25")),
            accrued_disclosure: Some("source-stated monthly simple".into()),
        },
    )
    .await
    .unwrap();
    // No declaration: zero (FR-1114, A-15).
    migration::stage_account_opening(
        &db.pool,
        StageOpeningRequest {
            batch_id: batch,
            source_account_id: "SRC-2".into(),
            product_code: "SAVINGS".into(),
            legal_owner: Uuid::now_v7(),
            currency: "EUR".into(),
            opening_balance: d("500.00"),
            opening_accrued: None,
            accrued_disclosure: None,
        },
    )
    .await
    .unwrap();
    migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();

    let disc = migration::seam_disclosure(&db.pool, batch).await.unwrap();
    assert_eq!(disc["cutover_date"], serde_json::json!("2026-03-01"));
    assert_eq!(disc["source_name"], serde_json::json!("legacy-bank"));
    assert_eq!(disc["mapping_version"], serde_json::json!("v7"));

    let per = disc["per_currency"].as_array().unwrap();
    assert_eq!(per.len(), 2);
    let gbp = per
        .iter()
        .find(|c| c["currency"] == serde_json::json!("GBP"))
        .unwrap();
    assert!(
        gbp["opening_balance"].as_str().unwrap().starts_with("1000"),
        "the opening is stated: {gbp:?}"
    );
    assert!(
        gbp["accrued_basis"]
            .as_str()
            .unwrap()
            .contains("source-stated monthly simple"),
        "the calculation basis is disclosed: {gbp:?}"
    );
    let eur = per
        .iter()
        .find(|c| c["currency"] == serde_json::json!("EUR"))
        .unwrap();
    assert!(
        eur["accrued_basis"].as_str().unwrap().contains("zero"),
        "the zero figure says so: {eur:?}"
    );
    assert!(
        disc["what_openings_include"]
            .as_str()
            .unwrap()
            .contains("never recomputed"),
        "the seam says what the opening includes: {:?}",
        disc["what_openings_include"]
    );
    assert!(disc["history_depth"].is_null(), "no history carried");
}

// ---------------------------------------------------------------------------
// FR-1112: an unmapped or malformed history record or document FAILS —
// no implicit defaults, ever.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn unmapped_history_and_documents_fail() {
    let db = TestDb::new().await;
    seed_product(&db).await;
    let batch = book(&db, "legacy-bank", "2026-03-01", "v1").await;
    opening(&db, batch, "SRC-1", "GBP", "1000.00").await;

    // A record for an account the book does not carry fails.
    assert!(
        migration::stage_history(
            &db.pool,
            StageHistoryRequest {
                batch_id: batch,
                source_account_id: "SRC-9".into(),
                currency: "GBP".into(),
                direction: "credit".into(),
                amount: d("10.00"),
                value_date: date("2026-01-01"),
                booking_date: None,
                status: None,
                channel: None,
                counterparty: None,
                reference: None,
                reason: None,
            },
        )
        .await
        .is_err()
    );

    // Malformed fields fail: amount, currency, direction, status.
    assert!(
        history(&db, batch, "SRC-1", "credit", "0.00", "2026-01-01", None)
            .await
            .is_err()
    );
    assert!(
        migration::stage_history(
            &db.pool,
            StageHistoryRequest {
                batch_id: batch,
                source_account_id: "SRC-1".into(),
                currency: "XYZ".into(),
                direction: "credit".into(),
                amount: d("10.00"),
                value_date: date("2026-01-01"),
                booking_date: None,
                status: None,
                channel: None,
                counterparty: None,
                reference: None,
                reason: None,
            },
        )
        .await
        .is_err()
    );
    assert!(
        history(&db, batch, "SRC-1", "sideways", "10.00", "2026-01-01", None)
            .await
            .is_err()
    );
    assert!(
        history(
            &db,
            batch,
            "SRC-1",
            "credit",
            "10.00",
            "2026-01-01",
            Some("settled")
        )
        .await
        .is_err()
    );

    // Documents: unknown account fails; a titleless document fails.
    assert!(
        migration::stage_document(
            &db.pool,
            StageDocumentRequest {
                batch_id: batch,
                source_account_id: Some("SRC-9".into()),
                doc_type: "statement".into(),
                title: "T".into(),
                issued_on: None,
                content: serde_json::json!({}),
            },
        )
        .await
        .is_err()
    );
    assert!(
        migration::stage_document(
            &db.pool,
            StageDocumentRequest {
                batch_id: batch,
                source_account_id: Some("SRC-1".into()),
                doc_type: "statement".into(),
                title: "   ".into(),
                issued_on: None,
                content: serde_json::json!({}),
            },
        )
        .await
        .is_err()
    );

    // The valid items still commit.
    history(&db, batch, "SRC-1", "credit", "10.00", "2026-01-01", None)
        .await
        .unwrap();
    migration::stage_document(
        &db.pool,
        StageDocumentRequest {
            batch_id: batch,
            source_account_id: Some("SRC-1".into()),
            doc_type: "statement".into(),
            title: "March statement".into(),
            issued_on: Some(date("2026-03-31")),
            content: serde_json::json!({}),
        },
    )
    .await
    .unwrap();
    let result = migration::commit_batch(&db.pool, batch, "migration-lead")
        .await
        .unwrap();
    assert_eq!(result.history_committed, 1);
    assert_eq!(result.documents_committed, 1);
}
