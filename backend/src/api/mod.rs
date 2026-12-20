pub mod auth;
pub mod error;
pub mod routes;

pub use routes::{ApiConfig, AppState, router, router_with_config};
