//! The root's discovery and meta-tools that no tool group serves
//! (src/tools/tool-discovery.ts, self-report.ts, codemode.ts,
//! test-container.ts, src/core/agent/{meta-tools,activity-tools,
//! recovery-tools}.ts): `list_tools`, `describe_tool`, `capabilities`,
//! `codemode`, `send_status_update`, `exit_plan_mode`, `reflect`,
//! `remember_about_self`, `filter_pii`, `run_test_container`,
//! `get_agent_activity`, `inspect_uncertain_actions`, `resolve_tool_action`.
//! `swarm_host::executor` routes them here.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use futures_util::future::BoxFuture;
use octipus_agent::service::compose::{
    CatalogTool, catalog_tool, registered_root_tools, worker_global_tools,
};
use octipus_agent::service::{ChatStore, NewMessage, PgChatStore};
use octipus_models::ToolCall;
use octipus_models::content::Content;
use octipus_tools::ToolError;
use octipus_tools::codemode::{
    Codemode, CodemodeHost, HostTool, NestedResult, ToolSummary, keyword_rank,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::swarm_host::Caller;
use octipus_agent::trajectories::TurnLog;

/// The names [`call`] serves.
pub(crate) const SERVED: &[&str] = &[
    "list_tools",
    "describe_tool",
    "capabilities",
    "codemode",
    "send_status_update",
    "exit_plan_mode",
    "reflect",
    "remember_about_self",
    "filter_pii",
    "run_test_container",
    "get_agent_activity",
    "inspect_uncertain_actions",
    "resolve_tool_action",
];

type Outer =
    Weak<dyn Fn(&str, Value) -> Option<BoxFuture<'static, Result<String, String>>> + Send + Sync>;
type Slots = Mutex<HashMap<String, (Weak<Mutex<Option<String>>>, Vec<&'static str>, bool)>>;

/// What one executor shares across its calls: the codemode run (its `store`
/// lasts as long as the executor) and the executor itself, which a script's
/// nested calls go through.
#[derive(Default)]
pub(crate) struct Shared {
    codemode: OnceLock<Cm>,
    pub(crate) outer: OnceLock<Outer>,
}

struct Cm {
    tools: Arc<Mutex<Vec<HostTool>>>,
    run: Codemode,
}

struct Host {
    tools: Arc<Mutex<Vec<HostTool>>>,
    // Weak: the executor owns `Shared`, which owns this host.
    outer: Outer,
    session: String,
    /// The turn's record of calls.
    log: Option<Arc<TurnLog>>,
}

/// The record of the running turn `caller` belongs to, if it keeps one.
fn turn_log(caller: &Caller) -> Option<Arc<TurnLog>> {
    let state = caller.state.upgrade()?;
    let id = crate::skill_tools::agent(caller, &state)?.id;
    crate::agent_host::live_manager(&state)?
        .get(&id)?
        .turn_log()
}

impl CodemodeHost for Host {
    fn tools(&self) -> Vec<HostTool> {
        self.tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn rank_tools(
        &self,
        tools: Vec<ToolSummary>,
        query: String,
        limit: usize,
    ) -> BoxFuture<'static, Option<Vec<ToolSummary>>> {
        let session = self.session.clone();
        Box::pin(async move { embed_rank(&tools, &query, limit, &session).await })
    }

    fn call(&self, call: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
        let outer = self.outer.upgrade();
        let run = outer.as_ref().and_then(|o| o(&call.name, call.arguments));
        let (id, name) = (call.id, call.name);
        let log = self.log.clone();
        let started = std::time::Instant::now();
        Box::pin(async move {
            if outer.is_none() {
                return Err(ToolError::Failed(
                    "codemode: the tool executor is gone".into(),
                ));
            }
            let (result, error) = match run {
                None => (
                    Value::Null,
                    Some(format!(
                        "Tool \"{name}\" is not available on this backend yet."
                    )),
                ),
                Some(run) => match run.await {
                    Ok(text) => (
                        serde_json::from_str(&text).unwrap_or(Value::String(text)),
                        None,
                    ),
                    Err(e) => (Value::Null, Some(e)),
                },
            };
            if let Some(log) = log {
                log.script_call(&id, &name, error.as_deref(), started.elapsed());
            }
            Ok(NestedResult {
                result,
                error,
                untrusted_source: None,
            })
        })
    }
}

fn host_tool(t: &CatalogTool) -> HostTool {
    HostTool {
        name: t.name.clone(),
        description: t.description.clone(),
        parameters: t.parameters.clone(),
        tool_id: t.tool_id.clone(),
        read_only: t.read_only,
        is_final: t.is_final,
        discover_only: t.discover_only,
    }
}

/// The turn's authorized tool set: the role's registered tools, the meta-tools,
/// the worker globals and `codemode`, without a module switched off or a
/// capability not configured (`offered`).
/// A child's discovery set: its advertised and registered tool names.
static TOOL_SETS: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Mutex::default);

/// Holds a child's tool set for discovery; dropping it forgets the set.
pub(crate) struct ToolSet(String);

impl ToolSet {
    pub(crate) fn new(agent_id: &str, names: Vec<String>) -> Self {
        TOOL_SETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(agent_id.to_owned(), names);
        Self(agent_id.to_owned())
    }
}

impl Drop for ToolSet {
    fn drop(&mut self) {
        TOOL_SETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

pub(crate) fn standalone_web_group(group: &str) -> bool {
    matches!(group, "browser" | "visual")
}

/// The model-facing standalone web handlers authorized for this role. Actual
/// calls still go through the native group's action and egress checks.
pub(crate) async fn standalone_web_tools(
    db: &sqlx::PgPool,
    role: &str,
    caps: &[&str],
) -> HashSet<String> {
    if crate::policy::current().browser_off {
        return HashSet::new();
    }
    let ids = if role == "general" {
        crate::routes::roles::general_tool_ids(db)
            .await
            .inspect_err(|err| tracing::warn!(?err, role, "Web tool role unavailable"))
            .unwrap_or_default()
    } else {
        match sqlx::query_scalar::<_, String>("SELECT tool_ids::text FROM roles WHERE role = $1")
            .bind(role)
            .fetch_optional(db)
            .await
        {
            Ok(Some(ids)) => serde_json::from_str(&ids)
                .inspect_err(|err| tracing::warn!(%err, role, "Web tool role is invalid"))
                .unwrap_or_default(),
            Ok(None) => Vec::new(),
            Err(err) => {
                tracing::warn!(%err, role, "Web tool role unavailable");
                Vec::new()
            }
        }
    };
    standalone_web_names(&ids, caps)
}

fn standalone_web_names(ids: &[String], caps: &[&str]) -> HashSet<String> {
    registered_root_tools(false, &[])
        .into_iter()
        .filter(|t| {
            t.tool_id
                .as_ref()
                .is_some_and(|id| standalone_web_group(id) && ids.contains(id))
        })
        .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
        .map(|t| t.name)
        .collect()
}

pub(crate) fn scoped_to_child(id: &str, name: &str) -> bool {
    TOOL_SETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(id)
        .is_none_or(|names| names.iter().any(|allowed| allowed == name))
}

async fn offered(caller: &Caller) -> Vec<CatalogTool> {
    let Some(state) = caller.state.upgrade() else {
        return Vec::new();
    };
    let settings = crate::agent_host::AgentSettings::read(&state).await;
    let caps = crate::agent_host::capabilities(&state, &caller.db).await;
    let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
    let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
    let (own, standalone) = match &caller.parent {
        crate::turn_tools::AgentRef::Fixed(id) => {
            let names = TOOL_SETS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(id)
                .cloned()
                .unwrap_or_default();
            (Some(names), None)
        }
        crate::turn_tools::AgentRef::RootOf(_) => (
            None,
            Some(standalone_web_tools(&caller.db, "general", &caps).await),
        ),
    };
    let mut seen = HashSet::new();
    registered_root_tools(false, &modules)
        .into_iter()
        .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
        .chain(worker_global_tools(&caps))
        .chain(catalog_tool("codemode"))
        .filter(|t| own.as_ref().is_none_or(|n| n.contains(&t.name)))
        .filter(|t| {
            t.tool_id.as_deref().is_none_or(|id| {
                !standalone_web_group(id)
                    || (!crate::policy::current().browser_off
                        && standalone
                            .as_ref()
                            .is_none_or(|tools| tools.contains(&t.name)))
            })
        })
        .filter(|t| seen.insert(t.name.clone()))
        .collect()
}

/// `rankToolsByQuery`: the tools by embedding similarity to `query` (the bound
/// embedding row), the top `limit`; `None` without a query, a model or on any
/// failure, such as a query of `session` that may not reach the embedder.
async fn embed_rank(
    tools: &[ToolSummary],
    query: &str,
    limit: usize,
    session: &str,
) -> Option<Vec<ToolSummary>> {
    static CACHE: LazyLock<Mutex<HashMap<String, Vec<f64>>>> = LazyLock::new(Mutex::default);
    let q = octipus_models::js::trim(query);
    if q.is_empty() || tools.is_empty() {
        return None;
    }
    let query_vec = crate::note_embed::embed_query(q, Content::of_session(session))
        .await
        .ok()?;
    let mut scored = Vec::with_capacity(tools.len());
    for t in tools {
        let text = format!("{}\n{}", t.name, t.description);
        let cached = CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&text)
            .cloned();
        let vec = if let Some(v) = cached {
            v
        } else {
            let v = crate::note_embed::embed_document(&text, Content::unprotected())
                .await
                .ok()?;
            CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(text, v.clone());
            v
        };
        scored.push((cosine(&query_vec, &vec), t.clone()));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    Some(scored.into_iter().take(limit.max(1)).map(|s| s.1).collect())
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let (na, nb) = (
        a.iter().map(|x| x * x).sum::<f64>(),
        b.iter().map(|x| x * x).sum::<f64>(),
    );
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// `SEARCH_LIMIT` of `list_tools`.
const SEARCH_LIMIT: usize = 15;

fn js_typeof(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(_) => "object",
    }
}

fn pretty(v: &Value) -> String {
    v.to_string()
}

/// `safely`: a section that fails reports `{unavailable}` in place.
async fn safely<T>(
    load: impl Future<Output = Result<T, String>>,
    shape: impl FnOnce(T) -> Value,
) -> Value {
    match load.await {
        Ok(v) => shape(v),
        Err(e) => json!({ "unavailable": e.chars().take(120).collect::<String>() }),
    }
}

/// `mcpSection`: each configured server, whether it is connected, its tool
/// count. None in a shared space, whose turns may use none.
async fn mcp_section(caller: &Caller) -> Value {
    use octipus_tools::mcp_client::{Status, bridge};

    let Some(state) = caller.state.upgrade() else {
        return json!([]);
    };
    if crate::turn_tools::shared(&state, caller.workspace_id.as_deref()).await {
        return json!([]);
    }
    let bridge = bridge();
    let tools = bridge.all_tools();
    let connections = bridge.connections();
    Value::Array(
        bridge
            .server_configs()
            .iter()
            .map(|cfg| {
                let id = cfg["id"].as_str().unwrap_or_default();
                json!({
                    "name": cfg["name"],
                    "connected": connections.iter().any(|c| c.id == id && c.catalog().status == Status::Connected),
                    "tools": tools.iter().filter(|t| t["serverId"] == id).count(),
                })
            })
            .collect(),
    )
}

/// The argument names of a tool, the required ones first: `title, body?, id?`.
/// Most calls need no more, which saves the `describe_tool` round.
fn arguments(schema: &Value) -> String {
    let required = |name: &str| {
        schema["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r == name))
    };
    let (mut first, rest): (Vec<String>, Vec<String>) = schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name.clone())
        .partition(|name| required(name));
    first.extend(rest.into_iter().map(|name| format!("{name}?")));
    first.join(", ")
}

async fn list_tools(caller: &Caller, args: &Value) -> Result<String, String> {
    let started = std::time::Instant::now();
    let tools = offered(caller).await;
    let all: Vec<ToolSummary> = tools
        .iter()
        .map(|t| ToolSummary {
            name: t.name.clone(),
            description: t.description.clone(),
        })
        .collect();
    let registry = started.elapsed();
    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
    // Embedding ranking, else keyword ranking; no match lists everything.
    let ranked = match embed_rank(&all, query, SEARCH_LIMIT, &caller.session_id).await {
        Some(r) => r,
        None if !query.trim().is_empty() => keyword_rank(&all, query, SEARCH_LIMIT),
        None => Vec::new(),
    };
    let shown = if ranked.is_empty() { all } else { ranked };
    let ranking = started.elapsed().saturating_sub(registry);
    let shown: Vec<Value> = shown
        .iter()
        .map(|s| {
            let args = tools
                .iter()
                .find(|t| t.name == s.name)
                .map_or_else(String::new, |t| arguments(&t.parameters));
            json!({ "name": s.name, "arguments": args, "description": s.description })
        })
        .collect();
    let out = serde_json::to_string(&shown).map_err(|e| e.to_string())?;
    if let Some(log) = turn_log(caller) {
        let serialization = started.elapsed().saturating_sub(registry + ranking);
        log.tool_lookup(registry, ranking, serialization);
    }
    Ok(out)
}

/// One of [`SERVED`], for `caller`.
pub(crate) async fn call(
    name: &str,
    caller: &Caller,
    args: Value,
    shared: &Shared,
) -> Result<String, String> {
    match name {
        "list_tools" => list_tools(caller, &args).await,
        "describe_tool" => {
            let n = args.get("name");
            let Some(n) = n.and_then(Value::as_str) else {
                return Err(format!(
                    "describe_tool: 'name' must be a string, got {}.",
                    js_typeof(n)
                ));
            };
            offered(caller)
                .await
                .into_iter()
                .find(|t| t.name == n)
                .map(|t| pretty(&json!({ "name": t.name, "description": t.description, "parameters": t.parameters })))
                .ok_or_else(|| format!("Unknown tool '{n}'. Call list_tools to see the available tool names."))
        }
        "capabilities" => {
            let section = args.get("section").and_then(Value::as_str).unwrap_or("all");
            let mut report = json!({});
            if matches!(section, "all" | "tools") {
                let tools = offered(caller).await;
                let mut by_box: std::collections::BTreeMap<String, Vec<String>> =
                    std::collections::BTreeMap::default();
                for t in &tools {
                    by_box
                        .entry(t.tool_id.clone().unwrap_or_else(|| "ungrouped".into()))
                        .or_default()
                        .push(t.name.clone());
                }
                for v in by_box.values_mut() {
                    v.sort();
                }
                report["tools"] = json!({ "callable": tools.len(), "byToolbox": by_box });
            }
            if matches!(section, "all" | "mcp") {
                report["mcpServers"] = mcp_section(caller).await;
            }
            if matches!(section, "all" | "skills") {
                report["skills"] = safely(
                    crate::skill_tools::call(caller, "list_skills", json!({})),
                    |v| {
                        let skills: Vec<Value> = serde_json::from_str(&v).unwrap_or_default();
                        Value::Array(skills.iter().map(|s| s["name"].clone()).collect())
                    },
                )
                .await;
            }
            if matches!(section, "all" | "pipelines") {
                report["pipelines"] = safely(crate::skill_tools::templates(caller), |t| {
                    Value::Array(
                        t.iter()
                            .map(|t| json!({ "name": t["name"], "stages": t["steps"].as_array().map_or(0, Vec::len) }))
                            .collect(),
                    )
                })
                .await;
            }
            Ok(pretty(&report))
        }
        "codemode" => codemode(caller, args, shared).await,
        "send_status_update" => send_status_update(caller, &args).await,
        "exit_plan_mode" => crate::meta_tools::exit_plan_mode(caller, &args).await,
        "reflect" => Ok(reflect(caller).await),
        "remember_about_self" => Ok(remember_about_self(caller, &args).await.to_string()),
        "filter_pii" => Ok(filter_pii(&args)),
        "run_test_container" => run_test_container(caller, &args).await,
        "get_agent_activity" => get_agent_activity(caller, &args).await,
        "inspect_uncertain_actions" => inspect_uncertain_actions(caller).await,
        "resolve_tool_action" => resolve_tool_action(caller, &args).await,
        _ => Err(format!(
            "Tool \"{name}\" is not available on this backend yet."
        )),
    }
}

// ── codemode ──────────────────────────────────────────────────────────────

/// Experiments are the root's: a child agent's scripts report as before.
const fn script_recovery(
    parent: &crate::turn_tools::AgentRef,
    variants: octipus_agent::Variants,
) -> bool {
    variants.recovery && matches!(parent, crate::turn_tools::AgentRef::RootOf(_))
}

async fn codemode(caller: &Caller, args: Value, shared: &Shared) -> Result<String, String> {
    let outer = shared
        .outer
        .get()
        .filter(|o| o.strong_count() > 0)
        .cloned()
        .ok_or("codemode: the tool executor is gone")?;
    let cm = shared.codemode.get_or_init(|| {
        let tools = Arc::new(Mutex::new(Vec::new()));
        let host = Host {
            tools: Arc::clone(&tools),
            outer,
            session: caller.session_id.clone(),
            log: turn_log(caller),
        };
        Cm {
            tools,
            run: Codemode::new(Arc::new(host)).with_recovery(script_recovery(
                &caller.parent,
                octipus_agent::Variants::active(),
            )),
        }
    });
    *cm.tools.lock().unwrap_or_else(PoisonError::into_inner) =
        offered(caller).await.iter().map(host_tool).collect();
    let args = args.as_object().cloned().unwrap_or_default();
    let out = cm.run.execute(&args).await;
    match out {
        Ok(v) => Ok(octipus_tools::format::model_text(&Ok(v))),
        Err(e) => Err(e.message().to_owned()),
    }
}

// ── send_status_update ────────────────────────────────────────────────────

/// The empty-answer fallback slot of each session's running turn
/// (`TurnPlan::last_status`).
// ponytail: keyed by session, one weak slot each, replaced every turn; a
// concurrent second turn on one session shares the latest slot.
static STATUS_SLOTS: LazyLock<Slots> = LazyLock::new(Mutex::default);

/// A turn registers the slot `send_status_update` writes and the input-guard
/// flags its updates are checked against. A `hidden` turn's answer is internal,
/// and so it sends none.
pub(crate) fn register_status_slot(
    session_id: &str,
    slot: &Arc<Mutex<Option<String>>>,
    flags: &[&'static str],
    hidden: bool,
) {
    STATUS_SLOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            session_id.to_owned(),
            (Arc::downgrade(slot), flags.to_vec(), hidden),
        );
}

/// `delivered`: texts already sent as updates, per agent.
// ponytail: process-wide, cleared when it holds 1000 agents.
static DELIVERED: LazyLock<Mutex<HashMap<String, HashSet<String>>>> = LazyLock::new(Mutex::default);

async fn send_status_update(caller: &Caller, args: &Value) -> Result<String, String> {
    let message = args.get("message").and_then(Value::as_str).unwrap_or("");
    if let Some(slot) = STATUS_SLOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&caller.session_id)
        .and_then(|e| e.0.upgrade())
    {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.to_owned());
    }
    let not_sent = || Ok(json!({ "sent": false }).to_string());
    let Some(state) = caller.state.upgrade() else {
        return not_sent();
    };
    let Some(agent_id) = caller.parent_id(&state) else {
        return not_sent();
    };
    let from = ProgressFrom {
        session_id: &caller.session_id,
        user_id: &caller.user_id,
        agent_id: &agent_id,
        generation: None,
    };
    let of = |k: &str| args.get(k).cloned().unwrap_or(Value::Null);
    match post_progress(
        &state,
        &caller.db,
        from,
        message,
        (of("stage"), of("progress")),
    )
    .await?
    {
        Some(mut saved) => {
            saved["sent"] = json!(true);
            Ok(saved.to_string())
        }
        None => not_sent(),
    }
}

/// Who tells the user how a turn is going.
pub(crate) struct ProgressFrom<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) user_id: &'a str,
    pub(crate) agent_id: &'a str,
    /// The conversation it belongs to; none: the session's current one.
    pub(crate) generation: Option<&'a str>,
}

