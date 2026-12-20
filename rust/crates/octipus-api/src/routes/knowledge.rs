//! `/api/knowledge` (src/api/routes/knowledge.ts): reads, deletion and cleanup.
//!
//! Native: the list (`listAll`), one entry (`readById`) and the cleanup
//! history (`getCleanupHistory`) in the personal and the audited install
//! scope (src/core/rag/knowledge-scope.ts, src/core/rag/embeddings.ts), the
//! stats (`getStats`, DB only), readiness (the KB self-check,
//! src/core/rag/health.ts) and search (`search` / `ftsSearch` /
//! `hybridSearch` through `octipus-rag`, the query embedded by
//! `octipus_models::embed`, repo ids checked against the Rust repo graph),
//! with or without an embedding model (the capability gate,
//! src/core/capabilities/gates.ts).
//!
//! The self-check verdict is this process's own, as Node's is its own: there
//! is no boot check here; search runs the check itself when it has no
//! verdict for the bound model yet (Node's boot check and its re-check when
//! the capability turns on). See [`Kb`].
//!
//! File indexing (`POST /index`) is native too ([`index`]).
//!
//! Space reads include the guest's folder restrictions.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{Method, StatusCode};
use chrono::{SecondsFormat, Utc};
use octipus_models::embed::{EmbedContext, EmbedHost, EmbedUsage, embed};
use octipus_models::image_lane::ModelRow;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, UsageCall};
use octipus_models::vision::LiteLlmProxy;
use octipus_rag::{GuestKnowledge, KnowledgeScope, SearchScope, push_scope_predicate};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, QueryBuilder};

use super::DecodedParam;
use super::notes::{body_object, rows};
use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::settings::Settings;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace, js_trim};

/// `capabilityOffText('embedding')` (src/shared/capabilities.ts).
const EMBEDDING_OFF: &str = "Search & memory is not configured on this install: it needs an embedding model. An admin sets it up on the Topics page.";

/// `ISO` timestamp as `Date.toISOString` writes it.
macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}

/// `notArchivedNoteSql`: an archived note's chunks are out of the listing.
const NOT_ARCHIVED: &str = "NOT EXISTS (SELECT 1 FROM notes archived_note
    WHERE archived_note.archived_at IS NOT NULL AND 'note:' || archived_note.id::text = e.source_id)";

/// The bodies the native handlers parse.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    method == Method::POST && matches!(rest, "/search" | "/cleanup" | "/index")
}

/// The `embedding` capability resolver: an enabled install model explicitly
/// bound to the `embedding` topic (`getModelForTopic` + `explicitlyBound`).
pub(crate) async fn embedding_on(db: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_config WHERE is_enabled AND owner_user_id IS NULL
           AND (topic_roles->>'embedding' = 'primary' OR 'embedding' = ANY(topics)))",
    )
    .fetch_one(db)
    .await
}

/// `capabilityRefused(set, 'embedding')`.
pub(crate) fn embedding_refused() -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": EMBEDDING_OFF,
            "code": "capability_not_configured",
            "capability": "embedding",
            "setupHref": "/topics",
        }),
    )
}

/// `scopeQuery`: absent, `personal` or `install`.
fn scope_param(q: &std::collections::HashMap<String, String>) -> Result<bool, Failure> {
    match q.get("scope").map(String::as_str) {
        None | Some("personal") => Ok(false),
        Some("install") => Ok(true),
        Some(_) => Err(Failure::Validation("query".into())),
    }
}

/// A resolved knowledge scope: `(user id, workspace id, install)`.
type Scope = (String, Option<String>, bool);

/// Shared readers use the active membership and guest folder predicate also used by retrieval.
async fn knowledge_scope(
    state: &AppState,
    principal: &Principal,
    scope: &Scope,
) -> Result<Result<KnowledgeScope, Reply>, Failure> {
    use super::spaces;

    let (user, workspace, install) = scope;
    if *install {
        return Ok(Ok(KnowledgeScope::Install));
    }
    let Some(Workspace::Shared { id, .. }) = &principal.workspace else {
        return Ok(Ok(KnowledgeScope::Personal {
            user_id: user.clone(),
            workspace_id: workspace.clone(),
        }));
    };
    match space_scope(state, user, id).await {
        Ok(scope) => Ok(Ok(scope)),
        Err(refusal) => spaces::done(Err(refusal)).map(Err),
    }
}

/// `agentKnowledgeScope` in a space: the space's rows, a guest's only in
/// their folders. Refused unless `user` is a member who may read.
pub(crate) async fn space_scope(
    state: &AppState,
    user: &str,
    id: &str,
) -> Result<KnowledgeScope, super::spaces::Refusal> {
    use super::spaces::{self, Sp};

    let space = Sp::new(state).await?;
    let member = spaces::require_can(spaces::membership_of(&space, user, id).await?, "read")?;
    let guest = (member.role == "guest").then(|| GuestKnowledge {
        folders: member.scope.map_or_else(Vec::new, |scope| scope.folders),
        files_root: octipus_rag::posix_join(
            space
                .setting("workspace.rootPath")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            &format!("spaces/{id}/files"),
        ),
    });
    Ok(KnowledgeScope::Space {
        workspace_id: id.to_owned(),
        guest,
    })
}

fn visible_query(prefix: &str, scope: &KnowledgeScope) -> QueryBuilder<Postgres> {
    let mut query = QueryBuilder::new(prefix.to_owned());
    push_scope_predicate(&mut query, scope, true);
    query
}

/// `requestScope` for a read: the personal scope, or the install scope for
/// an admin (audited). `Err` is the route's refusal.
async fn request_scope(
    db: &PgPool,
    p: &Principal,
    install: bool,
    op: &str,
    details: Map<String, Value>,
) -> Result<Result<Scope, Reply>, Failure> {
    let Some(user) = &p.user else {
        return Ok(Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )));
    };
    if !install {
        // `principalKnowledgeScope` → `requireUserId`: the knowledge base is per user.
        if !is_uuid(&user.id) {
            return Err(Failure::internal(format!(
                "Knowledge access needs a signed-in user (got \"{}\")",
                user.id
            )));
        }
        let ws = match &p.workspace {
            Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.clone()),
            None => None,
        };
        return Ok(Ok((user.id.clone(), ws, false)));
    }
    if !user.is_admin {
        return Ok(Err(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Install scope requires an admin" }),
        )));
    }
    let resource = details.get("id").and_then(Value::as_str).map(str::to_owned);
    let mut all = Map::new();
    all.insert("op".into(), Value::String(op.into()));
    all.extend(details);
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'knowledge_install_access', 'knowledge', $2, $3::jsonb)",
    )
    .bind(&user.id)
    .bind(resource)
    .bind(Value::Object(all).to_string())
    .execute(db)
    .await?;
    Ok(Ok((user.id.clone(), None, true)))
}

macro_rules! scope_or_reply {
    ($e:expr) => {
        match $e? {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        }
    };
}

/// `query.x ? parseInt(query.x, 10) : fallback`. NaN serializes as null.
fn int_param(q: &std::collections::HashMap<String, String>, key: &str, fallback: f64) -> f64 {
    q.get(key)
        .filter(|v| !v.is_empty())
        .map_or(fallback, |value| js_parse_int(value).unwrap_or(f64::NAN))
}

/// `metadata || {}`.
fn metadata_or_empty(mut row: Value) -> Value {
    if let Some(m) = row.get_mut("metadata") {
        let falsy = match m {
            Value::Null => true,
            Value::Bool(b) => !*b,
            Value::Number(n) => n.as_f64().is_none_or(|f| f == 0.0),
            Value::String(s) => s.is_empty(),
            _ => false,
        };
        if falsy {
            *m = json!({});
        }
    }
    row
}

