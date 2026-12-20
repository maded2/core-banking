//! R7 — schema/migrations convergence (ATDD RED phase).
//!
//! Acceptance criteria:
//! 1. One source of truth: the schema produced by applying `migrations/` to an
//!    empty database must match `backend/schema.sql`.
//! 2. The test harness resolves its database URL the same way the documented
//!    local dev flow does (`make up` -> postgres:16 on port 5432), with
//!    `DATABASE_URL` overriding.
//! 3. `db::SCHEMA_SQL` is not dead code: either the schema has one source of
//!    truth, or the constant reflects it.

mod common;

use std::collections::BTreeSet;

use sqlx::Row;

const SCHEMA_SQL: &str = include_str!("../schema.sql");

async fn catalog_snapshot(
    pool: &sqlx::PgPool,
    schema: &str,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let cols = sqlx::query(
        "SELECT table_name, column_name, data_type, is_nullable \
         FROM information_schema.columns \
         WHERE table_schema = $1 AND table_name <> '_sqlx_migrations'",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .expect("catalog columns");
    let tables = sqlx::query(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = $1 AND table_name <> '_sqlx_migrations'",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .expect("catalog tables");
    let mut t = BTreeSet::new();
    for row in tables {
        t.insert(row.get::<String, _>("table_name"));
    }
    let mut c = BTreeSet::new();
    for row in cols {
        let dt = row.get::<String, _>("data_type");
        let nullable = row.get::<String, _>("is_nullable");
        c.insert(format!(
            "{}.{}:{}:{}",
            row.get::<String, _>("table_name"),
            row.get::<String, _>("column_name"),
            dt,
            nullable
        ));
    }
    (t, c)
}

#[tokio::test]
async fn applied_migrations_match_schema_sql() {
    // Apply the canonical schema.sql to a fresh schema.
    let db = common::TestDb::new().await;
    let temp_schema = format!("{}_schema_sql", db.schema_name());

    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://corebank:corebank_dev@localhost:5432/corebank".into());
    let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect(&url)
        .await
        .expect("connect");
    sqlx::query(&format!("CREATE SCHEMA {temp_schema}"))
        .execute(&mut conn)
        .await
        .expect("create schema");
    sqlx::query(&format!("SET search_path TO {temp_schema}"))
        .execute(&mut conn)
        .await
        .expect("set search_path");
    sqlx::raw_sql(SCHEMA_SQL)
        .execute(&mut conn)
        .await
        .expect("apply schema.sql");
    let (tables_from_sql, cols_from_sql) = catalog_snapshot(&db.pool, &temp_schema).await;

    // Apply the migrations to an empty schema and compare.
    let db2 = common::TestDb::new().await;
    let (tables_from_migrations, cols_from_migrations) =
        catalog_snapshot(&db2.pool, db2.schema_name()).await;

    assert_eq!(
        tables_from_sql, tables_from_migrations,
        "table set drift between schema.sql and applied migrations"
    );
    assert_eq!(
        cols_from_sql, cols_from_migrations,
        "column drift between schema.sql and applied migrations"
    );
}

#[tokio::test]
async fn default_database_url_targets_documented_make_up_postgres() {
    let default_url = common::DEFAULT_DATABASE_URL;
    assert_eq!(
        default_url, "postgres://corebank:corebank_dev@localhost:5432/corebank",
        "tests must default to the documented `make up` postgres (port 5432), \
         overridable by DATABASE_URL"
    );
}
