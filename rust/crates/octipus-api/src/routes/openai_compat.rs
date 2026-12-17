//! `POST /v1/chat/completions` (src/api/routes/openai-compat.ts,
//! src/api/openai-token-stream.ts): the OpenAI-compatible surface.
//!
//! - `octipus/agent` (or the retired `octipus/orchestrator`, or no model):
//!   the last user message runs as one agent turn in a sticky
//!   (`X-Octipus-Session` / `user`) or fresh `oai-<id>` session, channel
//!   `api`. A stream chunks the turn's final text.
//! - any other model: a stateless single-turn passthrough to the row the
//!   caller may use (`resolveModel`). A stream is token-true where the
//!   provider's stream is its completion (`streamIsComplete`) and
//!   `agent.streaming` is on; otherwise the completed text is chunked.
//!
//! Errors use the `OpenAI` envelope; a body that fails the schema is 400
//! `Invalid body: <path> <message>` (the surface's own `onError`).
//!
//! Not ported here (each named, none handed to Node):
//! - the router's circuit breaker, rate limiter and thinking budget: no Rust
//!   route has a process-wide breaker yet; the provider is called directly
//!   as every other native completion does (`KeyedProvider`);
//! - spend budgets (`budgetErrorBody`, 429): `InstallHost` refuses nothing
//!   here yet;
//! - a raw model id with no row goes to the `LiteLLM` proxy only (Node also
//!   tries each provider's `supportsModel` name heuristic first);
//! - the agent turn's token count (`metadata.tokens`) and the inline-UI text
//!   fallback: Rust's `MessageResult` carries neither yet (same gap as
//!   `/api/chat`).

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use octipus_agent::service::MessageOptions;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, UsageCall};
use octipus_models::resolve::{Requester, is_registered_model, resolve_by_name};
use octipus_models::{
    ChunkStream, ClassifiedError, Completion, Message, Provider, Request, Role, StreamChunk, Usage,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::agents::host;
use crate::routes::sessions::has_chat_scope;
use octipus_models::js;

const AGENT_MODEL: &str = "octipus/agent";
/// The retired id, frozen: a wire value other people's clients still send.
const AGENT_ALIASES: [&str; 2] = [AGENT_MODEL, "octipus/orchestrator"];
/// `ModelProvider.streamIsComplete`: providers whose stream is their completion.
const STREAM_IS_COMPLETE: [&str; 6] = [
    "grok",
    "zai",
    "meta",
    "moonshot",
    "mistral",
    "custom-openai",
];
/// `USAGE_DRAIN_MS`.
const USAGE_DRAIN: Duration = Duration::from_secs(2);
/// `chunkText`'s default slice (UTF-16 units).
const CHUNK: usize = 48;

/// `oaiError`.
fn oai(status: StatusCode, message: &str, kind: &str, code: Option<&str>) -> Response {
    Reply::status(
        status,
        json!({ "error": { "message": message, "type": kind, "param": null, "code": code } }),
    )
    .into_response()
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn completion_id() -> String {
    format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())
}

// ── body schema (TypeBox's first error) ─────────────────────────────────

/// The checked body.
#[derive(Debug, Default)]
struct ChatBody {
    model: Option<String>,
    messages: Vec<(String, String)>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<f64>,
    top_p: Option<f64>,
    stop: Option<Vec<String>>,
    user: Option<String>,
}

/// `checkValue(schema, body, 'body')`: `Ok` or `TypeBox`'s first error as
/// `<path> <message>`.
fn check(body: Option<&Value>) -> Result<ChatBody, String> {
    fn err<T>(path: &str, msg: &str) -> Result<T, String> {
        Err(format!(
            "{} {msg}",
            if path.is_empty() { "/" } else { path }
        ))
    }
    let Some(Value::Object(b)) = body else {
        return err("", "Expected object");
    };
    // Required keys first, then each known key in schema order.
    if !b.contains_key("messages") {
        return err("/messages", "Expected required property");
    }
    // `IsExactOptionalProperty`: an optional key is checked when present and
    // not undefined (JSON `null` is a value, so it is checked).
    let opt_str = |k: &str| -> Result<Option<String>, String> {
        match b.get(k) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => err(&format!("/{k}"), "Expected string"),
        }
    };
    let opt_num = |k: &str| -> Result<Option<f64>, String> {
        match b.get(k) {
            None => Ok(None),
            Some(Value::Number(n)) => Ok(n.as_f64()),
            Some(_) => err(&format!("/{k}"), "Expected number"),
        }
    };
    let model = opt_str("model")?;
    let Some(Value::Array(items)) = b.get("messages") else {
        return err("/messages", "Expected array");
    };
    if items.is_empty() {
        return err(
            "/messages",
            "Expected array length to be greater or equal to 1",
        );
    }
    let mut messages = Vec::with_capacity(items.len());
    for (i, m) in items.iter().enumerate() {
        let at = format!("/messages/{i}");
        let Value::Object(m) = m else {
            return err(&at, "Expected object");
        };
        for k in ["role", "content"] {
            if !m.contains_key(k) {
                return err(&format!("{at}/{k}"), "Expected required property");
            }
        }
        let field = |k: &str| match &m[k] {
            Value::String(s) => Ok(s.clone()),
            _ => err(&format!("{at}/{k}"), "Expected string"),
        };
        messages.push((field("role")?, field("content")?));
    }
    let stream = match b.get("stream") {
        None => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return err("/stream", "Expected boolean"),
    };
    let temperature = opt_num("temperature")?;
    let max_tokens = opt_num("max_tokens")?;
    let top_p = opt_num("top_p")?;
    let stop = match b.get("stop") {
        None => None,
        Some(Value::String(s)) => Some(vec![s.clone()]),
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Some(
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect(),
        ),
        Some(_) => return err("/stop", "Expected union value"),
    };
    let user = opt_str("user")?;
    Ok(ChatBody {
        model,
        messages,
        stream,
        temperature,
        max_tokens,
        top_p,
        stop,
        user,
    })
}

