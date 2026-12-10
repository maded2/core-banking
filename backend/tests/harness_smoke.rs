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

    // Isolation: another schema must not see these tables.
    let row = sqlx::query(
        "SELECT count(*)::int AS n FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_name = 'movements'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<i32, _>("n").unwrap(), 0);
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

    let delete = sqlx::query("DELETE FROM movements")
        .execute(&db.pool)
        .await;
    assert!(delete.is_err(), "DELETE on movements must be rejected");
}
