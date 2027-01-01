use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::error::Error;

/// T6: classify a sqlx error as "database temporarily unavailable" (pool
/// exhaustion or a connect/IO failure) versus an internal error. Unavailable
/// errors are retryable and surface as 503; internal errors surface as 500.
fn is_db_unavailable(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::PoolTimedOut | sqlx::Error::Io(_))
}

/// RFC 9457 Problem Details payload for HTTP API responses.
#[derive(Debug, Serialize)]
pub struct ProblemDetails {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub title: &'static str,
    pub status: u16,
    pub detail: String,
}

#[derive(Debug)]
pub enum ApiError {
    Domain(Error),
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    TooManyRequests {
        detail: String,
        retry_after_secs: u64,
    },
    ServiceUnavailable(String),
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        Self::Domain(err)
    }
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::BadRequest(msg.into())
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::Unauthorized(msg.into())
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::Forbidden(msg.into())
    }

    pub fn too_many_requests(msg: impl Into<String>, retry_after_secs: u64) -> Self {
        Self::TooManyRequests {
            detail: msg.into(),
            retry_after_secs: retry_after_secs.max(1),
        }
    }

    pub fn service_unavailable(msg: impl Into<String>) -> Self {
        Self::ServiceUnavailable(msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut retry_after: Option<u64> = None;
        let (status, kind, title, detail) = match self {
            ApiError::BadRequest(msg) => (
                StatusCode::BAD_REQUEST,
                "https://corebank.local/problems/bad-request",
                "Bad request",
                msg,
            ),
            ApiError::Unauthorized(msg) => (
                StatusCode::UNAUTHORIZED,
                "https://corebank.local/problems/unauthorized",
                "Authentication required",
                msg,
            ),
            ApiError::Forbidden(msg) => (
                StatusCode::FORBIDDEN,
                "https://corebank.local/problems/forbidden",
                "Forbidden",
                msg,
            ),
            ApiError::TooManyRequests {
                detail,
                retry_after_secs,
            } => {
                retry_after = Some(retry_after_secs);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    "https://corebank.local/problems/rate-limited",
                    "Too many requests",
                    detail,
                )
            }
            ApiError::ServiceUnavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "https://corebank.local/problems/service-unavailable",
                "Service unavailable",
                msg,
            ),
            ApiError::Domain(Error::Validation(msg)) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "https://corebank.local/problems/validation",
                "Validation failed",
                msg,
            ),
            ApiError::Domain(Error::NotFound(msg)) => (
                StatusCode::NOT_FOUND,
                "https://corebank.local/problems/not-found",
                "Resource not found",
                msg,
            ),
            ApiError::Domain(Error::Refused { reason }) => (
                StatusCode::CONFLICT,
                "https://corebank.local/problems/refused",
                "Operation refused",
                reason,
            ),
            ApiError::Domain(Error::Db(err)) => {
                tracing::error!(error = %err, "database error in HTTP handler");
                if is_db_unavailable(&err) {
                    // T6: a pool timeout or connect/IO failure is transient and
                    // retryable — surface 503, not a generic 500.
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "https://corebank.local/problems/service-unavailable",
                        "Service unavailable",
                        "the database is temporarily unavailable; please retry the request"
                            .to_string(),
                    )
                } else {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "https://corebank.local/problems/internal",
                        "Internal server error",
                        "an internal database error occurred".to_string(),
                    )
                }
            }
            ApiError::Domain(Error::Migration(err)) => {
                tracing::error!(error = %err, "migration error in HTTP handler");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "https://corebank.local/problems/internal",
                    "Internal server error",
                    "an internal migration error occurred".to_string(),
                )
            }
        };

        let body = ProblemDetails {
            kind,
            title,
            status: status.as_u16(),
            detail,
        };
        let mut resp = (
            status,
            [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
            Json(body),
        )
            .into_response();
        if let Some(secs) = retry_after
            && let Ok(val) = axum::http::HeaderValue::from_str(&secs.to_string())
        {
            resp.headers_mut()
                .insert(axum::http::header::RETRY_AFTER, val);
        }
        resp
    }
}
