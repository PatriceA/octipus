//! The native tool groups of an agent turn (a32da77c): Node's
//! `ToolExecutor` for a root or REST-worker loop of this process.
//!
//! [`executor`] builds the turn's groups from the install's settings at
//! turn start and runs a call `<group>__<name>` through
//! [`octipus_tools::middleware::dispatch`] (permissions, approvals, audit,
//! recovery journal, run log):
//!
//! - `git`, `github`, `imagegen`, `vision` and `shell` under the install's
//!   egress policy when active; `browser`, `websearch` and `visual` also
//!   proxy Chromium through the private-address guard without a policy;
//! - `knowledge` with the install's embedding model (query and document
//!   prefixes), the file indexer, the visible repositories, the session's
//!   protection levels and the workspace;
//! - `tasks` (space turns through the front), `data` with `csv_query` on the
//!   embedded scratch database ([`AppState::with_scratch_dsn`]), and
//!   `filesystem`;
//! - `documents` (search through the knowledge scope, docx/xlsx export), `artifacts`,
//!   `browser-ext` and `visual` (over the extension's socket), `voice`;
//! - `notes`, `profiles`, `plan`, `scheduling`, `task_state`, `docker`,
//!   `messaging`, `mail`, `google-workspace`, `microsoft365` and `monitor`
//!   (probing the others).
//!
//! `project_connections` reads through the MCP servers of the turn's shared
//! space, in turns a person started.
//!
//! A group of a module that is off is not built (`isToolOn`). Every call
//! runs the enabled in-process plugins' `tool:before`/`tool:after` hooks
//! around the middleware ([`with_hooks`], Node's `executeWithMiddleware`).
//!
//! `cases`, `records`, `mcp_admin`, `repo_registry`, `connections` and
//! `artifacts_toolbox` front the native routes and services of this process
//! ([`route_groups`]).
//!
//! A name no group here serves keeps answering that it is not available
//! ([`octipus_agent::service::executed_tools`]). All 29 `companion` tools are
//! served.
//!
//! Public for the crate's integration tests only.

use std::sync::{Arc, Mutex, PoisonError};

