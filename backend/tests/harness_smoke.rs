//! Harness smoke test: proves the isolation infrastructure works before
//! any story is implemented. This test PASSES by design — it validates
//! the harness, not a requirement.

mod common;

use common::TestDb;
use sqlx::Row;

#[tokio::test]
async fn harness_creates_isolated_schema_with_core_tables() {
    let db = TestDb::new().await;

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = current_schema() ORDER BY table_name",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();

    for expected in [
        "accounts",
        "account_owners",
        "audit_log",
        "balances",
        "movements",
        "products",
    ] {
        assert!(
            tables.iter().any(|t| t == expected),
            "missing table {expected}; got {tables:?}"
        );
    }

    // Isolation: the tables live in this test's private schema, never in
    // `public` (which may legitimately hold a dev/replay copy of the ledger,
    // so assert on the pinned schema rather than on `public` being empty).
    let current: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_ne!(current, "public");
    assert_eq!(current, db.schema_name());
    let row = sqlx::query(
        "SELECT count(*)::int AS n FROM information_schema.tables \
         WHERE table_schema = $1 AND table_name = 'movements'",
    )
    .bind(&current)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<i32, _>("n").unwrap(), 1);
}

#[tokio::test]
async fn harness_enforces_append_only_movements() {
    // TR-13: append-only is enforced by the database, not by convention.
    let db = TestDb::new().await;

    sqlx::query(
        "INSERT INTO products (id, code, name) \
         VALUES ('11111111-1111-1111-1111-111111111111', 'TEST', 'Test')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO accounts (id, identifier, product_id, opened_on) \
         VALUES ('22222222-2222-2222-2222-222222222222', 'TEST-1', \
                 '11111111-1111-1111-1111-111111111111', '2026-01-01')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO balances (account_id, currency, created_on) \
         VALUES ('22222222-2222-2222-2222-222222222222', 'GBP', '2026-01-01')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO movements (id, account_id, currency, amount, direction, \
                                value_date, booking_date) \
         VALUES ('33333333-3333-3333-3333-333333333333', \
                 '22222222-2222-2222-2222-222222222222', 'GBP', 10.00, \
                 'credit', '2026-01-01', '2026-01-01')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let update = sqlx::query("UPDATE movements SET amount = 99.00")
        .execute(&db.pool)
        .await;
    assert!(update.is_err(), "UPDATE on movements must be rejected");

    let delete = sqlx::query("DELETE FROM movements").execute(&db.pool).await;
    assert!(delete.is_err(), "DELETE on movements must be rejected");
}

#[tokio::test]
async fn harness_handles_database_url_with_existing_query_params_and_cleans_up_schema() {
    let probe = TestDb::new().await;
    let base_with_query = format!("{}?sslmode=prefer", probe.url());
    drop(probe);

    let db = TestDb::from_url_with_max_connections(&base_with_query, 4).await;
    let schema = db.schema_name().to_string();
    let url = db.url();

    let current: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(current, schema);
    drop(db);

    // After Drop, yield to let pooled connections close and wait briefly
    // for the background cleanup thread to drop the isolated schema.
    let check_pool = sqlx::PgPool::connect(&url).await.unwrap();
    let mut remaining = 1i64;
    for _ in 0..20 {
        remaining = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM information_schema.schemata WHERE schema_name = $1",
        )
        .bind(&schema)
        .fetch_one(&check_pool)
        .await
        .unwrap();
        if remaining == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(remaining, 0, "TestDb::drop must remove {schema}");
}
