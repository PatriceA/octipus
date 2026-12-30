//! The `knowledge` tool group (`src/tools/knowledge/index.ts`): bundled
//! product docs ([`crate::product_docs`]), the knowledge base over
//! `embeddings` (search, read, verify, stats, cleanup; `requires:
//! ['embedding']`) and the authored link graph over `knowledge_links`
//! (link, backlinks, traverse; `src/core/knowledge/graph.ts`).
//!
//! Not ported yet (docs/handoffs/11a4c485.md):
//! - the query embedding is the caller's ([`Knowledge::with_query_embedding`],
//!   `generateEmbedding(query, 'query')`); without one, or when it fails, a
//!   `semantic` search answers `[]` and `hybrid`/`graph` rank keyword-only,
//!   Node's answers when its embedding provider fails;
//! - `index_file` / `index_directory` (`FileIndexer`) index through the
//!   caller's document embedder ([`Knowledge::with_indexer`]); without one
//!   they refuse while the capability is on;
//! - `filterRelevance` is the caller's decision
//!   ([`Knowledge::with_relevance`]); without one every hit is kept, Node's
//!   answer when no decision model is available;
//! - `readKnowledge` raises the session's protection level for `doc:` hits
//!   through the shared [`SessionLevels`] ([`Knowledge::with_session_levels`]);
//! - repository scoping (`resolveRepoScope`) reads the caller's repo
//!   registry ([`Knowledge::with_repos`], octipus-api's `load_repo_graph`);
//!   without one repository rows are not searched (`allowedRepoIds: []`)
//!   and a `repos` argument is refused;
//! - a turn in a shared space searches, reads, verifies, cleans and links
//!   the space's knowledge (`agentKnowledgeScope`, a guest only their
//!   folders); a context flagged `in_space` without its [`SpaceRun`] is
//!   refused.
//!
//! [`SessionLevels`]: crate::session_level::SessionLevels
//! [`SpaceRun`]: crate::environment::SpaceRun
//!
//! Deliberate fix over Node (docs/plans/octipus-known-issues.md):
//! - #10: a malformed user id, entity id or entry id finds nothing or is
//!   refused with a plain message, and a database failure answers a plain
//!   message; Node throws Drizzle's `Failed query: …` with the SQL.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, SecondsFormat, Utc};
use octipus_models::js::{number_to_string, utf16_to_byte};
use octipus_rag::{
    GuestKnowledge, KnowledgeScope, LINKED_ENTITIES, SearchResult, SearchScope, link_rule,
    push_scope_predicate, slugify, workspace_rule,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder};

use crate::permissions::{Level, Permission};
use crate::product_docs::{self, ProductDocs};
use crate::profiles::is_uuid;
use crate::session_level::{SessionLevels, effective};
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "knowledge";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "search",
        description: "Search the knowledge base using hybrid (semantic + keyword) search",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "index",
        description: "Index workspace files and directories into the knowledge base",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "link",
        description: "Create explicit edges between knowledge entities",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// `capabilityOffMessage('embedding')`.
pub const EMBEDDING_OFF: &str = "Search & memory is not configured on this install: it needs an embedding model. An admin sets it up on the Topics page. This is not available; do not retry.";

/// The functions gated on the `embedding` capability.
const NEEDS_EMBEDDING: &[&str] = &[
    "knowledge_stats",
    "search_knowledge",
    "read_knowledge",
    "index_file",
    "index_directory",
    "cleanup_knowledge",
    "verify_knowledge",
];

const SPACE_REFUSAL: &str =
    "The knowledge tools are not available in a shared space on this backend yet.";
/// `assertSpaceCan(space, 'write')` for a member without write rights.
/// ponytail: Node names the role ("Your role (commenter) cannot write…");
/// `SpaceRun` carries only `may_write`. Node's route approval refuses first.
const SPACE_READ_ONLY: &str = "Your role cannot write in this space";
const QUERY_FAILED: &str = "Knowledge query failed.";
const MAX_NODES: usize = 200;

/// `linkScope` of a space (`$1`: its workspace id). A guest (S6) sees only
/// edges between notes of their folders and their notes' unresolved links;
/// their folder slugs (`guestNoteFolders`) are bound at `$<folders_at>`.
fn space_link_scope(folders_at: usize, guest: Option<&[String]>) -> (String, Option<Vec<String>>) {
    let Some(folders) = guest else {
        return ("workspace_id = $1::uuid".into(), None);
    };
    let mut slugs: Vec<String> = Vec::new();
    for f in folders.iter().map(|f| slugify(f)) {
        if !f.is_empty() && !slugs.contains(&f) {
            slugs.push(f);
        }
    }
    let mine = format!(
        "(SELECT gn.id FROM notes gn WHERE gn.workspace_id = $1::uuid AND EXISTS (SELECT 1 FROM unnest(${folders_at}::text[]) gf WHERE gn.slug = gf OR starts_with(gn.slug, gf || '/')))"
    );
    (
        format!(
            "workspace_id = $1::uuid AND from_type = 'note' AND from_id IN {mine} AND (to_id IS NULL OR (to_type = 'note' AND to_id IN {mine}))"
        ),
        Some(slugs),
    )
}

/// The one kind of link end that has no row of its own.
const ROWLESS_KIND: &str = "tag";

/// Whether a link's end can be of type `kind`.
fn link_kind(kind: &str) -> bool {
    kind == "profile" || kind == ROWLESS_KIND || LINKED_ENTITIES.iter().any(|(k, _, _)| *k == kind)
}

/// One `knowledge_links` row as the graph reads it.
const LINK_ROW: &str = "json_build_object('id', id, 'fromType', from_type, 'fromId', from_id,
    'toType', to_type, 'toId', to_id, 'linkType', link_type, 'label', label, 'origin', origin)::text";

/// `generateEmbedding(query, 'query')`: the query embedded by the model bound
/// to the `embedding` topic, its query prefix prepended (`Err`: the provider
/// failed). The `octipus_models::embed` client with the install's host.
pub type QueryEmbedding =
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<f64>, String>> + Send>> + Send + Sync;

/// `decide(RELEVANCE_SITE, state, questions)` (src/models/decision.ts): the
/// answers by question key, `None` when no decision model is available or
/// the decision failed.
pub type RelevanceDecision = dyn Fn(Value, Value) -> Pin<Box<dyn Future<Output = Option<Map<String, Value>>> + Send>>
    + Send
    + Sync;

/// `embedBatch(texts, 'document')`: one result per text, in order.
pub type BatchEmbedding = dyn Fn(Vec<String>) -> Pin<Box<dyn Future<Output = Vec<Result<Vec<f64>, String>>> + Send>>
    + Send
    + Sync;

/// The L0 abstract of one chunk (`generateAbstracts`' model call).
pub type Summarize =
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync;

/// What `index_file` / `index_directory` write with: the `embedding`
/// topic's model and its document embedder, and the abstract model
/// (`None`: rows keep no abstract until a later backfill).
pub struct FileIndexer {
    pub model: octipus_rag::EmbeddingModel,
    pub embed: Arc<BatchEmbedding>,
    pub summarize: Option<Arc<Summarize>>,
}

/// One visible repository of `loadRepoGraph({ userId, workspaceId })`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRepo {
    pub id: String,
    pub name: String,
    pub root_path: String,
}

