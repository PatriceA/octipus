//! `agent:run` (src/plugins/packages/host-agent.ts): a package starts a
//! background agent run as the calling user and reads or cancels it by id.
//!
//! The run is the host's own worker of the role, in an automation session of
//! its own, unattended (an ASK is refused), its tools narrowed to
//! [`PLUGIN_RUN_TOOL_IDS`], its token budget `plugins.hostAgentRunTokens`.
//! It is a `background_jobs` row (`kind: 'agent'`) read back only by the
//! same package for the same user.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;
use octipus_agent::agent_manager::SpawnOptions;
use octipus_agent::service::compose::{CatalogTool, registered_root_tools};
use octipus_agent::service::{ToolExecutor, UsageContext, executed_tools};
use octipus_agent::{Agent, AgentError, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_models::content::Content;
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_topic};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::authz::{Authorized, Host, Out, not_native, run};
use super::mail::{
    Obj, Outcome, Refusal, body_of, config_int, invalid, limited, native, note_read,
};
use super::{HostGrant, LiveRun, session_level_of, stop_plugin_run, track_plugin_run};
use super::{untrack_plugin_run, validate as v};
use crate::AppState;
use crate::agent_host::{AgentSettings, KeyedProvider, capabilities, is_small, usable_window};
use crate::pipeline::Failure;

/// The role a run gets when the package names none.
const DEFAULT_RUN_ROLE: &str = "research";
/// The tool groups a run's worker may hold, whatever its role has.
const PLUGIN_RUN_TOOL_IDS: [&str; 7] = [
    "websearch",
    "knowledge",
    "documents",
    "task_state",
    "artifacts",
    "artifacts_toolbox",
    "profiles",
];
const RUN_BURST: f64 = 3.0;
const RUNS_PER_HOUR: f64 = 6.0;
const MAX_RUNS_IN_FLIGHT: usize = 2;
const RUN_TIMEOUT: Duration = Duration::from_mins(20);
const MAX_RUN_OUTPUT_CHARS: usize = 100_000;
/// `TOKEN_BUDGET_DEFAULTS.pluginRun` and `.pluginDaily`.
const DEFAULT_RUN_TOKENS: i64 = 1_000_000;
const DEFAULT_DAILY_TOKENS: i64 = 10_000_000;
/// `PLUGIN_RUN_CHANNEL`.
const PLUGIN_RUN_CHANNEL: &str = "plugin-run";

/// Runs in this process, by package and user (they do not survive it).
static IN_FLIGHT: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

fn in_flight() -> std::sync::MutexGuard<'static, HashMap<String, usize>> {
    IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The built-in roles' prompts as Node gives a worker (recorded, as the swarm's).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RolePrompt {
    default_topic: String,
    system_prompt: String,
    lite_system_prompt: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Prompts {
    roles: HashMap<String, RolePrompt>,
}

static PROMPTS: LazyLock<Prompts> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../octipus-agent/src/service/swarm_tools.json"
    ))
    .unwrap_or_default()
});

/// `runToolIds(role)`: the role's tool groups narrowed to the run's; `None`
/// for `general` or a role the registry does not hold.
async fn run_tool_ids(db: &PgPool, role: &str) -> Result<Option<(Vec<String>, String)>, Failure> {
    if role == "general" {
        return Ok(None);
    }
    let registry = crate::routes::roles::registry(db).await?;
    Ok(registry
        .into_iter()
        .find(|e| e.role == role && e.loaded())
        .map(|e| {
            let ids = e
                .tool_ids
                .into_iter()
                .filter(|id| PLUGIN_RUN_TOOL_IDS.contains(&id.as_str()))
                .collect();
            (ids, e.default_topic)
        }))
}

/// `pluginTokensToday`: the user's plugin model tokens since midnight UTC.
async fn plugin_tokens_today(db: &PgPool, user_id: &str) -> Result<i64, Failure> {
    let total: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(input_tokens + output_tokens), 0)::bigint FROM cost_log
         WHERE user_id = $1::uuid AND created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
           AND (request_type LIKE 'plugin:%' OR session_id IN (
             SELECT id FROM sessions WHERE user_id = $1::uuid AND channel_type = $2))",
    )
    .bind(user_id)
    .bind(PLUGIN_RUN_CHANNEL)
    .fetch_one(db)
    .await?;
    Ok(total)
}

