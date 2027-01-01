//! Built-in tools (Node's `src/tools/*`) and the parts of the tool executor
//! (`src/core/tool-executor.ts`, `src/tools/base-tool.ts`) that shape a call
//! and its result. Plan §5 Phase 3, wave 1; this item ports `filesystem`.
//!
//! A tool group answers a call with `Ok(result)` (a JSON value, which may
//! itself be `{ "error": … }` as Node's handlers return it) or a
//! [`ToolError`] (Node's thrown errors). [`call`] runs only the checks that
//! precede `BaseTool.executeWithMiddleware`; [`middleware::dispatch`] runs
//! the whole registered `execute` (permission, approval, audit, recovery).

pub mod approval;
pub mod article;
pub mod artifacts;
pub mod browser;
pub mod browser_ext;
#[cfg(unix)]
pub mod cli_agent;
pub mod codemode;
pub mod companion;
pub mod credential_redaction;
pub mod cron_date;
pub mod data;
pub mod diff;
pub mod docker;
pub mod documents;
pub mod egress_policy;
pub mod egress_proxy;
pub mod email_processor;
pub mod environment;
pub mod filesystem;
pub mod flow_guard;
pub mod format;
pub mod git;
pub mod github;
pub mod google_workspace;
pub mod heavy;
#[cfg(test)]
mod hostile;
pub mod html_tree;
pub mod imagegen;
mod js_regex;
pub mod knowledge;
pub mod mail;
pub mod mcp_client;
pub mod messaging;
pub mod microsoft365;
pub mod middleware;
pub mod monitor;
pub mod own_address;
pub mod paths;
pub mod permissions;
pub mod plan;
pub mod product_docs;
pub mod profiles;
pub mod pseudonymize;
pub mod read_only_turn;
pub mod recovery;
pub mod remote_fs;
pub mod repos;
pub mod run_grants;
pub mod run_profile;
pub mod save;
pub mod scheduling;
pub mod scorers;
pub mod session_level;
pub mod session_processes;
pub mod session_prs;
pub mod shell;
pub mod space_route;
pub mod spill;
pub mod task_state;
pub mod tool_media;
pub use octipus_agent::turn_media;
pub mod vision;
pub mod visual;
pub mod voice;
pub mod websearch;
pub mod workspace_fs;
pub mod workspace_snapshot;
pub mod yaml;

use serde_json::{Map, Value};

pub use artifacts::{ArtifactUrls, Artifacts, ArtifactsHost};
pub use browser::{Browser, BrowserConfig};
pub use browser_ext::BrowserExt;
pub use codemode::Codemode;
pub use data::{Data, DataHost};
pub use docker::{Docker, DockerConfig};
pub use documents::Documents;
pub use email_processor::EmailProcessor;
pub use filesystem::Filesystem;
pub use git::Git;
pub use github::Github;
pub use google_workspace::GoogleWorkspace;
pub use imagegen::ImageGen;
pub use knowledge::{
    BatchEmbedding, FileIndexer, Knowledge, QueryEmbedding, RelevanceDecision, RepoList, Summarize,
    VisibleRepo, index_directory_at, index_file_at,
};
pub use mail::Mail;
pub use messaging::Messaging;
pub use microsoft365::Microsoft365;
pub use monitor::Monitor;
pub use plan::Plan;
pub use profiles::Profiles;
pub use scheduling::{Scheduling, resume_schedule};
pub use shell::{Shell, ShellConfig};
pub use task_state::TaskState;
pub use vision::Vision;
pub use visual::Visual;
pub use voice::Voice;
pub use websearch::{WebSearch, WebSearchConfig};
pub use workspace_fs::{WorkspaceConfig, WorkspaceFs};

