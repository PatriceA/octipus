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
//! - the router's thinking budget. (`config.rateLimit` overrides need no
//!   port: Node's runtime config never sets `rateLimit`, see `LIMITS`.)
//! - spend budgets (`budgetErrorBody`, 429): `InstallHost` refuses nothing
//!   here yet;
//! - a raw id `getProvider` gives to `cli`, `vertex`, `voyage`, `local-audio`
//!   or `typesafe` is refused: those providers have no Rust client here;
//! - the agent turn's token count (`metadata.tokens`) and the inline-UI text
//!   fallback: Rust's `MessageResult` carries neither yet (same gap as
//!   `/api/chat`).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use octipus_agent::service::MessageOptions;
use octipus_models::content::Content;
use octipus_models::registry::{
    KeyVault, ModelConfigRow, ModelRegistry, UsageCall, provider_api_key, resolve_model_key,
};
use octipus_models::resolve::{Requester, is_registered_model, resolve_by_name};
use octipus_models::{
    BreakerRegistry, ChunkStream, ClassifiedError, Completion, CustomEndpoint, Dialect, Message,
    Provider, RateLimitManager, Request, Role, StreamChunk, Usage, complete_guarded,
    request_priority, stream_guarded,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;

use crate::AppState;
use crate::install_host::InstallHost;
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
                // The protocol cannot carry a permission question: the
                // calling program would wait for an answer it cannot give.
                unattended: true,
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

/// Node's process-wide `getCircuitBreakerRegistry()` / `getRateLimitManager()`
/// for this surface's provider calls.
// ponytail: owned here until the router has one shared pair (then AppState).
// Provider defaults only, as in Node: `ProviderRouter` applies
// `config.rateLimit` when set, but the runtime loader fills config from
// `SETTINGS_REGISTRY` alone (no `rateLimit.*` key) and the settings API
// refuses unknown keys, so it is never set.
static BREAKERS: LazyLock<Arc<BreakerRegistry>> = LazyLock::new(Arc::default);

/// The existing breaker of a provider lane (`getAllStatuses`, never creating
/// one), for the swarm's pre-spawn availability check.
pub(crate) fn breaker_status(key: &str) -> Option<octipus_models::BreakerStatus> {
    BREAKERS
        .all_statuses()
        .into_iter()
        .find(|s| s.provider == key)
}
static LIMITS: LazyLock<RateLimitManager> = LazyLock::new(RateLimitManager::default);

/// `CLI_TOOLS[].modelPatterns` (cli-provider.ts).
const CLI_PATTERNS: &[&str] = &[
    "cli/claude",
    "cli/claude-code",
    "cli/antigravity",
    "cli/copilot",
    "cli/github-copilot",
    "cli/agy",
    "cli/gemini",
    "cli/gemini-cli",
    "cli/codex",
    "cli/codex-cli",
    "cli/vibe",
    "cli/mistral-vibe",
    "cli/muse",
    "cli/glm",
    "cli/glm-code",
    "cli/zai",
    "cli/kimi",
    "cli/kimi-code",
    "cli/moonshot",
    "cli/grok-build",
    "cli/grok",
];
const MISTRAL: &[&str] = &[
    "mistral-",
    "magistral-",
    "codestral-",
    "ministral-",
    "devstral-",
    "pixtral-",
    "voxtral-",
    "open-mistral-",
    "open-mixtral-",
];
/// Ollama's `CLOUD_PREFIXES` beyond the Mistral families.
const CLOUD: &[&str] = &[
    "gpt-",
    "claude-",
    "gemini-",
    "deepseek-",
    "dall-e-",
    "chatgpt-",
    "cli/",
    "text-embedding-",
    "whisper-",
    "tts-",
    "voyage-",
    "grok-",
    "xai/",
    "glm-",
    "zai/",
    "kimi-",
    "moonshot-",
    "muse-",
];

/// `ProviderRouter.getProvider(model)`: the first provider, in registration
/// order, whose `supportsModel` claims a raw model id; `litellm` (when
/// configured) takes the rest, else none does.
fn provider_for_id(model: &str, ollama: bool, litellm: bool) -> Option<&'static str> {
    let l = model.to_lowercase();
    let any = |ps: &[&str]| ps.iter().any(|p| l.starts_with(p));
    let o_series = l.starts_with('o') && l.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    let cli = CLI_PATTERNS
        .iter()
        .any(|p| model == *p || model.starts_with(&format!("{p}/")));
    let slug = l.contains('/') && !l.starts_with("cli/");
    let muse =
        l.starts_with("muse-") && !l.starts_with("muse-image-") && !l.starts_with("muse-voice-");
    Some(if cli {
        "cli"
    } else if ollama && !any(CLOUD) && !any(MISTRAL) && !o_series && !slug {
        "ollama"
    } else if l == "chatgpt-4o-latest"
        || l == "dall-e-3"
        || o_series
        || any(&["gpt-", "text-embedding-"])
    {
        "openai"
    } else if l.starts_with("claude-") {
        "anthropic"
    } else if l.starts_with("gemini-") {
        "gemini"
    } else if any(&["grok-", "xai/"]) {
        "grok"
    } else if any(&["vertex/", "vertex_ai/"]) {
        "vertex"
    } else if l.starts_with("deepseek-") {
        "deepseek"
    } else if any(MISTRAL) {
        "mistral"
    } else if any(&["glm-", "zai/"]) {
        "zai"
    } else if any(&["kimi-", "moonshot-"]) {
        "moonshot"
    } else if muse {
        "meta"
    } else if model.contains('/') && !model.starts_with('/') && !model.contains("://") {
        "openrouter"
    } else if model.starts_with("voyage-") {
        "voyage"
    } else if ["whisper.cpp:", "faster-whisper:", "kokoro:", "piper:"]
        .iter()
        .any(|p| model.starts_with(p))
    {
        "local-audio"
    } else if model.starts_with("jev-") || model.starts_with("typesafe-ai/") {
        "typesafe"
    } else if litellm {
        "litellm"
    } else {
        return None;
    })
}