/// `GET /api/knowledge/readiness`: off while no embedding model is
/// configured, else a fresh self-check (503 when it fails); a non-admin
/// learns only the verdict.
pub(crate) async fn readiness(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let db = state.db()?;
    if !embedding_on(db).await? {
        return Ok(Reply::ok(json!({
            "ready": false,
            "configured": false,
            "reason": EMBEDDING_OFF,
            "lastCheckedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        })));
    }
    let host = Host::new(&state).await?;
    let (bound, check) = bound_check(&state, &host).await;
    let verdict = KB.run(bound, check).await;
    let status = if verdict.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if principal.is_admin() {
        return Ok(Reply::status(status, verdict.report.clone()));
    }
    let mut out =
        json!({ "ready": verdict.ready, "lastCheckedAt": verdict.report["lastCheckedAt"] });
    if !verdict.ready {
        out["reason"] = json!("Knowledge base is not ready. Ask an administrator to check it.");
    }
    Ok(Reply::status(status, out))
}

/// Node's `onCapabilitiesChanged` handler: a knowledge base that just got
/// its embedding model is self-checked in the background (`was_on` read
/// before the write).
// ponytail: called from the topic binding write only; model enable/disable
// paths that flip the capability skip it, add there when they publish
// `capabilities:changed`.
pub(crate) async fn self_check_if_embedding_turned_on(state: &Arc<AppState>, was_on: bool) {
    let Ok(db) = state.db() else { return };
    match embedding_on(db).await {
        Ok(true) if !was_on => {}
        Ok(_) => return,
        Err(err) => {
            tracing::error!(%err, "KB self-check after an embedding model was configured failed");
            return;
        }
    }
    let Ok(host) = Host::new(state).await else {
        return;
    };
    let (bound, check) = bound_check(state, &host).await;
    drop(KB.start(bound, check));
}

/// The services an embedding call of this route reads (`EmbedHost`): the
/// model registry, the system vault, the front's environment and settings
/// (`config.ollama`, `config.litellm`) and the usage log.
struct Host<'a> {
    native: &'a Native,
    registry: ModelRegistry,
    settings: Option<Arc<Settings>>,
}

impl<'a> Host<'a> {
    async fn new(state: &'a AppState) -> Result<Self, Failure> {
        let native = state
            .native
            .as_ref()
            .ok_or_else(|| Failure::internal("native route without a database"))?;
        Ok(Self {
            registry: ModelRegistry::new(native.db.clone()),
            settings: native.settings().current().await,
            native,
        })
    }

    fn db(&self) -> &PgPool {
        &self.native.db
    }

    fn setting(&self, key: &str) -> Option<&Value> {
        self.settings.as_ref()?.service.get(key)
    }

    fn setting_text(&self, key: &str) -> Option<String> {
        self.setting(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    fn setting_ms(&self, key: &str, fallback: u64) -> Duration {
        Duration::from_millis(
            self.setting(key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 0.0)
                // ponytail: settings hold milliseconds far below u64::MAX.
                .map_or(fallback, |n| {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let ms = n as u64;
                    ms
                }),
        )
    }

    /// The row bound to the `embedding` topic (`getModelForTopic`).
    async fn topic(&self) -> Option<ModelConfigRow> {
        self.registry
            .get_model_for_topic("embedding")
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "embedding topic lookup failed");
                None
            })
    }
}

/// A registry row as the model clients read it.
fn model_row(r: ModelConfigRow) -> ModelRow {
    ModelRow {
        topic_roles: r.topic_roles.as_object().cloned(),
        topics: r.topics.unwrap_or_default(),
        name: r.name,
        provider: r.provider,
        model_id: r.model_id,
        owner_user_id: r.owner_user_id,
        metadata: r.metadata,
        id: r.id,
        supports_vision: r.supports_vision,
        endpoint: r.endpoint,
        api_key_ref: r.api_key_ref,
    }
}

impl EmbedHost for Host<'_> {
    fn local_engine(&self) -> Result<Arc<octipus_models::local_engine::LocalEngine>, String> {
        super::local_engine::supervisor()
            .map(Arc::clone)
            .map_err(|error| error.to_string())
    }

    async fn topic_row(&self, topic: &str) -> Option<ModelRow> {
        (topic == "embedding").then_some(())?;
        self.topic().await.map(model_row)
    }
    async fn row(&self, name: &str) -> Option<ModelRow> {
        self.registry
            .get_model(name)
            .await
            .ok()
            .flatten()
            .map(model_row)
    }
    async fn row_by_model_id(&self, model_id: &str) -> Option<ModelRow> {
        self.registry
            .get_model_by_model_id(model_id, None)
            .await
            .ok()
            .flatten()
            .map(model_row)
    }
    async fn assert_may_leave(
        &self,
        row: &ModelRow,
        session_id: Option<&str>,
        _via: &str,
    ) -> Result<(), String> {
        // A knowledge route call carries no session and no content level:
        // `carriedLevel` stays below 3, so any row may be used.
        // ponytail: protection routing is not native; a session-bound call
        // fails closed until it is.
        match session_id {
            None => Ok(()),
            Some(_) => Err(format!(
                "Protection routing for {} is not available on this backend yet",
                row.model_id
            )),
        }
    }
    async fn secret(&self, name: &str) -> Option<String> {
        let keys = self.native.vault_keys().await.ok()?;
        super::vault::get_by_name(self.db(), &keys, "system", name)
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }
    fn env(&self, name: &str) -> Option<String> {
        self.native.settings().env().get(name).cloned()
    }
    fn ollama_url(&self) -> Option<String> {
        self.setting_text("ollama.url")
    }
    fn ollama_timeout(&self) -> Duration {
        self.setting_ms("ollama.requestTimeout", 300_000)
    }
    fn litellm(&self) -> Option<LiteLlmProxy> {
        Some(LiteLlmProxy {
            url: self.setting_text("litellm.proxyUrl")?,
            api_key: self.setting_text("litellm.apiKey"),
            timeout: self.setting_ms("litellm.timeout", 120_000),
            max_retries: self
                .setting("litellm.maxRetries")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(3),
        })
    }
    async fn record_usage(&self, u: EmbedUsage) {
        let call = UsageCall {
            user_id: &u.user_id,
            model_name: &u.model_name,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            provider: Some(&u.provider),
            lookup_by_model_id: u.lookup_by_model_id,
        };
        if let Err(err) = self.registry.log_usage_with_cost(&call, u.options).await {
            tracing::warn!(%err, "Failed to record embedding usage");
        }
    }
}

/// `EmbeddingService.generateEmbedding(text, side)`: the bound row's
/// prefix for `side` (`metadata.embedPrefixes`), then one embed call.
async fn generate_embedding(
    host: &Host<'_>,
    text: &str,
    side: &str,
    user_id: Option<&str>,
) -> Result<Vec<f64>, String> {
    let row = host.topic().await.ok_or_else(|| {
        "No model mapped to topic \"embedding\". Assign one in the Models page.".to_owned()
    })?;
    let prefix = row.metadata["embedPrefixes"][side]
        .as_str()
        .unwrap_or_default();
    let ctx = EmbedContext {
        user_id: user_id.map(str::to_owned),
        model_config_name: Some(row.name.clone()),
        ..EmbedContext::default()
    };
    let vectors = embed(
        host,
        &[format!("{prefix}{text}")],
        Some(&row.model_id),
        &ctx,
    )
    .await?;
    vectors
        .into_iter()
        .next()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            format!(
                "Embedding provider returned empty vector for model {}",
                row.model_id
            )
        })
}

/// Embed a recall-evaluation query with the same model binding as search.
pub(crate) async fn recall_embedding(
    state: &AppState,
    query: &str,
    user: &str,
) -> Result<Vec<f64>, String> {
    let host = Host::new(state).await.map_err(|err| err.to_string())?;
    generate_embedding(&host, query, "query", Some(user)).await
}

/// One finished self-check.
#[derive(Clone, Debug)]
struct Verdict {
    ready: bool,
    /// Node's `KBReadiness`, `lastCheckedAt` as `toISOString`.
    report: Value,
    /// The bound row the check ran against ([`binding`]).
    binding: String,
    finished: Instant,
}

