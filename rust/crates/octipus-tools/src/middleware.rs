//! A tool call through `BaseTool`'s registered `execute` and
//! `executeWithMiddleware` (src/tools/base-tool.ts): the credential boundary,
//! the required-parameter check, the permission check and approval route,
//! the `permission_granted` audit row, the action-recovery journal for a
//! mutation, the handler, and the run-log row of `tool:after`.
//!
//! Scope (plan item 3e-2). A [`Caller`] is a personal-workspace agent;
//! callers that need more are not served here:
//!
//! - space and room scope and federation (`routeApprovalFor`'s space
//!   branch) are native for a caller with [`Caller::space`]
//!   ([`crate::space_route`]); a caller in a shared workspace without one
//!   is denied, as Node denies one without a space scope. The turn executor's flow guard is native
//!   ([`crate::flow_guard`], when [`Caller::flow`] is set): the session's
//!   live label, its group-channel audience and e-mail runs, the approval's
//!   recorded consent rechecked before the handler runs;
//! - execution environments are native: the caller resolves the selected
//!   one per call ([`Caller::environment`], [`ToolContext::environment`]);
//!   its automatic approval and background policy apply in
//!   [`route_approval`], a host integration is refused in an SSH or
//!   host-services-less environment, and `askStillAuthorized` rechecks the
//!   policy's grant before the handler runs;
//! - pipeline grants are native ([`crate::run_grants`]): a call approved for
//!   this stage (`isApprovedCall`), the run permission profile, a person's
//!   approval remembered run-wide (`rememberRunDecision`), the overnight
//!   profile's recorded denials, and `askStillAuthorized` before the
//!   handler runs. The companion's grants are native too
//!   ([`crate::companion`]: coordination, activation, a maintenance
//!   session's or companion goal's delegated profile);
//! - extension hooks (`tool:before`/`tool:after` subscribers other than the
//!   run log; the native route hands every install that may hold one to
//!   Node), module gates (no wave-1 group has one),
//!   egress coverage (no wave-1 group is in `UNJUDGED_EGRESS`) and metrics.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::companion;
use crate::flow_guard;
use crate::permissions::{self, Level, Rules, Scope};
use crate::recovery::{self, Outcome};
use crate::run_grants;
use crate::run_profile::{
    Call, ExecutionScope, profile_allows, profile_explicitly_allows, profile_mismatch,
};
use crate::{ToolContext, ToolError, ToolGroup, missing_required_params};

/// The fields of Node's `AgentContext` the dispatch reads.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub agent_id: String,
    pub user_id: String,
    /// Empty for API-driven calls (no session).
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub role: String,
    pub root: bool,
    /// `None`: Node's legacy fallback (only the root can be asked).
    pub attended: Option<bool>,
    /// `AgentTrigger` (`user`, `remote`, `listen`, …).
    pub trigger: String,
    pub metadata: Map<String, Value>,
    /// The raw `security.companionMaintenance` setting (`None`: not
    /// configured, so no maintenance grant).
    pub companion_maintenance: Option<Value>,
    /// The turn executor's flow guard (`applyFlowGuard`, `observeFlow`)
    /// with `agent.flowGuard` and the run's channel. `None`: a path Node
    /// runs through `BaseTool` alone (`/api/tools`), which has none.
    pub flow: Option<crate::flow_guard::Mode>,
    /// `executionEnvironmentFor(context)`, resolved by the caller for this
    /// call (`None`: none selected, or a space turn).
    pub environment: Option<EnvironmentPolicy>,
    /// Re-resolves `executionEnvironmentFor(context)` for the recheck just
    /// before the handler (`askStillAuthorized`). `None`: [`Self::environment`]
    /// stands (no live source, e.g. `/api/tools` and tests).
    pub environment_now: Option<EnvironmentLookup>,
    /// `context.space`: the caller runs in this shared space as its
    /// requester ([`crate::space_route`]). `None` in a shared workspace is
    /// denied (built without a space scope).
    pub space: Option<crate::space_route::SpaceScope>,
    /// The process's permission manager, which an ASK is put through
    /// ([`crate::approval`]).
    pub permissions: Option<Arc<octipus_agent::permissions::PermissionManager>>,
}

/// A live `executionEnvironmentFor(context)`; an error refuses the call.
#[derive(Clone)]
pub struct EnvironmentLookup(
    pub  Arc<
        dyn Fn() -> futures_util::future::BoxFuture<
                'static,
                Result<Option<EnvironmentPolicy>, String>,
            > + Send
            + Sync,
    >,
);

impl std::fmt::Debug for EnvironmentLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvironmentLookup")
    }
}

impl Caller {
    /// This caller with its environment resolved now.
    ///
    /// # Errors
    /// The lookup refuses (removed, disabled or ambiguous environment).
    pub async fn with_environment_now(&self) -> Result<Self, String> {
        let Some(lookup) = &self.environment_now else {
            return Ok(self.clone());
        };
        let environment = (lookup.0)().await?;
        Ok(Self {
            environment,
            ..self.clone()
        })
    }
}

/// What the approval route and the dispatch read of the selected execution
/// environment (src/shared/execution-environment.ts).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // the profile's own flags
pub struct EnvironmentPolicy {
    pub id: String,
    /// `revision` as JavaScript prints it (part of the grant's source).
    pub revision: String,
    /// `authority === 'account'`.
    pub account: bool,
    /// `approval === 'automatic'`.
    pub approval_automatic: bool,
    /// `background`: `automatic`, `ask` or `deny`.
    pub background: String,
    pub network: bool,
    pub allow_data_transfer: bool,
    /// `backend === 'ssh'`.
    pub ssh: bool,
    pub host_services: bool,
}