/// `resolveRateLimitKey`: the breaker and rate-limit lane of a call.
fn lane_of(provider: &str) -> &str {
    // ponytail: extension rows (`ext:<name>:<id>`) and CLI buckets do not
    // reach this surface's providers; the lane is the provider's name.
    provider
}

/// `ProviderRouter.complete`: the breaker and rate limiter of the call's
/// lane; only a litellm-bound call falls back to the proxy
/// (`canFallbackToLiteLLM`).
async fn complete_call(client: &Provider, req: &Request) -> Result<Completion, ClassifiedError> {
    let proxy = (client.name() == "litellm").then_some(client);
    let lane = lane_of(client.name());
    complete_guarded(
        &BREAKERS,
        &LIMITS,
        lane,
        client,
        proxy,
        req,
        request_priority(None, None),
    )
    .await
}

/// `ProviderRouter.stream`, guarded as [`complete_call`].
async fn stream_call(client: &Provider, req: &Request) -> Result<ChunkStream, ClassifiedError> {
    let proxy = (client.name() == "litellm").then_some(client);
    let lane = lane_of(client.name());
    stream_guarded(
        &BREAKERS,
        &LIMITS,
        lane,
        client,
        proxy,
        req,
        request_priority(None, None),
    )
    .await
}

/// The install's `config` reads this surface needs: env and `ollama.url`.
async fn install_config(state: &AppState) -> (octipus_core::config::Env, Option<String>) {
    let Some(n) = state.native.as_ref() else {
        return (octipus_core::config::Env::default(), None);
    };
    let env = n.settings().env().clone();
    let ollama = n
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("ollama.url")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| env.get("OLLAMA_URL").cloned())
        .filter(|u| !u.is_empty());
    (env, ollama)
}

/// The provider for a raw id with no row (`getProvider`), on the install's keys.
async fn provider_by_id<V: KeyVault>(
    vault: &V,
    env: &octipus_core::config::Env,
    ollama: Option<&str>,
    model: &str,
) -> Result<Provider, String> {
    let litellm = env.get("LITELLM_URL").filter(|u| !u.is_empty());
    let name = provider_for_id(model, ollama.is_some(), litellm.is_some())
        .ok_or("No provider available for this model")?;
    if name == "litellm" {
        let key = env
            .get("LITELLM_API_KEY")
            .filter(|k| !k.is_empty())
            .cloned();
        return Provider::new(
            "litellm",
            Dialect::OpenAi,
            litellm.cloned().unwrap_or_default(),
            key,
        )
        .map_err(|e| e.to_string());
    }
    let (dialect, default) = Provider::preset(name).ok_or_else(|| {
        format!("The {name} provider cannot serve /v1/chat/completions in this process yet.")
    })?;
    let base = if name == "ollama" {
        ollama.unwrap_or(default)
    } else {
        default
    };
    let key = provider_api_key(vault, name, None, |v| env.get(v).cloned()).await;
    Provider::new(name, dialect, base, key).map_err(|e| e.to_string())
}

