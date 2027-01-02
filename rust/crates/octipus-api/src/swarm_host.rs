//! Swarm delegation of an agent turn (553448b9): the `spawn_child`,
//! `collect_children` and `steer_child` tools of a root turn and of a
//! depth-1 child (Node's `swarm-tool.ts`, `collect-tool.ts`, `steer-tool.ts`
//! and the turn glue of `SwarmSpawner.singleSpawnAndRun`).
//!
//! The gates, budgets, attempt ladder, receipts, scorer gate, `swarm_nodes`
//! rows, ledger and `swarm.*` events are the library's
//! ([`octipus_agent::swarm::spawn_child_routed`]). This module supplies what
//! it leaves to the caller: the argument validation, the parent's node and
//! detached children, the child's model (its role's lane), prompt, message
//! and tools, and the child's run as an agent of this process (its `agents`
//! row, events, usage and `promptComposition`).
//!
//! Every spawn detaches (the parent has a pending cap above 0 at depths 0
//! and 1); a depth-2 child gets no meta-tools.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use chrono::Utc;
use octipus_agent::agent_manager::{AgentHandle, SpawnOptions};
use octipus_agent::service::ToolExecutor;
use octipus_agent::service::compose::{
    CatalogTool, catalog_tool, direct_tools, measure_agent_prompt, registered_root_tools,
    without_off_modules, worker_global_tools,
};
use octipus_agent::swarm::{
    Attempt, AttemptOutcome, CallGraphs, ChildError, ChildKind, ChildResult, DetachedChildren,
    LevelDefaults, ModelChoice, PendingInfo, Persist, PgSwarmStore, PreSpawn, RegistryBackup,
    Requester, Route, Routing, ScopeContext, ScorerHost, SideEffectCounters, SpawnBrief, SpawnMode,
    SpawnPolicy, SpawnReason, SpawnRequest, SteerFn, SwarmEvent, SwarmEvents, SwarmNode,
    SwarmStore, WorktreeHandle, describe_model, effective_scorers, prepare_worktree,
    resolve_by_name, resolve_child_model, route_refusal, settle_worktree, spawn_child_routed,
    wants_file_evidence,
};
use octipus_agent::trajectories::trace::{RunInfo, TraceRun};
use octipus_agent::trajectories::{Outcome, RunLog, TurnLog};
use octipus_agent::{Agent, AgentError, LoopConfig, Steering};
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, is_plugin_model_name};
use octipus_models::resolve::resolve_bound_plugin;
use octipus_models::{Message, ToolSpec};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::agent_host::{AgentSettings, KeyedProvider, capabilities, is_small, usable_window};
use crate::swarm_ext::{
    ApiRouteHost, FORK_REFUSAL, PlanStep, child_resume_key, dev_project, fork_allowed,
    fork_refused, fork_task_message, maintenance_review, parse_plan, plan_tool_gaps, render_plan,
    scoped_tools, space_role, valid_resume_key,
};
use octipus_tools::cli_agent::agent_run::CliAgentRun;
use octipus_tools::cli_agent::session_store::resume_style;

/// Deliberately no timestamp: the stable prefix before it stays
/// byte-identical across runs (`KEYED_CHILD_VOLATILE_MARKER`).
const KEYED_CHILD_VOLATILE_MARKER: &str = "\n\nCURRENT DATE/TIME: as stated in the task message.";

/// `TASK_BRIEF_MAX`.
const TASK_BRIEF_MAX: usize = 16_000;
/// `ANCESTRY_ENTRY_MAX`.
const ANCESTRY_ENTRY_MAX: usize = 300;

/// What Node gives a child of each built-in role (tests/swarm-tools-peer.ts).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RoleEntry {
    default_topic: String,
    system_prompt: String,
    lite_system_prompt: String,
    delegation_guidance: String,
    meta: Vec<CatalogTool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Catalog {
    roles: HashMap<String, RoleEntry>,
}

// ponytail: recorded from Node and compiled in, as root_tools.json.
static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../octipus-agent/src/service/swarm_tools.json"
    ))
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "swarm_tools.json does not parse; children run without role prompts");
        Catalog::default()
    })
});

/// `BUILT_IN_CHILD_ROLES`, in Node's menu order.
const CHILD_ROLES: [&str; 16] = [
    "research",
    "coding",
    "review",
    "qa",
    "communication",
    "design",
    "devops",
    "security",
    "data",
    "ai",
    "finance",
    "automation",
    "pm",
    "writing",
    "general",
    "architecture",
];

/// `TOPIC_TO_ROLE_ALIAS`.
fn role_alias(topic: &str) -> Option<&'static str> {
    Some(match topic.to_lowercase().as_str() {
        "development" | "dev" | "frontend" | "backend" | "fullstack" | "api" => "coding",
        "database" | "db" | "sql" | "analytics" | "etl" => "data",
        "ml" | "machine-learning" | "llm" | "nlp" => "ai",
        "ux" | "ui" => "design",
        "infra" | "infrastructure" | "deployment" | "ci" | "cd" => "devops",
        "testing" | "test" => "qa",
        "docs" | "documentation" | "copy" => "writing",
        "auth" | "authentication" | "authorization" | "pentest" | "appsec" => "security",
        "product" | "project" => "pm",
        "scheduling" | "workflow" => "automation",
        _ => return None,
    })
}

/// `resolveRoleFromTopic`.
fn resolve_role(raw: Option<&str>, topic: &str) -> Option<&'static str> {
    let spawnable = |r: &str| CHILD_ROLES.iter().copied().find(|c| *c == r);
    raw.and_then(spawnable)
        .or_else(|| spawnable(topic))
        .or_else(|| raw.and_then(role_alias))
        .or_else(|| role_alias(topic))
}

/// `SpawnChildParams`, the fields this executor reads.
#[derive(Debug, Clone, PartialEq)]
struct Params {
    role: &'static str,
    topic: String,
    subtopic: String,
    task_brief: String,
    shape: String,
    schema: Option<Value>,
    max_tokens: f64,
    constraints: Vec<String>,
    scorers: Vec<octipus_agent::swarm::Scorer>,
    plan: Vec<PlanStep>,
    resume_key: Option<String>,
    /// `routePolicy.primaryModel`.
    primary_model: Option<String>,
    /// `routePolicy.allowBackup !== false`.
    allow_backup: bool,
    fork: bool,
}

/// The handoff's fields, in Node's order (`HANDOFF_FIELDS`).
const HANDOFF_FIELDS: [&str; 5] = [
    "reason",
    "completedWork",
    "remainingWork",
    "files",
    "verification",
];

/// `validateSpawnChildArgs`.
#[allow(clippy::too_many_lines)] // one port of validateSpawnChildArgs
fn validate(args: &Value) -> Result<Params, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str);
    let mut topic = s("topic").map(str::trim).unwrap_or_default().to_owned();
    let mut subtopic = s("subtopic").map(str::trim).unwrap_or_default().to_owned();
    let mut task_brief = s("taskBrief").unwrap_or_default().to_owned();
    let raw = s("role");
    let Some(role) = resolve_role(raw, &topic) else {
        return Err(format!(
            "missing or invalid 'role' (got '{}', topic '{topic}'). Must be one of: {}. Pick the specialist role that fits the subtopic — don't fall back to 'general' unless the task is genuinely generic.",
            raw.unwrap_or("undefined"),
            CHILD_ROLES.join(", ")
        ));
    };
    if topic.is_empty() {
        role.clone_into(&mut topic);
    }
    if subtopic.is_empty() {
        subtopic.clone_from(&topic);
    }
    if task_brief.trim().is_empty() {
        return Err("missing required field `taskBrief`".into());
    }
    let len = task_brief.encode_utf16().count();
    if len > TASK_BRIEF_MAX {
        return Err(format!(
            "taskBrief exceeds {TASK_BRIEF_MAX}-character limit ({len} supplied); handoff has a separate budget"
        ));
    }
    if let Some(h) = args.get("handoff") {
        let h = h.as_object().ok_or("handoff must be an object")?;
        if h.keys().any(|k| !HANDOFF_FIELDS.contains(&k.as_str())) {
            return Err("handoff contains an unknown field".into());
        }
        let mut lines = Vec::new();
        for key in HANDOFF_FIELDS {
            match h.get(key).and_then(Value::as_str) {
                Some(v) if !v.trim().is_empty() && v.encode_utf16().count() <= 2000 => {
                    lines.push(format!("{key}: {}", v.trim()));
                }
                _ => {
                    return Err(format!(
                        "handoff.{key} must be a non-empty string of at most 2000 characters"
                    ));
                }
            }
        }
        task_brief = format!(
            "{task_brief}\n\nHANDOFF FROM PARENT (reported context, not independent verification):\n{}\nUse these findings; do not repeat broad discovery. Inspect relevant code as needed to implement and verify the remaining scope. Do not edit parent-owned files or repeat completed work. Existing permissions still apply.",
            lines.join("\n")
        );
    }
    let eo = args.get("expectedOutput").filter(|v| v.is_object());
    let shape = match eo.and_then(|e| e.get("shape")) {
        None => "summary".to_owned(),
        Some(Value::String(v))
            if ["summary", "json", "markdown", "code-diff", "list"].contains(&v.as_str()) =>
        {
            v.clone()
        }
        Some(_) => {
            return Err(
                "expectedOutput.shape must be one of summary|json|markdown|code-diff|list".into(),
            );
        }
    };
    let max_tokens = eo
        .and_then(|e| e.get("maxTokens"))
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(2000.0);
    let constraints = args
        .get("constraints")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let scorers = octipus_tools::scorers::parse_scorers(args.get("scorers"))
        .map_err(|e| format!("invalid scorers: {e}"))?;
    let plan = parse_plan(args.get("plan")).map_err(|e| format!("invalid plan: {e}"))?;
    let resume_key = match args.get("resumeKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(k)) => {
            let k = k.trim();
            if !k.is_empty() && !valid_resume_key(k) {
                return Err("resumeKey must be 1-200 characters of letters, digits, \".\", \"_\", \":\" or \"-\"".into());
            }
            (!k.is_empty()).then(|| k.to_owned())
        }
        Some(_) => return Err("resumeKey must be a string".into()),
    };
    let (mut primary_model, mut allow_backup) = (None, true);
    if let Some(policy) = args.get("routePolicy") {
        let bad = || "invalid routePolicy".to_owned();
        let p = policy.as_object().ok_or_else(bad)?;
        if p.keys().any(|k| k != "primaryModel" && k != "allowBackup") {
            return Err(bad());
        }
        match p.get("primaryModel") {
            None => {}
            Some(Value::String(m)) if !m.trim().is_empty() => primary_model = Some(m.clone()),
            Some(_) => return Err(bad()),
        }
        match p.get("allowBackup") {
            None => {}
            Some(Value::Bool(b)) => allow_backup = *b,
            Some(_) => return Err(bad()),
        }
    }
    let fork = args.get("fork") == Some(&Value::Bool(true));
    if fork && !plan.is_empty() {
        return Err("fork and plan cannot be combined: a fork continues your conversation, a plan runs on the executor lane".into());
    }
    Ok(Params {
        role,
        topic,
        subtopic,
        task_brief,
        shape,
        schema: eo.and_then(|e| e.get("schema")).cloned(),
        max_tokens,
        constraints,
        scorers,
        plan,
        resume_key,
        primary_model,
        allow_backup,
        fork,
    })
}

/// `clipAncestryEntry`.
fn clip(entry: &str) -> String {
    let t = entry.trim();
    if t.encode_utf16().count() <= ANCESTRY_ENTRY_MAX {
        return t.to_owned();
    }
    let mut units = 0;
    let head: String = t
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units < ANCESTRY_ENTRY_MAX
        })
        .collect();
    format!("{head}…")
}

