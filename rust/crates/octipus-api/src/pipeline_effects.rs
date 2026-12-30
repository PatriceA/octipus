//! The production pipeline effects (src/core/agent/pipeline-manager.ts
//! `runStepNode`, `requestPipelineApprovalNow` and worker-spawner.ts
//! `spawnWorker`): a stage runs as a role-scoped worker of this process, a
//! question goes through the approval manager with `metadata.pendingApproval`
//! published on the run, and environment autonomy comes from the session
//! routes' resolver. The walk itself is [`octipus_agent::pipeline_walk`].
//!
//! Tool scope, strictest of Node's rules: the role's registered tools
//! (`getToolsForRole`), narrowed to the stage's `toolIds` (a declaration that
//! matches none leaves the worker with none, where Node falls back to the
//! role's set), the runtime `plan` grant of a planning or loop stage, and no
//! file-changing handler for a read-only role or stage. The worker's
//! executor refuses every name outside that set, whatever the model calls.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use octipus_agent::agent_manager::{AgentEvent, AgentEventKind, SpawnOptions};
use octipus_agent::handoff::strip_pipeline_control_blocks;
use octipus_agent::pipeline_evidence::{EvidenceHookResult, EvidenceRun};
use octipus_agent::pipeline_stops::StageCounters;
use octipus_agent::pipeline_walk::{
    Answer, Ask, AutonomyEnvironment, EvidenceRequest, FailureKind, Notice, PipelineEffects,
    PipelineManager, StageResult, StageRun, StageSpec, VerifyRun, get_plan_items,
    verify_without_shell,
};
use octipus_agent::service::ToolExecutor;
use octipus_agent::service::compose::{CatalogTool, registered_root_tools, worker_global_tools};
use octipus_agent::swarm::FILE_CHANGE_TOOLS;
use octipus_agent::{Agent, AgentError, LoopConfig};
use octipus_models::ToolSpec;
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_tools::workspace_snapshot::{
    SNAPSHOT_MAX_FILES, WorkspaceSnapshot, changed_paths, count_changed_files, git_snapshot,
    item_commit, snapshot_workspace,
};
use octipus_tools::{Plan, ToolContext, ToolGroup};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::agent_host::{AgentSettings, KeyedProvider, capabilities, is_lite, usable_window};
use crate::project_folder::{Error as ProjectError, Use};

/// `COMMAND_TOOLS`.
const COMMAND_TOOLS: [&str; 3] = ["shell__run", "shell__run_background", "run_test_container"];
/// `spawnWorker`'s progress interval for `onPartialOutput`.
const PARTIAL_EVERY: Duration = Duration::from_secs(15);
/// `EVIDENCE_HOOK_OVERHEAD_MS`.
const HOOK_OVERHEAD: Duration = Duration::from_secs(15);
/// Node's interactive default (`approval-manager.ts`).
const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_hours(1);

pub(crate) type Pipelines = PipelineManager<NativeEffects>;

/// The process's effects; one per [`Pipelines`].
pub(crate) struct NativeEffects {
    state: Weak<AppState>,
    db: PgPool,
    manager: OnceLock<Weak<Pipelines>>,
    /// `context.metadata.approvalTimeoutMs` of runs started over REST.
    timeouts: Mutex<HashMap<String, Duration>>,
    /// `pinEvidenceRoots` per run: what each hook root resolved to at the
    /// run's first evidence visit in this process.
    pins: Mutex<HashMap<String, HashMap<String, Option<std::path::PathBuf>>>>,
}

/// The process's pipeline manager over `db`.
pub(crate) fn manager(state: &Arc<AppState>, db: PgPool) -> Arc<Pipelines> {
    let effects = NativeEffects {
        state: Arc::downgrade(state),
        db: db.clone(),
        manager: OnceLock::new(),
        timeouts: Mutex::default(),
        pins: Mutex::default(),
    };
    let m = Arc::new(PipelineManager::new(db, effects));
    let _ = m.effects().manager.set(Arc::downgrade(&m));
    m
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl NativeEffects {
    /// A REST-started run's approval timeout (`approvalTimeoutMs`).
    pub(crate) fn set_approval_timeout(&self, pipeline_id: &str, timeout: Duration) {
        lock(&self.timeouts).insert(pipeline_id.to_owned(), timeout);
    }
}

// ── roles and templates ──────────────────────────────────────────────────

/// A `roles` row as a stage worker reads it (`getRoleConfig`).
pub(crate) struct RoleRow {
    pub(crate) tool_ids: Vec<String>,
    pub(crate) read_only: bool,
    pub(crate) topic: String,
    pub(crate) system: String,
    /// `limits.maxTokens`: only ever lowers the stage's cap.
    pub(crate) max_tokens: Option<u64>,
}

/// `resolveRole` + `getRoleConfig`; `None` for a role that is not registered.
pub(crate) async fn role_row(db: &PgPool, role: &str) -> Result<Option<RoleRow>, sqlx::Error> {
    let row: Option<(String, bool, String, String, Option<String>)> = sqlx::query_as(
        "SELECT tool_ids::text, read_only, default_topic, system_prompt_template, limits::text
           FROM roles WHERE role = $1",
    )
    .bind(role)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(ids, read_only, topic, system, limits)| RoleRow {
        tool_ids: serde_json::from_str(&ids).unwrap_or_default(),
        read_only,
        topic,
        system,
        max_tokens: limits
            .and_then(|l| serde_json::from_str::<Value>(&l).ok())
            .and_then(|l| l["maxTokens"].as_u64()),
    }))
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `stageRoleOf`: the role a step runs as, from its `topic`. A registered
/// role is that role. A lane name that is no role runs as `general`, as
/// recipes saved with one always did. Any other name is kept, so a removed
/// role fails by name instead of running as `general`.
async fn stage_role_of(db: &PgPool, topic: &str) -> Result<String, String> {
    use crate::routes::roles::{is_lane_name, is_registered_role};
    let topic = if topic.is_empty() { "general" } else { topic };
    let registered = is_registered_role(db, topic)
        .await
        .map_err(|e| e.to_string())?;
    if !registered && is_lane_name(topic) {
        tracing::warn!(
            topic,
            "Recipe step names a lane, not a role; it runs as general"
        );
        return Ok("general".into());
    }
    Ok(topic.to_owned())
}

/// `buildStagesFromTemplate` over a stored `pipeline_templates.steps`: the
/// stage's declared `toolIds`, else its role's.
pub(crate) async fn template_specs(db: &PgPool, steps: &Value) -> Result<Vec<StageSpec>, String> {
    let steps = steps.as_array().ok_or("template has no steps")?;
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        let s = |k: &str| step.get(k).and_then(Value::as_str).map(str::to_owned);
        let b = |k: &str| step.get(k).and_then(Value::as_bool).unwrap_or(false);
        let n = |k: &str| {
            step.get(k)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        let role_name = stage_role_of(db, step["topic"].as_str().unwrap_or_default()).await?;
        let role = role_row(db, &role_name).await.map_err(|e| e.to_string())?;
        let declared = strings(step.get("toolIds"));
        out.push(StageSpec {
            stage: octipus_agent::pipeline::Stage {
                name: s("name").unwrap_or_default(),
                stage_type: Some(s("stageType").unwrap_or_else(|| "standard".into())),
                max_retries: Some(n("maxRetries").unwrap_or(3)),
                retry_target_stage: step.get("retryTargetStage").and_then(Value::as_i64),
                loop_over_plan: b("loopOverPlan"),
            },
            tool_ids: if declared.is_empty() {
                role.as_ref()
                    .map(|r| r.tool_ids.clone())
                    .unwrap_or_default()
            } else {
                declared
            },
            system_prompt: role.map(|r| r.system).unwrap_or_default(),
            role: role_name,
            prompt_template: s("promptTemplate").unwrap_or_default(),
            requires_approval: b("requiresApproval"),
            auto_approve_unattended: b("autoApproveUnattended"),
            produces_plan: b("producesPlan"),
            max_plan_items: n("maxPlanItems"),
            max_tokens: step
                .get("maxTokens")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            human_fields: step
                .get("humanFields")
                .and_then(|f| serde_json::from_value(f.clone()).ok())
                .unwrap_or_default(),
            max_parallel_items: n("maxParallelItems"),
            produces_artifacts: b("producesArtifacts"),
            verify_command: s("verifyCommand"),
            read_only: b("readOnly"),
            runs_commands: b("runsCommands"),
            skill_ids: strings(step.get("skillIds")),
        });
    }
    Ok(out)
}

// ── tool scope ───────────────────────────────────────────────────────────

