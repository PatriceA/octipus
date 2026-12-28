//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod classification;
mod config_edges;
mod plugin_runtime_edges;
mod plugin_runtime_parity;
mod test_layout;