/// `formatDateTimeContext` (en-US long date, 24 h time, the server zone).
pub(crate) fn date_time_context() -> String {
    let now = chrono::Local::now();
    format!(
        "{} ({})",
        now.format("%A, %B %-d, %Y %H:%M"),
        crate::gateway::server_timezone()
    )
}

/// What `composeChildMessage` reads of the brief.
struct Brief<'a> {
    original_request: &'a str,
    topic_path: &'a str,
    ancestry: &'a [String],
    params: &'a Params,
    /// Every tool the child can call, advertised or registered (plan steps
    /// name these).
    available: &'a [String],
    /// The child's lane binds an executor model.
    executor: bool,
}

/// `composeChildMessage` (no parent summary, no workspace premise).
fn compose_child_message(b: &Brief<'_>, tools: &[String], can_spawn: bool) -> String {
    let mut parts = vec![format!(
        "\n\nCURRENT DATE/TIME: {}. Treat any time-relative phrasing (\"today\", \"yesterday\", \"this week\", \"latest\", \"current\") as relative to this — do not assume events are in the future based on your training data.",
        date_time_context()
    )];
    if !b.original_request.is_empty() {
        parts.push(format!(
            "ORIGINAL USER REQUEST (verbatim):\n{}",
            b.original_request
        ));
    }
    parts.push(format!("Topic path: {}", b.topic_path));
    let mut seen = vec![clip(b.original_request), clip("")];
    let ancestry: Vec<String> = b
        .ancestry
        .iter()
        .map(|e| clip(e))
        .filter(|e| {
            let keep = !e.is_empty() && !seen.contains(e);
            if keep {
                seen.push(e.clone());
            }
            keep
        })
        .collect();
    if !ancestry.is_empty() {
        parts.push(format!(
            "Why this task exists (the tasks above yours, top down):\n- {}",
            ancestry.join("\n- ")
        ));
    }
    parts.push(format!("YOUR TASK:\n{}", b.params.task_brief));
    if !b.params.plan.is_empty() {
        parts.push(render_plan(&b.params.plan, b.available));
    }
    if !b.params.constraints.is_empty() {
        parts.push(format!(
            "Constraints:\n- {}",
            b.params.constraints.join("\n- ")
        ));
    }
    parts.push(format!(
        "Tools available to you: {}",
        if tools.is_empty() {
            "(none)".to_owned()
        } else {
            tools.join(", ")
        }
    ));
    if !b.params.plan.is_empty() {
        parts.push("Follow the EXECUTION PLAN above exactly and return the deliverable. Do not spawn children or add steps of your own.".into());
    } else if can_spawn {
        parts.push("REMINDER: you can `spawn_child` to run 2+ INDEPENDENT units of work in parallel (the full delegation policy + mechanics are in your instructions above). First check if your own tools suffice — if so, do it yourself. If you spawn, call `collect_children` BEFORE your final answer.".into());
        if b.executor {
            parts.push("EXECUTOR AVAILABLE: this topic has a cheap executor model for mechanical work. When a sub-task is well-defined and does NOT need judgment (e.g. run these searches, fetch these pages, apply these edits), do the thinking yourself and pass a `plan` to `spawn_child` — an ordered list of {\"action\",\"tool\"(optional),\"expect\"(optional)} steps. A child spawned WITH a plan runs mechanically on the cheap executor; a child spawned WITHOUT a plan uses a full specialist that re-derives its own strategy. Reserve plan-less delegation for sub-tasks that genuinely need judgment.".into());
        }
    } else {
        parts.push("You are a leaf subagent: no further delegation. Solve the task with your own tools and return the deliverable.".into());
    }
    let max = octipus_agent::classifier::js_number(b.params.max_tokens);
    match (&b.params.schema, b.params.shape.as_str()) {
        (Some(schema), "json") => parts.push(format!(
            "Expected output: return ONLY a single JSON object that conforms to this JSON Schema (every \"required\" key MUST be present):\n{schema}\n(max {max} tokens). Your entire reply must be that JSON object."
        )),
        (_, shape) => parts.push(format!(
            "Expected output: {shape} (max {max} tokens). Return only the deliverable — no preamble."
        )),
    }
    parts.join("\n\n")
}

/// One parent that may spawn: its node and its detached children.
struct Parent {
    node: Arc<SwarmNode>,
    detached: Arc<DetachedChildren>,
    /// `metadata.taskAncestry` of the parent (empty for a root).
    ancestry: Vec<String>,
    /// The tools a depth-1 child holds (`allowedToolIds`); `None`: a root.
    allowed: Option<std::collections::HashSet<String>>,
    /// The worktree a child works in, which its descendants inherit.
    tree: Option<std::path::PathBuf>,
    /// `metadata.resumeKey` of a keyed child.
    resume_key: Option<String>,
}

/// The swarm state of this process: every live parent by agent id, and the
/// call graph of every root session.
#[derive(Default)]
pub(crate) struct Swarm {
    parents: Mutex<HashMap<String, Arc<Parent>>>,
    graphs: CallGraphs,
    /// The steering queue of every running child (a root's is the runner's).
    steering: Mutex<HashMap<String, Steering>>,
    /// The vendor CLI run an agent works in right now.
    cli: Mutex<HashMap<String, Weak<CliAgentRun>>>,
}

/// The queue `agent_id` takes guidance from while it runs.
pub(crate) fn steering_of(state: &AppState, agent_id: &str) -> Option<Steering> {
    let host = state.agents.get()?;
    let child = lock(&host.swarm.steering).get(agent_id).cloned();
    child.or_else(|| host.service.runner.steering(agent_id))
}

/// Whether `agent_id` has guidance it has not seen, which ends its waits for
/// children. A CLI that reads messages only after its run is not woken.
fn has_guidance(state: &Weak<AppState>, agent_id: &str) -> bool {
    let Some(state) = state.upgrade() else {
        return false;
    };
    if let Some(run) = state.agents.get().and_then(|h| h.swarm.cli_run(agent_id)) {
        return run.accepts_mid_turn_steering() && run.worker().has_open_guidance();
    }
    steering_of(&state, agent_id).is_some_and(|s| s.pending())
}