use octipus_agent::service::ToolExecutor;
use octipus_models::content::Content;
use octipus_models::embed::{EmbedContext, NO_EMBEDDING_MODEL, embed};
use octipus_models::image_lane::bound_to;
use octipus_plugins::in_process::Before;
use octipus_rag::EmbeddingModel;
use octipus_tools::documents::pg::Render;
use octipus_tools::documents::{KnowledgeHit, PgDocuments};
use octipus_tools::egress_policy::{self, EgressPolicy};
use octipus_tools::format::model_text;
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::knowledge::{
    BatchEmbedding, FileIndexer, QueryEmbedding, RepoList, VisibleRepo,
};
use octipus_tools::mcp_client::{
    bridge,
    dispatch::{META_TOOLS, TurnAuthorization, meta_tools, refused_in_space},
};
use octipus_tools::messaging::MessagingHost;
use octipus_tools::middleware::{Caller, DispatchError, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{
    Artifacts, Browser, BrowserConfig, BrowserExt, Data, Docker, DockerConfig, Documents,
    EmailProcessor, Filesystem, Git, Github, GoogleWorkspace, ImageGen, Knowledge, Messaging,
    Microsoft365, Monitor, Plan, Profiles, Scheduling, TaskState, ToolContext, ToolError,
    ToolGroup, Vision, Visual, Voice, WebSearch, WebSearchConfig, WorkspaceConfig,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;

#[path = "tool_hosts/mod.rs"]
pub(crate) mod tool_hosts;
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

/// Whether a person asked for a turn. `trigger` does not tell: it is `user`
/// for each of these. What a turn starts has the value of the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// A schedule, a hook, a pipeline or an agent of `POST /api/agents`.
    Nobody,
    /// A room answers a member's earlier question without being asked. It may
    /// look things up for them, but nothing is proposed in their name.
    PickedUp,
    /// A person, in a conversation here.
    Person,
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
    pub asked: Asked,
    /// `metadata.companionAuthorityRevision`: the supervisor settings
    /// revision the turn started under.
    pub companion_revision: Option<i64>,
}

/// One call's selected execution environment.
struct Selected {
    policy: octipus_tools::middleware::EnvironmentPolicy,
    environment: octipus_tools::environment::ExecutionEnvironment,
    project_path: Option<String>,
}

/// Known issue #5: the pipeline and plan item each stage worker acts for,
/// keyed by its agent id (Node's `metadata.pipelineId` / `itemId`). Every
/// call of that agent carries them, so the open-question gate is scoped to
/// the item.
// ponytail: process-wide map instead of a `Turn` field, which would touch
// every turn constructor; move into `Turn` when turns carry metadata.
static STAGE_SCOPE: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, Map<String, Value>>>,
> = std::sync::LazyLock::new(Mutex::default);

/// Holds a stage worker's scope; dropping it forgets the scope.
pub struct StageScope(String);

impl Drop for StageScope {
    fn drop(&mut self) {
        STAGE_SCOPE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Records that `agent_id` works on `item_id` of `pipeline_id`, in the
/// item's lane worktree `lane` when it runs in one (`inheritedTreeMetadata`:
/// `worktreePath` and `projectPath`, so its tools start in the lane).
pub fn stage_scope(
    agent_id: &str,
    pipeline_id: &str,
    item_id: Option<&str>,
    lane: Option<&str>,
    node: Option<(&str, &str)>,
) -> StageScope {
    let mut meta = Map::new();
    meta.insert("pipelineId".into(), Value::from(pipeline_id));
    // `metadata.nodeKey` / `attemptId`: what run profiles and approved calls bind to.
    if let Some((node_key, attempt_id)) = node {
        meta.insert("nodeKey".into(), Value::from(node_key));
        meta.insert("attemptId".into(), Value::from(attempt_id));
    }
    if let Some(item) = item_id {
        meta.insert("itemId".into(), Value::from(item));
    }
    if let Some(lane) = lane.filter(|l| !l.is_empty()) {
        let root = std::fs::canonicalize(lane)
            .map_or_else(|_| lane.to_owned(), |p| p.to_string_lossy().into_owned());
        meta.insert("worktreePath".into(), Value::from(root.clone()));
        meta.insert("projectPath".into(), Value::from(root));
    }
    STAGE_SCOPE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(agent_id.to_owned(), meta);
    StageScope(agent_id.to_owned())
}

/// A swarm child's worktree (`inheritedTreeMetadata`): its tools start in
/// `tree`, as the CLI worker's cwd does. Dropping the guard forgets it.
pub fn tree_scope(agent_id: &str, tree: &std::path::Path) -> StageScope {
    let root = std::fs::canonicalize(tree).map_or_else(
        |_| tree.to_string_lossy().into_owned(),
        |p| p.to_string_lossy().into_owned(),
    );
    let mut meta = Map::new();
    meta.insert("worktreePath".into(), Value::from(root.clone()));
    meta.insert("projectPath".into(), Value::from(root));
    STAGE_SCOPE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(agent_id.to_owned(), meta);
    StageScope(agent_id.to_owned())
}

pub(crate) fn stage_metadata(agent_id: &str) -> Map<String, Value> {
    STAGE_SCOPE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(agent_id)
        .cloned()
        .unwrap_or_default()
}

/// `runPermissionProfile` / `isApprovedCall` for the shell's `profileCommand`:
/// the stage worker's scope is [`stage_metadata`], read on the blocking pool
/// the handler runs on.
struct ApiRunProfiles {
    db: PgPool,
    runtime: tokio::runtime::Handle,
}

impl ApiRunProfiles {
    fn caller(ctx: &ToolContext) -> Caller {
        Caller {
            agent_id: ctx.agent_id.clone(),
            user_id: ctx.user_id.clone(),
            session_id: ctx.session_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            role: ctx.role.clone(),
            root: ctx.root,
            metadata: stage_metadata(&ctx.agent_id),
            ..Caller::default()
        }
    }
}

impl octipus_tools::shell::tool::RunProfiles for ApiRunProfiles {
    fn profile(&self, ctx: &ToolContext) -> Option<octipus_tools::run_profile::PermissionProfile> {
        let caller = Self::caller(ctx);
        self.runtime
            .block_on(octipus_tools::run_grants::run_permission_profile(
                &self.db, &caller,
            ))
            .map(|run| run.profile)
    }

    fn approved_with_flow_consent(
        &self,
        ctx: &ToolContext,
        call: &octipus_tools::run_profile::Call,
    ) -> bool {
        let caller = Self::caller(ctx);
        let scoped = call.args.clone().unwrap_or_default();
        self.runtime
            .block_on(octipus_tools::run_grants::is_approved_call(
                &self.db, &caller, call, &scoped, true,
            ))
    }
}

/// The turn's groups and what a dispatch reads.
struct Tools {
    state: std::sync::Weak<AppState>,
    db: PgPool,
    rules: Rules,
    groups: Vec<Arc<dyn ToolGroup>>,
    turn: Turn,
    segment: Option<String>,
    /// `workspace.*` settings, for the spill's save path.
    workspace: WorkspaceConfig,
    mode: ExecutionMode,
    /// `context.space`: the turn runs in a shared space (a room turn), so
    /// the approval route takes the space branch for its requester.
    space: Option<octipus_tools::space_route::SpaceScope>,
    /// `context.space` for the handlers (role, guest folders, git author).
    space_run: Option<octipus_tools::environment::SpaceRun>,
    /// The caller is looking at a page that waits for the answer, so an MCP
    /// call the rules ask about is put to them.
    person_waiting: bool,
}

/// The scorer gate's host for one swarm child (`buildScorerContext`): the
/// child's caller and tool context (no turn tools are built), the shell
/// settings and the tree it is judged in. Shared by all its attempts.
///
/// # Errors
/// The settings or the child's execution environment cannot be read.
pub(crate) async fn scorer_host(
    state: &Arc<AppState>,
    turn: Turn,
    tree: Option<std::path::PathBuf>,
    can_run_commands: bool,
    abort: Arc<std::sync::atomic::AtomicBool>,
) -> Result<octipus_tools::scorers::ToolScorerHost, String> {
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("settings unavailable")?;
    let root = crate::agent_host::workspace_root(
        &native.db,
        &crate::agent_host::AgentSettings::read(state).await.root,
        &turn.user_id,
        turn.workspace_id.as_deref(),
    )
    .await;
    let tools = runtime_of(state, native, &settings, turn, false, Vec::new()).await?;
    let agent_id = tools.agent_id();
    let selected = tools.environment("shell", &agent_id).await?;
    let t = &tools.turn;
    let caller = Caller {
        agent_id: agent_id.clone(),
        user_id: t.user_id.clone(),
        session_id: t.session_id.clone(),
        workspace_id: t.workspace_id.clone(),
        role: t.role.clone(),
        root: t.root,
        // A scorer runs after the child finished: nobody can be asked.
        attended: Some(false),
        trigger: t.trigger.clone(),
        metadata: stage_metadata(&agent_id),
        companion_maintenance: tools.companion_maintenance().await,
        flow: Some(tools.flow_mode().await),
        environment: selected.as_ref().map(|s| s.policy.clone()),
        environment_now: tools.space.is_none().then(|| tools.environment_lookup()),
        space: tools.space.clone(),
        permissions: state.permission_manager(),
    };
    let flow_guard = !tools.flow_mode().await.off;
    let mut ctx = tools.context(agent_id, selected).await?;
    // A worktree child is judged in its worktree.
    let tree_root = tree.map(|t| t.to_string_lossy().into_owned());
    if tree_root.is_some() {
        ctx.project_path.clone_from(&tree_root);
    }
    let root = match &ctx.project_path {
        Some(project) if ctx.environment.is_none() => project.clone(),
        _ => root.to_string_lossy().into_owned(),
    };
    let scope = octipus_tools::scorers::ScorerScope {
        caller,
        host_services: ctx.host_services,
        ctx,
        tree_root: tree_root.or_else(|| Some(root.clone())),
        workspace_root: Some(root),
        can_run_commands,
        cwd: None,
        email: false,
    };
    Ok(octipus_tools::scorers::ToolScorerHost::new(
        native.db.clone(),
        tools.rules,
        octipus_tools::scorers::ScorerSettings {
            shell: crate::routes::tools::shell_config(&settings.service),
            flow_guard,
        },
        scope,
        abort,
    ))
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
    let chromium = if crate::policy::current().browser_off {
        std::path::PathBuf::new()
    } else {
        crate::routes::tool_registry::chromium_executable().unwrap_or_default()
    };
    let key = format!(
        "{}\u{0}{}\u{0}{}",
        chromium.display(),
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
        chromium,
        args: Vec::new(),
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: workspace.clone(),
    };
    let group = Arc::new(
        Browser::new(config, host.clone()).with_egress(chromium_judge(
            policy,
            "browser",
            "browser",
            Some(db.clone()),
        )),
    );
    *cached = Some((key, Arc::clone(&group)));
    group
}

/// The embedding row's retrieval prefix (`metadata.embedPrefixes.<side>`).
fn prefix(row: Option<&octipus_models::image_lane::ModelRow>, side: &str) -> String {
    row.and_then(|r| r.metadata.get("embedPrefixes")?.get(side)?.as_str())
        .unwrap_or_default()
        .to_owned()
}

/// `filterRelevance`'s `decide(RELEVANCE_SITE, …)` for the turn's session.
fn relevance(host: InstallHost, session: Option<String>) -> Arc<octipus_tools::RelevanceDecision> {
    Arc::new(move |state: Value, questions: Value| {
        let (host, session) = (host.clone(), session.clone());
        Box::pin(async move {
            let questions = questions.as_object().cloned()?;
            host.decide(
                crate::install_host::decision::RELEVANCE,
                &Content::of_session(session.as_deref().unwrap_or_default()),
                state,
                questions,
            )
            .await
        })
    })
}

/// The `knowledge` group with the install's embedder, indexer and repos.
#[allow(clippy::too_many_lines)] // the group with all it reads through
async fn knowledge(
    state: &Arc<AppState>,
    db: PgPool,
    host: &InstallHost,
    turn: &Turn,
    workspace: &WorkspaceConfig,
    protection_on: bool,
) -> (Knowledge, Arc<QueryEmbedding>) {
    let row = octipus_models::embed::EmbedHost::topic_row(host, "embedding").await;
    let bound = row.as_ref().is_some_and(|r| bound_to(r, "embedding"));
    let docs = octipus_core::install::root()
        .unwrap_or_default()
        .join("docs");
    // Node's `resolveModel`: the vectors come from the row whose prefixes and
    // model id the indexer stores, never a row re-resolved per call.
    let pinned = row.as_ref().map(|r| r.model_id.clone());
    let ctx = EmbedContext {
        content: Content::of_session(&turn.session_id),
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
    let search_query = Arc::clone(&query);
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
    let relevance = relevance(
        host.clone(),
        Some(turn.session_id.clone()).filter(|s| !s.is_empty()),
    );
    let summarize = crate::note_embed::summarizer(
        state,
        &turn.user_id,
        turn.workspace_id.as_deref(),
        Content::of_session(&turn.session_id),
    )
    .await;
    let group = Knowledge::new(db.clone(), docs, bound)
        .with_query_embedding(query)
        .with_relevance(relevance)
        .with_indexer(FileIndexer {
            model: EmbeddingModel {
                model_id: row.map_or_else(|| "unknown".to_owned(), |r| r.model_id),
                document_prefix,
                query_prefix,
            },
            embed: batch,
            summarize,
        })
        .with_repos(repos)
        .with_session_levels(Arc::new(SessionLevels::new(db, protection_on)))
        .with_workspace(workspace.clone());
    (group, search_query)
}

/// The `documents` group: the uploaded documents of the caller's scope, the
/// knowledge search over them and the export.
async fn documents(
    state: &Arc<AppState>,
    db: &PgPool,
    workspace: &WorkspaceConfig,
    query: Arc<QueryEmbedding>,
    protection_on: bool,
) -> Documents<PgDocuments> {
    let (search_db, search_ws) = (db.clone(), workspace.clone());
    let search: octipus_tools::documents::pg::Search = Box::new(move |ctx, text, limit| {
        let (db, ws, query, text) = (
            search_db.clone(),
            search_ws.clone(),
            query.clone(),
            text.to_owned(),
        );
        let scope = octipus_tools::knowledge::agent_knowledge_scope(ctx, Some(&ws));
        Box::pin(async move {
            let scope = scope.map_err(|e| e.to_string())?;
            // `hybridSearch`: a failed embedding falls back to keyword-only.
            let vector = query(text.clone()).await.ok().filter(|v| !v.is_empty());
            #[allow(clippy::cast_possible_truncation)]
            let limit = limit as i64;
            let found = octipus_rag::hybrid_search(
                &db,
                &scope,
                &text,
                vector.as_deref(),
                limit,
                &["document".to_owned()],
                0.6,
                0.0,
                &octipus_rag::SearchScope::default(),
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(found
                .into_iter()
                .map(|r| KnowledgeHit {
                    id: r.id,
                    content: r.content,
                    r#abstract: r.abstract_text,
                    similarity: r.similarity,
                    source_id: Some(r.source_id),
                    metadata: r.metadata,
                })
                .collect())
        })
    });
    let render: Render = Box::new(crate::document_export::render);
    let root = crate::routes::documents::documents_root(state).await;
    Documents::new(PgDocuments::new(
        db.clone(),
        root,
        protection_on,
        search,
        render,
    ))
}

type CachedBrowserExt = (
    String,
    Arc<BrowserExt<tool_hosts::browser_ext::ApiBrowserExt>>,
);
static BROWSER_EXT: Mutex<Option<CachedBrowserExt>> = Mutex::new(None);

/// `closeAgentTabs` when an agent ends: the tabs it opened, except the ones a
/// monitor keeps. Nothing to close until a turn has built the group.
pub(crate) fn close_agent_tabs(agent_id: &str) {
    let group = BROWSER_EXT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|(_, g)| Arc::clone(g));
    if let (Some(group), Ok(rt)) = (group, tokio::runtime::Handle::try_current()) {
        let id = agent_id.to_owned();
        rt.spawn(async move { group.close_agent_tabs(&id).await });
    }
}

/// `browser-ext`: one per process (Node's singleton keeps the saved-Login
/// protection and the tabs agents opened), rebuilt when the workspace root changes.
fn browser_ext(
    state: &Arc<AppState>,
    workspace: &WorkspaceConfig,
    host: &InstallHost,
    db: &PgPool,
) -> Arc<BrowserExt<tool_hosts::browser_ext::ApiBrowserExt>> {
    let mut cached = BROWSER_EXT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((k, group)) = cached.as_ref()
        && *k == workspace.root_path
    {
        return Arc::clone(group);
    }
    let group = Arc::new(BrowserExt::new(
        Arc::clone(state.tool_bridge()),
        tool_hosts::browser_ext::ApiBrowserExt {
            host: host.clone(),
            state: Arc::downgrade(state),
            db: db.clone(),
        },
        workspace.clone(),
    ));
    *cached = Some((workspace.root_path.clone(), Arc::clone(&group)));
    group
}

/// The `artifacts` group over the artifact routes' services.
async fn artifacts(
    state: &Arc<AppState>,
    db: &PgPool,
    host: &InstallHost,
) -> Result<Artifacts<tool_hosts::artifacts::ApiArtifacts>, String> {
    let sp = crate::routes::spaces::Sp::new(state)
        .await
        .map_err(|_| "no settings snapshot".to_owned())?;
    let bundles = crate::routes::artifacts::bundles_root(&sp);
    // ponytail: the `/__artifacts__` prefix mode only, as the routes' `urls()`.
    let urls = octipus_tools::ArtifactUrls {
        public_base: sp.public_link_base(),
        subdomain: None,
    };
    Ok(Artifacts::new(
        db.clone(),
        bundles.clone(),
        urls,
        tool_hosts::artifacts::ApiArtifacts {
            state: Arc::downgrade(state),
            db: db.clone(),
            host: host.clone(),
            bundles,
        },
    ))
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

/// Chromium's proxy resolves and pins public addresses independently of
/// operator policy. This judge keeps the proxy in the request path even when
/// no operator rule applies.
struct PublicBrowserEgress;

impl EgressJudge for PublicBrowserEgress {
    fn refuses(&self, _ctx: &ToolContext, _target: &EgressTarget) -> Option<Denial> {
        None
    }
}

fn chromium_judge(
    policy: Option<&EgressPolicy>,
    tool: &'static str,
    path: &'static str,
    db: Option<PgPool>,
) -> Arc<dyn EgressJudge> {
    policy
        .and_then(|policy| egress_policy::judge(policy, tool, path, db))
        .unwrap_or_else(|| Arc::new(PublicBrowserEgress))
}

/// `documents`, `artifacts`, `browser-ext`, `visual`, `audio` and `voice`.
#[allow(clippy::too_many_arguments)] // the turn's shared services
async fn extra_groups(
    state: &Arc<AppState>,
    db: &PgPool,
    workspace: &WorkspaceConfig,
    host: &InstallHost,
    policy: Option<&EgressPolicy>,
    browser: Arc<Browser<InstallHost>>,
    query: Arc<QueryEmbedding>,
    protection_on: bool,
) -> Vec<Arc<dyn ToolGroup>> {
    let mut groups: Vec<Arc<dyn ToolGroup>> = vec![Arc::new(
        documents(state, db, workspace, query, protection_on).await,
    )];
    match artifacts(state, db, host).await {
        Ok(artifacts) => groups.push(Arc::new(artifacts)),
        Err(err) => tracing::warn!(err, "artifact tools unavailable"),
    }
    let extension = browser_ext(state, workspace, host, db);
    let visual = Visual::new(browser, Arc::clone(&extension) as _, host.clone())
        .with_egress(chromium_judge(policy, "visual", "fetch", Some(db.clone())));
    groups.push(extension);
    groups.push(Arc::new(visual));
    groups.push(Arc::new(tool_hosts::audio::Audio::new(
        Arc::downgrade(state),
        workspace.clone(),
        crate::routes::modules::capability_on(state, db, "hear").await,
        crate::routes::modules::capability_on(state, db, "speak").await,
    )));
    groups.push(Arc::new(Voice::new(tool_hosts::voice::ApiVoice::new(
        Arc::downgrade(state),
    ))));
    groups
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

    let git = judge(policy, "git", "git", &db)
        .map_or_else(Git::new, Git::with_egress)
        .in_workspace(workspace.clone());
    let github = judge(policy, "github", "github", &db)
        .map_or_else(Github::new, Github::with_egress)
        .in_workspace(workspace.clone());
    let mut imagegen = ImageGen::new(host.clone(), workspace.clone());
    if let Some(j) = judge(policy, "imagegen", "fetch", &db) {
        imagegen = imagegen.with_egress(j);
    }
    let mut vision = Vision::new(host.clone(), workspace.clone());
    if let Some(j) = judge(policy, "vision", "fetch", &db) {
        vision = vision.with_egress(j);
    }
    let browser = browser(&workspace, policy, &host, &db);
    let browser_group = Arc::clone(&browser);
    let search = WebSearch::new(WebSearchConfig::from_env(), browser.clone()).with_egress(
        chromium_judge(policy, "websearch", "search", Some(db.clone())),
    );
    let (knowledge_group, query) =
        knowledge(state, db.clone(), &host, turn, &workspace, protection_on).await;
    let mut groups: Vec<Arc<dyn ToolGroup>> = vec![
        Arc::new(Filesystem::new(workspace.clone())),
        Arc::new(
            crate::routes::tools::shell(service, &db).with_run_profiles(Arc::new(ApiRunProfiles {
                db: db.clone(),
                runtime: tokio::runtime::Handle::current(),
            })),
        ),
        Arc::new(git),
        Arc::new(github),
        browser,
        Arc::new(search),
        Arc::new(imagegen),
        Arc::new(vision),
        Arc::new(knowledge_group),
        Arc::new(Tasks::new(db.clone()).with_state(Arc::clone(state))),
        Arc::new(crate::notes_tool::Notes::new(db.clone()).with_state(Arc::clone(state))),
        Arc::new(Profiles::new(db.clone())),
        Arc::new(Plan::new(db.clone())),
        Arc::new(Scheduling::new(db.clone())),
        Arc::new(TaskState::new(db.clone())),
        Arc::new(Docker::new(
            db.clone(),
            DockerConfig {
                isolation_enforced: service
                    .get("security.dockerIsolation")
                    .and_then(Value::as_str)
                    == Some("enforce"),
                workspace: workspace.clone(),
            },
        )),
        Arc::new(Messaging::new(
            ApiMessaging {
                state: Arc::downgrade(state),
                db: db.clone(),
            },
            workspace.clone(),
        )),
    ];
    groups.extend(
        extra_groups(
            state,
            &db,
            &workspace,
            &host,
            policy,
            Arc::clone(&browser_group),
            query,
            protection_on,
        )
        .await,
    );
    match crate::routes::mail::tool_mail(state, &db).await {
        Ok(mail) => groups.push(Arc::new(mail)),
        Err(err) => tracing::warn!(?err, "mail tools unavailable"),
    }
    groups.extend(vault_groups(state, native, &db, &workspace).await);
    groups.push(Arc::new(tool_hosts::protection::Protection::new(
        db.clone(),
    )));
    groups.extend(route_groups(state, &db, settings, protection_on));
    groups.push(Arc::new(tool_hosts::inline_ui::InlineUi::new()));
    // `isToolOn`: an off module's groups are in no turn and no direct call.
    let on = crate::routes::tool_registry::modules_on(&settings.modules_enabled);
    groups.retain(|g| crate::routes::tool_registry::is_tool_on(g.id(), &on));
    // `monitor` probes the registry's other tools (`tool`/`browser` sources).
    groups.push(Arc::new(Monitor::new(db, groups.clone())));
    groups.retain(|g| crate::routes::tool_registry::is_tool_on(g.id(), &on));
    Ok(groups)
}

/// The groups that front a native route or service of this process: `cases`,
/// `records`, `mcp_admin`, `repo_registry`, `connections`,
/// `artifacts_toolbox` and `skill-distill`.
fn route_groups(
    state: &Arc<AppState>,
    db: &PgPool,
    settings: &crate::pipeline::settings::Settings,
    protection_on: bool,
) -> Vec<Arc<dyn ToolGroup>> {
    use tool_hosts::route::Front;
    let front = Front::new(Arc::clone(state));
    let levels = Arc::new(SessionLevels::new(db.clone(), protection_on));
    let on = crate::routes::tool_registry::modules_on(&settings.modules_enabled);
    let entity_types = crate::routes::cases::entity_types_on(&on);
    vec![
        Arc::new(tool_hosts::cases::Cases::new(
            front.clone(),
            Arc::clone(&levels),
            &entity_types,
        )),
        Arc::new(tool_hosts::records::Records::new(
            front.clone(),
            Arc::clone(&levels),
        )),
        Arc::new(tool_hosts::companion::Companion::new(
            front.clone(),
            levels,
            crate::routes::tools::workspace_config(&settings.service),
        )),
        Arc::new(tool_hosts::mcp_admin::McpAdmin::new(front.clone())),
        Arc::new(tool_hosts::repo_registry::RepoRegistry::new(front.clone())),
        Arc::new(tool_hosts::connections::Connections::new(front)),
        Arc::new(tool_hosts::artifacts_toolbox::ArtifactsToolbox::new()),
        Arc::new(tool_hosts::skill_distill::SkillDistill::new(Arc::clone(
            state,
        ))),
        Arc::new(tool_hosts::plugin_dev::PluginDev::new(
            Arc::clone(state),
            crate::routes::tools::workspace_config(&settings.service),
            format!(
                "{}/admin/plugins",
                settings
                    .service
                    .get("oauth.publicUrl")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim_end_matches('/')
            ),
        )),
    ]
}

/// `data`, the OAuth groups and `email-processor` (which reads through
/// the OAuth groups' own `execute`). `data` and the OAuth groups read the
/// vault: none without a master key, and `email-processor` then finds no
/// provider, as Node's `registry.get` misses.
async fn vault_groups(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    db: &PgPool,
    workspace: &WorkspaceConfig,
) -> Vec<Arc<dyn ToolGroup>> {
    let mut groups: Vec<Arc<dyn ToolGroup>> = Vec::new();
    let mut mailboxes = (None, None);
    match native.vault_keys().await {
        Ok(keys) => {
            groups.push(Arc::new(Data::new(
                crate::data_host::VaultDataHost::new(db.clone(), Arc::clone(&keys)),
                workspace.clone(),
                state.scratch_dsn().map(|s| s.expose().to_owned()),
            )));
            let oauth = || crate::oauth::OAuthManager::new(db.clone(), Arc::clone(&keys));
            let google: Arc<dyn ToolGroup> = Arc::new(GoogleWorkspace::new(oauth()));
            let microsoft: Arc<dyn ToolGroup> = Arc::new(Microsoft365::new(oauth()));
            groups.push(Arc::clone(&google));
            groups.push(Arc::clone(&microsoft));
            mailboxes = (Some(google), Some(microsoft));
        }
        Err(err) => tracing::warn!(
            ?err,
            "data and OAuth tools unavailable: the vault cannot be opened"
        ),
    }
    groups.push(Arc::new(EmailProcessor::new(
        mailboxes.0,
        mailboxes.1,
        tool_hosts::email::ApiEmail {
            state: Arc::downgrade(state),
            db: db.clone(),
        },
    )));
    groups
}

/// The channel side of the `messaging` group: the registry, the target
/// check and the adapters of `routes::channels`, and the web chat bridge.
pub(crate) struct ApiMessaging {
    pub(crate) state: std::sync::Weak<AppState>,
    pub(crate) db: PgPool,
}

/// `IN_APP_CHANNELS`.
const IN_APP: [&str; 2] = ["webchat", "api"];
/// `CHAT_INBOX_RESOURCE`.
const CHAT_INBOX: &str = "chat:inbox";

impl MessagingHost for ApiMessaging {
    fn channels(&self) -> Vec<Value> {
        match crate::routes::channels::registry::rows() {
            Value::Array(rows) => rows,
            _ => Vec::new(),
        }
    }

    fn available(&self, kind: &str) -> bool {
        crate::routes::channels::registry::get(kind).is_some_and(|c| c.connected())
    }

    async fn allowed(
        &self,
        user: &str,
        kind: &str,
        target: &str,
    ) -> Result<Result<(), String>, String> {
        if IN_APP.contains(&kind) && !target.is_empty() && target == user {
            return Ok(Ok(()));
        }
        // An in-app target that is not the caller is refused with the same
        // `not_allowed` message as any other.
        let checked = crate::routes::channels::delivery::allowed(&self.db, user, kind, target)
            .await
            .map_err(|e| e.to_string())?;
        Ok(checked.map(|_| ()).map_err(|(_, message)| message))
    }

    async fn send(
        &self,
        user: &str,
        kind: &str,
        target: &str,
        text: &str,
        session: Option<&str>,
    ) -> Result<(), String> {
        if IN_APP.contains(&kind) {
            // `webChatChannel.sendToUser`: only a connection showing the chat page counts.
            let state = self.state.upgrade().ok_or("server is shutting down")?;
            let gw = state
                .gateway()
                .filter(|gw| {
                    gw.connections_by_user(user)
                        .iter()
                        .any(|c| c.resources.contains(CHAT_INBOX))
                })
                .ok_or_else(|| format!("No open chat page for user: {user}"))?;
            gw.hub().publish_event(octipus_agent::hub::NewEvent::new(
                "chat.message",
                "webchat",
                Some(user),
                None,
                json!({
                    "role": "assistant",
                    "content": text,
                    "proactive": true,
                    "messageId": uuid::Uuid::new_v4().to_string(),
                    "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }),
            ));
            return Ok(());
        }
        let msg = crate::routes::channels::registry::Outbound::text(text);
        // A routine's message can be replied to, like its result.
        let routine: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM sessions
              WHERE id::text = $1 AND user_id::text = $2 AND channel_type = 'hook'",
        )
        .bind(session.unwrap_or_default())
        .bind(user)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        let sent = match &routine {
            Some(session) => {
                crate::routes::channels::delivery::deliver_from(
                    &self.db, user, kind, target, &msg, session,
                )
                .await
            }
            None => {
                crate::routes::channels::delivery::deliver(&self.db, user, kind, target, &msg).await
            }
        };
        sent.map(|_| ()).map_err(|(_, message)| message)
    }

    async fn owner_targets(&self, user: &str) -> Result<Vec<(String, String)>, String> {
        // ponytail: verified `channel_identities` rows only, as
        // `delivery::allowed` decides ownership; the legacy JSON bindings
        // join when that check reads them.
        sqlx::query_as::<_, (String, String)>(
            "SELECT channel_type, external_id FROM channel_identities
             WHERE user_id::text = $1 AND verified_at IS NOT NULL AND channel_type = ANY($2)",
        )
        .bind(user)
        .bind(
            crate::routes::channels::delivery::EXTERNAL
                .map(str::to_owned)
                .to_vec(),
        )
        .fetch_all(&self.db)
        .await
        .map_err(|e| e.to_string())
    }

    async fn user_admin(&self, id: &str) -> Result<Option<bool>, String> {
        sqlx::query_scalar::<_, bool>("SELECT is_admin FROM users WHERE id::text = $1")
            .bind(id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn local_users(&self) -> Result<Vec<(String, String, Value)>, String> {
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT id::text, username, channel_bindings::text FROM users WHERE kind = 'local'",
        )
        .fetch_all(&self.db)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|(id, name, b)| {
                    let bindings = b.and_then(|t| serde_json::from_str(&t).ok());
                    (
                        id,
                        name.unwrap_or_default(),
                        bindings.unwrap_or(Value::Null),
                    )
                })
                .collect()
        })
        .map_err(|e| e.to_string())
    }
}

/// The hook runtime when an enabled in-process (wasm) package may hold
/// `tool:before`/`tool:after` (Node's `hooks.has`): `None` costs one query.
/// A package not yet seen by the runtime's sync is synced first, so the
/// first call after an enable cannot slip past its hooks.
async fn hook_runtime(
    state: &Arc<AppState>,
    db: &PgPool,
) -> Result<Option<Arc<crate::plugin_runtime::PluginRuntime>>, String> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM plugin_packages WHERE enabled AND manifest->>'runtime' = 'in-process'
           AND manifest->>'entry' LIKE '%.wasm'",
    )
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    if names.is_empty() {
        return Ok(None);
    }
    let rt = state.plugins().await.map_err(|f| f.to_string())?;
    let known = rt.servers.servers();
    // An enabled package whose entry is missing, or still the disabled one
    // a sync in flight has not replaced, would let this call run unhooked.
    // ponytail: a package that fails to load syncs on every dispatch.
    if names.iter().any(|n| {
        let id = octipus_plugins::registry::server_id(n);
        !known.iter().any(|s| s.id == id && s.enabled && s.connected)
    }) {
        rt.servers
            .sync_with(&rt.svc)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(Some(rt))
}

/// `executeWithMiddleware`'s hook path around `run` (the permission check,
/// approval and handler): the `tool:before` waterfall may rewrite the
/// arguments, deny or answer; `tool:after` may replace a successful result
/// and withholds it when it fails; on any other outcome it only observes.
async fn with_hooks<F, Fut>(
    state: &Arc<AppState>,
    db: &PgPool,
    group: &str,
    name: &str,
    args: Map<String, Value>,
    run: F,
) -> Result<Value, DispatchError>
where
    F: FnOnce(Map<String, Value>) -> Fut,
    Fut: std::future::Future<Output = Result<Value, DispatchError>>,
{
    let Some(rt) = hook_runtime(state, db)
        .await
        .map_err(DispatchError::Failed)?
    else {
        return run(args).await;
    };
    let tool = format!("{group}__{name}");
    let observe = |args: Map<String, Value>, status: &'static str| {
        let (rt, tool) = (Arc::clone(&rt), tool.clone());
        async move {
            if let Err(err) = rt
                .servers
                .tool_after(&rt.svc, &tool, &Value::Object(args), status, None)
                .await
            {
                tracing::warn!(%err, tool, "tool:after hook failed");
            }
        }
    };
    let answered = |args: Map<String, Value>, result: Value| {
        let (rt, tool) = (Arc::clone(&rt), tool.clone());
        async move {
            match rt
                .servers
                .tool_after(
                    &rt.svc,
                    &tool,
                    &Value::Object(args),
                    "success",
                    Some(result.clone()),
                )
                .await
            {
                Ok(next) => next.unwrap_or(result),
                Err(err) => {
                    tracing::error!(%err, tool, "tool:after hook failed — result withheld");
                    json!({ "error": format!("{err}. {group}.{name} ran, but its result was withheld because the hook failed; check the outcome before running it again.") })
                }
            }
        }
    };
    let before = rt
        .servers
        .tool_before(&rt.svc, &tool, Value::Object(args.clone()))
        .await
        .map_err(|e| DispatchError::Failed(e.to_string()))?;
    let args = match before {
        Before::Proceed => args,
        Before::Rewrite(Value::Object(next)) => next,
        Before::Rewrite(_) => {
            return Err(DispatchError::Failed(format!(
                "tool:before must leave {group}.{name} arguments an object"
            )));
        }
        Before::Deny(reason) => {
            observe(args, "denied").await;
            return Err(DispatchError::Failed(format!(
                "Tool {group}.{name} denied by policy: {reason}"
            )));
        }
        Before::Answer(result) => return Ok(answered(args, result).await),
    };
    match run(args.clone()).await {
        Ok(result) => Ok(answered(args, result).await),
        Err(err) => {
            observe(args, "error").await;
            Err(err)
        }
    }
}

/// One direct `POST /api/tools/{id}/tools/{name}/execute` call
/// (src/api/routes/tools.ts): `None` when Node's `findTool` finds nothing
/// (unknown group or function, or a module that is off).
pub(crate) async fn direct_call(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: Turn,
    id: &str,
    name: &str,
    args: Map<String, Value>,
) -> Result<Option<Result<Value, DispatchError>>, String> {
    let runtime = build_runtime(state, native, settings, turn, false).await?;
    let Some(group) = runtime
        .groups
        .iter()
        .find(|g| g.id() == id && g.handlers().iter().any(|h| h.name == name))
        .cloned()
    else {
        return Ok(None);
    };
    Ok(Some(runtime.direct(state, &group, name, args).await))
}

/// Whether `findTool('<id>__<name>')` finds a function (on, registered).
pub(crate) async fn direct_exists(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: Turn,
    id: &str,
    name: &str,
) -> Result<bool, String> {
    Ok(build_groups(state, native, settings, &turn)
        .await?
        .iter()
        .any(|g| g.id() == id && g.handlers().iter().any(|h| h.name == name)))
}

/// `verify_incident`'s shell run: `shell__run` in `turn`'s session, judged as
/// the shell call it is (`getPermissionManager().check` + `routeApprovalFor`)
/// and run only on route `execute`. An ASK is never put to anyone and never
/// waits: it is refused. `before` runs once the route allows the call, just
/// before the command; its error refuses the call.
///
/// # Errors
/// No shell runtime, a refused route, or the run's own failure.
// ponytail: the goal policy's `hostServices` flag is not passed to the run
// (Node's `metadata.hostServices`); the session's environment decides.
pub(crate) async fn run_shell_checked(
    state: &Arc<AppState>,
    turn: Turn,
    args: Map<String, Value>,
    before: impl std::future::Future<Output = Result<(), String>>,
) -> Result<Value, DispatchError> {
    let fail = DispatchError::Failed;
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| fail("native route without a database".into()))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| fail("settings unavailable".into()))?;
    let t = build_runtime(state, native, &settings, turn, false)
        .await
        .map_err(fail)?;
    let group = t
        .groups
        .iter()
        .find(|g| g.id() == "shell")
        .cloned()
        .ok_or_else(|| fail("Registered shell runtime is unavailable".into()))?;
    let agent_id = t.agent_id();
    let selected = t.environment("shell", &agent_id).await.map_err(fail)?;
    let caller = Caller {
        agent_id: agent_id.clone(),
        user_id: t.turn.user_id.clone(),
        session_id: t.turn.session_id.clone(),
        workspace_id: t.turn.workspace_id.clone(),
        role: t.turn.role.clone(),
        root: t.turn.root,
        attended: Some(false),
        trigger: t.turn.trigger.clone(),
        metadata: stage_metadata(&agent_id),
        companion_maintenance: t.companion_maintenance().await,
        flow: None,
        environment: selected.as_ref().map(|s| s.policy.clone()),
        environment_now: t.space.is_none().then(|| t.environment_lookup()),
        space: t.space.clone(),
        permissions: t.permissions(),
    };
    let mut ctx = t.context(agent_id, selected).await.map_err(fail)?;
    let scope = octipus_tools::permissions::Scope {
        user_id: caller.user_id.clone(),
        session_id: caller.session_id.clone(),
        workspace_id: caller.workspace_id.clone(),
        email: false,
        account_authority: caller.trigger != "remote"
            && caller.environment.as_ref().is_some_and(|e| e.account),
    };
    let manifest = group.permissions().iter().find(|p| p.action == "execute");
    let check = octipus_tools::permissions::check(
        &t.db, &t.rules, &scope, "shell", "execute", &args, manifest, true,
    )
    .await
    .map_err(fail)?;
    let call = octipus_tools::middleware::ApprovalCall {
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("run".into()),
        args: Some(args.clone()),
        scoped_args: group.profile_args("run", &args, &ctx),
        ..octipus_tools::middleware::ApprovalCall::default()
    };
    let decision = octipus_tools::middleware::route_approval(
        &t.db,
        &caller,
        &call,
        check.level,
        check.reason,
        check.source,
    )
    .await?;
    if decision.route != octipus_tools::middleware::Route::Execute {
        return Err(DispatchError::NotExecuted(decision.reason.unwrap_or_else(
            || "Shell verification needs current goal execution authority".into(),
        )));
    }
    before.await.map_err(DispatchError::NotExecuted)?;
    ctx.authorization_source = Some(decision.source.unwrap_or_else(|| "policy".into()));
    let _guard = octipus_tools::middleware::CallGuard::new(&mut ctx);
    tokio::task::spawn_blocking(move || group.run("run", &args, &ctx))
        .await
        .map_err(|e| fail(e.to_string()))?
        .map_err(DispatchError::from)
}