fn text<'a>(b: &'a Obj, k: &str) -> Option<&'a str> {
    b.get(k).and_then(Value::as_str)
}

/// `s.replace(/\s+/g, ' ')` (JavaScript whitespace).
fn squeeze(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if js::js_space(c) {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

fn slice16(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

pub(crate) async fn agent_start(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::agent_start) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "agent.start",
        Some("agent:run"),
        false,
        |a| async move {
            Ok(match start(&state, &a, &b).await? {
                Ok((id, role)) => Out {
                    status: Some(StatusCode::ACCEPTED),
                    ..Out::ok(json!({"id": id, "status": "running", "role": role}))
                }
                .detail("runId", id)
                .detail("role", role),
                Err(r) => r.out(),
            })
        },
    )
    .await
}

#[allow(clippy::too_many_lines)] // one port of startPluginAgentRun
async fn start(state: &Arc<AppState>, a: &Authorized, b: &Obj) -> Outcome<(String, String)> {
    let g = &a.grant;
    let native = native(state)?;
    if g.effect != "write" && g.effect != "external" {
        return Ok(Err(Refusal::new(
            403,
            "read_tool",
            "A read tool may read a run; starting one needs a tool whose effect is write or external",
        )));
    }
    if a.principal.is_shared() {
        return Ok(Err(Refusal::new(
            409,
            "space",
            "Background runs start in personal workspaces only",
        )));
    }
    let role = text(b, "role").unwrap_or(DEFAULT_RUN_ROLE).to_owned();
    let Some((tool_ids, topic)) = run_tool_ids(&a.db, &role).await? else {
        return Ok(Err(Refusal::new(
            400,
            "role",
            format!("Unknown role \"{role}\" (any role but general)"),
        )));
    };
    if tool_ids.is_empty() {
        return Ok(Err(Refusal::new(
            400,
            "role",
            format!(
                "The role \"{role}\" has none of the tools a background run may hold ({})",
                PLUGIN_RUN_TOOL_IDS.join(", ")
            ),
        )));
    }
    let budget = config_int(
        native,
        "plugins.hostAgentRunTokens",
        DEFAULT_RUN_TOKENS,
        0..=10_000_000,
    )
    .await;
    if budget <= 0 {
        return Ok(Err(Refusal::new(
            403,
            "agent_off",
            "Plugin background runs are turned off on this install (plugins.hostAgentRunTokens is 0)",
        )));
    }
    let key = format!("{}\n{}", g.plugin, g.user_id);
    if in_flight().get(&key).copied().unwrap_or(0) >= MAX_RUNS_IN_FLIGHT {
        let mut r = Refusal::new(
            429,
            "too_many_runs",
            format!("At most {MAX_RUNS_IN_FLIGHT} background runs of a plugin at once"),
        );
        r.retry_after = Some(60);
        return Ok(Err(r));
    }
    if let Err(after) = limited(
        &format!("plugin-host-agent:{}:{}", g.plugin, g.user_id),
        RUN_BURST,
        RUNS_PER_HOUR / 3600.0,
    ) {
        let mut r = Refusal::new(
            429,
            "rate_limited",
            format!("At most {RUNS_PER_HOUR} background runs an hour per plugin"),
        );
        r.retry_after = Some(after);
        return Ok(Err(r));
    }
    let cap = config_int(
        native,
        "plugins.hostModelDailyTokens",
        DEFAULT_DAILY_TOKENS,
        0..=i64::MAX,
    )
    .await;
    if cap <= 0 {
        return Ok(Err(Refusal::new(
            403,
            "model_off",
            "Plugin model calls are turned off on this install (plugins.hostModelDailyTokens is 0)",
        )));
    }
    let prompt = text(b, "prompt").unwrap_or_default().to_owned();
    let used = plugin_tokens_today(&a.db, &g.user_id).await?;
    // `estimateTokens({ prompt })`: one token per 3 characters, plus 1200 out.
    let estimate = i64::try_from(js::utf16_len(&prompt).div_ceil(3)).unwrap_or(i64::MAX) + 1200;
    if used + budget.max(estimate) > cap {
        return Ok(Err(Refusal::new(
            429,
            "token_cap",
            format!(
                "Today's plugin model allowance is too low for a run ({used} of {cap} tokens used, a run may take {budget}); it resets at midnight UTC. An admin can change plugins.hostModelDailyTokens or plugins.hostAgentRunTokens in Settings → System → Advanced configuration → Security"
            ),
        )));
    }
    if let Some(message) = super::check_spend(
        &a.db,
        &g.user_id,
        Some(a.principal.workspace_id()),
        g.session_id.as_deref(),
    )
    .await?
    {
        return Ok(Err(Refusal::new(429, "spend_budget", message)));
    }
    if state.agents.get().is_none() {
        return Err(not_native("agent.start without the agent runtime"));
    }
    let title = text(b, "title")
        .map(js::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(|| squeeze(js::trim(&prompt)), str::to_owned);
    let title = slice16(&title, 200).to_owned();
    let ws = a.principal.workspace_id().to_owned();
    let session_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, kind, room_visibility)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, 'automation', NULL)",
    )
    .bind(&session_id)
    .bind(&g.user_id)
    .bind(&ws)
    .bind(PLUGIN_RUN_CHANNEL)
    .bind(&g.plugin)
    .bind(format!("{}: {title}", g.plugin))
    .execute(&a.db)
    .await?;
    let payload =
        json!({"plugin": g.plugin, "tool": g.tool, "role": role, "sessionId": session_id});
    let job_id: String = sqlx::query_scalar(
        "INSERT INTO background_jobs (kind, user_id, workspace_id, title, status, payload, started_at)
         VALUES ('agent', $1::uuid, $2::uuid, $3, 'running', $4::jsonb, now()) RETURNING id::text",
    )
    .bind(&g.user_id)
    .bind(&ws)
    .bind(&title)
    .bind(payload.to_string())
    .fetch_one(&a.db)
    .await?;
    *in_flight().entry(key.clone()).or_default() += 1;
    let job = Job {
        id: job_id.clone(),
        plugin: g.plugin.clone(),
        user_id: g.user_id.clone(),
        workspace_id: ws,
        session_id,
        role: role.clone(),
        topic,
        tool_ids,
        prompt,
        budget: u64::try_from(budget).unwrap_or(0),
    };
    let (state, db) = (Arc::clone(state), a.db.clone());
    tokio::spawn(async move {
        run_in_background(&state, &db, job).await;
        let mut map = in_flight();
        match map.get(&key).copied().unwrap_or(1) {
            n if n > 1 => {
                map.insert(key, n - 1);
            }
            _ => {
                map.remove(&key);
            }
        }
    });
    tracing::info!(plugin = %g.plugin, tool = %g.tool, job_id = %job_id, role = %role, "plugin-host: background run started");
    Ok(Ok((job_id, role)))
}