impl EnvironmentPolicy {
    /// From a parsed `security.executionEnvironments` entry.
    #[must_use]
    pub fn from_profile(profile: &Value) -> Self {
        let s = |k: &str| profile.get(k).and_then(Value::as_str).unwrap_or_default();
        let b = |k: &str| profile.get(k) == Some(&Value::Bool(true));
        Self {
            id: s("id").to_owned(),
            revision: match profile.get("revision") {
                None => "undefined".into(),
                Some(Value::String(r)) => r.clone(),
                Some(r) => r.to_string(),
            },
            account: s("authority") == "account",
            approval_automatic: s("approval") == "automatic",
            background: s("background").to_owned(),
            network: b("network"),
            allow_data_transfer: b("allowDataTransfer"),
            ssh: s("backend") == "ssh",
            host_services: b("hostServices"),
        }
    }

    /// The `source` of a call this environment's policy approved.
    #[must_use]
    pub fn source(&self) -> String {
        format!("execution-environment:{}:{}", self.id, self.revision)
    }
}

/// Tool ids whose manifest says `execution: { kind: 'host' }`: they run on
/// this server, never in the selected environment.
const HOST_TOOLS: [&str; 2] = ["docker", "plugin-dev"];

/// What a dispatch throws in Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// `ToolNotExecutedError` (incl. `ToolPolicyRefusalError`): nothing ran.
    NotExecuted(String),
    /// `ApprovalBlockedError` (`code: approval_required`).
    ApprovalBlocked(String),
    /// `RecoveryReviewRequiredError`.
    RecoveryReview(String),
    /// Any other error.
    Failed(String),
}

impl DispatchError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::NotExecuted(m)
            | Self::ApprovalBlocked(m)
            | Self::RecoveryReview(m)
            | Self::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for DispatchError {}

impl From<ToolError> for DispatchError {
    fn from(e: ToolError) -> Self {
        match e {
            ToolError::NotExecuted(m) => Self::NotExecuted(m),
            ToolError::Failed(m) => Self::Failed(m),
        }
    }
}

/// `ApprovalRoute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Execute,
    AskHuman,
    Deny,
    Blocked,
}

/// `RoutedApproval`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    pub route: Route,
    pub level: Level,
    pub reason: Option<String>,
    pub source: Option<String>,
}

/// `canPromptHuman`.
fn can_prompt(caller: &Caller) -> bool {
    caller.attended.unwrap_or(caller.root)
}

/// `routeApproval` (approval-policy.ts) without `unattendedDenyActions`.
fn route_level(level: Level, attended: bool) -> (Route, Option<&'static str>) {
    match level {
        Level::Deny => (Route::Deny, Some("action is not allowed")),
        Level::Allow => (Route::Execute, None),
        Level::Ask if attended => (Route::AskHuman, None),
        Level::Ask => (
            Route::Blocked,
            Some(
                "Approval required, but this run has no approval channel. Configure a scoped permission before restarting the action.",
            ),
        ),
    }
}

/// `isSharedWorkspaceId`.
async fn shared_workspace(db: &PgPool, id: Option<&str>) -> Result<bool, sqlx::Error> {
    let Some(id) = id.filter(|i| crate::workspace_fs::is_real_user_id(i)) else {
        return Ok(false);
    };
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM workspaces WHERE id = $1::uuid LIMIT 1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(kind.as_deref() == Some("shared"))
}

/// The call a decision is about (`SpaceToolCall`), with
/// `effectiveProfileCall`'s arguments (`scoped_args`) for the run profile
/// and run-wide grants.
#[derive(Debug, Clone, Default)]
pub struct ApprovalCall {
    pub tool_id: String,
    pub action: String,
    pub tool_name: Option<String>,
    pub args: Option<Map<String, Value>>,
    pub scoped_args: Map<String, Value>,
    /// An administrator approved the tool as one that only reads.
    pub approved_read: bool,
    /// A person confirms each call: only a grant for exactly this one, no
    /// policy or profile, stands in for that.
    pub each_call: bool,
}

impl ApprovalCall {
    /// A call without arguments (no grant can name it).
    #[must_use]
    pub fn bare(tool_id: &str, action: &str) -> Self {
        Self {
            tool_id: tool_id.into(),
            action: action.into(),
            ..Self::default()
        }
    }

    fn call(&self) -> Call {
        Call {
            tool_id: self.tool_id.clone(),
            tool_name: self.tool_name.clone(),
            action: self.action.clone(),
            args: self.args.clone(),
        }
    }

    fn scoped(&self) -> Call {
        Call {
            args: Some(self.scoped_args.clone()),
            ..self.call()
        }
    }
}