/// Store `message` as a progress row of the chat and show it in the open
/// clients: `send_status_update`, and what a vendor CLI says between its tool
/// calls. None: not for this chat, or already said.
pub(crate) async fn post_progress(
    state: &AppState,
    db: &sqlx::PgPool,
    from: ProgressFrom<'_>,
    message: &str,
    (phase, progress): (Value, Value),
) -> Result<Option<Value>, String> {
    let ProgressFrom {
        session_id,
        user_id,
        agent_id,
        generation,
    } = from;
    let (flags, hidden) = STATUS_SLOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session_id)
        .map(|e| (e.1.clone(), e.2))
        .unwrap_or_default();
    let store = PgChatStore(db.clone());
    let Some(session) = store.session(session_id).await? else {
        return Ok(None);
    };
    let room = session.kind == "room";
    let may_act = if room {
        crate::routes::rooms::room_workspace_for(state, user_id, session_id)
            .await
            .is_ok_and(|w| w.is_some())
    } else {
        session.user_id == user_id
    };
    // Briefings and background check-ins are private; a check-in tells the
    // owner only through companion__report.
    if hidden
        || !may_act
        || crate::agent_host::live_manager(state)
            .and_then(|m| m.get(agent_id))
            .is_some_and(|h| h.context().companion_briefing)
    {
        return Ok(None);
    }
    // ponytail: no inline-UI fence stub; a room row carries the requester but
    // not Node's reply-to or companion identity (the Rust room queue is empty).
    let text = octipus_agent::strip_swarm_scaffolding(
        &octipus_agent::guard_output(message, &flags).response,
    )
    .trim()
    .to_owned();
    let fresh = {
        let mut delivered = DELIVERED.lock().unwrap_or_else(PoisonError::into_inner);
        if delivered.len() > 1000 {
            delivered.clear();
        }
        !text.is_empty()
            && !delivered
                .entry(agent_id.to_owned())
                .or_default()
                .contains(&text)
    };
    if !fresh {
        return Ok(None);
    }
    let current = session.generation();
    let saved = store
        .create_message(
            NewMessage {
                session_id: session_id.to_owned(),
                role: "assistant",
                content: text.clone(),
                agent_id: Some(agent_id.to_owned()),
                metadata: if room {
                    json!({ "kind": "progress", "requesterId": user_id })
                } else {
                    json!({ "kind": "progress" })
                },
            },
            Some(generation.unwrap_or(&current)),
        )
        .await?;
    let Some(row) = saved else {
        return Ok(None);
    };
    DELIVERED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(agent_id.to_owned())
        .or_default()
        .insert(text.clone());
    let saved = json!({ "message": text, "messageId": row.id, "createdAt": row.created_at });
    let mut data = saved.clone();
    data["stage"] = phase;
    data["progress"] = progress;
    data["agentId"] = json!(agent_id);
    if let Some(agents) = state.agents.get() {
        agents
            .service
            .runner
            .hub
            .publish_event(octipus_agent::root_turn::turn_event_to_gateway(
                &octipus_agent::root_turn::TurnEvent {
                    kind: octipus_agent::root_turn::TurnEventKind::StatusUpdate,
                    session_id: session_id.to_owned(),
                    user_id: user_id.to_owned(),
                    data,
                },
            ));
    }
    Ok(Some(saved))
}

