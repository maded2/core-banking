use thiserror::Error;

/// Domain errors. Every refusal carries a reason a person can act on
/// (FR-806) — never a bare code.
#[derive(Debug, Error)]
pub enum Error {
    #[error("db error: {0}")]
    Db(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),

    #[error("{0}")]
    Validation(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("refused: {reason}")]
    Refused { reason: String },
}

impl Error {
    pub fn validation(msg: impl Into<String>) -> Self {
        Error::Validation(msg.into())
    }

    pub fn refused(msg: impl Into<String>) -> Self {
        Error::Refused { reason: msg.into() }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