/// `loadRepoGraph({ userId, workspaceId }).repos` (`Err`: the message).
pub type RepoList = dyn Fn(
        String,
        Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VisibleRepo>, String>> + Send>>
    + Send
    + Sync;

/// relevance.ts `DROP_BELOW`.
const DROP_BELOW: f64 = 0.2;

/// The `knowledge` group.
pub struct Knowledge {
    db: PgPool,
    docs: ProductDocs,
    /// The `embedding` capability is on (an install model bound to the topic).
    embedding: bool,
    query_embedding: Option<Arc<QueryEmbedding>>,
    relevance: Option<Arc<RelevanceDecision>>,
    levels: Option<Arc<SessionLevels>>,
    /// `workspace.rootPath` for a space's files root (guest scope) and the
    /// indexing sandbox.
    workspace: Option<WorkspaceConfig>,
    indexer: Option<Arc<FileIndexer>>,
    repos: Option<Arc<RepoList>>,
    handlers: Vec<Handler>,
}

impl Knowledge {
    /// `docs_root` is the install's `docs/`; `embedding` is the capability.
    #[must_use]
    pub fn new(db: PgPool, docs_root: PathBuf, embedding: bool) -> Self {
        Self {
            db,
            docs: ProductDocs::new(docs_root),
            embedding,
            query_embedding: None,
            relevance: None,
            levels: None,
            workspace: None,
            indexer: None,
            repos: None,
            handlers: handlers(),
        }
    }

    /// The group with the query embedding `semantic`, `hybrid` and `graph`
    /// searches rank by.
    #[must_use]
    pub fn with_query_embedding(mut self, embed: Arc<QueryEmbedding>) -> Self {
        self.query_embedding = Some(embed);
        self
    }

    /// The group with `filterRelevance`'s decision.
    #[must_use]
    pub fn with_relevance(mut self, decide: Arc<RelevanceDecision>) -> Self {
        self.relevance = Some(decide);
        self
    }

    /// The group raising the session's protection level for the documents
    /// its hits come from (`readKnowledge`), shared with the other tool hosts.
    #[must_use]
    pub fn with_session_levels(mut self, levels: Arc<SessionLevels>) -> Self {
        self.levels = Some(levels);
        self
    }

    /// The install's workspace configuration (a space's files root).
    #[must_use]
    pub fn with_workspace(mut self, config: WorkspaceConfig) -> Self {
        self.workspace = Some(config);
        self
    }

    /// The group indexing files with `indexer`.
    #[must_use]
    pub fn with_indexer(mut self, indexer: FileIndexer) -> Self {
        self.indexer = Some(Arc::new(indexer));
        self
    }

    /// The group scoping searches to the user's visible repositories.
    #[must_use]
    pub fn with_repos(mut self, repos: Arc<RepoList>) -> Self {
        self.repos = Some(repos);
        self
    }

    /// `resolveRepoScope(reposArg, userId, workspaceId)`: repository rows
    /// limited to the visible repositories, `repos` narrowing to those named.
    async fn repo_scope(
        &self,
        repos_arg: Option<&str>,
        ctx: &ToolContext,
    ) -> Result<SearchScope, ToolError> {
        let refs: Vec<&str> = repos_arg
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let none = SearchScope {
            allowed_repo_ids: Some(Vec::new()),
            ..SearchScope::default()
        };
        let Some(list) = &self.repos else {
            if refs.is_empty() {
                return Ok(none);
            }
            return Err(ToolError::Failed(
                "Repository-scoped knowledge search is not available on this backend yet; omit repos.".into(),
            ));
        };
        if ctx.user_id.is_empty() {
            if refs.is_empty() {
                return Ok(none);
            }
            return Err(ToolError::Failed(
                "Repository-scoped search requires an authenticated user".into(),
            ));
        }
        let repos = list(ctx.user_id.clone(), ctx.workspace_id.clone())
            .await
            .map_err(ToolError::Failed)?;
        let mut ids: Vec<String> = Vec::new();
        for r in refs {
            let id = resolve_repo(&repos, r)?.ok_or_else(|| {
                ToolError::Failed(format!(
                    "Unknown or unavailable repository \"{r}\". Call list_repos and use its id or path."
                ))
            })?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(SearchScope {
            allowed_repo_ids: Some(repos.into_iter().map(|r| r.id).collect()),
            repo_ids: ids,
            ..SearchScope::default()
        })
    }

    fn workspace_config(&self) -> WorkspaceConfig {
        self.workspace.clone().unwrap_or(WorkspaceConfig {
            root_path: String::new(),
            additional_paths: Vec::new(),
            session_folders: true,
        })
    }

    /// `workspaceFor(context)`: the agent's workspace sandbox, its root created.
    fn index_sandbox(&self, ctx: &ToolContext) -> Result<WorkspaceFs, ToolError> {
        let fs =
            WorkspaceFs::for_agent(&self.workspace_config(), ctx).map_err(ToolError::Failed)?;
        fs.ensure_root()
            .map_err(|e| ToolError::Failed(format!("{e}")))?;
        Ok(fs)
    }

    async fn index_file(
        &self,
        indexer: &FileIndexer,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let fs = self.index_sandbox(ctx)?;
        let path = js_string(args.get("path").unwrap_or(&Value::Null));
        let safe = outside_refusal(&fs, &path)?;
        if octipus_rag::is_code_file(&safe) {
            return Ok(json!({ "indexed": false, "error": octipus_rag::CODE_NOT_INDEXED_MESSAGE }));
        }
        let owner = agent_owner(ctx)?;
        let chunks = index_file_at(&self.db, indexer, &owner, &safe)
            .await
            .map_err(ToolError::Failed)?;
        Ok(json!({ "indexed": true, "chunks": chunks, "path": safe }))
    }

    async fn index_directory(
        &self,
        indexer: &FileIndexer,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let patterns: Vec<String> = truthy_text(args, "patterns")
            .unwrap_or_else(|| "**/*.md,**/*.txt".into())
            .split(',')
            .map(|p| p.trim().to_owned())
            .collect();
        let fs = self.index_sandbox(ctx)?;
        let path = js_string(args.get("path").unwrap_or(&Value::Null));
        let dir = outside_refusal(&fs, &path)?;
        let owner = agent_owner(ctx)?;
        Ok(index_directory_at(&self.db, indexer, &owner, &fs, &dir, &patterns).await)
    }

    fn scope(&self, ctx: &ToolContext) -> Result<KnowledgeScope, ToolError> {
        agent_knowledge_scope(ctx, self.workspace.as_ref())
    }

    /// `filterRelevance`: drops only confidently irrelevant passages; an
    /// unavailable or uncertain decision keeps every hit.
    async fn filter_relevance(&self, query: &str, results: Vec<SearchResult>) -> Vec<SearchResult> {
        let Some(decide) = &self.relevance else {
            return results;
        };
        if results.len() < 2 {
            return results;
        }
        let (passages, questions) = relevance_request(&results);
        let Some(answers) =
            decide(json!({ "query": query, "passages": passages }), questions).await
        else {
            return results;
        };
        results
            .into_iter()
            .enumerate()
            .filter(|(i, _)| keeps(answers.get(&format!("p{}", i + 1))))
            .map(|(_, r)| r)
            .collect()
    }

    /// `readKnowledge(sessionId, hits)`: the session was handed these hits;
    /// chunks of a document (`doc:<id>`) raise it to the document's level,
    /// a document gone since (or levels that cannot be read) to unclear.
    async fn read_knowledge<'a>(
        &self,
        session_id: &str,
        source_ids: impl Iterator<Item = &'a str>,
    ) {
        let Some(levels) = &self.levels else { return };
        if session_id.is_empty() {
            return;
        }
        let mut ids: Vec<String> = Vec::new();
        for id in source_ids.filter_map(|s| s.strip_prefix("doc:")) {
            if !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
        if ids.is_empty() {
            return;
        }
        let uuids: Vec<String> = ids.iter().filter(|id| is_uuid(id)).cloned().collect();
        let stored: Result<Vec<(String, Option<i16>)>, sqlx::Error> = if uuids.is_empty() {
            Ok(Vec::new())
        } else {
            sqlx::query_as(
                "SELECT id::text, protection_level FROM documents WHERE id = ANY($1::uuid[])",
            )
            .bind(&uuids)
            .fetch_all(&self.db)
            .await
        };
        match stored {
            Ok(rows) => {
                let level = ids
                    .iter()
                    .map(|id| {
                        effective(
                            rows.iter()
                                .find(|(found, _)| found.eq_ignore_ascii_case(id))
                                .and_then(|(_, l)| l.map(i64::from)),
                        )
                    })
                    .max();
                levels.raise(session_id, level);
            }
            Err(err) => {
                tracing::warn!(%err, session_id, documents = ids.len(), "protection level: document levels unreadable — the session counts as holding unclear content");
                levels.raise(session_id, None);
            }
        }
    }

    /// The query's vector, `None` for a keyword search or when embedding
    /// fails (logged, as Node's search logs it and degrades).
    async fn query_vector(&self, mode: &str, query: &str) -> Option<Vec<f64>> {
        if mode == "keyword" {
            return None;
        }
        match (self.query_embedding.as_ref()?)(query.to_owned()).await {
            Ok(v) if !v.is_empty() => Some(v),
            Ok(_) => {
                tracing::error!("knowledge: embedding provider returned an empty vector");
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "knowledge: query embedding failed, degrading");
                None
            }
        }
    }
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let h = |name,
             description,
             permission_action,
             params: &[(&str, &str, &str, bool, Option<Value>)]| Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action,
    };
    let mut verify = h(
        "verify_knowledge",
        "Mark knowledge entries as still true as of now, after you have checked them against a current source. Retrieval down-ranks an entry the longer it has been since it was written or last verified, and search results report that age — this is how a fact that is still correct gets its standing back. Only call it for entries you actually confirmed; verifying something you did not check makes stale knowledge look fresh, which is worse than leaving it old.",
        "index",
        &[("ids", "array", "Entry ids from search results", true, None)],
    );
    verify.parameters["properties"]["ids"]["items"] = json!({ "type": "string" });
    vec![
        h(
            "search_product_docs",
            "Search the bundled Octipus manual locally by keywords. No model, embeddings or knowledge database required. Returns source files and lines; read_product_doc retrieves more context.",
            "search",
            &[
                (
                    "query",
                    "string",
                    "Keywords about Octipus setup, configuration or features",
                    true,
                    None,
                ),
                (
                    "limit",
                    "number",
                    "1–10 results (default 5)",
                    false,
                    Some(json!(5)),
                ),
            ],
        ),
        h(
            "read_product_doc",
            "Read source lines from a bundled Octipus manual file returned by search_product_docs. Cannot read user files or arbitrary filesystem paths.",
            "search",
            &[
                (
                    "path",
                    "string",
                    "Relative documentation file from search_product_docs",
                    true,
                    None,
                ),
                (
                    "line",
                    "number",
                    "Start line (default 1)",
                    false,
                    Some(json!(1)),
                ),
                (
                    "max_lines",
                    "number",
                    "1–120 lines (default 60)",
                    false,
                    Some(json!(60)),
                ),
            ],
        ),
        h(
            "knowledge_stats",
            "Get detailed knowledge base statistics including entry counts by source type, age distribution, content metrics, and abstract coverage.",
            "search",
            &[],
        ),
        h(
            "search_knowledge",
            "Search the knowledge base using hybrid search (combines semantic similarity with keyword matching). Returns abstracts — use read_knowledge to get full content. Results are filtered to those with meaningful relevance; an empty list means no relevant knowledge exists.",
            "search",
            &[
                ("query", "string", "The search query", true, None),
                (
                    "limit",
                    "number",
                    "Max results to return (default: 5)",
                    false,
                    Some(json!(5)),
                ),
                (
                    "purpose",
                    "string",
                    "Filter by row purpose: document, note (notes the user wrote), lesson (notes written by learning reviews), message, image_description, knowledge_artifact, ephemeral, or omit for all. (Raw source code is never indexed — use the repo_registry tool to navigate code.)",
                    false,
                    None,
                ),
                (
                    "mode",
                    "string",
                    "Search mode: hybrid (default), semantic (vector only), keyword (full-text only), or graph (hybrid entry points, then follow authored knowledge_links edges one hop).",
                    false,
                    None,
                ),
                (
                    "min_similarity",
                    "number",
                    "Minimum cosine similarity (0–1) to keep a result. Defaults: 0.35 semantic, 0.3 hybrid, 0 keyword.",
                    false,
                    None,
                ),
                (
                    "repos",
                    "string",
                    "Optional comma-separated repo names or ids to scope the search to (multi-repo). Omit to search across all repos and non-repo content. Get repo names/ids from the repo_registry tool.",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "read_knowledge",
            "Read the full content of a knowledge entry by its ID (returned from search_knowledge).",
            "search",
            &[(
                "id",
                "string",
                "The knowledge entry ID from search results",
                true,
                None,
            )],
        ),
        h(
            "index_file",
            "Index a prose/document file (e.g. .md, .txt) into the knowledge base. Raw source-code files are NOT indexed by design — use the repo_registry tool to navigate code.",
            "index",
            &[(
                "path",
                "string",
                "Absolute path to the prose/document file to index",
                true,
                None,
            )],
        ),
        h(
            "index_directory",
            "Index all matching files in a directory into the knowledge base.",
            "index",
            &[
                ("path", "string", "Directory path to index", true, None),
                (
                    "patterns",
                    "string",
                    "Comma-separated glob patterns (default: **/*.md,**/*.txt)",
                    false,
                    Some(json!("**/*.md,**/*.txt")),
                ),
            ],
        ),
        h(
            "cleanup_knowledge",
            "Clean up the knowledge base: orphaned document embeddings, very short entries, and any remaining stale ephemeral rows. Returns counts of removed entries. Use dry_run=true to preview without deleting. Note: agent outputs no longer land in this table (see task_state in .octipus/memory-redesign.md Phase B); the staleAgentOutputs count is expected to stay at 0.",
            "index",
            &[
                (
                    "max_age_days",
                    "number",
                    "Max age in days for ephemeral entries (default: 30)",
                    false,
                    Some(json!(30)),
                ),
                (
                    "min_content_length",
                    "number",
                    "Minimum content length to keep (default: 50)",
                    false,
                    Some(json!(50)),
                ),
                (
                    "dry_run",
                    "boolean",
                    "Preview only, do not delete (default: false)",
                    false,
                    Some(json!(false)),
                ),
            ],
        ),
        verify,
        h(
            "link_knowledge",
            "Create an explicit edge between two knowledge entities (note, document, memory, artifact, profile). Edges are directed and authored — unlike similarity, they record an intentional relationship the agent can later traverse and explain. Provide either to_id (resolved target) or to_ref (a slug for a target that may not exist yet — a \"ghost\" link that resolves when the target is created).",
            "link",
            &[
                (
                    "from_type",
                    "string",
                    "Source entity type: note | document | memory | artifact | profile",
                    true,
                    None,
                ),
                ("from_id", "string", "Source entity UUID", true, None),
                (
                    "to_type",
                    "string",
                    "Target entity type (omit for an unresolved ghost link)",
                    false,
                    None,
                ),
                (
                    "to_id",
                    "string",
                    "Target entity UUID (omit for a ghost link by ref)",
                    false,
                    None,
                ),
                (
                    "to_ref",
                    "string",
                    "Canonical target slug. Strongly recommended whenever you know the target title — it is what get_backlinks(ref) and ghost resolution match on. If omitted while to_id is given, the id is stored as the ref and backlink-by-slug lookups will not find this edge.",
                    false,
                    None,
                ),
                (
                    "link_type",
                    "string",
                    "references (default) | derived_from | contradicts | mentions | child_of | attended",
                    false,
                    Some(json!("references")),
                ),
                (
                    "label",
                    "string",
                    "Optional edge label / alias",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "get_backlinks",
            "List edges pointing AT an entity (\"what links to X\"). Pass entity_id for resolved backlinks, or ref to also include unresolved ghost links and tag membership (ref = a tag).",
            "search",
            &[
                (
                    "entity_type",
                    "string",
                    "Entity type when using entity_id: note | document | memory | artifact | profile",
                    false,
                    None,
                ),
                ("entity_id", "string", "Entity UUID", false, None),
                (
                    "ref",
                    "string",
                    "Canonical slug/tag to find backlinks by reference (catches ghosts + tags)",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "traverse_knowledge",
            "Walk the authored knowledge graph from an entry entity via bounded BFS. Returns the entities reached by following edges, with the hop depth and which edge reached each. Use this to gather context the author explicitly connected, complementing similarity search.",
            "search",
            &[
                (
                    "entry_type",
                    "string",
                    "Entry entity type: note | document | memory | artifact | profile",
                    true,
                    None,
                ),
                ("entry_id", "string", "Entry entity UUID", true, None),
                (
                    "hops",
                    "number",
                    "Max BFS depth (default 2)",
                    false,
                    Some(json!(2)),
                ),
                (
                    "direction",
                    "string",
                    "out | in | both (default both)",
                    false,
                    Some(json!("both")),
                ),
                (
                    "link_types",
                    "string",
                    "Optional comma-separated link types to follow (e.g. \"references,derived_from\")",
                    false,
                    None,
                ),
            ],
        ),
    ]
}

/// `requireUserId`: the knowledge base is per user.
fn require_user<'a>(ctx: &'a ToolContext, what: &str) -> Result<&'a str, ToolError> {
    if is_uuid(&ctx.user_id) {
        return Ok(&ctx.user_id);
    }
    let got = if ctx.user_id.is_empty() {
        "no user id".to_owned()
    } else {
        format!("\"{}\"", ctx.user_id)
    };
    Err(ToolError::Failed(format!(
        "{what} needs a signed-in user (got {got}); the knowledge base is per user"
    )))
}

/// `agentKnowledgeScope(context)`: the space's knowledge in a space (a
/// guest only their folders), the user's own otherwise.
///
/// # Errors
/// No signed-in user, or a guest's space files root cannot be resolved.
pub fn agent_knowledge_scope(
    ctx: &ToolContext,
    workspace: Option<&WorkspaceConfig>,
) -> Result<KnowledgeScope, ToolError> {
    let Some(space) = &ctx.space else {
        return scope(ctx);
    };
    let guest = match &space.guest_folders {
        None => None,
        Some(folders) => {
            let fallback = WorkspaceConfig {
                root_path: String::new(),
                additional_paths: Vec::new(),
                session_folders: true,
            };
            let config = workspace.unwrap_or(&fallback);
            let files_root = WorkspaceFs::for_space(config, &space.workspace_id, None)
                .map_err(ToolError::Failed)?
                .root;
            Some(GuestKnowledge {
                folders: folders.clone(),
                files_root,
            })
        }
    };
    Ok(KnowledgeScope::Space {
        workspace_id: space.workspace_id.clone(),
        guest,
    })
}

/// `agentKnowledgeScope` of a personal turn.
fn scope(ctx: &ToolContext) -> Result<KnowledgeScope, ToolError> {
    Ok(KnowledgeScope::Personal {
        user_id: require_user(ctx, "Knowledge access")?.to_owned(),
        workspace_id: ctx.workspace_id.clone(),
    })
}

fn db_failure(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "knowledge: query failed");
    ToolError::Failed(QUERY_FAILED.into())
}

/// JavaScript's `String(v)` for the argument types a model sends.
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => octipus_models::js::stringify(other),
    }
}

/// A truthy argument as text (`(args.x as string) || …`), else `None`.
fn truthy_text(args: &Map<String, Value>, key: &str) -> Option<String> {
    truthy(args.get(key)).then(|| js_string(&args[key]))
}

/// `(args.x as number) || fallback`.
// ponytail: a truthy non-number (Node passes it on) is the fallback here.
/// `now - days` as a `toISOString()` string. A date outside years 1–9999
/// (beyond chrono's or Postgres's range, or Node's extended-year form)
/// answers `toISOString`'s `RangeError` message instead of panicking or
/// failing in SQL halfway through a cleanup.
fn days_before(now: DateTime<Utc>, days: i64) -> Result<String, ToolError> {
    Duration::try_days(days)
        .and_then(|d| now.checked_sub_signed(d))
        .filter(|t| (1..=9999).contains(&t.year()))
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| ToolError::Failed("Invalid time value".into()))
}

