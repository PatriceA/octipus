//! The crate's one integration test binary: each `tests/*.rs` file is a
//! module here, so the dependency graph links once instead of per file.
// The shared helpers below were covered by each file's own allow before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod auth_fixtures;
mod boundaries;
mod fixtures;
mod passkey_registration;
mod saml_sp_requests;