// ── SSE ─────────────────────────────────────────────────────────────────

/// `toChunk` as one `data:` frame.
fn frame(id: &str, model: &str, created: i64, delta: &Value, finish: Option<&str>) -> Bytes {
    let chunk = json!({
        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
    });
    Bytes::from(format!("data: {chunk}\n\n"))
}

const DONE: &str = "data: [DONE]\n\n";

/// `chunkText(text, 48)`: slices of 48 UTF-16 units.
// ponytail: a slice boundary inside a surrogate pair moves to the char
// boundary (Node splits the pair into two escaped halves); the concatenated
// text is the same.
fn chunk_text(text: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut rest = text;
    while !rest.is_empty() {
        let mut cut = js::utf16_to_byte(rest, CHUNK).min(rest.len());
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        let (head, tail) = rest.split_at(cut);
        out.push(head);
        rest = tail;
    }
    out
}

fn sse(body: Body) -> Response {
    let mut res = Response::new(body);
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}

/// `streamCompletion`: the finished `content` as role, slices, stop, `[DONE]`.
fn stream_completion(id: &str, model: &str, content: &str) -> Response {
    let created = now_unix();
    let mut frames = vec![frame(
        id,
        model,
        created,
        &json!({ "role": "assistant" }),
        None,
    )];
    for piece in chunk_text(content) {
        frames.push(frame(
            id,
            model,
            created,
            &json!({ "content": piece }),
            None,
        ));
    }
    frames.push(frame(id, model, created, &json!({}), Some("stop")));
    frames.push(Bytes::from_static(DONE.as_bytes()));
    sse(Body::from_stream(stream::iter(
        frames.into_iter().map(Ok::<_, std::convert::Infallible>),
    )))
}

