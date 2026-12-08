//! Shared foundation layer for the Synapse Bridge services.
//!
//! This crate owns the data models, configuration, error types, validation
//! contracts, auth/cache primitives, and telemetry used by both the
//! `synapse-core` service and the `synapse-swap-engine` service.

pub mod auth;
pub mod cache;
pub mod config;
pub mod db;
pub mod error;
pub mod metrics;
pub mod middleware;
pub mod secrets;
pub mod services;
pub mod stellar;
pub mod telemetry;
pub mod tenant;
pub mod utils;
pub mod validation;
