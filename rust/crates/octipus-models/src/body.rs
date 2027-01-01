//! Request bodies, one builder per Node provider class:
//! `openai-provider.ts`, `deepseek-provider.ts`, `mistral-provider.ts`,
//! `grok-provider.ts`, `moonshot-provider.ts`, `zai-provider.ts`,
//! `meta-provider.ts`, `openrouter-provider.ts`, `gemini-provider.ts`,
//! `ollama-provider.ts` (`/v1` and native `/api/chat`),
//! `anthropic-provider.ts` (native Messages and the `ANTHROPIC_NATIVE_MESSAGES=0`
//! OpenAI-compatible fallback), the custom endpoints of `providers/custom/`
//! (`anthropic-compat-provider.ts`, `openai-compat-provider.ts`, and
//! `gemini-compat-provider.ts` in `gemini_native.rs`) and the `LiteLLM` proxy
//! (`litellm-client.ts`).
//! Where a Node provider leaves a field out of one path (several omit
//! `response_format` when streaming), so does its builder here.

use std::sync::LazyLock;

use octipus_core::ClassifiedError;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::gemini_native;
use crate::leak::coerce_deepseek_tool_choice;
use crate::prompt_cache::{
    self, CachePolicy, build_cached_blocks, cache_affinity_key, cache_control, cache_ttls_for,
    is_anthropic_family, sha256_hex, split_volatile_system,
};
use crate::transform::{sanitize_gemini_history, transform_messages_for_provider};
use crate::wire::{Dialect, fail};
use crate::{Media, MediaKind, Message, Request, Role, ToolCall, ToolChoice, ToolSpec, js};

/// Ollama settings Node reads from `config.ollama`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaOptions {
    /// `ollama.keepAlive` (`OLLAMA_KEEP_ALIVE`), default `10m`.
    pub keep_alive: String,
    /// `ollama.contextLength` (`OCTIPUS_OLLAMA_CONTEXT_LENGTH`): pins `num_ctx`
    /// and routes every call through native `/api/chat`.
    pub context_length: Option<u32>,
}

impl Default for OllamaOptions {
    fn default() -> Self {
        Self {
            keep_alive: "10m".into(),
            context_length: None,
        }
    }
}

/// How a custom endpoint takes its key (Node's `customProvider.auth`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CustomAuth {
    /// `Authorization: Bearer <key>`.
    #[default]
    Bearer,
    /// The key in the named header (`auth.headerName`); `None` fails like Node.
    Header(Option<String>),
    /// The key as the named query parameter (`auth.paramName`); `None` fails like Node.
    Query(Option<String>),
}

/// A custom-provider row's endpoint settings (`metadata.customProvider`):
/// the `custom-openai`, `custom-anthropic` and `custom-gemini` providers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomEndpoint {
    pub auth: CustomAuth,
    /// Replaces the provider's default path under the endpoint.
    pub path_override: Option<String>,
    /// Sent with every request, before the credential.
    pub extra_headers: Vec<(String, String)>,
}

impl CustomEndpoint {
    /// From a row's `metadata.customProvider` object. An unknown or missing
    /// `auth.type` is `bearer`, the schema default.
    #[must_use]
    pub fn from_metadata(custom: &Value) -> Self {
        let auth = &custom["auth"];
        let name = |key: &str| {
            auth[key]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
        };
        Self {
            auth: match auth["type"].as_str() {
                Some("header") => CustomAuth::Header(name("headerName")),
                Some("query") => CustomAuth::Query(name("paramName")),
                _ => CustomAuth::Bearer,
            },
            path_override: custom["pathOverride"]
                .as_str()
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
            extra_headers: custom["extraHeaders"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect(),
        }
    }
}

/// Per-provider settings a body depends on.
#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    pub ollama: OllamaOptions,
    /// `ANTHROPIC_NATIVE_MESSAGES` is not `0`/`false`.
    pub anthropic_native: bool,
    /// A custom-provider row's endpoint settings.
    pub custom: Option<CustomEndpoint>,
}

/// What to send: the dialect actually spoken (Ollama may answer on `/v1`,
/// Anthropic on its OpenAI-compatible endpoint), the base URL when the request
/// overrides it, the path under it, query parameters after the credential's,
/// extra headers and the JSON body.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Built {
    pub wire: Dialect,
    pub base: Option<String>,
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub headers: Vec<(&'static str, String)>,
    pub body: Value,
}

type Obj = Map<String, Value>;

fn put(b: &mut Obj, key: &str, v: Option<impl Into<Value>>) {
    if let Some(v) = v {
        b.insert(key.into(), v.into());
    }
}

/// A sampling number as Node serialises it.
fn put_num(b: &mut Obj, key: &str, v: Option<f64>) {
    put(b, key, v.map(js::number));
}

const fn choice_str(choice: ToolChoice) -> &'static str {
    match choice {
        ToolChoice::Auto => "auto",
        ToolChoice::None => "none",
        ToolChoice::Required => "required",
    }
}

/// `claude-request.ts`: a forced call is a 400 on Claude.
const fn claude_tool_choice(choice: Option<ToolChoice>) -> &'static str {
    match choice {
        Some(ToolChoice::None) => "none",
        _ => "auto",
    }
}

/// `claude-request.ts`: no sampling parameters on Claude.
fn drop_claude_sampling(b: &mut Obj) {
    for key in ["temperature", "top_p", "top_k"] {
        b.shift_remove(key);
    }
}

fn tool_json(t: &ToolSpec, parameters: &Value) -> Value {
    let mut f = json!({ "name": t.name, "description": t.description, "parameters": parameters });
    if t.strict {
        f["strict"] = Value::Bool(true);
    }
    json!({ "type": "function", "function": f })
}

fn openai_tools(req: &Request) -> Value {
    req.tools
        .iter()
        .map(|t| tool_json(t, &t.parameters))
        .collect()
}

// ── message formats ─────────────────────────────────────────────────────

fn loaded(m: &Message) -> impl Iterator<Item = (&Media, &str)> {
    m.media
        .iter()
        .filter_map(|x| x.data.as_deref().filter(|d| !d.is_empty()).map(|d| (x, d)))
}

/// Whether a user message of `req` carries a PDF's bytes.
fn holds_document(req: &Request) -> bool {
    req.messages
        .iter()
        .filter(|m| m.role == Role::User)
        .any(|m| loaded(m).any(|(media, _)| media.kind == MediaKind::Document))
}

