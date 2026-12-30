//! Plugin runtimes of the Octipus Rust backend (plan §5a, decision D6).
//!
//! - [`wasm`]: runtime `wasm`, components under `wasmtime`;
//! - [`package`]: runtime `package`, a stdio server in the OS sandbox;
//! - [`in_process`]: runtime `in-process` as a wasm component exporting the hooks world;
//! - [`pack`]: content hash and reproducible `.tar.gz` of a package;
//! - [`build`]: reproducible `wasm32-wasip2` builds of a plugin crate;
//! - [`testing`]: the testing kit (fake host API, contract check);
//! - [`authoring`]: `octipus plugin new|validate|pack|test`;
//! - [`manifest`]: the package manifest, checked as Node checks it ([`zod`]);
//! - [`service`]: installed packages (install, upgrade, settings, secrets, views), unmounted;
//! - [`contributions`]: commands, schedules, events, prompt, context and roles bound for enabled packages;
//! - [`registry`]: the plugin servers (start check, both runtimes, egress, tools), unmounted;
//! - [`remote`]: install from an https tarball (sha256, safe unpacking, trusted signature);
//! - [`signing`]: package and registry index signatures, keys, the permissions summary.

pub mod authoring;
pub mod build;
pub mod contributions;
pub mod declarations;
#[cfg(test)]
mod hostile;
pub mod in_process;
pub mod integrity;
pub mod manifest;
pub mod marketplace;
mod mcp;
pub mod pack;
pub mod package;
pub mod provider;
pub mod registry;
pub mod remote;
pub mod service;
pub mod signing;
pub mod testing;
pub mod trust;
pub mod wasm;
pub mod zod;

use std::time::Duration;

pub use mcp::Session;

/// Why a plugin could not be loaded or did not answer.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// The manifest is not one this runtime runs.
    #[error("{0}")]
    Manifest(String),
    /// The code could not be read or compiled.
    #[error("{0}")]
    Load(String),
    /// The engine itself failed.
    #[error("plugin engine: {0}")]
    Engine(String),
    /// The plugin ran out of fuel.
    #[error("the plugin ran out of its compute budget (fuel)")]
    OutOfFuel,
    /// The plugin hit its memory cap.
    #[error("the plugin exceeded its memory limit")]
    OutOfMemory,
    /// The plugin did not finish in time.
    #[error("the plugin did not answer within {0:?}")]
    Timeout(Duration),
    /// The plugin crashed (a trap or a failed exit).
    #[error("the plugin crashed: {0}")]
    Crashed(String),
    /// The plugin's answers broke the MCP stdio protocol.
    #[error("{0}")]
    Protocol(String),
    /// The plugin answered a request with an error. For a caller it is cut and
    /// masked ([`PluginError::for_caller`]).
    #[error("the server refused: {0}")]
    Refused(String),
    /// One of the above whose words are only for the log
    /// ([`PluginError::for_caller`]).
    #[error("{BROKEN}")]
    Broken,
}

/// What a caller is told of a plugin that broke.
pub const BROKEN: &str = "the plugin's server failed; an administrator finds why in the server log";

/// How much of an error a plugin answers with reaches its caller.
const MAX_REFUSAL_CHARS: usize = 1_000;

impl PluginError {
    fn engine(e: impl std::fmt::Display) -> Self {
        Self::Engine(e.to_string())
    }

    /// Whether it holds what the plugin's program wrote when it broke.
    fn has_last_words(&self) -> bool {
        matches!(self, Self::Crashed(_) | Self::Protocol(_) | Self::Engine(_))
    }

    /// Without what looks like a login, for the log and for administrators.
    fn masked(&self) -> String {
        octipus_tools::mcp_client::without_secrets(&self.to_string())
    }

    /// The error as whoever called the plugin `name` may read it: the words a
    /// program left when it broke go to the log, and an error it answered with
    /// is cut and has no login.
    #[must_use]
    pub fn for_caller(self, name: &str) -> Self {
        if self.has_last_words() {
            tracing::error!(plugin = name, said = %self.masked(), "A plugin's server failed");
            return Self::Broken;
        }
        if let Self::Refused(said) = self {
            // A login across the cut would not be known as one: masked first,
            // in as much as `without_secrets` keeps.
            let seen = &said[..said.floor_char_boundary(4 * MAX_REFUSAL_CHARS)];
            let masked = octipus_tools::mcp_client::without_secrets(seen);
            let end = masked.char_indices().nth(MAX_REFUSAL_CHARS);
            let end = end.map_or(masked.len(), |(at, _)| at);
            let cut = end < masked.len() || seen.len() < said.len();
            let mark = if cut { " [cut]" } else { "" };
            return Self::Refused(format!("{}{mark}", &masked[..end]));
        }
        self
    }

    /// A trap, sorted into fuel, memory or a crash.
    fn trap(e: &wasmtime::Error, stderr: &str) -> Self {
        match e.downcast_ref::<wasmtime::Trap>() {
            Some(wasmtime::Trap::OutOfFuel) => Self::OutOfFuel,
            // The store limiter refuses `memory.grow` past the cap as a trap.
            _ if format!("{e:#}").contains("growing memory") => Self::OutOfMemory,
            _ => {
                let s = stderr.trim();
                Self::Crashed(if s.is_empty() {
                    format!("{e:#}")
                } else {
                    format!("{e:#}: {}", s.chars().take(2000).collect::<String>())
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A login is masked wherever an error is cut.
    #[test]
    fn the_cuts_of_an_error_show_no_part_of_a_login() {
        let told = |said: String| PluginError::Refused(said).for_caller("shop").to_string();
        for login in [
            r#"{"password": "correct horse battery staple"}"#,
            "token sk-horse123battery456staple",
        ] {
            for cut in [MAX_REFUSAL_CHARS, 4 * MAX_REFUSAL_CHARS] {
                for back in 0..=login.len() {
                    let said = told(format!("{}{login} é", "a ".repeat((cut - back) / 2)));
                    for part in ["horse", "battery", "staple"] {
                        assert!(!said.contains(part), "{cut} {back}: {said}");
                    }
                    assert!(said.chars().count() < MAX_REFUSAL_CHARS + 40, "{said}");
                }
            }
        }
        assert_eq!(
            told("é".repeat(9000)),
            format!(
                "the server refused: {} [cut]",
                "é".repeat(MAX_REFUSAL_CHARS)
            )
        );
        assert_eq!(told("no é".into()), "the server refused: no é");
    }
}
