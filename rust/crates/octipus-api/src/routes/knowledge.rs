//! `/api/knowledge` (src/api/routes/knowledge.ts): the read operations.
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
//! Node keeps: every request acting in a space (space scope, guest folders),
//! a search `limit` that is not a plain non-negative integer or a NUL in the
//! query or purpose (Postgres's error texts), and the writes (`DELETE /{id}`,
//! `/cleanup`, `/index`: consistency audit, MOVE-WITH-4c).

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use chrono::{SecondsFormat, Utc};
use octipus_models::embed::{EmbedContext, EmbedHost, EmbedUsage, embed};
use octipus_models::image_lane::ModelRow;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, UsageCall};
use octipus_models::vision::LiteLlmProxy;
use octipus_rag::{KnowledgeScope, SearchScope};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{body_object, escapes_ok, rows};
use super::notifications::{js_parse_int, query_map};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::settings::Settings;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};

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

/// `scopePredicate(scope, 'read', 'e')`: `$1` user id, `$2` workspace id,
/// `$3` install (every row). Personal: own rows of the request's workspace
/// or user-level ones, never a space's; product docs for everyone.
const VISIBLE: &str = "($3 OR (e.user_id = $1::uuid
      AND ($2::uuid IS NULL OR e.workspace_id = $2::uuid OR e.workspace_id IS NULL)
      AND (e.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = e.workspace_id AND pw.kind = 'personal')))
    OR (e.user_id IS NULL AND e.metadata->>'source' = 'octipus-docs'))";

/// `notArchivedNoteSql`: an archived note's chunks are out of the listing.
const NOT_ARCHIVED: &str = "NOT EXISTS (SELECT 1 FROM notes archived_note
    WHERE archived_note.archived_at IS NOT NULL AND 'note:' || archived_note.id::text = e.source_id)";

/// The bodies the native handlers parse.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    method == Method::POST && rest == "/search"
}

/// A request acting in a space: the space scope (and a guest's folders) is
/// Node's.
pub(crate) fn node_scope(path: &str, principal: &Principal) -> bool {
    path.strip_prefix("/api/knowledge")
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        && matches!(principal.workspace, Some(Workspace::Shared { .. }))
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline.
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if shape_to_node(method, rest, query, headers, body) {
        return true;
    }
    let gated = matches!(
        (method, rest),
        (&Method::GET, "/readiness") | (&Method::POST, "/search")
    );
    if !gated {
        return false;
    }
    match embedding_on(db).await {
        // Unknown capability state: Node decides.
        Err(_) => true,
        Ok(false) => false,
        Ok(true) => rest == "/search" && search_body_to_node(body),
    }
}

/// A search body whose answer is Postgres's error text in Node: a `limit`
/// that is not a non-negative integer (`LIMIT -1`, `LIMIT 1.5` rounding), or
/// a NUL in the query or purpose. Reached only once the gate is open.
fn search_body_to_node(body: &[u8]) -> bool {
    let Ok(Value::Object(b)) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let odd_limit = b
        .get("limit")
        .and_then(Value::as_f64)
        .is_some_and(|n| n < 0.0 || n.fract() != 0.0 || n > 9_007_199_254_740_991.0);
    let nul = |k: &str| {
        b.get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains('\0'))
    };
    odd_limit || nul("query") || nul("purpose")
}