/// `getToolsForRole` + `narrowToStage` + the read-only filter, over the
/// install's registered tools (already filtered by module and capability).
pub(crate) fn stage_tools(
    registered: Vec<CatalogTool>,
    role_ids: &[String],
    stage_ids: &[String],
    read_only: bool,
) -> Vec<CatalogTool> {
    let mut tools: Vec<CatalogTool> = registered
        .into_iter()
        .filter(|t| t.tool_id.as_ref().is_some_and(|id| role_ids.contains(id)))
        .collect();
    if !stage_ids.is_empty() {
        tools.retain(|t| {
            stage_ids
                .iter()
                .any(|s| *s == t.name || t.tool_id.as_deref() == Some(s.as_str()))
        });
    }
    if read_only {
        tools.retain(|t| !FILE_CHANGE_TOOLS.contains(&t.name.as_str()));
    }
    tools
}

/// `toolsetGaps`.
fn toolset_gaps(spec: &StageSpec, names: &[String]) -> Vec<&'static str> {
    let has = |set: &[&str]| names.iter().any(|n| set.contains(&n.as_str()));
    let commands = has(&COMMAND_TOOLS);
    let writes = commands || has(&FILE_CHANGE_TOOLS);
    let mut gaps = Vec::new();
    if spec.produces_artifacts && !writes {
        gaps.push("declares producesArtifacts but holds no file-writing or shell tool");
    }
    if spec.runs_commands && !commands {
        gaps.push("declares runsCommands but holds no shell tool");
    }
    gaps
}

fn plan_specs(plan: &Plan) -> Vec<ToolSpec> {
    plan.handlers()
        .iter()
        .map(|h| ToolSpec {
            name: format!("plan__{}", h.name),
            description: h.description.to_owned(),
            parameters: h.parameters.clone(),
            strict: false,
        })
        .collect()
}

/// What the worker's executor saw (`getSideEffectCounters`).
#[derive(Default)]
struct Tally {
    commands: AtomicU32,
    writes: AtomicU32,
}

/// The worker's executor: only `allowed` names run; `plan__*` runs here with
/// the pipeline the stage belongs to (Node's `metadata.pipelineId`).
fn scoped_executor(
    inner: Option<ToolExecutor>,
    allowed: HashSet<String>,
    plan: Arc<Plan>,
    plan_ctx: ToolContext,
    tally: Arc<Tally>,
) -> ToolExecutor {
    Arc::new(move |name, args| {
        if !allowed.contains(name) {
            return None;
        }
        let tally = Arc::clone(&tally);
        let command = COMMAND_TOOLS.contains(&name);
        let write = FILE_CHANGE_TOOLS.contains(&name);
        let run = if let Some(bare) = name.strip_prefix("plan__") {
            let (plan, ctx, bare) = (Arc::clone(&plan), plan_ctx.clone(), bare.to_owned());
            let args = args.as_object().cloned().unwrap_or_default();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || octipus_tools::call(&*plan, &bare, &args, &ctx))
                    .await
                    .map_err(|e| e.to_string())?
                    .map(|v| match v {
                        Value::String(s) => s,
                        v => v.to_string(),
                    })
                    .map_err(|e| e.to_string())
            }) as std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        } else {
            inner.as_ref()?(name, args)?
        };
        Some(Box::pin(async move {
            let out = run.await;
            if out.is_ok() {
                if command {
                    tally.commands.fetch_add(1, Ordering::Relaxed);
                }
                if write {
                    tally.writes.fetch_add(1, Ordering::Relaxed);
                }
            }
            out
        }))
    })
}

// ── the stage worker ─────────────────────────────────────────────────────

/// The run's owner, session and workspace, as a stage worker needs them.
struct Owner {
    user: String,
    session: String,
    workspace: Option<String>,
    root_agent: String,
    title: String,
}

async fn owner(db: &PgPool, pipeline_id: &str) -> Result<Option<Owner>, sqlx::Error> {
    let row: Option<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT user_id::text, session_id::text, workspace_id::text, root_agent_id, title
           FROM pipelines WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_optional(db)
    .await?;
    Ok(
        row.map(|(user, session, workspace, root_agent, title)| Owner {
            user,
            session,
            workspace,
            root_agent,
            title,
        }),
    )
}

/// `resolveStageModel` through the role's topic, by the models of the run's
/// workspace first. Both walkers come here for every attempt.
/// Known issue #12: a provider in `excluded` (it refused this attempt) is
/// replaced by the topic's Backup binding; with no other backup the attempt
/// cannot run.
async fn stage_row(
    db: &PgPool,
    owner: &Owner,
    role: &str,
    topic: &str,
    excluded: &[String],
) -> Result<ModelConfigRow, String> {
    let registry = ModelRegistry::new(db.clone());
    let who = || Requester {
        user_id: Some(&owner.user),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace: owner.workspace.as_deref(),
        role: Some(role),
    };
    let primary = resolve_by_topic(&registry, &|_| false, who(), topic, false, true)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No model bound to topic '{topic}'"))?;
    if !excluded.contains(&primary.name) {
        return Ok(primary);
    }
    resolve_by_topic(&registry, &|_| false, who(), topic, true, false)
        .await
        .map_err(|e| e.to_string())?
        .filter(|b| !excluded.contains(&b.name))
        .ok_or_else(|| {
            format!(
                "Every provider bound to topic '{topic}' refused this attempt ({}).",
                excluded.join(", ")
            )
        })
}

/// Known issue #19: a stage worker's usage by token class and cost, from
/// the `cost_log` rows its usage sink wrote.
async fn worker_usage(
    db: &PgPool,
    agent: &str,
) -> Option<octipus_agent::pipeline_budget::TokenClasses> {
    let (input, cache_write, cache_read, output, cost): (i64, i64, i64, i64, f64) = sqlx::query_as(
        "SELECT COALESCE(SUM(input_tokens), 0)::bigint, COALESCE(SUM(cache_creation_tokens), 0)::bigint,
                COALESCE(SUM(cached_input_tokens), 0)::bigint, COALESCE(SUM(output_tokens), 0)::bigint,
                COALESCE(SUM(total_cost), 0)::float8
           FROM cost_log WHERE agent_id = $1",
    )
    .bind(agent)
    .fetch_one(db)
    .await
    .inspect_err(|err| tracing::warn!(%err, agent, "Stage usage unavailable"))
    .ok()?;
    Some(octipus_agent::pipeline_budget::TokenClasses {
        input,
        cache_write,
        cache_read,
        output,
        cost,
    })
}

fn failed(message: impl Into<String>) -> StageResult {
    StageResult::Failed {
        message: message.into(),
        tokens: 0,
        kind: FailureKind::Other,
    }
}