fn to_completion(id: &str, model: &str, content: &str, usage: [u64; 3]) -> Response {
    Reply::ok(json!({
        "id": id, "object": "chat.completion", "created": now_unix(), "model": model,
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": usage[0], "completion_tokens": usage[1], "total_tokens": usage[2] },
    }))
    .into_response()
}

// ── handler ─────────────────────────────────────────────────────────────

/// `POST /v1/chat/completions`.
pub(crate) async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let parsed: Option<Value> = if body.is_empty() {
        None
    } else {
        Some(
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned())),
        )
    };
    let b = match check(parsed.as_ref()) {
        Ok(b) => b,
        Err(detail) => {
            return Ok(oai(
                StatusCode::BAD_REQUEST,
                &format!("Invalid body: {detail}"),
                "invalid_request_error",
                None,
            ));
        }
    };
    let Some(user) = p.user.as_ref() else {
        return Ok(oai(
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            "authentication_error",
            None,
        ));
    };
    if !has_chat_scope(&p) {
        return Ok(oai(
            StatusCode::FORBIDDEN,
            "API token missing required scope \"api:chat\"",
            "authentication_error",
            Some("insufficient_scope"),
        ));
    }
    let model = b
        .model
        .as_deref()
        .map(js::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(AGENT_MODEL)
        .to_owned();
    if model.starts_with("octipus/") && !AGENT_ALIASES.contains(&model.as_str()) {
        return Ok(oai(
            StatusCode::BAD_REQUEST,
            &format!(
                "Unknown Octipus model \"{model}\". Use \"{AGENT_MODEL}\" or a registry model id (see GET /v1/models)."
            ),
            "invalid_request_error",
            Some("model_not_found"),
        ));
    }
    let id = completion_id();
    if AGENT_ALIASES.contains(&model.as_str()) {
        return agent_mode(&state, &user.id, &headers, &b, &id, &model).await;
    }
    Ok(passthrough(&state, &user.id, &b, &id, &model)
        .await
        .unwrap_or_else(|e| provider_error(&model, &e)))
}

/// Node's catch: model-resolution failures are 400 `model_not_found`,
/// everything else 500.
fn provider_error(model: &str, message: &str) -> Response {
    let lower = message.to_lowercase();
    if ["no provider", "unknown model", "not found", "no model"]
        .iter()
        .any(|n| lower.contains(n))
    {
        return oai(
            StatusCode::BAD_REQUEST,
            message,
            "invalid_request_error",
            Some("model_not_found"),
        );
    }
    tracing::error!(error = message, model, "/v1/chat/completions failed");
    let message = if message.is_empty() {
        "Internal error"
    } else {
        message
    };
    oai(
        StatusCode::INTERNAL_SERVER_ERROR,
        message,
        "server_error",
        None,
    )
}

async fn agent_mode(
    state: &Arc<AppState>,
    user: &str,
    headers: &HeaderMap,
    b: &ChatBody,
    id: &str,
    model: &str,
) -> Result<Response, Failure> {
    let Some(prompt) = b
        .messages
        .iter()
        .rev()
        .find(|(role, _)| role == "user")
        .map(|(_, c)| c.clone())
    else {
        return Ok(oai(
            StatusCode::BAD_REQUEST,
            "No user message found in `messages`",
            "invalid_request_error",
            Some("messages"),
        ));
    };
    // `header || body.user`: an empty header falls through to `user`.
    let sticky = headers
        .get("x-octipus-session")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| b.user.clone().filter(|u| !u.is_empty()));
    let requested = sticky.unwrap_or_else(|| format!("oai-{}", uuid::Uuid::new_v4().simple()));
    let db = state.db()?.clone();
    // `resolveSession(id, user, 'api')`; a refusal reaches the service, which
    // answers it as the failed turn Node's `turnFailed` returns.
    let session = match resolve_session(&db, user, &requested).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(%err, "/v1/chat/completions: session not resolved");
            requested
        }
    };
    let turn = host(state)?
        .service
        .handle_message(
            &session,
            user,
            &prompt,
            MessageOptions {
                channel: Some("api".into()),
                ..MessageOptions::default()
            },
        )
        .await;
    match turn {
        Ok(r) => {
            // ponytail: Rust's turn reports no token total yet (Node's
            // `metadata.tokens`); usage stays 0 until MessageResult has it.
            if b.stream {
                return Ok(stream_completion(id, model, &r.response));
            }
            Ok(to_completion(id, model, &r.response, [0, 0, 0]))
        }
        Err(cancelled) => {
            tracing::info!(model, "/v1/chat/completions request dropped by stop");
            Ok(oai(
                StatusCode::CONFLICT,
                &cancelled.reason,
                "invalid_request_error",
                Some("turn_cancelled"),
            ))
        }
    }
}