struct Job {
    id: String,
    plugin: String,
    user_id: String,
    workspace_id: String,
    session_id: String,
    role: String,
    topic: String,
    tool_ids: Vec<String>,
    prompt: String,
    budget: u64,
}

/// `backgroundJobRepository.finish` (only a running row finishes).
async fn finish(db: &PgPool, id: &str, status: &str, result: Option<Value>, error: Option<&str>) {
    let stage = (status == "done").then_some("done");
    let res = sqlx::query(
        "UPDATE background_jobs SET status = $2, stage = coalesce($3, stage), result = $4::jsonb,
           result_ref = NULL, error = $5, finished_at = now(), updated_at = now()
         WHERE id = $1::uuid AND status = 'running'",
    )
    .bind(id)
    .bind(status)
    .bind(stage)
    .bind(result.map(|r| r.to_string()))
    .bind(error)
    .execute(db)
    .await;
    if let Err(err) = res {
        tracing::error!(%err, job_id = id, "plugin-host: could not record a run's outcome");
    }
}

/// `runInBackground`: the worker, its timeout and stop, its recorded outcome.
async fn run_in_background(state: &Arc<AppState>, db: &PgPool, job: Job) {
    let stopped: Arc<Mutex<Option<String>>> = Arc::default();
    let worker: Arc<Mutex<Option<String>>> = Arc::default();
    let manager = crate::agent_host::live_manager(state);
    let stop = {
        let (stopped, worker, manager) =
            (Arc::clone(&stopped), Arc::clone(&worker), manager.clone());
        move |reason: &str| {
            stopped
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| reason.to_owned());
            let id = worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let (Some(id), Some(m)) = (id, manager.as_ref()) {
                m.stop(&id, true, None);
            }
        }
    };
    let stop = Arc::new(stop);
    let tracked = Arc::clone(&stop);
    track_plugin_run(
        &job.id,
        LiveRun {
            plugin: job.plugin.clone(),
            session_id: job.session_id.clone(),
            stop: Box::new(move |r| tracked(r)),
        },
    );
    let _ = sqlx::query(
        "UPDATE background_jobs SET stage = 'working', updated_at = now() WHERE id = $1::uuid AND status = 'running'",
    )
    .bind(&job.id)
    .execute(db)
    .await;
    let outcome = tokio::time::timeout(RUN_TIMEOUT, work(state, db, &job, &worker, &stopped)).await;
    let outcome = outcome.unwrap_or_else(|_| {
        stop(&format!(
            "The run took longer than {} minutes and was stopped",
            RUN_TIMEOUT.as_secs() / 60
        ));
        Err((String::new(), 0))
    });
    let reason = stopped
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    match (outcome, reason) {
        (Ok((text, tokens)), None) => {
            let level = session_level_of(db, Some(&job.session_id)).await;
            let mut result = json!({
                "output": slice16(&text, MAX_RUN_OUTPUT_CHARS), "tokens": tokens, "protectionLevel": level,
            });
            if js::utf16_len(&text) > MAX_RUN_OUTPUT_CHARS {
                result["truncated"] = true.into();
            }
            finish(db, &job.id, "done", Some(result), None).await;
            tracing::info!(plugin = %job.plugin, job_id = %job.id, tokens, "plugin-host: background run finished");
        }
        (Ok((_, tokens)) | Err((_, tokens)), Some(reason)) => {
            finish(
                db,
                &job.id,
                "error",
                Some(json!({"tokens": tokens})),
                Some(slice16(&reason, 1000)),
            )
            .await;
        }
        (Err((message, tokens)), None) => {
            tracing::warn!(plugin = %job.plugin, job_id = %job.id, err = %message, "plugin-host: background run failed");
            finish(
                db,
                &job.id,
                "error",
                Some(json!({"tokens": tokens})),
                Some(slice16(&message, 1000)),
            )
            .await;
        }
    }
    untrack_plugin_run(&job.id);
}

