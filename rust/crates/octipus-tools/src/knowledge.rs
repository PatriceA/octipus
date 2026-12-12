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
//! - `index_file` / `index_directory` (file indexer, moves with 4c) refuse
//!   while the capability is on;
//! - `filterRelevance` (a model decision) keeps every hit, Node's answer
//!   when no decision model is available;
//! - `readKnowledge` (raising the session's protection level for `doc:`
//!   hits): sessions live in Node;
//! - repository scoping (`repos`): no repo registry yet, so repository
//!   rows are not searched (`allowedRepoIds: []`) and a `repos` argument
//!   is refused;
//! - a turn in a shared space: refused (the context carries no guest
//!   folders or role).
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
use octipus_rag::{KnowledgeScope, SearchResult, SearchScope, push_scope_predicate, slugify};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder};

use crate::permissions::{Level, Permission};
use crate::product_docs::{self, ProductDocs};
use crate::profiles::is_uuid;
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
const QUERY_FAILED: &str = "Knowledge query failed.";
const MAX_NODES: usize = 200;

/// One `knowledge_links` row as the graph reads it.
const LINK_ROW: &str = "json_build_object('id', id, 'fromType', from_type, 'fromId', from_id,
    'toType', to_type, 'toId', to_id, 'linkType', link_type, 'label', label, 'origin', origin)::text";

/// `linkScope(userId)`: the user's personal edges, never a space's.
const LINK_SCOPE: &str = "user_id = $1::uuid AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))";

/// `generateEmbedding(query, 'query')`: the query embedded by the model bound
/// to the `embedding` topic, its query prefix prepended (`Err`: the provider
/// failed). The `octipus_models::embed` client with the install's host.
pub type QueryEmbedding =
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<f64>, String>> + Send>> + Send + Sync;