/// `personalEndpointFetch`'s check, per request: https only, and every
/// address the host resolves to now is public.
async fn guard_personal_endpoint<R, F>(
    url: &str,
    resolve: &R,
) -> Result<(String, Vec<std::net::IpAddr>), String>
where
    R: Fn(String) -> F,
    F: std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>>,
{
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid URL".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("URL blocked (SSRF guard): a personal endpoint must use https".into());
    }
    let host = parsed.host_str().ok_or_else(|| "Invalid URL".to_owned())?;
    octipus_models::ssrf::validate_external_url(url, resolve)
        .await
        .map(|addresses| (host.to_owned(), addresses))
        .map_err(|reason| format!("URL blocked (SSRF guard): {reason}"))
}

/// A personal row's provider (`instrumented.ts` + `BaseCustomProvider`): the
/// key from the row OWNER's vault only (`resolveModelKey`, never the system
/// vault or an env key), and a custom endpoint through the SSRF guard.
async fn personal_provider<V, R, F>(
    vault: &V,
    row: &ModelConfigRow,
    user: &str,
    resolve: &R,
) -> Result<Provider, String>
where
    V: KeyVault,
    R: Fn(String) -> F,
    F: std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>>,
{
    let key = resolve_model_key(vault, row, Some(user), None)
        .await
        .map_err(|e| e.to_string())?;
    let endpoint = row.endpoint.as_deref().filter(|e| !e.is_empty());
    let custom = match row.provider.as_str() {
        "custom-openai" => Some(Dialect::OpenAi),
        "custom-anthropic" => Some(Dialect::Anthropic),
        _ => None,
    };
    let (dialect, base, pinned) = if let Some(d) = custom {
        let url = endpoint.ok_or_else(|| {
            format!(
                "Custom provider: model '{}' has no endpoint configured",
                row.name
            )
        })?;
        (d, url, Some(guard_personal_endpoint(url, resolve).await?))
    } else {
        let (d, default) = Provider::preset(&row.provider).ok_or_else(|| {
            format!(
                "The {} provider cannot serve /v1/chat/completions in this process yet.",
                row.provider
            )
        })?;
        (d, endpoint.unwrap_or(default), None)
    };
    let provider =
        Provider::new(row.provider.clone(), dialect, base, key).map_err(|e| e.to_string())?;
    let provider = match pinned {
        Some((host, addresses)) => provider
            .with_pinned_transport(&host, &addresses)
            .map_err(|e| e.to_string())?,
        None => provider,
    };
    Ok(match (custom, row.metadata.get("customProvider")) {
        (Some(_), Some(c)) => provider.with_custom(CustomEndpoint::from_metadata(c)),
        _ => provider,
    })
}

