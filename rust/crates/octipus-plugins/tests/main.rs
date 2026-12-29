//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "../../octipus-db/tests/common/mod.rs"]
mod db_common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

mod authoring_edges;
mod check_build;
mod consent_pg;
mod escape;
mod manifest_parity;
mod package;
mod reader;
mod registry;
mod reproducible;
mod research;
mod service_parity;
mod signing_golden;