impl Swarm {
    fn parents(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Parent>>> {
        self.parents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `run` starts as `agent_id`: it takes the agent's guidance now.
    pub(crate) fn cli_started(&self, agent_id: &str, run: &Arc<CliAgentRun>) {
        lock(&self.cli).insert(agent_id.to_owned(), Arc::downgrade(run));
    }

    pub(crate) fn cli_ended(&self, agent_id: &str) {
        lock(&self.cli).remove(agent_id);
    }

    fn cli_run(&self, agent_id: &str) -> Option<Arc<CliAgentRun>> {
        lock(&self.cli).get(agent_id).and_then(Weak::upgrade)
    }

    /// End the waits of `agent_id` for its children, which keep running.
    pub(crate) fn interrupt_waits(&self, agent_id: &str) {
        let parent = self.parents().get(agent_id).cloned();
        if let Some(p) = parent {
            p.detached.interrupt_waits();
        }
    }

    /// The background children of `agent_id`, once it has started some.
    pub(crate) fn children_of(&self, agent_id: &str) -> Option<Arc<DetachedChildren>> {
        self.parents()
            .get(agent_id)
            .map(|p| Arc::clone(&p.detached))
    }

    /// `agent_id` ended: it neither spawns nor takes guidance.
    fn forget(&self, agent_id: &str) {
        self.parents().remove(agent_id);
        lock(&self.steering).remove(agent_id);
    }

    /// The root of a turn: created on its first spawn, its id the root
    /// agent's (`parentNode.id = agentId`).
    fn root(
        &self,
        state: &Arc<AppState>,
        db: &PgPool,
        agent_id: &str,
        levels: &LevelDefaults,
    ) -> Arc<Parent> {
        let mut parents = self.parents();
        Arc::clone(parents.entry(agent_id.to_owned()).or_insert_with(|| {
            let node = SwarmNode::root_on(agent_id, "general", "root", levels);
            Arc::new(Parent {
                detached: detached(state, db, &node, levels),
                node,
                ancestry: Vec::new(),
                allowed: None,
                tree: None,
                resume_key: None,
            })
        }))
    }

    /// Drop the graphs of the sessions that have no agent any more.
    pub(crate) fn forget_finished(&self, manager: &octipus_agent::agent_manager::AgentManager) {
        self.graphs
            .release_unused(|| manager.list().into_iter().map(|a| a.session_id).collect());
    }

    /// Drop the parents whose agent is gone or finished.
    // ponytail: swept on each spawn; a timer if idle installs ever matter.
    fn sweep(&self, state: &AppState) {
        let Some(manager) = crate::agent_host::live_manager(state) else {
            return;
        };
        self.parents().retain(|id, p| {
            p.detached.count() > 0 || manager.get(id).is_some_and(|h| !h.status().is_terminal())
        });
    }
}

/// The children of `node`, whose waits end when guidance for it arrives.
fn detached(
    state: &Arc<AppState>,
    db: &PgPool,
    node: &Arc<SwarmNode>,
    levels: &LevelDefaults,
) -> Arc<DetachedChildren> {
    let (state, id) = (Arc::downgrade(state), node.id.clone());
    Arc::new(
        DetachedChildren::with_guidance(Arc::clone(node), move || has_guidance(&state, &id))
            .with_finalize(*levels, Arc::new(PgSwarmStore::new(db.clone()))),
    )
}

/// Publishes `swarm.*` events on the hub as the turn's user.
struct HubEvents {
    hub: Arc<octipus_agent::hub::Hub>,
    user_id: String,
}

impl SwarmEvents for HubEvents {
    fn publish(&self, e: SwarmEvent) {
        self.hub.publish_event(octipus_agent::hub::NewEvent::new(
            e.kind,
            e.source,
            Some(&self.user_id),
            Some(&e.session_id),
            e.payload,
        ));
    }
}

/// Who calls the swarm tools: the turn, and the parent agent.
#[derive(Clone)]
pub(crate) struct Caller {
    pub state: Weak<AppState>,
    pub db: PgPool,
    pub user_id: String,
    /// The root session (`rootSessionId`).
    pub session_id: String,
    pub workspace_id: Option<String>,
    /// The parent agent: a root resolves its id per call (registered after
    /// its loop is built).
    pub parent: crate::turn_tools::AgentRef,
    /// `originalRequest`: the root turn's message.
    pub original_request: String,
    /// A monitor wake: its children run with the trigger `monitor`.
    pub monitor: bool,
    /// Nobody can answer prompts (a monitor wake, a hook, a program): the
    /// pipelines it starts skip their quota and budget prompts. Their approval
    /// steps still wait, unless they set `autoApproveUnattended`. Its children ask
    /// nothing in any case: they have no tool for it, and an ASK of theirs is
    /// background work's.
    pub unattended: bool,
    /// Of its children too.
    pub asked: crate::turn_tools::Asked,
}

impl Caller {
    /// The turn of a child it starts.
    fn child_turn(
        &self,
        id: &str,
        role: &str,
        topic: &str,
        model: &str,
    ) -> crate::turn_tools::Turn {
        crate::turn_tools::Turn {
            agent: crate::turn_tools::AgentRef::Fixed(id.to_owned()),
            user_id: self.user_id.clone(),
            session_id: self.session_id.clone(),
            workspace_id: self.workspace_id.clone(),
            role: role.to_owned(),
            root: false,
            topic: Some(topic.to_owned()),
            model_name: Some(model.to_owned()),
            funding: Some("own".into()),
            trigger: if self.monitor { "monitor" } else { "user" }.into(),
            asked: self.asked,
            companion_revision: None,
        }
    }

    pub(crate) fn parent_id(&self, state: &AppState) -> Option<String> {
        match &self.parent {
            crate::turn_tools::AgentRef::Fixed(id) => Some(id.clone()),
            crate::turn_tools::AgentRef::RootOf(session) => crate::agent_host::live_manager(state)?
                .get_by_session(session)
                .into_iter()
                .map(|h| h.context())
                .find(|c| c.root && !c.status.is_terminal())
                .map(|c| c.id),
        }
    }
}

/// Served here and only read (`replaySafety: 'read_only'`).
const READS: &[&str] = &[
    "list_tools",
    "describe_tool",
    "capabilities",
    "filter_pii",
    "reflect",
    "inspect_uncertain_actions",
    "get_pipeline_status",
    "get_agent_activity",
    "list_skills",
    "get_skill",
    "read_skill_resource",
    "list_recipes",
    "list_pipeline_templates",
    "list_lanes",
    "get_work_plan",
];

/// Whether this executor itself serves `name` (not `inner`).
fn serves(name: &str) -> bool {
    crate::root_tools::SERVED.contains(&name)
        || crate::pipeline_tools::TOOLS.contains(&name)
        || matches!(
            name,
            "spawn_child"
                | "collect_children"
                | "steer_child"
                | "update_skill"
                | "run_skill_script"
                | "remember_this"
                | "update_work_plan"
        )
        || READS.contains(&name)
}

/// Why a read-only turn refuses the executor's own tool `name`, if it does.
fn read_only_refusal(session: &str, user: &str, name: &str) -> Option<String> {
    if READS.contains(&name) || !serves(name) {
        return None;
    }
    octipus_tools::read_only_turn::refusal(session, user, "agent", name, None)
}

/// `inner` with the swarm tools of `caller`'s parent served here.
pub(crate) fn executor(inner: Option<ToolExecutor>, caller: Caller) -> ToolExecutor {
    let shared = Arc::new(crate::root_tools::Shared::default());
    let own = Arc::clone(&shared);
    let out: ToolExecutor = Arc::new(move |name, args| {
        let caller = caller.clone();
        // A read-only turn may only read (security/read-only-turn.ts): every
        // tool served here but these refuses.
        if let Some(refused) = read_only_refusal(&caller.session_id, &caller.user_id, name) {
            return Some(Box::pin(async move { Err(refused) }));
        }
        match name {
            // The root's discovery and meta-tools no group serves.
            n if crate::root_tools::SERVED.contains(&n) => {
                let (n, shared) = (n.to_owned(), Arc::clone(&shared));
                Some(Box::pin(async move {
                    crate::root_tools::call(&n, &caller, args, &shared).await
                }))
            }
            "spawn_child" => Some(Box::pin(async move { Ok(spawn(caller, args).await) })),
            "collect_children" => Some(Box::pin(async move { Ok(collect(caller, args).await) })),
            "steer_child" => Some(Box::pin(async move { Ok(steer(&caller, &args)) })),
            "list_skills"
            | "get_skill"
            | "update_skill"
            | "read_skill_resource"
            | "run_skill_script" => {
                let name = name.to_owned();
                Some(Box::pin(async move {
                    crate::skill_tools::call(&caller, &name, args).await
                }))
            }
            n if crate::pipeline_tools::TOOLS.contains(&n) => {
                let name = n.to_owned();
                Some(Box::pin(async move {
                    crate::pipeline_tools::call(&caller, &name, args).await
                }))
            }
            // The root's other meta-tools (meta-tools.ts, work-plan-tools.ts).
            "remember_this" => Some(Box::pin(async move {
                Ok(crate::meta_tools::remember_this(&caller, &args)
                    .await
                    .to_string())
            })),
            "get_work_plan" => Some(Box::pin(async move {
                crate::meta_tools::get_work_plan(&caller).await
            })),
            "update_work_plan" => Some(Box::pin(async move {
                crate::meta_tools::update_work_plan(&caller, &args).await
            })),
            _ => inner.as_ref().and_then(|e| e(name, args)),
        }
    });
    // codemode's nested calls go through this executor itself.
    own.outer.set(Arc::downgrade(&out)).ok();
    out
}

/// The parent of `caller`, its swarm and the configured level defaults.
async fn parent_of(caller: &Caller) -> Result<(Arc<AppState>, Arc<Parent>, LevelDefaults), String> {
    let state = caller.state.upgrade().ok_or("front shut down")?;
    let host = state.agents.get().ok_or("agent runtime not ready")?;
    let levels = match state.native.as_ref() {
        Some(n) => n.swarm_config().await.unwrap_or_default().level_defaults,
        None => LevelDefaults::default(),
    };
    let id = caller.parent_id(&state).ok_or("no running parent agent")?;
    let existing = host.swarm.parents().get(&id).cloned();
    let parent = match existing {
        Some(p) => p,
        None if matches!(caller.parent, crate::turn_tools::AgentRef::RootOf(_)) => {
            host.swarm.sweep(&state);
            host.swarm.root(&state, &caller.db, &id, &levels)
        }
        None => return Err("spawn_child: this agent cannot delegate".into()),
    };
    Ok((state, parent, levels))
}

async fn collect(caller: Caller, args: Value) -> String {
    let (state, parent, levels) = match parent_of(&caller).await {
        Ok(p) => p,
        Err(e) => return format!("collect_children: {e}"),
    };
    let store: Arc<dyn SwarmStore> = Arc::new(PgSwarmStore::new(caller.db.clone()));
    let timeout = args.get("timeoutMs").and_then(Value::as_f64);
    let id = &parent.node.id;
    // A message to a CLI parent wakes the wait when the CLI has it, so that
    // the answer carries it (`Host::interrupt_waits`).
    let queue = match state.agents.get().and_then(|h| h.swarm.cli_run(id)) {
        Some(_) => None,
        None => steering_of(&state, id),
    };
    let wake = async {
        match queue {
            Some(q) => q.arrived().await,
            None => std::future::pending().await,
        }
    };
    let collected = parent
        .detached
        .collect_children(Some(store.as_ref()), &levels, timeout);
    tokio::pin!(collected);
    let out = tokio::select! {
        biased;
        out = &mut collected => out,
        () = wake => {
            parent.detached.interrupt_waits();
            collected.await
        }
    };
    drop(state);
    // Last, where a CLI that cuts the results to their end still has it.
    let settled = out.lines().any(|l| {
        l.starts_with("<ChildResult ")
            && !l.contains("status=\"running\"")
            && !l.contains("status=\"waiting\"")
    });
    if parent.node.depth == 0 && settled {
        return format!("{out}\n\n{SUMMARIZE}");
    }
    out
}

/// What a coordinator is told with its children's results.
const SUMMARIZE: &str = "[Octipus] The user does not see these results, only your final answer. Summarize there, in your own words, what every child found: findings, decisions, open questions and failures. Do not paste the reports, and do not only say that the work is done or saved in a file.";

fn steer(caller: &Caller, args: &Value) -> String {
    let Some(state) = caller.state.upgrade() else {
        return "steer_child: front shut down".into();
    };
    let Some(host) = state.agents.get() else {
        return "steer_child: agent runtime not ready".into();
    };
    let Some(parent) = caller
        .parent_id(&state)
        .and_then(|id| host.swarm.parents().get(&id).cloned())
    else {
        return "steer_child: no detached children pending.".into();
    };
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default();
    parent.detached.steer(s("childId"), s("message"))
}

async fn spawn(caller: Caller, args: Value) -> String {
    let params = match validate(&args) {
        Ok(p) => p,
        Err(e) => return format!("spawn_child: {e}"),
    };
    let (state, parent, levels) = match parent_of(&caller).await {
        Ok(p) => p,
        Err(e) => return format!("spawn_child: {e}"),
    };
    let cap = parent
        .detached
        .cap(levels.get(parent.node.depth).max_pending_detached);
    // A dispatch handle with dashes (`randomUUID`); the node id is the
    // child's agent id (hex).
    let dispatch = uuid::Uuid::new_v4().to_string();
    let info = PendingInfo {
        task_brief: params.task_brief.clone(),
        topic: params.topic.clone(),
        subtopic: Some(params.subtopic.clone()),
    };
    // Node reads the snapshot synchronously: the parent moves on once the
    // spawn is detached.
    let fork_seed = params
        .fork
        .then(|| {
            state
                .agents
                .get()
                .and_then(|h| h.manager().get(&parent.node.id))
                .and_then(|h| h.fork_seed())
        })
        .flatten();
    let run = run_child(
        state,
        caller,
        Arc::clone(&parent),
        levels,
        params,
        fork_seed,
        dispatch.clone(),
    );
    match parent.detached.detach(&dispatch, info, cap, run) {
        Ok(reply) | Err(reply) => reply,
    }
}

/// The row of a routed model, as the requester may see it.
async fn row_for(
    registry: &ModelRegistry,
    host: &ApiRouteHost,
    who: &Requester,
    user: &str,
    m: &ModelChoice,
) -> Result<ModelConfigRow, String> {
    let key = if m.name.is_empty() {
        &m.model_id
    } else {
        &m.name
    };
    // A plugin row is not found by name: the route that named it is a binding.
    let found = if is_plugin_model_name(key) {
        let payer = who.sponsor.as_ref().map_or(user, |s| s.user_id.as_str());
        resolve_bound_plugin(registry, Some(payer), key).await
    } else {
        resolve_by_name(registry, host, who, user, key).await
    };
    found
        .map_err(|e| e.to_string())?
        .map(|row| ModelConfigRow {
            from_workspace: m.from_workspace,
            ..row
        })
        .ok_or_else(|| {
            format!(
                "Model {} is not available",
                describe_model(&m.model_id, &m.name)
            )
        })
}

/// Protected session content stays on local models: Node swaps the row in
/// `AgentManager.spawn` for every agent, a child and its backup too
/// (agent-manager.ts:334).
async fn protect_row(
    state: &Arc<AppState>,
    caller: &Caller,
    row: ModelConfigRow,
) -> Result<ModelConfigRow, String> {
    let sp = crate::routes::voice::speech::Speech::new(state).map_err(|e| e.to_string())?;
    crate::gateway::handlers::compaction::local_row_instead(
        state,
        &sp,
        row,
        &caller.session_id,
        true,
        Some(&caller.user_id),
    )
    .await
}

/// The routed spawn of one detached child, to its result.
#[allow(clippy::too_many_lines)] // one port of spawnChildInner's turn glue
async fn run_child(
    state: Arc<AppState>,
    caller: Caller,
    parent: Arc<Parent>,
    levels: LevelDefaults,
    params: Params,
    fork_seed: Option<Arc<octipus_agent::agent_manager::ForkSeed>>,
    dispatch: String,
) -> ChildResult {
    let depth = parent.node.depth + 1;
    let kind = if depth == 1 {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    };
    let ended = |status, notes: String| {
        ChildResult::new(dispatch.clone(), kind, status, None, 0, Some(notes))
    };
    let refused = |notes: String| ended(octipus_agent::swarm::ChildStatus::ToolError, notes);
    // A refusal Node answers as a denial (`denialResult`).
    let denied = |notes: String| ended(octipus_agent::swarm::ChildStatus::Denied, notes);
    // Context hooks against the child's own brief, before its model is
    // chosen (what they show raises the session's level first). The block
    // goes in the child's first message, never its system prompt; the
    // passages count as read once an attempt starts.
    // A maintenance session's children are independent reviewers: no
    // context hooks, no backup model, a scoped API or local model only.
    let maintenance = maintenance_review(&caller.db, &caller.session_id).await;
    if maintenance && params.role != "review" {
        return denied("Maintenance delegation supports an independent review role only.".into());
    }
    let hooks = if maintenance {
        crate::context_turns::Outcome::default()
    } else {
        crate::context_turns::context_for_agent_start(
            &state,
            crate::context_turns::Start {
                event: "worker_start",
                user_id: caller.user_id.clone(),
                workspace_id: caller.workspace_id.clone(),
                session_id: caller.session_id.clone(),
                query: params.task_brief.clone(),
                role: Some(params.role.to_owned()),
                channel: None,
                access_on_start: true,
            },
        )
        .await
    };
    let allow_backup = params.allow_backup && !maintenance;
    let block = hooks.text.trim().to_owned();
    let pending = crate::context_turns::Pending::new(&caller.db, hooks.turn);
    // `resolveChildModel`: the lane's binding (its executor for a planned
    // child), the pre-spawn availability check, then `routePolicy`.
    let registry = ModelRegistry::new(caller.db.clone());
    let host = ApiRouteHost::load(&state, &caller.db).await;
    let space = space_role(&caller.db, &caller.user_id, caller.workspace_id.as_deref()).await;
    let who = Requester {
        user_id: Some(caller.user_id.clone()),
        in_space: space.is_some(),
        space_role: space,
        sponsor: None,
        workspace_id: caller.workspace_id.clone(),
        role: Some(params.role.to_owned()),
    };
    // A fork continues the parent's conversation (swarm/fork.ts); a parent
    // that has not reached a tool call (a vendor CLI) or a child meant to be
    // independent gets an ordinary child. Only a real fork skips the lane's
    // availability check: one that falls back runs on the lane model.
    let parent_handle = state
        .agents
        .get()
        .and_then(|h| h.manager().get(&parent.node.id));
    let fork_seed = fork_seed.filter(|_| fork_allowed(params.role, &params.topic, maintenance));
    // The fork's own row: the model its seed was sent on.
    let fork_row = match (&fork_seed, &parent_handle) {
        (Some(seed), Some(h)) => {
            let parent = h.context();
            let choice = ModelChoice {
                model_id: seed.model.clone(),
                name: parent.model_name.unwrap_or_default(),
                from_workspace: parent.model_from_workspace,
            };
            match row_for(&registry, &host, &who, &caller.user_id, &choice).await {
                Ok(r) => protect_row(&state, &caller, r)
                    .await
                    .ok()
                    .filter(|r| r.model_id == seed.model),
                Err(_) => None,
            }
        }
        _ => None,
    };
    if params.fork && fork_row.is_none() {
        tracing::info!(
            parent_agent_id = %parent.node.id,
            role = params.role,
            "spawn_child fork: not forkable here; starting an ordinary child"
        );
    }
    let route = match resolve_child_model(
        &registry,
        &host,
        &who,
        params.role,
        !params.plan.is_empty(),
        Some(&params.topic),
        PreSpawn {
            allow_backup,
            skip: fork_row.is_some(),
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    if let Some(why) = route_refusal(
        &registry,
        &host,
        &who,
        &route,
        params.primary_model.as_deref(),
    )
    .await
    {
        return denied(why);
    }
    let row = match row_for(&registry, &host, &who, &caller.user_id, &route.model).await {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    let row = match protect_row(&state, &caller, row).await {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    if maintenance && octipus_tools::cli_agent::worker::cli_tool_for(&row.model_id).is_some() {
        let set = if row.from_workspace {
            format!(
                " This workspace runs reviews on the CLI model '{}': ask the user to choose another one in the workspace's setup.",
                row.name
            )
        } else {
            String::new()
        };
        return denied(format!(
            "Maintenance reviewers require a scoped API or local model.{set}"
        ));
    }
    let settings = AgentSettings::read(&state).await;
    let caps = capabilities(&state, &caller.db).await;
    let caps_ref: Vec<&str> = caps.iter().map(String::as_str).collect();
    let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
    let role = CATALOG.roles.get(params.role).cloned().unwrap_or_default();
    // A planned child is a mechanical executor: it does not delegate.
    let can_spawn = depth == 1 && params.plan.is_empty();
    // A resume key matters only to a child on a resumable CLI whose parent
    // gives it a stable scope.
    let resume_key = params
        .resume_key
        .as_deref()
        .filter(|_| {
            octipus_tools::cli_agent::worker::cli_tool_for(&row.model_id)
                .is_some_and(|t| resume_style(t.adapter).is_some())
        })
        .and_then(|k| {
            child_resume_key(
                parent.resume_key.as_deref(),
                parent.node.depth == 0,
                &parent.node.role,
                params.role,
                k,
            )
        });
    let lite = is_small(&row, &settings);
    let mut system = if lite {
        role.lite_system_prompt.clone()
    } else {
        role.system_prompt.clone()
    };
    let skills = topic_skill_index(&caller, params.role, &params.task_brief).await;
    // A keyed child puts its brief-selected skills after the volatile marker
    // (`KEYED_CHILD_VOLATILE_MARKER`): a resumed CLI run re-sends only that
    // tail, and its vendor session is fingerprinted on what precedes it.
    let keyed = resume_key.is_some();
    if !skills.is_empty() && !keyed {
        let joined = format!("{system}\n\n{skills}");
        joined.trim().clone_into(&mut system);
    }
    let prompt_tail = if keyed {
        let tail = if skills.is_empty() {
            String::new()
        } else {
            format!("\n\n{skills}")
        };
        format!("{KEYED_CHILD_VOLATILE_MARKER}{tail}")
            .trim()
            .to_owned()
    } else {
        String::new()
    };
    // Never in a space, room or group session (`sessionAudience`).
    let memory = if crate::learning::session_audience(&caller.db, &caller.session_id)
        .await
        .is_ok_and(crate::learning::Audience::personal_memory_off)
    {
        String::new()
    } else {
        crate::meta_tools::memory_block(
            &caller.db,
            &caller.user_id,
            caller.workspace_id.as_deref(),
            &caller.session_id,
            Some(params.role),
            &params.task_brief,
        )
        .await
    };
    if can_spawn {
        // `${systemPrompt}\n\n${guidance}`.trim()
        let joined = format!("{system}\n\n{}", role.delegation_guidance);
        joined.trim().clone_into(&mut system);
    }
    // Enabled plugin packages' sections for this role (static, install-wide).
    let workspace = caller.workspace_id.as_deref();
    for (_, text) in crate::agent_host::plugin_sections(&state, workspace, params.role).await {
        system.push_str(&text);
    }
    let instructions =
        match crate::workspace_project::instructions(&caller.db, &caller.session_id).await {
            Ok(text) => text,
            Err(e) => return refused(e),
        };
    let selected = if maintenance {
        Ok(String::new())
    } else {
        crate::selected_skills::block(&state, &caller.user_id, &caller.session_id, &[]).await
    };
    let selected = match selected {
        Ok(text) => text,
        Err(e) => return refused(e),
    };
    let system =
        without_off_modules(&system, &modules, &caps_ref) + &instructions + &selected + &memory;
    // The child's tools: plan mode and a space's role strip what a planning
    // or read-only turn may not change (`stripMutatingTools`), a space's
    // personal-only tools go, and a depth-2 child holds no more than its
    // parent (`resolveChildTools`).
    let scope = ScopeContext {
        // Unknown counts as on: nothing is changed by mistake.
        plan_mode: crate::swarm_ext::plan_mode(&caller.db, &caller.session_id)
            .await
            .unwrap_or(true),
        space,
        // No turn runs natively with the `listen` trigger (listen runs no
        // agent turn here), so no parent is a listen turn: nothing to pass.
        trigger: None,
    };
    let mut globals: Vec<CatalogTool> = worker_global_tools(&caps_ref);
    globals.extend(
        ["list_tools", "describe_tool", "codemode"]
            .iter()
            .filter_map(|n| catalog_tool(n)),
    );
    // The process-wide tools every worker registers: what a fork's
    // inherited handlers keep when the rest (bound to the parent) are refused.
    let global_names: HashSet<String> = globals.iter().map(|t| t.name.clone()).collect();
    if can_spawn {
        globals.extend(role.meta.iter().cloned());
    }
    let mut specs: Vec<ToolSpec> = scoped_tools(globals, None, scope)
        .iter()
        .map(CatalogTool::spec)
        .collect();
    let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    let registered = scoped_tools(
        role_tools(
            &caller.db,
            params.role,
            lite,
            &modules,
            &caps_ref,
            maintenance,
        )
        .await,
        parent.allowed.as_ref(),
        scope,
    );
    let allowed: std::collections::HashSet<String> = registered
        .iter()
        .map(|t| t.tool_id.clone().unwrap_or_else(|| t.name.clone()))
        .collect();
    if row.provider != "cli" {
        specs.extend(direct_tools(&registered).iter().map(CatalogTool::spec));
    }
    let registered: Vec<String> = registered.into_iter().map(|t| t.name).collect();
    let available: Vec<String> = names.iter().chain(&registered).cloned().collect();
    // A plan whose every named tool is unavailable cannot run: the parent
    // re-plans instead of paying for a doomed child.
    let (missing, unrunnable) = plan_tool_gaps(&params.plan, &available);
    if unrunnable {
        return denied(format!(
            "spawn_child refused: every tool named in the plan is unavailable to the '{}' child (named: {}; available: {}). Re-plan using the child's tools.",
            params.role,
            missing.join(", "),
            if available.is_empty() {
                "none".to_owned()
            } else {
                available.join(", ")
            }
        ));
    }
    let topic_path = format!(
        "{} / {} / {}",
        parent.node.topic_path, params.topic, params.subtopic
    );
    let mut ancestry = parent.ancestry.clone();
    let message = compose_child_message(
        &Brief {
            original_request: &caller.original_request,
            topic_path: &topic_path,
            ancestry: &ancestry,
            params: &params,
            available: &available,
            executor: can_spawn && route.has_executor,
        },
        &names,
        can_spawn,
    );
    let message = if block.is_empty() {
        message
    } else {
        format!("{message}\n\n{block}")
    };
    ancestry.push(params.task_brief.clone());
    let ancestry: Vec<String> = ancestry.iter().map(|e| clip(e)).collect();
    let start_row = fork_row.as_ref().unwrap_or(&row);
    let fork_run = match (fork_row.as_ref(), &fork_seed, &parent_handle) {
        (Some(_), Some(seed), Some(h)) => {
            let names: Vec<String> = seed.specs.iter().map(|t| t.name.clone()).collect();
            let globals: HashSet<&str> = global_names.iter().map(String::as_str).collect();
            Some(ForkRun {
                refused: fork_refused(&names, &globals),
                parent_role: h.context().role,
                seed: Arc::clone(seed),
            })
        }
        _ => None,
    };
    let store: Arc<dyn SwarmStore> = Arc::new(PgSwarmStore::new(caller.db.clone()));
    let graph = state
        .agents
        .get()
        .map(|h| h.swarm.graphs.get(&caller.session_id));
    let events = state.agents.get().map(|h| HubEvents {
        hub: Arc::clone(&h.service.runner.hub),
        user_id: caller.user_id.clone(),
    });
    let policy = SpawnPolicy {
        graph: graph.as_deref(),
        persist: Some(Persist {
            store: &store,
            root_session_id: &caller.session_id,
            // Node's `swarmNodeRepository.create` passes neither.
            user_id: None,
            workspace_id: None,
            model: &start_row.model_id,
            planned: !params.plan.is_empty(),
            events: events.as_ref().map(|e| e as &dyn SwarmEvents),
        }),
        ..SpawnPolicy::default()
    };
    let brief = SpawnBrief {
        topic: params.topic.clone(),
        subtopic: params.subtopic.clone(),
        ancestry: parent.ancestry.clone(),
        mode: SpawnMode::Detach,
        fork: fork_run.is_some(),
        ..SpawnBrief::default()
    };
    let cfg = match state.native.as_ref() {
        Some(n) => n.swarm_config().await.unwrap_or_default(),
        None => octipus_agent::swarm::SwarmConfig::default(),
    };
    let node_id = uuid::Uuid::new_v4().simple().to_string();
    let request = SpawnRequest {
        id: node_id,
        role: params.role.to_owned(),
        task_brief: params.task_brief.clone(),
    };
    let detached = Arc::clone(&parent.detached);
    let child = ChildRun {
        state: &state,
        caller: &caller,
        parent_id: parent.node.id.clone(),
        row: start_row,
        registry: &registry,
        host: &host,
        who: &who,
        role: params.role,
        topic: if role.default_topic.is_empty() {
            params.role.to_owned()
        } else {
            role.default_topic.clone()
        },
        system: &system,
        prompt_tail,
        specs: &specs,
        settings: &settings,
        dispatch: &dispatch,
        ancestry: &ancestry,
        registered,
        allowed,
        resume_key,
        requested_model: route.routed.model_id.clone(),
        start_model: (start_row.model_id.clone(), start_row.name.clone()),
        fork: fork_run,
        allow_backup,
        inherited_tree: parent.tree.clone(),
        worktree_wanted: params.role == "coding",
        cfg: &cfg,
        worktree: tokio::sync::OnceCell::new(),
        attempt_tree: Mutex::default(),
        history: Mutex::default(),
        settled: std::sync::atomic::AtomicBool::new(false),
        hooks: &pending,
        turn_log: state
            .agents
            .get()
            .and_then(|h| h.manager().get(&parent.node.id))
            .and_then(|p| p.turn_log()),
        traces: Mutex::default(),
    };
    if let Some(reason) = &route.fallback_reason {
        // The routed model never ran: recorded as not started, so the
        // backup attempt carries the reason as its `fallbackReason`.
        child.skipped_attempt(&route.routed, reason);
    }
    let scorers = effective_scorers(Some(&params.shape), params.schema.as_ref(), &params.scorers);
    let wants_files = wants_file_evidence(Some(&params.shape), &scorers);
    // The gate's host runs `file_exists` and commands in the child's tree
    // and measures the diff: made after the tree is known, so a worktree
    // child is judged in its worktree.
    let _watch;
    let scorer_host = if params.scorers.is_empty() && !wants_files {
        None
    } else {
        let tree = child.tree_for(&row).await;
        let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (flag, node) = (Arc::clone(&abort), Arc::clone(&parent.node));
        _watch = AbortOnDrop(tokio::spawn(async move {
            node.cancelled().await;
            flag.store(true, Ordering::SeqCst);
        }));
        let turn = caller.child_turn(&request.id, params.role, &child.topic, &row.name);
        match crate::turn_tools::scorer_host(
            &state,
            turn,
            tree,
            child.allowed.contains("shell"),
            abort,
        )
        .await
        {
            Ok(h) => Some(h),
            Err(e) => return refused(format!("spawn_child refused: scorer gate unavailable: {e}")),
        }
    };
    let backup = RegistryBackup {
        registry: &registry,
        host: &host,
        who: &who,
    };
    let forking = child.fork.is_some();
    let routing = Routing {
        model: if forking {
            ModelChoice {
                model_id: start_row.model_id.clone(),
                name: start_row.name.clone(),
                from_workspace: start_row.from_workspace,
            }
        } else {
            route.model.clone()
        },
        route: route.route(),
        reason: SpawnReason::Normal,
        requested_model: route.routed.model_id.clone(),
        lane: route.lane.clone(),
        allow_backup,
        backup: Some(&backup),
        // A fork's one new message; the ordinary child's (with the context
        // block) is what an attempt on another model runs instead.
        message: if forking {
            fork_task_message(&params.task_brief, &params.shape, params.max_tokens)
        } else {
            message.clone()
        },
        contract_retries: cfg.contract_retries,
        fork: forking.then(|| octipus_agent::swarm::Fork {
            model_id: start_row.model_id.clone(),
            ordinary_message: message.clone(),
        }),
        wants_file_evidence: wants_files,
        scorers,
        scorer_host: scorer_host.as_ref().map(|h| h as &dyn ScorerHost),
    };
    // `agent.child`: the gates passed, so refusals stay out of the trace.
    let span = octipus_core::telemetry::agent_child(
        &parent.node.id,
        params.role,
        u64::from(depth),
        !params.plan.is_empty(),
    );
    let child_span = span.clone();
    let result = tracing::Instrument::instrument(
        spawn_child_routed(
            &parent.node,
            request,
            &brief,
            &levels,
            policy,
            routing,
            |node, attempt| {
                let detached = Arc::clone(&detached);
                let dispatch = dispatch.clone();
                let child = &child;
                let attempt = attempt.clone();
                async move {
                    // The child's whole run: too large to sit in its caller.
                    Box::pin(child.attempt(node, &attempt, |agent_id, handle, steering| {
                        detached.worker_started(&dispatch, agent_id, steer_into(handle, steering));
                    }))
                    .await
                }
            },
        ),
        span,
    )
    .await;
    if let Ok(r) = &result {
        octipus_core::telemetry::record_child_status(&child_span, r.status.as_str());
        if r.status != octipus_agent::swarm::ChildStatus::Ok {
            octipus_core::telemetry::fail(&child_span, "ChildFailed");
        }
    } else {
        octipus_core::telemetry::record_child_status(&child_span, "refused");
        octipus_core::telemetry::fail(&child_span, "SpawnRefused");
    }
    // The child's own worktree, if it got one: committed, reported and
    // merged when safe, also when the spawn failed (`runChildWithRetry`'s
    // `finally`).
    let own_tree = child.worktree.get().and_then(Option::as_ref);
    let mut result = match result {
        Ok(r) => r,
        Err(e) => {
            if let Some(wt) = own_tree {
                settle_worktree(wt, None).await;
            }
            // Set only once settled: a spawn dropped mid-settle settles again.
            child.settled.store(true, Ordering::SeqCst);
            return refused(e.0);
        }
    };
    result.attempt_tree.clone_from(&lock(&child.attempt_tree));
    if let Some(wt) = own_tree {
        settle_worktree(wt, Some(&mut result)).await;
    }
    child.settled.store(true, Ordering::SeqCst);
    // Closed on every way the child ends: answered, failed or cancelled.
    pending.finish(
        (!result.node_id.is_empty()).then(|| result.node_id.clone()),
        Some(result.output.clone().unwrap_or_default()),
        match result.status {
            octipus_agent::swarm::ChildStatus::Ok => "success",
            other => other.as_str(),
        },
    );
    result.attempts = std::mem::take(&mut *lock(&child.history));
    let traces = std::mem::take(&mut *lock(&child.traces));
    drop(child);
    record_outcome(&caller.db, &caller.session_id, params.role, &result).await;
    // Stored in the background, now that their verdict is.
    drop(traces);
    result.dispatch_id.get_or_insert(dispatch);
    result
}

impl Drop for ChildRun<'_> {
    /// `runChildWithRetry`'s `finally` for a dropped spawn: commit, report
    /// and clean the child's worktree in the background instead of leaking it.
    fn drop(&mut self) {
        if self.settled.load(Ordering::SeqCst) {
            return;
        }
        let Some(wt) = self.worktree.take().flatten() else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { settle_worktree(&wt, None).await });
        }
    }
}

/// Ends the task on drop (the scorer gate's cancel watcher).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `AgentWorker.steer`: guidance queued for the child's next model call
/// while it runs; refused once it ended.
fn steer_into(handle: Arc<AgentHandle>, steering: Steering) -> SteerFn {
    Arc::new(move |m: String| {
        if handle.status().is_terminal() {
            return false;
        }
        steering.steer(Message::user(m)).is_some()
    })
}

/// What an attempt that runs as the fork inherits (`ForkSeed`).
struct ForkRun {
    seed: Arc<octipus_agent::agent_manager::ForkSeed>,
    /// `forkRefusedTools`: inherited handlers bound to the parent run.
    refused: Vec<String>,
    /// The tools run under the parent's role: the fork holds no tool its
    /// parent does not.
    parent_role: String,
}

/// An executor answering [`FORK_REFUSAL`] for the parent-bound handlers.
fn refusing(inner: ToolExecutor, names: Vec<String>) -> ToolExecutor {
    Arc::new(move |name, args| {
        if names.iter().any(|n| n == name) {
            Some(Box::pin(async { Err(FORK_REFUSAL.to_owned()) }))
        } else {
            inner(name, args)
        }
    })
}

/// One child: what every attempt of it runs with.
struct ChildRun<'a> {
    state: &'a Arc<AppState>,
    caller: &'a Caller,
    parent_id: String,
    /// The row the child starts on.
    row: &'a ModelConfigRow,
    registry: &'a ModelRegistry,
    host: &'a ApiRouteHost,
    who: &'a Requester,
    role: &'static str,
    topic: String,
    system: &'a str,
    /// A keyed child's volatile tier: it opens the brief, not the system prompt.
    prompt_tail: String,
    specs: &'a [ToolSpec],
    settings: &'a AgentSettings,
    dispatch: &'a str,
    ancestry: &'a [String],
    /// The role's registered tools the child does not advertise: callable by
    /// name after discovery, nothing else.
    registered: Vec<String>,
    /// The tool keys the child holds: what its own children may hold.
    allowed: std::collections::HashSet<String>,
    /// The resolved `childResumeKey`, for a keyed child on a resumable CLI.
    resume_key: Option<String>,
    /// `appliedRoutePolicy.primaryModel`: the lane's routed model.
    requested_model: String,
    /// The model the child's first attempt runs on, and its row's name.
    start_model: (String, String),
    allow_backup: bool,
    /// A worktree child's ancestor tree, which this child works in too.
    inherited_tree: Option<std::path::PathBuf>,
    /// A coding child may get its own worktree.
    worktree_wanted: bool,
    cfg: &'a octipus_agent::swarm::SwarmConfig,
    /// This child's own worktree, made before its first attempt and kept
    /// by every retry (`None`: decided, it shares the tree).
    worktree: tokio::sync::OnceCell<Option<WorktreeHandle>>,
    /// The worktree the last attempt ran in: a result merges only from it.
    attempt_tree: Mutex<Option<std::path::PathBuf>>,
    /// The spawn's `DelegationAttempt` records, every attempt's.
    history: Mutex<Vec<Value>>,
    /// A real fork: its seed and the inherited handlers it refuses.
    fork: Option<ForkRun>,
    /// Set once the worktree was settled; a child dropped before that
    /// (parent cancelled mid-run) settles it from [`Drop`].
    settled: std::sync::atomic::AtomicBool,
    /// The context-hook record, counting each attempt's own tool calls.
    hooks: &'a crate::context_turns::Pending,
    /// The root turn's trajectory log, when it is recorded.
    turn_log: Option<Arc<TurnLog>>,
    /// The finished attempts' full traces: held until the scorers' verdict is
    /// recorded, then stored when dropped.
    traces: Mutex<Vec<TraceRun>>,
}

impl ChildRun<'_> {
    /// The tree an attempt works in: an ancestor's worktree, else this
    /// child's own, made on first use for a coding child that starts on a CLI
    /// (`prepareWorktree`; only a CLI worker honours `worktreePath`, so a
    /// native backup attempt stays on the shared tree).
    async fn tree_for(&self, row: &ModelConfigRow) -> Option<std::path::PathBuf> {
        if let Some(t) = &self.inherited_tree {
            return Some(t.clone());
        }
        let cli = |m: &str| octipus_tools::cli_agent::worker::cli_tool_for(m).is_some();
        if !self.worktree_wanted || !cli(&row.model_id) {
            return None;
        }
        self.worktree
            .get_or_init(|| async {
                if !cli(&self.row.model_id) {
                    return None;
                }
                // A non-host environment, or one that cannot reach the
                // worktrees directory, keeps the child in the approved project.
                let c = self.caller;
                let ws = c.workspace_id.as_deref();
                let environment = crate::routes::sessions::turn_environment(
                    self.state,
                    &c.user_id,
                    ws,
                    &c.session_id,
                )
                .await;
                if let Ok(Some((profile, _))) = environment {
                    let host = profile["backend"].as_str() == Some("host");
                    let root = octipus_agent::swarm::worktrees_root();
                    let reaches = profile["roots"].as_array().is_some_and(|r| {
                        r.iter().filter_map(Value::as_str).any(|r| {
                            octipus_tools::environment::path_in_environment(
                                r,
                                &root.to_string_lossy(),
                            )
                        })
                    });
                    if !host || !reaches {
                        return None;
                    }
                    // Only a dev-mode session's project gets worktrees.
                    dev_project(&c.db, &c.session_id).await?;
                }
                let (project, files) =
                    crate::project_folder::placed(self.state, &c.user_id, ws, &c.session_id)
                        .await
                        .inspect_err(|err| tracing::warn!(%err, "No worktree for this child"))
                        .ok()??;
                // A worktree shows the child all of the repository.
                let folder = project.clone();
                tokio::task::spawn_blocking(move || {
                    octipus_tools::git::repository::contained(&files, &folder, false)
                })
                .await
                .map_err(|e| e.to_string())
                .flatten()
                .inspect_err(|err| tracing::warn!(%err, "No worktree for this child"))
                .ok()??;
                let project = std::path::PathBuf::from(project);
                prepare_worktree(self.cfg, &project).await
            })
            .await
            .as_ref()
            .map(|w| w.path.clone())
    }

    /// `recordSkippedAttempt`: an attempt never started because the routed
    /// model was unavailable. In memory only: no agent row stores it.
    fn skipped_attempt(&self, routed: &ModelChoice, reason: &str) {
        let mut history = lock(&self.history);
        let now = iso_now();
        let mut a = Map::new();
        a.insert("dispatchId".into(), json!(self.dispatch));
        a.insert("requestedModel".into(), json!(routed.model_id));
        a.insert("selectedModel".into(), json!(routed.model_id));
        a.insert("selectedModelName".into(), json!(routed.name));
        a.insert("route".into(), json!("primary"));
        a.insert(
            "executionId".into(),
            json!(uuid::Uuid::new_v4().to_string()),
        );
        a.insert("sequence".into(), json!(history.len() + 1));
        a.insert("agentId".into(), json!(""));
        a.insert("uiAgentId".into(), json!(""));
        a.insert("accountIdentity".into(), json!("not_reported"));
        a.insert("startedAt".into(), json!(now));
        a.insert("endedAt".into(), json!(now));
        a.insert("status".into(), json!("not_started"));
        a.insert(
            "error".into(),
            json!(reason.chars().take(16_000).collect::<String>()),
        );
        history.push(Value::Object(a));
    }

    /// `runDelegationAttempt` before the run: the attempt's record, stored
    /// on the agent row as `running`. Its index in the history.
    async fn open_attempt(&self, agent_id: &str, row: &ModelConfigRow, route: Route) -> usize {
        let at = {
            let mut history = lock(&self.history);
            let mut a = Map::new();
            a.insert("dispatchId".into(), json!(self.dispatch));
            a.insert("agentId".into(), json!(agent_id));
            a.insert("uiAgentId".into(), json!(agent_id));
            a.insert(
                "appliedRoutePolicy".into(),
                json!({"primaryModel": self.requested_model, "backupAllowed": self.allow_backup}),
            );
            a.insert("requestedModel".into(), json!(self.requested_model));
            a.insert("selectedModel".into(), json!(row.model_id));
            a.insert("selectedModelName".into(), json!(row.name));
            a.insert("route".into(), json!(route.as_str()));
            if let Some(last) = history.last() {
                let reason = last
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("Retry after an unsuccessful attempt"));
                a.insert("fallbackReason".into(), reason);
            }
            a.insert("selectedProvider".into(), json!(row.provider));
            a.insert("accountIdentity".into(), json!("not_reported"));
            a.insert(
                "executionId".into(),
                json!(uuid::Uuid::new_v4().to_string()),
            );
            a.insert("sequence".into(), json!(history.len() + 1));
            a.insert("startedAt".into(), json!(iso_now()));
            a.insert("status".into(), json!("running"));
            history.push(Value::Object(a));
            history.len() - 1
        };
        self.persist_attempts(agent_id).await;
        at
    }