/// The request-shape half of [`to_node`]: escaped paths, query strings Node
/// could read differently (bad escapes, repeated keys), a `limit`/`offset`
/// that is not plain digits (`parseInt` of anything else reaches the
/// database as `NaN`, a negative or a fraction), a decoded NUL (the database
/// rejects it in text, and Node's error body is its own) and a search body
/// that is not JSON.
fn shape_to_node(
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') {
        return true;
    }
    if let Some(q) = query {
        if !escapes_ok(q) {
            return true;
        }
        let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
        let mut seen = HashSet::new();
        let odd_number = |k: &str, v: &str| {
            (k == "limit" || k == "offset")
                && !v.is_empty()
                && !(v.len() <= 15 && v.bytes().all(|c| c.is_ascii_digit()))
        };
        if pairs.iter().any(|(k, v)| {
            !seen.insert(k.as_str()) || odd_number(k, v) || v.contains('\0') || k.contains('\0')
        }) {
            return true;
        }
    }
    reads_body(method, rest) && json_body(headers, body).is_none()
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
fn embedding_refused() -> Reply {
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

/// `query.x ? parseInt(query.x, 10) : fallback` for the plain digits
/// [`shape_to_node`] lets through.
fn int_param(q: &std::collections::HashMap<String, String>, key: &str, fallback: i64) -> i64 {
    #[allow(clippy::cast_possible_truncation)] // at most 15 digits
    q.get(key)
        .filter(|v| !v.is_empty())
        .and_then(|v| js_parse_int(v))
        .map_or(fallback, |n| n as i64)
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
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "stats", Map::new()).await);
    // Node's counts in one statement; `min/max(created_at)::text` is the
    // session's text form, as Node's `pg` reads it.
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH v AS (SELECT e.* FROM embeddings e WHERE {VISIBLE})
         SELECT json_build_object(
           'total', (SELECT count(*)::int FROM v),
           'byPurpose', (SELECT coalesce(json_object_agg(purpose, n), '{{}}')
                           FROM (SELECT purpose, count(*)::int AS n FROM v GROUP BY purpose) p),
           'avgContentLength', (SELECT coalesce(avg(length(content)), 0)::int FROM v),
           'oldestEntry', (SELECT min(created_at)::text FROM v),
           'newestEntry', (SELECT max(created_at)::text FROM v),
           'ageDistribution', (SELECT json_build_object(
              'last24h', count(*) FILTER (WHERE created_at >= now() - interval '24 hours')::int,
              'last7d', count(*) FILTER (WHERE created_at >= now() - interval '7 days' AND created_at < now() - interval '24 hours')::int,
              'last30d', count(*) FILTER (WHERE created_at >= now() - interval '30 days' AND created_at < now() - interval '7 days')::int,
              'older', count(*) FILTER (WHERE created_at < now() - interval '30 days')::int) FROM v),
           'abstractCoverage', (SELECT json_build_object(
              'withAbstract', count(*) FILTER (WHERE abstract IS NOT NULL)::int,
              'withoutAbstract', count(*) FILTER (WHERE abstract IS NULL)::int) FROM v)
         )::text"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .fetch_one(db)
    .await?;
    // Node's own statement: `DISTINCT` has no order, so the plan (and with it
    // the order Node returns) has to be the same one.
    let models: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT DISTINCT model FROM embeddings e WHERE model IS NOT NULL AND {VISIBLE}"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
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
/// workspaceId })`, the request's workspace whatever the knowledge scope;
/// a space never gets here, see [`node_scope`]). `Err` is the message.
async fn known_repos(native: &Native, p: &Principal, user: &str) -> Result<Vec<String>, String> {
    let workspace_id = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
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
    // `to_node` sent every other limit to Node.
    #[allow(clippy::cast_possible_truncation)]
    let limit = b
        .get("limit")
        .and_then(Value::as_f64)
        .map_or(10, |n| n as i64);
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
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "search", details).await);
    let knowledge = if all {
        KnowledgeScope::Install
    } else {
        KnowledgeScope::Personal {
            user_id: user.clone(),
            workspace_id: ws,
        }
    };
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
    let limit = int_param(&q, "limit", 50);
    let offset = int_param(&q, "offset", 0);
    let purpose = q.get("purpose").filter(|p| !p.is_empty()).cloned();
    let mut details = Map::new();
    details.insert(
        "purpose".into(),
        purpose.clone().map_or(Value::Null, Value::String),
    );
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "list", details).await);
    let entries: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', e.id, 'purpose', e.purpose, 'sourceId', e.source_id,
                'abstract', e.abstract, 'metadata', e.metadata, 'createdAt', {})::text
           FROM embeddings e
          WHERE {VISIBLE} AND {NOT_ARCHIVED} AND ($4::text IS NULL OR e.purpose = $4)
          ORDER BY e.created_at DESC LIMIT $5 OFFSET $6",
        iso!("e.created_at")
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .bind(&purpose)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let total: i32 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*)::int FROM embeddings e WHERE {VISIBLE} AND ($4::text IS NULL OR e.purpose = $4)"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .bind(&purpose)
    .fetch_one(db)
    .await?;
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
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    let mut details = Map::new();
    details.insert("id".into(), Value::String(id.clone()));
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "read", details).await);
    let text: Option<String> = if is_uuid(&id) {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT json_build_object('id', e.id, 'content', e.content, 'abstract', e.abstract,
                    'purpose', e.purpose, 'sourceId', e.source_id, 'similarity', 1,
                    'metadata', e.metadata, 'createdAt', {})::text
               FROM embeddings e WHERE e.id = $4::uuid AND {VISIBLE} LIMIT 1",
            iso!("e.created_at")
        )))
        .bind(&user)
        .bind(&ws)
        .bind(all)
        .bind(&id)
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
    let (user, _, all) = scope_or_reply!(
        request_scope(db, &principal, install, "cleanup-history", Map::new()).await
    );
    let limit = int_param(&q, "limit", 20);
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', c.id, 'triggeredBy', c.triggered_by, 'dryRun', c.dry_run,
                'orphanedDocuments', c.orphaned_documents, 'staleAgentOutputs', c.stale_agent_outputs,
                'shortEntries', c.short_entries, 'duplicates', c.duplicates,
                'totalRemoved', c.total_removed, 'totalBefore', c.total_before,
                'totalAfter', c.total_after, 'durationMs', c.duration_ms, 'createdAt', {})::text
           FROM cleanup_audit_log c WHERE $2 OR c.user_id = $1::uuid
          ORDER BY c.created_at DESC LIMIT $3",
        iso!("c.created_at")
    )))
    .bind(&user)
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
            assert!(!search_body_to_node(&bytes), "{body}");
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
    fn search_proxy_boundary_distinguishes_database_errors_from_schema_errors() {
        for body in [
            json!({"query": "x", "limit": -0.5}),
            json!({"query": "x", "limit": 9_007_199_254_740_992_u64}),
            json!({"query": "x\0y"}),
            json!({"query": "x", "purpose": "document\0"}),
        ] {
            let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
            assert!(search_body(&bytes).is_ok(), "{body}");
            assert!(search_body_to_node(&bytes), "{body}");
        }
        // Repo identifiers are validated against the requester's graph, not
        // passed into a Postgres text query before validation.
        let body = Bytes::from_static(br#"{"query":"x","repoIds":["\u0000"]}"#);
        assert!(search_body(&body).is_ok());
        assert!(!search_body_to_node(&body));
    }

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        h
    }

    #[test]
    fn hands_escapes_repeated_keys_odd_numbers_and_non_json_to_node() {
        let h = json_headers();
        let get = |rest: &str, q: Option<&str>| shape_to_node(&Method::GET, rest, q, &h, b"");
        assert!(!get("", None));
        assert!(!get(
            "",
            Some("limit=2&offset=1&purpose=memory&scope=install")
        ));
        assert!(!get("", Some("limit=007&offset=")));
        assert!(!get("", Some("scope=everything")));
        for odd in [
            "limit=abc",
            "limit=-1",
            "limit=2x",
            "offset=1.5",
            "limit=+3",
            "limit=%201",
        ] {
            assert!(get("", Some(odd)), "{odd}");
        }
        assert!(get("", Some("limit=1234567890123456")));
        assert!(get("", Some("limit=1&limit=2")));
        assert!(get("", Some("purpose=%zz")));
        assert!(get("", Some("purpose=%00")));
        assert!(get("", Some("purpose=a%00b&scope=install")));
        assert!(get("", Some("%00=x")));
        assert!(get("/a%2Db", None));
        assert!(!get("/cleanup-history", Some("limit=0")));
        let post =
            |body: &[u8], h: &HeaderMap| shape_to_node(&Method::POST, "/search", None, h, body);
        assert!(!post(br#"{"query":"x"}"#, &h));
        assert!(!post(b"[]", &h));
        assert!(post(b"{\"query\":", &h));
        assert!(post(br#"{"query":"x"}"#, &HeaderMap::new()));
    }

    #[test]
    fn odd_search_limits_and_nuls_go_to_node() {
        for odd in [
            r#"{"query":"x","limit":-1}"#,
            r#"{"query":"x","limit":1.5}"#,
            r#"{"query":"x","limit":1e300}"#,
            r#"{"query":"a\u0000"}"#,
            r#"{"query":"x","purpose":"\u0000"}"#,
        ] {
            assert!(search_body_to_node(odd.as_bytes()), "{odd}");
        }
        for plain in [
            r#"{"query":"x"}"#,
            r#"{"query":"x","limit":0}"#,
            r#"{"query":"x","limit":20.0,"purpose":"memory","repoIds":["\u0000"]}"#,
            "[]",
            "{",
        ] {
            assert!(!search_body_to_node(plain.as_bytes()), "{plain}");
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
    fn space_requests_go_to_node() {
        let shared = Principal {
            user: None,
            workspace: Some(Workspace::Shared {
                id: "s".into(),
                role: "owner".into(),
                archived: false,
            }),
        };
        assert!(node_scope("/api/knowledge", &shared));
        assert!(node_scope("/api/knowledge/x", &shared));
        assert!(!node_scope("/api/knowledgebase", &shared));
        assert!(!node_scope("/api/knowledge", &Principal::ANONYMOUS));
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
            (None, 50),
            (Some("limit="), 50),
            (Some("limit=0"), 0),
            (Some("limit=000000000000001"), 1),
            (Some("limit=999999999999999"), 999_999_999_999_999),
        ] {
            assert!(!shape_to_node(
                &Method::GET,
                "",
                raw,
                &HeaderMap::new(),
                b""
            ));
            assert_eq!(int_param(&query_map(raw), "limit", 50), expected);
        }
        assert_eq!(int_param(&query_map(Some("offset=")), "offset", 0), 0);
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