impl NativeEffects {
    #[allow(clippy::too_many_lines)] // one port of runStepNode's spawnWorker call
    async fn run_worker(&self, run: StageRun) -> StageResult {
        let Some(state) = self.state.upgrade() else {
            return failed("front shut down");
        };
        let Some(host) = state.agents.get() else {
            return failed("agent runtime not ready");
        };
        let db = &self.db;
        let o = match owner(db, &run.pipeline_id).await {
            Ok(Some(o)) => o,
            Ok(None) => return failed(format!("Pipeline {} not found.", run.pipeline_id)),
            Err(e) => return failed(e.to_string()),
        };
        let role = match role_row(db, &run.role).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return StageResult::Failed {
                    message: format!("Unknown role: {}", run.role),
                    tokens: 0,
                    kind: FailureKind::UnknownRole,
                };
            }
            Err(e) => return failed(e.to_string()),
        };
        let row = match stage_row(db, &o, &run.role, &role.topic, &run.excluded_providers).await {
            Ok(r) => r,
            Err(e) if run.excluded_providers.is_empty() => return failed(e),
            Err(e) => {
                return StageResult::Failed {
                    message: e,
                    tokens: 0,
                    kind: FailureKind::Refusal {
                        provider: run.excluded_providers.join(", "),
                    },
                };
            }
        };
        // Protected session content stays on local models, as for any agent.
        let row = match crate::routes::voice::speech::Speech::new(&state) {
            Ok(sp) => match crate::gateway::handlers::compaction::local_row_instead(
                &state,
                &sp,
                row,
                &o.session,
                true,
                Some(&o.user),
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return failed(e),
            },
            Err(e) => return failed(e.to_string()),
        };
        let settings = AgentSettings::read(&state).await;
        let caps = capabilities(&state, db).await;
        let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
        let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
        let registered: Vec<CatalogTool> =
            registered_root_tools(is_lite(&row, &settings), &modules)
                .into_iter()
                .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
                .collect();
        let spec = &run.spec;
        let role_tools = stage_tools(
            registered,
            &role.tool_ids,
            &spec.tool_ids,
            role.read_only || spec.read_only,
        );
        let plan = Arc::new(Plan::new(db.clone()));
        let mut specs: Vec<ToolSpec> = if spec.produces_plan || spec.stage.loop_over_plan {
            plan_specs(&plan)
        } else {
            Vec::new()
        };
        specs.extend(role_tools.iter().map(CatalogTool::spec));
        let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let gaps = toolset_gaps(spec, &names);
        if !gaps.is_empty() {
            let list = if names.is_empty() {
                "(none)".to_owned()
            } else {
                names.join(", ")
            };
            return failed(format!(
                "Role \"{}\" cannot honor this stage's contract: {}. Tools available: {list}. Either give the role the tool, widen the stage's toolIds, or drop the declaration.",
                run.role,
                gaps.join("; and ")
            ));
        }
        specs.extend(worker_global_tools(&caps).iter().map(CatalogTool::spec));
        if !spec.skill_ids.is_empty() {
            // ponytail: Node loads declared skills in full (`buildRequiredSkillsPrompt`);
            // not ported, the worker sees them through `get_skill`.
            tracing::warn!(pipeline_id = run.pipeline_id, stage = run.name, skills = ?spec.skill_ids, "Stage skills are not loaded in full natively");
        }
        // #32: snapshots and evidence look at the run's repository; without
        // one, at the folder the stage's tools start in.
        let repo =
            match crate::project_folder::of_pipeline(&state, &run.pipeline_id, Use::Stage).await {
                Ok(repo) => repo.map(|r| r.to_string_lossy().into_owned()),
                Err(why) => return failed(String::from(why)),
            };
        let root = match (run.cwd.clone(), repo) {
            (Some(cwd), _) => cwd,
            (None, Some(repo)) => repo,
            (None, None) => match crate::project_folder::turn_root(
                &state,
                db,
                &settings.root,
                &o.user,
                o.workspace.as_deref(),
                &o.session,
            )
            .await
            {
                Ok(root) => root.to_string_lossy().into_owned(),
                Err(e) => return failed(e),
            },
        };
        let system = match crate::workspace_project::instructions(db, &o.session).await {
            Ok(instructions) => role.system.clone() + &instructions,
            Err(e) => return failed(e),
        };
        let topic = role.topic.clone();
        let Ok(handle) = host
            .spawn(SpawnOptions {
                session_id: o.session.clone(),
                user_id: o.user.clone(),
                workspace_id: o.workspace.clone(),
                funding: Some("own".into()),
                topic: topic.clone(),
                model: row.model_id.clone(),
                role: run.role.clone(),
                model_name: Some(row.name.clone()),
                model_from_workspace: row.from_workspace,
                parent_agent_id: Some(o.root_agent.clone()),
                keep_chat_slot: run.keep_free_slots > 0,
                // Known issue #28: the pipeline, not the coordinator turn, owns it.
                pipeline_owned: true,
                origin: Some(octipus_agent::persistence::resolve_agent_origin(
                    Some(&o.root_agent),
                    "user",
                    Some("api"),
                    &octipus_agent::persistence::AmbientOrigin {
                        pipeline_id: Some(run.pipeline_id.clone()),
                        ..Default::default()
                    },
                )),
                ..SpawnOptions::default()
            })
            .await
        else {
            return StageResult::AtCapacity;
        };
        let id = handle.id();
        // #44: the lane stage's processes carry its lane labels.
        let _lane_env = run
            .item
            .as_ref()
            .zip(run.cwd.as_deref())
            .map(|((item, _), cwd)| {
                octipus_tools::shell::bind_lane_env(
                    &id,
                    octipus_agent::lane_teardown::lane_env(item, cwd),
                )
            });
        let _scope = crate::turn_tools::stage_scope(
            &id,
            &run.pipeline_id,
            run.item.as_ref().map(|(item, _)| item.as_str()),
            run.cwd.as_deref(),
            Some((&run.node_key, &run.attempt_id)),
        );
        let inner = crate::agent_host::tools(
            &state,
            crate::turn_tools::Turn {
                agent: crate::turn_tools::AgentRef::Fixed(id.clone()),
                user_id: o.user.clone(),
                session_id: o.session.clone(),
                workspace_id: o.workspace.clone(),
                role: run.role.clone(),
                root: false,
                topic: Some(topic.clone()),
                model_name: Some(row.name.clone()),
                funding: Some("own".into()),
                trigger: "user".into(),
                asked: crate::turn_tools::Asked::Nobody,
                companion_revision: None,
            },
        )
        .await;
        let plan_ctx = ToolContext {
            agent_id: id.clone(),
            user_id: o.user.clone(),
            session_id: o.session.clone(),
            role: run.role.clone(),
            workspace_id: o.workspace.clone(),
            pipeline_id: Some(run.pipeline_id.clone()),
            node_key: Some(run.node_key.clone()),
            funding: Some("own".into()),
            model_name: Some(row.name.clone()),
            ..ToolContext::default()
        };
        let tally = Arc::new(Tally::default());
        let executor = scoped_executor(
            inner,
            specs.iter().map(|s| s.name.clone()).collect(),
            plan,
            plan_ctx,
            Arc::clone(&tally),
        );
        let tools = octipus_agent::service::executed_tools(&specs, Some(&executor));
        let cap = run
            .max_tokens
            .and_then(|t| u64::try_from(t).ok())
            .unwrap_or(settings.token_budget);
        let config = LoopConfig {
            model: row.model_id.clone(),
            max_iterations: settings.max_iterations,
            context_window: usable_window(&row, settings.context_window),
            max_token_budget: role.max_tokens.map_or(cap, |m| m.min(cap)),
            tool_output_soft_cap: octipus_agent::DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_secs(2),
        };
        let usage = octipus_agent::service::UsageContext {
            hidden: false,
            user_id: o.user.clone(),
            session_id: o.session.clone(),
            agent_id: id.clone(),
            workspace_id: o.workspace.clone(),
            model_name: row.name.clone(),
            provider: row.provider.clone(),
        };
        let store = Arc::clone(&host.store);
        // #15: model calls this worker made; none = no agent turn ran.
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&calls);
        let tools_sink = octipus_agent::service::tool_sink(Arc::clone(&store), usage.clone());
        let mut agent = Agent::new(
            KeyedProvider::new(&state, row.clone(), Content::of_session(&o.session))
                .with_cli_turn(Some(executor.clone()), false)
                .with_cli_scope(Some(id.clone()), topic, run.role.clone()),
            config,
            system,
            tools,
        )
        .with_handle(Arc::clone(&handle))
        .with_tool_sink(tools_sink)
        .with_usage_sink(Arc::new(move |call| {
            counted.fetch_add(1, Ordering::Relaxed);
            let (store, usage) = (Arc::clone(&store), usage.clone());
            Box::pin(async move {
                if let Err(err) = store.log_usage(&usage, &call).await {
                    tracing::error!(%err, "Usage persistence failed");
                }
            })
        }));
        // `spawnWorker`'s message: the task, then what the previous stages handed on.
        let message = if run.stage_context.is_empty() {
            run.input.clone()
        } else {
            format!(
                "{}\n\n--- Context from previous steps ---\n{}",
                run.input, run.stage_context
            )
        };
        // Only the stage's own `readOnly` judges its changes
        // (`stageEvidenceFailure`); a read-only role just lost its writers
        // above. The presets' Testing stage is `qa` and writes tests.
        let watched = spec.read_only || spec.produces_artifacts;
        let before = if watched { snapshot(&root).await } else { None };
        // The server's own git reads only a repository in the owner's
        // folders. A lane's work tree is the server's.
        let by_git = spec.read_only || run.item.is_some() && spec.produces_artifacts;
        let no_git = if by_git && run.cwd.is_none() {
            match self.evidence_from(&run.pipeline_id, &root).await {
                Ok(()) => None,
                Err(ProjectError::Refused(why)) => {
                    tracing::warn!(
                        pipeline_id = run.pipeline_id,
                        stage = run.name,
                        "No evidence from git: {why}"
                    );
                    Some(why)
                }
                Err(ProjectError::Failed(why)) => {
                    handle.fail(&why);
                    return failed(why);
                }
            }
        } else {
            None
        };
        // #34/#37: a read-only stage is judged by git content, not mtimes.
        let git_before = if spec.read_only && no_git.is_none() {
            git_snap(&root).await
        } else {
            None
        };
        handle.start();
        // #57 `savePartial`: the streamed text so far goes onto the
        // attempt's checkpoint every 15 s and when the worker fails, so a
        // restart hands it back as INCOMPLETE output.
        let streamed = Arc::new(Mutex::new(String::new()));
        let listener = {
            let (streamed, me) = (Arc::clone(&streamed), id.clone());
            host.manager().on_event(Arc::new(move |e: &AgentEvent| {
                if e.agent_id == me
                    && e.kind == AgentEventKind::Thought
                    && e.data["type"] == "text_delta"
                    && let Some(delta) = e.data["delta"].as_str()
                {
                    lock(&streamed).push_str(delta);
                }
            }))
        };
        let save = |text: String| {
            let manager = self.manager.get().and_then(Weak::upgrade);
            let (pipeline, attempt) = (run.pipeline_id.clone(), run.attempt_id.clone());
            let item = run.item.as_ref().map(|(i, _)| i.clone());
            async move {
                if let (Some(m), false) = (manager, text.is_empty()) {
                    m.save_partial(&pipeline, &attempt, item.as_deref(), Some(&text))
                        .await;
                }
            }
        };
        let outcome = {
            let working = agent.run(&message);
            tokio::pin!(working);
            let mut progress = tokio::time::interval_at(
                tokio::time::Instant::now() + PARTIAL_EVERY,
                PARTIAL_EVERY,
            );
            loop {
                tokio::select! {
                    biased;
                    () = run.cancel.cancelled() => break Err(AgentError::Stopped),
                    r = &mut working => break r,
                    _ = progress.tick() => {
                        let text = lock(&streamed).clone();
                        save(text).await;
                    }
                }
            }
        };
        host.manager().off_event(listener);
        if outcome.is_err() {
            let text = lock(&streamed).clone();
            save(text).await;
        }
        let tokens = i64::try_from(handle.billable_tokens()).unwrap_or(i64::MAX);
        let raw = match outcome {
            // Answered after its tools kept failing: the stage did not happen.
            Ok(out) if out.end == octipus_agent::RunEnd::GaveUp => {
                handle.complete(&out.text);
                return StageResult::Failed {
                    message: format!(
                        "The stage gave up after repeated tool failures: {}",
                        octipus_agent::text::js_slice(out.text.trim(), 0, 500)
                    ),
                    tokens,
                    kind: FailureKind::Other,
                };
            }
            Ok(out) => {
                handle.complete(&out.text);
                out.text
            }
            Err(AgentError::Stopped) => {
                handle.stop("pipeline_stop");
                return StageResult::Failed {
                    message: "Pipeline stopped".into(),
                    tokens,
                    kind: FailureKind::Other,
                };
            }
            Err(e) => {
                handle.fail(&e.to_string());
                // Known issues #12/#26/#36: refusals, logins and outages are
                // not the item's failure.
                return StageResult::Failed {
                    kind: octipus_agent::pipeline_walk::classify_failure(&e.to_string(), &row.name),
                    message: e.to_string(),
                    tokens,
                };
            }
        };
        let after = if watched { snapshot(&root).await } else { None };
        let touched = count_changed_files(before.as_ref(), after.as_ref(), false);
        let git_after = if git_before.is_some() {
            git_snap(&root).await
        } else {
            None
        };
        let (read_only_touched, changed_list) = if git_after.is_some() {
            (
                count_changed_files(git_before.as_ref(), git_after.as_ref(), false),
                changed_paths(git_before.as_ref(), git_after.as_ref()),
            )
        } else {
            (touched, changed_paths(before.as_ref(), after.as_ref()))
        };
        let counters = StageCounters {
            commands_run: tally.commands.load(Ordering::Relaxed),
            workspace_observed: before.is_some() && after.is_some(),
            model_calls: Some(calls.load(Ordering::Relaxed)),
            usage: worker_usage(db, &id).await,
            ..StageCounters::default()
        };
        // `assertStageEvidence`'s read-only and file-change rules.
        if spec.read_only && read_only_touched.is_some_and(|n| n > 0) {
            let shown: Vec<&str> = changed_list.iter().take(10).map(String::as_str).collect();
            return StageResult::Failed {
                message: format!(
                    "changed {} file(s) in a read-only stage ({}) — it was asked to inspect and report, and a validator that edits what it is validating has invalidated its own verdict",
                    read_only_touched.unwrap_or_default(),
                    shown.join(", ")
                ),
                tokens,
                kind: FailureKind::ReadOnly { report: raw },
            };
        }
        // Known issue #4: a commit on the branch that names the item (an
        // earlier attempt's, or this one's) is evidence of done work.
        let committed = match (&run.item, spec.produces_artifacts && touched == Some(0)) {
            (Some((item, _)), true) if no_git.is_none() => {
                let (root, item) = (root.clone(), item.clone());
                tokio::task::spawn_blocking(move || item_commit(&root, &item))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        if spec.produces_artifacts
            && !run.verification_only
            && touched == Some(0)
            && tally.writes.load(Ordering::Relaxed) == 0
            && committed.is_none()
        {
            return StageResult::ContractFailure {
                message: format!(
                    "Stage \"{}\" did not do what it declared: changed 0 files ({} commands; workspace unchanged on disk). Reporting it complete would claim work that did not happen.{}",
                    run.name,
                    counters.commands_run,
                    no_git
                        .as_ref()
                        .map(|why| format!(" Commits were not looked at: {why}."))
                        .unwrap_or_default()
                ),
                tokens,
            };
        }
        StageResult::Reply {
            output: strip_pipeline_control_blocks(&raw),
            raw,
            tokens,
            counters,
        }
    }

    async fn ask_inner(&self, pipeline_id: &str, ask: Ask) -> Result<Answer, String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        let db = &self.db;
        let o = owner(db, pipeline_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Pipeline {pipeline_id} not found."))?;
        let items = match &ask {
            Ask::Plan { .. } => get_plan_items(db, pipeline_id)
                .await
                .map_err(|e| e.to_string())?,
            _ => Vec::new(),
        };
        let (node, summary, question, options, kind) = render(&o.title, ask, &items);
        let timeout = lock(&self.timeouts)
            .get(pipeline_id)
            .copied()
            .unwrap_or(DEFAULT_APPROVAL_TIMEOUT);
        let cancel = self
            .manager
            .get()
            .and_then(Weak::upgrade)
            .and_then(|m| m.cancellation(pipeline_id))
            .unwrap_or_default();
        let seen: HashSet<String> = state
            .approvals
            .pending(Some(&o.user))
            .into_iter()
            .map(|p| p.id)
            .collect();
        // Known issue #9: a walker that withdraws the question drops this
        // future; the prompt is then expired instead of left waiting.
        let asked = cancel.child_token();
        let _withdrawn = asked.clone().drop_guard();
        let asking = {
            let (state, cancel) = (Arc::clone(&state), asked.clone());
            let (user, session, agent) = (o.user.clone(), o.session.clone(), o.root_agent.clone());
            let (summary, question) = (summary.clone(), question.clone());
            tokio::spawn(async move {
                let request = crate::approvals::Ask {
                    user: &user,
                    session: &session,
                    agent: &agent,
                    summary: &summary,
                    question: &question,
                    options,
                    kind,
                };
                state.approvals.ask(&state, request, timeout, cancel).await
            })
        };
        // ponytail: the approval manager takes no `onCreated` hook, so the new
        // prompt is found in its live set; add the hook when another caller needs it.
        let mut published = None;
        for _ in 0..500 {
            if asking.is_finished() {
                break;
            }
            if let Some(p) = state
                .approvals
                .pending(Some(&o.user))
                .into_iter()
                .find(|p| p.session == o.session && !seen.contains(&p.id))
            {
                published = Some(p.id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if let Some(request_id) = &published
            && !publish(db, pipeline_id, request_id, &node, &question, &summary)
                .await
                .map_err(|e| e.to_string())?
        {
            cancel.cancel();
        }
        let answer = asking.await.map_err(|e| e.to_string())?;
        if let Some(request_id) = &published {
            unpublish(db, pipeline_id, request_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        let v = answer.map_err(|e| e.to_string())?;
        Ok(Answer {
            approved: v["approved"].as_bool().unwrap_or(false),
            response: v["response"].as_str().map(str::to_owned),
            reason: v["reason"].as_str().map(str::to_owned),
        })
    }
}

/// Where lane worktrees live: `~/.octipus/worktrees` (Node's location).
pub(crate) fn lanes_home() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from)
        .join(".octipus/worktrees")
}

async fn git_snap(root: &str) -> Option<WorkspaceSnapshot> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || git_snapshot(&root))
        .await
        .ok()
        .flatten()
}

async fn snapshot(root: &str) -> Option<WorkspaceSnapshot> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || snapshot_workspace(&root, SNAPSHOT_MAX_FILES))
        .await
        .ok()
        .flatten()
}