fn number_or(args: &Map<String, Value>, key: &str, fallback: f64) -> f64 {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|f| *f != 0.0 && !f.is_nan())
        .unwrap_or(fallback)
}

/// `Number.prototype.toFixed(digits)`: an exact tie rounds away from zero,
/// where Rust's formatter rounds it to even. An exact tie at `digits` is a
/// multiple of `2^-(digits+1)`.
fn to_fixed(x: f64, digits: usize) -> String {
    let exp = i32::try_from(digits).unwrap_or(0);
    let scaled = x.abs() * 10f64.powi(exp + 1);
    #[allow(clippy::float_cmp)]
    let tie =
        (x * 2f64.powi(exp + 1)).fract() == 0.0 && scaled.fract() == 0.0 && scaled % 10.0 == 5.0;
    if tie {
        format!("{:.digits$}", x + (0.5 * 10f64.powi(-exp)).copysign(x))
    } else {
        format!("{x:.digits$}")
    }
}

/// `.slice(0, n)` in UTF-16 code units.
fn prefix(s: &str, n: usize) -> &str {
    &s[..utf16_to_byte(s, n)]
}

/// `entityRefFromSourceId`: `<type>:<36 hex-or-dash>`.
fn entity_ref(source_id: &str) -> Option<(String, String)> {
    let (kind, id) = source_id.split_once(':')?;
    let ok = matches!(
        kind,
        "note" | "document" | "memory" | "artifact" | "profile"
    ) && id.len() == 36
        && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    ok.then(|| (kind.to_owned(), id.to_owned()))
}

/// relevance.ts: passage `i+1` is `(abstract || content).slice(0, 1500)`,
/// question `p<i+1>` asks whether it helps.
fn relevance_request(results: &[SearchResult]) -> (Map<String, Value>, Value) {
    let mut passages = Map::new();
    let mut questions = Map::new();
    for (i, r) in results.iter().enumerate() {
        let text = r
            .abstract_text
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or(&r.content);
        passages.insert((i + 1).to_string(), json!(prefix(text, 1500)));
        questions.insert(
            format!("p{}", i + 1),
            json!({ "type": "noul", "instructions": format!("Passage {} contains information that helps answer the query.", i + 1) }),
        );
    }
    (passages, Value::Object(questions))
}

/// relevance.ts: a hit is dropped only on a `noul` answer below [`DROP_BELOW`].
fn keeps(answer: Option<&Value>) -> bool {
    let Some(a) = answer else { return true };
    a.get("type").and_then(Value::as_str) != Some("noul")
        || a.get("p")
            .and_then(Value::as_f64)
            .is_some_and(|p| p >= DROP_BELOW)
}

/// `resolveRepo`: by id or root path, else by name (case-insensitive),
/// refusing an ambiguous name.
fn resolve_repo(repos: &[VisibleRepo], reference: &str) -> Result<Option<String>, ToolError> {
    let value = reference.trim();
    if let Some(r) = repos.iter().find(|r| r.id == value || r.root_path == value) {
        return Ok(Some(r.id.clone()));
    }
    let lower = value.to_lowercase();
    let mut named = repos.iter().filter(|r| r.name.to_lowercase() == lower);
    match (named.next(), named.next()) {
        (Some(_), Some(_)) => Err(ToolError::Failed(format!(
            "Repository name \"{value}\" is ambiguous. Use a repository id or absolute path from list_repos."
        ))),
        (first, _) => Ok(first.map(|r| r.id.clone())),
    }
}

/// `resolveInWorkspace`.
/// `FileIndexer.indexFile(owner, path, 'document')`: the chunks stored
/// (0 for a blank file).
///
/// # Errors
/// Node's message: a code file, a missing or unreadable file, a failed embedding.
pub async fn index_file_at(
    db: &PgPool,
    indexer: &FileIndexer,
    owner: &octipus_rag::KnowledgeOwner,
    path: &str,
) -> Result<usize, String> {
    if octipus_rag::is_code_file(path) {
        return Err(octipus_rag::Error::CodeFileNotIndexable(path.to_owned()).to_string());
    }
    let content = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("File not found: {path}"));
        }
        // Node's `readFile` messages: a glob also yields matching directories.
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => {
            return Err(format!(
                "EISDIR: illegal operation on a directory, read '{path}'"
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(format!("EACCES: permission denied, open '{path}'"));
        }
        Err(e) => return Err(e.to_string()),
    };
    if content.trim().is_empty() {
        return Ok(0);
    }
    octipus_rag::delete_by_source(db, owner, "document", path)
        .await
        .map_err(|e| e.to_string())?;
    let mut metadata = Map::new();
    metadata.insert("filePath".into(), json!(path));
    if let Some(language) = detect_language(path) {
        metadata.insert("language".into(), json!(language));
    }
    let embed = Arc::clone(&indexer.embed);
    let stored = octipus_rag::index_text(
        db,
        &octipus_rag::IndexRequest {
            owner,
            purpose: "document",
            source_id: path,
            content: &content,
            metadata: Some(&metadata),
            document_id: None,
            repo_id: None,
        },
        &indexer.model,
        move |texts| embed(texts),
    )
    .await
    .map_err(|e| e.to_string())?;
    let chunks = stored.ids.len();
    if let Some(summarize) = indexer.summarize.clone() {
        // Node starts the abstracts in the background and does not wait.
        let db = db.clone();
        tokio::spawn(async move {
            octipus_rag::generate_abstracts(&db, &stored, |text| summarize(text)).await;
        });
    }
    Ok(chunks)
}

/// `FileIndexer.indexDirectory(owner, dir, patterns, { isAllowed })`: each
/// file a pattern globs under `dir` that `fs` still reaches (a symlinked
/// leaf pointing out is skipped) and is no code file, indexed as a
/// document; `{ filesIndexed, chunksStored, errors }`.
pub async fn index_directory_at(
    db: &PgPool,
    indexer: &FileIndexer,
    owner: &octipus_rag::KnowledgeOwner,
    fs: &WorkspaceFs,
    dir: &str,
    patterns: &[String],
) -> Value {
    let (mut indexed_files, mut chunks, mut errors) = (0_usize, 0_usize, Vec::<String>::new());
    for pattern in patterns {
        for file in glob_files(std::path::Path::new(dir), pattern) {
            // The per-file check closes the symlink-leaf gap (a link inside to a file outside).
            if fs.resolve(&file).is_err() {
                tracing::warn!(
                    path = file,
                    dir,
                    "Skipped indexing file that resolves outside the workspace"
                );
                errors.push(format!(
                    "{file}: skipped — resolves outside the allowed workspace"
                ));
                continue;
            }
            if octipus_rag::is_code_file(&file) {
                continue;
            }
            match index_file_at(db, indexer, owner, &file).await {
                Ok(n) => {
                    indexed_files += 1;
                    chunks += n;
                }
                Err(message) => {
                    tracing::error!(path = file, %message, "Failed to index file");
                    errors.push(format!("{file}: {message}"));
                }
            }
        }
    }
    json!({ "filesIndexed": indexed_files, "chunksStored": chunks, "errors": errors })
}

fn outside_refusal(fs: &WorkspaceFs, path: &str) -> Result<String, ToolError> {
    fs.resolve(path).map_err(|_| {
        ToolError::Failed(format!(
            "Path '{path}' is outside allowed workspace directories"
        ))
    })
}