/// The self-check state of this process (src/core/rag/health.ts: `cached`,
/// `inFlight`). A verdict counts for the binding it checked: a different
/// bound row (Node: the capability turning on, which re-runs the check) has
/// no verdict until one runs.
struct Kb {
    cached: std::sync::Mutex<Option<Verdict>>,
    /// Held while a check runs: callers that waited share its verdict.
    running: tokio::sync::Mutex<()>,
}

static KB: LazyLock<Kb> = LazyLock::new(|| Kb {
    cached: std::sync::Mutex::new(None),
    running: tokio::sync::Mutex::new(()),
});

/// `PROBE_SOURCE_ID`: the self-check's probe row.
const PROBE_SOURCE_ID: &str = "__kb_health_probe_id__";

/// The identity of the bound embedding row a verdict holds for.
fn binding(row: Option<&ModelConfigRow>) -> String {
    row.map_or_else(String::new, |r| {
        format!(
            "{}|{}|{}|{:?}|{}",
            r.id, r.provider, r.model_id, r.endpoint, r.metadata["embedPrefixes"]
        )
    })
}

impl Kb {
    fn cached(&self) -> Option<Verdict> {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// `runKBSelfCheck()` for the bound row `bound`: a verdict for `bound`
    /// finished after this call is shared, else `check` runs and is cached.
    /// Spawned, so a caller that stops waiting (search's 30 s, a dropped
    /// request) never cancels a running check or loses its verdict.
    fn start<F>(&'static self, bound: String, check: F) -> tokio::task::JoinHandle<Verdict>
    where
        F: std::future::Future<Output = Verdict> + Send + 'static,
    {
        let asked = Instant::now();
        tokio::spawn(async move {
            let _running = self.running.lock().await;
            if let Some(v) = self
                .cached()
                .filter(|v| v.finished >= asked && v.binding == bound)
            {
                return v;
            }
            let verdict = check.await;
            *self
                .cached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verdict.clone());
            verdict
        })
    }

    /// [`Kb::start`] and its verdict; a panicked check is a failed verdict
    /// (not cached).
    async fn run<F>(&'static self, bound: String, check: F) -> Verdict
    where
        F: std::future::Future<Output = Verdict> + Send + 'static,
    {
        self.start(bound.clone(), check)
            .await
            .unwrap_or_else(|e| Verdict::failed(bound, &format!("self-check aborted: {e}")))
    }

    /// `ensureKBReady`: `None` when ready, else the 503 body
    /// (`kbNotReadyResponse`). Without a verdict for the bound row the check
    /// runs, waited for at most `wait` (`awaitKBReadiness`, 30 s); the check
    /// itself keeps running past it.
    async fn ensure_ready<F>(
        &'static self,
        bound: String,
        check: F,
        wait: Duration,
    ) -> Option<Value>
    where
        F: std::future::Future<Output = Verdict> + Send + 'static,
    {
        let verdict = match self.cached().filter(|v| v.binding == bound) {
            Some(v) => Some(v),
            None => match tokio::time::timeout(wait, self.start(bound.clone(), check)).await {
                Ok(Ok(v)) => Some(v),
                Ok(Err(e)) => Some(Verdict::failed(bound, &format!("self-check aborted: {e}"))),
                Err(_) => None,
            },
        };
        match verdict {
            Some(v) if v.ready => None,
            Some(v) => {
                let reason = v.report["reason"].as_str().unwrap_or("unknown reason");
                tracing::warn!(kb = %v.report, "KB endpoint rejected with 503 — KB not ready");
                Some(
                    json!({ "error": format!("Knowledge base is not ready: {reason}"), "kb": v.report }),
                )
            }
            None => Some(json!({
                "error": "Knowledge base is not ready: self-check is still running — retry shortly",
                "kb": null,
            })),
        }
    }
}

impl Verdict {
    /// A verdict without a run check (Node's report shape, `checks` absent).
    fn failed(binding: String, reason: &str) -> Self {
        Self {
            ready: false,
            report: json!({
                "ready": false,
                "reason": reason,
                "lastCheckedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            }),
            binding,
            finished: Instant::now(),
        }
    }
}

/// The bound row and an owned self-check against it, for [`Kb`]: the check
/// may outlive the request that started it.
async fn bound_check(
    state: &Arc<AppState>,
    host: &Host<'_>,
) -> (
    String,
    impl std::future::Future<Output = Verdict> + Send + 'static,
) {
    let bound = binding(host.topic().await.as_ref());
    let state = Arc::clone(state);
    let fallback = bound.clone();
    let check = async move {
        match Host::new(&state).await {
            Ok(host) => self_check(&host).await,
            Err(_) => Verdict::failed(fallback, "native route without a database"),
        }
    };
    (bound, check)
}

/// `selfCheck`: the database answers, the bound model embeds a probe, and a
/// probe row round-trips through `embeddings`.
async fn self_check(host: &Host<'_>) -> Verdict {
    let bound = binding(host.topic().await.as_ref());
    let db_detail = sqlx::query("SELECT 1")
        .execute(host.db())
        .await
        .err()
        .map(|e| e.to_string());
    let mut db = json!({ "ok": db_detail.is_none() });
    if let Some(d) = &db_detail {
        db["detail"] = json!(d);
    }

    let probe = generate_embedding(host, "kb health probe", "document", None).await;
    // Best-effort, after the call, like Node's report.
    let model_id = match &probe {
        Ok(_) => host.topic().await.map(|r| r.model_id),
        Err(_) => None,
    };
    let mut embedding = match &probe {
        Ok(v) => json!({ "ok": true, "detail": format!("vector length {}", v.len()) }),
        Err(e) => json!({ "ok": false, "detail": e }),
    };
    if let Some(m) = &model_id {
        embedding["modelId"] = json!(m);
    }

    let vector_write = match (&db_detail, &probe) {
        (None, Ok(v)) => match write_probe(host.db(), v, model_id.as_deref()).await {
            Ok(()) => json!({ "ok": true, "detail": "insert+delete probe round-tripped" }),
            Err(e) => json!({ "ok": false, "detail": e.to_string() }),
        },
        (Some(_), _) => json!({ "ok": false, "detail": "skipped: db not healthy" }),
        (None, Err(_)) => json!({ "ok": false, "detail": "skipped: embedding provider not ready" }),
    };

    let mut failed = Vec::new();
    for (name, check) in [
        ("db", &db),
        ("embedding", &embedding),
        ("vectorWrite", &vector_write),
    ] {
        if check["ok"] != true {
            let detail = check["detail"].as_str().unwrap_or("undefined");
            failed.push(format!("{name}({detail})"));
        }
    }
    let ready = failed.is_empty();
    let mut report = json!({
        "ready": ready,
        "checks": { "db": db, "embeddingModel": embedding, "vectorWrite": vector_write },
        "lastCheckedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    if ready {
        tracing::info!(%report, "Knowledge base self-check PASSED");
    } else {
        report["reason"] = json!(failed.join(" | "));
        tracing::error!(%report, "Knowledge base self-check FAILED — KB endpoints will return 503 until configuration is fixed");
    }
    Verdict {
        ready,
        report,
        binding: bound,
        finished: Instant::now(),
    }
}

/// Insert the probe row, then delete it and any straggler of an earlier run.
async fn write_probe(
    db: &PgPool,
    vector: &[f64],
    model_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    let content = "kb health probe";
    let model = model_id.filter(|m| !m.is_empty()).unwrap_or("probe");
    let literal = format!(
        "[{}]",
        vector
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    sqlx::query_scalar::<_, String>(
        "INSERT INTO embeddings (source_id, content, embedding, model, metadata, purpose, content_sha256, embedding_version)
         VALUES ($1, $2, $3::vector, $4, '{}'::jsonb, 'ephemeral', $5, $6) RETURNING id::text",
    )
    .bind(PROBE_SOURCE_ID)
    .bind(content)
    .bind(literal)
    .bind(model)
    .bind(octipus_rag::sha256_hex(content))
    .bind(format!("{model}/{}", vector.len()))
    .fetch_one(db)
    .await?;
    sqlx::query("DELETE FROM embeddings WHERE purpose = 'ephemeral' AND source_id = $1")
        .bind(PROBE_SOURCE_ID)
        .execute(db)
        .await?;
    Ok(())
}

/// `GET /api/knowledge/stats?scope`: the route schema, the capability gate,
/// the scope, then `getStats` (grouped by purpose, models, content length,
/// age and abstract coverage; no archived-note filter, like Node).
pub(crate) async fn stats(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    if !embedding_on(db).await? {
        return Ok(embedding_refused());
    }
    let scope = scope_or_reply!(request_scope(db, &principal, install, "stats", Map::new()).await);
    let scope = scope_or_reply!(knowledge_scope(&state, &principal, &scope).await);
    // Node's counts in one statement; `min/max(created_at)::text` is the
    // session's text form, as Node's `pg` reads it.
    let text: String = visible_query(
        "WITH v AS MATERIALIZED (SELECT e.purpose, length(e.content) AS content_length, e.created_at, e.abstract IS NOT NULL AS has_abstract FROM embeddings e WHERE ",
        &scope,
    )
        .push(") SELECT json_build_object(
           'total', (SELECT count(*)::int FROM v),
           'byPurpose', (SELECT coalesce(json_object_agg(purpose, n), '{}')
                           FROM (SELECT purpose, count(*)::int AS n FROM v GROUP BY purpose) p),
           'avgContentLength', (SELECT coalesce(avg(content_length), 0)::int FROM v),
           'oldestEntry', (SELECT min(created_at)::text FROM v),
           'newestEntry', (SELECT max(created_at)::text FROM v),
           'ageDistribution', (SELECT json_build_object(
              'last24h', count(*) FILTER (WHERE created_at >= now() - interval '24 hours')::int,
              'last7d', count(*) FILTER (WHERE created_at >= now() - interval '7 days' AND created_at < now() - interval '24 hours')::int,
              'last30d', count(*) FILTER (WHERE created_at >= now() - interval '30 days' AND created_at < now() - interval '7 days')::int,
              'older', count(*) FILTER (WHERE created_at < now() - interval '30 days')::int) FROM v),
           'abstractCoverage', (SELECT json_build_object(
              'withAbstract', count(*) FILTER (WHERE has_abstract)::int,
              'withoutAbstract', count(*) FILTER (WHERE NOT has_abstract)::int) FROM v)
         )::text")
    .build_query_scalar()
    .fetch_one(db)
    .await?;
    // Node's own statement: `DISTINCT` has no order, so the plan (and with it
    // the order Node returns) has to be the same one.
    let models: Vec<String> = visible_query(
        "SELECT DISTINCT model FROM embeddings e WHERE model IS NOT NULL AND ",
        &scope,
    )
    .build_query_scalar()
    .fetch_all(db)
    .await?;
    let mut out = rows(&[text])?.remove(0);
    out["models"] = json!(models);
    Ok(Reply::ok(out))
}

/// The search body schema (`query` a string; `mode`, `limit`, `purpose`,
/// `minSimilarity`, `repoIds` typed when present): 422 otherwise.
fn search_body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    let b = body_object(bytes)?;
    let ok = |key: &str, f: fn(&Value) -> bool| b.get(key).is_none_or(f);
    let valid = matches!(b.get("query"), Some(Value::String(_)))
        && ok("mode", |v| {
            matches!(v.as_str(), Some("hybrid" | "semantic" | "keyword"))
        })
        && ok("limit", Value::is_number)
        && ok("purpose", Value::is_string)
        && ok("minSimilarity", Value::is_number)
        && ok("repoIds", |v| {
            v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        });
    if valid {
        Ok(b)
    } else {
        Err(Failure::Validation("body".into()))
    }
}

/// The ids of the requester's repositories (`loadRepoGraph({ userId,
/// workspaceId })`, the request's workspace whatever the knowledge scope).
/// `Err` is the message.
async fn known_repos(native: &Native, p: &Principal, user: &str) -> Result<Vec<String>, String> {
    if matches!(p.workspace, Some(Workspace::Shared { .. })) {
        return Ok(Vec::new());
    }
    let workspace_id = match &p.workspace {
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        _ => None,
    };
    let graph = match super::workspace::config_paths(native).await {
        Ok(paths) => {
            crate::repo_graph::load_repo_graph(&native.db, &paths, user, workspace_id).await
        }
        Err(e) => Err(e),
    };
    match graph {
        Ok(g) => Ok(g.repos.into_iter().map(|r| r.id).collect()),
        Err(Failure::Internal(m) | Failure::Validation(m)) => Err(m),
    }
}

/// A search result as Node sends it: `ftsSearch` rows carry neither
/// `lastVerifiedAt` nor `ageDays`.
fn result_json(r: octipus_rag::SearchResult) -> Value {
    let keyword = r.age_days.is_none();
    let mut v = serde_json::to_value(r).unwrap_or_default();
    if keyword && let Some(o) = v.as_object_mut() {
        o.remove("lastVerifiedAt");
        o.remove("ageDays");
    }
    v
}

/// `POST /api/knowledge/search?scope`: the route schemas, the capability
/// gate, the self-check verdict, the scope, the repo ids (the requester's
/// repo graph), then the search in the requested mode with Node's default
/// thresholds (hybrid 0.3, semantic 0.35, keyword 0).
pub(crate) async fn search(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let b = search_body(&bytes)?;
    let query = b.get("query").and_then(Value::as_str).unwrap_or_default();
    let db = state.db()?;
    if !embedding_on(db).await? {
        return Ok(embedding_refused());
    }
    let host = Host::new(&state).await?;
    let (bound, check) = bound_check(&state, &host).await;
    if let Some(body) = KB.ensure_ready(bound, check, Duration::from_secs(30)).await {
        return Ok(Reply::status(StatusCode::SERVICE_UNAVAILABLE, body));
    }

    let mode = b.get("mode").and_then(Value::as_str).unwrap_or("hybrid");
    let limit = b.get("limit").and_then(Value::as_f64).unwrap_or(10.0);
    let purposes: Vec<String> = b
        .get("purpose")
        .and_then(Value::as_str)
        .map(|p| vec![p.to_owned()])
        .unwrap_or_default();
    let repo_ids: Vec<String> = b
        .get("repoIds")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut details = Map::new();
    details.insert("query".into(), Value::String(query.to_owned()));
    let scope = scope_or_reply!(request_scope(db, &principal, install, "search", details).await);
    let knowledge = scope_or_reply!(knowledge_scope(&state, &principal, &scope).await);
    let (user, _, _) = scope;
    let threshold = b
        .get("minSimilarity")
        .cloned()
        .unwrap_or_else(|| match mode {
            "semantic" => json!(0.35),
            "keyword" => json!(0),
            _ => json!(0.3),
        });
    let failed = |message: String| {
        tracing::error!(%message, mode, query, user_id = %user, "Knowledge search failed");
        Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": format!("Search failed: {message}") }),
        )
    };
    let allowed = match known_repos(host.native, &principal, &user).await {
        Ok(ids) => ids,
        Err(m) => return Ok(failed(m)),
    };
    if repo_ids.iter().any(|id| !allowed.contains(id)) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown or unavailable repository id" }),
        ));
    }
    if limit < 0.0 {
        return Ok(failed("LIMIT must not be negative".into()));
    }
    if !limit.is_finite() || limit.fract() != 0.0 || limit >= 9_223_372_036_854_775_808.0 {
        return Ok(failed("Invalid bigint search limit".into()));
    }
    if query.contains('\0') || purposes.iter().any(|purpose| purpose.contains('\0')) {
        return Ok(failed("PostgreSQL text contains a NUL byte".into()));
    }
    #[allow(clippy::cast_possible_truncation)] // integral and range checked above
    let limit = limit as i64;
    let scope = SearchScope {
        repo_ids,
        allowed_repo_ids: Some(allowed),
        ..SearchScope::default()
    };
    let find = Find {
        knowledge: &knowledge,
        query,
        limit,
        purposes: &purposes,
        min_similarity: threshold.as_f64().unwrap_or_default(),
        scope: &scope,
        user: &user,
    };
    match find.run(db, &host, mode).await {
        Ok(results) => Ok(Reply::ok(json!({
            "results": results.into_iter().map(result_json).collect::<Vec<_>>(),
            "mode": mode,
            "query": query,
            "minSimilarity": threshold,
        }))),
        Err(e) => Ok(failed(e.to_string())),
    }
}

/// One search request's arguments, run in its mode.
struct Find<'a> {
    knowledge: &'a KnowledgeScope,
    query: &'a str,
    limit: i64,
    purposes: &'a [String],
    min_similarity: f64,
    scope: &'a SearchScope,
    user: &'a str,
}