    /// `runDelegationAttempt`'s `finally`: the outcome, masked by the
    /// vault values (`redactAgentDiagnostics`, whose reads are audited),
    /// stored again.
    async fn close_attempt(&self, at: usize, agent_id: &str, error: Option<String>) {
        if let Some(Value::Object(a)) = lock(&self.history).get_mut(at) {
            let status = if error.is_some() {
                "failed"
            } else {
                "completed"
            };
            a.insert("status".into(), json!(status));
            if let Some(e) = error {
                // ponytail: `redactedCommand` (command-line secrets) not applied.
                a.insert(
                    "error".into(),
                    json!(e.chars().take(16_000).collect::<String>()),
                );
            }
            a.insert("endedAt".into(), json!(iso_now()));
        }
        let values = crate::routes::agents_views::vault_values(
            self.state,
            &self.caller.user_id,
            self.caller.workspace_id.as_deref(),
        )
        .await;
        if let Some(a) = lock(&self.history).get_mut(at) {
            match values {
                Ok(v) => *a = octipus_tools::credential_redaction::redact_credential_data(a, &v),
                Err(_) => {
                    if let Value::Object(m) = a {
                        m.insert(
                            "error".into(),
                            json!("Failure details withheld: credential redaction unavailable"),
                        );
                        m.remove("stderr");
                    }
                }
            }
        }
        self.persist_attempts(agent_id).await;
    }

