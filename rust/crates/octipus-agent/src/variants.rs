//! Optimization experiments of the root turn, off unless the operator lists
//! them in `OCTIPUS_EXPERIMENTS` (comma separated, read once per process).
//! Each one is independent, so a losing one is dropped by leaving it out.
//! Every trajectory record names the active ones (`runtime.variants`).

use std::sync::LazyLock;

/// The environment variable that lists the active experiments.
pub const EXPERIMENTS_ENV: &str = "OCTIPUS_EXPERIMENTS";

/// The active experiments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // independent switches, no state machine
pub struct Variants {
    /// `route-guidance`: the prompt names the file and shell route the model
    /// really has, and what skill tools are for.
    pub route_guidance: bool,
    /// `direct-tools`: hosted models see the file and shell tools a local
    /// model sees; implies the guidance text for them.
    pub direct_tools: bool,
    /// `recovery`: invalid calls are answered before they run, deterministic
    /// failures are not repeated, a transient failed read is retried once and
    /// a failed script reports what it completed.
    pub recovery: bool,
    /// `slim-prompt`: delegation, waiting and routing details come with the
    /// messages that need them instead of in every system prompt.
    pub slim_prompt: bool,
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
                "route-guidance" => v.route_guidance = true,
                "direct-tools" => v.direct_tools = true,
                "recovery" => v.recovery = true,
                "slim-prompt" => v.slim_prompt = true,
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
        [
            (self.route_guidance, "route-guidance"),
            (self.direct_tools, "direct-tools"),
            (self.recovery, "recovery"),
            (self.slim_prompt, "slim-prompt"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_switch_is_independent_and_an_unknown_name_is_an_error() {
        assert_eq!(Variants::parse(" , ").unwrap(), Variants::default());
        for name in ["route-guidance", "direct-tools", "recovery", "slim-prompt"] {
            assert_eq!(Variants::parse(name).unwrap().names(), [name]);
        }
        let two = Variants::parse("recovery, slim-prompt").unwrap();
        assert_eq!(two.names(), ["recovery", "slim-prompt"]);
        assert!(
            Variants::parse("recovery,slim")
                .unwrap_err()
                .contains("slim")
        );
    }
}