/// `openAiContentParts`: the text, then `image_url` / `input_audio` parts.
fn content_parts(m: &Message) -> Value {
    if loaded(m).next().is_none() {
        return m.content.clone().into();
    }
    let mut parts = Vec::new();
    if !m.content.is_empty() {
        parts.push(json!({ "type": "text", "text": m.content }));
    }
    for (media, data) in loaded(m) {
        parts.push(match media.kind {
            // The compatible endpoints define no PDF part; `gemini` goes to its
            // native endpoint for one.
            MediaKind::Document => continue,
            MediaKind::Image => {
                json!({ "type": "image_url", "image_url": { "url": format!("data:{};base64,{data}", media.mime_type) } })
            }
            MediaKind::Audio => {
                let mp3 = media.mime_type.contains("mpeg") || media.mime_type.contains("mp3");
                json!({ "type": "input_audio", "input_audio": { "data": data, "format": if mp3 { "mp3" } else { "wav" } } })
            }
        });
    }
    Value::Array(parts)
}

/// `openAiRoleContent`: only user messages carry media parts.
fn role_content(m: &Message) -> Obj {
    let content = if m.role == Role::User {
        content_parts(m)
    } else {
        m.content.clone().into()
    };
    let mut o = Obj::new();
    o.insert("role".into(), m.role.as_str().into());
    o.insert("content".into(), content);
    o
}

fn stringify_args(c: &ToolCall) -> String {
    js::stringify(&c.arguments)
}

/// The `OpenAI` tool-call message; `id` maps each call's id.
fn call_message(
    m: &Message,
    content: Value,
    id: impl Fn(usize, &ToolCall) -> String,
    args: impl Fn(&ToolCall) -> String,
) -> Obj {
    let calls: Vec<Value> = m
        .tool_calls
        .iter()
        .enumerate()
        .map(|(i, c)| json!({ "id": id(i, c), "type": "function", "function": { "name": c.name, "arguments": args(c) } }))
        .collect();
    let mut o = Obj::new();
    o.insert("role".into(), "assistant".into());
    o.insert("content".into(), content);
    o.insert("tool_calls".into(), calls.into());
    o
}

fn content_or_null(m: &Message) -> Value {
    if m.content.is_empty() {
        Value::Null
    } else {
        m.content.clone().into()
    }
}

fn tool_message(m: &Message, id: String) -> Obj {
    let mut o = Obj::new();
    o.insert("role".into(), "tool".into());
    o.insert("content".into(), m.content.clone().into());
    o.insert("tool_call_id".into(), id.into());
    o
}

/// Mistral wants 9 alphanumeric characters.
fn mistral_tool_id(id: &str) -> String {
    if id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return id.to_owned();
    }
    sha256_hex(id)[..9].to_owned()
}

fn is_mistral_reasoning(model: &str) -> bool {
    let lower = model.to_lowercase();
    lower.contains("magistral") || lower.contains("reasoning")
}

/// `OpenRouter` echoes reasoning only to the model that produced it.
fn openrouter_reasoning(m: &Message, model: &str, o: &mut Obj) {
    let Some(raw) = m
        .provider_raw
        .as_ref()
        .filter(|r| r.get("openrouterModel").and_then(Value::as_str) == Some(model))
    else {
        return;
    };
    match raw.get("reasoning_details") {
        Some(Value::Array(d)) if !d.is_empty() => {
            o.insert("reasoning_details".into(), Value::Array(d.clone()));
        }
        _ => {
            if let Some(Value::String(r)) = raw.get("reasoning") {
                o.insert("reasoning".into(), r.clone().into());
            }
        }
    }
}

/// The messages of an OpenAI-compatible body, as `provider`'s Node class formats them.
fn openai_messages(provider: &str, req: &Request) -> Vec<Value> {
    if provider == "gemini" {
        return gemini_messages(req);
    }
    let reasoning_model = is_mistral_reasoning(&req.model);
    transform_messages_for_provider(&req.messages)
        .iter()
        .map(|m| {
            let tool_id = || m.tool_call_id.clone().unwrap_or_default();
            let o = match (m.role, provider) {
                (Role::Tool, "mistral") => tool_message(
                    m,
                    m.tool_call_id
                        .as_deref()
                        .map(mistral_tool_id)
                        .unwrap_or_default(),
                ),
                (Role::Tool, _) => tool_message(m, tool_id()),
                (Role::Assistant, _) if !m.tool_calls.is_empty() => {
                    call_turn(provider, m, &req.model, reasoning_model)
                }
                (role, _) => plain_turn(provider, role, m, &req.model, reasoning_model),
            };
            Value::Object(o)
        })
        .collect()
}

/// An assistant turn with tool calls, per provider class.
fn call_turn(provider: &str, m: &Message, model: &str, reasoning_model: bool) -> Obj {
    match provider {
        "ollama" => {
            let content = js::trim(&m.content);
            let content = if content.is_empty() {
                Value::Null
            } else {
                content.into()
            };
            call_message(
                m,
                content,
                |i, c| {
                    if c.id.is_empty() {
                        format!("call_{i}")
                    } else {
                        c.id.clone()
                    }
                },
                |c| {
                    c.arguments
                        .as_str()
                        .map_or_else(|| stringify_args(c), str::to_owned)
                },
            )
        }
        "mistral" => {
            let mut o = call_message(
                m,
                content_or_null(m),
                |_, c| mistral_tool_id(&c.id),
                stringify_args,
            );
            if let Some(r) = m
                .reasoning_content
                .as_ref()
                .filter(|r| reasoning_model && !r.is_empty())
            {
                o.insert("reasoning_content".into(), r.clone().into());
            }
            o
        }
        // `custom-openai`: empty text stays `""`, string arguments travel as given.
        // A server that reports its model's thinking as `reasoning_content`
        // (llama.cpp, vLLM) gets it back, as Qwen's chat template expects:
        // without it the model starts every step of a task from scratch.
        "custom-openai" => {
            let mut o = call_message(
                m,
                m.content.clone().into(),
                |_, c| c.id.clone(),
                |c| {
                    c.arguments
                        .as_str()
                        .map_or_else(|| stringify_args(c), str::to_owned)
                },
            );
            let reasoning = m
                .reasoning_content
                .clone()
                .filter(|r| !r.is_empty() && !is_anthropic_family(model));
            put(&mut o, "reasoning_content", reasoning);
            o
        }
        // The `LiteLLM` proxy forwards `reasoning_content` to `DeepSeek` upstreams.
        "deepseek" | "litellm" => {
            let mut o = call_message(m, content_or_null(m), |_, c| c.id.clone(), stringify_args);
            let r = m
                .reasoning_content
                .clone()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| " ".into());
            o.insert("reasoning_content".into(), r.into());
            o
        }
        "moonshot" | "zai" | "meta" => {
            let mut o = Obj::new();
            put(&mut o, "reasoning_content", m.reasoning_content.clone());
            o.extend(call_message(
                m,
                content_or_null(m),
                |_, c| c.id.clone(),
                stringify_args,
            ));
            o
        }
        "openrouter" => {
            let mut o = call_message(m, content_or_null(m), |_, c| c.id.clone(), stringify_args);
            let calls = o.shift_remove("tool_calls");
            openrouter_reasoning(m, model, &mut o);
            put(&mut o, "tool_calls", calls);
            o
        }
        _ => call_message(m, content_or_null(m), |_, c| c.id.clone(), stringify_args),
    }
}