/// `routeApprovalFor` for a caller outside a space (see the module docs),
/// with the pipeline grants: a call the person approved for this stage
/// (`isApprovedCall`), the run permission profile (`runPermissionProfile`,
/// `profileAllows`), and the overnight profile's recorded denials.
///
/// # Errors
/// A database failure.
#[allow(clippy::too_many_lines)] // Node's `routeApprovalFor` steps, in Node's order
pub async fn route_approval(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    level: Level,
    reason: Option<String>,
    source: Option<String>,
) -> Result<Routed, DispatchError> {
    let (tool_id, action) = (call.tool_id.as_str(), call.action.as_str());
    let space = caller.space.as_ref();
    if space.is_none()
        && shared_workspace(db, caller.workspace_id.as_deref())
            .await
            .map_err(|e| DispatchError::Failed(e.to_string()))?
    {
        return Ok(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some("this agent has no space scope, so nothing may run in the space".into()),
            source: Some("space-role".into()),
        });
    }
    if let Some(reason) =
        run_grants::open_question_refusal(db, caller, tool_id, action, call.args.as_ref()).await
    {
        return Ok(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some(reason),
            source: Some("open-question".into()),
        });
    }
    let remote = caller.trigger == "remote";
    let flow_guard = source.as_deref() == Some("flow-guard");
    let pipeline = |level| Routed {
        route: Route::Execute,
        level,
        reason: None,
        source: Some("pipeline-approval".into()),
    };
    let (mut level, mut reason, mut source) = (level, reason, source);
    if let Some(sp) = space
        && let Some(denied) =
            crate::space_route::step(db, caller, sp, call, &mut level, &mut reason, &mut source)
                .await?
    {
        return Ok(denied);
    }
    let environment = caller
        .environment
        .as_ref()
        .filter(|_| !remote && space.is_none());
    let background = !can_prompt(caller);
    if let Some(env) = environment
        && let Some(denied) = environment_step(
            env,
            call,
            background,
            flow_guard,
            &mut level,
            &mut reason,
            &mut source,
        )
    {
        return Ok(denied);
    }
    let can_request_background_approval = environment.is_some_and(|e| e.background == "ask")
        && !caller.session_id.is_empty()
        && !(caller.trigger == "monitor" && caller.attended == Some(false));
    let attended = !background || can_request_background_approval;
    let (route, why) = route_level(level, attended);
    // The user already approved this exact call for this stage: only a
    // plain policy ASK (a DENY never gets here).
    if matches!(route, Route::AskHuman | Route::Blocked)
        && !remote
        && space.is_none()
        && run_grants::is_approved_call(db, caller, &call.call(), &call.scoped_args, flow_guard)
            .await
    {
        return Ok(pipeline(level));
    }
    if remote && route == Route::AskHuman {
        return Ok(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some(format!(
                "{tool_id}.{} needs an approval, and this turn was asked for from another install: a host member must run this",
                call.tool_name.as_deref().unwrap_or(action)
            )),
            source: Some("space-role".into()),
        });
    }
    let space_call = octipus_agent::swarm::SpaceToolCall {
        tool_id,
        action,
        tool_name: call.tool_name.as_deref(),
    };
    if space.is_some()
        && matches!(route, Route::Execute | Route::AskHuman)
        && octipus_agent::swarm::personal_source_read(&space_call)
    {
        // Fail closed: a personal read whose private taint was not stored
        // would leave later egress unguarded.
        if !crate::flow_guard::observe_private(db, &caller.session_id, tool_id, action).await {
            return Err(DispatchError::NotExecuted(format!(
                "{tool_id}.{action} reads personal data, and the session's flow label could not be recorded; nothing ran"
            )));
        }
    }
    if space.is_none()
        && !call.each_call
        && let Some(granted) = companion_grant(db, caller, call, level, flow_guard).await?
    {
        return Ok(granted);
    }
    if level == Level::Ask
        && !remote
        && let Some(run) = run_grants::run_permission_profile(db, caller).await
    {
        let scoped = call.scoped();
        let space_source = matches!(
            source.as_deref(),
            Some("space-flow" | "space-room" | "space-federated")
        );
        let allowed = space.is_none()
            && !space_source
            // The grant for exactly this call was looked for above.
            && !call.each_call
            && if flow_guard {
                profile_explicitly_allows(&run.profile, &scoped)
            } else {
                profile_allows(&run.profile, &scoped)
                    || run_grants::is_approved_call(
                        db,
                        caller,
                        &call.call(),
                        &call.scoped_args,
                        false,
                    )
                    .await
            };
        if allowed {
            return Ok(pipeline(level));
        }
        if run.profile.overnight {
            return Ok(overnight_denial(db, &run, call, level, reason.as_deref(), source).await);
        }
    }
    if level == Level::Deny
        && space.is_none()
        && let Some(run) = run_grants::run_permission_profile(db, caller).await
        && run.profile.overnight
    {
        let mut entry = json!({ "toolId": tool_id, "action": action });
        if let Some(c) = call.args.as_ref().and_then(|a| a.get("command")) {
            entry["command"] = c.clone();
        }
        entry["reason"] = json!(reason.as_deref().unwrap_or("Denied by existing policy"));
        entry["at"] = json!(now_iso());
        record_denial(db, &run.pipeline_id, &entry).await?;
    }
    Ok(Routed {
        route,
        level,
        reason: reason.or_else(|| why.map(str::to_owned)),
        source,
    })
}

/// Why a background change is refused in a "Read only" environment.
pub(crate) const READ_ONLY_BACKGROUND: &str =
    "This environment does not allow background changes. Open Settings → Environments & Access.";

/// `routeApprovalFor`'s execution-environment step: the owner's automatic
/// approval (attended) or background policy (unattended), never for a
/// remote turn (the caller filters). A flow-guard ask passes only an
/// environment with network and data transfer allowed. `Some`: the
/// background policy refuses the write.
fn environment_step(
    env: &EnvironmentPolicy,
    call: &ApprovalCall,
    background: bool,
    flow_guard: bool,
    level: &mut Level,
    reason: &mut Option<String>,
    source: &mut Option<String>,
) -> Option<Routed> {
    if *level == Level::Deny && !(env.account && source.as_deref() == Some("manifest")) {
        return None;
    }
    let read = call.approved_read
        || octipus_agent::swarm::is_read_call(&octipus_agent::swarm::SpaceToolCall {
            tool_id: &call.tool_id,
            action: &call.action,
            tool_name: call.tool_name.as_deref(),
        });
    if background && env.background == "deny" && !read {
        return Some(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some(READ_ONLY_BACKGROUND.into()),
            source: Some("space-role".into()),
        });
    }
    let automatic = if background {
        env.background == "automatic"
    } else {
        env.approval_automatic
    };
    if automatic && !call.each_call && (!flow_guard || (env.network && env.allow_data_transfer)) {
        *level = Level::Allow;
        *source = Some(env.source());
        *reason = Some("Owner-approved environment policy".into());
    }
    None
}

