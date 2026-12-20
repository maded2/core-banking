//! Core banking backend library.
//!
//! Layout:
//!   error   — domain errors with plain-language reasons (FR-806)
//!   money   — currency-aware amounts (BR-01, FR-202, FR-206)
//!   model   — domain records mirroring the schema
//!   db      — connection pool config + versioned sqlx migrations
//!   service — customer sub-ledger domain services
//!   api     — versioned HTTP API (`/v1`) with auth & RFC 9457 errors
//!   workers — outbox Pulsar relay and advisory-locked periodic workers

pub mod api;
pub mod clock;
pub mod db;
pub mod error;
pub mod model;
pub mod money;
pub mod service;
pub mod workers;