impl Find<'_> {
    /// `ftsSearch`, `search` (no results when the query cannot be
    /// embedded) or `hybridSearch` (keyword-only then).
    async fn run(
        &self,
        db: &PgPool,
        host: &Host<'_>,
        mode: &str,
    ) -> Result<Vec<octipus_rag::SearchResult>, octipus_rag::Error> {
        match mode {
            "keyword" => {
                octipus_rag::fts_search(
                    db,
                    self.knowledge,
                    self.query,
                    self.limit,
                    self.purposes,
                    self.scope,
                )
                .await
            }
            "semantic" => {
                match generate_embedding(host, self.query, "query", Some(self.user)).await {
                    Ok(v) => {
                        octipus_rag::vector_search(
                            db,
                            self.knowledge,
                            &v,
                            self.limit,
                            self.purposes,
                            self.min_similarity,
                            self.scope,
                        )
                        .await
                    }
                    Err(err) => {
                        tracing::error!(%err, query_length = self.query.chars().count(), "Semantic search unavailable — embedding provider failed. Returning empty results.");
                        Ok(Vec::new())
                    }
                }
            }
            _ => {
                let v = generate_embedding(host, self.query, "query", Some(self.user))
                    .await
                    .inspect_err(|err| {
                        tracing::warn!(%err, "Hybrid search: embedding failed, falling back to keyword-only (FTS)");
                    })
                    .ok();
                octipus_rag::hybrid_search(
                    db,
                    self.knowledge,
                    self.query,
                    v.as_deref(),
                    self.limit,
                    self.purposes,
                    0.6,
                    self.min_similarity,
                    self.scope,
                )
                .await
            }
        }
    }
}

