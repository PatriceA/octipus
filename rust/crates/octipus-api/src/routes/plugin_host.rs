//! `/api/plugin-host/*` (src/api/routes/plugin-host.ts): the host API of
//! plugin packages (P3r-c `8d3ae201`, absorbed by 292b58ab), and the host
//! API tokens a package's tool call carries (src/plugins/packages/host-api.ts).

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::AppState;
use crate::pipeline::Failure;
use crate::plugin_runtime::PluginRuntime;

/// What started a call (`HostCallKind`): only calls a user started carry a token.
#[allow(dead_code)] // filled by P3r-c in this module
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostCallKind {
    Agent,
    Command,
    Page,
    Dashboard,
    Native,
}

/// The calling context of one tool call (`AgentContext` as `issueHostCallMeta` reads it).
#[allow(dead_code)] // filled by P3r-c in this module
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostCallContext<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) workspace_id: Option<&'a str>,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) kind: HostCallKind,
}

/// Revokes the call's token when dropped (`release`).
#[derive(Debug, Default)]
pub(crate) struct HostTokenRelease;

/// `issueHostCallMeta`: the `host` grant for `PluginServers::call`
/// (`{token, expiresAt, scopes}`) and its release, or `None` when the call
/// gets no token.
#[allow(clippy::unused_async, dead_code)] // filled by P3r-c in this module
pub(crate) async fn issue_host_call_meta(
    _state: &Arc<AppState>,
    _rt: &PluginRuntime,
    _package: &str,
    _tool: &str,
    _ctx: &HostCallContext<'_>,
) -> Result<Option<(Map<String, Value>, HostTokenRelease)>, Failure> {
    Ok(None)
}
