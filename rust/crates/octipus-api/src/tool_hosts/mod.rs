//! The API-side hosts of tool groups whose logic lives in `octipus-tools`
//! (declared from `turn_tools.rs`, which builds the groups).

pub(crate) mod artifacts_toolbox;
pub(crate) mod cases;
pub(crate) mod connections;
pub(crate) mod email;
pub(crate) mod inline_ui;
pub(crate) mod mcp_admin;
pub(crate) mod protection;
pub(crate) mod records;
pub(crate) mod repo_registry;
pub(crate) mod route;