/// `resolveSession(sessionId, userId, 'api')`.
async fn resolve_session(db: &PgPool, user: &str, session: &str) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    if crate::pipeline::workspace::is_uuid(session) {
        let existing: Option<(String, String)> =
            sqlx::query_as("SELECT user_id::text, kind FROM sessions WHERE id = $1::uuid")
                .bind(session)
                .fetch_optional(db)
                .await
                .map_err(e)?;
        if let Some((owner, kind)) = existing {
            return if kind == "room" || owner != user {
                Err("Session not found".into())
            } else {
                Ok(session.to_owned())
            };
        }
        let ws: String = sqlx::query_scalar(
            "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND is_default = true LIMIT 1",
        )
        .bind(user)
        .fetch_optional(db)
        .await
        .map_err(e)?
        .ok_or("No default workspace")?;
        sqlx::query(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, status)
             VALUES ($1::uuid, $2::uuid, $3::uuid, 'api', $1, 'api conversation', 'active')",
        )
        .bind(session)
        .bind(user)
        .bind(&ws)
        .execute(db)
        .await
        .map_err(e)?;
        return Ok(session.to_owned());
    }
    let (kind, chat) = match session.split_once('-') {
        Some((k, rest)) => (
            if k.is_empty() { "api" } else { k },
            if rest.is_empty() { session } else { rest },
        ),
        None => (if session.is_empty() { "api" } else { session }, session),
    };
    if kind == "room" {
        return Err("Session not found".into());
    }
    crate::routes::channels::inbound::resolve_session(db, user, kind, chat).await
}

// ── passthrough ─────────────────────────────────────────────────────────

/// `AgentMessage.role`: one of the four, anything else `user`.
fn role(r: &str) -> Role {
    match r {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    }
}

/// A JavaScript number as the provider's `max_tokens` (`u32`).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn max_tokens(n: f64) -> u32 {
    n.clamp(0.0, f64::from(u32::MAX)) as u32
}

/// The row's provider, or the `LiteLLM` proxy for a raw id with no row.
async fn provider(state: &AppState, row: Option<&ModelConfigRow>) -> Result<Provider, String> {
    if let Some(row) = row {
        let sp = crate::routes::voice::speech::Speech::new(state).map_err(|e| format!("{e:?}"))?;
        crate::routes::voice::reply::provider_for(&sp, row).await
    } else {
        {
            let env = state
                .native
                .as_ref()
                .map(|n| n.settings().env().clone())
                .unwrap_or_default();
            let url = env
                .get("LITELLM_URL")
                .filter(|u| !u.is_empty())
                .ok_or("No provider available for this model")?;
            let key = env
                .get("LITELLM_API_KEY")
                .filter(|k| !k.is_empty())
                .cloned();
            Provider::new("litellm", octipus_models::Dialect::OpenAi, url.clone(), key)
                .map_err(|e| e.to_string())
        }
    }
}

