//! Shared building blocks of the Octipus Rust backend: configuration and
//! error types.

pub mod config;
pub mod error;

pub use config::{Config, Requirement, Secret};
pub use error::{ConfigError, FieldError};