/// The turn's tool executor.
///
/// # Errors
/// No database, settings or vault to build the groups from.
pub async fn executor(state: &Arc<AppState>, turn: Turn) -> Result<ToolExecutor, String> {
    executor_with_mode(state, turn, ExecutionMode::default()).await
}

fn refused_executor(email: bool) -> ToolExecutor {
    let reason = crate::routes::tools::EXTENSION_HOOKS_REFUSAL;
    Arc::new(move |name: &str, _args: Value| {
        if email && !octipus_agent::service::EMAIL_TOOLS.contains(&name) {
            return None;
        }
        let error = format!("Tool \"{name}\" refused: {reason}.");
        (name.contains("__") || META_TOOLS.contains(&name)).then(|| {
            Box::pin(async move { Err(error) })
                as futures_util::future::BoxFuture<'static, Result<String, String>>
        })
    })
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ExecutionMode {
    pub email: bool,
    pub unattended: bool,
    pub companion_question: bool,
}

/// Whether the turn may change no file, for as long as it lasts: `/plan` takes
/// effect on the next one. A pipeline stage runs an approved plan, whatever
/// the conversation does meanwhile.
async fn planning(db: &PgPool, turn: &Turn) -> Result<bool, String> {
    if matches!(&turn.agent, AgentRef::Fixed(id) if stage_metadata(id).contains_key("pipelineId")) {
        return Ok(false);
    }
    crate::swarm_ext::plan_mode(db, &turn.session_id).await
}

#[allow(clippy::too_many_lines)] // One closure: routing a name and running it.
pub(crate) async fn executor_with_mode(
    state: &Arc<AppState>,
    turn: Turn,
    mode: ExecutionMode,
) -> Result<ToolExecutor, String> {
    let email = mode.email;
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("settings unavailable")?;
    // Execution environments are resolved by Tools::environment on every
    // call, in-process plugin hooks by `with_hooks`. A trusted JavaScript
    // extension's `octi.hook` never runs here (D14): refused, not skipped.
    if crate::routes::tools::trusted_extensions(native, &settings.service) {
        return Ok(refused_executor(email));
    }
    let planning = planning(&native.db, &turn).await?;
    let caps = crate::routes::topics::media_capabilities(&native.db).await;
    let standalone = crate::root_tools::standalone_web_tools(&native.db, &turn.role, &caps).await;
    let mut tools = build_runtime(state, native, &settings, turn, email).await?;
    tools.apply_mode(mode);
    if tools.turn.asked != Asked::Nobody && !tools.mode.unattended {
        // Here, not with the other groups: monitors and direct calls build
        // those too, and this one is only for a conversation of a person.
        let on = settings.modules_enabled.iter().any(|m| m == "protection");
        let connections = tool_hosts::project_connections::group(
            state,
            native.db.clone(),
            on,
            tools.turn.asked == Asked::Person,
        );
        tools.groups.push(connections);
    }
    let tools = Arc::new(tools);
    Ok(Arc::new(move |name: &str, args: Value| {
        if email && !octipus_agent::service::EMAIL_TOOLS.contains(&name) {
            return None;
        }
        let route = |name: &str| {
            if matches!(name, "request_user_approval" | crate::secret_requests::TOOL)
                || META_TOOLS.contains(&name)
                || name.starts_with("mcp__")
            {
                return Some((None, name.to_owned()));
            }
            let (id, handler) = name.split_once("__")?;
            if crate::root_tools::standalone_web_group(id)
                && (!standalone.contains(name)
                    || matches!(&tools.turn.agent, AgentRef::Fixed(agent)
                        if !crate::root_tools::scoped_to_child(agent, name)))
            {
                return None;
            }
            // Only a handler the group registers: a group leaves its other
            // names to the not-available stub.
            let group = tools
                .groups
                .iter()
                .find(|g| g.id() == id && g.handlers().iter().any(|h| h.name == handler))?;
            Some((Some(Arc::clone(group)), handler.to_owned()))
        };
        // `normalizeToolCallNames`: a near-miss name goes to its canonical
        // tool when that is unambiguous; a tie is only a hint.
        let (group, handler) = if let Some(r) = route(name) {
            r
        } else {
            let route = &route;
            let registered: Vec<String> = tools
                .groups
                .iter()
                .flat_map(|g| {
                    g.handlers()
                        .iter()
                        .map(|h| format!("{}__{}", g.id(), h.name))
                        .filter(move |name| {
                            !crate::root_tools::standalone_web_group(g.id())
                                || route(name).is_some()
                        })
                })
                .collect();
            let names: Vec<&str> = registered.iter().map(String::as_str).collect();
            match octipus_tools::format::resolve_tool_name(name, &names)? {
                octipus_tools::format::NameResolution::Canonical(c) => route(&c)?,
                octipus_tools::format::NameResolution::DidYouMean(hint) => {
                    let error = format!("Unknown tool: {name}. Did you mean \"{hint}\"?");
                    return Some(Box::pin(async move { Err(error) }));
                }
            }
        };
        let tools = Arc::clone(&tools);
        // The resolved `group__handler`, on the `execute_tool` span this
        // runs in (a different span has no such field and ignores it).
        let tool_id = group.as_ref().map(|g| format!("{}__{handler}", g.id()));
        Some(Box::pin(async move {
            if let Some(id) = &tool_id {
                tracing::Span::current()
                    .record("octipus.tool.id", octipus_core::telemetry::short(id));
                // Every way to a tool ends here: its own call, a script's
                // and a near-miss name.
                if planning && octipus_agent::swarm::FILE_CHANGE_TOOLS.contains(&id.as_str()) {
                    return Err(format!(
                        "{id} is unavailable in plan mode: explore and propose, change nothing."
                    ));
                }
            }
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
    let groups = build_groups(state, native, settings, &turn).await?;
    runtime_of(state, native, settings, turn, email, groups).await
}

/// [`Tools`] over `groups`: the turn's workspace segment and space.
async fn runtime_of(
    state: &Arc<AppState>,
    native: &crate::pipeline::Native,
    settings: &crate::pipeline::settings::Settings,
    turn: Turn,
    email: bool,
    groups: Vec<Arc<dyn ToolGroup>>,
) -> Result<Tools, String> {
    let db = native.db.clone();
    // `workspaceSegment`: the personal workspace's stored `files_dir`.
    let segment = match &turn.workspace_id {
        Some(ws) => sqlx::query_scalar::<_, String>(
            "SELECT files_dir FROM workspaces WHERE id::text = $1 AND user_id::text = $2 AND kind <> 'shared'",
        )
        .bind(ws)
        .bind(&turn.user_id)
        .fetch_optional(&db)
        .await
        .map_err(|e| e.to_string())?,
        None => None,
    };
    // `context.space` of a turn in a shared workspace (KI #65): membership,
    // role and room door are read again by the approval route at every call.
    let shared = match &turn.workspace_id {
        Some(ws) => sqlx::query_scalar::<_, bool>(
            "SELECT kind = 'shared' FROM workspaces WHERE id::text = $1",
        )
        .bind(ws)
        .fetch_optional(&db)
        .await
        .map_err(|e| e.to_string())?
        // Not the default workspace's files instead.
        .ok_or("The workspace of this turn is gone")?,
        None => false,
    };
    let space = turn
        .workspace_id
        .clone()
        .filter(|_| shared)
        .map(|workspace_id| octipus_tools::space_route::SpaceScope {
            workspace_id,
            hosts: matches!(
                settings
                    .service
                    .get("federation.mode")
                    .and_then(Value::as_str),
                Some("host" | "both")
            ),
            audience_federated: false,
        });
    let space_run = match &space {
        Some(s) => space_run(state, &db, &turn.user_id, s).await,
        None => None,
    };
    Ok(Tools {
        state: Arc::downgrade(state),
        db,
        rules: Rules::from_setting(Some(&settings.permission_rules)),
        groups,
        segment,
        workspace: crate::routes::tools::workspace_config(&settings.service),
        mode: ExecutionMode {
            companion_question: false,
            unattended: email || matches!(turn.trigger.as_str(), "monitor" | "schedule"),
            email,
        },
        space,
        space_run,
        person_waiting: false,
        turn,
    })
}

/// `context.space` of a space turn: the requester's role and guest folders and
/// the member as git author. `None` (the tools refuse the space turn) when the
/// membership cannot be read.
async fn space_run(
    state: &Arc<AppState>,
    db: &PgPool,
    user_id: &str,
    space: &octipus_tools::space_route::SpaceScope,
) -> Option<octipus_tools::environment::SpaceRun> {
    use crate::routes::spaces::{Read, can, membership};
    let mut c = db.acquire().await.ok()?;
    let m = membership(
        &mut c,
        space.hosts,
        user_id,
        &space.workspace_id,
        Read::default(),
    )
    .await
    .ok()??;
    let who: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT username, email FROM users WHERE id::text = $1")
            .bind(user_id)
            .fetch_optional(&mut *c)
            .await
            .ok()?;
    let may_write = can(Some(&m.role), "run_agent_write");
    // Only a member who may write is handed the token (`openSpaceToolHome`).
    let github_token = if may_write {
        space_github_token(state, &mut c, &space.workspace_id).await
    } else {
        None
    };
    Some(octipus_tools::environment::SpaceRun {
        workspace_id: space.workspace_id.clone(),
        github_token: github_token.map(octipus_tools::environment::Secret),
        may_write,
        author: who.map(|(name, email)| octipus_tools::environment::GitAuthor {
            email: email
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| format!("{name}@users.octipus.invalid")),
            name,
        }),
        guest_folders: m.scope.map(|s| s.folders),
    })
}

/// `spaceGithubToken`: the space secret an owner stored, read straight from
/// the vault (a space secret is never reachable through `{{secret:}}`).
pub(crate) async fn space_github_token(
    state: &Arc<AppState>,
    c: &mut sqlx::PgConnection,
    workspace_id: &str,
) -> Option<String> {
    use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
    let (user_id, value, iv, tag, version): (String, String, String, String, i32) = sqlx::query_as(
        "SELECT user_id::text, encrypted_value, encryption_iv, encryption_auth_tag, key_version
         FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND is_active
           AND name = 'connector_github_access_token' LIMIT 1",
    )
    .bind(workspace_id)
    .fetch_optional(c)
    .await
    .ok()??;
    let keys = state.native.as_ref()?.vault_keys().await.ok()?;
    let ct = VaultCiphertext {
        encrypted_value: value,
        encryption_iv: iv,
        encryption_auth_tag: tag,
        key_version: version,
    };
    keys.decrypt_row(
        VaultKeyRow {
            scope: "space",
            user_id: &user_id,
            workspace_id: Some(workspace_id),
        },
        &ct,
    )
    .ok()
    .map(|d| d.plaintext)
}

/// The tools of a call that no agent loop makes.
async fn hosted_runtime(state: &Arc<AppState>, turn: Turn) -> Result<Tools, String> {
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("settings unavailable")?;
    if crate::routes::tools::trusted_extensions(native, &settings.service) {
        return Err(crate::routes::tools::EXTENSION_HOOKS_REFUSAL.into());
    }
    build_runtime(state, native, &settings, turn, false).await
}

/// What the page of an MCP App asks of its server, judged as a tool call of
/// `turn`: `name` is `mcp_app_call` or `mcp_read_resource`.
pub(crate) async fn app_call(
    state: &Arc<AppState>,
    turn: Turn,
    name: &'static str,
    args: Value,
) -> Result<Value, String> {
    let mut runtime = hosted_runtime(state, turn).await?;
    runtime.person_waiting = true;
    runtime.call_raw(None, name, args, false).await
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
        asked: crate::turn_tools::Asked::Nobody,
        companion_revision: None,
    };
    let runtime = hosted_runtime(state, turn).await?;
    if let Some(server) = server {
        return runtime
            .call_raw(
                None,
                "mcp_call_tool",
                json!({"server_id":server,"tool_name":name,"arguments":args}),
                false,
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
    runtime.call_raw(Some(group), handler, args, false).await
}

/// Run a monitor observation through normal policy with an exact built-in
/// tool name.
pub(crate) async fn monitor_value(
    state: &Arc<AppState>,
    turn: Turn,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let native = state.native.as_ref().ok_or("Monitor storage unavailable")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("Settings unavailable")?;
    if crate::routes::tools::trusted_extensions(native, &settings.service) {
        return Err(crate::routes::tools::EXTENSION_HOOKS_REFUSAL.into());
    }
    let runtime = build_runtime(state, native, &settings, turn, false).await?;
    let (id, name) = name
        .split_once("__")
        .filter(|(id, _)| *id != "monitor")
        .ok_or("Unknown monitor probe")?;
    let group = runtime
        .groups
        .iter()
        .find(|g| g.id() == id)
        .ok_or("Unknown monitor probe")?;
    let raw = args.as_object().ok_or("Missing monitor arguments")?;
    monitor_read(group.as_ref(), name, raw).map_err(|error| error.message().to_owned())?;
    runtime.call_raw(Some(group), name, args, true).await
}

/// Cancelled when the agent is stopped.
fn agent_cancel(state: &Arc<AppState>, agent: &str) -> tokio_util::sync::CancellationToken {
    crate::agent_host::live_manager(state)
        .and_then(|manager| manager.get(agent))
        .map_or_else(tokio_util::sync::CancellationToken::new, |agent| {
            agent.cancelled()
        })
}

fn monitor_read(
    group: &dyn ToolGroup,
    name: &str,
    args: &Map<String, Value>,
) -> Result<(), DispatchError> {
    let handler = group
        .handlers()
        .iter()
        .find(|h| h.name == name)
        .ok_or_else(|| DispatchError::NotExecuted("Unknown monitor probe".into()))?;
    if octipus_tools::monitor::read_only_probe(group, handler, args) {
        return Ok(());
    }
    Err(DispatchError::NotExecuted(
        "Monitor probe must be a declared read-only action".into(),
    ))
}

/// The bridge's name of a plugin package's tool: `mcp__<server>__<tool>`,
/// sanitized, cut to 64 with a hash as `routedTools` cuts it.
fn plugin_tool_name(t: &octipus_plugins::registry::PluginTool) -> String {
    let sanitize = |part: &str| -> String {
        part.encode_utf16()
            .map(|unit| match u8::try_from(unit) {
                Ok(b) if b.is_ascii_alphanumeric() || b == b'_' => char::from(b),
                _ => '_',
            })
            .collect()
    };
    let mut name = format!("mcp__{}__{}", sanitize(&t.server_id), sanitize(&t.name));
    if name.len() > 64 {
        use sha2::Digest as _;
        use std::fmt::Write as _;
        let digest = sha2::Sha256::digest(format!("{}\u{0}{}", t.server_id, t.name));
        let hash = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        name.truncate(55);
        let _ = write!(name, "_{hash:08x}");
    }
    name
}

/// Whether `workspace` is a shared space, whose turns may call no server of the
/// install and so are not told of any. Unreadable: as if it were.
pub(crate) async fn shared(state: &AppState, workspace: Option<&str>) -> bool {
    let Some(workspace) = workspace else {
        return false;
    };
    let Ok(db) = state.db() else {
        return true;
    };
    sqlx::query_scalar::<_, bool>("SELECT kind = 'shared' FROM workspaces WHERE id::text = $1")
        .bind(workspace)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

/// The tools of the running plugin packages, for an agent turn (Node lists
/// them with the bridge's other MCP servers). A runtime that cannot start
/// lists none, and a turn of a shared space may call none.
pub(crate) async fn plugin_specs(
    state: &Arc<AppState>,
    workspace: Option<&str>,
) -> Vec<octipus_models::ToolSpec> {
    if shared(state, workspace).await {
        return Vec::new();
    }
    let Ok(rt) = state.plugins().await else {
        return Vec::new();
    };
    rt.servers
        .tools()
        .into_iter()
        .map(|t| octipus_models::ToolSpec {
            name: plugin_tool_name(&t),
            description: format!("[MCP:{}] {}", t.server_id, t.description),
            parameters: if t.input_schema.is_object() {
                t.input_schema
            } else {
                json!({"type": "object", "properties": {}})
            },
            strict: false,
        })
        .collect()
}

/// The tools that read through the connections of the turn's shared space.
pub(crate) async fn project_connection_specs(
    state: &Arc<AppState>,
    user: &str,
    workspace: Option<&str>,
    may_propose: bool,
) -> Vec<octipus_models::ToolSpec> {
    match state.db() {
        Ok(db) => tool_hosts::project_connections::specs(db, user, workspace, may_propose).await,
        Err(_) => Vec::new(),
    }
}

/// The visible MCP descriptors for one turn, with the same server access
/// check discovery and dispatch use. Credential-bound tools stay deferred.
pub(crate) async fn mcp_specs(
    state: &AppState,
    user: String,
    session: String,
    workspace: Option<String>,
) -> Vec<octipus_models::ToolSpec> {
    let context = ToolContext {
        in_space: shared(state, workspace.as_deref()).await,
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
    fn apply_mode(&mut self, mode: ExecutionMode) {
        // A delegation can ask the owner a question. Execution stays unattended.
        self.mode.companion_question =
            mode.companion_question && !mode.email && !mode.unattended && self.turn.root;
        self.mode.unattended |= mode.unattended;
    }

    /// A plugin package's tool called by this turn's agent, judged as every
    /// other MCP tool of the turn, with the host token a tool call of the
    /// user's own agent gets (`hostCallKind` `agent`: trigger `user`, a session).
    async fn plugin_call(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        authorization: &TurnAuthorization<'_>,
    ) -> Result<Value, ToolError> {
        let not_run = |why: String| ToolError::NotExecuted(why);
        // Before the lookup: the answer would tell which tools exist.
        if let Some(refused) = refused_in_space(name, ctx) {
            return Err(refused);
        }
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| not_run("server is shutting down".into()))?;
        let rt = state.plugins().await.map_err(|f| not_run(f.to_string()))?;
        let tool = rt
            .servers
            .tools()
            .into_iter()
            .find(|t| plugin_tool_name(t) == name)
            .ok_or_else(|| not_run(format!("Unknown direct MCP tool: {name}")))?;
        let t = &self.turn;
        let kind = if t.trigger == "user" && !t.session_id.is_empty() {
            crate::routes::plugin_host::HostCallKind::Agent
        } else {
            crate::routes::plugin_host::HostCallKind::Unattended
        };
        crate::routes::plugin_pages::call_in_turn(
            &state,
            &tool.package,
            &tool.name,
            args,
            &t.user_id,
            t.workspace_id.as_deref(),
            &t.session_id,
            kind,
            |action, declared| async move {
                authorization
                    .authorize_declared(ctx, &action, args, Some(declared))
                    .await
            },
        )
        .await
    }

    /// Where an ASK of this turn's tools goes.
    fn permissions(&self) -> Option<Arc<octipus_agent::permissions::PermissionManager>> {
        self.state.upgrade()?.permission_manager()
    }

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
            email: self.mode.email,
        }
    }

    /// The call's execution environment (`None`: none selected). Vault
    /// bindings are decrypted only for the groups that run a command in it.
    ///
    /// # Errors
    /// `executionEnvironmentFor` refuses (removed, disabled or ambiguous
    /// environment), or the settings, session or vault cannot be read.
    async fn environment(&self, group: &str, agent_id: &str) -> Result<Option<Selected>, String> {
        // `executionEnvironmentFor`: none for a space turn; the space's
        // membership enforcement stays authoritative.
        if self.space.is_some() {
            return Ok(None);
        }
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
        // `metadata.projectPath`: where the environment's tools start. Without
        // an environment, [`Self::context`] resolves it.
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

    async fn ask_secret(
        &self,
        agent_id: &str,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let who = [&*self.turn.user_id, &*self.turn.session_id, agent_id];
        let cancel = agent_cancel(&state, agent_id);
        crate::secret_requests::request(&state, who, args, cancel).await
    }

    /// Whether the turn's environment lets background work ask
    /// (`routeApproval`'s exception for a turn nobody attends).
    async fn background_asks(&self) -> Result<bool, String> {
        let selected = self.environment("mcp", &self.agent_id()).await?;
        Ok(!self.turn.session_id.is_empty()
            && selected.is_some_and(|s| s.policy.background == "ask"))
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
        let cancel = agent_cancel(&state, agent_id);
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
        let secret = name == crate::secret_requests::TOOL;
        if secret || name == "request_user_approval" {
            if self.turn.trigger == "monitor" && self.mode.companion_question && !secret {
                let args = args.as_object().cloned().unwrap_or_default();
                return self.ask_user_approval(&self.agent_id(), &args).await;
            }
            if self.turn.trigger == "monitor" {
                return Err(
                    "This monitor is unattended. Report what still needs the user's approval."
                        .into(),
                );
            }
            if self.mode.unattended && !self.background_asks().await? {
                return Err(
                    "Nobody can answer in this turn. Report what still needs the user's approval."
                        .into(),
                );
            }
            let args = args.as_object().cloned().unwrap_or_default();
            if secret {
                return self.ask_secret(&self.agent_id(), &args).await;
            }
            return self.ask_user_approval(&self.agent_id(), &args).await;
        }
        // A turn that writes to the persona is shown in the chat (`self_changes`).
        let persona = match group {
            Some(g)
                if g.id() == "profiles"
                    && [
                        "update_profile",
                        "add_fact",
                        "remove_fact",
                        "delete_profile",
                    ]
                    .contains(&name) =>
            {
                Some(crate::self_changes::persona_row(&self.db, &self.turn.user_id).await)
            }
            _ => None,
        };
        let out = self.call_raw(group, name, args, false).await;
        if let (Ok(_), Some(before)) = (&out, persona) {
            let (user, session) = (&self.turn.user_id, &self.turn.session_id);
            crate::self_changes::record_persona(&self.db, user, session, before).await;
        }
        if let (Ok(_), Some(group)) = (&out, group) {
            crate::context_turns::note_tool_use(
                &self.turn.session_id,
                group.id(),
                name,
                Some(&self.agent_id()),
            );
        }
        let out = match out {
            Ok(value) if group.is_some() => Ok(self.show(value).await),
            out => out,
        };
        match out {
            Ok(value) => Ok(match self.spill(group, name, &value).await {
                Some(spilled) => octipus_tools::format::strip_binary_blobs(&spilled),
                None => model_text(&Ok(value)),
            }),
            Err(error) => Err(model_text(&Err(ToolError::Failed(error)))),
        }
    }

    /// `takeToolMedia` (tool-executor.ts): the images a native tool's result
    /// carries go to the calling agent's loop when its model takes images
    /// after a tool result; the result itself never carries them.
    async fn show(&self, value: Value) -> Value {
        use octipus_tools::tool_media::TOOL_MEDIA_KEY;
        if value.get(TOOL_MEDIA_KEY).is_none() {
            return value;
        }
        let agent_id = self.agent_id();
        let fs = if self.sees_images().await {
            Some(self.files(agent_id.clone()).await)
        } else {
            None
        };
        let (value, media) = crate::chat_media::take_shown(value, fs.as_ref());
        let asked = media.len();
        let shown = octipus_agent::shown_media::show(&agent_id, media);
        if shown < asked {
            tracing::warn!(
                asked,
                shown,
                "More images than one round of tool calls shows"
            );
        }
        value
    }

    /// Whether the turn's model is shown a tool's images (`seesToolImages`).
    async fn sees_images(&self) -> bool {
        use octipus_tools::vision::VisionToolHost as _;
        let (Some(state), Some(name)) = (self.state.upgrade(), &self.turn.model_name) else {
            return false;
        };
        match crate::install_host::InstallHost::load(&state).await {
            Ok(host) => octipus_tools::vision::sees_tool_images(
                host.agent_row(name).await.as_ref(),
                host.image_input().as_deref(),
            ),
            Err(err) => {
                tracing::warn!(%err, "A tool's images are not shown to the model");
                false
            }
        }
    }

    /// The files of the calling agent's vision and browser tools.
    async fn files(&self, agent_id: String) -> Result<octipus_tools::WorkspaceFs, String> {
        let selected = self.environment("vision", &agent_id).await?;
        let ctx = self.context(agent_id, selected).await?;
        octipus_tools::WorkspaceFs::for_agent(&self.workspace, &ctx)
    }

    /// `spillToolOutput` / `spillMcpResult` (tool-executor.ts): an oversized
    /// result is saved to the workspace and the model gets a head, a tail and
    /// the path; `None` when it fits or could not be saved (the caller then
    /// truncates, as Node does).
    // ponytail: the id is synthesized (the executor hook carries no
    // tool-call id), no untrusted envelope, and an MCP result's limit is the
    // default, not the server's `maxResultChars`; thread the id and the
    // bridge's limit through if those matter.
    async fn spill(
        &self,
        group: Option<&Arc<dyn ToolGroup>>,
        name: &str,
        value: &Value,
    ) -> Option<String> {
        use octipus_tools::spill::{DEFAULT_MCP_MAX_RESULT_CHARS, THRESHOLD};
        let mcp = group.is_none() && name.starts_with("mcp__");
        let limit = if mcp {
            DEFAULT_MCP_MAX_RESULT_CHARS
        } else {
            THRESHOLD
        };
        let raw = octipus_tools::format::sanitize_tool_output(
            &octipus_tools::format::strip_work_stream_meta(value.clone()),
        );
        // UTF-8 bytes are never fewer than UTF-16 units.
        if raw.len() <= limit {
            return None;
        }
        let agent_id = self.agent_id();
        let selected = self
            .environment(group.map_or("mcp", |g| g.id()), &agent_id)
            .await
            .ok()?;
        let ctx = self.context(agent_id, selected).await.ok()?;
        let fs = octipus_tools::WorkspaceFs::for_agent(&self.workspace, &ctx).ok();
        let id = format!("{name}-{}", uuid::Uuid::new_v4().simple());
        if mcp {
            octipus_tools::spill::spill_mcp_result(&raw, &id, fs.as_ref(), limit, None)
        } else {
            octipus_tools::spill::spill_tool_output(&raw, &id, fs.as_ref()?, None)
        }
    }

    /// The direct API call's `buildAgentContext` (`attended: false`,
    /// `metadata.source: mcp-bridge`, no flow guard) with the account's
    /// execution environment resolved as for a turn.
    async fn direct(
        &self,
        state: &Arc<AppState>,
        group: &Arc<dyn ToolGroup>,
        name: &str,
        args: Map<String, Value>,
    ) -> Result<Value, DispatchError> {
        let t = &self.turn;
        let agent_id = self.agent_id();
        let selected = self
            .environment(group.id(), &agent_id)
            .await
            .map_err(DispatchError::Failed)?;
        let mut metadata = Map::new();
        metadata.insert("source".into(), Value::from("mcp-bridge"));
        metadata.insert("isSystemUser".into(), Value::Bool(t.user_id == "system"));
        let caller = Caller {
            agent_id: agent_id.clone(),
            user_id: t.user_id.clone(),
            session_id: t.session_id.clone(),
            workspace_id: t.workspace_id.clone(),
            role: t.role.clone(),
            root: t.root,
            attended: Some(false),
            trigger: t.trigger.clone(),
            metadata,
            // No session: no companion grant can apply.
            companion_maintenance: None,
            // Node's `/api/tools` runs `BaseTool` alone: no flow guard.
            flow: None,
            environment: selected.as_ref().map(|s| s.policy.clone()),
            environment_now: self.space.is_none().then(|| self.environment_lookup()),
            space: self.space.clone(),
            permissions: self.permissions(),
        };
        let ctx = self
            .context(agent_id, selected)
            .await
            .map_err(DispatchError::Failed)?;
        with_hooks(state, &self.db, group.id(), name, args, |args| async move {
            dispatch(&self.db, &self.rules, group, name, &args, &caller, &ctx).await
        })
        .await
    }

    /// The handlers' `ToolContext` of one call.
    ///
    /// # Errors
    /// The session's project folder is refused or missing.
    async fn context(
        &self,
        agent_id: String,
        selected: Option<Selected>,
    ) -> Result<ToolContext, String> {
        let t = &self.turn;
        let manager = self
            .state
            .upgrade()
            .and_then(|s| crate::agent_host::live_manager(&s));
        let egress_role_chain = manager
            .as_ref()
            .map(|m| m.ancestor_roles(&agent_id))
            .unwrap_or_default();
        // The turn the call belongs to: the images and speech it makes are
        // filed under it.
        let run_id = manager
            .as_ref()
            .and_then(|m| m.get(&agent_id))
            .and_then(|a| a.context().run_id);
        let stage = stage_metadata(&agent_id);
        // A lane stage's tools work in its worktree; the environment's
        // folders still bound it (`WorkspaceFs::for_environment`). Then the
        // session's project, read on every call like the environment.
        let project_path = match (stage.get("projectPath").and_then(Value::as_str), &selected) {
            (Some(tree), _) => Some(tree.to_owned()),
            (None, Some(s)) => s.project_path.clone(),
            (None, None) if self.space.is_some() || t.session_id.is_empty() => None,
            (None, None) => {
                let app = self.state.upgrade().ok_or("server is shutting down")?;
                let ws = t.workspace_id.as_deref();
                crate::project_folder::of_session(&app, &t.user_id, ws, &t.session_id).await?
            }
        };
        Ok(ToolContext {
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
            run_id,
            // The spawn chain's roles (`egressRoleChain`): a root or REST
            // worker has no ancestors; a spawned worker judges under all.
            egress_role_chain,
            remote_trigger: t.trigger == "remote",
            trigger: t.trigger.clone(),
            companion_authority_revision: t.companion_revision,
            // A personal turn has no federated audience.
            audience_federated: false,
            account_authority: selected
                .as_ref()
                .is_some_and(|s| s.policy.account && t.trigger != "remote"),
            host_services: selected.as_ref().is_some_and(|s| {
                s.environment.backend == octipus_tools::environment::Backend::Host
                    && s.policy.host_services
            }),
            project_path,
            environment: selected.map(|s| s.environment),
            in_space: self.space.is_some(),
            space: self.space_run.clone(),
            pipeline_id: stage
                .get("pipelineId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            node_key: stage
                .get("nodeKey")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..ToolContext::default()
        })
    }

    async fn call_raw(
        &self,
        group: Option<&Arc<dyn ToolGroup>>,
        name: &str,
        args: Value,
        monitor_probe: bool,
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
            attended: if self.person_waiting {
                Some(true)
            } else {
                self.mode.unattended.then_some(false)
            },
            trigger: t.trigger.clone(),
            metadata: stage_metadata(&agent_id),
            companion_maintenance: self.companion_maintenance().await,
            flow: Some(self.flow_mode().await),
            environment: selected.as_ref().map(|s| s.policy.clone()),
            environment_now: self.space.is_none().then(|| self.environment_lookup()),
            space: self.space.clone(),
            permissions: self.permissions(),
        };
        let ctx = self.context(agent_id, selected).await?;
        if let Some(group) = group {
            let state = self.state.upgrade().ok_or("server is shutting down")?;
            let local_filesystem = group.id() == "filesystem"
                && ctx
                    .environment
                    .as_ref()
                    .is_none_or(|env| env.backend != octipus_tools::environment::Backend::Ssh);
            let agent = local_filesystem
                .then(|| crate::agent_host::live_manager(&state)?.get(&ctx.agent_id))
                .flatten();
            let exact = (monitor_probe && group.id() == "browser-ext" && name == "observe")
                .then(|| args.clone());
            return with_hooks(
                &state,
                &self.db,
                group.id(),
                name,
                args,
                |args| async move {
                    if monitor_probe {
                        // A hook can rewrite arguments that select the actual
                        // permission action or the tab a browser probe reads.
                        monitor_read(group.as_ref(), name, &args)?;
                        if exact.is_some_and(|original| args != original) {
                            return Err(DispatchError::NotExecuted(
                                "A browser monitor requires its exact saved arguments".into(),
                            ));
                        }
                    }
                    let result =
                        dispatch(&self.db, &self.rules, group, name, &args, &caller, &ctx).await;
                    if let (Ok(value), Some(handle)) = (&result, agent) {
                        for change in file_changes(name, value) {
                            handle.file_changed();
                            handle
                                .emit(octipus_agent::agent_manager::AgentEventKind::Action, change);
                        }
                    }
                    result
                },
            )
            .await
            .map_err(|error| error.message().to_owned());
        }
        let authorization = TurnAuthorization {
            db: &self.db,
            rules: &self.rules,
            caller: &caller,
        };
        let result = if name.starts_with("mcp__plugin_") {
            self.plugin_call(name, &args, &ctx, &authorization).await
        } else {
            bridge()
                .dispatch(name, &args, &ctx, &authorization, false)
                .await
        };
        // What a server answers is text from outside, as a web page is, also
        // when it answers with an error.
        let answered = !matches!(result, Err(ToolError::NotExecuted(_)));
        if answered && caller.flow.is_some() {
            octipus_tools::flow_guard::observe(
                &self.db,
                &caller.session_id,
                "mcp",
                name,
                Some(&args),
            )
            .await;
        }
        result.map_err(|error| error.message().to_owned())
    }
}

/// Built-in filesystem mutations report resolved paths. Model input can differ
/// when a tool redirects the write into the session's output folder.
fn file_changes(name: &str, result: &Value) -> impl Iterator<Item = Value> {
    let paths: &[(&str, &str)] = match name {
        "write_file" => &[("path", "write")],
        "edit_file" | "append_file" => &[("path", "edit")],
        "delete_file" => &[("path", "delete")],
        "copy_file" => &[("destination", "write")],
        "move_file" => &[("source", "delete"), ("destination", "write")],
        _ => &[],
    };
    paths.iter().filter_map(move |(key, action)| {
        let path = result.get(key)?.as_str()?;
        (result["success"] == true && std::path::Path::new(path).is_absolute())
            .then(|| json!({"type": "file_change", "path": path, "action": action}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chromium_egress_guards_private_addresses_without_operator_policy() {
        use octipus_tools::egress_proxy::{ProxyOptions, policy_refusal, vet};
        use std::net::IpAddr;

        let public = IpAddr::from([93, 184, 216, 34]);
        let make_proxy = |policy| {
            let judge = chromium_judge(policy, "browser", "browser", None);
            ProxyOptions {
                decide: Arc::new(move |target| judge.refuses(&ToolContext::default(), target)),
                resolve: Arc::new(move |host| {
                    Box::pin(async move {
                        let address = if host == "private.invalid" {
                            IpAddr::from([127, 0, 0, 1])
                        } else {
                            public
                        };
                        Ok(vec![address])
                    })
                }),
                is_private: octipus_models::ssrf::is_private_ip,
            }
        };
        let proxy = make_proxy(None);
        assert!(policy_refusal(&proxy, "public.invalid", 443, "https").is_none());
        assert_eq!(vet(&proxy, "public.invalid", 443).await, Ok(public));
        let Err((status, _)) = vet(&proxy, "private.invalid", 443).await else {
            panic!("The proxy allowed a private address");
        };
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        let policy = EgressPolicy {
            default: "deny".into(),
            ..EgressPolicy::default()
        };
        let proxy = make_proxy(Some(&policy));
        assert!(policy_refusal(&proxy, "public.invalid", 443, "https").is_some());
    }

    /// KI #67: an agent turn reaches a plugin package's tool under the name
    /// Node's bridge gives it, cut and hashed past 64 characters.
    #[test]
    fn plugin_tools_are_named_as_the_bridge_names_them_issue67() {
        let tool = |server: &str, name: &str| octipus_plugins::registry::PluginTool {
            server_id: server.into(),
            package: server.trim_start_matches("plugin-").into(),
            name: name.into(),
            effect: "read".into(),
            description: String::new(),
            input_schema: Value::Null,
        };
        assert_eq!(
            plugin_tool_name(&tool("plugin-host-demo", "list.items")),
            "mcp__plugin_host_demo__list_items"
        );
        let long = plugin_tool_name(&tool(
            "plugin-a-very-long-package-name-for-testing",
            "and_a_long_tool_name_too",
        ));
        assert_eq!(long.len(), 64);
        assert!(
            long.starts_with("mcp__plugin_a_very_long_package_name_for_testing__and_a_"),
            "{long}"
        );
    }

    /// Known issue #5: a stage worker's calls carry its pipeline and item,
    /// so the open-question gate holds that item only; the scope ends with
    /// the stage.
    #[test]
    fn stage_workers_carry_their_item_issue5() {
        assert!(stage_metadata("agent-issue5").is_empty());
        {
            let _scope = stage_scope("agent-issue5", "pipe-1", Some("item-1"), None, None);
            let meta = stage_metadata("agent-issue5");
            assert_eq!(meta["pipelineId"], "pipe-1");
            assert_eq!(meta["itemId"], "item-1");
            assert!(!meta.contains_key("projectPath"));
            assert!(!meta.contains_key("nodeKey"));
            let _node = stage_scope("agent-issue5-c", "pipe-1", None, None, Some(("n", "a1")));
            let meta = stage_metadata("agent-issue5-c");
            assert_eq!(
                (meta["nodeKey"].as_str(), meta["attemptId"].as_str()),
                (Some("n"), Some("a1"))
            );
            let _bare = stage_scope("agent-issue5-b", "pipe-1", None, None, None);
            assert!(!stage_metadata("agent-issue5-b").contains_key("itemId"));
        }
        assert!(stage_metadata("agent-issue5").is_empty());
        assert!(stage_metadata("agent-issue5-b").is_empty());
    }

    /// `toolOffMessage` / `isToolOn`: `build_groups` drops the groups of a
    /// module that is off, so a turn or a direct call never reaches them.
    #[test]
    fn module_groups_are_gated_and_core_groups_are_not() {
        use crate::routes::tool_registry::{is_tool_on, modules_on};
        let off = modules_on(&[]);
        for id in [
            "filesystem",
            "shell",
            "git",
            "github",
            "browser",
            "websearch",
            "imagegen",
            "vision",
            "knowledge",
            "tasks",
            "data",
            "notes",
            "plan",
            "scheduling",
            "task_state",
            "docker",
            "monitor",
            "google-workspace",
            "microsoft365",
        ] {
            assert!(is_tool_on(id, &off), "{id}");
        }
        for (id, module) in [
            ("mail", "mail"),
            ("profiles", "people"),
            ("messaging", "channels"),
        ] {
            assert!(!is_tool_on(id, &off), "{id}");
            assert!(is_tool_on(id, &modules_on(&[module.to_owned()])), "{id}");
        }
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