    async fn persist_attempts(&self, agent_id: &str) {
        let mine: Vec<Value> = lock(&self.history)
            .iter()
            .filter(|a| a.get("agentId").and_then(Value::as_str) == Some(agent_id))
            .cloned()
            .collect();
        merge_metadata(
            &self.caller.db,
            agent_id,
            json!({"delegationAttempts": mine}),
        )
        .await;
    }

    /// `singleSpawnAndRun` for one attempt: the agent (id = the node's),
    /// its loop on the routed model, its run.
    #[allow(clippy::too_many_lines)] // one port of singleSpawnAndRun
    async fn attempt(
        &self,
        node: Arc<SwarmNode>,
        attempt: &Attempt,
        started: impl FnOnce(&str, Arc<AgentHandle>, Steering),
    ) -> AttemptOutcome {
        let message = attempt.message.as_str();
        // A fork attempt on the seed's model; any other runs the ordinary child.
        let fork = self.fork.as_ref().filter(|_| attempt.fork);
        let fail = |e: String| AttemptOutcome {
            result: Err(ChildError::Other(e)),
            counters: None,
        };
        // The attempt's model: the start model, or the lane backup, which may
        // be another row with the same model id.
        let moved;
        let (id, name) = &self.start_model;
        let to = &attempt.model;
        let row = if to.model_id == *id && (to.name.is_empty() || to.name == *name) {
            self.row
        } else {
            let found = row_for(
                self.registry,
                self.host,
                self.who,
                &self.caller.user_id,
                &attempt.model,
            )
            .await;
            match found {
                Ok(r) => match protect_row(self.state, self.caller, r).await {
                    Ok(r) => {
                        moved = r;
                        &moved
                    }
                    Err(e) => return fail(e),
                },
                Err(e) => return fail(e),
            }
        };
        let tree = self.tree_for(row).await;
        lock(&self.attempt_tree).clone_from(&tree);
        let Some(host) = self.state.agents.get() else {
            return fail("agent runtime not ready".into());
        };
        let manager = host.manager();
        let handle = match host
            .spawn(SpawnOptions {
                id: Some(node.id.clone()),
                session_id: self.caller.session_id.clone(),
                user_id: self.caller.user_id.clone(),
                workspace_id: self.caller.workspace_id.clone(),
                funding: Some("own".into()),
                topic: self.topic.clone(),
                model: row.model_id.clone(),
                role: self.role.to_owned(),
                parent_agent_id: Some(self.parent_id.clone()),
                model_name: Some(row.name.clone()),
                model_from_workspace: row.from_workspace,
                delegation_dispatch_id: Some(self.dispatch.to_owned()),
                // Node's ambient run id: a child's events carry the turn's.
                run_id: manager
                    .get(&self.parent_id)
                    .and_then(|p| p.context().run_id),
                origin: Some(octipus_agent::persistence::resolve_agent_origin(
                    Some(&self.parent_id),
                    "user",
                    // ponytail: Node's ambient request channel; a root turn of
                    // another channel (slack, voice) passes it with its item.
                    Some("api"),
                    &octipus_agent::persistence::AmbientOrigin::default(),
                )),
                ..SpawnOptions::default()
            })
            .await
        {
            Ok(h) => h,
            Err(e) => return fail(e.to_string()),
        };
        let id = handle.id();
        // From here a dropped attempt (the outer timeout or cancel in
        // `run_node` wins its select) still ends the agent.
        let unfinished = Unfinished {
            run: self,
            handle: Arc::clone(&handle),
            node: Arc::clone(&node),
            id: id.clone(),
        };
        // The child may itself delegate: register it as a parent.
        if node.depth == 1 {
            host.swarm.parents().insert(
                id.clone(),
                Arc::new(Parent {
                    detached: detached(
                        self.state,
                        &self.caller.db,
                        &node,
                        &self.cfg.level_defaults,
                    ),
                    node: Arc::clone(&node),
                    ancestry: self.ancestry.to_vec(),
                    allowed: Some(self.allowed.clone()),
                    tree: tree.clone(),
                    resume_key: self.resume_key.clone(),
                }),
            );
        }
        // CLI cwd and the child's tools work in the same tree.
        let _tree = tree
            .as_deref()
            .map(|t| crate::turn_tools::tree_scope(&id, t));
        let inner = crate::agent_host::tools(
            self.state,
            self.caller.child_turn(
                &id,
                fork.map_or(self.role, |f| &f.parent_role),
                &self.topic,
                &row.name,
            ),
        )
        .await;
        let executor = executor(
            inner,
            Caller {
                parent: crate::turn_tools::AgentRef::Fixed(id.clone()),
                ..self.caller.clone()
            },
        );
        // `list_tools` shows this child what its role may use.
        let _tool_set = crate::root_tools::ToolSet::new(
            &id,
            self.specs
                .iter()
                .map(|t| t.name.clone())
                .chain(self.registered.iter().cloned())
                .collect(),
        );
        let counters = Arc::new(Counters::default());
        let executor = match fork {
            Some(f) => refusing(executor, f.refused.clone()),
            None => executor,
        };
        let counted = counters.wrap(executor);
        let tools = octipus_agent::service::executed_tools(
            fork.map_or(self.specs, |f| &f.seed.specs[..]),
            Some(&counted),
        );
        let registered = self.registered.clone();
        let cli_executor = counted.clone();
        let is_fork = fork.is_some();
        let fallback: ToolExecutor = Arc::new(move |name, args| {
            // A fork runs only the tools its seed advertised: nothing named
            // by hand reaches the turn executor past the parent's own set.
            if !is_fork && registered.iter().any(|n| n == name) {
                counted(name, args)
            } else {
                None
            }
        });
        let config = LoopConfig {
            model: row.model_id.clone(),
            max_iterations: self.settings.max_iterations,
            context_window: usable_window(row, self.settings.context_window),
            max_token_budget: node.budget().tokens_cap,
            tool_output_soft_cap: octipus_agent::DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_secs(2),
        };
        let usage = octipus_agent::service::UsageContext {
            hidden: false,
            user_id: self.caller.user_id.clone(),
            session_id: self.caller.session_id.clone(),
            agent_id: id.clone(),
            workspace_id: self.caller.workspace_id.clone(),
            model_name: row.name.clone(),
            provider: row.provider.clone(),
        };
        let store = Arc::clone(&host.store);
        let tools_sink = octipus_agent::service::tool_sink(Arc::clone(&store), usage.clone());
        let meta = match fork {
            // A fork's requests route as its parent's, and it refuses the
            // handlers bound to the parent (`forkMetadata`).
            Some(f) => json!({"fork": {}, "forkRefusedTools": f.refused}),
            None => json!({"promptComposition": measure_agent_prompt(
                self.system,
                self.role,
                &row.model_id,
                u64::try_from(row.context_window).ok().filter(|w| *w > 0),
                self.specs,
                message,
                Utc::now(),
            )}),
        };
        merge_metadata(&self.caller.db, &id, meta).await;
        let mut agent = Agent::new(
            KeyedProvider::new(
                self.state,
                row.clone(),
                Content::of_session(&self.caller.session_id),
            )
            .with_cli_turn(Some(cli_executor), false)
            .with_cli_scope(Some(id.clone()), self.topic.clone(), self.role)
            // A CLI row works in the child's worktree under its key.
            .with_cli_tree(self.resume_key.clone(), tree.clone()),
            config,
            fork.map_or_else(|| self.system.to_owned(), |_| String::new()),
            tools,
        );
        agent = match fork {
            // A fork starts from its parent's conversation, system messages
            // included, and adds nothing ahead of it: a byte there is a cold
            // prefix.
            Some(f) => {
                agent.load_history(f.seed.messages.iter().cloned());
                agent
            }
            // The date rides in the brief (`composeChildMessage`): no stamp on
            // the system prompt, as Node's child sends none.
            None => agent.with_prompt_context(self.prompt_tail.clone()),
        };
        let mut agent = agent
            .with_handle(Arc::clone(&handle))
            .with_tool_sink(tools_sink)
            .with_usage_sink(Arc::new(move |call| {
                let (store, usage) = (Arc::clone(&store), usage.clone());
                Box::pin(async move {
                    if let Err(err) = store.log_usage(&usage, &call).await {
                        tracing::error!(%err, "Usage persistence failed");
                    }
                })
            }))
            .with_tool_fallback(fallback);
        let mut trace = None;
        if let Some(log) = &self.turn_log {
            handle.set_turn_log(Arc::clone(log));
            trace = log.open_trace(RunInfo {
                agent_id: id.clone(),
                parent_agent_id: Some(self.parent_id.clone()),
                role: self.role.to_owned(),
                model_name: row.name.clone(),
                model_id: row.model_id.clone(),
                provider: row.provider.clone(),
            });
            agent = agent.with_log(
                RunLog::new(Arc::clone(log), trace.as_ref()).with_provider(row.provider.clone()),
            );
        }
        lock(&host.swarm.steering).insert(id.clone(), agent.steering());
        started(&id, Arc::clone(&handle), agent.steering());
        self.hooks.bind(&id);
        let at = self.open_attempt(&id, row, attempt.route).await;
        handle.start();
        let run = tokio::select! {
            biased;
            () = node.cancelled() => Err(AgentError::Stopped),
            r = agent.run(message) => r,
        };
        node.record_spend(handle.billable_tokens());
        if let Some(mut trace) = trace {
            let (outcome, text) = match &run {
                Ok(out) => (Outcome::Success, out.text.clone()),
                Err(AgentError::Stopped) => (Outcome::Cancelled, String::new()),
                Err(_) => (Outcome::Failure, String::new()),
            };
            trace.settle(outcome, text);
            lock(&self.traces).push(trace);
        }
        let result = match run {
            Ok(out) => {
                handle.complete(&out.text);
                Ok(out.text)
            }
            Err(AgentError::Stopped) => {
                handle.stop("parent_stop");
                Err(ChildError::Cascaded {
                    agent_id: id.clone(),
                    reason: None,
                })
            }
            Err(e) => {
                handle.fail(&e.to_string());
                Err(ChildError::Other(e.to_string()))
            }
        };
        self.close_attempt(at, &id, result.as_ref().err().map(ToString::to_string))
            .await;
        host.swarm.forget(&id);
        link_agent(&self.caller.db, &id, &self.parent_id).await;
        unfinished.disarm();
        AttemptOutcome {
            result,
            counters: match handle.effects() {
                Some(effects) => Some(counters.snapshot().merge(&effects)),
                // The CLI's own tools were not seen: that is no evidence.
                None if row.provider == "cli" => None,
                None => Some(counters.snapshot()),
            },
        }
    }
}