/// `spawnWorker(role, prompt, …)`: the final text and the tokens spent, or why not.
#[allow(clippy::too_many_lines)] // one port of spawnWorker
async fn work(
    state: &Arc<AppState>,
    db: &PgPool,
    job: &Job,
    worker: &Mutex<Option<String>>,
    stopped: &Mutex<Option<String>>,
) -> Result<(String, u64), (String, u64)> {
    let fail = |e: String| (e, 0);
    let host = state
        .agents
        .get()
        .ok_or_else(|| fail("agent runtime not ready".into()))?;
    let lane: &str = octipus_agent::swarm::as_lane(Some(&job.topic))
        .unwrap_or_else(|| octipus_agent::swarm::canonical_topic(&job.role));
    let who = Requester {
        user_id: Some(&job.user_id),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace: Some(&job.workspace_id),
        role: Some(&job.role),
    };
    let row = resolve_by_topic(
        &ModelRegistry::new(db.clone()),
        &|_| false,
        who,
        lane,
        false,
        true,
    )
    .await
    .map_err(|e| fail(e.to_string()))?
    .ok_or_else(|| fail(format!("No model bound to topic '{lane}'")))?;
    let settings = AgentSettings::read(state).await;
    let caps = capabilities(state, db).await;
    let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
    let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
    let lite = is_small(&row, &settings);
    let prompts = PROMPTS.roles.get(&job.role).cloned().unwrap_or_default();
    let system = octipus_agent::service::compose::without_off_modules(
        if lite {
            &prompts.lite_system_prompt
        } else {
            &prompts.system_prompt
        },
        &modules,
        &caps,
    );
    // The approved list is the whole set (`exactTools`).
    let catalog: Vec<CatalogTool> = registered_root_tools(lite, &modules)
        .into_iter()
        .filter(|t| {
            t.tool_id
                .as_ref()
                .is_some_and(|id| job.tool_ids.contains(id))
        })
        .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
        .collect();
    let specs: Vec<_> = catalog.iter().map(CatalogTool::spec).collect();
    let handle = host
        .spawn(SpawnOptions {
            session_id: job.session_id.clone(),
            user_id: job.user_id.clone(),
            workspace_id: Some(job.workspace_id.clone()),
            funding: Some("own".into()),
            topic: if prompts.default_topic.is_empty() {
                job.role.clone()
            } else {
                prompts.default_topic.clone()
            },
            model: row.model_id.clone(),
            role: job.role.clone(),
            model_name: Some(row.name.clone()),
            model_from_workspace: row.from_workspace,
            ..SpawnOptions::default()
        })
        .await
        .map_err(|e| fail(e.to_string()))?;
    let id = handle.id();
    *worker.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
    if stopped
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some()
    {
        host.manager().stop(&id, true, None);
    }
    let inner = crate::agent_host::tools(
        state,
        crate::turn_tools::Turn {
            agent: crate::turn_tools::AgentRef::Fixed(id.clone()),
            user_id: job.user_id.clone(),
            session_id: job.session_id.clone(),
            workspace_id: Some(job.workspace_id.clone()),
            role: job.role.clone(),
            root: false,
            topic: Some(handle.context().topic),
            model_name: Some(row.name.clone()),
            funding: Some("own".into()),
            trigger: "user".into(),
            asked: crate::turn_tools::Asked::Nobody,
            companion_revision: None,
        },
    )
    .await;
    let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    let executor: Option<ToolExecutor> = inner.map(|inner| -> ToolExecutor {
        Arc::new(move |name, args| {
            if names.iter().any(|n| n == name) {
                inner(name, args)
            } else {
                None
            }
        })
    });
    let tools = executed_tools(&specs, executor.as_ref());
    let usage = UsageContext {
        hidden: false,
        user_id: job.user_id.clone(),
        session_id: job.session_id.clone(),
        agent_id: id.clone(),
        workspace_id: Some(job.workspace_id.clone()),
        model_name: row.name.clone(),
        provider: row.provider.clone(),
    };
    let store = Arc::clone(&host.store);
    let tool_sink = octipus_agent::service::tool_sink(Arc::clone(&store), usage.clone());
    let mut agent = Agent::new(
        KeyedProvider::new(state, row.clone(), Content::of_session(&job.session_id)),
        LoopConfig {
            model: row.model_id.clone(),
            max_iterations: settings.max_iterations,
            context_window: usable_window(&row, settings.context_window),
            max_token_budget: job.budget,
            tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_secs(2),
        },
        system,
        tools,
    )
    .with_handle(Arc::clone(&handle))
    .with_tool_sink(tool_sink)
    .with_usage_sink(Arc::new(move |call| {
        let (store, usage) = (Arc::clone(&store), usage.clone());
        Box::pin(async move {
            if let Err(err) = store.log_usage(&usage, &call).await {
                tracing::error!(%err, "Usage persistence failed");
            }
        })
    }));
    handle.start();
    let result = agent.run(&job.prompt).await;
    let tokens = handle.billable_tokens();
    match result {
        Ok(out) => {
            handle.complete(&out.text);
            Ok((out.text, tokens))
        }
        Err(AgentError::Stopped) => Err(("Stopped".into(), tokens)),
        Err(e) => {
            handle.fail(&e.to_string());
            Err((e.to_string(), tokens))
        }
    }
}