/// `agentKnowledgeOwner(context)`: the member, with the space's id in a space.
fn agent_owner(ctx: &ToolContext) -> Result<octipus_rag::KnowledgeOwner, ToolError> {
    Ok(octipus_rag::KnowledgeOwner::User {
        owner_user_id: require_user(ctx, "Knowledge indexing")?.to_owned(),
        workspace_id: ctx
            .space
            .as_ref()
            .map(|s| s.workspace_id.clone())
            .or_else(|| ctx.workspace_id.clone()),
    })
}

/// `FileIndexer.detectLanguage`.
fn detect_language(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_lowercase();
    Some(match ext.as_str() {
        "ts" => "typescript",
        "js" => "javascript",
        "py" => "python",
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "md" => "markdown",
        "txt" => "text",
        _ => return None,
    })
}

/// Node's `globFiles(pattern, { cwd })` (`fs.glob` with minimatch rules): the
/// matching files and directories, joined onto `cwd`, each once. Brace sets
/// expand first; `\\` separates like `/` (Node's `fs.glob` has no escapes).
/// A segment matches with `*`, `?` and `[…]`; wildcards and `**` skip dot entries unless the segment itself starts with
/// `.`; `**` does not descend through symlinked directories. Literal
/// segments (`..`, an absolute prefix) are followed as written, so the
/// caller's per-file workspace check decides what is outside.
// ponytail: no extglob (`!(…)`, `+(…)`, `@(…)`) and no `{1..3}` ranges; such
// segments match literally. Add them when a caller passes them.
fn glob_files(cwd: &std::path::Path, pattern: &str) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    for pattern in expand_braces(&pattern.replace('\\', "/")) {
        let (base, rest) = match pattern.strip_prefix('/') {
            Some(rest) => (PathBuf::from("/"), rest),
            None => (cwd.to_path_buf(), pattern.as_str()),
        };
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        glob_walk(&base, &segments, &mut out);
    }
    out.into_iter().collect()
}

fn glob_walk(
    path: &std::path::Path,
    segments: &[&str],
    out: &mut std::collections::BTreeSet<String>,
) {
    let Some((&segment, rest)) = segments.split_first() else {
        out.insert(lexical_normal(path));
        return;
    };
    if segment == "**" {
        glob_walk(path, rest, out);
        for (name, child) in glob_children(path) {
            if name.starts_with('.') {
                continue;
            }
            if std::fs::symlink_metadata(&child).is_ok_and(|m| m.is_dir()) {
                glob_walk(&child, segments, out);
            } else if rest.is_empty() {
                out.insert(lexical_normal(&child));
            }
        }
    } else if !segment.contains(['*', '?', '[']) {
        let child = path.join(segment);
        if matches!(segment, "." | "..") || std::fs::symlink_metadata(&child).is_ok() {
            glob_walk(&child, rest, out);
        }
    } else {
        let pattern: Vec<char> = segment.chars().collect();
        for (name, child) in glob_children(path) {
            let hidden = name.starts_with('.') && !segment.starts_with('.');
            if !hidden && segment_match(&pattern, &name.chars().collect::<Vec<_>>()) {
                glob_walk(&child, rest, out);
            }
        }
    }
}

/// The entries of a directory by name; none for a file or an unreadable one.
fn glob_children(dir: &std::path::Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    out.sort();
    out
}

/// `path.join`'s normalisation: `.` dropped, `..` pops a component.
fn lexical_normal(path: &std::path::Path) -> String {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy().into_owned()
}

/// Brace sets (`a{b,c}d`: `abd`, `acd`), nested ones too. A set without a
/// top-level comma or without its `}` stays literal.
fn expand_braces(pattern: &str) -> Vec<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' => {
                let (mut depth, mut j, mut bounds) = (0_usize, i, vec![i]);
                while j < chars.len() {
                    match chars[j] {
                        '{' => depth += 1,
                        ',' if depth == 1 => bounds.push(j),
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if j < chars.len() && bounds.len() > 1 {
                    bounds.push(j);
                    let pre: String = chars[..i].iter().collect();
                    let post: String = chars[j + 1..].iter().collect();
                    return bounds
                        .windows(2)
                        .flat_map(|w| {
                            let alt: String = chars[w[0] + 1..w[1]].iter().collect();
                            expand_braces(&format!("{pre}{alt}{post}"))
                        })
                        .collect();
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    vec![pattern.to_owned()]
}

/// One path segment against `*`, `?`, `[…]` (`!`/`^` negate, `a-z` ranges; an
/// unclosed `[` is literal).
fn segment_match(p: &[char], s: &[char]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some(('*', rest)) => segment_match(rest, s) || (!s.is_empty() && segment_match(p, &s[1..])),
        Some((&head, rest)) => {
            let Some((&c, tail)) = s.split_first() else {
                return false;
            };
            match head {
                '?' => segment_match(rest, tail),
                '[' => match char_class(rest, c) {
                    Some((hit, after)) => hit && segment_match(after, tail),
                    None => c == '[' && segment_match(rest, tail),
                },
                _ => c == head && segment_match(rest, tail),
            }
        }
    }
}

/// The class after its `[`: whether `c` is in it and the pattern after `]`,
/// `None` when it never closes.
fn char_class(p: &[char], c: char) -> Option<(bool, &[char])> {
    let negate = matches!(p.first(), Some('!' | '^'));
    let start = usize::from(negate);
    let (mut i, mut hit) = (start, false);
    while let Some(&x) = p.get(i) {
        if x == ']' && i > start {
            return Some((hit != negate, &p[i + 1..]));
        }
        if p.get(i + 1) == Some(&'-') && p.get(i + 2).is_some_and(|&y| y != ']') {
            hit |= (x..=p[i + 2]).contains(&c);
            i += 3;
        } else {
            hit |= x == c;
            i += 1;
        }
    }
    None
}

/// A workbook's section path keeps its worksheet name on overflow chunks.
fn workbook_section_path<'a>(
    purpose: &str,
    source_id: &str,
    path: Option<&'a [String]>,
) -> Option<&'a [String]> {
    let path = path?;
    match path {
        [workbook, sheet]
            if purpose == "document"
                && source_id.starts_with("doc:")
                && workbook.starts_with("Workbook: \"")
                && sheet.starts_with("Sheet: \"") =>
        {
            Some(path)
        }
        _ => None,
    }
}

/// The search hit as the model sees it.
fn hit(r: &SearchResult) -> Value {
    let mut o = Map::new();
    o.insert("id".into(), json!(r.id));
    let abs = r.abstract_text.as_deref().filter(|a| !a.is_empty());
    o.insert(
        "abstract".into(),
        json!(abs.unwrap_or_else(|| prefix(&r.content, 200))),
    );
    o.insert("similarity".into(), json!(to_fixed(r.similarity, 3)));
    o.insert("purpose".into(), json!(r.purpose));
    o.insert("sourceId".into(), json!(r.source_id));
    if let Some(p) = r.metadata.get("filePath") {
        o.insert("filePath".into(), p.clone());
    }
    if let Some(path) = workbook_section_path(&r.purpose, &r.source_id, r.section_path.as_deref()) {
        o.insert("sectionPath".into(), json!(path));
    }
    if let Some(repo) = &r.repo_id {
        o.insert("repoId".into(), json!(repo));
    }
    if let Some(age) = r.age_days {
        o.insert("ageDays".into(), json!(age));
    }
    o.insert("stale".into(), json!(r.age_days.unwrap_or(0) > 365));
    Value::Object(o)
}

const HINT: &str = "Use read_knowledge with an entry ID to get the full content. Similarity is cosine (0–1); below 0.3 means the match is weak. ageDays is how long since the fact was written or last confirmed — say so rather than quoting an old entry as current. If you confirm one is still true, call verify_knowledge with its id.";

/// One reached node of [`Knowledge::traverse`].
struct Reached {
    kind: String,
    id: String,
    depth: usize,
    via_edge: String,
    via: &'static str,
}

impl Knowledge {
    /// A query whose `WHERE` ends in the scope predicate, then `tail`.
    fn scoped(
        head: &str,
        scope: &KnowledgeScope,
        read: bool,
        tail: &str,
    ) -> QueryBuilder<Postgres> {
        let mut qb = QueryBuilder::new(head);
        push_scope_predicate(&mut qb, scope, read);
        qb.push(tail);
        qb
    }