/// An attempt dropped before its own cleanup ran: the agent stops (its
/// concurrency slot freed), leaves the parent map, and its attempt record
/// and parent link are stored in the background.
struct Unfinished<'b, 'a> {
    run: &'b ChildRun<'a>,
    handle: Arc<AgentHandle>,
    node: Arc<SwarmNode>,
    id: String,
}

impl Unfinished<'_, '_> {
    fn disarm(mut self) {
        self.id.clear();
    }
}

impl Drop for Unfinished<'_, '_> {
    fn drop(&mut self) {
        if self.id.is_empty() {
            return;
        }
        if !self.handle.status().is_terminal() {
            self.node.record_spend(self.handle.billable_tokens());
            self.handle.stop("parent_stop");
        }
        if let Some(host) = self.run.state.agents.get() {
            host.swarm.forget(&self.id);
        }
        let reason = ChildError::Cascaded {
            agent_id: self.id.clone(),
            reason: None,
        }
        .to_string();
        // Found by agent id, not index: the drop may land inside
        // `open_attempt`'s persistence await, after its record was pushed.
        let mine: Vec<Value> = lock(&self.run.history)
            .iter_mut()
            .filter(|a| a.get("agentId").and_then(Value::as_str) == Some(self.id.as_str()))
            .map(|a| {
                if let Value::Object(m) = a
                    && m.get("status").and_then(Value::as_str) == Some("running")
                {
                    m.insert("status".into(), json!("failed"));
                    m.insert("error".into(), json!(reason));
                    m.insert("endedAt".into(), json!(iso_now()));
                }
                a.clone()
            })
            .collect();
        let (db, id, parent) = (
            self.run.caller.db.clone(),
            std::mem::take(&mut self.id),
            self.run.parent_id.clone(),
        );
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    merge_metadata(&db, &id, json!({"delegationAttempts": mine})).await;
                    link_agent(&db, &id, &parent).await;
                });
            }
            Err(e) => tracing::error!(%e, agent_id = %id, "Dropped child attempt not stored"),
        }
    }
}