/// `GET /api/knowledge?limit&offset&purpose&scope` (`listAll`).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let install = scope_param(&q)?;
    let db = state.db()?;
    let limit = int_param(&q, "limit", 50.0);
    let offset = int_param(&q, "offset", 0.0);
    let purpose = q.get("purpose").filter(|p| !p.is_empty()).cloned();
    let mut details = Map::new();
    details.insert(
        "purpose".into(),
        purpose.clone().map_or(Value::Null, Value::String),
    );
    let scope = scope_or_reply!(request_scope(db, &principal, install, "list", details).await);
    let scope = scope_or_reply!(knowledge_scope(&state, &principal, &scope).await);
    // JSON is built on the page only: built inside the sorted query it ran for every
    // visible row (31,666 on the soak copy) before the top-N sort.
    let select = format!(
        "SELECT json_build_object('id', e.id, 'purpose', e.purpose, 'sourceId', e.source_id,
                'abstract', e.abstract, 'metadata', e.metadata, 'createdAt', {})::text
           FROM (SELECT e.id, e.purpose, e.source_id, e.abstract, e.metadata, e.created_at FROM embeddings e WHERE ",
        iso!("e.created_at")
    );
    let mut entries = visible_query(&select, &scope);
    entries.push(" AND ").push(NOT_ARCHIVED);
    let mut total = visible_query("SELECT count(*)::int FROM embeddings e WHERE ", &scope);
    if let Some(purpose) = purpose {
        entries.push(" AND e.purpose = ").push_bind(purpose.clone());
        total.push(" AND e.purpose = ").push_bind(purpose);
    }
    entries.push(" ORDER BY e.created_at DESC");
    if limit >= 0.0 {
        entries
            .push(" LIMIT ")
            .push_bind(octipus_models::js::number_to_string(limit))
            .push("::text::bigint");
    }
    if !offset.is_nan() && offset != 0.0 {
        entries
            .push(" OFFSET ")
            .push_bind(octipus_models::js::number_to_string(offset))
            .push("::text::bigint");
    }
    entries.push(") e ORDER BY e.created_at DESC");
    let entries_sql = entries.sql().as_str().to_owned();
    let (entries, total): (Vec<String>, i32) = match tokio::try_join!(
        entries.build_query_scalar().fetch_all(db),
        total.build_query_scalar().fetch_one(db)
    ) {
        Ok(page) => page,
        Err(err) => {
            tracing::error!(%err, "Knowledge list failed");
            let scope_ids: Vec<&str> = match &scope {
                KnowledgeScope::Personal {
                    user_id,
                    workspace_id,
                } => std::iter::once(user_id.as_str())
                    .chain(workspace_id.as_deref())
                    .collect(),
                KnowledgeScope::Space { workspace_id, .. } => vec![workspace_id],
                KnowledgeScope::Install => Vec::new(),
            };
            let params = scope_ids.join(",");
            return Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":format!("Failed to list knowledge entries: Failed query: {entries_sql}\nparams: {params}")}),
            ));
        }
    };
    let entries: Vec<Value> = rows(&entries)?.into_iter().map(metadata_or_empty).collect();
    Ok(Reply::ok(json!({
        "entries": entries,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

/// `GET /api/knowledge/{id}?scope` (`readById`).
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    let mut details = Map::new();
    details.insert("id".into(), Value::String(id.clone()));
    let scope = scope_or_reply!(request_scope(db, &principal, install, "read", details).await);
    let scope = scope_or_reply!(knowledge_scope(&state, &principal, &scope).await);
    let text: Option<String> = if is_uuid(&id) {
        let select = format!(
            "SELECT json_build_object('id', e.id, 'content', e.content, 'abstract', e.abstract,
                    'purpose', e.purpose, 'sourceId', e.source_id, 'similarity', 1,
                    'metadata', e.metadata, 'createdAt', {})::text
               FROM embeddings e WHERE ",
            iso!("e.created_at")
        );
        visible_query(&select, &scope)
            .push(" AND e.id = ")
            .push_bind(&id)
            .push("::uuid LIMIT 1")
            .build_query_scalar()
            .fetch_optional(db)
            .await?
    } else {
        None
    };
    Ok(match text {
        Some(t) => Reply::ok(metadata_or_empty(rows(&[t])?.remove(0))),
        None => Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Knowledge entry not found" }),
        ),
    })
}

/// A knowledge write authorizes the space role before resolving its scope.
async fn write_scope(
    db: &PgPool,
    principal: &Principal,
    install: bool,
    op: &str,
    details: Map<String, Value>,
) -> Result<Result<Scope, Reply>, Failure> {
    use super::spaces::{self, Membership};

    if !install && let Some(Workspace::Shared { role, archived, .. }) = &principal.workspace {
        let granted = if *archived {
            spaces::refuse("archived", "This space is archived")
        } else {
            spaces::require_can(
                Some(Membership {
                    role: role.clone(),
                    scope: None,
                    remote: None,
                }),
                "write",
            )
        };
        if let Err(refusal) = granted {
            return spaces::done(Err(refusal)).map(Err);
        }
    }
    request_scope(db, principal, install, op, details).await
}

/// Scope for mutation, excluding globally visible product documentation.
const WRITE_VISIBLE: &str = "($3 OR
    ($4 AND e.workspace_id = $2::uuid) OR
    (NOT $4 AND e.user_id = $1::uuid
      AND ($2::uuid IS NULL OR e.workspace_id = $2::uuid OR e.workspace_id IS NULL)
      AND (e.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = e.workspace_id AND w.kind = 'personal'))))";