/// The companion's grants of a plain ASK (`routeApprovalFor`, after the
/// remote-turn denial): owner-enabled coordination (not for a flow-guard
/// ask), a maintenance session's activation, and the delegated profile of
/// a maintenance session or companion goal, which must explicitly allow
/// the call.
///
/// # Errors
/// A maintenance call whose working directory is outside the roots.
async fn companion_grant(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    level: Level,
    flow_guard: bool,
) -> Result<Option<Routed>, DispatchError> {
    if level != Level::Ask || caller.trigger == "remote" {
        return Ok(None);
    }
    let grant = |source: &str| {
        Some(Routed {
            route: Route::Execute,
            level,
            reason: None,
            source: Some(source.into()),
        })
    };
    let plain = call.call();
    if !flow_guard && companion::coordination_allowed(db, caller, &plain).await {
        return Ok(grant("companion-coordination"));
    }
    if companion::activation_allowed(db, caller, &plain).await {
        return Ok(grant("companion-activation"));
    }
    Ok(if delegated_allows(db, caller, call).await? {
        grant("companion-goal")
    } else {
        None
    })
}

/// The delegated profile of a maintenance session, else of a companion
/// goal, explicitly allows this call.
///
/// # Errors
/// A maintenance call whose working directory is outside the roots.
async fn delegated_allows(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
) -> Result<bool, DispatchError> {
    let plain = call.call();
    Ok(
        if let Some(m) = companion::maintenance_profile(db, caller).await {
            let scoped = companion::maintenance_profile_call(&m.runtime, &plain)
                .map_err(DispatchError::Failed)?;
            profile_explicitly_allows(&m.profile, &scoped)
        } else if let Some(g) = companion::goal_profile(db, caller).await {
            // `effectiveProfileCall(companionExecutionCall(call))`: a native
            // shell call carries its resolved arguments in `scoped_args`.
            let scoped = if plain.tool_id == "companion" {
                companion::execution_call(&plain)
            } else {
                call.scoped()
            };
            profile_explicitly_allows(&g.profile, &scoped)
        } else {
            false
        },
    )
}

/// `askStillAuthorized` for a companion grant (`source`): the same grant
/// must still decide this call now (`flow_guard`: the recheck's source is
/// the flow guard, which coordination never covers). Any other source, or
/// a refused working directory, does not hold.
async fn companion_grant_holds(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    source: &str,
    flow_guard: bool,
) -> bool {
    if caller.trigger == "remote" {
        return false;
    }
    let plain = call.call();
    match source {
        "companion-activation" => companion::activation_allowed(db, caller, &plain).await,
        "companion-coordination" => {
            !flow_guard && companion::coordination_allowed(db, caller, &plain).await
        }
        "companion-goal" => delegated_allows(db, caller, call).await.unwrap_or(false),
        _ => false,
    }
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn record_denial(db: &PgPool, pipeline_id: &str, entry: &Value) -> Result<(), DispatchError> {
    run_grants::append_run_metadata(db, pipeline_id, "deniedRequests", entry)
        .await
        .map_err(|e| failed(&e))
}

/// The overnight profile's refusal of an ASK it does not cover, recorded on
/// the pipeline for the morning summary (`deniedRequests`).
async fn overnight_denial(
    db: &PgPool,
    run: &run_grants::Run,
    call: &ApprovalCall,
    level: Level,
    reason: Option<&str>,
    source: Option<String>,
) -> Routed {
    let scoped = call.scoped();
    let mismatch = if source.as_deref() == Some("flow-guard")
        && run.profile.execution_scope != ExecutionScope::Run
    {
        format!(
            "flow guard requires consent for this command or its verification target: {}; command-family approval is insufficient",
            reason.unwrap_or("data egress")
        )
    } else {
        profile_mismatch(&run.profile, &scoped)
    };
    let revision = run.profile.revision();
    let approved_at = run
        .metadata
        .get("permissionProfile")
        .and_then(|p| p.get("approvedAt"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let detail = format!(
        "Outside the approved overnight profile: {mismatch}. Approval: {approved_at}; pipeline {}, profile revision {revision}.",
        run.pipeline_id
    );
    let mut entry = json!({ "toolId": call.tool_id, "action": call.action });
    if let Some(c) = call.args.as_ref().and_then(|a| a.get("command")) {
        entry["command"] = c.clone();
    }
    if let Some(cwd) = call.scoped_args.get("cwd") {
        entry["cwd"] = cwd.clone();
    }
    if let Some(s) = &source {
        entry["decisionSource"] = json!(s);
    }
    entry["profileRevision"] = json!(revision);
    entry["reason"] = json!(detail);
    entry["at"] = json!(now_iso());
    // Denied either way; Node's failed append throws, which also runs nothing.
    if let Err(err) = record_denial(db, &run.pipeline_id, &entry).await {
        tracing::error!(%err, pipeline_id = run.pipeline_id, "Overnight denial could not be recorded");
    }
    Routed {
        route: Route::Deny,
        level,
        reason: Some(format!(
            "{detail} Not executed. This denial was recorded for the morning summary; do not bypass it."
        )),
        source: Some("pipeline-profile".into()),
    }
}

/// `askStillAuthorized` for an ASK that runs on a pipeline grant
/// (`pipeline-approval`): the grant or the profile must still cover the
/// call when it executes.
async fn pipeline_grant_holds(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    flow_guard: bool,
) -> bool {
    if run_grants::is_approved_call(db, caller, &call.call(), &call.scoped_args, flow_guard).await {
        return true;
    }
    run_grants::run_permission_profile(db, caller)
        .await
        .is_some_and(|run| {
            if flow_guard {
                profile_explicitly_allows(&run.profile, &call.scoped())
            } else {
                profile_allows(&run.profile, &call.scoped())
            }
        })
}

/// The arguments the flow guard judges: an MCP call's own arguments.
fn flow_args<'a>(
    id: &str,
    name: &str,
    args: &'a Map<String, Value>,
) -> Option<&'a Map<String, Value>> {
    if id == "mcp" && name == "mcp_call_tool" {
        args.get("arguments").and_then(Value::as_object)
    } else {
        Some(args)
    }
}

/// `assertNoCredentialTemplates`.
pub(crate) fn credential_template(v: &Value) -> bool {
    template_field(v, "", &|_| false).is_some()
}

/// `/\{\{\s*secret\s*:/i` or `/\$\{\s*vault\s*\./i` (ASCII case folding).
fn template_text(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    let ws = |s: &str| {
        s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
            .to_owned()
    };
    let hit = |open: &str, word: &str, close: char| {
        l.match_indices(open).any(|(i, _)| {
            ws(&l[i + open.len()..])
                .strip_prefix(word)
                .is_some_and(|r| ws(r).starts_with(close))
        })
    };
    hit("{{", "secret", ':') || hit("${", "vault", '.')
}

/// The path (`command`, `env.TOKEN`, `items[0].touches[1]`) of the first
/// key or string holding a vault template, skipping the subtrees under keys
/// `quotable` accepts.
fn template_field(v: &Value, at: &str, quotable: &dyn Fn(&str) -> bool) -> Option<String> {
    match v {
        Value::String(s) => template_text(s).then(|| at.to_owned()),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, v)| template_field(v, &format!("{at}[{i}]"), quotable)),
        Value::Object(o) => o.iter().find_map(|(k, v)| {
            let path = if at.is_empty() {
                k.clone()
            } else {
                format!("{at}.{k}")
            };
            if template_text(k) {
                Some(path)
            } else if quotable(k) {
                None
            } else {
                template_field(v, &path, quotable)
            }
        }),
        _ => None,
    }
}