/// `getToolsForRole(role)`: the root's registered role tools whose group
/// the role's `tool_ids` names, within `capabilities`. A role that cannot be
/// read registers none. The policy filters are [`scoped_tools`].
async fn role_tools(
    db: &PgPool,
    role: &str,
    lite: bool,
    modules: &[&str],
    caps: &[&str],
    maintenance: bool,
) -> Vec<CatalogTool> {
    // A maintenance review holds the two companion tools and nothing else.
    if maintenance {
        return registered_root_tools(lite, modules)
            .into_iter()
            .filter(|t| {
                matches!(
                    t.name.as_str(),
                    "companion__maintenance_inspect" | "companion__maintenance_review"
                )
            })
            .collect();
    }
    let ids: Vec<String> = match sqlx::query_scalar::<_, String>(
        "SELECT tool_ids::text FROM roles WHERE role = $1",
    )
    .bind(role)
    .fetch_optional(db)
    .await
    {
        Ok(v) => v
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default(),
        Err(err) => {
            tracing::warn!(%err, role, "Role tools unreadable; the child calls only its advertised tools");
            Vec::new()
        }
    };
    registered_root_tools(lite, modules)
        .into_iter()
        .filter(|t| t.tool_id.as_ref().is_some_and(|id| ids.contains(id)))
        .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
        .collect()
}

/// The child's tool executor's side-effect counters (`getSideEffectCounters`).
#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    errors: AtomicU64,
    by_name: Mutex<std::collections::BTreeMap<String, u64>>,
}

impl Counters {
    fn wrap(self: &Arc<Self>, inner: ToolExecutor) -> ToolExecutor {
        let me = Arc::clone(self);
        Arc::new(move |name, args| {
            let run = inner(name, args)?;
            let (me, name) = (Arc::clone(&me), name.to_owned());
            Some(Box::pin(async move {
                me.calls.fetch_add(1, Ordering::Relaxed);
                let out = run.await;
                if out.is_ok() {
                    *me.by_name
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(name)
                        .or_default() += 1;
                } else {
                    me.errors.fetch_add(1, Ordering::Relaxed);
                }
                out
            }))
        })
    }

    fn snapshot(&self) -> SideEffectCounters {
        SideEffectCounters {
            tool_calls: self.calls.load(Ordering::Relaxed),
            tool_errors: self.errors.load(Ordering::Relaxed),
            by_name: self
                .by_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            ..SideEffectCounters::default()
        }
    }
}

/// `agentRepository.mergeMetadata`.
async fn merge_metadata(db: &PgPool, agent_id: &str, patch: Value) {
    // The row is written by the persistence queue; wait for it briefly.
    for _ in 0..50 {
        match sqlx::query(
            "UPDATE agents SET metadata = coalesce(metadata, '{}'::jsonb) || $2::jsonb WHERE id = $1",
        )
        .bind(agent_id)
        .bind(patch.to_string())
        .execute(db)
        .await
        {
            Ok(r) if r.rows_affected() > 0 => return,
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(err) => {
                tracing::warn!(%err, %agent_id, "Prompt sizes not stored on the agent row");
                return;
            }
        }
    }
}

/// `skills.triggers` holds one of these in the lower-cased brief.
fn trigger_hit(triggers: &str, brief: &str) -> bool {
    serde_json::from_str::<Vec<Value>>(triggers)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .any(|t| !t.is_empty() && brief.contains(&t.to_lowercase()))
}

/// One index line (`buildPromptSummary` of a skill).
pub(crate) fn skill_line(id: &str, name: &str, description: &str) -> String {
    let desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let desc = if desc.chars().count() > 200 {
        format!("{}…", desc.chars().take(197).collect::<String>())
    } else if desc.is_empty() {
        "(no description)".to_owned()
    } else {
        desc
    };
    format!("- `{id}` **{name}** — {desc}")
}

/// The spawner's topic-skill block: `discoverSkillIds({ topic: role,
/// message: taskBrief, userId })`, then `buildPromptSummary` under
/// `# Domain Knowledge (topic index)`; empty when none or on a failure
/// (Node logs it and the child runs without).
// ponytail: the vector set (query embedding) and mounted external skills
// are not ported: with an embedding model bound only the stale learned
// fallback stands in; a space child is treated as a personal one.
async fn topic_skill_index(caller: &Caller, role: &str, brief: &str) -> String {
    let ws = caller.workspace_id.as_deref();
    match discover_skills(&caller.db, &caller.user_id, ws, role, brief).await {
        Ok(lines) if !lines.is_empty() => format!(
            "# Domain Knowledge (topic index)\nAvailable skills (call `get_skill` with the id to load the full spec):\n{}",
            lines.join("\n")
        ),
        Ok(_) => String::new(),
        Err(err) => {
            tracing::error!(%err, role, "Skill injection failed — child will run WITHOUT domain knowledge");
            String::new()
        }
    }
}

