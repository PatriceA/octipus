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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use chrono::Utc;
use octipus_agent::agent_manager::{AgentHandle, SpawnOptions};
use octipus_agent::service::ToolExecutor;
use octipus_agent::service::compose::{
    CatalogTool, catalog_tool, measure_agent_prompt, registered_root_tools, without_off_modules,
    worker_global_tools,
};
use octipus_agent::swarm::{
    AttemptOutcome, CallGraphs, ChildError, ChildKind, ChildResult, DetachedChildren,
    LevelDefaults, ModelChoice, PendingInfo, Persist, PgSwarmStore, Route, Routing,
    SideEffectCounters, SpawnBrief, SpawnMode, SpawnPolicy, SpawnReason, SpawnRequest, SteerFn,
    SwarmEvent, SwarmEvents, SwarmNode, SwarmStore, as_lane, canonical_topic, effective_scorers,
    spawn_child_routed,
};
use octipus_agent::{Agent, AgentError, LoopConfig, Steering};
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_models::{Message, ToolSpec};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::agent_host::{AgentSettings, KeyedProvider, capabilities, is_small, usable_window};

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
}

/// `validateSpawnChildArgs` (no plan, scorers, routePolicy, resumeKey or
/// fork: a call with them is refused, not run without them).
// ponytail: handoff, plan, scorers, routePolicy, resumeKey and fork are
// refused; port them with their executor paths (planned/fork children).
fn validate(args: &Value) -> Result<Params, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str);
    let mut topic = s("topic").map(str::trim).unwrap_or_default().to_owned();
    let mut subtopic = s("subtopic").map(str::trim).unwrap_or_default().to_owned();
    let task_brief = s("taskBrief").unwrap_or_default().to_owned();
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
    for unsupported in ["handoff", "plan", "scorers", "routePolicy", "resumeKey"] {
        if args.get(unsupported).is_some_and(|v| !v.is_null()) {
            return Err(format!(
                "`{unsupported}` is not available on this backend yet"
            ));
        }
    }
    if args.get("fork") == Some(&Value::Bool(true)) {
        return Err("`fork` is not available on this backend yet".into());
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
    Ok(Params {
        role,
        topic,
        subtopic,
        task_brief,
        shape,
        schema: eo.and_then(|e| e.get("schema")).cloned(),
        max_tokens,
        constraints,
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
}

/// `composeChildMessage` (no plan, no parent summary, no workspace premise).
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
    if can_spawn {
        parts.push("REMINDER: you can `spawn_child` to run 2+ INDEPENDENT units of work in parallel (the full delegation policy + mechanics are in your instructions above). First check if your own tools suffice — if so, do it yourself. If you spawn, call `collect_children` BEFORE your final answer.".into());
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
}

/// The swarm state of this process: every live parent by agent id, and the
/// call graph of every root session.
#[derive(Default)]
pub(crate) struct Swarm {
    parents: Mutex<HashMap<String, Arc<Parent>>>,
    graphs: CallGraphs,
}

impl Swarm {
    fn parents(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Parent>>> {
        self.parents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The root of a turn: created on its first spawn, its id the root
    /// agent's (`parentNode.id = agentId`).
    fn root(&self, agent_id: &str, levels: &LevelDefaults) -> Arc<Parent> {
        let mut parents = self.parents();
        Arc::clone(parents.entry(agent_id.to_owned()).or_insert_with(|| {
            let node = SwarmNode::root_on(agent_id, "general", "root", levels);
            Arc::new(Parent {
                detached: Arc::new(DetachedChildren::new(Arc::clone(&node))),
                node,
                ancestry: Vec::new(),
            })
        }))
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
}

impl Caller {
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
            host.swarm.root(&id, &levels)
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
    let out = parent
        .detached
        .collect_children(Some(store.as_ref()), &levels, timeout)
        .await;
    drop(state);
    out
}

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
    let run = run_child(
        state,
        caller,
        Arc::clone(&parent),
        levels,
        params,
        dispatch.clone(),
    );
    match parent.detached.detach(&dispatch, info, cap, run) {
        Ok(reply) | Err(reply) => reply,
    }
}

/// The child's model: its lane's primary for the requester
/// (`resolveChildModel`, no expert, no plan, no backup substitution).
async fn child_model(
    db: &PgPool,
    user_id: &str,
    lane: &str,
) -> Result<octipus_models::registry::ModelConfigRow, String> {
    let registry = ModelRegistry::new(db.clone());
    let who = Requester {
        user_id: Some(user_id),
        in_space: false,
        space_role: None,
        sponsor: None,
    };
    resolve_by_topic(&registry, &|_| false, who, lane, false, true)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No model bound to topic '{lane}'"))
}

/// The routed spawn of one detached child, to its result.
#[allow(clippy::too_many_lines)] // one port of spawnChildInner's turn glue
async fn run_child(
    state: Arc<AppState>,
    caller: Caller,
    parent: Arc<Parent>,
    levels: LevelDefaults,
    params: Params,
    dispatch: String,
) -> ChildResult {
    let depth = parent.node.depth + 1;
    let kind = if depth == 1 {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    };
    let refused = |notes: String| {
        ChildResult::new(
            dispatch.clone(),
            kind,
            octipus_agent::swarm::ChildStatus::ToolError,
            None,
            0,
            Some(notes),
        )
    };
    // Context hooks against the child's own brief, before its model is
    // chosen (what they show raises the session's level first). The block
    // goes in the child's first message, never its system prompt; the
    // passages count as read once an attempt starts.
    let hooks = crate::context_turns::context_for_agent_start(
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
    .await;
    let block = hooks.text.trim().to_owned();
    let pending = crate::context_turns::Pending::new(&caller.db, hooks.turn);
    let lane = as_lane(Some(&params.topic)).unwrap_or_else(|| canonical_topic(params.role));
    let row = match child_model(&caller.db, &caller.user_id, lane).await {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    // Protected session content stays on local models: Node swaps the row
    // in `AgentManager.spawn` for every agent, a child too
    // (agent-manager.ts:334).
    let row = match crate::routes::voice::speech::Speech::new(&state) {
        Ok(sp) => {
            match crate::gateway::handlers::compaction::local_row_instead(
                &state,
                &sp,
                row,
                &caller.session_id,
                true,
                Some(&caller.user_id),
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return refused(e),
            }
        }
        Err(e) => return refused(e.to_string()),
    };
    let settings = AgentSettings::read(&state).await;
    let caps = capabilities(&state, &caller.db).await;
    let caps_ref: Vec<&str> = caps.iter().map(String::as_str).collect();
    let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
    let role = CATALOG.roles.get(params.role).cloned().unwrap_or_default();
    let can_spawn = depth == 1;
    let lite = is_small(&row, &settings);
    let mut system = if lite {
        role.lite_system_prompt.clone()
    } else {
        role.system_prompt.clone()
    };
    let skills =
        topic_skill_index(&caller.db, &caller.user_id, params.role, &params.task_brief).await;
    if !skills.is_empty() {
        let joined = format!("{system}\n\n{skills}");
        joined.trim().clone_into(&mut system);
    }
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
    for (_, text) in crate::agent_host::plugin_sections(&state, params.role).await {
        system.push_str(&text);
    }
    let system = without_off_modules(&system, &modules, &caps_ref) + &memory;
    let mut specs: Vec<ToolSpec> = worker_global_tools(&caps_ref)
        .iter()
        .chain(
            ["list_tools", "describe_tool", "codemode"]
                .iter()
                .filter_map(|n| catalog_tool(n))
                .collect::<Vec<_>>()
                .iter(),
        )
        .map(CatalogTool::spec)
        .collect();
    if can_spawn {
        specs.extend(role.meta.iter().map(CatalogTool::spec));
    }
    let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    let registered = role_tool_names(&caller.db, params.role, lite, &modules, &caps_ref).await;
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
            model: &row.model_id,
            planned: false,
            events: events.as_ref().map(|e| e as &dyn SwarmEvents),
        }),
        ..SpawnPolicy::default()
    };
    let brief = SpawnBrief {
        topic: params.topic.clone(),
        subtopic: params.subtopic.clone(),
        ancestry: parent.ancestry.clone(),
        mode: SpawnMode::Detach,
        ..SpawnBrief::default()
    };
    let contract_retries = match state.native.as_ref() {
        Some(n) => n.swarm_config().await.unwrap_or_default().contract_retries,
        None => 1,
    };
    let routing = Routing {
        model: ModelChoice {
            model_id: row.model_id.clone(),
            name: row.name.clone(),
        },
        route: Route::Primary,
        reason: SpawnReason::Normal,
        requested_model: row.model_id.clone(),
        lane: lane.to_owned(),
        allow_backup: true,
        backup: None,
        message: message.clone(),
        contract_retries,
        fork: None,
        scorers: effective_scorers(Some(&params.shape), params.schema.as_ref(), &[]),
        wants_file_evidence: params.shape == "code-diff",
        scorer_host: None,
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
        row: &row,
        role: params.role,
        topic: if role.default_topic.is_empty() {
            params.role.to_owned()
        } else {
            role.default_topic.clone()
        },
        system: &system,
        specs: &specs,
        settings: &settings,
        dispatch: &dispatch,
        ancestry: &ancestry,
        registered,
        history: Mutex::default(),
        hooks: &pending,
    };
    let result = spawn_child_routed(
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
            let message = attempt.message.clone();
            async move {
                child
                    .attempt(node, &message, |agent_id, handle, steering| {
                        detached.worker_started(&dispatch, agent_id, steer_into(handle, steering));
                    })
                    .await
            }
        },
    )
    .await;
    let mut result = match result {
        Ok(r) => r,
        Err(e) => return refused(e.0),
    };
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
    record_outcome(&caller.db, &caller.session_id, params.role, &result).await;
    result.dispatch_id.get_or_insert(dispatch);
    result
}

/// `AgentWorker.steer`: guidance queued for the child's next model call
/// while it runs; refused once it ended.
fn steer_into(handle: Arc<AgentHandle>, steering: Steering) -> SteerFn {
    Arc::new(move |m: String| {
        if handle.status().is_terminal() {
            return false;
        }
        steering.steer(Message::user(m));
        true
    })
}

/// One child: what every attempt of it runs with.
struct ChildRun<'a> {
    state: &'a Arc<AppState>,
    caller: &'a Caller,
    parent_id: String,
    row: &'a octipus_models::registry::ModelConfigRow,
    role: &'static str,
    topic: String,
    system: &'a str,
    specs: &'a [ToolSpec],
    settings: &'a AgentSettings,
    dispatch: &'a str,
    ancestry: &'a [String],
    /// The role's registered tools the child does not advertise: callable by
    /// name after discovery, nothing else.
    registered: Vec<String>,
    /// The spawn's `DelegationAttempt` records, every attempt's.
    history: Mutex<Vec<Value>>,
    /// The context-hook record, counting each attempt's own tool calls.
    hooks: &'a crate::context_turns::Pending,
}

impl ChildRun<'_> {
    /// `runDelegationAttempt` before the run: the attempt's record, stored
    /// on the agent row as `running`. Its index in the history.
    async fn open_attempt(&self, agent_id: &str) -> usize {
        let at = {
            let mut history = lock(&self.history);
            let mut a = Map::new();
            a.insert("dispatchId".into(), json!(self.dispatch));
            a.insert("agentId".into(), json!(agent_id));
            a.insert("uiAgentId".into(), json!(agent_id));
            a.insert(
                "appliedRoutePolicy".into(),
                json!({"primaryModel": self.row.model_id, "backupAllowed": true}),
            );
            a.insert("requestedModel".into(), json!(self.row.model_id));
            a.insert("selectedModel".into(), json!(self.row.model_id));
            a.insert("selectedModelName".into(), json!(self.row.name));
            a.insert("route".into(), json!("primary"));
            if let Some(last) = history.last() {
                let reason = last
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("Retry after an unsuccessful attempt"));
                a.insert("fallbackReason".into(), reason);
            }
            a.insert("selectedProvider".into(), json!(self.row.provider));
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
        message: &str,
        started: impl FnOnce(&str, Arc<AgentHandle>, Steering),
    ) -> AttemptOutcome {
        let fail = |e: String| AttemptOutcome {
            result: Err(ChildError::Other(e)),
            counters: None,
        };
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
                model: self.row.model_id.clone(),
                role: self.role.to_owned(),
                parent_agent_id: Some(self.parent_id.clone()),
                model_name: Some(self.row.name.clone()),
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
                    detached: Arc::new(DetachedChildren::new(Arc::clone(&node))),
                    node: Arc::clone(&node),
                    ancestry: self.ancestry.to_vec(),
                }),
            );
        }
        let inner = crate::agent_host::tools(
            self.state,
            crate::turn_tools::Turn {
                agent: crate::turn_tools::AgentRef::Fixed(id.clone()),
                user_id: self.caller.user_id.clone(),
                session_id: self.caller.session_id.clone(),
                workspace_id: self.caller.workspace_id.clone(),
                role: self.role.to_owned(),
                root: false,
                topic: Some(self.topic.clone()),
                model_name: Some(self.row.name.clone()),
                funding: Some("own".into()),
                trigger: "user".into(),
            },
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
        let counted = counters.wrap(executor);
        let tools = octipus_agent::service::executed_tools(self.specs, Some(&counted));
        let registered = self.registered.clone();
        let cli_executor = counted.clone();
        let fallback: ToolExecutor = Arc::new(move |name, args| {
            if registered.iter().any(|n| n == name) {
                counted(name, args)
            } else {
                None
            }
        });
        let config = LoopConfig {
            model: self.row.model_id.clone(),
            max_iterations: self.settings.max_iterations,
            context_window: usable_window(self.row, self.settings.context_window),
            max_token_budget: node.budget().tokens_cap,
            tool_output_soft_cap: octipus_agent::DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_secs(2),
        };
        let usage = octipus_agent::service::UsageContext {
            user_id: self.caller.user_id.clone(),
            session_id: self.caller.session_id.clone(),
            agent_id: id.clone(),
            workspace_id: self.caller.workspace_id.clone(),
            model_name: self.row.name.clone(),
            provider: self.row.provider.clone(),
        };
        let store = Arc::clone(&host.store);
        let tools_sink = octipus_agent::service::tool_sink(Arc::clone(&store), usage.clone());
        let composition = measure_agent_prompt(
            self.system,
            self.role,
            &self.row.model_id,
            u64::try_from(self.row.context_window)
                .ok()
                .filter(|w| *w > 0),
            self.specs,
            message,
            Utc::now(),
        );
        merge_metadata(
            &self.caller.db,
            &id,
            json!({"promptComposition": composition}),
        )
        .await;
        let mut agent = Agent::new(
            KeyedProvider::new(self.state, self.row.clone())
                .in_session(self.caller.session_id.clone())
                .with_cli_turn(Some(cli_executor), false)
                .with_cli_scope(Some(id.clone()), self.topic.clone(), self.role),
            config,
            self.system.to_owned(),
            tools,
        )
        // The date rides in the brief (`composeChildMessage`): no stamp on
        // the system prompt, as Node's child sends none.
        .with_prompt_context(String::new())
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
        started(&id, Arc::clone(&handle), agent.steering());
        self.hooks.bind(&id);
        let at = self.open_attempt(&id).await;
        handle.start();
        let run = tokio::select! {
            biased;
            () = node.cancelled() => Err(AgentError::Stopped),
            r = agent.run(message) => r,
        };
        node.record_spend(handle.billable_tokens());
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
        host.swarm.parents().remove(&id);
        link_agent(&self.caller.db, &id, &self.parent_id).await;
        unfinished.disarm();
        AttemptOutcome {
            result,
            counters: Some(counters.snapshot()),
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
            host.swarm.parents().remove(&self.id);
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

/// `resolveChildTools(parent, getToolsForRole(role))`: the root's registered
/// role tools whose group the role's `tool_ids` names, within `capabilities`.
/// A role that cannot be read registers none.
async fn role_tool_names(
    db: &PgPool,
    role: &str,
    lite: bool,
    modules: &[&str],
    caps: &[&str],
) -> Vec<String> {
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
        .map(|t| t.name)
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
async fn topic_skill_index(db: &PgPool, user: &str, role: &str, brief: &str) -> String {
    match discover_skills(db, user, role, brief).await {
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

async fn discover_skills(
    db: &PgPool,
    user: &str,
    role: &str,
    brief: &str,
) -> Result<Vec<String>, sqlx::Error> {
    const ASSIGNED: &str = "EXISTS (SELECT 1 FROM skill_topic_assignments a
        WHERE a.skill_id = s.id AND a.topic = ANY($2) AND a.is_active)";
    const LEARNED: &str = "(s.user_id = $1::uuid AND NOT s.is_system AND NOT EXISTS
        (SELECT 1 FROM skill_topic_assignments a WHERE a.skill_id = s.id))";
    let mut names = vec![role.to_owned()];
    let canonical = octipus_agent::swarm::canonical_topic(role);
    if canonical != role {
        names.push(canonical.to_owned());
    }
    let brief = brief.to_lowercase();
    // always_inject, the stale fallback (both assigned) and trigger hits.
    let rows: Vec<(String, String, bool, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT s.id, s.triggers::text, s.always_inject, s.description_embedding IS NULL, {ASSIGNED}
         FROM skills s WHERE s.archived_at IS NULL AND ({ASSIGNED} OR {LEARNED})"
    )))
    .bind(user)
    .bind(&names)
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
        "SELECT s.id FROM skills s WHERE s.archived_at IS NULL AND {LEARNED} {learned}"
    )))
    .bind(user)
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
        assert!(validate(&json!({"role": "data", "taskBrief": "x", "plan": []})).is_err());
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