/// `agent.streaming` and `api.streamStallTimeoutMs`.
async fn stream_settings(state: &AppState) -> (bool, Duration) {
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    let get = |k: &str| snap.as_ref().and_then(|s| s.service.get(k).cloned());
    let streaming = !matches!(get("agent.streaming"), Some(Value::Bool(false)));
    let stall = get("api.streamStallTimeoutMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(60_000);
    (streaming, Duration::from_millis(stall))
}

async fn passthrough(
    state: &Arc<AppState>,
    user: &str,
    b: &ChatBody,
    id: &str,
    model: &str,
) -> Result<Response, String> {
    let db = state.db().map_err(|e| format!("{e:?}"))?.clone();
    let registry = ModelRegistry::new(db.clone());
    let who = Requester {
        user_id: Some(user),
        ..Requester::default()
    };
    let row = resolve_by_name(&registry, &|_| false, who, user, model)
        .await
        .map_err(|e| e.to_string())?;
    if row.is_none()
        && is_registered_model(&registry, model, user)
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(oai(
            StatusCode::BAD_REQUEST,
            &format!("Unknown model \"{model}\""),
            "invalid_request_error",
            Some("model_not_found"),
        ));
    }
    let req = Request {
        model: row
            .as_ref()
            .map_or_else(|| model.to_owned(), |r| r.model_id.clone()),
        messages: b
            .messages
            .iter()
            .map(|(r, c)| {
                let mut m = Message::user(c.clone());
                m.role = role(r);
                m
            })
            .collect(),
        temperature: b.temperature,
        max_tokens: b.max_tokens.map(max_tokens),
        top_p: b.top_p,
        stop: b.stop.clone(),
        user_id: Some(user.to_owned()),
        ..Request::default()
    };
    let client = provider(state, row.as_ref()).await?;
    let usage = UsageLog {
        db,
        user: user.to_owned(),
        model: row
            .as_ref()
            .map_or_else(|| model.to_owned(), |r| r.name.clone()),
        provider: client.name().to_owned(),
        by_model_id: row.is_none(),
        funding: None,
    };
    if b.stream {
        let (streaming, stall) = stream_settings(state).await;
        if streaming && STREAM_IS_COMPLETE.contains(&client.name()) {
            let mut chunks = client.stream(&req).await.map_err(|e| e.message)?;
            // Read to the first chunk before any byte goes out: a refusal gets
            // its status and envelope from this one attempt.
            let first = match chunks.next().await {
                Some(Err(e)) => return Err(e.message),
                other => other.and_then(Result::ok),
            };
            return Ok(token_stream(Pump {
                id: id.to_owned(),
                model: model.to_owned(),
                chunks,
                first,
                stall,
                usage,
            }));
        }
    }
    let done: Completion = client
        .complete(&req)
        .await
        .map_err(|e: ClassifiedError| e.message)?;
    usage.log(&done.usage, &done.model).await;
    let shown = if done.model.is_empty() {
        model
    } else {
        &done.model
    };
    if b.stream {
        return Ok(stream_completion(id, shown, &done.content));
    }
    let u = &done.usage;
    Ok(to_completion(
        id,
        shown,
        &done.content,
        [u.input_tokens, u.output_tokens, u.total_tokens],
    ))
}

/// The call's `cost_log` row (the router's usage accounting).
pub(crate) struct UsageLog {
    pub(crate) db: PgPool,
    pub(crate) user: String,
    pub(crate) model: String,
    pub(crate) provider: String,
    pub(crate) by_model_id: bool,
    pub(crate) funding: Option<octipus_models::Funding>,
}