/// `runRow`: a run of this package for this user, or `None`.
async fn run_row(db: &PgPool, g: &HostGrant, id: &str) -> Result<Option<Value>, Failure> {
    if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(
        r#"SELECT json_build_object('id', id, 'status', status, 'title', title, 'stage', stage,
             'payload', payload, 'result', result, 'error', error,
             'startedAt', to_char(coalesce(started_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
             'finishedAt', to_char(finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
           FROM background_jobs WHERE id = $1::uuid AND kind = 'agent' AND user_id::text = $2
             AND payload->>'plugin' = $3"#,
    )
    .bind(id)
    .bind(&g.user_id)
    .bind(&g.plugin)
    .fetch_optional(db)
    .await?;
    row.map(|r| serde_json::from_str(&r).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

fn run_not_found() -> Refusal {
    Refusal::new(404, "not_found", "Run not found")
}

/// The package-facing status of a row status.
pub(super) fn view_status(status: &str) -> &'static str {
    match status {
        "done" => "done",
        "interrupted" => "interrupted",
        "error" | "cancelled" => "error",
        _ => "running",
    }
}

pub(crate) async fn agent_read(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    run(&h, "agent.read", Some("agent:run"), false, |a| async move {
        let out = match run_row(&a.db, &a.grant, &id).await? {
            None => run_not_found().out(),
            Some(row) => Out::ok(read_view(&a, &row).await?),
        };
        Ok(out.detail("runId", id))
    })
    .await
}

async fn read_view(a: &Authorized, row: &Value) -> Result<Value, Failure> {
    let status = view_status(row["status"].as_str().unwrap_or_default());
    let result = &row["result"];
    let mut output = Value::Null;
    let mut withheld = None;
    if status == "done" {
        // No level recorded counts as unclear (4).
        let level = result["protectionLevel"]
            .as_f64()
            .map_or(json!(4), |_| result["protectionLevel"].clone());
        let n = level.as_f64().unwrap_or(4.0);
        if n > f64::from(a.grant.max_protection) {
            withheld = Some(json!({"protectionLevel": level}));
        } else {
            output = match result.get("output") {
                Some(o) if !o.is_null() => o.clone(),
                _ => json!(""),
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            note_read(a, n.clamp(1.0, 4.0) as u8).await?;
        }
    }
    let mut v = json!({
        "id": row["id"], "status": status, "role": row["payload"]["role"], "title": row["title"],
        "stage": row["stage"], "output": output,
    });
    if let Some(w) = withheld {
        v["withheld"] = w;
    }
    v["error"] = row["error"].clone();
    v["tokens"] = if result["tokens"].is_number() {
        result["tokens"].clone()
    } else {
        Value::Null
    };
    v["startedAt"] = row["startedAt"].clone();
    v["finishedAt"] = row["finishedAt"].clone();
    Ok(v)
}

/// `cancelRow`: a running run's worker stops; the row closes as cancelled.
pub(super) async fn cancel_row(db: &PgPool, row: &Value, reason: &str) -> Result<Out, Failure> {
    let status = row["status"].as_str().unwrap_or_default();
    if status != "running" && status != "queued" {
        return Ok(Refusal::new(
            409,
            "not_running",
            format!("The run is {status}, not running"),
        )
        .out());
    }
    let id = row["id"].as_str().unwrap_or_default();
    let stopped_here = stop_plugin_run(id, reason);
    sqlx::query(
        "UPDATE background_jobs SET status = 'cancelled', result = NULL, result_ref = NULL, error = $2,
           finished_at = now(), updated_at = now() WHERE id = $1::uuid AND status = 'running'",
    )
    .bind(id)
    .bind(reason)
    .execute(db)
    .await?;
    tracing::info!(
        job_id = id,
        stopped_here,
        "plugin-host: background run cancelled"
    );
    Ok(Out::ok(json!({"id": id, "status": "cancelled"})))
}

pub(crate) async fn agent_cancel(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    run(
        &h,
        "agent.cancel",
        Some("agent:run"),
        false,
        |a| async move {
            let out = match run_row(&a.db, &a.grant, &id).await? {
                None => run_not_found().out(),
                Some(row) => {
                    cancel_row(&a.db, &row, &format!("Cancelled by {}", a.grant.plugin)).await?
                }
            };
            Ok(out.detail("runId", id))
        },
    )
    .await
}

#[cfg(test)]
mod protected_run_tests {
    use super::*;
    use crate::run_protection_tests::{USER, WORKSPACE, rig};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_plugin_run_that_reads_protected_data_stops_sending_it() {
        let rig = rig(true).await;
        let job = Job {
            id: uuid::Uuid::new_v4().to_string(),
            plugin: "demo".into(),
            user_id: USER.into(),
            workspace_id: WORKSPACE.into(),
            session_id: rig.session(1).await,
            role: "research".into(),
            topic: "research".into(),
            tool_ids: Vec::new(),
            prompt: "look".into(),
            budget: 100_000,
        };
        let done = work(
            &rig.state,
            &rig.db,
            &job,
            &Mutex::new(None),
            &Mutex::new(None),
        )
        .await;
        rig.assert_stopped(&done.map_or_else(|e| e.0, |d| d.0));
    }
}