/// The approval prompt for each question (Node's call sites of
/// `requestPipelineApproval`): node, summary, question, buttons and kind.
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)] // the question is consumed into text; one arm per prompt
pub(crate) fn render(
    title: &str,
    ask: Ask,
    items: &[octipus_agent::pipeline_walk::PlanItem],
) -> (String, String, String, Option<Vec<String>>, &'static str) {
    let opts = |o: &[&str]| Some(o.iter().map(|s| (*s).to_owned()).collect());
    match ask {
        Ask::Step { node, summary } => (
            node.clone(),
            format!("Pipeline \"{title}\" — {summary}"),
            format!("Proceed with next stage: \"{node}\"?"),
            opts(&["Approve", "Skip", "Stop Pipeline"]),
            "gate",
        ),
        Ask::Plan { node, .. } => {
            let list: Vec<String> = items
                .iter()
                .enumerate()
                .map(|(n, i)| {
                    let detail = i
                        .detail
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .map(|d| format!(" — {d}"))
                        .unwrap_or_default();
                    let acceptance = if i.acceptance.is_empty() {
                        String::new()
                    } else {
                        format!("\n   Acceptance: {}", i.acceptance.join("; "))
                    };
                    format!("{}. {}{detail}{acceptance}", n + 1, i.title)
                })
                .collect();
            let plural = if items.len() == 1 { "" } else { "s" };
            (
                node,
                format!(
                    "Pipeline \"{title}\" — plan ({} item{plural}):\n\n{}\n\nYou can edit, reorder, or remove items on the pipeline page before approving, and the plan stays editable while the pipeline runs.",
                    items.len(),
                    list.join("\n")
                ),
                "Run the plan?".into(),
                opts(&["Approve", "Stop Pipeline"]),
                "gate",
            )
        }
        Ask::Human {
            node,
            title,
            question,
            options,
            ..
        }
        | Ask::Decision {
            node,
            title,
            question,
            options,
        } => (node, title, question, options, "question"),
        Ask::Profile {
            node,
            summary,
            question,
        } => (node, summary, question, opts(&["Approve", "Deny"]), "gate"),
        Ask::Budget {
            node,
            summary,
            question,
        } => (node, summary, question, opts(&["Approve", "Pause"]), "gate"),
        // `reviewPipeline`'s `action_recovery` / `replay_pipeline` request.
        Ask::Replay { node, summary, .. } => (
            node,
            format!("Pipeline \"{title}\" — Review pipeline replay"),
            summary,
            opts(&["Approve", "Deny"]),
            "gate",
        ),
        Ask::QaEscalation {
            node,
            attempts,
            verdict,
            best_attempt,
        } => {
            let best = if best_attempt.is_empty() {
                String::new()
            } else {
                format!("\n\n{best_attempt}")
            };
            (
                node,
                format!(
                    "QA validation failed after {attempts} attempts.\n\nRemaining issues:\n{}\n\nFeedback: {}{best}",
                    verdict.issues.join("\n"),
                    verdict.feedback
                ),
                "Continue pipeline despite QA failures, rework with these findings, or abort?"
                    .into(),
                opts(&[
                    "Continue Anyway",
                    octipus_agent::pipeline_walk::QA_REWORK,
                    "Abort Pipeline",
                ]),
                "gate",
            )
        }
    }
}