/// The `knowledge` group.
pub struct Knowledge {
    db: PgPool,
    docs: ProductDocs,
    /// The `embedding` capability is on (an install model bound to the topic).
    embedding: bool,
    query_embedding: Option<Arc<QueryEmbedding>>,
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
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), number_to_string),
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
        let knowledge = scope(ctx)?;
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
        if truthy_text(args, "repos").is_some_and(|r| r.split(',').any(|s| !s.trim().is_empty())) {
            return Err(ToolError::Failed(
                "Repository-scoped knowledge search is not available on this backend yet; omit repos.".into(),
            ));
        }
        let repo_scope = SearchScope {
            allowed_repo_ids: Some(Vec::new()),
            ..SearchScope::default()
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
        if results.is_empty() {
            return Ok(json!({
                "results": [],
                "message": format!("No knowledge above similarity {} matches \"{query}\". The knowledge base may not contain information on this topic — do NOT fabricate an answer.", to_fixed(min, 2)),
            }));
        }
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
        let user = require_user(ctx, "Knowledge access")?;
        let reached = self.traverse(user, &entries, 1.0, "both", None, 25).await?;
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
        let knowledge = scope(ctx)?;
        let id = js_string(args.get("id").unwrap_or(&Value::Null));
        let row: Option<(String, String, String, String, Option<String>)> = if is_uuid(&id) {
            let mut qb = Self::scoped(
                "SELECT id::text, content, purpose, source_id, metadata::text FROM embeddings WHERE ",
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
        let Some((id, content, purpose, source_id, metadata)) = row else {
            return Ok(json!({ "error": "Knowledge entry not found." }));
        };
        let metadata: Value = metadata
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
            .unwrap_or(Value::Null);
        let mut o = Map::new();
        o.insert("id".into(), json!(id));
        o.insert("content".into(), json!(content));
        o.insert("purpose".into(), json!(purpose));
        o.insert("sourceId".into(), json!(source_id));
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
        let knowledge = scope(ctx)?;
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
        let knowledge = scope(ctx)?;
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

    async fn links(
        &self,
        user: &str,
        condition: &str,
        binds: &[Value],
    ) -> Result<Vec<Value>, ToolError> {
        let sql =
            format!("SELECT {LINK_ROW} FROM knowledge_links WHERE {LINK_SCOPE} AND {condition}");
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(user.to_owned());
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
        let rows = q.fetch_all(&self.db).await.map_err(|e| db_failure(&e))?;
        rows.iter()
            .map(|r| serde_json::from_str(r).map_err(|e| ToolError::Failed(e.to_string())))
            .collect()
    }

    /// `KnowledgeGraph.traverse`: bounded BFS over resolved edges of one user.
    async fn traverse(
        &self,
        user: &str,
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
                        .links(user, "from_type = $2 AND from_id = ANY($3::uuid[])", &binds)
                        .await?
                    {
                        level.push((e, "out"));
                    }
                }
                if matches!(direction, "in" | "both") {
                    for e in self
                        .links(user, "to_type = $2 AND to_id = ANY($3::uuid[])", &binds)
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
        let user = require_user(ctx, "Knowledge access")?;
        let from_id = js_string(args.get("from_id").unwrap_or(&Value::Null));
        for (name, id) in [("from_id", Some(&from_id)), ("to_id", to_id.as_ref())] {
            if let Some(id) = id.filter(|id| !is_uuid(id)) {
                return Err(ToolError::Failed(format!(
                    "{name} must be an entity UUID, got \"{id}\"."
                )));
            }
        }
        let row: (String, bool) = sqlx::query_as(
            "INSERT INTO knowledge_links (user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, label, origin, created_by_agent_id)
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6::uuid, $7, $8, $9, 'agent', $10)
             ON CONFLICT (user_id, from_type, from_id, to_ref, link_type) DO UPDATE SET
               label = EXCLUDED.label, origin = EXCLUDED.origin, confidence = NULL,
               to_id = COALESCE(EXCLUDED.to_id, knowledge_links.to_id),
               to_type = COALESCE(EXCLUDED.to_type, knowledge_links.to_type),
               updated_at = now()
             RETURNING id::text, to_id IS NOT NULL",
        )
        .bind(user)
        .bind(&ctx.workspace_id)
        .bind(js_string(args.get("from_type").unwrap_or(&Value::Null)))
        .bind(&from_id)
        .bind(truthy_text(args, "to_type"))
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
        let user = require_user(ctx, "Knowledge access")?;
        let links = if let Some(r) = truthy_text(args, "ref") {
            self.links(user, "to_ref = $2", &[json!(slugify(&r))])
                .await?
        } else if let (Some(t), Some(id)) = (
            truthy_text(args, "entity_type"),
            truthy_text(args, "entity_id"),
        ) {
            if is_uuid(&id) {
                self.links(
                    user,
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
        let user = require_user(ctx, "Knowledge access")?;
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
                user,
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
        if ctx.in_space {
            return Err(ToolError::Failed(if name == "traverse_knowledge" {
                "traverse_knowledge is not available in a shared space: the graph walk is per user. Use get_backlinks instead.".into()
            } else {
                SPACE_REFUSAL.into()
            }));
        }
        match name {
            "knowledge_stats" => self.stats(&scope(ctx)?).await,
            "search_knowledge" => self.search(args, ctx).await,
            "read_knowledge" => self.read(args, ctx).await,
            "verify_knowledge" => self.verify(args, ctx).await,
            "cleanup_knowledge" => self.cleanup(args, ctx).await,
            "link_knowledge" => self.link(args, ctx).await,
            "get_backlinks" => self.backlinks(args, ctx).await,
            "traverse_knowledge" => self.traverse_handler(args, ctx).await,
            // index_file, index_directory: the file indexer moves with 4c.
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

    #[test]
    fn to_fixed_rounds_exact_ties_away_from_zero() {
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(0.1875, 3), "0.188");
        assert_eq!(to_fixed(0.1, 3), "0.100");
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(0.3, 2), "0.30");
        assert_eq!(to_fixed(1.0, 3), "1.000");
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