/// A system/user/assistant text turn, per provider class.
fn plain_turn(provider: &str, role: Role, m: &Message, model: &str, reasoning_model: bool) -> Obj {
    let reasoning = m
        .reasoning_content
        .as_ref()
        .filter(|r| role == Role::Assistant && !r.is_empty());
    match provider {
        "meta" => {
            let mut o = Obj::new();
            put(&mut o, "reasoning_content", reasoning.cloned());
            o.insert("role".into(), role.as_str().into());
            o.insert("content".into(), m.content.clone().into());
            o
        }
        "moonshot" | "zai" => {
            let mut o = Obj::new();
            put(&mut o, "reasoning_content", reasoning.cloned());
            o.extend(role_content(m));
            o
        }
        "deepseek" | "litellm" => {
            let mut o = role_content(m);
            put(&mut o, "reasoning_content", reasoning.cloned());
            o
        }
        "mistral" => {
            let mut o = role_content(m);
            put(
                &mut o,
                "reasoning_content",
                reasoning.filter(|_| reasoning_model).cloned(),
            );
            o
        }
        "openrouter" => {
            let mut o = role_content(m);
            if role == Role::Assistant {
                openrouter_reasoning(m, model, &mut o);
            }
            o
        }
        _ => role_content(m),
    }
}

/// `GeminiProvider.formatMessagesRaw` over `sanitizeGeminiHistory` (no
/// `transformMessagesForProvider`: Gemini's ids and signatures travel as given).
fn gemini_messages(req: &Request) -> Vec<Value> {
    sanitize_gemini_history(&req.messages)
        .iter()
        .map(|m| match m.role {
            Role::Tool => json!({
                "role": "tool",
                "content": m.content,
                "tool_call_id": m.tool_call_id.as_deref().filter(|id| !id.is_empty()).unwrap_or("unknown"),
            }),
            Role::Assistant if !m.tool_calls.is_empty() => match &m.provider_raw {
                Some(raw) if raw.get("role").and_then(Value::as_str) == Some("assistant") && raw.get("tool_calls").is_some_and(Value::is_array) => {
                    Value::Object(raw.clone())
                }
                _ => Value::Object(call_message(
                    m,
                    m.content.clone().into(),
                    |_, c| c.id.clone(),
                    |c| c.arguments.as_str().map_or_else(|| stringify_args(c), str::to_owned),
                )),
            },
            Role::User => json!({ "role": "user", "content": content_parts(m) }),
            role => json!({ "role": role.as_str(), "content": m.content }),
        })
        .collect()
}

const JSON_SCHEMA_META_KEYS: [&str; 8] = [
    "$schema",
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "$vocabulary",
    "$comment",
    "$defs",
    "definitions",
];

/// `sanitizeSchemaForGemini`: drop keywords Gemini rejects, give arrays and
/// objects the minimum shape it needs.
pub(crate) fn gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Array(a) => a.iter().map(gemini_schema).collect(),
        Value::Object(o) => {
            let mut out = Obj::new();
            for (k, v) in o {
                if k == "default"
                    || k == "additionalProperties"
                    || JSON_SCHEMA_META_KEYS.contains(&k.as_str())
                {
                    continue;
                }
                let v = match (k.as_str(), v) {
                    ("properties", Value::Object(props)) => Value::Object(
                        props
                            .iter()
                            .map(|(pk, pv)| (pk.clone(), gemini_schema(pv)))
                            .collect(),
                    ),
                    _ => gemini_schema(v),
                };
                out.insert(k.clone(), v);
            }
            match out.get("type").and_then(Value::as_str) {
                Some("array") if !out.contains_key("items") => {
                    out.insert("items".into(), json!({ "type": "string" }));
                }
                Some("object") if !out.contains_key("properties") => {
                    out.insert("properties".into(), json!({}));
                }
                _ => {}
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

// ── OpenAI-compatible bodies ────────────────────────────────────────────

static O_SERIES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^o\d").unwrap_or_else(|e| unreachable!("static pattern: {e}")));

fn openai_body(req: &Request, stream: bool) -> Obj {
    let lower = req.model.to_lowercase();
    let o_series = O_SERIES.is_match(&lower);
    let gpt5 = lower.starts_with("gpt-5");
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), openai_messages("openai", req).into());
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone());
    put(&mut b, "response_format", req.response_format.clone());
    if !(o_series || (gpt5 && !lower.starts_with("gpt-5-chat"))) {
        put_num(&mut b, "temperature", req.temperature);
    }
    put(
        &mut b,
        if o_series || gpt5 {
            "max_completion_tokens"
        } else {
            "max_tokens"
        },
        req.max_tokens,
    );
    if !req.tools.is_empty() {
        b.insert("tools".into(), openai_tools(req));
        b.insert(
            "tool_choice".into(),
            choice_str(req.tool_choice.unwrap_or(ToolChoice::Auto)).into(),
        );
    }
    b.extend(req.extra_body.clone());
    // `{ ...buildParams(options), stream }`: the caller's extra body cannot override these.
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    b
}

/// The shared shape of the `DeepSeek`, Mistral, Grok, Moonshot, ZAI, Meta and
/// Ollama `/v1` classes: `response_format` only on whole requests, `extraBody`
/// merged last.
fn compat_body(provider: &str, req: &Request, stream: bool, s: &Settings) -> Obj {
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), openai_messages(provider, req).into());
    put_num(&mut b, "temperature", req.temperature);
    put(&mut b, "max_tokens", req.max_tokens);
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone());
    if !stream {
        put(&mut b, "response_format", req.response_format.clone());
    }
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    if provider == "ollama" {
        b.insert("keep_alive".into(), s.ollama.keep_alive.clone().into());
    }
    if !req.tools.is_empty() {
        let choice = if provider == "deepseek" {
            coerce_deepseek_tool_choice(&req.model, req.tool_choice)
        } else {
            req.tool_choice
        };
        b.insert("tools".into(), openai_tools(req));
        b.insert(
            "tool_choice".into(),
            choice_str(choice.unwrap_or(ToolChoice::Auto)).into(),
        );
    }
    b.extend(req.extra_body.clone());
    if provider == "mistral" && req.cache_policy != Some(CachePolicy::Off) {
        put(
            &mut b,
            "prompt_cache_key",
            affinity(req, req.cache_scope.as_deref()),
        );
    }
    b
}