/// `pipelineRepository.publishApproval`: `false` when the run already ended.
async fn publish(
    db: &PgPool,
    pipeline_id: &str,
    request_id: &str,
    node: &str,
    question: &str,
    summary: &str,
) -> Result<bool, sqlx::Error> {
    let pending = json!({ "kind": "conversation", "requestId": request_id, "workerRequestId": null,
        "stage": node, "nodeKey": node_key(db, pipeline_id, node).await?, "attemptId": "", "fingerprint": null,
        "hostServices": false, "itemId": null, "item": null, "toolId": null, "action": null,
        "toolName": null, "subject": question, "reason": summary });
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        "UPDATE pipelines SET status = 'awaiting_approval', summary = $2, updated_at = now(),
            metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{pendingApproval}', $3::jsonb)
          WHERE id = $1::uuid AND status NOT IN ('stopped', 'completed', 'failed')",
    )
    .bind(pipeline_id)
    .bind(format!("Waiting for approval at \"{node}\"."))
    .bind(pending.to_string())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if updated {
        octipus_agent::work_plan::sync_work_plan(&mut tx, pipeline_id)
            .await
            .map_err(|e| match e {
                octipus_agent::work_plan::SyncError::Db(e) => e,
                octipus_agent::work_plan::SyncError::Invalid(m) => sqlx::Error::Protocol(m),
            })?;
    }
    tx.commit().await?;
    Ok(updated)
}

async fn node_key(
    db: &PgPool,
    pipeline_id: &str,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT node_key FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND name = $2
          ORDER BY ordinal LIMIT 1",
    )
    .bind(pipeline_id)
    .bind(name)
    .fetch_optional(db)
    .await
}

/// `requestPipelineApprovalNow`'s `finally`: the answered question leaves
/// the run, which goes back to `running` if it was waiting.
async fn unpublish(db: &PgPool, pipeline_id: &str, request_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE pipelines SET metadata = metadata - 'pendingApproval', updated_at = now(),
            status = CASE WHEN status = 'awaiting_approval' THEN 'running'::pipeline_status ELSE status END
          WHERE id = $1::uuid AND metadata->'pendingApproval'->>'requestId' = $2",
    )
    .bind(pipeline_id)
    .bind(request_id)
    .execute(db)
    .await?;
    Ok(())
}

impl NativeEffects {
    /// Known issue #57: the stage's command tools (`shell__run` and
    /// friends), under the same policy as the stage worker's calls.
    async fn command_tools(&self, pipeline_id: &str, role: &str) -> Result<ToolExecutor, String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        let o = owner(&self.db, pipeline_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Pipeline {pipeline_id} not found."))?;
        crate::agent_host::tools(
            &state,
            crate::turn_tools::Turn {
                agent: crate::turn_tools::AgentRef::Fixed(o.root_agent),
                user_id: o.user,
                session_id: o.session,
                workspace_id: o.workspace,
                role: role.to_owned(),
                root: false,
                topic: None,
                model_name: None,
                funding: Some("own".into()),
                trigger: "user".into(),
                asked: crate::turn_tools::Asked::Nobody,
                companion_revision: None,
            },
        )
        .await
        .ok_or_else(|| "no tool runtime for this stage".to_owned())
    }

    /// A QA stage's `verifyCommand` through `shell__run`, in `run.cwd` (the
    /// run branch, for a post-merge gate) or the stage's folder.
    async fn run_verify(&self, run: &VerifyRun) -> Result<String, String> {
        let exec = self.command_tools(&run.pipeline_id, &run.role).await?;
        // The template's command (not the model's) may use shell features.
        let mut args = json!({ "command": run.command, "useShell": true });
        if let Some(cwd) = &run.cwd {
            args["cwd"] = json!(cwd);
        }
        let call =
            exec("shell__run", args).ok_or("the shell tool is not available to this stage")?;
        call.await
    }
}

impl PipelineEffects for NativeEffects {
    async fn run_stage(&self, run: StageRun) -> StageResult {
        Box::pin(self.run_worker(run)).await
    }

    /// Known issue #57: overnight, budget, completion and failure notices
    /// land in the owner's notifications.
    async fn notify(&self, notice: Notice) {
        if let Err(err) = sqlx::query(
            "INSERT INTO notifications (user_id, type, title, body, metadata)
             VALUES ($1::uuid, $2, $3, $4, $5::jsonb)",
        )
        .bind(&notice.user_id)
        .bind(notice.kind)
        .bind(&notice.title)
        .bind(&notice.body)
        .bind(json!({ "pipelineId": notice.pipeline_id }).to_string())
        .execute(&self.db)
        .await
        {
            tracing::warn!(%err, pipeline_id = notice.pipeline_id, "Pipeline notice not delivered");
        }
    }

    async fn verify_command(&self, run: VerifyRun) -> String {
        if !run.tool_ids.iter().any(|t| t == "shell") {
            return verify_without_shell(&run.command);
        }
        match self.run_verify(&run).await {
            Ok(out) => render_verify(&run.command, &out),
            Err(e) => format!(
                "VERIFY COMMAND (from the pipeline): `{}`\nENVIRONMENT BLOCKED: Could not be run: {e}.",
                run.command
            ),
        }
    }