    async fn count(&self, scope: &KnowledgeScope) -> Result<i64, ToolError> {
        Self::scoped(
            "SELECT count(*)::int8 FROM embeddings WHERE ",
            scope,
            false,
            "",
        )
        .build_query_scalar::<i64>()
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))
    }

    /// `getStats`, Node's five statements, plus the summary line.
    async fn stats(&self, scope: &KnowledgeScope) -> Result<Value, ToolError> {
        let db = &self.db;
        let by_purpose: Vec<(String, i32)> = Self::scoped(
            "SELECT purpose, count(*)::int AS count FROM embeddings WHERE ",
            scope,
            true,
            " GROUP BY purpose",
        )
        .build_query_as()
        .fetch_all(db)
        .await
        .map_err(|e| db_failure(&e))?;
        let models: Vec<String> = Self::scoped(
            "SELECT DISTINCT model FROM embeddings WHERE model IS NOT NULL AND ",
            scope,
            true,
            "",
        )
        .build_query_scalar()
        .fetch_all(db)
        .await
        .map_err(|e| db_failure(&e))?;
        let (total, avg, oldest, newest): (i32, i32, Option<String>, Option<String>) = Self::scoped(
            "SELECT count(*)::int, coalesce(avg(length(content)), 0)::int, min(created_at)::text, max(created_at)::text FROM embeddings WHERE ",
            scope,
            true,
            "",
        )
        .build_query_as()
        .fetch_one(db)
        .await
        .map_err(|e| db_failure(&e))?;
        let age: (i32, i32, i32, i32) = Self::scoped(
            "SELECT
               count(*) FILTER (WHERE created_at >= now() - interval '24 hours')::int,
               count(*) FILTER (WHERE created_at >= now() - interval '7 days' AND created_at < now() - interval '24 hours')::int,
               count(*) FILTER (WHERE created_at >= now() - interval '30 days' AND created_at < now() - interval '7 days')::int,
               count(*) FILTER (WHERE created_at < now() - interval '30 days')::int
             FROM embeddings WHERE ",
            scope,
            true,
            "",
        )
        .build_query_as()
        .fetch_one(db)
        .await
        .map_err(|e| db_failure(&e))?;
        let (with_abstract, without): (i32, i32) = Self::scoped(
            "SELECT count(*) FILTER (WHERE abstract IS NOT NULL)::int, count(*) FILTER (WHERE abstract IS NULL)::int FROM embeddings WHERE ",
            scope,
            true,
            "",
        )
        .build_query_as()
        .fetch_one(db)
        .await
        .map_err(|e| db_failure(&e))?;
        let purposes = by_purpose.len();
        let by_purpose: Map<String, Value> =
            by_purpose.into_iter().map(|(p, n)| (p, json!(n))).collect();
        Ok(json!({
            "total": total, "byPurpose": by_purpose, "models": models, "avgContentLength": avg,
            "oldestEntry": oldest.filter(|s| !s.is_empty()), "newestEntry": newest.filter(|s| !s.is_empty()),
            "ageDistribution": { "last24h": age.0, "last7d": age.1, "last30d": age.2, "older": age.3 },
            "abstractCoverage": { "withAbstract": with_abstract, "withoutAbstract": without },
            "summary": format!("{total} entries across {purposes} purposes. Avg content length: {avg} chars. Abstract coverage: {with_abstract}/{total}."),
        }))
    }

    /// The search itself (`service.search` / `ftsSearch` / `hybridSearch`).
    #[allow(clippy::too_many_arguments)]
    async fn ranked(
        &self,
        search_mode: &str,
        knowledge: &KnowledgeScope,
        query: &str,
        limit: i64,
        purposes: &[String],
        min: f64,
        repo_scope: &SearchScope,
    ) -> Result<Vec<SearchResult>, octipus_rag::Error> {
        let vector = self.query_vector(search_mode, query).await;
        match search_mode {
            "semantic" => match &vector {
                Some(v) => {
                    octipus_rag::vector_search(
                        &self.db, knowledge, v, limit, purposes, min, repo_scope,
                    )
                    .await
                }
                // Node's answer when the provider fails.
                None => Ok(Vec::new()),
            },
            "keyword" => {
                octipus_rag::fts_search(&self.db, knowledge, query, limit, purposes, repo_scope)
                    .await
            }
            _ => {
                octipus_rag::hybrid_search(
                    &self.db,
                    knowledge,
                    query,
                    vector.as_deref(),
                    limit,
                    purposes,
                    0.6,
                    min,
                    repo_scope,
                )
                .await
            }
        }
    }

    async fn search(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let knowledge = self.scope(ctx)?;
        let query = js_string(args.get("query").unwrap_or(&Value::Null));
        let limit = number_or(args, "limit", 5.0);
        let purposes: Vec<String> = truthy_text(args, "purpose").into_iter().collect();
        let mode = truthy_text(args, "mode").unwrap_or_else(|| "hybrid".into());
        let search_mode = if mode == "graph" {
            "hybrid"
        } else {
            mode.as_str()
        };
        let min = args
            .get("min_similarity")
            .and_then(Value::as_f64)
            .unwrap_or(match search_mode {
                "semantic" => 0.35,
                "keyword" => 0.0,
                _ => 0.3,
            });
        // The repo registry is personal: no repo scope in a space.
        let repo_scope = if ctx.space.is_some() {
            SearchScope {
                allowed_repo_ids: Some(Vec::new()),
                ..SearchScope::default()
            }
        } else {
            let repos = args.get("repos").and_then(Value::as_str);
            self.repo_scope(repos, ctx).await?
        };
        // ponytail: JavaScript passes a fractional or huge limit to SQL as is; this truncates.
        #[allow(clippy::cast_possible_truncation)]
        let limit = limit as i64;
        let results = self
            .ranked(
                search_mode,
                &knowledge,
                &query,
                limit,
                &purposes,
                min,
                &repo_scope,
            )
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "knowledge: search failed");
                ToolError::Failed(QUERY_FAILED.into())
            })?;
        let results = self.filter_relevance(&query, results).await;
        if results.is_empty() {
            return Ok(json!({
                "results": [],
                "message": format!("No knowledge above similarity {} matches \"{query}\". The knowledge base may not contain information on this topic — do NOT fabricate an answer.", to_fixed(min, 2)),
            }));
        }
        self.read_knowledge(
            &ctx.session_id,
            results.iter().map(|r| r.source_id.as_str()),
        )
        .await;
        let base = json!({ "results": results.iter().map(hit).collect::<Vec<_>>(), "hint": HINT });
        if mode != "graph" {
            return Ok(base);
        }
        let mut entries: Vec<(String, String)> = Vec::new();
        for r in &results {
            if let Some(e) = entity_ref(&r.source_id).filter(|e| !entries.contains(e)) {
                entries.push(e);
            }
        }
        let mut out = base.as_object().cloned().unwrap_or_default();
        if entries.is_empty() {
            out.insert("linked".into(), json!([]));
            out.insert("note".into(), json!("No graph entry points among the hits (their source ids do not address knowledge entities)."));
            return Ok(Value::Object(out));
        }
        // The graph walk is per user; in a space it would reach the member's personal edges.
        if ctx.space.is_some() {
            out.insert("linked".into(), json!([]));
            out.insert(
                "note".into(),
                json!("Graph traversal is not available in a shared space; use read_knowledge on the hits."),
            );
            return Ok(Value::Object(out));
        }
        let reached = self.traverse(ctx, &entries, 1.0, "both", None, 25).await?;
        out.insert(
            "linked".into(),
            reached
                .iter()
                .map(|n| json!({ "type": n.kind, "id": n.id, "depth": n.depth, "via": n.via }))
                .collect(),
        );
        out.insert("hint".into(), json!(format!("{HINT} 'linked' lists entities reached by following authored edges from the matched entries.")));
        Ok(Value::Object(out))
    }

    /// `readById`: the entry with its file path and language.
    async fn read(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        type EntryRow = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<Vec<String>>,
        );
        let knowledge = self.scope(ctx)?;
        let id = js_string(args.get("id").unwrap_or(&Value::Null));
        let row: Option<EntryRow> = if is_uuid(&id) {
            let mut qb = Self::scoped(
                "SELECT id::text, content, purpose, source_id, metadata::text, section_path FROM embeddings WHERE ",
                &knowledge,
                true,
                " AND id = ",
            );
            qb.push_bind(id).push("::uuid LIMIT 1");
            qb.build_query_as()
                .fetch_optional(&self.db)
                .await
                .map_err(|e| db_failure(&e))?
        } else {
            None
        };
        let Some((id, content, purpose, source_id, metadata, section_path)) = row else {
            return Ok(json!({ "error": "Knowledge entry not found." }));
        };
        self.read_knowledge(&ctx.session_id, std::iter::once(source_id.as_str()))
            .await;
        let metadata: Value = metadata
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
            .unwrap_or(Value::Null);
        let mut o = Map::new();
        o.insert("id".into(), json!(id));
        o.insert("content".into(), json!(content));
        o.insert("purpose".into(), json!(purpose));
        o.insert("sourceId".into(), json!(source_id));
        if let Some(path) = workbook_section_path(&purpose, &source_id, section_path.as_deref()) {
            o.insert("sectionPath".into(), json!(path));
        }
        for (key, field) in [("filePath", "filePath"), ("language", "language")] {
            if let Some(v) = metadata.get(field) {
                o.insert(key.into(), v.clone());
            }
        }
        Ok(Value::Object(o))
    }

    /// `markVerified`: a malformed id cannot match, so it is not sent (#10).
    async fn verify(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let ids: Vec<String> = args
            .get("ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(js_string).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Ok(json!({ "error": "Pass the ids of the entries you confirmed." }));
        }
        let knowledge = self.scope(ctx)?;
        let mut unique: Vec<&str> = Vec::new();
        for id in ids.iter().filter(|id| is_uuid(id)) {
            if !unique.contains(&id.as_str()) {
                unique.push(id);
            }
        }
        let verified = if unique.is_empty() {
            0
        } else {
            let mut qb = Self::scoped(
                "UPDATE embeddings SET last_verified_at = now() WHERE ",
                &knowledge,
                false,
                " AND id = ANY(",
            );
            qb.push_bind(unique.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .push("::uuid[])");
            qb.build()
                .execute(&self.db)
                .await
                .map_err(|e| db_failure(&e))?
                .rows_affected()
        };
        let missing =
            i64::try_from(ids.len()).unwrap_or(i64::MAX) - i64::try_from(verified).unwrap_or(0);
        let message = match verified {
            0 => "No entries matched those ids — nothing was changed.".to_owned(),
            1 => "1 entry is now marked verified as of today.".to_owned(),
            n => format!("{n} entries are now marked verified as of today."),
        };
        Ok(json!({ "verified": verified, "missing": missing, "message": message }))
    }

    async fn ids(&self, mut qb: QueryBuilder<Postgres>) -> Result<Vec<String>, ToolError> {
        qb.build_query_scalar()
            .fetch_all(&self.db)
            .await
            .map_err(|e| db_failure(&e))
    }

    async fn delete(&self, ids: &[String], dry_run: bool) -> Result<(), ToolError> {
        if dry_run || ids.is_empty() {
            return Ok(());
        }
        sqlx::query("DELETE FROM embeddings WHERE id = ANY($1::uuid[])")
            .bind(ids)
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
        Ok(())
    }

    /// `runCleanup` (src/core/rag/retention-service.ts) for the caller's rows.
    #[allow(clippy::too_many_lines)] // Node's passes, in Node's order
    async fn cleanup(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let knowledge = self.scope(ctx)?;
        let max_age_days = number_or(args, "max_age_days", 30.0);
        let min_content_length = number_or(args, "min_content_length", 50.0);
        let dry_run = truthy(args.get("dry_run"));
        let started = std::time::Instant::now();
        let now = Utc::now();
        // Legacy ephemeral cutoff: `setDate(getDate() - maxAgeDays)`, whole
        // days. Checked before any query so an absurd argument cannot delete.
        let dom = f64::from(now.day());
        #[allow(clippy::cast_possible_truncation)] // a day count; saturates
        let back = (dom - (dom - max_age_days).trunc()) as i64;
        let stale_cutoff = days_before(now, back)?;
        let total_before = self.count(&knowledge).await?;

        // 0. Per-purpose retention.
        #[allow(clippy::type_complexity)] // the row of `retention_policies`
        let policies: Vec<(String, Option<i32>, Option<i32>, Option<i32>)> =
            sqlx::query_as("SELECT purpose, max_age_days, lfu_min_access, lfu_min_age_days FROM retention_policies")
                .fetch_all(&self.db)
                .await
                .map_err(|e| db_failure(&e))?;
        // Every cutoff is computed before the first delete.
        let policies = policies
            .into_iter()
            .map(|(purpose, max_age, lfu_access, lfu_age)| {
                let age = max_age
                    .map(|d| days_before(now, i64::from(d)))
                    .transpose()?;
                let lfu = match (lfu_access, lfu_age) {
                    (Some(access), Some(d)) => Some((access, days_before(now, i64::from(d))?)),
                    _ => None,
                };
                Ok((purpose, age, lfu))
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        let mut by_purpose = Map::new();
        for (purpose, age_cutoff, lfu) in policies {
            let mut qb = QueryBuilder::new("SELECT id::text FROM embeddings WHERE purpose = ");
            qb.push_bind(purpose.clone()).push(" AND (");
            let mut any = false;
            if let Some(cutoff) = age_cutoff {
                qb.push("created_at < ")
                    .push_bind(cutoff)
                    .push("::timestamptz");
                any = true;
            }
            if let Some((access, cutoff)) = lfu {
                if any {
                    qb.push(" OR ");
                }
                qb.push("(access_count < ")
                    .push_bind(access)
                    .push(" AND created_at < ")
                    .push_bind(cutoff)
                    .push("::timestamptz)");
                any = true;
            }
            if !any {
                continue;
            }
            qb.push(") AND ");
            push_scope_predicate(&mut qb, &knowledge, false);
            let ids = self.ids(qb).await?;
            self.delete(&ids, dry_run).await?;
            if !ids.is_empty() {
                by_purpose.insert(purpose, json!(ids.len()));
            }
        }

        // 1. Orphaned document rows whose `source_id` is a documents id.
        let orphaned = self
            .ids(Self::scoped(
                "SELECT e.id::text FROM embeddings e
                 WHERE e.purpose = 'document'
                   AND e.source_id ~ '^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'
                   AND NOT EXISTS (SELECT 1 FROM documents d WHERE CAST(d.id AS text) = e.source_id)
                   AND ",
                &knowledge,
                false,
                "",
            ))
            .await?;
        self.delete(&orphaned, dry_run).await?;

        // 2. Legacy ephemeral rows older than `stale_cutoff`.
        let mut qb = QueryBuilder::new(
            "SELECT id::text FROM embeddings WHERE purpose = 'ephemeral' AND created_at < ",
        );
        qb.push_bind(stale_cutoff).push("::timestamptz AND ");
        push_scope_predicate(&mut qb, &knowledge, false);
        let stale = self.ids(qb).await?;
        self.delete(&stale, dry_run).await?;

        // 3. Short entries, never the product docs.
        let mut qb = QueryBuilder::new("SELECT id::text FROM embeddings WHERE length(content) < ");
        qb.push_bind(number_to_string(min_content_length)).push(
            "::text::integer AND content NOT LIKE '[%' AND (metadata->>'source') IS DISTINCT FROM 'octipus-docs' AND ",
        );
        push_scope_predicate(&mut qb, &knowledge, false);
        let short = self.ids(qb).await?;
        self.delete(&short, dry_run).await?;

        let by_purpose_total: u64 = by_purpose.values().filter_map(Value::as_u64).sum();
        let total =
            orphaned.len() as u64 + stale.len() as u64 + short.len() as u64 + by_purpose_total;
        let total_after = self.count(&knowledge).await?;
        let (user, workspace) = match &knowledge {
            KnowledgeScope::Personal {
                user_id,
                workspace_id,
            } => (Some(user_id.clone()), workspace_id.clone()),
            KnowledgeScope::Space { workspace_id, .. } => (None, Some(workspace_id.clone())),
            KnowledgeScope::Install => (None, None),
        };
        let logged = sqlx::query(
            "INSERT INTO cleanup_audit_log (user_id, workspace_id, triggered_by, dry_run, max_age_days, min_content_length,
               orphaned_documents, stale_agent_outputs, short_entries, duplicates, total_removed, total_before, total_after, duration_ms)
             VALUES ($1::uuid, $2::uuid, 'manual', $3, $4::text::integer, $5::text::integer, $6, $7, $8, 0, $9, $10, $11, $12)",
        )
        .bind(user)
        .bind(workspace)
        .bind(dry_run)
        .bind(number_to_string(max_age_days))
        .bind(number_to_string(min_content_length))
        .bind(i64::try_from(orphaned.len()).unwrap_or(i64::MAX))
        .bind(i64::try_from(stale.len()).unwrap_or(i64::MAX))
        .bind(i64::try_from(short.len()).unwrap_or(i64::MAX))
        .bind(i64::try_from(total).unwrap_or(i64::MAX))
        .bind(total_before)
        .bind(total_after)
        .bind(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
        .execute(&self.db)
        .await;
        if let Err(e) = logged {
            tracing::warn!(error = %e, "Failed to write cleanup audit log");
        }
        let message = if total == 0 {
            "Knowledge base is clean — nothing to remove.".to_owned()
        } else {
            format!(
                "{} {total} entries: {} orphaned, {} stale, {} short, 0 duplicates.",
                if dry_run { "Would remove" } else { "Removed" },
                orphaned.len(),
                stale.len(),
                short.len()
            )
        };
        Ok(json!({
            "orphanedDocuments": orphaned.len(), "staleAgentOutputs": stale.len(), "shortEntries": short.len(),
            "duplicates": 0, "byPurpose": by_purpose, "total": total, "message": message,
        }))
    }

    /// The edges a turn reaches matching `condition` (`$2`…: `binds`): the
    /// user's of its workspace ([`link_rule`]), or the space's in a space. The
    /// one changed last comes last.
    async fn links(
        &self,
        ctx: &ToolContext,
        condition: &str,
        binds: &[Value],
    ) -> Result<Vec<Value>, ToolError> {
        let last = binds.len() + 2;
        let (scope_sql, folders) = match &ctx.space {
            None => {
                require_user(ctx, "Knowledge access")?;
                let rule = link_rule("knowledge_links", "$1", &format!("${last}"));
                (rule, None)
            }
            Some(space) => space_link_scope(last, space.guest_folders.as_deref()),
        };
        let sql = format!(
            "SELECT {LINK_ROW} FROM knowledge_links WHERE {scope_sql} AND {condition} ORDER BY updated_at, created_at, id"
        );
        let owner = ctx.space.as_ref().map_or(&ctx.user_id, |s| &s.workspace_id);
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(owner.clone());
        for b in binds {
            q = match b {
                Value::Array(a) => q.bind(
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                ),
                other => q.bind(other.as_str().unwrap_or_default().to_owned()),
            };
        }
        if ctx.space.is_none() {
            q = q.bind(ctx.workspace_id.clone());
        } else if let Some(folders) = folders {
            q = q.bind(folders);
        }
        let rows = q.fetch_all(&self.db).await.map_err(|e| db_failure(&e))?;
        rows.iter()
            .map(|r| serde_json::from_str(r).map_err(|e| ToolError::Failed(e.to_string())))
            .collect()
    }

    /// Whether the turn reaches the entity `id` of type `kind` (one of
    /// [`link_kind`]'s) as an end of a link. A tag has no row to check.
    async fn reaches(&self, ctx: &ToolContext, kind: &str, id: &str) -> Result<bool, ToolError> {
        let entity = LINKED_ENTITIES.iter().find(|(k, _, _)| *k == kind);
        let (table, rule, binds) = match (&ctx.space, entity) {
            _ if kind == "profile" => (
                "profiles",
                "e.user_id = $2::uuid".to_owned(),
                vec![Some(&ctx.user_id)],
            ),
            (_, None) => return Ok(kind == ROWLESS_KIND),
            (Some(space), Some((_, table, _))) => (
                // A space keeps its memory in a table of its own.
                if kind == "memory" {
                    "space_memory"
                } else {
                    *table
                },
                "e.workspace_id = $2::uuid".to_owned(),
                vec![Some(&space.workspace_id)],
            ),
            (None, Some((_, table, owner))) => (
                *table,
                format!(
                    // `documents.user_id` is text.
                    "e.{owner}::text = $2::uuid::text AND {}",
                    workspace_rule("e.workspace_id", "$3")
                ),
                vec![Some(&ctx.user_id), ctx.workspace_id.as_ref()],
            ),
        };
        let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM {table} e WHERE e.id = $1::uuid AND {rule})"
        )))
        .bind(id);
        for b in binds {
            q = q.bind(b);
        }
        q.fetch_one(&self.db).await.map_err(|e| db_failure(&e))
    }

    /// `KnowledgeGraph.traverse`: bounded BFS over the resolved edges the
    /// turn reaches.
    async fn traverse(
        &self,
        ctx: &ToolContext,
        entry: &[(String, String)],
        hops: f64,
        direction: &str,
        link_types: Option<&HashSet<String>>,
        max_nodes: usize,
    ) -> Result<Vec<Reached>, ToolError> {
        let mut visited: HashSet<String> = entry.iter().map(|(t, i)| format!("{t}:{i}")).collect();
        let mut reached = Vec::new();
        let mut frontier: Vec<(String, String)> = entry.to_vec();
        let mut depth = 0_usize;
        #[allow(clippy::cast_precision_loss)] // depth is tiny
        while (depth as f64) < hops && !frontier.is_empty() {
            let mut by_type: Vec<(String, Vec<Value>)> = Vec::new();
            for (t, id) in &frontier {
                // A malformed id has no edges (#10): it is not sent.
                if !is_uuid(id) {
                    continue;
                }
                match by_type.iter_mut().find(|(k, _)| k == t) {
                    Some((_, ids)) => ids.push(json!(id)),
                    None => by_type.push((t.clone(), vec![json!(id)])),
                }
            }
            let mut level: Vec<(Value, &'static str)> = Vec::new();
            for (t, ids) in by_type {
                let binds = [json!(t), Value::Array(ids)];
                if matches!(direction, "out" | "both") {
                    for e in self
                        .links(ctx, "from_type = $2 AND from_id = ANY($3::uuid[])", &binds)
                        .await?
                    {
                        level.push((e, "out"));
                    }
                }
                if matches!(direction, "in" | "both") {
                    for e in self
                        .links(ctx, "to_type = $2 AND to_id = ANY($3::uuid[])", &binds)
                        .await?
                    {
                        level.push((e, "in"));
                    }
                }
            }
            let mut next = Vec::new();
            for (edge, dir) in level {
                let text = |k: &str| edge[k].as_str().map(str::to_owned);
                if link_types.is_some_and(|f| !text("linkType").is_some_and(|t| f.contains(&t))) {
                    continue;
                }
                let neighbor = if dir == "out" {
                    match (text("toType"), text("toId")) {
                        (Some(t), Some(i)) => (t, i),
                        _ => continue, // ghost edge: not traversable
                    }
                } else {
                    (
                        text("fromType").unwrap_or_default(),
                        text("fromId").unwrap_or_default(),
                    )
                };
                if !visited.insert(format!("{}:{}", neighbor.0, neighbor.1)) {
                    continue;
                }
                reached.push(Reached {
                    kind: neighbor.0.clone(),
                    id: neighbor.1.clone(),
                    depth: depth + 1,
                    via_edge: text("id").unwrap_or_default(),
                    via: dir,
                });
                next.push(neighbor);
                if reached.len() > max_nodes {
                    return Err(ToolError::Failed(format!(
                        "Knowledge graph traversal exceeded maxNodes={max_nodes} from {} entry node(s) at depth {}. Narrow the traversal (fewer hops, a linkTypes filter) or raise maxNodes deliberately.",
                        entry.len(),
                        depth + 1
                    )));
                }
            }
            frontier = next;
            depth += 1;
        }
        Ok(reached)
    }

    async fn link(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let to_id = truthy_text(args, "to_id");
        let Some(to_ref) = truthy_text(args, "to_ref").or_else(|| to_id.clone()) else {
            return Err(ToolError::Failed(
                "link_knowledge requires either to_id or to_ref to identify the target.".into(),
            ));
        };
        // In a space the edge is the space's, authored by the member, who must be able to write.
        if ctx.space.as_ref().is_some_and(|s| !s.may_write) {
            return Err(ToolError::Failed(SPACE_READ_ONLY.into()));
        }
        let user = require_user(ctx, "Knowledge access")?;
        let from_id = js_string(args.get("from_id").unwrap_or(&Value::Null));
        for (name, id) in [("from_id", Some(&from_id)), ("to_id", to_id.as_ref())] {
            if let Some(id) = id.filter(|id| !is_uuid(id)) {
                return Err(ToolError::Failed(format!(
                    "{name} must be an entity UUID, got \"{id}\"."
                )));
            }
        }
        let from_type = js_string(args.get("from_type").unwrap_or(&Value::Null));
        let to_type = truthy_text(args, "to_type");
        // An end whose type is not known cannot be checked, so it is not saved.
        for (name, kind) in [
            ("from_type", Some(&from_type)),
            ("to_type", to_type.as_ref()),
        ] {
            if let Some(kind) = kind.filter(|k| !link_kind(k)) {
                return Err(ToolError::NotExecuted(format!(
                    "{name} must be note, document, memory, artifact, profile or tag, got \"{kind}\"."
                )));
            }
        }
        if to_id.is_some() && to_type.is_none() {
            return Err(ToolError::NotExecuted(
                "to_id needs to_type: note, document, memory, artifact, profile or tag.".into(),
            ));
        }
        // An entity of another workspace answers as one that does not exist.
        for (name, kind, id) in [
            ("from_id", Some(&from_type), Some(&from_id)),
            ("to_id", to_type.as_ref(), to_id.as_ref()),
        ] {
            if let (Some(kind), Some(id)) = (kind, id)
                && !self.reaches(ctx, kind, id).await?
            {
                return Err(ToolError::NotExecuted(format!(
                    "{name}: no {kind} \"{id}\" found."
                )));
            }
        }
        let row: (String, bool) = sqlx::query_as(
            "INSERT INTO knowledge_links (user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, label, origin, created_by_agent_id)
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6::uuid, $7, $8, $9, 'agent', $10)
             ON CONFLICT (user_id, workspace_id, from_type, from_id, to_ref, link_type) DO UPDATE SET
               label = EXCLUDED.label, origin = EXCLUDED.origin, confidence = NULL,
               to_id = COALESCE(EXCLUDED.to_id, knowledge_links.to_id),
               to_type = CASE WHEN EXCLUDED.to_id IS NULL AND knowledge_links.to_id IS NOT NULL
                 THEN knowledge_links.to_type ELSE COALESCE(EXCLUDED.to_type, knowledge_links.to_type) END,
               updated_at = now()
             RETURNING id::text, to_id IS NOT NULL",
        )
        .bind(user)
        .bind(&ctx.workspace_id)
        .bind(&from_type)
        .bind(&from_id)
        .bind(&to_type)
        .bind(&to_id)
        .bind(slugify(&to_ref))
        .bind(truthy_text(args, "link_type").unwrap_or_else(|| "references".into()))
        .bind(truthy_text(args, "label"))
        .bind(&ctx.agent_id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        Ok(json!({ "linked": true, "id": row.0, "resolved": row.1 }))
    }

    async fn backlinks(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let links = if let Some(r) = truthy_text(args, "ref") {
            self.links(ctx, "to_ref = $2", &[json!(slugify(&r))])
                .await?
        } else if let (Some(t), Some(id)) = (
            truthy_text(args, "entity_type"),
            truthy_text(args, "entity_id"),
        ) {
            if is_uuid(&id) {
                self.links(
                    ctx,
                    "to_type = $2 AND to_id = $3::uuid",
                    &[json!(t), json!(id)],
                )
                .await?
            } else {
                Vec::new()
            }
        } else {
            return Err(ToolError::Failed(
                "get_backlinks requires either ref, or both entity_type and entity_id.".into(),
            ));
        };
        let backlinks: Vec<Value> = links
            .iter()
            .map(|l| json!({ "id": l["id"], "from": { "type": l["fromType"], "id": l["fromId"] }, "linkType": l["linkType"], "label": l["label"], "origin": l["origin"] }))
            .collect();
        Ok(json!({ "backlinks": backlinks }))
    }

    async fn traverse_handler(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        require_user(ctx, "Knowledge access")?;
        let link_types: Option<HashSet<String>> = args
            .get("link_types")
            .and_then(Value::as_str)
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .filter(|s: &HashSet<String>| !s.is_empty());
        let entry = [(
            js_string(args.get("entry_type").unwrap_or(&Value::Null)),
            js_string(args.get("entry_id").unwrap_or(&Value::Null)),
        )];
        let direction = truthy_text(args, "direction").unwrap_or_else(|| "both".into());
        let reached = self
            .traverse(
                ctx,
                &entry,
                number_or(args, "hops", 2.0),
                &direction,
                link_types.as_ref(),
                MAX_NODES,
            )
            .await?;
        Ok(json!({
            "reached": reached.iter().map(|n| json!({ "type": n.kind, "id": n.id, "depth": n.depth, "via": n.via, "viaEdgeId": n.via_edge })).collect::<Vec<_>>(),
            "count": reached.len(),
        }))
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if matches!(name, "search_product_docs" | "read_product_doc") {
            return product_docs::run(&self.docs, name, args);
        }
        let in_space = ctx.in_space || ctx.space.is_some();
        if in_space && (ctx.space.is_none() || name == "traverse_knowledge") {
            return Err(ToolError::Failed(if name == "traverse_knowledge" {
                "traverse_knowledge is not available in a shared space: the graph walk is per user. Use get_backlinks instead.".into()
            } else {
                SPACE_REFUSAL.into()
            }));
        }
        match name {
            "knowledge_stats" => self.stats(&self.scope(ctx)?).await,
            "search_knowledge" => self.search(args, ctx).await,
            "read_knowledge" => self.read(args, ctx).await,
            "verify_knowledge" => self.verify(args, ctx).await,
            "cleanup_knowledge" => self.cleanup(args, ctx).await,
            "link_knowledge" => self.link(args, ctx).await,
            "get_backlinks" => self.backlinks(args, ctx).await,
            "traverse_knowledge" => self.traverse_handler(args, ctx).await,
            "index_file" | "index_directory" if self.indexer.is_some() => {
                let Some(indexer) = self.indexer.as_deref() else {
                    return Err(ToolError::Failed(QUERY_FAILED.into()));
                };
                if name == "index_file" {
                    self.index_file(indexer, args, ctx).await
                } else {
                    self.index_directory(indexer, args, ctx).await
                }
            }
            // index_file, index_directory without the caller's embedder.
            _ => Err(ToolError::Failed(format!(
                "knowledge__{name} is not available on this backend yet: indexing needs the embedding client."
            ))),
        }
    }
}