/// The `LiteLLM` proxy (`completeProxyRequest` / `streamProxyRequest`) and
/// `custom-openai` (`CustomOpenAICompatProvider`): the plain body
/// (`response_format` only on whole requests), then the gateway policy —
/// Claude cache breakpoints unless caching is off, the tool policy (the
/// proxy coerces a forced call on a `DeepSeek` reasoner), the caller's extra
/// body, and the Claude rules after it.
fn gateway_body(provider: &str, req: &Request, stream: bool) -> Obj {
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), openai_messages(provider, req).into());
    put_num(&mut b, "temperature", req.temperature);
    put(&mut b, "max_tokens", req.max_tokens);
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone());
    if !stream {
        put(&mut b, "response_format", req.response_format.clone());
    }
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    let claude = is_anthropic_family(&req.model);
    if provider == "custom-openai"
        && !claude
        && let Some(Value::Array(messages)) = b.get_mut("messages")
    {
        merge_system_messages(messages);
    }
    if claude
        && req.cache_policy != Some(CachePolicy::Off)
        && let Some(Value::Array(messages)) = b.get_mut("messages")
    {
        prompt_cache::apply_anthropic_cache_control(
            messages,
            req.cache_scope.as_deref().is_some_and(|s| !s.is_empty()),
            req.history_cache,
            cache_ttls_for(req.cache_policy, None),
        );
    }
    if !req.tools.is_empty() {
        let choice = if claude {
            claude_tool_choice(req.tool_choice)
        } else if provider == "litellm" {
            choice_str(
                coerce_deepseek_tool_choice(&req.model, req.tool_choice)
                    .unwrap_or(ToolChoice::Auto),
            )
        } else {
            choice_str(req.tool_choice.unwrap_or(ToolChoice::Auto))
        };
        b.insert("tools".into(), openai_tools(req));
        b.insert("tool_choice".into(), choice.into());
    }
    b.extend(req.extra_body.clone());
    if claude {
        drop_claude_sampling(&mut b);
    }
    b
}

/// All system messages as one at the front, in their order. A server that
/// applies the model's own chat template (llama.cpp, `vLLM`) refuses the request
/// when the template takes a single system message, as Qwen's does; the agent
/// sends two, and more after a compaction.
fn merge_system_messages(messages: &mut Vec<Value>) {
    let is_system = |m: &Value| m["role"] == "system";
    let texts: Vec<&str> = messages
        .iter()
        .filter(|m| is_system(m))
        .filter_map(|m| m["content"].as_str())
        .collect();
    if texts.is_empty() || (texts.len() == 1 && messages.first().is_some_and(is_system)) {
        return;
    }
    let merged = json!({ "role": "system", "content": texts.join("\n\n") });
    messages.retain(|m| !is_system(m));
    messages.insert(0, merged);
}

/// `custom-openai`'s path: the `OpenAI` SDK requests `{baseURL}/chat/completions`,
/// with `baseURL` the path override (default `/v1/chat/completions`) less a
/// trailing `/chat/completions`; a query in `baseURL` stays at the end.
fn custom_openai_path(custom: &CustomEndpoint) -> String {
    let path = custom
        .path_override
        .as_deref()
        .unwrap_or("/v1/chat/completions");
    let prefix = path
        .strip_suffix("/chat/completions/")
        .or_else(|| path.strip_suffix("/chat/completions"))
        .unwrap_or(path);
    let (prefix, query) = prefix
        .split_once('?')
        .map_or((prefix, None), |(p, q)| (p, Some(q)));
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    match query {
        Some(q) => format!("{prefix}/chat/completions?{q}"),
        None => format!("{prefix}/chat/completions"),
    }
}

fn affinity(req: &Request, scope: Option<&str>) -> Option<String> {
    cache_affinity_key(req.session_id.as_deref(), req.user_id.as_deref(), scope)
}

/// `OpenRouter`'s conversation pin key: model + session affinity.
pub(crate) fn openrouter_sticky_key(req: &Request) -> Option<String> {
    affinity(req, Some(req.cache_scope.as_deref().unwrap_or("root")))
        .map(|k| format!("{}::{k}", req.model))
}

/// Names the one `OpenRouter` upstream that may serve this process's calls,
/// by its slug (`cloudflare`), without fallback to another: a measurement
/// needs one, and the sticky order below only prefers it.
pub const OPENROUTER_ONLY_ENV: &str = "OCTIPUS_OPENROUTER_ONLY";

/// The upstream of [`OPENROUTER_ONLY_ENV`], read once.
#[must_use]
pub fn openrouter_only() -> Option<&'static str> {
    static ONLY: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        let slug = std::env::var(OPENROUTER_ONLY_ENV).ok()?;
        Some(slug.trim().to_owned()).filter(|s| !s.is_empty())
    });
    ONLY.as_deref()
}

/// The routing of a request: what the model's own settings say, with the
/// process's pin in place of every choice of upstream. Their other
/// constraints, such as `zdr` and `data_collection`, stay.
fn chosen_routing(only: Option<&str>, explicit: Option<Obj>) -> Option<Obj> {
    let Some(pin) = only_routing(only) else {
        return explicit;
    };
    let mut routing = explicit.unwrap_or_default();
    for key in ["order", "ignore", "sort"] {
        routing.shift_remove(key);
    }
    routing.extend(pin);
    Some(routing)
}

/// The `provider` object that allows `only` and nothing else.
fn only_routing(only: Option<&str>) -> Option<Obj> {
    let mut o = Obj::new();
    o.insert("only".into(), json!([only?]));
    o.insert("allow_fallbacks".into(), false.into());
    Some(o)
}

fn openrouter_body(req: &Request, stream: bool) -> Obj {
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), openai_messages("openrouter", req).into());
    put_num(&mut b, "temperature", req.temperature);
    put(&mut b, "max_tokens", req.max_tokens);
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone());
    put(&mut b, "response_format", req.response_format.clone());
    if !req.tools.is_empty() {
        b.insert("tools".into(), openai_tools(req));
        b.insert(
            "tool_choice".into(),
            choice_str(req.tool_choice.unwrap_or(ToolChoice::Auto)).into(),
        );
    }
    b.extend(req.extra_body.clone());
    b.insert("stream".into(), stream.into());
    let model = b
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let claude = is_anthropic_family(&model);
    if claude {
        if b.get("tool_choice").is_some_and(truthy) {
            b.insert(
                "tool_choice".into(),
                claude_tool_choice(req.tool_choice).into(),
            );
        }
        drop_claude_sampling(&mut b);
    }
    if b.get("user").is_none_or(Value::is_null) {
        put(
            &mut b,
            "user",
            affinity(req, Some(req.cache_scope.as_deref().unwrap_or("root"))),
        );
    }
    let explicit = chosen_routing(
        openrouter_only(),
        b.get("provider").and_then(Value::as_object).cloned(),
    );
    let pinned = openrouter_sticky_key(req).and_then(|k| prompt_cache::pinned_provider(&k));
    let require = b
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
        || b.get("response_format").is_some_and(truthy);
    let mut routing = Obj::new();
    if explicit.is_none()
        && let Some(p) = pinned
    {
        routing.insert("order".into(), json!([p]));
        routing.insert("allow_fallbacks".into(), true.into());
    }
    if require {
        routing.insert("require_parameters".into(), true.into());
    }
    // An explicit `provider` from the extra body is the operator's and wins.
    routing.extend(explicit.unwrap_or_default());
    if routing.is_empty() {
        b.shift_remove("provider");
    } else {
        b.insert("provider".into(), routing.into());
    }
    if req.cache_policy != Some(CachePolicy::Off)
        && claude
        && let Some(Value::Array(messages)) = b.get_mut("messages")
    {
        prompt_cache::apply_anthropic_cache_control(
            messages,
            req.cache_scope.as_deref().is_some_and(|s| !s.is_empty()),
            req.history_cache,
            cache_ttls_for(req.cache_policy, None),
        );
    }
    b
}