    async fn evidence_hooks_configured(&self) -> bool {
        self.hooks_setting()
            .await
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|h| !h.is_empty())
    }

    async fn run_evidence_hooks(&self, req: EvidenceRequest) -> EvidenceRun {
        self.evidence(&req).await
    }

    /// `applyDecisionQaVerdict`: the decision model bound to the
    /// `decision` topic reads the passing report.
    async fn qa_decision(&self, report: String) -> Option<f64> {
        let state = self.state.upgrade()?;
        let host = crate::install_host::InstallHost::load(&state).await.ok()?;
        let mut questions = Map::new();
        questions.insert(
            "passed".into(),
            json!({
                "type": "noul",
                "instructions": "The audit report concludes that the audited work passes: no blocking issue remains.",
                "criteria": {
                    "true": "the report approves the work, at most with minor notes",
                    "false": "the report names blocking issues, fails the work, or asks for changes",
                },
            }),
        );
        let answers = host
            .decide(
                QA_SITE,
                // The site itself never leaves the machine.
                &Content::of_level(None),
                json!({ "report": report }),
                questions,
            )
            .await?;
        let answer = answers.get("passed")?;
        (answer["type"] == "noul").then(|| answer["p"].as_f64())?
    }

    /// `rootAgent.emit({ type: 'pipeline_event' })`: `pipeline.event` on
    /// the gateway for the owner's session.
    fn pipeline_event(&self, user_id: &str, session_id: &str, data: Value) {
        use octipus_agent::root_turn::{TurnEvent, TurnEventKind, turn_event_to_gateway};
        if let Some(state) = self.state.upgrade()
            && let Some(gw) = state.gateway()
        {
            gw.hub().publish_event(turn_event_to_gateway(&TurnEvent {
                kind: TurnEventKind::PipelineEvent,
                session_id: session_id.to_owned(),
                user_id: user_id.to_owned(),
                data,
            }));
        }
    }

    async fn ask(&self, pipeline_id: &str, ask: Ask) -> Answer {
        match self.ask_inner(pipeline_id, ask).await {
            Ok(a) => a,
            Err(reason) => {
                tracing::error!(%reason, pipeline_id, "Pipeline approval failed");
                Answer {
                    approved: false,
                    response: None,
                    reason: Some(reason),
                }
            }
        }
    }

    /// #32: lanes run in worktrees of the run's own repository, validated
    /// on every round; without a usable one the loop stays serial (logged).
    /// When the check itself fails, the run stops: its items may have work
    /// in their worktrees.
    async fn lanes_for(
        &self,
        pipeline_id: &str,
    ) -> Result<Option<octipus_agent::pipeline_lanes::GitLanes>, String> {
        use octipus_agent::pipeline_lanes as lanes;
        match self.repository(pipeline_id, Use::Lanes).await {
            Ok(Some(repo)) => Ok(Some(lanes::lanes_for(repo, &lanes_home(), pipeline_id))),
            Ok(None) => {
                tracing::warn!(
                    pipeline_id,
                    "{}: none is set; items run one at a time",
                    lanes::NEEDS_REPOSITORY
                );
                Ok(None)
            }
            Err(ProjectError::Refused(why)) => {
                tracing::warn!(pipeline_id, "{why}; items run one at a time");
                Ok(None)
            }
            Err(ProjectError::Failed(why)) => Err(why),
        }
    }

    /// The run's own repository when no lane worktree is given (#32, #39).
    async fn workspace_head_for(&self, pipeline_id: &str, cwd: Option<&str>) -> Option<String> {
        if let Some(cwd) = cwd {
            return self.workspace_head(Some(cwd)).await;
        }
        let found = async {
            let Some(repo) = self.repository(pipeline_id, Use::Stage).await? else {
                return Ok(None);
            };
            let repo = repo.to_string_lossy().into_owned();
            self.evidence_from(pipeline_id, &repo).await?;
            Ok(Some(repo))
        };
        match found.await {
            Ok(repo) => self.workspace_head(Some(&repo?)).await,
            Err(ProjectError::Refused(why)) => {
                tracing::warn!(
                    pipeline_id,
                    "The attempt is recorded without a commit: {why}"
                );
                None
            }
            Err(ProjectError::Failed(why)) => {
                tracing::error!(
                    pipeline_id,
                    "The attempt is recorded without a commit: {why}"
                );
                None
            }
        }
    }

    /// `workspaceHead` for a lane's worktree; the run's own workspace is not
    /// known to this call.
    async fn workspace_head(&self, cwd: Option<&str>) -> Option<String> {
        let cwd = cwd?;
        // The run's agents write this checkout.
        let git = crate::routes::sessions::files::git;
        let (_, head) = git(cwd, &["rev-parse", "--short", "HEAD"]).await;
        let head = String::from_utf8_lossy(&head).trim().to_owned();
        if head.is_empty() {
            return None;
        }
        let (ok, status) = git(cwd, &["status", "--porcelain", "--untracked-files=no"]).await;
        Some(if ok && !status.trim_ascii().is_empty() {
            format!("{head} plus uncommitted changes")
        } else {
            head
        })
    }

    // ponytail: needs a cwd like workspace_head, so only lanes measure late
    // changes; pass the serial run's workspace root when serial needs #50.
    async fn changed_lines(
        &self,
        _stage: &str,
        cwd: Option<&str>,
        since: Option<&str>,
    ) -> Option<u64> {
        let since = since?.split_whitespace().next()?;
        let args = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--shortstat",
            since,
        ];
        let (ok, out) = crate::routes::sessions::files::git(cwd?, &args).await;
        if !ok {
            return None;
        }
        // " 3 files changed, 120 insertions(+), 8 deletions(-)"
        Some(
            String::from_utf8_lossy(&out)
                .split(',')
                .filter(|part| part.contains("insertion") || part.contains("deletion"))
                .filter_map(|part| part.split_whitespace().next()?.parse::<u64>().ok())
                .sum(),
        )
    }

    async fn stage_model(&self, run: &StageRun) -> Map<String, Value> {
        let mut out = Map::new();
        let Ok(Some(o)) = owner(&self.db, &run.pipeline_id).await else {
            return out;
        };
        let Ok(Some(role)) = role_row(&self.db, &run.role).await else {
            return out;
        };
        if let Ok(row) = stage_row(
            &self.db,
            &o,
            &run.role,
            &role.topic,
            &run.excluded_providers,
        )
        .await
        {
            out.insert("model".into(), json!(row.model_id));
            out.insert("modelName".into(), json!(row.name));
            out.insert("provider".into(), json!(row.provider));
        }
        out
    }

    async fn pipeline_autonomy(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
        context: &Value,
    ) -> Result<Option<AutonomyEnvironment>, String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        crate::routes::sessions::pipeline_autonomy(&state, user_id, workspace_id, context).await
    }
}

/// qa-decision.ts `QA_SITE`.
const QA_SITE: crate::install_host::decision::Site = crate::install_host::decision::Site {
    id: "pipeline.qa-verdict",
    sensitivity: crate::install_host::decision::Sensitivity::Secret,
    min_confidence: 0.8,
};

/// The combined output of a `shell__run` result, its last 4,000 characters.
fn shell_output(v: &Value) -> String {
    let text = format!(
        "{}{}",
        v["stdout"].as_str().unwrap_or_default(),
        v["stderr"].as_str().unwrap_or_default()
    );
    let chars = text.chars().count();
    text.chars()
        .skip(chars.saturating_sub(4000))
        .collect::<String>()
        .trim()
        .to_owned()
}

/// How a `shell__run` result ended, `None` for exit 0 within its time.
fn shell_failure(v: &Value, timeout_ms: Option<u64>) -> Option<String> {
    if v["timedOut"] == true {
        return Some(timeout_ms.map_or_else(
            || "timed out".to_owned(),
            |t| format!("timed out after {t}ms"),
        ));
    }
    match v["exitCode"].as_i64() {
        Some(0) => None,
        Some(code) => Some(format!("exited {code}")),
        None => Some(match v["signal"].as_str() {
            Some(sig) => format!("was killed by {sig}"),
            None => "was killed".to_owned(),
        }),
    }
}

/// `runStageVerifyCommand`'s ground truth from a `shell__run` result.
fn render_verify(command: &str, raw: &str) -> String {
    let v: Value =
        serde_json::from_str(raw).unwrap_or_else(|_| json!({ "stdout": raw, "exitCode": 0 }));
    let output = shell_output(&v);
    let output = if output.is_empty() {
        String::new()
    } else {
        format!("\n{output}")
    };
    match shell_failure(&v, None) {
        None => format!(
            "VERIFY COMMAND (run by the pipeline, not by you): `{command}`\nRESULT: exit 0.{output}\n\nThat is the ground truth for this stage. You do not need to run it again — judge whether it is SUFFICIENT evidence for the work claimed."
        ),
        Some(how) => format!(
            "VERIFY COMMAND (run by the pipeline, not by you): `{command}`\nRESULT: FAILED.\nThe command {how}.{output}\n\nThat is the ground truth for this stage. Do not re-run it to check; explain it."
        ),
    }
}

/// One configured `agent.evidenceHooks` entry, validated.
#[derive(Debug, Clone)]
struct Hook {
    name: String,
    command: String,
    root: String,
    timeout_ms: u64,
}

