//! Shared building blocks of the Octipus Rust backend: configuration, error types
//! and failure classification.

pub mod classification;
pub mod config;
pub mod error;
pub mod swarm;

pub use classification::{ClassifiedError, FailoverReason, RawError, RecoveryAction, classify};
pub use config::{Config, Requirement, Secret};
pub use error::{ConfigError, FieldError};
