//! T6 — DB-unavailability maps to an actionable 503, not a generic 500.
//!
//! User story: "As an API consumer, a database connection problem is
//! distinguishable from a domain refusal, with a retryable hint."
//!
//! Acceptance criteria:
//!  1. `Error::Db` wrapping a pool timeout or an IO/connect error surfaces as
//!     503 Service Unavailable (problem+json), not 500.
//!  2. `Error::Db` wrapping a non-availability error (e.g. RowNotFound) still
//!     surfaces as 500.
//!  3. A domain refusal (`Error::Refused`) keeps its 409 semantics.
//!  4. End to end: a /v1 money endpoint backed by an unreachable pool returns
//!     503.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use corebank_backend::api::error::ApiError;
use corebank_backend::api::{self, ApiConfig};
use corebank_backend::error::Error;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

fn db_status(err: sqlx::Error) -> (StatusCode, String) {
    let resp = ApiError::Domain(Error::Db(err)).into_response();
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    (status, ctype)
}

#[test]
fn pool_timeout_maps_to_503_problem_json() {
    let (status, ctype) = db_status(sqlx::Error::PoolTimedOut);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(ctype, "application/problem+json");
}

#[test]
fn io_connect_error_maps_to_503() {
    let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
    let (status, _) = db_status(sqlx::Error::Io(io));
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn non_availability_db_error_still_500() {
    let (status, _) = db_status(sqlx::Error::RowNotFound);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn domain_refusal_keeps_409() {
    let resp = ApiError::Domain(Error::refused("operation refused")).into_response();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn v1_money_endpoint_with_unreachable_pool_returns_503() {
    let dead_pool: sqlx::PgPool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_millis(500))
        .connect_lazy("postgres://corebank:corebank_dev@localhost:1/corebank")
        .expect("lazy pool construction");
    let app = api::router_with_config(
        dead_pool,
        ApiConfig {
            auth_hmac_secret: None,
        },
    );
    let acct = Uuid::now_v7();
    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/accounts/{acct}/balances/GBP"))
                .header("x-principal", "tester")
                .header("x-tenant-key", "platform")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unreachable database must surface as 503, not a generic 500"
    );
}