/// `realPath`.
fn real_path(path: &str) -> Option<std::path::PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// `resolve(path)`: lexical, `.` and `..` folded.
fn lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Hooks to run (with their folder) and refused hooks (with why).
type Placement = (Vec<(Hook, std::path::PathBuf)>, Vec<(Hook, String)>);

/// `placeEvidenceHooks`: the hooks to run (with the folder each runs in)
/// and the refused ones (with why) for a stage whose commands run in `root`.
fn place_hooks(
    hooks: &[Hook],
    root: &std::path::Path,
    pins: &HashMap<String, Option<std::path::PathBuf>>,
) -> Placement {
    let (mut apply, mut refused) = (Vec::new(), Vec::new());
    let stage_lex = lexical(root);
    let stage_real = std::fs::canonicalize(root).unwrap_or_else(|_| stage_lex.clone());
    let shown = root.display();
    for hook in hooks {
        let hook_lex = lexical(std::path::Path::new(&hook.root));
        let pinned = pins
            .get(&hook.root)
            .cloned()
            .unwrap_or_else(|| real_path(&hook.root));
        let now = real_path(&hook.root);
        let belongs = hook_lex.starts_with(&stage_lex)
            || pinned.as_ref().is_some_and(|p| p.starts_with(&stage_real));
        if !belongs {
            let above = stage_lex.starts_with(&hook_lex)
                || pinned.as_ref().is_some_and(|p| stage_real.starts_with(p));
            if above {
                refused.push((hook.clone(), format!(
                    "its root {} contains the folder this stage runs commands in ({shown}) but lies outside it. A hook runs in its root, and a stage may only run commands in its own folder or below, so it was not run. Set the hook's root to {shown} or to a folder inside it.",
                    hook.root
                )));
            }
            continue;
        }
        if let Some(pin) = &pinned
            && now.as_ref() != Some(pin)
        {
            let at = now.as_ref().map_or_else(
                || "no longer exists".to_owned(),
                |n| format!("resolves to {}", n.display()),
            );
            refused.push((
                hook.clone(),
                format!(
                    "its root {} {at} but resolved to {} when the run started, so it was not run.",
                    hook.root,
                    pin.display()
                ),
            ));
            continue;
        }
        let refusal = match &now {
            None => Some(format!("its root {} does not exist", hook.root)),
            Some(n) if !n.is_dir() => Some(format!("its root {} is not a directory", hook.root)),
            Some(n) if !n.starts_with(&stage_real) => Some(format!(
                "its root {} resolves to {}, outside the folder this stage runs commands in ({})",
                hook.root,
                n.display(),
                stage_real.display()
            )),
            Some(_) => None,
        };
        match (refusal, now) {
            (Some(r), _) => refused.push((hook.clone(), format!("{r}, so it was not run."))),
            (None, Some(n)) => apply.push((hook.clone(), n)),
            (None, None) => {}
        }
    }
    (apply, refused)
}

fn refused_hook(hook: &Hook, reason: String) -> EvidenceHookResult {
    EvidenceHookResult {
        name: hook.name.clone(),
        command: hook.command.clone(),
        root: Some(hook.root.clone()),
        refused: true,
        reason: Some(reason),
        ..EvidenceHookResult::default()
    }
}

impl NativeEffects {
    /// `getConfig().agent.evidenceHooks` as saved (unvalidated).
    async fn hooks_setting(&self) -> Option<Value> {
        let state = self.state.upgrade()?;
        let settings = state.native.as_ref()?.settings().current().await?;
        settings.service.get("agent.evidenceHooks").cloned()
    }

    /// The run's own repository, checked against its owner's folders.
    async fn repository(
        &self,
        pipeline_id: &str,
        purpose: Use,
    ) -> Result<Option<std::path::PathBuf>, ProjectError> {
        let state = self.server()?;
        crate::project_folder::of_pipeline(&state, pipeline_id, purpose).await
    }

    fn server(&self) -> Result<Arc<AppState>, ProjectError> {
        let stopping = || ProjectError::Failed("The server is stopping".to_owned());
        self.state.upgrade().ok_or_else(stopping)
    }

    /// Whether the server may read the repository around `folder`, where a
    /// run without a lane works ([`crate::project_folder::evidence_from`]).
    async fn evidence_from(&self, pipeline_id: &str, folder: &str) -> Result<(), ProjectError> {
        let state = self.server()?;
        crate::project_folder::evidence_from(&state, pipeline_id, folder).await
    }

    /// The folder a run's commands run in: its repository (#32), else the
    /// session's project folder, else the owner's workspace.
    ///
    /// # Errors
    /// The repository or project folder is refused or missing.
    async fn stage_root(&self, pipeline_id: &str) -> Result<Option<std::path::PathBuf>, String> {
        if let Some(repo) = self.repository(pipeline_id, Use::Stage).await? {
            return Ok(Some(repo));
        }
        let Some(state) = self.state.upgrade() else {
            return Ok(None);
        };
        let Ok(Some(o)) = owner(&self.db, pipeline_id).await else {
            return Ok(None);
        };
        let settings = AgentSettings::read(&state).await;
        crate::project_folder::turn_root(
            &state,
            &self.db,
            &settings.root,
            &o.user,
            o.workspace.as_deref(),
            &o.session,
        )
        .await
        .map(Some)
    }

    /// `runStageEvidence` + `runEvidenceHooks` (`agent.evidenceHooks`).
    // ponytail: no remote (SSH) refusal; [`Self::stage_root`] decides which
    // hooks apply.
    #[allow(clippy::too_many_lines)] // one pass: settings, folder, then each hook
    async fn evidence(&self, req: &EvidenceRequest) -> EvidenceRun {
        let raw = self.hooks_setting().await.unwrap_or_else(|| json!([]));
        let hooks: Vec<Hook> = match crate::host_schema::boot_schema("agent.evidenceHooks", &raw) {
            Some(Err(issues)) => {
                return EvidenceRun {
                    blocked: Some(format!(
                        "The agent.evidenceHooks setting is invalid: {}",
                        crate::host_schema::message(&issues)
                    )),
                    ..EvidenceRun::default()
                };
            }
            Some(Ok(v)) => v
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| Hook {
                    name: h["name"].as_str().unwrap_or_default().to_owned(),
                    command: h["command"].as_str().unwrap_or_default().to_owned(),
                    root: h["root"].as_str().unwrap_or_default().to_owned(),
                    timeout_ms: h["timeoutMs"].as_u64().unwrap_or(120_000),
                })
                .collect(),
            None => Vec::new(),
        };
        if hooks.is_empty() {
            return EvidenceRun::default();
        }
        let pins = lock(&self.pins)
            .entry(req.pipeline_id.clone())
            .or_insert_with(|| {
                hooks
                    .iter()
                    .map(|h| (h.root.clone(), real_path(&h.root)))
                    .collect()
            })
            .clone();
        let root = match self.stage_root(&req.pipeline_id).await {
            Ok(root) => root,
            Err(why) => {
                return EvidenceRun {
                    blocked: Some(why),
                    ..EvidenceRun::default()
                };
            }
        };
        let Some(root) = root else {
            return EvidenceRun {
                unmatched: Some(format!(
                    "{} evidence hook(s) are configured, but this run has no project folder to match them against; no hook ran.",
                    hooks.len()
                )),
                ..EvidenceRun::default()
            };
        };
        let (apply, refused) = place_hooks(&hooks, &root, &pins);
        let mut results: Vec<EvidenceHookResult> = refused
            .iter()
            .map(|(h, why)| refused_hook(h, why.clone()))
            .collect();
        if apply.is_empty() && results.is_empty() {
            let unmatched = format!(
                "{} evidence hook(s) are configured, but none has its root at or inside {}, the folder this run's commands run in; no hook ran.",
                hooks.len(),
                root.display()
            );
            tracing::warn!(pipeline_id = req.pipeline_id, "{unmatched}");
            return EvidenceRun {
                unmatched: Some(unmatched),
                ..EvidenceRun::default()
            };
        }
        let exec = self.command_tools(&req.pipeline_id, &req.role).await;
        let budget: Duration = apply
            .iter()
            .map(|(h, _)| {
                // A build may first wait for others to finish (#92).
                let wait = if octipus_tools::heavy::is_heavy(&h.command) {
                    octipus_tools::heavy::WAIT
                } else {
                    Duration::ZERO
                };
                Duration::from_millis(h.timeout_ms) + HOOK_OVERHEAD + wait
            })
            .sum();
        let deadline = tokio::time::Instant::now() + budget;
        for (hook, run_in) in apply {
            let exec = match &exec {
                Ok(exec) => exec,
                Err(e) => {
                    results.push(refused_hook(&hook, format!("could not be run: {e}")));
                    continue;
                }
            };
            if let Some(shape) = octipus_tools::scorers::command_scorer_shape_error(&hook.command) {
                let why = format!(
                    "evidence hook \"{}\" is misconfigured: its command {shape}",
                    hook.name
                );
                results.push(refused_hook(&hook, why));
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                results.push(refused_hook(
                    &hook,
                    "not run: the evidence hooks of this visit ran out of time together".into(),
                ));
                continue;
            }
            results.push(run_hook(exec, &hook, &run_in).await);
        }
        EvidenceRun {
            results,
            ..EvidenceRun::default()
        }
    }
}

