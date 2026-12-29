//! The web app clicked through in a real browser, against a running Octipus
//! with nothing invented. `scripts/web-live.sh` starts the server, the scripted
//! model and the plugin folders, and runs these tests one after the other.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod browser;
mod chat;
mod files;
mod nightly_long_chat;
mod nightly_schedule;
mod notes;
mod pipelines;
mod plugins;
mod secrets;
mod settings;
mod space_connections;
mod todos;
mod two_users;