/// The fields of Node's `AgentContext` the wave-1 tools read.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Node's context flags
pub struct ToolContext {
    pub agent_id: String,
    pub user_id: String,
    /// Empty for API-driven calls (no session).
    pub session_id: String,
    pub topic: Option<String>,
    pub role: String,
    /// `root`: the user's own agent (`isRootAgent`), whose writes are the
    /// user's and carry no `createdByAgentId`.
    pub root: bool,
    /// `metadata.projectPath`.
    pub project_path: Option<String>,
    /// The workspace row's `files_dir`; `None` = `default` (no workspace).
    pub workspace_segment: Option<String>,
    /// `metadata.pipelineId`: the pipeline a stage worker runs in.
    pub pipeline_id: Option<String>,
    /// `metadata.nodeKey`: the pipeline node of that worker.
    pub node_key: Option<String>,
    /// `space.scope` is set: a guest's turn in a space, which sees the rows
    /// of its own turns only.
    pub own_turns_only: bool,
    /// `workspaceId`: the workspace row the agent runs in (`None` = personal).
    pub workspace_id: Option<String>,
    /// `hasAccountAuthority`: the selected execution environment grants the
    /// owner's account authority (never for a remote trigger).
    pub account_authority: bool,
    /// The selected execution environment is a host one with host services
    /// (Node's `activeHostServiceEnvironment` during a tool call).
    pub host_services: bool,
    /// `getRunContext().runId`: the turn whose media a tool adds to.
    pub run_id: Option<String>,
    /// `funding` (`AgentFunding`): spend budgets apply only with one.
    pub funding: Option<String>,
    /// `modelName`: the agent's `model_config` row name, if known.
    pub model_name: Option<String>,
    /// `context.space` is set: a turn in a shared space (its workspace is
    /// every member's).
    pub in_space: bool,
    /// `context.space`, resolved for the tools that act with an identity
    /// (the space's GitHub token, the member as git author). A tool that
    /// needs it refuses a space turn without it rather than fall back to the
    /// host's identity.
    pub space: Option<environment::SpaceRun>,
    /// `executionEnvironmentFor(context)` with its vault bindings resolved
    /// (`None`: no environment selected, or a space turn).
    pub environment: Option<environment::ExecutionEnvironment>,
    /// `egressRoleChain(metadata)`: the spawn chain's roles, root first. A
    /// call is judged by the egress policy under each of them as well as
    /// under [`Self::role`]. Fill it with [`egress_role_chain`].
    pub egress_role_chain: Vec<String>,
    /// `trigger === 'remote'`: a turn started by a remote (federated) caller.
    pub remote_trigger: bool,
    /// `AgentContext.trigger` (`user` for an owner turn, else `schedule`,
    /// `remote`, …); empty when the call has no turn.
    pub trigger: String,
    /// `audienceFederated`: the turn's audience includes a federated peer.
    pub audience_federated: bool,
    /// `authorizationSource`: what authorized this call (`approval:<id>`,
    /// `rule`, `execution-environment:<id>`, …); set by the dispatcher.
    pub authorization_source: Option<String>,
    /// `metadata.companionAuthorityRevision`: a supervisor turn's settings
    /// revision; a mutation under a newer one is stale.
    pub companion_authority_revision: Option<i64>,
    /// Set once nobody waits for the call any more (its run was cancelled);
    /// filled in by the dispatcher ([`middleware::CallGuard`]).
    pub cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// `egressRoleChain`: the ancestors' roles under the context metadata's
/// `egressRoleChain` key (set by the swarm spawner and pipeline/hook
/// workers), root first; non-string entries are dropped.
#[must_use]
pub fn egress_role_chain(metadata: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    metadata
        .get("egressRoleChain")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// A call that threw in Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// `ToolNotExecutedError`: refused before anything ran (a definite no-op).
    NotExecuted(String),
    /// Any other error: the message Node's `Error` carries.
    Failed(String),
}

impl ToolError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::NotExecuted(m) | Self::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ToolError {}

/// One function of a tool group, as `BaseTool.registerTool` declares it.
#[derive(Debug, Clone)]
pub struct Handler {
    /// Bare name (`read_file`); the model sees `<group>__<name>`.
    pub name: &'static str,
    pub description: &'static str,
    /// `createParameterSchema` output.
    pub parameters: Value,
    /// The manifest permission the call is checked against.
    pub permission_action: &'static str,
}

/// A built-in tool group (Node's `BaseTool` subclass).
pub trait ToolGroup: Send + Sync {
    fn id(&self) -> &'static str;
    fn handlers(&self) -> &[Handler];
    /// The manifest's `permissions` (action, default level, dangerous).
    fn permissions(&self) -> &[permissions::Permission] {
        &[]
    }
    /// The manifest permission this call is checked against
    /// (`permissionAction` may depend on the arguments in Node).
    fn permission_action(&self, handler: &Handler, _args: &Map<String, Value>) -> &'static str {
        handler.permission_action
    }
    /// `firstOffCapability(handler.requires)` as `capabilityOffMessage`: the
    /// refusal of a function whose capability (an embedding model, …) is
    /// off. Answered as a result `{ error }` before the required-argument
    /// check, as Node does.
    fn capability_off(&self, _handler: &Handler) -> Option<String> {
        None
    }
    /// The handler body, after the base checks.
    ///
    /// # Errors
    /// What Node's handler throws.
    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError>;
    /// `effectiveProfileCall`'s arguments: the call as a run permission
    /// profile and a run-wide grant see it (the shell resolves its `cwd`).
    fn profile_args(
        &self,
        _name: &str,
        args: &Map<String, Value>,
        _ctx: &ToolContext,
    ) -> Map<String, Value> {
        args.clone()
    }
}

/// `createParameterSchema`: `(name, type, description, required, default)`.
#[must_use]
pub fn parameter_schema(params: &[(&str, &str, &str, bool, Option<Value>)]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (name, ty, description, req, default) in params {
        let mut prop = Map::new();
        prop.insert("type".into(), Value::from(*ty));
        prop.insert("description".into(), Value::from(*description));
        if let Some(d) = default {
            prop.insert("default".into(), d.clone());
        }
        properties.insert((*name).into(), Value::Object(prop));
        if *req {
            required.push(Value::from(*name));
        }
    }
    serde_json::json!({ "type": "object", "properties": properties, "required": required })
}

/// `missingRequiredParams`: required names the call left out or set to null.
#[must_use]
pub fn missing_required_params(parameters: &Value, args: &Map<String, Value>) -> Vec<String> {
    let Some(required) = parameters.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    required
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| args.get(*n).is_none_or(Value::is_null))
        .map(str::to_owned)
        .collect()
}

/// A handler call through `BaseTool`'s checks that precede the middleware:
/// unknown name, then the schema's `required` list (answered as a result
/// `{ error }`, as Node does), then the handler.
///
/// # Errors
/// What the handler throws.
pub fn call(
    group: &dyn ToolGroup,
    name: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let Some(handler) = group.handlers().iter().find(|h| h.name == name) else {
        return Ok(
            serde_json::json!({ "error": format!("Tool '{}__{name}' not found", group.id()) }),
        );
    };
    if let Some(off) = group.capability_off(handler) {
        return Ok(serde_json::json!({ "error": off }));
    }
    let missing = missing_required_params(&handler.parameters, args);
    if !missing.is_empty() {
        let s = if missing.len() > 1 { "s" } else { "" };
        return Ok(
            serde_json::json!({ "error": format!("Missing required parameter{s}: {}", missing.join(", ")) }),
        );
    }
    group.run(name, args, ctx)
}

/// JavaScript truthiness of a JSON value.
#[must_use]
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}