/// JavaScript truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn gemini_body(req: &Request, stream: bool) -> Obj {
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), gemini_messages(req).into());
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    put_num(&mut b, "temperature", req.temperature);
    put(&mut b, "max_tokens", req.max_tokens);
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone().filter(|s| !s.is_empty()));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| tool_json(t, &gemini_schema(&t.parameters)))
            .collect();
        b.insert("tools".into(), tools.into());
        b.insert(
            "tool_choice".into(),
            choice_str(req.tool_choice.unwrap_or(ToolChoice::Auto)).into(),
        );
    }
    put(
        &mut b,
        "response_format",
        req.response_format.clone().filter(truthy),
    );
    b.extend(req.extra_body.clone());
    b
}

/// `ANTHROPIC_NATIVE_MESSAGES=0`: Anthropic's OpenAI-compatible endpoint
/// (no `response_format`, no caching).
fn anthropic_compat_body(req: &Request, stream: bool) -> Obj {
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), openai_messages("anthropic", req).into());
    put_num(&mut b, "temperature", req.temperature);
    b.insert(
        "max_tokens".into(),
        req.max_tokens.filter(|&n| n != 0).unwrap_or(4096).into(),
    );
    put_num(&mut b, "top_p", req.top_p);
    put(&mut b, "stop", req.stop.clone());
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    if !req.tools.is_empty() {
        b.insert("tools".into(), openai_tools(req));
        b.insert(
            "tool_choice".into(),
            claude_tool_choice(req.tool_choice).into(),
        );
    }
    b.extend(req.extra_body.clone());
    drop_claude_sampling(&mut b);
    b
}

// ── Anthropic Messages ──────────────────────────────────────────────────

/// `safeParse`: tool arguments that arrived as a string.
fn safe_parse(s: &str) -> Value {
    match serde_json::from_str::<Value>(s).map(js::normalize) {
        Ok(v @ Value::Object(_)) => v,
        Ok(v) => json!({ "value": v }),
        Err(_) => json!({}),
    }
}

/// Node's `toAnthropicMessages`: system text joined (with the end of the first
/// `cache_break` system message as a UTF-16 offset), tool results as
/// `tool_result` blocks on a user turn, replayed Anthropic content verbatim,
/// same-role turns merged, empty turns dropped, a leading tool-calling turn
/// given a user anchor.
pub(crate) fn anthropic_messages(
    messages: &[Message],
) -> (Option<String>, Vec<Value>, Option<usize>) {
    let mut systems: Vec<&str> = Vec::new();
    let mut shared_end = None;
    let mut out: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut push = |role: &'static str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((prev, prev_blocks)) if *prev == role => prev_blocks.extend(blocks),
            _ => out.push((role, blocks)),
        }
    };
    for m in messages {
        match m.role {
            Role::System => {
                if !js::trim(&m.content).is_empty() {
                    systems.push(&m.content);
                    if m.cache_break && shared_end.is_none() {
                        shared_end = Some(
                            systems.iter().map(|t| js::utf16_len(t)).sum::<usize>()
                                + 2 * (systems.len() - 1),
                        );
                    }
                }
            }
            Role::Tool => push(
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.as_deref().filter(|id| !id.is_empty()).unwrap_or("call_0"),
                    "content": m.content,
                })],
            ),
            role => {
                let blocks = turn_blocks(role, m);
                push(
                    if role == Role::Assistant {
                        "assistant"
                    } else {
                        "user"
                    },
                    blocks,
                );
            }
        }
    }
    let leading_call = out.first().is_some_and(|(role, blocks)| {
        *role == "assistant" && blocks.iter().any(|b| b["type"] == "tool_use")
    });
    if leading_call {
        out.insert(0, ("user", vec![json!({ "type": "text", "text": "[Continue from the compacted conversation context.]" })]));
    }
    let system = (!systems.is_empty()).then(|| systems.join("\n\n"));
    let messages = out
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();
    (system, messages, shared_end)
}

/// The Anthropic blocks of a user or assistant turn: replayed content with
/// tool ids re-paired, text + `tool_use` blocks, or text + images.
fn turn_blocks(role: Role, m: &Message) -> Vec<Value> {
    if role == Role::Assistant
        && let Some(replayed) = m
            .provider_raw
            .as_ref()
            .and_then(|r| r.get("anthropicContent"))
            .and_then(Value::as_array)
    {
        // Signed thinking must survive byte for byte; only tool ids follow the calls.
        let mut calls = m.tool_calls.iter();
        return replayed
            .iter()
            .cloned()
            .map(|mut b| {
                if b["type"] == "tool_use"
                    && let Some(c) = calls.next()
                {
                    b["id"] = c.id.clone().into();
                }
                b
            })
            .collect();
    }
    let mut blocks = Vec::new();
    if role != Role::Assistant {
        // Before the text, as Anthropic asks for documents.
        blocks.extend(
            loaded(m)
                .filter(|(media, _)| media.kind == MediaKind::Document)
                .map(|(media, data)| json!({ "type": "document", "source": { "type": "base64", "media_type": media.mime_type, "data": data } })),
        );
    }
    if !js::trim(&m.content).is_empty() {
        blocks.push(json!({ "type": "text", "text": m.content }));
    }
    if role == Role::Assistant {
        for (i, c) in m.tool_calls.iter().enumerate() {
            let id = if c.id.is_empty() {
                format!("call_{i}")
            } else {
                c.id.clone()
            };
            let input = match &c.arguments {
                Value::String(s) => safe_parse(s),
                v if truthy(v) => js::normalize(v.clone()),
                _ => json!({}),
            };
            blocks.push(json!({ "type": "tool_use", "id": id, "name": c.name, "input": input }));
        }
    } else {
        blocks.extend(
            loaded(m)
                .filter(|(media, _)| media.kind == MediaKind::Image)
                .map(|(media, data)| json!({ "type": "image", "source": { "type": "base64", "media_type": media.mime_type, "data": data } })),
        );
    }
    blocks
}

