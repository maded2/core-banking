//! Core banking backend library.
//!
//! Layout:
//!   error  — domain errors with plain-language reasons (FR-806)
//!   money  — currency-aware amounts (BR-01, FR-202, FR-206)
//!   model  — domain records mirroring the schema
//!   db     — connection + schema application helpers

pub mod db;
pub mod error;
pub mod money;
pub mod model;
pub mod service;