impl ToolGroup for Knowledge {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn capability_off(&self, handler: &Handler) -> Option<String> {
        (!self.embedding && NEEDS_EMBEDDING.contains(&handler.name))
            .then(|| EMBEDDING_OFF.to_owned())
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_number_keeps_its_digits() {
        assert_eq!(
            js_string(&json!(9_007_199_254_740_993_i64)),
            "9007199254740993"
        );
        assert_eq!(js_string(&json!(1.0)), "1");
    }

    #[tokio::test]
    async fn query_vectors_preserve_query_and_skip_keyword_embedding() {
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let group =
            Knowledge::new(db, PathBuf::new(), true).with_query_embedding(Arc::new(move |query| {
                seen.lock().unwrap().push(query);
                Box::pin(async { Ok(vec![0.0, -0.5, 1.0, 0.25]) })
            }));
        // Keyword lookup must work even when the provider is unavailable.
        assert_eq!(group.query_vector("keyword", "do not embed").await, None);
        assert!(calls.lock().unwrap().is_empty());
        let query = "  Überweisung 💶\ninvoice  ";
        for mode in ["semantic", "hybrid", "graph"] {
            assert_eq!(
                group.query_vector(mode, query).await,
                Some(vec![0.0, -0.5, 1.0, 0.25])
            );
        }
        assert_eq!(*calls.lock().unwrap(), vec![query; 3]);
    }

