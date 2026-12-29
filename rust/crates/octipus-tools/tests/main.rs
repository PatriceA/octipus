//! The crate's integration tests, one binary: every `tests/*.rs` file is a
//! module here, so the full dependency graph links once instead of per file.
//! Run one file's tests with `cargo nextest run -p octipus-tools --test it <file>::`.
//! Use `cargo nextest`, not `cargo test`: nextest runs each test in its own
//! process and keeps the serial groups of rust/.config/nextest.toml; `cargo test`
//! would run the heavy parity files as concurrent threads of one process.

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-models/tests/common/fake_provider.rs"]
mod fake_provider;
#[allow(clippy::unwrap_used)]
#[path = "common/saved.rs"]
mod saved;

mod agent_runtime;
mod approval_parity;
mod artifacts_tool_parity;
mod browser_boundaries;
mod browser_ext_parity;
mod browser_parity;
mod cli_agent_lifecycle;
mod cli_agent_parity;
mod cli_agent_run_parity;
mod cli_agent_session_boundaries;
mod cli_agent_worker_parity;
mod cli_mode_cap;
mod cli_tool_bridge_parity;
mod cli_tool_bridge_races;
mod codemode_boundaries;
mod codemode_drop;
mod companion_grants;
mod credential_quotes;
mod docker_parity;
mod documents_db_parity;
mod documents_parity;
mod egress_pinned_socket;
mod egress_policy_parity;
mod environment_policy;
mod environment_runtime_parity;
mod executor_edges;
mod executor_parity;
mod filesystem_parity;
mod flow_guard;
mod git_boundaries;
mod git_over_ssh;
mod git_parity;
mod github_clone;
mod github_parity;
mod github_space_parity;
mod google_workspace_parity;
mod imagegen_parity;
mod knowledge_parity;
mod mail_db_parity;
mod mail_parity;
mod microsoft365_parity;
mod monitor_parity;
mod plan_parity;
mod plugin_egress;
mod profiles_parity;
mod remote_fs;
mod repos_parity;
mod run_grants;
mod run_profile_boundaries;
mod scheduling_parity;
mod scheduling_proposals;
mod scorer_environment;
mod scorer_host;
mod scorer_host_parity;
mod session_links;
mod shell_boundaries;
mod shell_egress_bridge;
mod shell_exec;
mod shell_parity;
mod shell_session_folder;
mod space_route;
mod vision_parity;
mod visual_parity;
mod voice_parity;
mod websearch_parity;
mod workspace_snapshot;
