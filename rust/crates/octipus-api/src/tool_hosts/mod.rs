//! The API-side hosts of tool groups whose logic lives in `octipus-tools`
//! (declared from `turn_tools.rs`, which builds the groups).

pub(crate) mod artifacts;
pub(crate) mod artifacts_toolbox;
pub(crate) mod audio;
pub(crate) mod browser_ext;
pub(crate) mod cases;
pub(crate) mod companion;
pub(crate) mod connections;
pub(crate) mod email;
pub(crate) mod inline_ui;
pub(crate) mod mcp_admin;
pub(crate) mod plugin_dev;
pub(crate) mod project_connections;
pub(crate) mod protection;
pub(crate) mod records;
pub(crate) mod repo_registry;
pub(crate) mod route;
pub(crate) mod skill_distill;
pub(crate) mod visual;
pub(crate) mod voice;