    #[tokio::test]
    async fn query_vectors_degrade_without_provider_on_error_and_on_empty_vector() {
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        let absent = Knowledge::new(db.clone(), PathBuf::new(), true);
        let failed =
            Knowledge::new(db.clone(), PathBuf::new(), true).with_query_embedding(Arc::new(|_| {
                Box::pin(async { Err("model offline".into()) })
            }));
        let empty = Knowledge::new(db, PathBuf::new(), true)
            .with_query_embedding(Arc::new(|_| Box::pin(async { Ok(Vec::new()) })));
        for group in [absent, failed, empty] {
            for mode in ["semantic", "hybrid", "graph", "keyword"] {
                assert_eq!(group.query_vector(mode, "invoice").await, None);
            }
        }
    }

    fn result(i: usize, source_id: &str, abs: Option<&str>) -> SearchResult {
        SearchResult {
            id: format!("e{i}"),
            content: format!("content {i} ").repeat(400),
            abstract_text: abs.map(str::to_owned),
            purpose: "document".into(),
            source_id: source_id.into(),
            similarity: 0.5,
            metadata: Value::Null,
            section_path: None,
            heading_level: None,
            repo_id: None,
            last_verified_at: None,
            age_days: None,
        }
    }

    async fn closed_pool() -> PgPool {
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        db
    }

