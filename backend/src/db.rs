use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Executor, PgConnection};

use crate::error::Result;

pub const SCHEMA_SQL: &str = include_str!("../schema.sql");

/// Connect to the ledger database (TR-05: PostgreSQL).
pub async fn connect(database_url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(database_url)
        .await?;
    Ok(pool)
}

/// Apply the schema to an existing connection (idempotent).
pub async fn apply_schema(conn: &mut PgConnection) -> Result<()> {
    conn.execute(SCHEMA_SQL).await?;
    Ok(())
}

/// Apply the schema to a pool.
pub async fn apply_schema_pool(pool: &PgPool) -> Result<()> {
    pool.execute(SCHEMA_SQL).await?;
    Ok(())
}
