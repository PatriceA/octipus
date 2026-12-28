//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod cancellation;
mod journal_edges;
mod migrate_pg;
mod storage_edges;
mod storage_interop;
mod typed_queue;
mod vector_indexes_pg;