impl UsageLog {
    pub(crate) async fn log(&self, u: &Usage, actual: &str) {
        let mut meta = Map::new();
        meta.insert("provider".into(), json!(self.provider));
        meta.insert("actualModel".into(), json!(actual));
        let logged = ModelRegistry::new(self.db.clone())
            .log_usage_with_cost(
                &UsageCall {
                    user_id: &self.user,
                    model_name: &self.model,
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    provider: Some(&self.provider),
                    lookup_by_model_id: self.by_model_id,
                },
                octipus_models::UsageOptions {
                    metadata: Some(meta),
                    cached_input_tokens: u.cache_read_tokens,
                    cache_creation_tokens: Some(u.cache_creation_tokens),
                    reported_cost: u.reported_cost.map(|c| json!(c)),
                    usage_available: Some(u.available),
                    funding: self.funding,
                    ..Default::default()
                },
            )
            .await;
        if let Err(err) = logged {
            tracing::error!(%err, "Usage persistence failed");
        }
    }
}

/// A token-true passthrough stream, its first chunk already read.
struct Pump {
    id: String,
    model: String,
    chunks: ChunkStream,
    first: Option<StreamChunk>,
    stall: Duration,
    usage: UsageLog,
}

/// What sending one frame to the client came to.
enum Sent {
    Ok,
    /// The client left (the body was dropped).
    Gone,
    /// The client stayed but did not read within the stall timeout.
    Stalled,
}

/// `passthroughSse`: the provider is read in its own task, one frame ahead
/// of the client, so a client that leaves mid-reply drops the provider call,
/// one that leaves once the text is complete lets the usage chunk drain for
/// up to 2 s, and one that stops reading is dropped after the stall timeout.
fn token_stream(pump: Pump) -> Response {
    let (tx, rx) = mpsc::channel::<Bytes>(1);
    tokio::spawn(run_pump(pump, tx));
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(b), rx))
    });
    sse(Body::from_stream(body))
}

/// One frame to the client, waited for under the stall timer.
async fn send_frame(tx: &mpsc::Sender<Bytes>, stall: Duration, bytes: Bytes) -> Sent {
    match tokio::time::timeout(stall, tx.send(bytes)).await {
        Ok(Ok(())) => Sent::Ok,
        Ok(Err(_)) => Sent::Gone,
        Err(_) => Sent::Stalled,
    }
}

/// The last frame, then `[DONE]` when the client took it.
async fn send_tail(tx: &mpsc::Sender<Bytes>, stall: Duration, last: Bytes) {
    if matches!(send_frame(tx, stall, last).await, Sent::Ok) {
        let _ = send_frame(tx, stall, Bytes::from_static(DONE.as_bytes())).await;
    }
}

/// Reads the provider on for its usage chunk, within the drain bound.
async fn drain_usage(chunks: &mut ChunkStream, usage: &mut Option<Usage>) {
    let drain = async {
        while let Some(Ok(c)) = chunks.next().await {
            if let Some(u) = c.usage {
                *usage = Some(u);
            }
        }
    };
    if tokio::time::timeout(USAGE_DRAIN, drain).await.is_err() {
        tracing::info!("/v1/chat/completions: provider stream not drained before its bound");
    }
}