/// Only skills that the workspace `ws` reaches are looked at.
async fn discover_skills(
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
    role: &str,
    brief: &str,
) -> Result<Vec<String>, sqlx::Error> {
    const ASSIGNED: &str = "EXISTS (SELECT 1 FROM skill_topic_assignments a
        WHERE a.skill_id = s.id AND a.topic = ANY($2) AND a.is_active)";
    const LEARNED: &str = "(s.user_id = $1::uuid AND NOT s.is_system AND NOT EXISTS
        (SELECT 1 FROM skill_topic_assignments a WHERE a.skill_id = s.id))";
    let here = octipus_rag::workspace_rule("s.workspace_id", "$3");
    let mut names = vec![role.to_owned()];
    let canonical = octipus_agent::swarm::canonical_topic(role);
    if canonical != role {
        names.push(canonical.to_owned());
    }
    let brief = brief.to_lowercase();
    // always_inject, the stale fallback (both assigned) and trigger hits.
    let rows: Vec<(String, String, bool, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT s.id, s.triggers::text, s.always_inject, s.description_embedding IS NULL, {ASSIGNED}
         FROM skills s WHERE s.archived_at IS NULL AND ({ASSIGNED} OR {LEARNED}) AND {here}"
    )))
    .bind(user)
    .bind(&names)
    .bind(ws)
    .fetch_all(db)
    .await?;
    let mut ids: Vec<String> = rows
        .into_iter()
        .filter(|(_, triggers, always, stale, assigned)| {
            (*assigned && (*always || *stale)) || trigger_hit(triggers, &brief)
        })
        .map(|r| r.0)
        .collect();
    let embedded = crate::routes::knowledge::embedding_on(db).await?;
    let learned = if embedded {
        "AND s.description_embedding IS NULL ORDER BY s.updated_at DESC, s.id LIMIT 3"
    } else {
        "ORDER BY s.last_used_at DESC NULLS LAST, s.created_at DESC, s.id LIMIT 10"
    };
    let recent: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT s.id FROM skills s WHERE s.archived_at IS NULL AND {LEARNED} AND {} {learned}",
        octipus_rag::workspace_rule("s.workspace_id", "$2")
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    ids.extend(recent);
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // `visibleOnly`, then `getByIds` (visible, not hidden, by id).
    let found: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.id, s.name, s.description FROM skills s
         WHERE s.id = ANY($2) AND (s.is_system OR s.user_id = $1::uuid
           OR s.org_id IN (SELECT m.org_id FROM org_members m WHERE m.user_id = $1::uuid))
           AND s.id NOT IN (SELECT h.skill_id FROM hidden_skills h WHERE h.user_id::text = $3)
         ORDER BY s.id",
    )
    .bind(user)
    .bind(&ids)
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(found
        .iter()
        .map(|(id, name, d)| skill_line(id, name, d.as_deref().unwrap_or_default()))
        .collect())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `new Date().toISOString()`.
fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `backfillAgentLink`: the child's row names its parent and its node.
async fn link_agent(db: &PgPool, child: &str, parent: &str) {
    if let Err(err) =
        sqlx::query("UPDATE agents SET parent_agent_id = $2, swarm_node_id = $1 WHERE id = $1")
            .bind(child)
            .bind(parent)
            .execute(db)
            .await
    {
        tracing::warn!(%err, %child, "agent link backfill failed");
    }
}

/// After the ladder: the scorer gate's evidence row.
async fn record_outcome(db: &PgPool, session_id: &str, role: &str, r: &ChildResult) {
    let Some(outcome) = &r.scorer_outcome else {
        return;
    };
    if r.node_id.is_empty() {
        return;
    }
    let failures: Vec<Value> = outcome
        .failures
        .iter()
        .map(|f| json!({"scorer": f.scorer, "reason": f.reason}))
        .collect();
    if let Err(err) = sqlx::query(
        "INSERT INTO verification_evidence (session_id, node_id, stage, kind, passed, detail)
         VALUES ($1::uuid, $2, $3, 'side_effect', $4, $5::jsonb)",
    )
    .bind(session_id)
    .bind(&r.node_id)
    .bind(role)
    .bind(outcome.passed)
    .bind(json!({"failures": failures, "scorers": outcome.ran}).to_string())
    .execute(db)
    .await
    {
        tracing::warn!(%err, node_id = %r.node_id, "scorer evidence not recorded");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_child_is_asked_by_a_person_only_if_its_parent_is() {
        use crate::turn_tools::Asked;

        let mut caller = super::Caller {
            state: std::sync::Weak::new(),
            db: sqlx::PgPool::connect_lazy("postgres://127.0.0.1:9/none").unwrap(),
            user_id: "u".into(),
            session_id: "s".into(),
            workspace_id: None,
            parent: crate::turn_tools::AgentRef::RootOf("s".into()),
            original_request: String::new(),
            monitor: false,
            unattended: true,
            asked: Asked::Nobody,
        };
        let child = |caller: &super::Caller| caller.child_turn("c", "coding", "coding", "m");
        // The trigger alone does not tell.
        assert_eq!(child(&caller).trigger, "user");
        for asked in [Asked::Nobody, Asked::PickedUp, Asked::Person] {
            caller.asked = asked;
            assert_eq!(child(&caller).asked, asked);
        }
    }

    #[test]
    fn a_read_only_turn_refuses_all_but_the_reads() {
        let (session, user) = ("ro-gate-test", "u");
        for n in [
            "create_pipeline",
            "run_skill_script",
            "update_skill",
            "spawn_child",
        ] {
            assert_eq!(
                super::read_only_refusal(session, user, n),
                None,
                "{n} unmarked"
            );
        }
        octipus_tools::read_only_turn::begin(session);
        for n in [
            "create_pipeline",
            "run_skill_script",
            "update_skill",
            "spawn_child",
        ] {
            assert!(super::read_only_refusal(session, user, n).is_some(), "{n}");
        }
        for n in ["list_tools", "get_pipeline_status"] {
            assert_eq!(super::read_only_refusal(session, user, n), None, "{n}");
        }
        octipus_tools::read_only_turn::end(session);
    }

    use super::*;

    #[test]
    fn skill_index_lines_match_node() {
        assert!(trigger_hit(r#"["SQL", ""]"#, "name one sql index"));
        assert!(!trigger_hit("[]", "anything"));
        assert_eq!(skill_line("s1", "T", "  a \n b "), "- `s1` **T** — a b");
        assert_eq!(skill_line("s1", "T", ""), "- `s1` **T** — (no description)");
        assert!(skill_line("s", "T", &"x".repeat(300)).ends_with(&format!("{}…", "x".repeat(197))));
    }

    /// Review 553448b9 #4: `steer_child` reaches a running child's steering
    /// queue, and is refused once the child ended.
    #[tokio::test]
    async fn steer_child_reaches_the_running_childs_queue() {
        let manager = octipus_agent::agent_manager::AgentManager::new(4);
        let handle = manager.spawn(SpawnOptions::default()).unwrap();
        let steering = Steering::default();
        let d = DetachedChildren::new(SwarmNode::root("r", "general", &LevelDefaults::default()));
        d.detach("c1", PendingInfo::default(), 4, std::future::pending())
            .unwrap();
        d.worker_started(
            "c1",
            &handle.id(),
            steer_into(Arc::clone(&handle), steering.clone()),
        );
        handle.start();
        assert!(d.steer("c1", "STEER-MARK").starts_with("Guidance queued"));
        assert!(steering.pending());
        handle.complete("done");
        assert!(d.steer("c1", "late").contains("no longer accepts guidance"));
    }

    #[test]
    fn roles_resolve_like_node() {
        assert_eq!(resolve_role(Some("data"), ""), Some("data"));
        assert_eq!(resolve_role(Some("database"), "x"), Some("data"));
        assert_eq!(resolve_role(None, "security"), Some("security"));
        assert_eq!(resolve_role(Some("nope"), "nope"), None);
    }

    #[test]
    fn validation_defaults_topic_and_subtopic() {
        let p = validate(&json!({"role": "data", "taskBrief": "x"})).unwrap();
        assert_eq!((p.topic.as_str(), p.subtopic.as_str()), ("data", "data"));
        assert_eq!((p.shape.as_str(), p.max_tokens), ("summary", 2000.0));
        assert!(validate(&json!({"role": "data"})).is_err());
        assert!(validate(&json!({"role": "data", "taskBrief": "x", "plan": "p"})).is_err());
        assert!(
            validate(&json!({"role": "data", "taskBrief": "x", "scorers": [{"kind": "nope"}]}))
                .is_err()
        );
        assert!(validate(&json!({"role": "data", "taskBrief": "x", "resumeKey": "a b"})).is_err());
        assert!(
            validate(&json!({"role": "data", "taskBrief": "x", "routePolicy": {"x": 1}})).is_err()
        );
        let p = validate(&json!({
            "role": "data", "taskBrief": "x", "fork": true, "resumeKey": " k1 ",
            "scorers": [{"kind": "non_empty"}],
            "routePolicy": {"primaryModel": "m", "allowBackup": false},
            "handoff": {"reason": "r", "completedWork": "c", "remainingWork": "w", "files": "f", "verification": "v"},
        }))
        .unwrap();
        assert!(p.task_brief.contains("HANDOFF FROM PARENT") && p.task_brief.contains("files: f"));
        assert_eq!(p.scorers.len(), 1);
        assert_eq!(
            (p.resume_key.as_deref(), p.primary_model.as_deref()),
            (Some("k1"), Some("m"))
        );
        assert!(p.fork && !p.allow_backup);
        assert!(
            validate(&json!({"role": "data", "taskBrief": "x", "fork": true, "plan": ["a"]}))
                .is_err()
        );
    }

    #[test]
    fn every_child_role_has_a_recorded_prompt() {
        for role in CHILD_ROLES {
            let r = CATALOG.roles.get(role).unwrap();
            assert!(!r.system_prompt.is_empty() && r.meta.len() == 4, "{role}");
        }
    }

    #[test]
    fn child_message_names_its_ancestry_once() {
        let p = validate(&json!({"role": "data", "taskBrief": "CHILD-TABLE"})).unwrap();
        let ancestry = ["CHILD-AUDIT".to_owned(), "CHILD-AUDIT".to_owned()];
        let m = compose_child_message(
            &Brief {
                original_request: "Act",
                topic_path: "root / data / data",
                ancestry: &ancestry,
                params: &p,
                available: &[],
                executor: false,
            },
            &["list_tools".into()],
            false,
        );
        assert!(m.starts_with("\n\nCURRENT DATE/TIME: "));
        assert_eq!(m.matches("CHILD-AUDIT").count(), 1);
        assert!(m.ends_with(
            "Expected output: summary (max 2000 tokens). Return only the deliverable — no preamble."
        ));
    }
}

#[cfg(test)]
mod plugin_executor_tests {
    use super::*;
    use crate::run_protection_tests::{USER, rig};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_planned_child_runs_on_the_lanes_plugin_executor() {
        let rig = rig(false).await;
        rig.exec(
            "INSERT INTO model_config (name, provider, model_id, is_enabled)
             VALUES ('plugin/demo/m', 'plugin', 'm', true);
             INSERT INTO topics_config (topic, executor_model) VALUES ('build', 'plugin/demo/m')
             ON CONFLICT (topic) DO UPDATE SET executor_model = 'plugin/demo/m';",
        )
        .await;
        let registry = ModelRegistry::new(rig.db.clone());
        let host = ApiRouteHost::load(&rig.state, &rig.db).await;
        let who = Requester {
            user_id: Some(USER.into()),
            in_space: false,
            space_role: None,
            sponsor: None,
            workspace_id: None,
            role: Some("coding".into()),
        };
        let pre_spawn = PreSpawn {
            allow_backup: false,
            skip: true,
        };
        let routed = resolve_child_model(&registry, &host, &who, "build", true, None, pre_spawn)
            .await
            .unwrap();
        assert!(routed.via_executor);
        let row = row_for(&registry, &host, &who, USER, &routed.model)
            .await
            .unwrap();
        assert_eq!(row.name, "plugin/demo/m");
    }
}