/// `DELETE /api/knowledge/{id}`.
pub(crate) async fn delete_entry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    let space = matches!(principal.workspace, Some(Workspace::Shared { .. }));
    let details = Map::from_iter([("id".into(), json!(id))]);
    let (user, ws, all) =
        scope_or_reply!(write_scope(db, &principal, install, "delete", details).await);
    let deleted = is_uuid(&id)
        && sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM embeddings e WHERE e.id = $5::uuid AND {WRITE_VISIBLE}"
        )))
        .bind(user)
        .bind(ws)
        .bind(all)
        .bind(space)
        .bind(id)
        .execute(db)
        .await?
        .rows_affected()
            != 0;
    Ok(if deleted {
        Reply::ok(json!({ "deleted": true }))
    } else {
        Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Knowledge entry not found" }),
        )
    })
}

/// A missing file in an index request: the caller's mistake (400).
static USER_ERROR: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new("(?i)file not found|ENOENT").ok());

/// `POST /api/knowledge/index`: a file or a directory of the caller's
/// workspace (`WorkspaceFS.forRequest`) indexed as documents into their
/// knowledge, after the capability gate, the write permission, the path
/// sandbox and the self-check verdict, in Node's order.
#[allow(clippy::too_many_lines)] // Node's gate order, one place
pub(crate) async fn index(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let text = |key: &str| match b.get(key) {
        None => Ok(None),
        Some(Value::String(v)) => Ok(Some(v.as_str())),
        Some(_) => Err(Failure::Validation("body".into())),
    };
    let path = text("path")?.ok_or_else(|| Failure::Validation("body".into()))?;
    let directory = match text("type")? {
        None | Some("file") => false,
        Some("directory") => true,
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let purpose = text("purpose")?;
    let patterns = text("patterns")?;
    let Some(user) = &principal.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    let db = state.db()?;
    if !embedding_on(db).await? {
        return Ok(embedding_refused());
    }
    if purpose == Some("code") {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": octipus_rag::CODE_NOT_INDEXED_MESSAGE }),
        ));
    }
    // `contentRepos(principal).can('write')`, then `principalKnowledgeOwner`.
    let space = match &principal.workspace {
        Some(Workspace::Shared {
            id, role, archived, ..
        }) => {
            use super::spaces::{self, Membership};
            let granted = if *archived {
                spaces::refuse("archived", "This space is archived")
            } else {
                spaces::require_can(
                    Some(Membership {
                        role: role.clone(),
                        scope: None,
                        remote: None,
                    }),
                    "write",
                )
            };
            if let Err(refusal) = granted {
                return spaces::done(Err(refusal));
            }
            Some(id.as_str())
        }
        _ => None,
    };
    if !is_uuid(&user.id) {
        return Err(Failure::internal(format!(
            "Knowledge indexing needs a signed-in user (got \"{}\")",
            user.id
        )));
    }
    let ws = match &principal.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    let owner = octipus_rag::KnowledgeOwner::User {
        owner_user_id: user.id.clone(),
        workspace_id: ws.map(str::to_owned),
    };
    let fs = request_fs(&state, db, &user.id, ws, space).await?;
    let Ok(safe) = fs.resolve(path) else {
        tracing::warn!(path, user_id = %user.id, "Index request rejected — path outside workspace");
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Path '{path}' is outside allowed workspace directories") }),
        ));
    };
    let host = Host::new(&state).await?;
    let (bound, check) = bound_check(&state, &host).await;
    if let Some(body) = KB.ensure_ready(bound, check, Duration::from_secs(30)).await {
        return Ok(Reply::status(StatusCode::SERVICE_UNAVAILABLE, body));
    }
    let failed = |message: String| {
        tracing::error!(%message, path = safe, directory, user_id = %user.id, "Index request failed");
        let status = if USER_ERROR.as_ref().is_some_and(|re| re.is_match(&message)) {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Reply::status(status, json!({ "error": message }))
    };
    let indexer = match crate::note_embed::file_indexer(&user.id, ws).await {
        Ok(indexer) => indexer,
        Err(message) => return Ok(failed(message)),
    };
    if directory {
        let globs: Vec<String> = patterns.map_or_else(
            || vec!["**/*.md".to_owned(), "**/*.txt".to_owned()],
            |p| p.split(',').map(|p| js_trim(p).to_owned()).collect(),
        );
        let result =
            octipus_tools::index_directory_at(db, &indexer, &owner, &fs, &safe, &globs).await;
        let errors = result["errors"].as_array().map_or(0, Vec::len);
        tracing::info!(path = safe, files_indexed = %result["filesIndexed"], chunks_stored = %result["chunksStored"], errors, user_id = %user.id, "Directory indexed");
        if result["filesIndexed"] == 0 && errors > 0 {
            let first = result["errors"][0].as_str().unwrap_or_default();
            let mut out = json!({
                "error": format!("Failed to index any files — {errors} error(s). First: {first}"),
            });
            if let (Some(o), Some(r)) = (out.as_object_mut(), result.as_object()) {
                o.extend(r.clone());
            }
            return Ok(Reply::status(StatusCode::INTERNAL_SERVER_ERROR, out));
        }
        return Ok(Reply::ok(result));
    }
    if octipus_rag::is_code_file(&safe) {
        tracing::info!(path = safe, user_id = %user.id, "Index request rejected — raw code file");
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": octipus_rag::CODE_NOT_INDEXED_MESSAGE }),
        ));
    }
    match octipus_tools::index_file_at(db, &indexer, &owner, &safe).await {
        Ok(chunks) => {
            tracing::info!(path = safe, chunks, user_id = %user.id, "File indexed");
            Ok(Reply::ok(
                json!({ "filesIndexed": 1, "chunksStored": chunks, "errors": [] }),
            ))
        }
        Err(message) => Ok(failed(message)),
    }
}

/// `WorkspaceFS.forRequest(principal)`: the space's files in a space (a
/// writer is never a guest), else the caller's workspace files with
/// `additionalPaths` and the `assistant-` scratch prefixes.
async fn request_fs(
    state: &AppState,
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
    space: Option<&str>,
) -> Result<octipus_tools::workspace_fs::WorkspaceFs, Failure> {
    use octipus_tools::workspace_fs::WorkspaceFs;
    let settings = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let config = super::tools::workspace_config(&settings.service);
    if let Some(id) = space {
        return WorkspaceFs::for_space(&config, id, None).map_err(Failure::internal);
    }
    let paths = crate::repo_graph::WorkspacePaths {
        root: config.root_path.clone(),
        additional: config.additional_paths.clone(),
    };
    let root = crate::repo_graph::personal_files_root(db, &paths, user, ws).await?;
    let tmp = std::env::temp_dir();
    let mut extra: Vec<String> = config.additional_paths.clone();
    extra.push("/tmp/assistant-".to_owned());
    extra.push(format!(
        "{}/assistant-",
        tmp.to_string_lossy().trim_end_matches('/')
    ));
    Ok(WorkspaceFs::with_root(&root, &extra))
}

/// `POST /api/knowledge/cleanup`.
pub(crate) async fn cleanup(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let number = |key: &str, default| {
        body.get(key).map_or(Ok(default), |v| {
            v.as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| Failure::Validation("body".into()))
        })
    };
    let age = number("maxAgeDays", 30.0)?;
    let length = number("minContentLength", 50.0)?;
    let dry = body.get("dryRun").map_or(Ok(false), |v| {
        v.as_bool()
            .ok_or_else(|| Failure::Validation("body".into()))
    })?;
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    let space = matches!(principal.workspace, Some(Workspace::Shared { .. }));
    let details = Map::from_iter([("dryRun".into(), json!(dry))]);
    let scope = scope_or_reply!(write_scope(db, &principal, install, "cleanup", details).await);
    match cleanup_rows(db, scope, space, age, length, dry, "manual").await {
        Ok(result) => Ok(Reply::ok(result)),
        Err(err) => {
            tracing::error!(%err, "Knowledge cleanup failed");
            Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({
                    "error": format!("Cleanup failed: {err}"),
                }),
            ))
        }
    }
}