/// `markHistoryCacheBreakpoint`: the last markable block of the settled history.
fn mark_history(messages: &mut [Value], conversation: bool, ttl: Option<&str>) {
    let offset = if conversation { 1 } else { 2 };
    if messages.len() < offset {
        return;
    }
    let i = messages.len() - offset;
    let Some(blocks) = messages[i]["content"].as_array_mut() else {
        return;
    };
    if let Some(last) = blocks.iter_mut().rev().find(|b| {
        !matches!(
            b["type"].as_str(),
            Some("thinking" | "redacted_thinking" | "server_tool_use" | "tool_search_tool_result")
        )
    }) {
        last["cache_control"] = cache_control(ttl);
    }
}

/// `markToolsCacheBreakpoint`: on the last loaded tool before `shared_end`,
/// else on the last loaded tool.
fn mark_tools(tools: &mut [Value], ttl: Option<&str>, shared_end: Option<usize>) {
    let len = tools.len();
    let mark = |tools: &mut [Value], from: usize| -> bool {
        for t in tools[..from].iter_mut().rev() {
            if t["defer_loading"] == true || t.get("input_schema").is_none() {
                continue;
            }
            t["cache_control"] = cache_control(ttl);
            return true;
        }
        false
    };
    if !shared_end.is_some_and(|end| mark(tools, end.min(len))) {
        mark(tools, len);
    }
}

fn anthropic_tools(req: &Request) -> Vec<Value> {
    req.tools
        .iter()
        .map(|t| {
            let mut o = Obj::new();
            o.insert("name".into(), t.name.clone().into());
            o.insert("description".into(), t.description.clone().into());
            if t.strict {
                o.insert("strict".into(), true.into());
            }
            let schema = if t.parameters.is_null() {
                json!({ "type": "object", "properties": {} })
            } else {
                t.parameters.clone()
            };
            o.insert("input_schema".into(), schema);
            Value::Object(o)
        })
        .collect()
}

/// `configureAnthropicBody`: tool choice, JSON mode, Claude's sampling rule.
fn configure_anthropic(b: &mut Obj, req: &Request, claude: bool) {
    if !req.tools.is_empty() {
        let choice = if claude {
            claude_tool_choice(req.tool_choice)
        } else {
            match req.tool_choice {
                Some(ToolChoice::Required) => "any",
                Some(ToolChoice::None) => "none",
                _ => "auto",
            }
        };
        b.insert("tool_choice".into(), json!({ "type": choice }));
    }
    match req.response_type() {
        Some("json_schema") => {
            let schema = req
                .response_format
                .as_ref()
                .map_or(Value::Null, |f| f["json_schema"]["schema"].clone());
            let mut config = b
                .get("output_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            config.insert(
                "format".into(),
                json!({ "type": "json_schema", "schema": schema }),
            );
            b.insert("output_config".into(), config.into());
        }
        Some("json_object") => {
            let instruction = json!({ "type": "text", "text": "Return only a valid JSON object." });
            let system = match b.get("system") {
                Some(Value::String(s)) => vec![json!({ "type": "text", "text": s }), instruction],
                Some(Value::Array(a)) => a.iter().cloned().chain([instruction]).collect(),
                _ => vec![instruction],
            };
            b.insert("system".into(), system.into());
        }
        _ => {}
    }
    if claude {
        drop_claude_sampling(b);
    }
}

/// `bindReplayedThinking`: drop, not reject, replayed thinking whose
/// conversation changed. Returns whether the beta header is needed.
fn bind_replayed_thinking(b: &mut Obj) -> bool {
    let replays = b
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|ms| {
            ms.iter().any(|m| {
                m["role"] == "assistant"
                    && m["content"].as_array().is_some_and(|bs| {
                        bs.iter().any(|x| {
                            matches!(x["type"].as_str(), Some("thinking" | "redacted_thinking"))
                        })
                    })
            })
        });
    let Some(Value::Object(thinking)) = b.get_mut("thinking") else {
        return false;
    };
    if !replays
        || !matches!(
            thinking.get("type").and_then(Value::as_str),
            Some("adaptive" | "enabled")
        )
    {
        return false;
    }
    thinking.insert(
        "block_binding".into(),
        json!({ "prefix_mismatch_behavior": "drop_block" }),
    );
    true
}

/// The beta header `bind_replayed_thinking` asks for.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// First-party Anthropic (`AnthropicProvider.buildNativeBody`) when
/// `first_party`, else an Anthropic-shaped endpoint (`CustomAnthropicCompatProvider`).
fn anthropic_body(req: &Request, stream: bool, first_party: bool) -> (Obj, bool) {
    let (system, mut messages, shared_end) =
        anthropic_messages(&transform_messages_for_provider(&req.messages));
    if first_party && req.deferred_tools.is_empty() {
        prompt_cache::without_search_blocks(&mut messages);
    }
    let off = req.cache_policy == Some(CachePolicy::Off);
    let ttls = cache_ttls_for(
        req.cache_policy,
        if first_party { req.cache_pacing } else { None },
    );
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    let max_tokens = if first_party {
        req.max_tokens.filter(|&n| n != 0)
    } else {
        req.max_tokens
    };
    b.insert("max_tokens".into(), max_tokens.unwrap_or(4096).into());
    b.insert("stream".into(), stream.into());
    if let Some(system) = system {
        let value = match split_volatile_system(&system) {
            Some(split) if !off => build_cached_blocks(split, ttls.prefix, shared_end).into(),
            _ => system.clone().into(),
        };
        b.insert("system".into(), value);
    }
    if !off && req.history_cache != Some(false) {
        mark_history(
            &mut messages,
            req.cache_scope.as_deref().is_some_and(|s| !s.is_empty()),
            ttls.history,
        );
    }
    b.insert("messages".into(), messages.into());
    if let Some(stop) = req.stop.clone().filter(|s| !s.is_empty()) {
        b.insert("stop_sequences".into(), stop.into());
    }
    let claude = first_party || is_anthropic_family(&req.model);
    if !req.tools.is_empty() {
        let deferred = first_party && !req.deferred_tools.is_empty();
        let mut tools = anthropic_tools(req);
        if deferred {
            tools = prompt_cache::with_tool_search(tools, &req.deferred_tools);
        }
        let shared = req.shared_tool_count.map(|n| n + usize::from(deferred));
        if claude && !off {
            mark_tools(&mut tools, ttls.prefix, shared);
        }
        b.insert("tools".into(), tools.into());
    }
    if !claude {
        // Messages takes [0, 1].
        put_num(
            &mut b,
            "temperature",
            req.temperature.map(|t| t.clamp(0.0, 1.0)),
        );
        put_num(&mut b, "top_p", req.top_p);
    }
    b.extend(req.extra_body.clone());
    configure_anthropic(&mut b, req, claude);
    let beta = first_party && bind_replayed_thinking(&mut b);
    (b, beta)
}

