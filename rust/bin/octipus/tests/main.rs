//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-api/tests/common/mod.rs"]
mod common;
// ponytail: the API and DB helpers each load the DB reaper; merge them if one more helper starts sharing.
#[allow(clippy::duplicate_mod)]
#[path = "../../../crates/octipus-db/tests/common/mod.rs"]
mod db_common;
#[path = "../../../crates/octipus-models/tests/common/fake_provider.rs"]
mod fake_provider;
#[path = "../../../crates/octipus-tools/tests/common/saved.rs"]
mod saved;
mod server;

mod code_symbols;
mod crashes;
mod cron_startup;
mod embedded;
mod long_run;
mod ops_parity;
mod permissions;
mod plugin_build_check;
mod plugin_signing_cli;
mod process;
mod upgrade_from_node;