/// The call's provider: an install row's, a personal row's (owner's key,
/// guarded endpoint), or the one `getProvider` picks for a raw id.
async fn provider(
    state: &AppState,
    row: Option<&ModelConfigRow>,
    user: &str,
    model: &str,
) -> Result<Provider, String> {
    match row {
        Some(row) if row.owner_user_id.is_none() => {
            let sp =
                crate::routes::voice::speech::Speech::new(state).map_err(|e| format!("{e:?}"))?;
            crate::routes::voice::reply::provider_for(&sp, row).await
        }
        Some(row) => {
            let vault = InstallHost::load(state).await?;
            personal_provider(&vault, row, user, &octipus_models::ssrf::system_resolve).await
        }
        None => {
            let vault = InstallHost::load(state).await?;
            let (env, ollama) = install_config(state).await;
            provider_by_id(&vault, &env, ollama.as_deref(), model).await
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

#[allow(clippy::too_many_lines)] // one flow: resolve, build, stream or complete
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
    // A vendor CLI or a raw Vertex id has no `Provider`: the agent path's
    // `KeyedProvider` serves it (CLI run, protection egress, row settings).
    let keyed = match row.as_ref() {
        Some(r) if r.provider == "cli" => Some(r.clone()),
        None => match provider_for_id(model, false, false) {
            Some(p @ ("cli" | "vertex")) => Some(crate::agent_host::raw_row(p, model)),
            _ => None,
        },
        _ => None,
    };
    let client = match keyed {
        Some(_) => None,
        None => Some(provider(state, row.as_ref(), user, model).await?),
    };
    let usage = UsageLog {
        db,
        user: user.to_owned(),
        model: row
            .as_ref()
            .map_or_else(|| model.to_owned(), |r| r.name.clone()),
        provider: keyed.as_ref().map_or_else(
            || client.iter().map(Provider::name).collect(),
            |r| r.provider.clone(),
        ),
        by_model_id: row.is_none(),
        funding: None,
    };
    if b.stream
        && let Some(client) = &client
    {
        let (streaming, stall) = stream_settings(state).await;
        if streaming && STREAM_IS_COMPLETE.contains(&client.name()) {
            let mut chunks = stream_call(client, &req).await.map_err(|e| e.message)?;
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
    let done: Completion = match (keyed, &client) {
        (Some(r), _) => {
            use octipus_agent::ChatModel;
            crate::agent_host::KeyedProvider::new(state, r, Content::unprotected())
                .complete(&req)
                .await
        }
        (None, Some(c)) => complete_call(c, &req).await,
        (None, None) => unreachable!("a call has a keyed row or a client"),
    }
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
        let chunk = if let Some(c) = next.take() {
            c
        } else {
            // `openai-token-stream.ts`: a client that leaves while the
            // provider is silent aborts the provider call there and then.
            tokio::select! {
                c = p.chunks.next() => match c {
                    Some(c) => c,
                    None => break,
                },
                () = tx.closed() => {
                    gone = true;
                    break;
                }
            }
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
    use super::*;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Owner-keyed fixture vault: `system` and `owner-1` both hold `k`.
    struct Vault;
    impl KeyVault for Vault {
        async fn get_by_name(&self, owner: &str, name: &str) -> Result<Option<String>, String> {
            Ok((name == "k").then(|| format!("{owner}-key")))
        }
    }

    fn row(provider: &str, endpoint: &str, owner: Option<&str>) -> ModelConfigRow {
        ModelConfigRow {
            id: "id".into(),
            name: "mine".into(),
            provider: provider.into(),
            model_id: "m".into(),
            endpoint: Some(endpoint.into()),
            api_key_ref: Some("k".into()),
            org_id: None,
            owner_user_id: owner.map(str::to_owned),
            max_tokens: 0,
            context_window: 0,
            supports_vision: false,
            supports_audio_input: false,
            supports_tools: false,
            supports_streaming: true,
            default_temperature: None,
            default_top_p: None,
            default_max_tokens: None,
            topics: None,
            priority: 0,
            topic_roles: Value::Null,
            cost_per_input_token: 0.0,
            cost_per_output_token: 0.0,
            is_enabled: true,
            is_default: false,
            metadata: json!({}),
            from_workspace: false,
        }
    }

    fn req() -> Request {
        Request {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            ..Request::default()
        }
    }

    /// One HTTP/1.1 server on loopback: each connection's request head is
    /// handed to `reply`, which writes the answer.
    async fn serve<F>(reply: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(String, tokio::net::TcpStream) -> tokio::task::JoinHandle<()> + Send + Sync + 'static,
    {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = l.accept().await {
                h.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0_u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                reply(String::from_utf8_lossy(&buf[..n]).into_owned(), sock);
            }
        });
        (url, hits)
    }

    const OK_BODY: &str = r#"{"id":"x","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

    /// M3: a personal row's key comes from its OWNER's vault (never the
    /// system vault), for its owner only; a personal custom endpoint must be
    /// https and resolve, on every request, to public addresses only.
    #[tokio::test]
    async fn personal_rows_use_the_owner_key_and_a_guarded_endpoint() {
        let (seen_tx, mut seen) = mpsc::unbounded_channel::<String>();
        let (url, _) = serve(move |head, mut sock| {
            let seen_tx = seen_tx.clone();
            tokio::spawn(async move {
                let _ = seen_tx.send(head);
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{OK_BODY}",
                    OK_BODY.len()
                );
                let _ = sock.write_all(answer.as_bytes()).await;
            })
        })
        .await;
        let public = |_h: String| async { Ok(vec!["93.184.216.34".parse::<IpAddr>().unwrap()]) };

        // A personal direct-provider row: the owner's key goes out.
        let p = personal_provider(
            &Vault,
            &row("openai", &url, Some("owner-1")),
            "owner-1",
            &public,
        )
        .await
        .unwrap();
        p.complete(&req()).await.unwrap();
        let head = seen.recv().await.unwrap().to_lowercase();
        assert!(head.contains("authorization: bearer owner-1-key"), "{head}");
        assert!(!head.contains("system-key"), "{head}");

        // Another user's personal row is refused before any request.
        let err = personal_provider(
            &Vault,
            &row("openai", &url, Some("owner-1")),
            "intruder",
            &public,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err, "Model 'mine' is another user's personal model");

        // Custom endpoints: https only, private answers blocked, resolved each time.
        let custom = |e: &str| row("custom-openai", e, Some("owner-1"));
        let err = personal_provider(&Vault, &custom(&url), "owner-1", &public)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err,
            "URL blocked (SSRF guard): a personal endpoint must use https"
        );
        let err = personal_provider(&Vault, &custom("https://127.0.0.1/v1"), "owner-1", &public)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err,
            "URL blocked (SSRF guard): IP 127.0.0.1 is in a private/reserved range"
        );
        let lookups = AtomicUsize::new(0);
        let rebinding = |_h: String| {
            let n = lookups.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(vec![
                    if n == 0 { "93.184.216.34" } else { "10.0.0.5" }
                        .parse::<IpAddr>()
                        .unwrap(),
                ])
            }
        };
        let ep = custom("https://models.example.com/v1");
        assert!(
            personal_provider(&Vault, &ep, "owner-1", &rebinding)
                .await
                .is_ok()
        );
        let err = personal_provider(&Vault, &ep, "owner-1", &rebinding)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err,
            "URL blocked (SSRF guard): IP 10.0.0.5 is in a private/reserved range"
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
    }

    /// M4: a raw id goes to the provider `getProvider` picks, not only to
    /// `LiteLLM`; with none it is refused.
    #[tokio::test]
    async fn raw_ids_follow_get_provider() {
        let pick = |m: &str| provider_for_id(m, true, true);
        assert_eq!(pick("cli/claude"), Some("cli"));
        assert_eq!(pick("llama3.1:8b"), Some("ollama"));
        assert_eq!(provider_for_id("llama3.1:8b", false, true), Some("litellm"));
        assert_eq!(pick("gpt-4o"), Some("openai"));
        assert_eq!(pick("o3-mini"), Some("openai"));
        assert_eq!(pick("claude-sonnet-4"), Some("anthropic"));
        assert_eq!(pick("gemini-2.5-pro"), Some("gemini"));
        assert_eq!(pick("xai/grok-4"), Some("grok"));
        assert_eq!(pick("deepseek-chat"), Some("deepseek"));
        assert_eq!(pick("codestral-latest"), Some("mistral"));
        assert_eq!(pick("glm-4.6"), Some("zai"));
        assert_eq!(pick("kimi-k2"), Some("moonshot"));
        assert_eq!(pick("muse-1"), Some("meta"));
        assert_eq!(pick("muse-image-1"), Some("litellm"));
        assert_eq!(pick("meta-llama/llama-4"), Some("openrouter"));
        assert_eq!(pick("cli/unknown"), Some("openrouter"));
        assert_eq!(provider_for_id("my-model", false, false), None);

        let mut env = octipus_core::config::Env::new();
        env.insert("ANTHROPIC_API_KEY".into(), "env-anthropic".into());
        let p = provider_by_id(&Vault, &env, None, "claude-sonnet-4")
            .await
            .unwrap();
        assert_eq!(p.name(), "anthropic");
        let p = provider_by_id(&Vault, &env, Some("http://ollama:11434"), "llama3")
            .await
            .unwrap();
        assert_eq!(p.name(), "ollama");
        let err = provider_by_id(&Vault, &env, None, "my-model")
            .await
            .err()
            .unwrap();
        assert_eq!(err, "No provider available for this model");
    }

    /// M4: the call runs behind the lane's circuit breaker: once it opens,
    /// no further request reaches the provider.
    #[tokio::test]
    async fn failing_provider_opens_the_breaker() {
        let (url, hits) = serve(|_, mut sock| {
            tokio::spawn(async move {
                let body = r#"{"error":{"message":"down"}}"#;
                let answer = format!(
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(answer.as_bytes()).await;
            })
        })
        .await;
        let client = Provider::new("deepseek", Dialect::OpenAi, url, Some("k".into())).unwrap();
        let mut open = None;
        for _ in 0..12 {
            let err = complete_call(&client, &req()).await.err().unwrap();
            if err.message.contains("Circuit") {
                open = Some(err.message);
                break;
            }
        }
        assert!(open.is_some(), "the breaker never opened");
        let before = hits.load(Ordering::SeqCst);
        let err = complete_call(&client, &req()).await.err().unwrap();
        assert!(err.message.contains("Circuit"), "{}", err.message);
        assert_eq!(hits.load(Ordering::SeqCst), before);
    }

    /// M5: a client that leaves while the provider is silent drops the
    /// provider call at once (`openai-token-stream.ts` aborts on disconnect),
    /// both before the first token and after some tokens went out.
    #[tokio::test]
    async fn client_disconnect_aborts_a_silent_provider() {
        for tokens in [0_usize, 2] {
            client_leaves_after(tokens).await;
        }
    }

    #[tokio::test]
    async fn client_disconnect_aborts_provider_before_headers() {
        let (ready_tx, ready) = tokio::sync::oneshot::channel();
        let (closed_tx, closed) = tokio::sync::oneshot::channel();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_url = format!("http://{}", upstream.local_addr().unwrap());
        let provider_task = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            assert_ne!(socket.read(&mut buf).await.unwrap(), 0);
            ready_tx.send(()).unwrap();
            // Hold the response headers until the downstream connection closes.
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break,
                    Err(err) => panic!("upstream socket read failed: {err}"),
                }
            }
            closed_tx.send(()).unwrap();
        });

        let provider = Provider::new("grok", Dialect::OpenAi, provider_url, None).unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(move || async move {
                stream_call(&provider, &req()).await.unwrap();
                StatusCode::OK
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut downstream = tokio::net::TcpStream::connect(addr).await.unwrap();
        downstream
            .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let bound = Duration::from_secs(5);
        let started = tokio::time::timeout(bound, ready).await;
        drop(downstream);
        let disconnected = tokio::time::timeout(bound, closed).await;
        server.abort();
        provider_task.abort();
        let _ = server.await;
        let _ = provider_task.await;
        started.expect("provider received the request").unwrap();
        disconnected
            .expect("client disconnect cancels the request before provider headers")
            .unwrap();
    }

    async fn client_leaves_after(tokens: usize) {
        let (closed_tx, closed) = tokio::sync::oneshot::channel::<()>();
        let closed_tx = std::sync::Mutex::new(Some(closed_tx));
        let (url, _) = serve(move |_, mut sock| {
            let tx = closed_tx.lock().unwrap().take();
            tokio::spawn(async move {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                for i in 0..tokens {
                    let data = format!(
                        "data: {{\"id\":\"x\",\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i}\"}}}}]}}\n\n"
                    );
                    let _ = sock
                        .write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())
                        .await;
                }
                let mut buf = [0_u8; 64];
                // The provider stays silent; EOF means the caller let go.
                while sock.read(&mut buf).await.is_ok_and(|n| n > 0) {}
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
            })
        })
        .await;
        let client = Provider::new("grok", Dialect::OpenAi, url, Some("k".into())).unwrap();
        let chunks = client.stream(&req()).await.unwrap();
        let db = sqlx::PgPool::connect_lazy("postgres://x@127.0.0.1:1/x").unwrap();
        let (tx, mut rx) = mpsc::channel::<Bytes>(1);
        let pump = tokio::spawn(run_pump(
            Pump {
                id: "chatcmpl-1".into(),
                model: "grok-4".into(),
                chunks,
                first: None,
                stall: Duration::from_mins(1),
                usage: UsageLog {
                    db,
                    user: "u".into(),
                    model: "grok-4".into(),
                    provider: "grok".into(),
                    by_model_id: true,
                    funding: None,
                },
            },
            tx,
        ));
        assert!(rx.recv().await.is_some(), "the role frame");
        for i in 0..tokens {
            let frame = rx.recv().await.expect("a token frame");
            assert!(
                String::from_utf8_lossy(&frame).contains(&format!("t{i}")),
                "token {i}"
            );
        }
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .unwrap_or_else(|_| {
                panic!("the provider call outlived its client after {tokens} tokens")
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .unwrap()
            .unwrap();
    }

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
