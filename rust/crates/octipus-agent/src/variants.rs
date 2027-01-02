//! Optimization experiments of the root turn, off unless the operator lists
//! them in `OCTIPUS_EXPERIMENTS` (comma separated, read once per process).
//! Each one is independent, so a losing one is dropped by leaving it out.
//! Every trajectory record names the active ones (`runtime.variants`).

use std::sync::LazyLock;

/// The environment variable that lists the active experiments.
pub const EXPERIMENTS_ENV: &str = "OCTIPUS_EXPERIMENTS";

/// The active experiments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Variants {
    /// `recovery`: invalid calls are answered before they run, deterministic
    /// failures are not repeated, a transient failed read is retried once and
    /// a failed script reports what it completed.
    pub recovery: bool,
}

impl Variants {
    /// Parse a comma separated list.
    ///
    /// # Errors
    /// The names that are no experiment.
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut v = Self::default();
        let mut unknown = Vec::new();
        for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            match name {
                "recovery" => v.recovery = true,
                other => unknown.push(other),
            }
        }
        if unknown.is_empty() {
            Ok(v)
        } else {
            Err(format!(
                "unknown experiment in {EXPERIMENTS_ENV}: {}",
                unknown.join(", ")
            ))
        }
    }

    /// The process's experiments. A list with an unknown name turns on none:
    /// half a variant would be measured as if it were whole.
    #[must_use]
    pub fn active() -> Self {
        static ACTIVE: LazyLock<Variants> = LazyLock::new(|| {
            let list = std::env::var(EXPERIMENTS_ENV).unwrap_or_default();
            Variants::parse(&list).unwrap_or_else(|err| {
                tracing::error!(%err, "No experiment is active");
                Variants::default()
            })
        });
        *ACTIVE
    }

    /// The names of the active experiments, as [`Self::parse`] reads them.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        self.recovery.then_some("recovery").into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_back_and_an_unknown_one_is_an_error() {
        assert_eq!(Variants::parse(" , ").unwrap(), Variants::default());
        assert_eq!(Variants::parse(" recovery,").unwrap().names(), ["recovery"]);
        assert!(
            Variants::parse("recovery,direct-tools")
                .unwrap_err()
                .contains("direct-tools")
        );
    }
}