/// Known issue #83 (accepted deviation from Node's `assertNoCredentialTemplates`,
/// which refuses a match anywhere): plan item prose (titles, details,
/// acceptance criteria, notes) is stored for people and agents to read and is
/// never interpolated or handed to a tool, so it may quote the syntax.
fn quotable(tool_id: &str, name: &str) -> fn(&str) -> bool {
    fn prose(key: &str) -> bool {
        matches!(key, "title" | "detail" | "acceptance" | "notes")
    }
    fn none(_: &str) -> bool {
        false
    }
    if tool_id == "plan" && matches!(name, "add_items" | "update_item") {
        prose
    } else {
        none
    }
}

/// The credential-boundary refusal for the arguments of `<tool_id>__<name>`,
/// naming the argument that matched; `None` when they may run.
#[must_use]
pub fn credential_refusal(tool_id: &str, name: &str, args: &Map<String, Value>) -> Option<String> {
    let quotable = quotable(tool_id, name);
    template_field(&Value::Object(args.clone()), "", &quotable)
        .map(|field| format!("{CREDENTIAL_REFUSAL} Matched argument: {field}."))
}

pub const CREDENTIAL_REFUSAL: &str = "Vault interpolation is disabled in general tool arguments and persisted content. Policy credential-boundary blocks general interpolation. Use connections__list and connections__request (or connections__git_fetch/git_push) with a configured connection name; MCP credentials belong in operator-configured credentialConnection bindings. If no profile exists, report missing connection configuration rather than invalid credentials; do not put credential values in commands, files, URLs, plans or notes.";