    #[tokio::test]
    async fn relevance_drops_only_confident_noul_answers_below_the_threshold() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true).with_relevance(
            Arc::new(move |state, questions| {
                log.lock().unwrap().push((state, questions));
                Box::pin(async {
                    let answers = json!({
                        "p1": { "type": "noul", "p": 0.19 },
                        "p2": { "type": "noul", "p": 0.2 },
                        "p3": { "type": "other" },
                        "p5": { "type": "noul" },
                    });
                    answers.as_object().cloned()
                })
            }),
        );
        let hits: Vec<SearchResult> = (1..=5)
            .map(|i| result(i, "note:x", (i == 2).then_some("short abstract")))
            .collect();
        let kept = group.filter_relevance("q", hits).await;
        // p1 below 0.2 and p5 without a probability drop; p4 has no answer.
        assert_eq!(
            kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["e2", "e3", "e4"]
        );
        let calls = seen.lock().unwrap();
        let (state, questions) = &calls[0];
        assert_eq!(state["query"], "q");
        assert_eq!(state["passages"]["2"], "short abstract");
        assert_eq!(
            state["passages"]["1"]
                .as_str()
                .unwrap()
                .encode_utf16()
                .count(),
            1500
        );
        assert_eq!(
            questions["p3"]["instructions"],
            "Passage 3 contains information that helps answer the query."
        );
    }

    #[tokio::test]
    async fn relevance_keeps_everything_without_a_decision_or_for_one_hit() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = Arc::clone(&calls);
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true).with_relevance(
            Arc::new(move |_, _| {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { None })
            }),
        );
        assert_eq!(
            group
                .filter_relevance("q", vec![result(1, "a", None)])
                .await
                .len(),
            1
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let two = vec![result(1, "a", None), result(2, "b", None)];
        assert_eq!(group.filter_relevance("q", two).await.len(), 2);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let plain = Knowledge::new(closed_pool().await, PathBuf::new(), true);
        let two = vec![result(1, "a", None), result(2, "b", None)];
        assert_eq!(plain.filter_relevance("q", two).await.len(), 2);
    }

    fn level(levels: &SessionLevels, session: &str) -> Option<i64> {
        levels
            .levels
            .lock()
            .unwrap()
            .1
            .get(session)
            .map(|(l, _)| *l)
    }

    #[tokio::test]
    async fn read_knowledge_raises_only_for_document_hits_and_unreadable_levels_count_as_unclear() {
        let db = closed_pool().await;
        let levels = Arc::new(SessionLevels::new(db.clone(), true));
        let group =
            Knowledge::new(db, PathBuf::new(), true).with_session_levels(Arc::clone(&levels));
        // Notes and other sources carry no level; no session id, nothing raised.
        group
            .read_knowledge(
                "s1",
                ["note:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1", "/tmp/a.md"].into_iter(),
            )
            .await;
        group.read_knowledge("", std::iter::once("doc:x")).await;
        assert_eq!(level(&levels, "s1"), None);
        // A non-uuid document id is not looked up and counts as unclear (4);
        // the closed pool makes the level lookup fail, also unclear.
        group
            .read_knowledge("s2", std::iter::once("doc:not-a-uuid"))
            .await;
        assert_eq!(level(&levels, "s2"), Some(4));
        group
            .read_knowledge(
                "s3",
                std::iter::once("doc:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1"),
            )
            .await;
        assert_eq!(level(&levels, "s3"), Some(4));
        levels.settle().await;
    }

    #[tokio::test]
    async fn a_space_turn_uses_the_space_scope_and_a_guest_only_their_folders() {
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true).with_workspace(
            WorkspaceConfig {
                root_path: "/data".into(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
        );
        let space = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2";
        let mut ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            in_space: true,
            space: Some(crate::environment::SpaceRun {
                workspace_id: space.into(),
                ..Default::default()
            }),
            ..ToolContext::default()
        };
        assert_eq!(
            group.scope(&ctx).unwrap(),
            KnowledgeScope::Space {
                workspace_id: space.into(),
                guest: None
            }
        );
        if let Some(s) = ctx.space.as_mut() {
            s.guest_folders = Some(vec!["Plans".into()]);
        }
        assert_eq!(
            group.scope(&ctx).unwrap(),
            KnowledgeScope::Space {
                workspace_id: space.into(),
                guest: Some(GuestKnowledge {
                    folders: vec!["Plans".into()],
                    files_root: format!("/data/spaces/{space}/files"),
                }),
            }
        );
        // Without the resolved space the turn is refused, and the graph walk always is.
        let bare = ToolContext {
            in_space: true,
            ..ToolContext::default()
        };
        for (c, name) in [(&bare, "search_knowledge"), (&ctx, "traverse_knowledge")] {
            let err = group.run_async(name, &Map::new(), c).await.unwrap_err();
            assert!(err.message().contains("shared space"), "{}", err.message());
        }
        // A commenter cannot link.
        let err = group
            .run_async(
                "link_knowledge",
                json!({"to_ref": "x"}).as_object().unwrap(),
                &ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(err.message(), SPACE_READ_ONLY);
    }

    #[test]
    fn space_link_scope_binds_slugged_guest_folders_after_the_condition() {
        assert_eq!(
            space_link_scope(3, None),
            ("workspace_id = $1::uuid".into(), None)
        );
        let (sql, folders) =
            space_link_scope(4, Some(&["Plans".into(), "plans".into(), "!!".into()]));
        assert_eq!(folders, Some(vec!["plans".into()]));
        assert!(sql.contains("unnest($4::text[])"), "{sql}");
        assert!(
            sql.contains("from_type = 'note'") && sql.contains("to_id IS NULL OR"),
            "{sql}"
        );
    }

    #[test]
    fn globs_match_nodes_glob_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        for dir in ["a/.hid", "b/c", ".dot", "d.md", "../side/deep"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "a/x.md",
            "a/.h.md",
            "a/.hid/y.md",
            "b/c/z.txt",
            "b/c/Q.MD",
            ".top.md",
            "r.md",
            "d.md/inner.txt",
            "b/c/w[1].md",
            "b/c/w1.md",
            "b/c/wx.md",
            ".dot/v.md",
            "../side/deep/s.md",
            "../side/t.txt",
        ] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink("../b", root.join("a/lnk")).unwrap();
        let abs = root.to_string_lossy();
        let patterns = [
            "**/*.md".to_owned(),
            "*.md".into(),
            "**/*.{md,txt}".into(),
            "{*,r}.md".into(),
            "b/c/w[0-9].md".into(),
            "b/c/w[!0-9].md".into(),
            "b/c/w\\[1\\].md".into(),
            "b\\c\\w1.md".into(),
            "b/c/w[1.md".into(),
            "b/**".into(),
            "**/*.MD".into(),
            "a/**/*.md".into(),
            "**/.*.md".into(),
            ".*/*.md".into(),
            "**".into(),
            "../*/**/*.md".into(),
            "./b/../*.md".into(),
            "nope/*.md".into(),
            "a/lnk/*/*.txt".into(),
            "{a,b/{c,x}}/*.md".into(),
            "x{y}.md".into(),
            format!("{abs}/b/*/*.txt"),
        ];
        // Node's `globFiles`, recorded from the last commit with the Node
        // backend (see tests/common/saved.rs).
        let node: std::collections::BTreeMap<String, Vec<String>> = serde_json::from_str(
            include_str!("../tests/fixtures/node-answers/knowledge-globs.json"),
        )
        .unwrap();
        assert_eq!(node.len(), patterns.len());
        let base = tmp.path().to_string_lossy();
        for pattern in &patterns {
            let hits: Vec<String> = glob_files(&root, pattern)
                .iter()
                .map(|f| f.replace(&*base, "<tmp>"))
                .collect();
            let key = pattern.replace(&*base, "<tmp>");
            assert_eq!(hits, node[&key], "pattern {pattern}");
        }
    }

    fn indexer(calls: Arc<std::sync::atomic::AtomicUsize>) -> FileIndexer {
        FileIndexer {
            model: octipus_rag::EmbeddingModel::default(),
            embed: Arc::new(move |texts| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move { texts.iter().map(|_| Ok(vec![0.1, 0.2])).collect() })
            }),
            summarize: None,
        }
    }

    #[tokio::test]
    async fn indexing_stays_in_the_workspace_and_skips_code_blank_and_outside_files() {
        let root = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let user = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true)
            .with_workspace(WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            })
            .with_indexer(indexer(Arc::clone(&calls)));
        let ctx = ToolContext {
            user_id: user.into(),
            ..ToolContext::default()
        };
        let files = root
            .path()
            .join(format!("users/{user}/workspaces/default/files"));
        let args = |v: Value| v.as_object().cloned().unwrap();
        // The root is created on first use; a path outside it is refused.
        let err = group
            .run_async("index_file", &args(json!({"path": "/etc/passwd"})), &ctx)
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "Path '/etc/passwd' is outside allowed workspace directories"
        );
        assert!(files.is_dir());
        std::fs::create_dir_all(files.join("notes/deep")).unwrap();
        std::fs::write(files.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(files.join("notes/blank.md"), "  \n").unwrap();
        std::fs::write(files.join("notes/deep/a.md"), "# A\n\nbody").unwrap();
        // Node's glob skips dot files and yields a matching directory.
        std::fs::write(files.join("notes/.hidden.md"), "# H\n\nbody").unwrap();
        std::fs::create_dir_all(files.join("notes/dir.md")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", files.join("notes/leak.txt")).unwrap();
        let code = group
            .run_async("index_file", &args(json!({"path": "main.rs"})), &ctx)
            .await
            .unwrap();
        assert_eq!(
            code,
            json!({ "indexed": false, "error": octipus_rag::CODE_NOT_INDEXED_MESSAGE })
        );
        let blank = group
            .run_async("index_file", &args(json!({"path": "notes/blank.md"})), &ctx)
            .await
            .unwrap();
        assert_eq!(blank["chunks"], 0);
        let missing = group
            .run_async("index_file", &args(json!({"path": "nope.md"})), &ctx)
            .await
            .unwrap_err();
        assert!(
            missing.message().starts_with("File not found: "),
            "{}",
            missing.message()
        );
        let dir = group
            .run_async(
                "index_directory",
                &args(json!({"path": "notes", "patterns": "**/*.md, **/*.txt, *.rs"})),
                &ctx,
            )
            .await
            .unwrap();
        let notes = files.join("notes").to_string_lossy().into_owned();
        // blank.md counts (0 chunks); a.md reaches the (closed) database and fails;
        // dir.md fails to read as Node's readFile does; the symlink to a file
        // outside is skipped.
        assert_eq!(dir["filesIndexed"], 1);
        assert_eq!(dir["chunksStored"], 0);
        let errors: Vec<&str> = dir["errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors[0].starts_with(&format!("{notes}/deep/a.md: ")),
            "{errors:?}"
        );
        assert_eq!(
            errors[1],
            format!(
                "{notes}/dir.md: EISDIR: illegal operation on a directory, read '{notes}/dir.md'"
            )
        );
        assert_eq!(
            errors[2],
            format!("{notes}/leak.txt: skipped — resolves outside the allowed workspace")
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Without the caller's embedder the functions keep refusing.
        let plain = Knowledge::new(closed_pool().await, PathBuf::new(), true);
        assert!(
            plain
                .run_async("index_file", &args(json!({"path": "a.md"})), &ctx)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn repo_scope_limits_to_visible_repos_and_resolves_names_ids_and_paths() {
        let repo = |id: &str, name: &str| VisibleRepo {
            id: id.into(),
            name: name.into(),
            root_path: format!("/w/{id}"),
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true).with_repos(Arc::new(
            move |user, ws| {
                log.lock().unwrap().push((user, ws));
                let repos = vec![repo("r1", "Api"), repo("r2", "web"), repo("r3", "WEB")];
                Box::pin(async move { Ok(repos) })
            },
        ));
        let ctx = ToolContext {
            user_id: "u".into(),
            workspace_id: Some("w".into()),
            ..ToolContext::default()
        };
        let all = Some(vec!["r1".to_owned(), "r2".to_owned(), "r3".to_owned()]);
        let scope = group.repo_scope(None, &ctx).await.unwrap();
        assert_eq!(
            (scope.allowed_repo_ids.clone(), scope.repo_ids),
            (all.clone(), vec![])
        );
        let scope = group
            .repo_scope(Some(" api , /w/r2,r1 "), &ctx)
            .await
            .unwrap();
        assert_eq!(
            (scope.allowed_repo_ids, scope.repo_ids),
            (all, vec!["r1".into(), "r2".into()])
        );
        assert_eq!(
            seen.lock().unwrap()[0],
            ("u".to_owned(), Some("w".to_owned()))
        );
        let err = group.repo_scope(Some("web"), &ctx).await.unwrap_err();
        assert!(err.message().contains("is ambiguous"), "{}", err.message());
        let err = group.repo_scope(Some("gone"), &ctx).await.unwrap_err();
        assert_eq!(
            err.message(),
            "Unknown or unavailable repository \"gone\". Call list_repos and use its id or path."
        );
        let anonymous = ToolContext::default();
        assert_eq!(
            group
                .repo_scope(None, &anonymous)
                .await
                .unwrap()
                .allowed_repo_ids,
            Some(vec![])
        );
        assert!(group.repo_scope(Some("api"), &anonymous).await.is_err());
        // Without a registry: no repo rows, and a repos argument is refused.
        let plain = Knowledge::new(closed_pool().await, PathBuf::new(), true);
        assert_eq!(
            plain
                .repo_scope(Some(" , "), &ctx)
                .await
                .unwrap()
                .allowed_repo_ids,
            Some(vec![])
        );
        assert!(plain.repo_scope(Some("api"), &ctx).await.is_err());
    }

    #[test]
    fn to_fixed_rounds_exact_ties_away_from_zero() {
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(0.1875, 3), "0.188");
        assert_eq!(to_fixed(0.1, 3), "0.100");
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(0.3, 2), "0.30");
        assert_eq!(to_fixed(1.0, 3), "1.000");
    }

    #[tokio::test]
    async fn repo_registry_failure_never_expands_scope_or_queries_for_anonymous_users() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let group = Knowledge::new(closed_pool().await, PathBuf::new(), true).with_repos(Arc::new(
            move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err("registry unavailable".into()) })
            },
        ));
        let anonymous = ToolContext::default();
        let empty = group.repo_scope(None, &anonymous).await.unwrap();
        assert_eq!(empty.allowed_repo_ids, Some(vec![]));
        assert!(empty.repo_ids.is_empty());
        assert_eq!(
            group
                .repo_scope(Some("private"), &anonymous)
                .await
                .unwrap_err()
                .message(),
            "Repository-scoped search requires an authenticated user"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let signed_in = ToolContext {
            user_id: "user".into(),
            ..ToolContext::default()
        };
        for requested in [None, Some("private"), Some(" , ")] {
            assert_eq!(
                group
                    .repo_scope(requested, &signed_in)
                    .await
                    .unwrap_err()
                    .message(),
                "registry unavailable"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn entity_refs_follow_the_source_id_convention() {
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
        assert_eq!(
            entity_ref(&format!("note:{id}")),
            Some(("note".into(), id.into()))
        );
        assert_eq!(entity_ref(&format!("doc:{id}")), None);
        assert_eq!(entity_ref("note:/tmp/a.md"), None);
    }

    #[test]
    fn require_user_names_what_it_got() {
        let ctx = |u: &str| ToolContext {
            user_id: u.into(),
            ..ToolContext::default()
        };
        assert_eq!(
            require_user(&ctx("system"), "Knowledge access")
                .unwrap_err()
                .message(),
            "Knowledge access needs a signed-in user (got \"system\"); the knowledge base is per user"
        );
        assert!(
            require_user(&ctx(""), "X")
                .unwrap_err()
                .message()
                .contains("got no user id")
        );
    }
}
