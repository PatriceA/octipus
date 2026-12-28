//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

mod companion_basis;
mod extractor_edges;
mod memory_parity;
mod memory_write_parity;
mod repair_edges;
