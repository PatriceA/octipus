//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "common/fake_provider.rs"]
mod fake;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod custom_transport_edges;
mod embed_parity;
mod fake_provider;
mod fake_provider_server;
mod fidelity_edges;
mod hop_check_qa;
mod local_engine;
mod models_parity;
mod node_parity;
mod plumbing_edges;
mod provider_settings_edges;
mod rate_limit_parity;
mod rate_limit_qa;
mod registry_pg;
mod resolve_boundaries;
mod resolve_pg;
mod retry_failover;
mod stream_edges;
mod workspace_models_pg;
