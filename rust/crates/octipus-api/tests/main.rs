//! The one integration-test binary of octipus-api. Each `tests/*.rs` file is a
//! module here rather than its own binary: every binary linked the whole
//! dependency graph (450-620 MB each), so one binary saves tens of GB of disk
//! and the RAM of linking them in parallel. Run one file's tests with
//! `cargo test -p octipus-api --test it <file>::`.

mod common;
mod gateway_common;
#[allow(clippy::unwrap_used)]
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod admin_dark;
mod agent_packages;
mod agent_tools;
mod agents_dark;
mod artifacts_dark;
mod c10_native_flips;
mod calendar_feed;
mod calendar_oauth_native;
mod chunk_d_native;
mod chunk_e_native;
mod companion_incidents;
mod companion_lookaround;
mod companion_maintenance;
mod companion_threads;
mod companion_tools;
mod cron_fire_interop;
mod cron_interop;
mod data_parity;
mod decisions_kept;
mod email_native;
mod federation_native;
mod first_account;
mod front;
mod gateway_default_workspace_pg;
mod gateway_frame_limit_pg;
mod gateway_handlers;
mod gateway_protocol_parity;
mod gateway_socket_parity;
mod gateway_ws;
mod guard_edges;
mod guest_links;
mod health_without_node;
mod ki65_space_turn_tools;
mod ki65_wasm_hooks_direct;
mod ki66_production_boot;
mod ki77_sponsored_room_turns;
mod kic_run_repository;
mod mail_native;
mod managed_policy;
mod mcp_routes;
mod mcp_sign_in;
mod models_group_native;
mod n1_group_d_native;
mod native_registry;
mod notes_tool_parity;
mod oauth_parity;
mod p3r_plugin_flip;
mod pipeline_pg;
mod pipelines_dark;
mod proxy_edges;
mod public_net;
mod r1_channel_unbind;
mod r1_companion_native;
mod r1_notes_space;
mod r1_pipeline_walk;
mod r1_pipelines_native;
mod r1_review_backups;
mod r1_review_m10_eval;
mod r1_review_m1_heartbeat;
mod r1_review_scan_folders;
mod r1_rooms_queue;
mod r1_session_retention;
mod r1_tool_groups;
mod r1_tools_direct;
mod reminders_interop;
mod repo_graph_parity;
mod schedule_resume;
mod schedule_watch;
mod self_changes;
mod session_file_products_native;
mod session_settle;
mod soak_boot_workers;
mod soak_cron_sweeps;
mod soak_findings;
mod soak_plugin_listen_artifacts;
mod soak_schedule_actions;
mod task_topics_interop;
mod tasks_parity;
mod tasks_space_parity;
mod vault_without_node;
mod voice_call_parity;
mod voice_dark;
mod voice_engines_parity;
mod voice_live_parity;
mod workspace_project;