// ── persona: reflect, remember_about_self ─────────────────────────────────

/// The user's assistant profile name, else the default preset's.
async fn persona_name(caller: &Caller) -> String {
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT name FROM profiles WHERE user_id::text = $1 AND category = 'assistant' LIMIT 1",
    )
    .bind(&caller.user_id)
    .fetch_optional(&caller.db)
    .await
    .ok()
    .flatten();
    stored
        .or_else(|| octipus_agent::service::default_persona_fields().map(|[_, name, ..]| name))
        .unwrap_or_else(|| "Octipus".into())
}

/// `reflect`: the session's swarm tree, summarized without a model call.
async fn reflect(caller: &Caller) -> String {
    let persona = persona_name(caller).await;
    let rows: Result<Vec<(String, Option<String>, String)>, _> = sqlx::query_as(
        "SELECT role, subtopic, status::text FROM swarm_nodes WHERE root_session_id::text = $1",
    )
    .bind(&caller.session_id)
    .fetch_all(&caller.db)
    .await;
    let nodes = match rows {
        Ok(r) => r,
        Err(e) => return format!("Reflection failed: {e}"),
    };
    if nodes.is_empty() {
        return format!("{persona} has not dispatched any arms yet in this session.");
    }
    let running: Vec<String> = nodes
        .iter()
        .filter(|n| n.2 == "running")
        .map(|n| match &n.1 {
            Some(s) if !s.is_empty() => format!("{}({s})", n.0),
            _ => n.0.clone(),
        })
        .collect();
    let completed = nodes
        .iter()
        .filter(|n| n.2 == "completed" || n.2 == "cache_hit")
        .count();
    let failed = nodes
        .iter()
        .filter(|n| {
            [
                "cancelled",
                "tool_error",
                "provider_error",
                "budget",
                "timeout",
                "denied",
                "concurrency_limit",
            ]
            .contains(&n.2.as_str())
        })
        .count();
    let mut lines = Vec::new();
    if !running.is_empty() {
        lines.push(format!("Running: {}", running.join(", ")));
    }
    if completed > 0 {
        let s = if completed == 1 { "" } else { "s" };
        lines.push(format!("Completed this session: {completed} arm{s}."));
    }
    if failed > 0 {
        lines.push(format!(
            "Failed: {failed}. Octipus has not papered over them."
        ));
    }
    if running.is_empty() && completed > 0 {
        lines.push(format!(
            "No arms are running right now. {persona} is waiting on you."
        ));
    }
    lines.join(" ")
}

