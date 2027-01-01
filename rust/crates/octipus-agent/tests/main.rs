//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-models/tests/common/fake_provider.rs"]
mod fake_provider;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod agent_loop;
mod agent_persist_pg;
mod agent_service;
mod agent_service_pg;
mod credential_quotes_stage;
mod final_tool;
mod followups_pg;
mod gateway_bus_parity;
mod old_thinking;
mod overnight_summary_parity;
mod pipeline_evidence_edges;
mod pipeline_lanes;
mod pipeline_stops_edges;
mod pipeline_walk_parity;
mod pipeline_walk_state;
mod prompt_snapshots;
mod qa_gate_edges;
mod qa_gate_parity;
mod qa_parity_edges;
mod repo_git;
mod root_composition_edges;
mod root_turn_runtime;
mod run_trace;
mod session_compaction_pg;
mod session_conversation;
mod storable_pg;
mod swarm;
mod swarm_collect_clock;
mod swarm_collect_parity;
mod swarm_edges;
mod swarm_finalize;
mod swarm_lane_routing_pg;
mod swarm_lifecycle;
mod swarm_lifecycle_pg;
mod swarm_parity;
mod swarm_policy;
mod swarm_policy_parity;
mod swarm_pre_spawn_qa;
mod swarm_routing;
mod swarm_routing_parity;
mod swarm_workspace_models_pg;
mod swarm_worktree;
mod trajectory_pg;
mod variants;
mod work_plan_parity;
