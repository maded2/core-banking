pub mod auth;
pub mod backoffice;
pub mod error;
pub mod routes;

pub use routes::{
    ApiConfig, AppState, internal_router, public_router_with_shards, router, router_with_config,
    router_with_shards, router_with_shards_and_commands,
};
