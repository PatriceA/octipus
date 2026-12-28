//! Shared building blocks of the Octipus Rust backend: configuration, error types
//! and failure classification.

pub mod classification;
pub mod config;
pub mod error;
pub mod install;
pub mod js_regex;
pub mod plugin_runtime;
pub mod swarm;
pub mod telemetry;

pub use classification::{ClassifiedError, FailoverReason, RawError, RecoveryAction, classify};
pub use config::{Config, Requirement, Secret};
pub use error::{ConfigError, FieldError};
pub use plugin_runtime::{PLUGIN_RUNTIMES, PluginRuntime, runtime_problems};
