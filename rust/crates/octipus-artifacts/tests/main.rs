//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod artifacts_parity;
mod engine_edges;
mod toolbox_parity;