/// `remember_about_self`: one durable fact about the persona, appended to the
/// user's assistant profile as `extra:<n>` (created from the default preset).
async fn remember_about_self(caller: &Caller, args: &Value) -> Value {
    let fact = match args.get("fact") {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Null) | None => String::new(),
        Some(other) => octipus_models::js::stringify(other).trim().to_owned(),
    };
    let len = fact.encode_utf16().count();
    if len < 4 {
        return json!({ "stored": false, "reason": "fact too short" });
    }
    if len > 280 {
        return json!({ "stored": false, "reason": "fact too long (max 280 chars)" });
    }
    let before = crate::self_changes::persona_row(&caller.db, &caller.user_id).await;
    let added = add_persona_fact(caller, &fact).await;
    if added.is_ok() {
        let (user, session) = (&caller.user_id, &caller.session_id);
        crate::self_changes::record_persona(&caller.db, user, session, before).await;
    }
    match added {
        Ok(id) => json!({ "stored": true, "persona_profile_id": id, "fact": fact }),
        Err(e) => json!({ "stored": false, "error": e }),
    }
}

#[allow(clippy::single_match_else)]
async fn add_persona_fact(caller: &Caller, fact: &str) -> Result<String, String> {
    let db = &caller.db;
    let found: Option<(String, String)> = sqlx::query_as(
        "SELECT id::text, COALESCE(facts, '[]'::jsonb)::text FROM profiles
          WHERE user_id::text = $1 AND category = 'assistant' LIMIT 1",
    )
    .bind(&caller.user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let fact_row = |key: &str, value: &str, source: &str| json!({ "key": key, "value": value, "source": source, "learnedAt": now });
    let (id, mut facts) = match found {
        Some((id, facts)) => (
            id,
            serde_json::from_str::<Vec<Value>>(&facts).map_err(|e| e.to_string())?,
        ),
        None => {
            let [preset, name, pronouns, tone, narration] =
                octipus_agent::service::default_persona_fields()
                    .ok_or("persona presets unavailable")?;
            let facts = vec![
                fact_row("preset_id", &preset, "system"),
                fact_row("pronouns", &pronouns, "system"),
                fact_row("tone", &tone, "system"),
                fact_row("narration", &narration, "system"),
            ];
            let id: String = sqlx::query_scalar(
                "INSERT INTO profiles (user_id, name, category, relationship, is_user_profile, facts)
                 VALUES ($1::uuid, $2, 'assistant', 'self', false, $3::jsonb) RETURNING id::text",
            )
            .bind(&caller.user_id)
            .bind(name)
            .bind(Value::Array(facts.clone()).to_string())
            .fetch_one(db)
            .await
            .map_err(|e| e.to_string())?;
            (id, facts)
        }
    };
    let next = facts
        .iter()
        .filter_map(|f| {
            f["key"]
                .as_str()?
                .strip_prefix("extra:")?
                .parse::<u64>()
                .ok()
        })
        .max()
        .map_or(0, |n| n + 1);
    facts.push(fact_row(&format!("extra:{next}"), fact, "user"));
    sqlx::query("UPDATE profiles SET facts = $2::jsonb, updated_at = now() WHERE id::text = $1")
        .bind(&id)
        .bind(Value::Array(facts).to_string())
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(id)
}

// ── filter_pii ────────────────────────────────────────────────────────────

fn filter_pii(args: &Value) -> String {
    use octipus_memory::pii::PiiType;
    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    let (filtered, found) = octipus_memory::pii::filter_pii_detailed(text);
    let redactions: Vec<Value> = found
        .iter()
        .map(|r| {
            json!({
                "type": match r.kind {
                    PiiType::Email => "email",
                    PiiType::Phone => "phone",
                    PiiType::Ssn => "ssn",
                    PiiType::CreditCard => "credit_card",
                    PiiType::ApiKey => "api_key",
                    PiiType::IpAddress => "ip_address",
                },
                "original": r.original,
                "replacement": r.replacement,
                "position": [r.position.0, r.position.1],
            })
        })
        .collect();
    json!({ "filtered": filtered, "redactions": redactions, "hasRedactions": !redactions.is_empty() })
        .to_string()
}

// ── get_agent_activity, inspect_uncertain_actions, resolve_tool_action ────

async fn get_agent_activity(caller: &Caller, args: &Value) -> Result<String, String> {
    let state = caller.state.upgrade().ok_or("front shut down")?;
    let mut q = HashMap::new();
    for key in [
        "sessionId",
        "dispatchId",
        "agentId",
        "afterAgentId",
        "afterEventId",
        "includeEvents",
        "limit",
    ] {
        match args.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                q.insert(key.to_owned(), s.clone());
            }
            Some(v) => {
                q.insert(key.to_owned(), v.to_string());
            }
        }
    }
    // The given session; else this one unless an agent or dispatch id is
    // asked for, which then spans the user's sessions.
    let session = match q.get("sessionId") {
        Some(id) => Some(id.clone()),
        None if !q.contains_key("agentId") && !q.contains_key("dispatchId") => {
            Some(caller.session_id.clone())
        }
        None => None,
    };
    let out = crate::routes::agents_views::tool_activity(
        &state,
        &caller.user_id,
        caller.workspace_id.as_deref(),
        &caller.session_id,
        session.as_deref(),
        &q,
    )
    .await
    .map_err(|_| "Agent history could not be retrieved.".to_owned())?;
    Ok(out.to_string())
}

