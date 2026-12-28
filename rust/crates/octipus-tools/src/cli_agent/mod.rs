//! CLI agent workers (src/core/cli-adapters.ts, the process side of
//! src/core/cli-agent-worker.ts, src/core/agy-cli-runtime.ts): Octipus runs a
//! vendor coding CLI (Claude Code, Codex CLI, Antigravity, Grok Build,
//! Mistral Vibe, Muse Code) as a sub-agent and
//! hands it the run's tools through the Octipus MCP bridge server. Grok Build,
//! Mistral Vibe and Muse Code launch through [`vendors`]; the network-shell
//! guard hook is [`shell_guard`].
//!
//! [`args::build`] turns a model row's settings into the launch (argv, stdin,
//! environment, and the bridge's MCP config), [`run::run_cli`] runs it and
//! [`parser::CliOutputParser`] turns the vendor's JSONL stream into agent
//! events. [`worker::CliWorker`] is the worker layer around one invocation;
//! wiring it into the gateway's agent manager belongs to the gateway item.

pub mod acp;
pub mod agent_run;
pub mod args;
pub mod bridge;
pub mod cap;
pub mod codex_app;
pub mod codex_context;
pub mod command;
pub mod compaction;
pub mod complete;
pub mod parser;
pub mod run;
pub mod session_store;
pub mod shell_guard;
pub(crate) mod toml_js;
pub mod vendors;
pub mod worker;

pub use agent_run::{CliAgentRun, RunBridge, RunHost, RunSetup};
pub use args::{
    BuildEnv, BuildRequest, BuiltCommand, CliConnection, CliImage, CliSettings, McpLaunch,
    NamedServer, Resume, build,
};
pub use bridge::{BridgeOptions, BridgeTool, CliToolBridge};
pub use parser::{CliOutputParser, CliSignal, ParsedText};
pub use run::{
    Before, Control, PermissionFn, RunHooks, RunIo, RunOutcome, RunResult, RunSpec, run_cli,
    run_cli_hooked,
};
pub use worker::{CliError, CliErrorKind, CliWorker, ExecOpts, WorkerHost, WorkerSetup};