// ── Ollama native ───────────────────────────────────────────────────────

/// Node's `estimatePromptTokens`: characters / 4 over text, calls and tools.
pub(crate) fn estimate_prompt_tokens(req: &Request) -> usize {
    let calls = |m: &Message| {
        if m.tool_calls.is_empty() {
            return 0;
        }
        let v: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|c| json!({ "id": c.id, "name": c.name, "arguments": c.arguments }))
            .collect();
        js::utf16_len(&js::stringify(&Value::Array(v)))
    };
    let tools = if req.tools.is_empty() {
        0
    } else {
        js::utf16_len(&js::stringify(&openai_tools(req)))
    };
    let chars: usize = req
        .messages
        .iter()
        .map(|m| js::utf16_len(&m.content) + calls(m))
        .sum::<usize>()
        + tools;
    chars.div_ceil(4)
}

/// Node's `nativeModeRequested`: `think: false` or JSON mode go native.
pub(crate) fn ollama_native_requested(req: &Request) -> bool {
    req.extra_body.get("think") == Some(&Value::Bool(false))
        || req.response_type() == Some("json_object")
}

fn ollama_native_body(req: &Request, stream: bool, s: &Settings) -> Result<Obj, ClassifiedError> {
    if let Some(num_ctx) = s.ollama.context_length {
        let prompt = estimate_prompt_tokens(req);
        let reserve = req.max_tokens.unwrap_or(1024).min(num_ctx / 4);
        if prompt + reserve as usize > num_ctx as usize {
            return Err(fail(
                format!(
                    "Prompt is too long for Ollama: ~{prompt} tokens plus {reserve} for the reply exceed the configured context window of {num_ctx} (ollama.contextLength). Maximum context length exceeded."
                ),
                "ollama",
            ));
        }
    }
    let messages: Vec<Value> = transform_messages_for_provider(&req.messages)
        .iter()
        .map(|m| match m.role {
            Role::Tool => {
                let mut v = json!({ "role": "tool", "content": m.content });
                if let Some(name) = m.name.as_ref().filter(|n| !n.is_empty()) {
                    v["tool_name"] = name.clone().into();
                }
                v
            }
            Role::Assistant if !m.tool_calls.is_empty() => json!({
                "role": "assistant",
                "content": m.content,
                "tool_calls": m.tool_calls.iter().map(|c| {
                    let args = match &c.arguments {
                        Value::String(raw) => serde_json::from_str(raw).map_or_else(|_| json!({}), js::normalize),
                        other => js::normalize(other.clone()),
                    };
                    json!({ "function": { "name": c.name, "arguments": args } })
                }).collect::<Vec<_>>(),
            }),
            role => {
                let mut v = json!({ "role": role.as_str(), "content": m.content });
                let images: Vec<&str> = if role == Role::User {
                    loaded(m).filter(|(x, _)| x.kind == MediaKind::Image).map(|(_, d)| d).collect()
                } else {
                    Vec::new()
                };
                if !images.is_empty() {
                    v["images"] = images.into();
                }
                v
            }
        })
        .collect();
    let mut extra = req.extra_body.clone();
    extra.shift_remove("think");
    let mut b = Obj::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), messages.into());
    b.insert("stream".into(), stream.into());
    if req.extra_body.get("think") == Some(&Value::Bool(false)) {
        b.insert("think".into(), false.into());
    }
    b.insert("keep_alive".into(), s.ollama.keep_alive.clone().into());
    if req.response_type() == Some("json_object") {
        b.insert("format".into(), "json".into());
    }
    let extra_options = extra
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    b.extend(extra);
    let mut options = Obj::new();
    put_num(&mut options, "temperature", req.temperature);
    put(&mut options, "num_predict", req.max_tokens);
    put_num(&mut options, "top_p", req.top_p);
    put(
        &mut options,
        "stop",
        req.stop.clone().filter(|s| !s.is_empty()),
    );
    put(&mut options, "num_ctx", s.ollama.context_length);
    options.extend(extra_options);
    b.insert("options".into(), options.into());
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.parameters } }))
            .collect();
        b.insert("tools".into(), tools.into());
    }
    Ok(b)
}

/// Whether an Ollama call goes to native `/api/chat` (Node's `useNativeApi`).
pub(crate) fn ollama_uses_native(req: &Request, s: &Settings) -> bool {
    ollama_native_requested(req) || s.ollama.context_length.is_some()
}

