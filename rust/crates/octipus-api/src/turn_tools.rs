//! The native tool groups of an agent turn (a32da77c): Node's
//! `ToolExecutor` for a root or REST-worker loop of this process.
//!
//! [`executor`] builds the turn's groups from the install's settings at
//! turn start and runs a call `<group>__<name>` through
//! [`octipus_tools::middleware::dispatch`] (permissions, approvals, audit,
//! recovery journal, run log):
//!
//! - `git`, `github`, `browser` under `security.egressPolicy` (judged as
//!   their own tool), `imagegen` and `vision` with their downloads judged
//!   (path `fetch`), `shell` as `/api/tools` builds it (its own judge); with
//!   no active policy no judge is attached;
//! - `knowledge` with the install's embedding model (query and document
//!   prefixes), the file indexer, the visible repositories, the session's
//!   protection levels and the workspace;
//! - `tasks` (space turns through the front), `data` with `csv_query` on the
//!   embedded scratch database ([`AppState::with_scratch_dsn`]), and
//!   `filesystem`.
//!
//! A name no group here serves keeps answering that it is not available
//! ([`octipus_agent::service::executed_tools`]).
//!
//! Public for the crate's integration tests only.

use std::sync::{Arc, Mutex, PoisonError};

use octipus_agent::service::ToolExecutor;
use octipus_models::embed::{EmbedContext, NO_EMBEDDING_MODEL, embed};
use octipus_models::image_lane::bound_to;
use octipus_rag::EmbeddingModel;
use octipus_tools::egress_policy::{self, EgressPolicy};
use octipus_tools::format::model_text;
use octipus_tools::knowledge::{
    BatchEmbedding, FileIndexer, QueryEmbedding, RepoList, VisibleRepo,
};
use octipus_tools::mcp_client::{
    bridge,
    dispatch::{META_TOOLS, TurnAuthorization, meta_tools},
};
use octipus_tools::middleware::{Caller, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{
    Browser, BrowserConfig, Data, Filesystem, Git, Github, ImageGen, Knowledge, ToolContext,
    ToolError, ToolGroup, Vision, WebSearch, WebSearchConfig, WorkspaceConfig,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;
use crate::routes::tasks::tool::Tasks;

/// Whose agent runs the calls.
#[derive(Debug, Clone)]
pub enum AgentRef {
    /// A REST worker: its id is known when the loop is built.
    Fixed(String),
    /// The root agent of this session: registered only after its loop is
    /// built, so read at call time.
    RootOf(String),
}

/// The turn the tools run in (Node's `AgentContext`).
#[derive(Debug, Clone)]
pub struct Turn {
    pub agent: AgentRef,
    pub user_id: String,
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub role: String,
    pub root: bool,
    pub topic: Option<String>,
    pub model_name: Option<String>,
    pub funding: Option<String>,
    /// `AgentTrigger` (`user`, `remote`, …).
    pub trigger: String,
}

/// One call's selected execution environment.
struct Selected {
    policy: octipus_tools::middleware::EnvironmentPolicy,
    environment: octipus_tools::environment::ExecutionEnvironment,
    project_path: Option<String>,
}

/// The turn's groups and what a dispatch reads.
struct Tools {
    state: std::sync::Weak<AppState>,
    db: PgPool,
    rules: Rules,
    groups: Vec<Arc<dyn ToolGroup>>,
    turn: Turn,
    segment: Option<String>,
    email: bool,
}

/// One headless browser per process (Node's singleton), rebuilt when the
/// egress policy or the workspace root changes.
// ponytail: a replaced browser closes on its idle timer; key by user if
// browsers ever need to be per account.
type CachedBrowser = (String, Arc<Browser<InstallHost>>);
static BROWSER: Mutex<Option<CachedBrowser>> = Mutex::new(None);

fn browser(
    workspace: &WorkspaceConfig,
    policy: Option<&EgressPolicy>,
    host: &InstallHost,
    db: &PgPool,
) -> Arc<Browser<InstallHost>> {
    let key = format!(
        "{}\u{0}{}",
        workspace.root_path,
        policy
            .and_then(|p| serde_json::to_string(p).ok())
            .unwrap_or_default()
    );
    let mut cached = BROWSER.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((k, group)) = cached.as_ref()
        && *k == key
    {
        return Arc::clone(group);
    }
    let config = BrowserConfig {
        chromium: crate::routes::tool_registry::chromium_path(),
        args: Vec::new(),
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: workspace.clone(),
    };
    let group = Browser::new(config, host.clone());
    let group = match policy
        .and_then(|p| egress_policy::judge(p, "browser", "browser", Some(db.clone())))
    {
        Some(judge) => Arc::new(group.with_egress(judge)),
        None => Arc::new(group),
    };
    *cached = Some((key, Arc::clone(&group)));
    group
}

/// The embedding row's retrieval prefix (`metadata.embedPrefixes.<side>`).
fn prefix(row: Option<&octipus_models::image_lane::ModelRow>, side: &str) -> String {
    row.and_then(|r| r.metadata.get("embedPrefixes")?.get(side)?.as_str())
        .unwrap_or_default()
        .to_owned()
}

/// The `knowledge` group with the install's embedder, indexer and repos.
async fn knowledge(
    db: PgPool,
    host: &InstallHost,
    turn: &Turn,
    workspace: &WorkspaceConfig,
    protection_on: bool,
) -> Knowledge {
    let row = octipus_models::embed::EmbedHost::topic_row(host, "embedding").await;
    let bound = row.as_ref().is_some_and(|r| bound_to(r, "embedding"));
    let docs = crate::routes::voice::speech::octipus_root()
        .unwrap_or_default()
        .join("docs");
    // Node's `resolveModel`: the vectors come from the row whose prefixes and
    // model id the indexer stores, never a row re-resolved per call.
    let pinned = row.as_ref().map(|r| r.model_id.clone());
    let ctx = EmbedContext {
        model_config_name: row.as_ref().map(|r| r.name.clone()),
        user_id: Some(turn.user_id.clone()),
        session_id: Some(turn.session_id.clone()).filter(|s| !s.is_empty()),
        workspace_id: turn.workspace_id.clone(),
        ..EmbedContext::default()
    };
    let (query_prefix, document_prefix) = (
        prefix(row.as_ref(), "query"),
        prefix(row.as_ref(), "document"),
    );
    let (h, c, qp, m) = (
        host.clone(),
        ctx.clone(),
        query_prefix.clone(),
        pinned.clone(),
    );
    let query: Arc<QueryEmbedding> = Arc::new(move |q: String| {
        let (h, c, m, text) = (h.clone(), c.clone(), m.clone(), format!("{qp}{q}"));
        Box::pin(async move {
            let model = m.ok_or_else(|| NO_EMBEDDING_MODEL.to_owned())?;
            embed(&h, &[text], Some(&model), &c)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| "The embedding provider returned no vector".to_owned())
        })
    });
    let (h, c, doc, m) = (host.clone(), ctx, document_prefix.clone(), pinned);
    let batch: Arc<BatchEmbedding> = Arc::new(move |texts: Vec<String>| {
        let (h, c, m) = (h.clone(), c.clone(), m.clone());
        let texts: Vec<String> = texts.iter().map(|t| format!("{doc}{t}")).collect();
        Box::pin(async move {
            let run = match &m {
                Some(model) => embed(&h, &texts, Some(model), &c).await,
                None => Err(NO_EMBEDDING_MODEL.to_owned()),
            };
            match run {
                Ok(v) => v.into_iter().map(Ok).collect(),
                Err(e) => texts.iter().map(|_| Err(e.clone())).collect(),
            }
        })
    });
    let paths = crate::repo_graph::WorkspacePaths {
        root: workspace.root_path.clone(),
        additional: workspace.additional_paths.clone(),
    };
    let repo_db = db.clone();
    let repos: Arc<RepoList> = Arc::new(move |user: String, ws: Option<String>| {
        let (db, paths) = (repo_db.clone(), paths.clone());
        Box::pin(async move {
            let graph = crate::repo_graph::load_repo_graph(&db, &paths, &user, ws.as_deref())
                .await
                .map_err(|e| format!("{e:?}"))?;
            Ok(graph
                .repos
                .into_iter()
                .map(|r| VisibleRepo {
                    id: r.id,
                    name: r.name,
                    root_path: r.root_path,
                })
                .collect())
        })
    });
    // ponytail: no relevance filter (`decide` is not native); a missing
    // decision model leaves the hits unfiltered in Node too.
    Knowledge::new(db.clone(), docs, bound)
        .with_query_embedding(query)
        .with_indexer(FileIndexer {
            model: EmbeddingModel {
                model_id: row.map_or_else(|| "unknown".to_owned(), |r| r.model_id),
                document_prefix,
                query_prefix,
            },
            embed: batch,
            summarize: None,
        })
        .with_repos(repos)
        .with_session_levels(Arc::new(SessionLevels::new(db, protection_on)))
        .with_workspace(workspace.clone())
}

/// The judge of `tool` under the install's policy (`None`: no active policy).
fn judge(
    policy: Option<&EgressPolicy>,
    tool: &'static str,
    path: &'static str,
    db: &PgPool,
) -> Option<Arc<dyn octipus_tools::git::EgressJudge>> {
    policy.and_then(|p| egress_policy::judge(p, tool, path, Some(db.clone())))
}

async fn build_groups(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: &Turn,
) -> Result<Vec<Arc<dyn ToolGroup>>, String> {
    let db = native.db.clone();
    let service = &settings.service;
    let host = InstallHost::load(state).await?;
    let workspace = crate::routes::tools::workspace_config(service);
    let policy = service
        .get("security.egressPolicy")
        .and_then(|v| serde_json::from_value::<EgressPolicy>(v.clone()).ok());
    let policy = policy.as_ref();
    let protection_on = settings.modules_enabled.iter().any(|m| m == "protection");

    let git = judge(policy, "git", "git", &db).map_or_else(Git::new, Git::with_egress);
    let github =
        judge(policy, "github", "github", &db).map_or_else(Github::new, Github::with_egress);
    let mut imagegen = ImageGen::new(host.clone(), workspace.clone());
    if let Some(j) = judge(policy, "imagegen", "fetch", &db) {
        imagegen = imagegen.with_egress(j);
    }
    let mut vision = Vision::new(host.clone(), workspace.clone());
    if let Some(j) = judge(policy, "vision", "fetch", &db) {
        vision = vision.with_egress(j);
    }
    let browser = browser(&workspace, policy, &host, &db);
    let search = WebSearch::new(WebSearchConfig::from_env(), browser.clone());
    let search = match judge(policy, "websearch", "search", &db) {
        Some(judge) => search.with_egress(judge),
        None => search,
    };
    let mut groups: Vec<Arc<dyn ToolGroup>> = vec![
        Arc::new(Filesystem::new(workspace.clone())),
        Arc::new(crate::routes::tools::shell(service, &db)),
        Arc::new(git),
        Arc::new(github),
        browser,
        Arc::new(search),
        Arc::new(imagegen),
        Arc::new(vision),
        Arc::new(knowledge(db.clone(), &host, turn, &workspace, protection_on).await),
        Arc::new(Tasks::new(db.clone()).with_state(Arc::clone(state))),
    ];
    // `data` reads its connections from the vault: none without a master key.
    match native.vault_keys().await {
        Ok(keys) => groups.push(Arc::new(Data::new(
            crate::data_host::VaultDataHost::new(db.clone(), keys),
            workspace.clone(),
            state.scratch_dsn().map(|s| s.expose().to_owned()),
        ))),
        Err(err) => tracing::warn!(?err, "data tools unavailable: the vault cannot be opened"),
    }
    Ok(groups)
}

/// Select a registered native group for a scoped direct API call.
pub(crate) async fn direct_group(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: &Turn,
    id: &str,
) -> Result<Option<Arc<dyn ToolGroup>>, String> {
    Ok(build_groups(state, native, settings, turn)
        .await?
        .into_iter()
        .find(|g| g.id() == id))
}

/// The turn's tool executor.
///
/// # Errors
/// No database, settings or vault to build the groups from.
pub async fn executor(state: &Arc<AppState>, turn: Turn) -> Result<ToolExecutor, String> {
    executor_with_mode(state, turn, false).await
}

pub(crate) async fn executor_with_mode(
    state: &Arc<AppState>,
    turn: Turn,
    email: bool,
) -> Result<ToolExecutor, String> {
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("settings unavailable")?;
    let service = &settings.service;
    // Execution environments are resolved by Tools::environment on
    // every call. JavaScript extension hooks still require Node.
    let refusal = if crate::routes::tools::node_hooks(native, service).await {
        Some("extension hooks guard this install's tools, and native turns do not run them yet")
    } else {
        None
    };
    if let Some(reason) = refusal {
        return Ok(Arc::new(move |name: &str, _args: Value| {
            if email && !octipus_agent::service::EMAIL_TOOLS.contains(&name) {
                return None;
            }
            let error = format!("Tool \"{name}\" refused: {reason}.");
            (name.contains("__") || META_TOOLS.contains(&name)).then(|| {
                Box::pin(async move { Err(error) })
                    as futures_util::future::BoxFuture<'static, Result<String, String>>
            })
        }));
    }
    let tools = Arc::new(build_runtime(state, native, &settings, turn, email).await?);
    Ok(Arc::new(move |name: &str, args: Value| {
        if email && !octipus_agent::service::EMAIL_TOOLS.contains(&name) {
            return None;
        }
        let (group, handler) = if name == "request_user_approval"
            || META_TOOLS.contains(&name)
            || name.starts_with("mcp__")
        {
            (None, name)
        } else {
            let (id, handler) = name.split_once("__")?;
            let group = tools.groups.iter().find(|g| g.id() == id)?;
            (Some(Arc::clone(group)), handler)
        };
        let tools = Arc::clone(&tools);
        let handler = handler.to_owned();
        Some(Box::pin(async move {
            tools.call(group.as_ref(), &handler, args).await
        }))
    }))
}

async fn build_runtime(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: Turn,
    email: bool,
) -> Result<Tools, String> {
    let db = native.db.clone();
    let groups = build_groups(state, native, settings, &turn).await?;
    // `workspaceSegment`: the personal workspace's stored `files_dir`.
    let segment = match &turn.workspace_id {
        Some(ws) => sqlx::query_scalar::<_, String>(
            "SELECT files_dir FROM workspaces WHERE id::text = $1 AND user_id::text = $2",
        )
        .bind(ws)
        .bind(&turn.user_id)
        .fetch_optional(&db)
        .await
        .map_err(|e| e.to_string())?,
        None => None,
    };
    Ok(Tools {
        state: Arc::downgrade(state),
        db,
        rules: Rules::from_setting(Some(&settings.permission_rules)),
        groups,
        turn,
        segment,
        email,
    })
}

/// An unattended collector uses the same per-tool authority as a turn.
/// Store its structured response as the snapshot rather than model-formatted text.
pub(crate) async fn artifact_value(
    state: &Arc<AppState>,
    owner: &str,
    workspace: Option<String>,
    server: Option<&str>,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("settings unavailable")?;
    if crate::routes::tools::node_hooks(native, &settings.service).await {
        return Err(
            "extension hooks guard this install's tools, and native turns do not run them yet"
                .into(),
        );
    }
    let synthetic = format!("artifact-refresh:{owner}");
    let turn = Turn {
        agent: AgentRef::Fixed(synthetic.clone()),
        session_id: synthetic,
        user_id: owner.to_owned(),
        workspace_id: workspace,
        role: "system".into(),
        root: false,
        topic: Some("artifact-refresh".into()),
        model_name: None,
        funding: None,
        trigger: "schedule".into(),
    };
    let runtime = build_runtime(state, native, &settings, turn, false).await?;
    if let Some(server) = server {
        return runtime
            .call_raw(
                None,
                "mcp_call_tool",
                json!({"server_id":server,"tool_name":name,"arguments":args}),
            )
            .await;
    }
    let registered = name.split_once("__").and_then(|(id, method)| {
        runtime
            .groups
            .iter()
            .find(|group| {
                group.id() == id
                    && group
                        .handlers()
                        .iter()
                        .any(|handler| handler.name == method)
            })
            .map(|group| (group, method))
    });
    let (group, handler) = registered.ok_or_else(|| format!("tool not registered: {name}"))?;
    runtime.call_raw(Some(group), handler, args).await
}

/// The visible MCP descriptors for one turn, with the same server access
/// check discovery and dispatch use. Credential-bound tools stay deferred.
pub(crate) async fn mcp_specs(
    user: String,
    session: String,
    workspace: Option<String>,
) -> Vec<octipus_models::ToolSpec> {
    let context = ToolContext {
        user_id: user,
        session_id: session,
        workspace_id: workspace,
        ..ToolContext::default()
    };
    let (discover, tools) = bridge().visible_routed_tools(&context).await;
    if !discover {
        return Vec::new();
    }
    meta_tools()
        .into_iter()
        .map(|tool| octipus_models::ToolSpec {
            name: tool.name.into(),
            description: tool.description.into(),
            parameters: tool.parameters,
            strict: false,
        })
        .chain(
            tools
                .into_iter()
                .filter(|tool| tool.exposure == "direct")
                .map(|tool| octipus_models::ToolSpec {
                    name: tool.name,
                    description: tool.description,
                    parameters: tool.parameters,
                    strict: false,
                }),
        )
        .collect()
}

impl Tools {
    /// The agent running the call.
    fn agent_id(&self) -> String {
        match &self.turn.agent {
            AgentRef::Fixed(id) => id.clone(),
            AgentRef::RootOf(session) => self
                .state
                .upgrade()
                .and_then(|s| crate::agent_host::live_manager(&s))
                .and_then(|m| {
                    m.get_by_session(session)
                        .into_iter()
                        .map(|h| h.context())
                        .find(|c| c.root && !c.status.is_terminal())
                        .map(|c| c.id)
                })
                .unwrap_or_else(|| "root".into()),
        }
    }

    /// `security.companionMaintenance` as of this call (Node's
    /// `getConfig()`): a changed or removed runtime revokes the maintenance
    /// grant within the same executor. No live settings grant nothing.
    async fn companion_maintenance(&self) -> Option<Value> {
        let state = self.state.upgrade()?;
        let settings = state.native.as_ref()?.settings().current().await?;
        settings
            .service
            .get("security.companionMaintenance")
            .cloned()
    }

    /// `agent.flowGuard`, read live. A native turn is a chat or agent
    /// turn, never an e-mail run (the e-mail channel stays Node's).
    // ponytail: email is false here; set it from the run's channel when the
    // e-mail channel runs turns natively.
    async fn flow_mode(&self) -> octipus_tools::flow_guard::Mode {
        let off = match self.state.upgrade() {
            Some(state) => match state.native.as_ref() {
                Some(native) => native.settings().current().await.is_some_and(|s| {
                    s.service.get("agent.flowGuard").and_then(Value::as_str) == Some("off")
                }),
                None => false,
            },
            None => false,
        };
        octipus_tools::flow_guard::Mode {
            off,
            email: self.email,
        }
    }

    /// The call's execution environment (`None`: none selected). Vault
    /// bindings are decrypted only for the groups that run a command in it.
    ///
    /// # Errors
    /// `executionEnvironmentFor` refuses (removed, disabled or ambiguous
    /// environment), or the settings, session or vault cannot be read.
    async fn environment(&self, group: &str, agent_id: &str) -> Result<Option<Selected>, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let t = &self.turn;
        let Some((profile, context)) = crate::routes::sessions::turn_environment(
            &state,
            &t.user_id,
            t.workspace_id.as_deref(),
            &t.session_id,
        )
        .await?
        else {
            return Ok(None);
        };
        let native = state
            .native
            .as_ref()
            .ok_or("native route without a database")?;
        // ponytail: decrypted before the permission decision (Node decrypts
        // when the command runs); move into the handlers if a refused call
        // must not read the vault.
        let credentials = matches!(group, "shell" | "git" | "github");
        let environment = crate::routes::settings_host::probe::runtime_environment(
            &self.db,
            native,
            &profile,
            agent_id,
            credentials,
        )
        .await
        .map_err(|f| f.to_string())?;
        // `metadata.projectPath`: where the environment's tools start.
        // ponytail: only with an environment; a native turn without one
        // keeps its workspace root as before.
        let project_path = context
            .get("projectPath")
            .and_then(Value::as_str)
            .filter(|p| p.starts_with('/'))
            .map(str::to_owned);
        Ok(Some(Selected {
            policy: octipus_tools::middleware::EnvironmentPolicy::from_profile(&profile),
            environment,
            project_path,
        }))
    }

    /// `executionEnvironmentFor(context)` as the dispatch's recheck reads
    /// it: the policy only, from the live settings and session.
    fn environment_lookup(&self) -> octipus_tools::middleware::EnvironmentLookup {
        let state = self.state.clone();
        let t = &self.turn;
        let (user, ws, session) = (
            t.user_id.clone(),
            t.workspace_id.clone(),
            t.session_id.clone(),
        );
        octipus_tools::middleware::EnvironmentLookup(Arc::new(move || {
            let (state, user, ws, session) =
                (state.clone(), user.clone(), ws.clone(), session.clone());
            Box::pin(async move {
                let state = state.upgrade().ok_or("server is shutting down")?;
                Ok(crate::routes::sessions::turn_environment(
                    &state,
                    &user,
                    ws.as_deref(),
                    &session,
                )
                .await?
                .map(|(p, _)| octipus_tools::middleware::EnvironmentPolicy::from_profile(&p)))
            })
        }))
    }

    async fn ask_user_approval(
        &self,
        agent_id: &str,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let required = |key| {
            args.get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{key} must be a string"))
        };
        let summary = required("summary")?;
        let question = required("question")?;
        let options: Option<Vec<String>> = args
            .get("options")
            .map(|v| {
                let options = v.as_array().ok_or("options must be an array")?;
                options
                    .iter()
                    .map(|option| {
                        option
                            .as_str()
                            .map(str::to_owned)
                            .ok_or("options must contain strings")
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let cancel = crate::agent_host::live_manager(&state)
            .and_then(|manager| manager.get(agent_id))
            .map_or_else(tokio_util::sync::CancellationToken::new, |agent| {
                agent.cancelled()
            });
        let request = crate::approvals::Ask {
            user: &self.turn.user_id,
            session: &self.turn.session_id,
            agent: agent_id,
            summary,
            question,
            options,
            kind: "gate",
        };
        state
            .approvals
            .ask(&state, request, std::time::Duration::from_hours(1), cancel)
            .await
            .map(|answer| answer.to_string())
            .map_err(|err| err.to_string())
    }

    async fn call(
        &self,
        group: Option<&Arc<dyn ToolGroup>>,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        if name == "request_user_approval" {
            let args = args.as_object().cloned().unwrap_or_default();
            return self.ask_user_approval(&self.agent_id(), &args).await;
        }
        self.call_raw(group, name, args)
            .await
            .map(|value| model_text(&Ok(value)))
            .map_err(|error| model_text(&Err(ToolError::Failed(error))))
    }

    async fn call_raw(
        &self,
        group: Option<&Arc<dyn ToolGroup>>,
        name: &str,
        args: Value,
    ) -> Result<Value, String> {
        let args = match args {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        let t = &self.turn;
        let agent_id = self.agent_id();
        // `executionEnvironmentFor(context)`, resolved for this call: an
        // edited, disabled or removed environment reaches a running turn.
        let group_id = group.map_or("mcp", |tool| tool.id());
        let selected = self.environment(group_id, &agent_id).await?;
        let caller = Caller {
            agent_id: agent_id.clone(),
            user_id: t.user_id.clone(),
            session_id: t.session_id.clone(),
            workspace_id: t.workspace_id.clone(),
            role: t.role.clone(),
            root: t.root,
            attended: self.email.then_some(false),
            trigger: t.trigger.clone(),
            metadata: Map::new(),
            companion_maintenance: self.companion_maintenance().await,
            flow: Some(self.flow_mode().await),
            environment: selected.as_ref().map(|s| s.policy.clone()),
            environment_now: Some(self.environment_lookup()),
            // A native turn is personal: a space turn keeps the no-scope denial.
            space: None,
        };
        let ctx = ToolContext {
            agent_id,
            user_id: t.user_id.clone(),
            session_id: t.session_id.clone(),
            topic: t.topic.clone(),
            role: t.role.clone(),
            root: t.root,
            workspace_segment: self.segment.clone(),
            workspace_id: t.workspace_id.clone(),
            funding: t.funding.clone(),
            model_name: t.model_name.clone(),
            // The spawn chain's roles (`egressRoleChain`): a root or REST
            // worker has no ancestors.
            egress_role_chain: Vec::new(),
            remote_trigger: t.trigger == "remote",
            // A personal turn has no federated audience.
            audience_federated: false,
            account_authority: selected
                .as_ref()
                .is_some_and(|s| s.policy.account && t.trigger != "remote"),
            host_services: selected.as_ref().is_some_and(|s| {
                s.environment.backend == octipus_tools::environment::Backend::Host
                    && s.policy.host_services
            }),
            project_path: selected.as_ref().and_then(|s| s.project_path.clone()),
            environment: selected.map(|s| s.environment),
            ..ToolContext::default()
        };
        if let Some(group) = group {
            return dispatch(&self.db, &self.rules, group, name, &args, &caller, &ctx)
                .await
                .map_err(|error| error.message().to_owned());
        }
        let authorization = TurnAuthorization {
            db: &self.db,
            rules: &self.rules,
            caller: &caller,
        };
        bridge()
            .dispatch(name, &args, &ctx, &authorization, false)
            .await
            .map_err(|error| error.message().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an entry of this account in this (or every) workspace refuses.
    /// `toolOffMessage` (base-tool.ts): a tool of a module that is off runs
    /// for nobody. No group a native turn builds belongs to a module, so the
    /// gate holds vacuously; a module-owned group added here must gate its
    /// calls on `tool_registry::is_tool_on` first.
    #[test]
    fn no_native_turn_group_belongs_to_a_module() {
        let off = crate::routes::tool_registry::modules_on(&[]);
        for id in [
            "filesystem",
            "shell",
            "git",
            "github",
            "browser",
            "imagegen",
            "vision",
            "knowledge",
            "tasks",
            "data",
        ] {
            assert!(crate::routes::tool_registry::is_tool_on(id, &off), "{id}");
        }
        assert!(!crate::routes::tool_registry::is_tool_on("mail", &off));
    }

    /// The registry attaches a judge only under an active policy.
    #[tokio::test]
    async fn no_judge_without_an_active_policy() {
        let db =
            PgPool::connect_lazy("postgres://localhost/unused").unwrap_or_else(|e| panic!("{e}"));
        assert!(judge(None, "git", "git", &db).is_none());
        assert!(judge(Some(&EgressPolicy::default()), "browser", "browser", &db).is_none());
        let active: EgressPolicy = serde_json::from_value(
            serde_json::json!({ "rules": [{ "action": "deny", "host": "denied.example" }] }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        for (tool, path) in [
            ("git", "git"),
            ("github", "github"),
            ("browser", "browser"),
            ("imagegen", "fetch"),
            ("vision", "fetch"),
        ] {
            assert!(judge(None, tool, path, &db).is_none(), "{tool}");
            assert!(
                judge(Some(&EgressPolicy::default()), tool, path, &db).is_none(),
                "{tool}"
            );
            assert!(judge(Some(&active), tool, path, &db).is_some(), "{tool}");
        }
    }
}
