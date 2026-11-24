//! Error types shared by the Octipus crates.

use std::fmt;
use std::path::PathBuf;

/// One invalid configuration variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// Environment variable name, e.g. `DB_POOL_SIZE`.
    pub var: &'static str,
    /// What is wrong with it. Never contains a secret value.
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.var, self.message)
    }
}

/// Configuration could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The `.env` file exists but could not be read or parsed. Node only warns
    /// here; the Rust front refuses to start so a broken file is never mistaken
    /// for a missing secret.
    #[error("failed to read env file {}: {source}", path.display())]
    EnvFile {
        path: PathBuf,
        #[source]
        source: EnvFileError,
    },
    /// One or more variables are invalid. Every bad field is listed.
    #[error("invalid configuration: {}", join(.0))]
    Invalid(Vec<FieldError>),
}

/// File errors deliberately exclude input contents, which can contain secrets.
#[derive(Debug, thiserror::Error)]
pub enum EnvFileError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("invalid assignment or unterminated quote at line {line}")]
    Parse { line: usize },
}

fn join(errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}