const ISO: &str = r#"to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#;

/// `ToolActionRepository.pending`, as Node's row objects.
async fn pending_actions(caller: &Caller) -> Result<Vec<Value>, String> {
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT jsonb_build_object('id', id::text, 'userId', user_id, 'sessionId', session_id,
                'agentId', agent_id, 'pipelineId', pipeline_id, 'nodeKey', node_key,
                'toolId', tool_id, 'toolName', tool_name, 'argumentHash', argument_hash,
                'status', status, 'createdAt', {ISO}, 'finishedAt', finished_at,
                'reviewedAt', reviewed_at, 'reviewId', review_id)::text
           FROM tool_actions
          WHERE user_id = $1 AND session_id = $2 AND reviewed_at IS NULL
            AND status IN ('started', 'uncertain')"
    )))
    .bind(&caller.user_id)
    .bind(&caller.session_id)
    .fetch_all(&caller.db)
    .await
    .map_err(|e| e.to_string())?;
    rows.iter()
        .map(|r| serde_json::from_str(r).map_err(|e| e.to_string()))
        .collect()
}

async fn inspect_uncertain_actions(caller: &Caller) -> Result<String, String> {
    Ok(Value::Array(pending_actions(caller).await?).to_string())
}

async fn resolve_tool_action(caller: &Caller, args: &Value) -> Result<String, String> {
    let id = args.get("id").and_then(Value::as_str);
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .filter(|o| ["effect_confirmed", "no_effect_confirmed"].contains(o));
    let evidence = args.get("evidence").and_then(Value::as_str);
    let (Some(id), Some(outcome), Some(evidence)) = (id, outcome, evidence) else {
        return Err("A record id, known outcome and concrete inspection evidence (at least 20 characters) are required".into());
    };
    if octipus_models::js::trim(evidence).encode_utf16().count() < 20 {
        return Err("A record id, known outcome and concrete inspection evidence (at least 20 characters) are required".into());
    }
    let found = pending_actions(caller).await?.iter().any(|r| r["id"] == id);
    if !found || octipus_tools::recovery::is_active(id) {
        return Err("Uncertain action not found, or the original action is still executing".into());
    }
    let agent = caller
        .state
        .upgrade()
        .and_then(|s| caller.parent_id(&s))
        .unwrap_or_default();
    let capped: String = evidence.chars().take(4000).collect(); // ponytail: chars, Node cuts UTF-16 units
    let review = json!({
        "kind": "inspection", "agentId": agent, "outcome": outcome, "evidence": capped,
        "at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    let done = sqlx::query(
        "UPDATE tool_actions SET reviewed_at = now(), review_id = $4
          WHERE user_id = $1 AND session_id = $2 AND id::text = $3
            AND reviewed_at IS NULL AND status IN ('started', 'uncertain')",
    )
    .bind(&caller.user_id)
    .bind(&caller.session_id)
    .bind(id)
    .bind(review.to_string())
    .execute(&caller.db)
    .await
    .map_err(|e| e.to_string())?;
    if done.rows_affected() == 0 {
        return Err("Uncertain action already resolved".into());
    }
    Ok(json!({ "id": id, "resolved": true, "outcome": outcome, "evidence": evidence }).to_string())
}

// ── run_test_container ────────────────────────────────────────────────────

const TEST_IMAGES: [&str; 4] = [
    "python:3.12-slim",
    "python:3.13-slim",
    "node:22-bookworm-slim",
    "node:24-bookworm-slim",
];
const DOCKER_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// `testContainerArgs`.
fn test_container_args(
    name: &str,
    root: &str,
    image: &str,
    command: &[String],
    seconds: u64,
    lane: Option<&str>,
    (uid, gid): (u32, u32),
) -> Result<Vec<String>, String> {
    if !TEST_IMAGES.contains(&image) {
        return Err("Unsupported test runtime image.".into());
    }
    if command.is_empty()
        || command.len() > 100
        || command.iter().any(|c| c.contains('\0'))
        || command.concat().len() > 32768
        || command[0].is_empty()
        || command[0].starts_with('-')
    {
        return Err("Expected a bounded, nonempty command argv.".into());
    }
    if !(1..=600).contains(&seconds) {
        return Err("Timeout must be 1–600 seconds.".into());
    }
    if root.chars().any(|c| c < ' ' || c == ',') {
        return Err("Workspace path contains unsupported mount characters.".into());
    }
    let mut a: Vec<String> = [
        "run",
        "--rm",
        "--name",
        name,
        "--label",
        "octipus.test-run=true",
    ]
    .map(String::from)
    .into();
    if let Some(lane) = lane {
        a.extend([
            "--label".into(),
            format!("{}={lane}", octipus_agent::lane_teardown::LANE_LABEL),
        ]);
    }
    a.extend(
        [
            "--pull=missing",
            "--init",
            "--stop-timeout=2",
            "--cpus=2",
            "--memory=4g",
            "--memory-swap=4g",
            "--pids-limit=256",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--read-only",
        ]
        .map(String::from),
    );
    a.push(format!("--user={uid}:{gid}"));
    a.extend(
        [
            "--network=bridge",
            "--tmpfs",
            "/tmp:rw,exec,nosuid,nodev,size=1g,mode=1777",
        ]
        .map(String::from),
    );
    a.extend([
        "--mount".into(),
        format!("type=bind,src={root},dst=/workspace,readonly,bind-recursive=disabled"),
    ]);
    a.extend(
        [
            "--workdir=/workspace",
            "--env=HOME=/tmp",
            "--env=PIP_TARGET=/tmp/python-packages",
            "--env=PYTHONPATH=/tmp/python-packages",
            "--env=PYTHONDONTWRITEBYTECODE=1",
            "--env=COVERAGE_FILE=/tmp/.coverage",
            "--env=npm_config_cache=/tmp/npm-cache",
            "--env=PATH=/tmp/python-packages/bin:/usr/local/bin:/usr/bin:/bin",
            "--entrypoint=/usr/bin/timeout",
        ]
        .map(String::from),
    );
    a.extend([
        image.to_owned(),
        "--signal=TERM".into(),
        "--kill-after=5".into(),
        format!("{seconds}s"),
    ]);
    a.extend(command.iter().cloned());
    Ok(a)
}

struct Client {
    exit: Option<i32>,
    signal: Option<i32>,
    stdout: String,
    stderr: String,
    interrupted: bool,
    aborted: bool,
}

/// The tail of `bytes`, 64 KiB at most (Node keeps the last 65536 chars).
fn tail(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let n = s.chars().count();
    s.chars().skip(n.saturating_sub(65536)).collect()
}

async fn docker_client(
    binary: &str,
    args: &[String],
    config: &std::path::Path,
    timeout: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Client, String> {
    use std::os::unix::process::ExitStatusExt as _;
    let child = tokio::process::Command::new(binary)
        .arg("--host=unix:///var/run/docker.sock")
        .arg("--config")
        .arg(config)
        .args(args)
        .env_clear()
        .env("PATH", DOCKER_PATH)
        .env("HOME", config)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let cancelled = async {
        match cancel {
            Some(t) => t.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let run = tokio::time::timeout(timeout, child.wait_with_output());
    let result = tokio::select! {
        () = cancelled => {
            // The dropped child is killed (`kill_on_drop`); the container is
            // removed by name by the caller.
            return Ok(Client {
                exit: None, signal: None, stdout: String::new(), stderr: String::new(),
                interrupted: true, aborted: true,
            });
        }
        r = run => r,
    };
    match result {
        Ok(out) => {
            let out = out.map_err(|e| e.to_string())?;
            Ok(Client {
                exit: out.status.code(),
                signal: out.status.signal(),
                stdout: tail(&out.stdout),
                stderr: tail(&out.stderr),
                interrupted: false,
                aborted: false,
            })
        }
        // The dropped child is killed (`kill_on_drop`); the container is
        // removed by name by the caller.
        Err(_) => Ok(Client {
            exit: None,
            signal: None,
            stdout: String::new(),
            stderr: String::new(),
            interrupted: true,
            aborted: false,
        }),
    }
}

#[allow(clippy::too_many_lines, clippy::single_match_else)] // Node's one function
async fn run_test_container(caller: &Caller, args: &Value) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt as _;
    let state = caller.state.upgrade().ok_or("front shut down")?;
    let role = caller
        .parent_id(&state)
        .and_then(|id| crate::agent_host::live_manager(&state)?.get(&id))
        .map(|h| h.context().role)
        .unwrap_or_default();
    if !["qa", "review"].contains(&role.as_str()) {
        return Err("Test containers are available only to QA and review roles.".into());
    }
    let obj = args.as_object().cloned().unwrap_or_default();
    if obj
        .keys()
        .any(|k| !["image", "command", "timeout_seconds"].contains(&k.as_str()))
    {
        return Err("Unsupported test-container option.".into());
    }
    let session = PgChatStore(caller.db.clone())
        .session(&caller.session_id)
        .await?
        .filter(|s| s.user_id == caller.user_id)
        .ok_or("Session not found.")?;
    if session
        .context
        .get("planMode")
        .is_some_and(|v| v.as_bool().unwrap_or(!v.is_null()))
    {
        return Err("Test containers are unavailable in plan mode.".into());
    }
    let agent_id = caller.parent_id(&state).unwrap_or_default();
    let cancel = crate::agent_host::live_manager(&state)
        .and_then(|m| m.get(&agent_id))
        .map(|h| h.cancelled());
    if cancel
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err("Test container cancelled before launch.".into());
    }
    let worktree = crate::turn_tools::stage_metadata(&agent_id)
        .get("worktreePath")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from);
    let root = match worktree {
        Some(w) => w,
        None => {
            let settings = crate::agent_host::AgentSettings::read(&state).await;
            let ws = caller
                .workspace_id
                .as_deref()
                .or(session.workspace_id.as_deref());
            crate::project_folder::turn_root(
                &state,
                &caller.db,
                &settings.root,
                &caller.user_id,
                ws,
                &caller.session_id,
            )
            .await?
        }
    };
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let seconds = match obj.get("timeout_seconds") {
        None => 300,
        Some(v) => v.as_u64().ok_or("Timeout must be 1–600 seconds.")?,
    };
    let image = obj.get("image").and_then(Value::as_str).unwrap_or("");
    let command: Vec<String> = obj
        .get("command")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .filter(|c: &Vec<String>| {
            Some(c.len()) == obj.get("command").and_then(Value::as_array).map(Vec::len)
        })
        .unwrap_or_default();
    let name = format!("octipus-test-{}", uuid::Uuid::new_v4());
    let lane = crate::turn_tools::stage_metadata(&agent_id)
        .get("worktreePath")
        .and(
            crate::turn_tools::stage_metadata(&agent_id)
                .get("itemId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
    let me = std::fs::metadata("/proc/self").map_err(|e| e.to_string())?;
    let docker_argv = test_container_args(
        &name,
        &root.to_string_lossy(),
        image,
        &command,
        seconds,
        lane.as_deref(),
        (me.uid(), me.gid()),
    )?;
    let binary = DOCKER_PATH
        .split(':')
        .map(|d| std::path::Path::new(d).join("docker"))
        .find(|p| p.is_file())
        .ok_or("Docker is not installed.")?
        .to_string_lossy()
        .into_owned();
    if ACTIVE.fetch_add(1, Ordering::SeqCst) >= 2 {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
        return Err("Two test containers are already active; wait for one to finish.".into());
    }
    let config = std::env::temp_dir().join(format!("octipus-test-docker-{}", uuid::Uuid::new_v4()));
    let mut cleanup_error = None;
    let result = async {
        std::fs::create_dir_all(&config).map_err(|e| e.to_string())?;
        let ten = std::time::Duration::from_secs(10);
        let ps = [
            "ps",
            "--filter=label=octipus.test-run=true",
            "--format={{.ID}}",
        ]
        .map(String::from);
        let running = docker_client(&binary, &ps, &config, ten, cancel.as_ref()).await?;
        if running.exit != Some(0) {
            return Err(format!(
                "Cannot check active test containers: {}",
                running.stderr
            ));
        }
        // Count daemon-side survivors too, including a prior backend's.
        if running
            .stdout
            .trim()
            .lines()
            .filter(|l| !l.is_empty())
            .count()
            + ACTIVE.load(Ordering::SeqCst)
            > 2
        {
            return Err(
                "Test-container capacity is occupied; wait for existing runs to finish.".into(),
            );
        }
        let ran = docker_client(
            &binary,
            &docker_argv,
            &config,
            std::time::Duration::from_secs(seconds + 30),
            cancel.as_ref(),
        )
        .await;
        // Never act on a caller-supplied name or an existing service container.
        let rm = ["rm", "--force", &name].map(String::from);
        match docker_client(&binary, &rm, &config, ten, None).await {
            Ok(c) if c.exit != Some(0) && !c.stderr.contains("No such container") => {
                cleanup_error = Some(if c.stderr.is_empty() {
                    "Container cleanup timed out.".to_owned()
                } else {
                    c.stderr
                });
            }
            Err(e) => cleanup_error = Some(e),
            Ok(c) if c.interrupted => cleanup_error = Some("Container cleanup timed out.".into()),
            Ok(_) => {}
        }
        ran
    }
    .await;
    let _ = std::fs::remove_dir_all(&config);
    if cleanup_error.is_some() {
        // The container may still hold its slot until its own deadline.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(seconds + 30)).await;
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        });
    } else {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
    let r = result?;
    let mut out = json!({
        "exitCode": r.exit, "signal": r.signal.map(|s| format!("SIG{s}")), "stdout": r.stdout,
        "stderr": r.stderr, "interrupted": r.interrupted, "container": name,
        "timedOut": r.exit == Some(124) || (r.interrupted && !r.aborted), "aborted": r.aborted,
        "limits": { "memoryMiB": 4096, "cpus": 2, "processes": 256, "temporaryMiB": 1024, "timeoutSeconds": seconds },
    });
    if let Some(e) = cleanup_error {
        out["cleanupError"] = json!(e);
    }
    Ok(out.to_string())
}

#[cfg(test)]
#[path = "root_tools_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_list_the_required_names_first() {
        let schema =
            json!({ "properties": { "id": {}, "title": {}, "body": {} }, "required": ["title"] });
        assert_eq!(arguments(&schema), "title, id?, body?");
        assert_eq!(arguments(&json!({ "type": "object" })), "");
    }

    #[test]
    fn standalone_web_names_require_the_role_and_vision_capability() {
        let browser = "browser".to_owned();
        let visual = "visual".to_owned();
        let browser_only = standalone_web_names(&[browser], &["see"]);
        assert!(browser_only.contains("browser__open"));
        assert!(browser_only.contains("browser__observe"));
        assert!(browser_only.contains("browser__list_tabs"));
        assert!(browser_only.contains("browser__fill_login"));
        assert!(!browser_only.contains("browser__evaluate"));
        assert!(!browser_only.contains("visual__analyze_page"));
        assert!(standalone_web_names(std::slice::from_ref(&visual), &[]).is_empty());
        let visual_only = standalone_web_names(&[visual], &["see"]);
        assert!(visual_only.contains("visual__analyze_page"));
        assert!(visual_only.contains("visual__compare_pages"));
        assert!(!visual_only.contains("browser__open"));
    }

    #[test]
    fn script_recovery_is_the_roots_and_off_by_default() {
        use crate::turn_tools::AgentRef;
        use octipus_agent::Variants;
        let (root, child) = (AgentRef::RootOf("s".into()), AgentRef::Fixed("a".into()));
        let on = Variants::parse("recovery").unwrap();
        assert!(script_recovery(&root, on));
        assert!(!script_recovery(&child, on));
        assert!(!script_recovery(&root, Variants::default()));
    }

    #[test]
    fn test_container_argv_is_bounded_like_nodes() {
        let cmd = vec!["pytest".to_owned()];
        let ok = |image: &str, cmd: &[String], s| {
            test_container_args("n", "/w", image, cmd, s, None, (1, 1))
        };
        let argv = ok("python:3.12-slim", &cmd, 60).unwrap();
        assert!(argv.windows(2).any(|w| w
            == [
                "--mount",
                "type=bind,src=/w,dst=/workspace,readonly,bind-recursive=disabled"
            ]));
        assert!(argv.ends_with(&[
            "--signal=TERM".into(),
            "--kill-after=5".into(),
            "60s".into(),
            "pytest".into()
        ]));
        assert!(ok("alpine", &cmd, 60).is_err());
        assert!(ok("python:3.12-slim", &["-x".into()], 60).is_err());
        assert!(ok("python:3.12-slim", &cmd, 601).is_err());
        assert!(
            test_container_args("n", "/a,b", "python:3.12-slim", &cmd, 60, None, (1, 1)).is_err()
        );
    }

    #[test]
    fn filter_pii_reports_types() {
        let out: Value =
            serde_json::from_str(&filter_pii(&json!({ "text": "mail a@b.io" }))).unwrap();
        assert_eq!(out["filtered"], "mail [EMAIL]");
        assert_eq!(out["redactions"][0]["type"], "email");
        assert_eq!(out["redactions"][0]["position"], json!([5, 11]));
        assert_eq!(out["redactions"][0]["original"], "a@***io");
    }
}
