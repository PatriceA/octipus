//! CLI agent workers (src/core/cli-adapters.ts, the process side of
//! src/core/cli-agent-worker.ts, src/core/agy-cli-runtime.ts): Octipus runs a
//! vendor coding CLI (Claude Code, Codex CLI, Antigravity) as a sub-agent and
//! hands it the run's tools through the Octipus MCP bridge server.
//!
//! [`args::build`] turns a model row's settings into the launch (argv, stdin,
//! environment, and the bridge's MCP config), [`run::run_cli`] runs it and
//! [`parser::CliOutputParser`] turns the vendor's JSONL stream into agent
//! events. Wiring into the agent worker belongs to the worker/gateway items.

pub mod args;
pub mod bridge;
pub mod command;
pub mod parser;
pub mod run;

pub use args::{
    BuildEnv, BuildRequest, BuiltCommand, CliConnection, CliImage, CliSettings, McpLaunch,
    NamedServer, Resume, build,
};
pub use bridge::{BridgeOptions, BridgeTool, CliToolBridge};
pub use parser::{CliOutputParser, CliSignal, ParsedText};
pub use run::{PermissionFn, RunOutcome, RunResult, RunSpec, run_cli};