/// The request `provider` sends for `req` in `dialect`.
pub(crate) fn build(
    provider: &str,
    dialect: Dialect,
    req: &Request,
    stream: bool,
    s: &Settings,
) -> Result<Built, ClassifiedError> {
    let mut headers = Vec::new();
    let mut query = Vec::new();
    let mut base = None;
    let custom_path = s.custom.as_ref().and_then(|c| c.path_override.clone());
    let (wire, path, body) = match dialect {
        Dialect::Anthropic if provider == "anthropic" && !s.anthropic_native => (
            Dialect::OpenAi,
            "/chat/completions".to_owned(),
            anthropic_compat_body(req, stream),
        ),
        Dialect::Anthropic => {
            let (b, beta) = anthropic_body(req, stream, provider == "anthropic");
            if beta {
                headers.push(("anthropic-beta", THINKING_BINDING_BETA.to_owned()));
            }
            // A custom row's endpoint is the host; its path defaults to `/v1/messages`.
            let path = match &s.custom {
                Some(_) => custom_path.unwrap_or_else(|| "/v1/messages".into()),
                None => "/messages".into(),
            };
            (Dialect::Anthropic, path, b)
        }
        Dialect::Gemini => {
            if stream {
                // `:streamGenerateContent` answers SSE only with `alt=sse`.
                query.push(("alt", "sse".to_owned()));
            }
            let path = custom_path.unwrap_or_else(|| {
                let action = if stream {
                    "streamGenerateContent"
                } else {
                    "generateContent"
                };
                format!(
                    "/v1beta/models/{}:{action}",
                    js::encode_uri_component(&req.model)
                )
            });
            (Dialect::Gemini, path, gemini_native::body(req, stream))
        }
        Dialect::Ollama => {
            // Node's per-call `options.endpoint` (another Ollama instance).
            base.clone_from(&req.endpoint);
            if ollama_uses_native(req, s) {
                // A native-mode stream is answered whole (Node's `completeNative`).
                let whole = ollama_native_requested(req);
                (
                    Dialect::Ollama,
                    "/api/chat".to_owned(),
                    ollama_native_body(req, stream && !whole, s)?,
                )
            } else {
                (
                    Dialect::OpenAi,
                    "/v1/chat/completions".to_owned(),
                    compat_body("ollama", req, stream, s),
                )
            }
        }
        // Google's compatible endpoint takes no PDF, its native one does.
        Dialect::OpenAi if provider == "gemini" && holds_document(req) => {
            let action = if stream {
                query.push(("alt", "sse".to_owned()));
                "streamGenerateContent"
            } else {
                "generateContent"
            };
            let path = format!(
                "/v1beta/models/{}:{action}",
                js::encode_uri_component(req.model.trim_start_matches("models/"))
            );
            (Dialect::Gemini, path, gemini_native::document_body(req))
        }
        Dialect::OpenAi => {
            let body = match provider {
                "openai" => openai_body(req, stream),
                "openrouter" => openrouter_body(req, stream),
                "gemini" => gemini_body(req, stream),
                "litellm" | "custom-openai" => gateway_body(provider, req, stream),
                "grok" => {
                    if let Some(id) = affinity(req, req.cache_scope.as_deref())
                        .filter(|_| req.cache_policy != Some(CachePolicy::Off))
                    {
                        headers.push(("x-grok-conv-id", id));
                    }
                    compat_body(provider, req, stream, s)
                }
                _ => compat_body(provider, req, stream, s),
            };
            let path = match &s.custom {
                Some(c) => custom_openai_path(c),
                None => "/chat/completions".to_owned(),
            };
            (Dialect::OpenAi, path, body)
        }
    };
    Ok(Built {
        wire,
        base,
        path,
        query,
        headers,
        body: Value::Object(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_upstream_allows_no_fallback_and_none_changes_nothing() {
        assert_eq!(
            only_routing(Some("cloudflare")).map(Value::from),
            Some(json!({"only": ["cloudflare"], "allow_fallbacks": false}))
        );
        assert!(only_routing(None).is_none());
        // A model's own routing is kept, but cannot widen the pin.
        let own = json!({"order": ["novita"], "allow_fallbacks": true, "zdr": true});
        let own = own.as_object().cloned();
        assert_eq!(chosen_routing(None, own.clone()), own);
        assert_eq!(
            chosen_routing(Some("cloudflare"), own).map(Value::from),
            Some(json!({"only": ["cloudflare"], "allow_fallbacks": false, "zdr": true}))
        );
    }

    #[test]
    fn mistral_ids_are_nine_alphanumerics() {
        assert_eq!(mistral_tool_id("abcDEF123"), "abcDEF123");
        let id = mistral_tool_id("call_0");
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn a_custom_server_gets_the_thinking_of_its_tool_calls_back() {
        let call = crate::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({}),
        };
        let mut m = Message::assistant(String::new(), vec![call]);
        let plain = call_turn("custom-openai", &m, "m", false);
        assert!(!plain.contains_key("reasoning_content"));
        m.reasoning_content = Some("read it first".into());
        let kept = call_turn("custom-openai", &m, "m", false);
        assert_eq!(kept["reasoning_content"], "read it first");
        for (provider, model) in [("openai", "m"), ("custom-openai", "claude-sonnet-5-5")] {
            let sent = call_turn(provider, &m, model, false);
            assert!(!sent.contains_key("reasoning_content"), "{provider}");
        }
    }

    /// A turn with a PDF, the question after it.
    fn with_pdf(model: &str) -> Request {
        let mut asked = Message::user("What does it say?");
        asked.media.push(Media {
            kind: MediaKind::Document,
            mime_type: "application/pdf".into(),
            path: Some("a.pdf".into()),
            data: Some("JVBERg==".into()),
            pages: Some(2),
        });
        Request {
            model: model.into(),
            messages: vec![asked],
            ..Request::default()
        }
    }

    #[test]
    fn claude_gets_a_pdf_before_the_question() {
        let s = Settings {
            anthropic_native: true,
            ..Settings::default()
        };
        let built = build(
            "anthropic",
            Dialect::Anthropic,
            &with_pdf("claude"),
            false,
            &s,
        )
        .unwrap();
        let blocks = &built.body["messages"][0]["content"];
        assert_eq!(
            blocks[0],
            json!({ "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "JVBERg==" } })
        );
        assert_eq!(blocks[1]["text"], "What does it say?");
    }

    #[test]
    fn gemini_gets_a_pdf_on_its_native_endpoint_with_its_history_and_settings() {
        let mut req = with_pdf("gemini-3-pro");
        let call = |raw: Value| {
            let mut m = Message::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "look".into(),
                    arguments: json!({ "a": 1 }),
                }],
            );
            m.provider_raw = raw.as_object().cloned();
            m
        };
        // One turn answered by the compatible endpoint, one by the native.
        req.messages.push(call(
            json!({ "role": "assistant", "content": "x", "tool_calls": [
            { "id": "c1", "extra_content": { "google": { "thought_signature": "s1" } } }] }),
        ));
        req.messages
            .push(call(json!({ "content": { "role": "model", "parts": [
            { "functionCall": { "name": "look", "args": {}, "thoughtSignature": "s2" } }] } })));
        req.extra_body
            .insert("reasoning_effort".into(), "high".into());
        let built = build("gemini", Dialect::OpenAi, &req, true, &Settings::default()).unwrap();
        assert_eq!(built.wire, Dialect::Gemini);
        assert_eq!(
            built.path,
            "/v1beta/models/gemini-3-pro:streamGenerateContent"
        );
        let contents = built.body["contents"].as_array().unwrap();
        assert_eq!(
            contents[0]["parts"][1],
            json!({ "inline_data": { "mime_type": "application/pdf", "data": "JVBERg==" } })
        );
        let signed: Vec<&Value> = contents
            .iter()
            .flat_map(|c| c["parts"].as_array().unwrap())
            .filter(|p| p.get("functionCall").is_some())
            .collect();
        assert_eq!(signed[0]["thoughtSignature"], "s1");
        assert_eq!(signed[1]["thoughtSignature"], "s2");
        assert!(signed[1]["functionCall"].get("thoughtSignature").is_none());
        assert_eq!(
            built.body["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "high" })
        );
        assert!(built.body.get("reasoning_effort").is_none());

        // Without one it stays on the compatible endpoint.
        req.messages[0].media.clear();
        let built = build("gemini", Dialect::OpenAi, &req, true, &Settings::default()).unwrap();
        assert_eq!(built.wire, Dialect::OpenAi);
    }

    #[test]
    fn gemini_schema_is_sanitised() {
        let s = gemini_schema(
            &json!({ "$schema": "x", "type": "object", "additionalProperties": false, "properties": { "a": { "type": "array", "default": [] } } }),
        );
        assert_eq!(
            s,
            json!({ "type": "object", "properties": { "a": { "type": "array", "items": { "type": "string" } } } })
        );
    }
}