/// Classify against one snapshot. Dry runs count overlaps like Node's passes,
/// while a live run counts each row in the first pass that would remove it.
/// `triggered_by` is the audit row's (`manual`, or the cron's `scheduled`).
pub(crate) async fn cleanup_rows(
    db: &PgPool,
    (user, workspace, install): Scope,
    space: bool,
    age: f64,
    length: f64,
    dry: bool,
    triggered_by: &str,
) -> Result<Value, sqlx::Error> {
    let start = Instant::now();
    let result: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH owned AS (
            SELECT e.id, e.purpose::text AS purpose,
              (p.max_age_days IS NOT NULL AND e.created_at < now() - p.max_age_days * interval '1 day'
                OR p.lfu_min_access IS NOT NULL AND p.lfu_min_age_days IS NOT NULL
                  AND e.access_count < p.lfu_min_access AND e.created_at < now() - p.lfu_min_age_days * interval '1 day') AS retention,
              coalesce((e.purpose = 'document'
                AND e.source_id ~ '^[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}$'
                AND NOT EXISTS (SELECT 1 FROM documents d WHERE d.id::text = e.source_id)), false) AS orphan,
              (e.purpose = 'ephemeral' AND e.created_at < now() - $5::float8 * interval '1 day') AS stale,
              (length(e.content) < $6::float8 AND e.content NOT LIKE '[%'
                AND e.metadata->>'source' IS DISTINCT FROM 'octipus-docs') AS short
            FROM embeddings e LEFT JOIN retention_policies p ON p.purpose = e.purpose::text
            WHERE {WRITE_VISIBLE}
        ), matched AS (
            SELECT id, purpose, retention,
              (orphan AND ($7 OR NOT retention)) AS orphan,
              (stale AND ($7 OR NOT (retention OR orphan))) AS stale,
              (short AND ($7 OR NOT (retention OR orphan OR stale))) AS short
            FROM owned
        ), deleted AS (
            DELETE FROM embeddings e USING matched m WHERE NOT $7 AND e.id = m.id
              AND (m.retention OR m.orphan OR m.stale OR m.short) AND {WRITE_VISIBLE}
            RETURNING e.id
        ), counts AS (
            SELECT count(*)::int AS before, count(*) FILTER (WHERE orphan)::int AS orphan,
              count(*) FILTER (WHERE stale)::int AS stale, count(*) FILTER (WHERE short)::int AS short,
              count(*) FILTER (WHERE retention)::int AS retention
            FROM matched
        ), purposes AS (
            SELECT purpose, count(*)::int AS n FROM matched WHERE retention GROUP BY purpose
        )
        SELECT jsonb_build_object(
            'orphanedDocuments', orphan, 'staleAgentOutputs', stale, 'shortEntries', short,
            'duplicates', 0, 'byPurpose', coalesce((SELECT jsonb_object_agg(purpose, n) FROM purposes), '{{}}'::jsonb),
            'total', orphan + stale + short + retention,
            'before', before, 'after', before - (SELECT count(*) FROM deleted)
        )::text FROM counts"
    )))
    .bind(&user).bind(&workspace).bind(install).bind(space).bind(age).bind(length).bind(dry)
    .fetch_one(db).await?;
    if let Err(err) = sqlx::query(
        "INSERT INTO cleanup_audit_log (user_id, workspace_id, dry_run, max_age_days, min_content_length,
            orphaned_documents, stale_agent_outputs, short_entries, total_removed, total_before, total_after, duration_ms, triggered_by)
         VALUES ($1::uuid, $2::uuid, $3, $4::text::integer, $5::text::integer,
                ($6::text::jsonb ->> 'orphanedDocuments')::integer, ($6::text::jsonb ->> 'staleAgentOutputs')::integer, ($6::text::jsonb ->> 'shortEntries')::integer,
                ($6::text::jsonb ->> 'total')::integer, ($6::text::jsonb ->> 'before')::integer, ($6::text::jsonb ->> 'after')::integer, $7, $8)"
    )
    .bind((!install && !space).then_some(user)).bind(workspace).bind(dry)
    .bind(age.to_string()).bind(length.to_string()).bind(&result)
    .bind(i32::try_from(start.elapsed().as_millis()).unwrap_or(i32::MAX))
    .bind(triggered_by)
    .execute(db).await {
        tracing::warn!(%err, "Failed to write cleanup audit log");
    }
    let mut result =
        serde_json::from_str::<Value>(&result).map_err(|err| sqlx::Error::Decode(Box::new(err)))?;
    if let Some(fields) = result.as_object_mut() {
        fields.remove("before");
        fields.remove("after");
    }
    Ok(result)
}