/// `auditRepository.log`.
pub(crate) async fn audit(
    db: &PgPool,
    user: &str,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    session: Option<&str>,
    details: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
         VALUES ($1, $2::audit_action, $3, $4, $5::uuid, $6::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(session)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// The run log's `tool:after` subscriber (`toolCallEvent`): one row per
/// dispatch of a session (argument names only). Never fails the call.
async fn run_log(
    db: &PgPool,
    caller: &Caller,
    subject: &str,
    status: &str,
    duration_ms: u128,
    args: &Map<String, Value>,
) {
    if !crate::workspace_fs::is_real_user_id(&caller.session_id) {
        return;
    }
    let payload = json!({ "status": status, "durationMs": duration_ms, "role": caller.role, "args": args.keys().collect::<Vec<_>>() });
    let inserted = sqlx::query(
        "INSERT INTO run_events (run_id, subject, subject_id, parent_subject_id, event, payload)
         VALUES ($1::uuid, 'tool', $2, NULL, 'tool_call', $3::jsonb)",
    )
    .bind(&caller.session_id)
    .bind(subject)
    .bind(payload.to_string())
    .execute(db)
    .await;
    if let Err(err) = inserted {
        tracing::error!(%err, "run-log append failed — continuing (the log is an aid, not the critical path)");
    }
}

fn failed(e: &sqlx::Error) -> DispatchError {
    DispatchError::Failed(e.to_string())
}

/// A permission check of this call.
async fn checked(
    db: &PgPool,
    rules: &Rules,
    caller: &Caller,
    group: &dyn ToolGroup,
    action: &str,
    args: &Map<String, Value>,
    revalidate: bool,
) -> Result<permissions::Check, DispatchError> {
    let scope = Scope {
        user_id: caller.user_id.clone(),
        session_id: caller.session_id.clone(),
        workspace_id: caller.workspace_id.clone(),
        email: caller.flow.is_some_and(|f| f.email),
        account_authority: caller.trigger != "remote"
            && caller.environment.as_ref().is_some_and(|e| e.account),
    };
    let manifest = group.permissions().iter().find(|p| p.action == action);
    permissions::check(
        db,
        rules,
        &scope,
        group.id(),
        action,
        args,
        manifest,
        revalidate,
    )
    .await
    .map_err(DispatchError::Failed)
}

/// Run the handler on the blocking pool (file I/O is synchronous).
/// What a handler's own calls of another group's registered `execute`
/// ([`nested_dispatch`]) run under: the outer call's dispatch.
#[derive(Clone)]
struct Nest {
    db: PgPool,
    rules: Rules,
    caller: Caller,
}

thread_local! {
    static NEST: std::cell::RefCell<Option<Nest>> = const { std::cell::RefCell::new(None) };
}

/// Marks the call it was made for as cancelled when it is dropped: a handler
/// runs on its own thread, which dropping the call does not stop.
pub struct CallGuard(Arc<AtomicBool>);

impl CallGuard {
    #[must_use]
    pub fn new(ctx: &mut ToolContext) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        ctx.cancelled = Some(Arc::clone(&flag));
        Self(flag)
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn run_handler(
    nest: Nest,
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let (group, args, mut ctx, name) = (
        Arc::clone(group),
        args.clone(),
        ctx.clone(),
        name.to_owned(),
    );
    let _guard = CallGuard::new(&mut ctx);
    tokio::task::spawn_blocking(move || {
        NEST.with(|n| *n.borrow_mut() = Some(nest));
        let result = group.run(&name, &args, &ctx);
        NEST.with(|n| *n.borrow_mut() = None);
        result
    })
    .await
    .unwrap_or_else(|e| Err(ToolError::Failed(e.to_string())))
}

/// `registry.get(id).getTool(name).execute(args, context)` from inside a
/// handler: the whole middleware again, as the outer call's caller. Only
/// valid on the thread a dispatched handler runs on.
///
/// # Errors
/// What the nested dispatch throws (its kind kept as far as [`ToolError`]
/// has one), or no dispatch is in progress on this thread.
pub async fn nested_dispatch(
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let Some(nest) = NEST.with(|n| n.borrow().clone()) else {
        return Err(ToolError::Failed(format!(
            "{}.{name} called outside a tool dispatch",
            group.id()
        )));
    };
    // ponytail: approval-blocked and recovery-review kinds become plain
    // failures here; carry DispatchError through ToolError if a caller
    // must tell them apart.
    dispatch(&nest.db, &nest.rules, group, name, args, &nest.caller, ctx)
        .await
        .map_err(|e| match e {
            DispatchError::NotExecuted(m) => ToolError::NotExecuted(m),
            other => ToolError::Failed(other.message().to_owned()),
        })
}

const CHANGED: &str =
    "Permission changed before tool execution; obtain action authorization again.";

/// One call of `<group>__<name>`: Node's registered `execute`. An attended
/// ASK blocks until the person answers the `permission_requests` row.
///
/// An unknown name and missing required arguments answer `Ok({ error })`,
/// as in Node; everything Node throws is a [`DispatchError`].
///
/// # Errors
/// See [`DispatchError`].
#[allow(clippy::too_many_lines)] // Node's middleware steps, in Node's order
pub async fn dispatch(
    db: &PgPool,
    rules: &Rules,
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: &Map<String, Value>,
    caller: &Caller,
    ctx: &ToolContext,
) -> Result<Value, DispatchError> {
    let Some(handler) = group.handlers().iter().find(|h| h.name == name) else {
        return Ok(json!({ "error": format!("Tool '{}__{name}' not found", group.id()) }));
    };
    if let Some(refusal) = credential_refusal(group.id(), name, args) {
        return Err(DispatchError::NotExecuted(refusal));
    }
    if let Some(off) = group.capability_off(handler) {
        return Ok(json!({ "error": off }));
    }
    let missing = missing_required_params(&handler.parameters, args);
    if !missing.is_empty() {
        tracing::warn!(
            tool_id = group.id(),
            tool = name,
            ?missing,
            "Tool call missing required parameters"
        );
        let s = if missing.len() > 1 { "s" } else { "" };
        return Ok(
            json!({ "error": format!("Missing required parameter{s}: {}", missing.join(", ")) }),
        );
    }
    let (id, action) = (group.id(), group.permission_action(handler, args));
    // A read-only turn refuses everything but reads and the notify step
    // before the permission check (security/read-only-turn.ts).
    let flow_args = flow_args(id, name, args);
    // ponytail: `replaySafety: 'read_only'` is one handler, the briefing's
    // `companion__read_report`; a `Handler` flag when a second one appears.
    let reads = id == "companion" && name == "read_report";
    if !reads
        && let Some(refused) = crate::read_only_turn::refusal(
            &caller.session_id,
            &caller.user_id,
            id,
            action,
            flow_args,
        )
    {
        return Err(DispatchError::NotExecuted(refused));
    }
    let mut check = checked(db, rules, caller, group.as_ref(), action, args, false).await?;
    if check.level == Level::Ask
        && crate::read_only_turn::notify_allowed(
            &caller.session_id,
            &caller.user_id,
            id,
            action,
            flow_args,
        )
    {
        check.level = Level::Allow;
        check.source = Some("read-only-notify".into());
    }
    // `ToolExecutor`'s information-flow check: an egress call in a session
    // that read secrets, or mixed private data with outsider text, needs a
    // human even when the stored level says ALLOW. A message to the
    // caller's own chats reaches no one else.
    if let Some(mode) = caller.flow {
        let session = flow_guard::session(db, &caller.session_id).await;
        if let Some(reason) = flow_guard::decide(
            mode,
            &session,
            id,
            action,
            flow_args,
            check.level == Level::Deny,
        ) && !flow_guard::owner_only_delivery(&caller.user_id, id, action, flow_args)
        {
            tracing::info!(
                agent_id = caller.agent_id,
                tool = name,
                reason,
                "Flow guard escalated tool call to approval"
            );
            check = permissions::Check {
                level: Level::Ask,
                source: Some("flow-guard".into()),
                reason: Some(reason),
            };
        }
    }
    let call = ApprovalCall {
        tool_id: id.into(),
        action: action.into(),
        tool_name: Some(name.into()),
        args: Some(args.clone()),
        scoped_args: group.profile_args(name, args, ctx),
        ..ApprovalCall::default()
    };
    let decision =
        route_approval(db, caller, &call, check.level, check.reason, check.source).await?;
    if decision.route == Route::Deny {
        return Err(DispatchError::NotExecuted(format!(
            "Permission denied for {id}.{action}: {}",
            decision.reason.as_deref().unwrap_or("undefined")
        )));
    }
    if HOST_TOOLS.contains(&id)
        && caller
            .environment
            .as_ref()
            .is_some_and(|e| e.ssh || !e.host_services)
    {
        return Err(DispatchError::NotExecuted("This integration runs on the Octipus server and is not available in the selected environment. Use the registered shell in that environment for this operation, or configure host service access in Settings → Environments & Access.".into()));
    }
    let mut approved = None;
    if decision.level == Level::Ask && decision.route != Route::Execute {
        if decision.route == Route::Blocked {
            return Err(DispatchError::ApprovalBlocked(format!(
                "{id}.{action}: {}",
                decision.reason.as_deref().unwrap_or("undefined")
            )));
        }
        let request_id =
            crate::approval::request(db, caller, id, action, &Value::Object(args.clone()), name)
                .await?;
        if !crate::approval::wait(db, caller, &request_id).await.0 {
            return Err(DispatchError::Failed(format!(
                "Approval was not granted for {id}.{action}"
            )));
        }
        let current = checked(db, rules, caller, group.as_ref(), action, args, true).await?;
        if current.level == Level::Deny {
            return Err(DispatchError::Failed(
                "Permission was revoked while awaiting approval".into(),
            ));
        }
        approved = Some(format!("approval:{request_id}"));
    }
    let source = approved
        .or(decision.source)
        .unwrap_or_else(|| "policy".into());
    let ctx = &ToolContext {
        authorization_source: Some(source.clone()),
        ..ctx.clone()
    };
    // What was approved is what runs: the folder a shell command starts in can
    // change while the approval waits (the run's first file creates it).
    let run_args = if source.starts_with("approval:")
        && group.profile_args(name, args, ctx) != call.scoped_args
    {
        &call.scoped_args
    } else {
        args
    };
    let session = Some(caller.session_id.as_str())
        .filter(|s| s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
    audit(
        db,
        &caller.user_id,
        "permission_granted",
        "tool",
        &format!("{id}.{action}"),
        session,
        &json!({ "authorizationSource": source, "agentId": caller.agent_id, "action": action, "toolId": id }),
    )
    .await
    .map_err(|e| failed(&e))?;

    // `rememberRunDecision`: a person's approval in a run that remembers
    // decisions becomes a run-wide grant of these exact arguments.
    if let Some(approval) = source.strip_prefix("approval:") {
        run_grants::remember_run_decision(db, caller, &call.call(), &call.scoped_args, approval)
            .await;
    }
    let start = Instant::now();
    // Node's `try` around the execution: a refused recovery review is an
    // outcome `tool:after` (the run log) sees too.
    let outcome = async {
        if recovery::is_read_only_action(action) {
            // No recovery recheck for a read, but its context must still be
            // the live environment's (see `stale` below).
            return match caller.with_environment_now().await {
                Ok(now) if now.environment == caller.environment => {
                    let nest = Nest {
                        db: db.clone(),
                        rules: rules.clone(),
                        caller: now,
                    };
                    run_handler(nest, group, name, run_args, ctx)
                        .await
                        .map_err(DispatchError::from)
                }
                Ok(_) => Err(DispatchError::Failed(CHANGED.into())),
                Err(e) => Err(DispatchError::NotExecuted(e)),
            };
        }
        let started = recovery::begin(db, caller, id, &format!("{id}__{name}"), args).await?;
        // `beforeExecute`: the permission must still hold now the lock is ours;
        // an ASK stays authorized by the person's approval (`askStillAuthorized`).
        // Node re-resolves the environment inside both checks: an edited,
        // disabled or removed one is seen here, not only by the next call.
        let fresh = caller.with_environment_now().await;
        let recheck = match &fresh {
            Ok(now) => checked(db, rules, now, group.as_ref(), action, args, true).await,
            Err(e) => Err(DispatchError::NotExecuted(e.clone())),
        };
        // The handler's context (`ctx.environment`, vault bindings) was built
        // for the environment resolved at decision time. Node's tools read
        // the live one; ours would run in the stale one, so a changed
        // environment (edited, switched or removed) refuses the call.
        let stale = fresh
            .as_ref()
            .is_ok_and(|now| now.environment != caller.environment);
        let caller = fresh.as_ref().unwrap_or(caller);
        // `askStillAuthorized`: a pipeline grant must still cover the call,
        // and a call the flow guard holds back now needs the consent of the
        // approval (or grant) it runs on to cover the session's label.
        let flow_now = match caller.flow {
            Some(mode) => {
                let s = flow_guard::session(db, &caller.session_id).await;
                flow_guard::decide(mode, &s, id, action, flow_args, false).map(|_| s)
            }
            None => None,
        };
        let holds = match &recheck {
            _ if stale => false,
            Ok(c) if c.level == Level::Deny => false,
            Ok(_) if source == "pipeline-approval" => {
                pipeline_grant_holds(db, caller, &call, flow_now.is_some()).await
            }
            // `askStillAuthorized`: the environment's policy must still
            // approve the call under the same revision.
            Ok(c) if c.level == Level::Ask && source.starts_with("execution-environment:") => {
                let current = if flow_now.is_some() {
                    Some("flow-guard".to_owned())
                } else {
                    c.source.clone()
                };
                route_approval(db, caller, &call, Level::Ask, None, current)
                    .await
                    .is_ok_and(|d| {
                        d.route == Route::Execute && d.source.as_deref() == Some(source.as_str())
                    })
            }
            Ok(c) if c.level == Level::Ask && source.starts_with("companion-") => {
                let flow_guard = flow_now.is_some() || c.source.as_deref() == Some("flow-guard");
                companion_grant_holds(db, caller, &call, &source, flow_guard).await
            }
            Ok(_) if source.starts_with("approval:") => match &flow_now {
                Some(s) => {
                    let id = source.trim_start_matches("approval:");
                    let consent = run_grants::approved_flow_consent(db, caller, id).await;
                    flow_guard::consent_covers(consent.as_ref(), s)
                }
                None => true,
            },
            Ok(c) => c.level == Level::Allow,
            Err(_) => false,
        };
        match recheck {
            Ok(_) if holds => {
                let nest = Nest {
                    db: db.clone(),
                    rules: rules.clone(),
                    caller: caller.clone(),
                };
                let result = run_handler(nest, group, name, run_args, ctx).await;
                let status = match &result {
                    Ok(v)
                        if recovery::uncertain_result(group.id(), v)
                            && !recovery::retryable_timeout(group.id(), args, v) =>
                    {
                        Outcome::Uncertain
                    }
                    Ok(_) => Outcome::Completed,
                    Err(ToolError::NotExecuted(_)) => Outcome::NotExecuted,
                    Err(ToolError::Failed(_)) => Outcome::Uncertain,
                };
                recovery::finish(db, caller, &started, status).await;
                result.map_err(DispatchError::from)
            }
            other => {
                recovery::finish(db, caller, &started, Outcome::NotExecuted).await;
                Err(other
                    .err()
                    .unwrap_or_else(|| DispatchError::Failed(CHANGED.into())))
            }
        }
    }
    .await;
    if caller.flow.is_some() && outcome.is_ok() {
        flow_guard::observe(db, &caller.session_id, id, action, flow_args).await;
    }
    // A pull request this call opened is the session's: its merge settles it.
    if let Ok(result) = &outcome
        && let Some(pr) = crate::session_prs::opened_by(id, name, run_args, result)
        && let Err(err) = crate::session_prs::record_opened(db, &caller.session_id, &pr).await
    {
        tracing::warn!(%err, url = pr.url(), "Opened pull request not linked to its session");
    }
    let status = if outcome.is_ok() { "success" } else { "error" };
    run_log(
        db,
        caller,
        &format!("{id}__{name}"),
        status,
        start.elapsed().as_millis(),
        args,
    )
    .await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_templates_are_found_anywhere() {
        for s in [
            "{{ secret:x}}",
            "a{{SECRET :y}}",
            "${ vault.k }",
            "${VAULT .k}",
        ] {
            assert!(credential_template(&json!({"a": [s]})), "{s}");
        }
        assert!(credential_template(&json!({"{{secret:k}}": 1})));
        for s in ["{{secrets}}", "${vaults.k}", "secret: x", "{ {secret:"] {
            assert!(!credential_template(&json!({"a": s})), "{s}");
        }
    }

    /// Known issue #83: the refusal names the matched argument, and plan
    /// item prose may quote the syntax while fields handed on may not.
    #[test]
    fn credential_refusal_names_the_field_and_lets_plan_prose_quote() {
        let args = |v: Value| v.as_object().cloned().unwrap();
        let refused = |tool, name, v| {
            credential_refusal(tool, name, &args(v))
                .map(|m| m.strip_prefix(CREDENTIAL_REFUSAL).unwrap().to_owned())
        };
        assert_eq!(
            refused(
                "shell",
                "run",
                json!({"command": "echo", "env": {"T": "${vault.k}"}})
            ),
            Some(" Matched argument: env.T.".into())
        );
        assert_eq!(
            refused("shell", "run", json!({"args": ["a", "{{secret:k}}"]})),
            Some(" Matched argument: args[1].".into())
        );
        assert_eq!(
            refused("shell", "run", json!({"{{secret:k}}": 1})),
            Some(" Matched argument: {{secret:k}}.".into())
        );
        // A prose key elsewhere is no exemption.
        assert_eq!(
            refused("shell", "run", json!({"detail": "{{secret:k}}"})),
            Some(" Matched argument: detail.".into())
        );
        let quoted = "`{{secret:k}}` and `${vault.k}`";
        for name in ["add_items", "update_item"] {
            assert_eq!(
                refused(
                    "plan",
                    name,
                    json!({"title": quoted, "detail": quoted,
                    "items": [{"title": quoted, "detail": quoted, "acceptance": [quoted], "notes": quoted}]})
                ),
                None
            );
        }
        assert_eq!(
            refused(
                "plan",
                "add_items",
                json!({"items": [{"title": quoted, "dependsOn": [quoted]}]})
            ),
            Some(" Matched argument: items[0].dependsOn[0].".into())
        );
        assert_eq!(refused("shell", "run", json!({"command": "echo ok"})), None);
    }

    #[test]
    fn route_level_is_node_route_approval() {
        assert_eq!(route_level(Level::Deny, true).0, Route::Deny);
        assert_eq!(route_level(Level::Allow, false).0, Route::Execute);
        assert_eq!(route_level(Level::Ask, true).0, Route::AskHuman);
        assert_eq!(route_level(Level::Ask, false).0, Route::Blocked);
    }
}