/// `runEvidenceHook`: one hook as an argv through `shell__run` in `run_in`.
async fn run_hook(
    exec: &ToolExecutor,
    hook: &Hook,
    run_in: &std::path::Path,
) -> EvidenceHookResult {
    let started = std::time::Instant::now();
    let args = json!({ "command": hook.command, "cwd": run_in.to_string_lossy(), "timeout": hook.timeout_ms });
    let outcome = match exec("shell__run", args) {
        Some(call) => call.await,
        None => Err("the shell tool is not available to this stage".to_owned()),
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let raw = match outcome {
        Ok(raw) => raw,
        Err(e) => {
            let mut r = refused_hook(hook, format!("could not be run: {e}"));
            r.duration_ms = duration_ms;
            return r;
        }
    };
    let v: Value =
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "stdout": raw, "exitCode": 0 }));
    let failure = shell_failure(&v, Some(hook.timeout_ms));
    EvidenceHookResult {
        name: hook.name.clone(),
        command: hook.command.clone(),
        root: Some(hook.root.clone()),
        passed: failure.is_none(),
        exit_code: v["exitCode"].as_i64(),
        duration_ms,
        timed_out: v["timedOut"] == true,
        output_excerpt: shell_output(&v),
        refused: false,
        reason: failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, id: &str) -> CatalogTool {
        CatalogTool {
            name: name.into(),
            tool_id: Some(id.into()),
            ..CatalogTool::default()
        }
    }

    fn names(t: &[CatalogTool]) -> Vec<&str> {
        t.iter().map(|t| t.name.as_str()).collect()
    }

    /// What a run has stored is judged again by lanes, evidence hooks and the
    /// attempt ledger; a failed check stops lanes instead of going serial.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_repository_is_judged_where_it_is_used() {
        const ALICE: &str = "11111111-1111-4111-8111-111111111111";
        const RUN: &str = "cccccccc-0000-4000-8000-000000000001";
        let (_pg, db) = crate::routes::plugin_host::tests::start_pg_as("stored-repository").await;
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let git = |at: &std::path::Path, args: &[&str]| {
            std::fs::create_dir_all(at).unwrap();
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(at)
                .status();
            assert!(done.unwrap().success());
        };
        // `mono` starts above the allowed folder `mono/app`.
        for repo in ["mine", "mono", "outside"] {
            git(&base.join(repo), &["init", "-q"]);
            git(
                &base.join(repo),
                &["commit", "-q", "--allow-empty", "-m", "one"],
            );
        }
        std::fs::create_dir(base.join("mono/app")).unwrap();
        let hooks = json!([{"name": "t", "command": "true", "root": "/nonexistent-octipus-root"}]);
        let allowed = json!([base.join("mine"), base.join("mono/app")]);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{RUN}', '{ALICE}', 'api', 'a');
             INSERT INTO pipelines (id, root_agent_id, session_id, user_id, title, type, status)
               VALUES ('{RUN}', 'root', '{RUN}', '{ALICE}', 'Run', 'general', 'paused');
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('workspace.rootPath', '{}', 'string', 'test'),
               ('workspace.additionalPaths', '{allowed}', 'json', 'test'),
               ('agent.evidenceHooks', '{hooks}', 'json', 'test');",
            base.join("root").display()
        )))
        .execute(&db)
        .await
        .unwrap();
        let native = crate::pipeline::Native::new(db.clone(), octipus_core::config::Env::default());
        let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
        let manager = manager(&state, db.clone());
        let effects = manager.effects();
        let request = EvidenceRequest {
            pipeline_id: RUN.into(),
            node_key: "n1".into(),
            role: "general".into(),
            check_scope: "run:final".into(),
        };
        for (repo, lanes, hooks_run, head) in [
            ("outside", false, false, false),
            ("mono/app", false, true, false),
            ("mine", true, true, true),
        ] {
            sqlx::query("UPDATE pipelines SET metadata = jsonb_build_object('repoPath', $1::text)")
                .bind(base.join(repo).to_str())
                .execute(&db)
                .await
                .unwrap();
            assert_eq!(
                effects.lanes_for(RUN).await.unwrap().is_some(),
                lanes,
                "{repo}"
            );
            let blocked = effects.evidence(&request).await.blocked;
            assert_eq!(blocked.is_none(), hooks_run, "{repo}: {blocked:?}");
            if let Some(why) = blocked {
                assert!(why.contains("is outside the folders"), "{why}");
            }
            let found = effects.workspace_head_for(RUN, None).await;
            assert_eq!(found.is_some(), head, "{repo}: {found:?}");
        }
        sqlx::query("ALTER TABLE pipelines RENAME TO away")
            .execute(&db)
            .await
            .unwrap();
        assert!(effects.lanes_for(RUN).await.is_err());
    }

    #[test]
    fn stage_tools_never_exceed_role_and_declaration() {
        let all = || {
            vec![
                tool("filesystem__read_file", "filesystem"),
                tool("filesystem__write_file", "filesystem"),
                tool("shell__run", "shell"),
                tool("websearch__search", "websearch"),
            ]
        };
        let role = vec!["filesystem".to_owned(), "shell".to_owned()];
        // The role bounds: websearch is not the role's.
        assert_eq!(
            names(&stage_tools(all(), &role, &[], false)),
            [
                "filesystem__read_file",
                "filesystem__write_file",
                "shell__run"
            ]
        );
        // A group or a single handler narrows.
        assert_eq!(
            names(&stage_tools(
                all(),
                &role,
                &["filesystem__read_file".into()],
                false
            )),
            ["filesystem__read_file"]
        );
        // A declaration the role does not hold grants nothing (fail closed).
        assert!(stage_tools(all(), &role, &["websearch".into()], false).is_empty());
        // Read-only drops every file-changing handler.
        assert_eq!(
            names(&stage_tools(all(), &role, &[], true)),
            ["filesystem__read_file", "shell__run"]
        );
    }

    #[test]
    fn purpose_gaps_match_node() {
        let spec = StageSpec {
            produces_artifacts: true,
            runs_commands: true,
            ..StageSpec::default()
        };
        assert_eq!(
            toolset_gaps(&spec, &["filesystem__read_file".into()]).len(),
            2
        );
        assert!(toolset_gaps(&spec, &["shell__run".into()]).is_empty());
        assert_eq!(
            toolset_gaps(&spec, &["filesystem__write_file".into()]),
            ["declares runsCommands but holds no shell tool"]
        );
    }

    #[test]
    fn hooks_place_inside_the_stage_folder_issue57() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("proj");
        std::fs::create_dir_all(stage.join("app")).unwrap();
        let hook = |root: &std::path::Path| Hook {
            name: "t".into(),
            command: "true".into(),
            root: root.to_string_lossy().into_owned(),
            timeout_ms: 1000,
        };
        let inside = hook(&stage.join("app"));
        let above = hook(dir.path());
        let missing = hook(&stage.join("gone"));
        let elsewhere = hook(std::path::Path::new("/nonexistent-octipus-root"));
        let (apply, refused) = place_hooks(
            &[inside, above, missing, elsewhere],
            &stage,
            &HashMap::new(),
        );
        assert_eq!(apply.len(), 1);
        assert_eq!(
            apply[0].1,
            std::fs::canonicalize(stage.join("app")).unwrap()
        );
        let why: Vec<&str> = refused.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(why.len(), 2, "{why:?}");
        assert!(why[0].contains("lies outside it"), "{}", why[0]);
        assert!(
            why[1].ends_with("does not exist, so it was not run."),
            "{}",
            why[1]
        );
    }

    #[test]
    fn verify_results_render_as_node_ground_truth_issue57() {
        let ok = render_verify(
            "make",
            r#"{"stdout":"fine\n","stderr":"","exitCode":0,"timedOut":false}"#,
        );
        assert!(ok.contains("RESULT: exit 0.\nfine"), "{ok}");
        let red = render_verify(
            "make",
            r#"{"stdout":"","stderr":"boom","exitCode":2,"timedOut":false}"#,
        );
        assert!(
            red.contains("RESULT: FAILED.\nThe command exited 2.\nboom"),
            "{red}"
        );
        assert!(!red.contains("RESULT: exit 0"));
    }
}