/// `GET /api/knowledge/cleanup-history?limit&scope` (`getCleanupHistory`):
/// a personal scope sees the user's runs, the install scope every run.
pub(crate) async fn cleanup_history(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let install = scope_param(&q)?;
    let db = state.db()?;
    let scope = scope_or_reply!(
        request_scope(db, &principal, install, "cleanup-history", Map::new()).await
    );
    let scope = scope_or_reply!(knowledge_scope(&state, &principal, &scope).await);
    let (user, workspace, all) = match scope {
        KnowledgeScope::Personal { user_id, .. } => (Some(user_id), None, false),
        KnowledgeScope::Space { workspace_id, .. } => (None, Some(workspace_id), false),
        KnowledgeScope::Install => (None, None, true),
    };
    let limit = int_param(&q, "limit", 20.0);
    let limit = (limit >= 0.0).then(|| octipus_models::js::number_to_string(limit));
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', c.id, 'triggeredBy', c.triggered_by, 'dryRun', c.dry_run,
                'orphanedDocuments', c.orphaned_documents, 'staleAgentOutputs', c.stale_agent_outputs,
                'shortEntries', c.short_entries, 'duplicates', c.duplicates,
                'totalRemoved', c.total_removed, 'totalBefore', c.total_before,
                'totalAfter', c.total_after, 'durationMs', c.duration_ms, 'createdAt', {})::text
           FROM cleanup_audit_log c WHERE $3 OR c.user_id = $1::uuid OR c.workspace_id = $2::uuid
          ORDER BY c.created_at DESC LIMIT $4::text::bigint",
        iso!("c.created_at")
    )))
    .bind(&user)
    .bind(&workspace)
    .bind(all)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(json!({ "history": rows(&texts)? })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaked_kb() -> &'static Kb {
        Box::leak(Box::new(Kb {
            cached: std::sync::Mutex::new(None),
            running: tokio::sync::Mutex::new(()),
        }))
    }

    /// A check for `bound` that takes `delay`, counts its runs and answers ready.
    fn counted(
        bound: &str,
        delay: Duration,
        runs: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl std::future::Future<Output = Verdict> + Send + 'static {
        let (bound, runs) = (bound.to_owned(), Arc::clone(runs));
        async move {
            tokio::time::sleep(delay).await;
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut v = Verdict::failed(bound, "");
            v.ready = true;
            v
        }
    }

    #[tokio::test]
    async fn slow_self_check_outlives_the_search_wait() {
        let kb = leaked_kb();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let body = kb
            .ensure_ready(
                "m1".into(),
                counted("m1", Duration::from_millis(200), &runs),
                Duration::from_millis(20),
            )
            .await
            .unwrap();
        assert_eq!(body["kb"], Value::Null, "{body}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "check was cancelled"
        );
        let next = kb
            .ensure_ready(
                "m1".into(),
                counted("m1", Duration::ZERO, &runs),
                Duration::from_millis(20),
            )
            .await;
        assert!(next.is_none(), "cached verdict not used: {next:?}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dropped_request_does_not_cancel_the_self_check() {
        let kb = leaked_kb();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let check = counted("m1", Duration::from_millis(150), &runs);
        let request = tokio::spawn(async move { kb.run("m1".into(), check).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(kb.cached().is_some_and(|v| v.ready && v.binding == "m1"));
    }

    #[tokio::test]
    async fn rebind_during_a_check_gets_its_own_verdict() {
        let kb = leaked_kb();
        let (r1, r2) = (
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let first = kb.start("m1".into(), counted("m1", Duration::from_millis(100), &r1));
        tokio::time::sleep(Duration::from_millis(10)).await;
        // Same row while m1 runs: shares it. Another row: runs its own check.
        let same = kb.run("m1".into(), counted("m1", Duration::ZERO, &r1));
        let other = kb.run("m2".into(), counted("m2", Duration::ZERO, &r2));
        let (same, other) = tokio::join!(same, other);
        assert_eq!(first.await.unwrap().binding, "m1");
        assert_eq!(same.binding, "m1");
        assert_eq!(other.binding, "m2", "m1 verdict shared with an m2 caller");
        assert_eq!(r1.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(r2.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(kb.cached().unwrap().binding, "m2");
    }

    #[tokio::test]
    async fn concurrent_callers_share_a_failed_self_check() {
        let kb = leaked_kb();
        let (release, released) = tokio::sync::oneshot::channel();
        let first = kb.start("m1".into(), async move {
            released.await.unwrap();
            Verdict::failed("m1".into(), "provider unavailable")
        });
        // Both request timestamps precede completion, independent of scheduling.
        let second = kb.start("m1".into(), async {
            panic!("concurrent request must share the failed check");
        });
        release.send(()).unwrap();
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();
        assert!(!first.ready);
        assert_eq!(second.binding, "m1");
        assert_eq!(first.report, second.report);
        assert_eq!(first.finished, second.finished);
        assert_eq!(kb.cached().unwrap().report, first.report);
    }

    #[tokio::test]
    async fn failed_verdict_is_cached_until_readiness_explicitly_rechecks() {
        let kb = leaked_kb();
        let failed = kb
            .run("m1".into(), async {
                Verdict::failed("m1".into(), "embedding(unavailable)")
            })
            .await;
        let body = kb
            .ensure_ready(
                "m1".into(),
                async { panic!("cached failure must not trigger another check") },
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(body["kb"], failed.report);
        assert_eq!(
            body["error"],
            "Knowledge base is not ready: embedding(unavailable)"
        );

        // A later explicit readiness request must refresh even the same binding.
        tokio::time::sleep(Duration::from_millis(1)).await;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            kb.run("m1".into(), counted("m1", Duration::ZERO, &runs))
                .await
                .ready
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            kb.ensure_ready(
                "m1".into(),
                async { panic!("refreshed success must be cached") },
                Duration::ZERO,
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn panicked_self_check_returns_failure_without_poisoning_retry() {
        let kb = leaked_kb();
        let body = kb
            .ensure_ready(
                "m1".into(),
                async { panic!("probe panic") },
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert_eq!(body["kb"]["ready"], false);
        assert!(
            body["kb"]["reason"]
                .as_str()
                .unwrap()
                .starts_with("self-check aborted:")
        );
        assert!(kb.cached().is_none(), "panic must not cache a verdict");
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            kb.ensure_ready(
                "m1".into(),
                counted("m1", Duration::ZERO, &runs),
                Duration::from_secs(30),
            )
            .await
            .is_none()
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(kb.cached().unwrap().ready);
    }

    #[test]
    fn search_schema_preserves_empty_unicode_and_numeric_boundaries() {
        for body in [
            json!({"query": ""}),
            json!({"query": "東京 🦀", "mode": "keyword", "limit": 0, "repoIds": []}),
            json!({"query": "x", "mode": "semantic", "minSimilarity": 0}),
            json!({"query": "x", "mode": "hybrid", "minSimilarity": 1}),
            json!({"query": "x", "limit": 9_007_199_254_740_991_u64}),
            json!({"query": "x", "purpose": "", "repoIds": ["", "same", "same"]}),
        ] {
            let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
            let parsed = search_body(&bytes).unwrap();
            for (key, value) in body.as_object().unwrap() {
                assert_eq!(parsed.get(key), Some(value), "{body}");
            }
        }
    }

    #[test]
    fn search_schema_rejects_nulls_wrong_types_and_mixed_repo_ids() {
        for body in [
            json!(null),
            json!([]),
            json!({}),
            json!({"query": 1}),
            json!({"query": "x", "mode": "Semantic"}),
            json!({"query": "x", "mode": null}),
            json!({"query": "x", "limit": true}),
            json!({"query": "x", "purpose": []}),
            json!({"query": "x", "minSimilarity": "0.3"}),
            json!({"query": "x", "repoIds": null}),
            json!({"query": "x", "repoIds": "repo"}),
            json!({"query": "x", "repoIds": ["repo", null]}),
            json!({"query": "x", "repoIds": ["repo", 1]}),
        ] {
            let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
            assert!(
                matches!(search_body(&bytes), Err(Failure::Validation(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn keyword_results_drop_the_age_fields_like_fts_search() {
        let r = octipus_rag::SearchResult {
            id: "i".into(),
            content: "c".into(),
            abstract_text: None,
            purpose: "document".into(),
            source_id: "s".into(),
            similarity: 0.1,
            metadata: json!({}),
            section_path: None,
            heading_level: None,
            repo_id: None,
            last_verified_at: None,
            age_days: None,
        };
        let keyword = result_json(r.clone());
        assert!(keyword.get("ageDays").is_none() && keyword.get("lastVerifiedAt").is_none());
        let vector = result_json(octipus_rag::SearchResult {
            age_days: Some(0),
            ..r
        });
        assert_eq!(vector["ageDays"], 0);
        assert_eq!(vector["lastVerifiedAt"], Value::Null);
    }

    #[test]
    fn metadata_falls_back_to_an_empty_object_like_or() {
        for falsy in [json!(null), json!(false), json!(0), json!("")] {
            assert_eq!(
                metadata_or_empty(json!({ "metadata": falsy }))["metadata"],
                json!({})
            );
        }
        let kept = json!({ "metadata": { "a": 1 } });
        assert_eq!(metadata_or_empty(kept.clone()), kept);
    }

    #[test]
    fn scope_query_accepts_the_two_literals_only() {
        let q = |v: &str| query_map(Some(&format!("scope={v}")));
        assert!(!scope_param(&query_map(None)).unwrap());
        assert!(!scope_param(&q("personal")).unwrap());
        assert!(scope_param(&q("install")).unwrap());
        assert!(scope_param(&q("")).is_err());
        assert!(scope_param(&q("Install")).is_err());
    }

    #[test]
    fn pagination_preserves_zero_and_fifteen_digit_boundary() {
        for (raw, expected) in [
            (None, 50.0),
            (Some("limit="), 50.0),
            (Some("limit=0"), 0.0),
            (Some("limit=000000000000001"), 1.0),
            (Some("limit=999999999999999"), 999_999_999_999_999.0),
            (Some("limit=+1.5"), 1.0),
        ] {
            assert!((int_param(&query_map(raw), "limit", 50.0) - expected).abs() < f64::EPSILON);
        }
        assert!(int_param(&query_map(Some("offset=")), "offset", 0.0).abs() < f64::EPSILON);
        assert!(int_param(&query_map(Some("offset=abc")), "offset", 0.0).is_nan());
    }

    #[test]
    fn metadata_retains_truthy_non_objects_and_missing_field() {
        for value in [
            json!(true),
            json!(-1),
            json!(0.5),
            json!("0"),
            json!([]),
            json!([null]),
        ] {
            let row = json!({"metadata": value, "content": "unchanged"});
            assert_eq!(metadata_or_empty(row.clone()), row);
        }
        assert_eq!(
            metadata_or_empty(json!({"content":"unchanged"})),
            json!({"content":"unchanged"})
        );
    }
}