async fn run_pump(mut p: Pump, tx: mpsc::Sender<Bytes>) {
    let created = now_unix();
    let stall = p.stall;
    let send = |bytes: Bytes| send_frame(&tx, stall, bytes);
    let mut finished = false;
    let mut usage: Option<Usage> = None;
    let mut actual = String::new();
    let mut gone = matches!(
        send(frame(
            &p.id,
            &p.model,
            created,
            &json!({ "role": "assistant" }),
            None
        ))
        .await,
        Sent::Gone | Sent::Stalled
    );
    let mut next = p.first.take().map(Ok);
    let mut failed: Option<String> = None;
    while !gone {
        let chunk = match next.take() {
            Some(c) => c,
            None => match p.chunks.next().await {
                Some(c) => c,
                None => break,
            },
        };
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                failed = Some(e.message);
                break;
            }
        };
        if chunk.finish_reason.is_some() {
            finished = true;
        }
        if let Some(u) = chunk.usage {
            usage = Some(u);
        }
        if let Some(m) = chunk.model.filter(|m| !m.is_empty()) {
            actual = m;
        }
        if let Some(text) = chunk.content.filter(|t| !t.is_empty()) {
            match send(frame(
                &p.id,
                &p.model,
                created,
                &json!({ "content": text }),
                None,
            ))
            .await
            {
                Sent::Ok => {}
                Sent::Gone => gone = true,
                Sent::Stalled => {
                    tracing::warn!(model = %p.model, stall_ms = p.stall.as_millis(), "/v1/chat/completions stream stalled: the client stopped reading — dropping the provider call");
                    return;
                }
            }
        }
    }
    if gone {
        if !finished {
            tracing::info!(model = %p.model, "/v1/chat/completions stream ended without its client");
            return;
        }
        // The text was complete: read the usage chunk within the drain bound.
        drain_usage(&mut p.chunks, &mut usage).await;
    } else if let Some(message) = failed {
        tracing::error!(error = %message, model = %p.model, "/v1/chat/completions stream failed after it started");
        let message = if message.is_empty() {
            "Internal error".to_owned()
        } else {
            message
        };
        let err = json!({ "error": { "message": message, "type": "server_error", "param": null, "code": null } });
        send_tail(&tx, stall, Bytes::from(format!("data: {err}\n\n"))).await;
    } else {
        let stop = frame(&p.id, &p.model, created, &json!({}), Some("stop"));
        send_tail(&tx, stall, stop).await;
    }
    if let Some(u) = usage {
        p.usage.log(&u, &actual).await;
    }
}

/// The surface's one native route (group `openai-compat`).
pub(crate) fn mount() -> Vec<(
    crate::NativeRoute,
    axum::routing::MethodRouter<Arc<AppState>>,
)> {
    vec![(
        crate::NativeRoute {
            method: "POST",
            path: "/v1/chat/completions",
            group: Some("openai-compat"),
        },
        axum::routing::post(chat_completions),
    )]
}

#[cfg(test)]
mod tests {
    use super::{check, chunk_text};
    use serde_json::json;

    #[test]
    fn schema_reports_typebox_first_error() {
        let e = |v: serde_json::Value| check(Some(&v)).unwrap_err();
        assert_eq!(check(None).unwrap_err(), "/ Expected object");
        assert_eq!(e(json!([])), "/ Expected object");
        assert_eq!(
            e(json!({ "model": 1 })),
            "/messages Expected required property"
        );
        assert_eq!(
            e(json!({ "model": 1, "messages": [] })),
            "/model Expected string"
        );
        assert_eq!(
            e(json!({ "messages": [] })),
            "/messages Expected array length to be greater or equal to 1"
        );
        assert_eq!(
            e(json!({ "messages": [{}] })),
            "/messages/0/role Expected required property"
        );
        assert_eq!(
            e(json!({ "messages": [{ "role": "user", "content": null }] })),
            "/messages/0/content Expected string"
        );
        let ok = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let with = |k: &str, v: serde_json::Value| {
            let mut b = ok.clone();
            b[k] = v;
            check(Some(&b))
        };
        assert_eq!(
            with("stream", json!("yes")).unwrap_err(),
            "/stream Expected boolean"
        );
        assert_eq!(
            with("stop", json!([1])).unwrap_err(),
            "/stop Expected union value"
        );
        assert_eq!(
            with("user", json!(null)).unwrap_err(),
            "/user Expected string"
        );
        let b = with("stop", json!("END")).unwrap();
        assert_eq!(b.stop, Some(vec!["END".to_owned()]));
        assert!(!b.stream);
    }

    #[test]
    fn chunks_are_48_utf16_units() {
        let text = "a".repeat(100);
        let parts = chunk_text(&text);
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [48, 48, 4]
        );
        assert!(chunk_text("").is_empty());
        let astral = "😀".repeat(30); // 60 units
        assert_eq!(chunk_text(&astral).concat(), astral);
    }
}
