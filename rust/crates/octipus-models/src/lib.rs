//! Model provider clients for the Octipus Rust backend.
//!
//! Every provider in `src/models/providers` speaks one of four wire dialects
//! ([`Dialect`]): OpenAI-compatible chat completions (`openai`, `gemini`,
//! `deepseek`, `mistral`, `grok`, `openrouter`, `moonshot`, `zai`, `meta`,
//! `litellm`, Ollama `/v1`, `custom-openai`), Anthropic Messages (`anthropic`,
//! `custom-anthropic`), Ollama's native `/api/chat`, or native Gemini
//! (`custom-gemini`).
//! [`Provider`] sends a [`Request`] in its dialect, either whole
//! ([`Provider::complete`]) or streamed ([`Provider::stream`], SSE or NDJSON),
//! and [`collect`] folds a stream into the [`Completion`] `complete` returns,
//! assembling tool calls from their argument fragments. Every failure is a
//! [`ClassifiedError`] (`FailoverReason` + `RecoveryAction`).

mod args;
mod body;
mod breaker;
mod capabilities;
mod client;
pub mod content;
mod cost;
pub mod embed;
mod failover;
mod gemini_native;
#[cfg(test)]
mod hostile;
pub mod image_lane;
pub mod images;
pub mod js;
mod leak;
pub mod local_engine;
pub mod media;
mod prompt_cache;
mod provider_settings;
mod rate_limit;
pub mod registry;
pub mod resolve;
pub mod ssrf;
mod thinking;
mod tokens;
mod transform;
mod usage;
pub mod vision;
mod wire;
pub mod workspace;

pub use args::{parse_tool_call_arguments, repair_truncated_json};
pub use body::{CustomAuth, CustomEndpoint, OPENROUTER_ONLY_ENV, OllamaOptions, openrouter_only};
pub use breaker::{
    BreakerConfig, BreakerRegistry, BreakerStatus, CircuitOpenError, CircuitState, Clock,
};
pub use capabilities::{
    DetectedInputs, Detection, detect_inputs, detect_ollama_inputs, infer_inputs_from_family,
    upgrade_flags,
};
pub use client::{
    ChunkStream, Dialect, GEMINI_COMPAT_PATH, PreparedRequest, Provider, REDACTED, collect,
};
pub use cost::{
    CostEntry, Funding, PricingModel, UsageOptions, billable_tokens, cost_entry, estimate_cost,
    pick_pricing_model,
};
pub use failover::{complete_guarded, is_rate_limit, is_transport_failure, stream_guarded};
pub use leak::{
    coerce_deepseek_tool_choice, is_deepseek_reasoning_model, is_deepseek_template_leak,
    parse_dsml_tool_calls, strip_json_thinking_leak,
};
pub use octipus_core::{ClassifiedError, FailoverReason, RecoveryAction};
pub use prompt_cache::{
    CacheKeyPartitioner, CachePacing, CachePolicy, REQUESTS_PER_MINUTE_PER_KEY, cache_affinity_key,
    is_anthropic_family, prompt_cache_key, scope_kind,
};
pub use provider_settings::{
    ProviderControls, ProviderSettings, apply_provider_settings, provider_controls, strict_schema,
    supports_claude_structured_output, uses_prompt_cache_options,
};
pub use rate_limit::{
    Metrics, Priority, RateLimitConfig, RateLimitError, RateLimitManager, RateLimitOverrides,
    RateLimitStats, RateLimitToken, RpmStats, provider_defaults, request_priority,
};
pub use thinking::{
    ThinkingBudget, ThinkingLevel, adjust_max_tokens_for_thinking, supports_thinking,
};
pub use tokens::{estimate_tokens, truncate_lines_to_tokens, truncate_to_tokens};
pub use transform::{
    normalize_tool_call_id, sanitize_tool_messages, transform_messages_for_provider,
};
pub use usage::Usage;

use serde_json::{Map, Value};

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// What a [`Media`] attachment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Audio,
    /// A PDF, for the providers that read its pages.
    Document,
}

/// An image, audio clip or PDF a message shows the model (Node's `MediaRef`).
/// Only a request's copy carries `data` (base64); without it the message is
/// sent as its text alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub kind: MediaKind,
    pub mime_type: String,
    /// The workspace file it came from: what the model is told when the
    /// pixels are not sent. `None`: bytes a caller built for one request.
    pub path: Option<String>,
    pub data: Option<String>,
    /// A document's page count: what it costs a request depends on it.
    pub pages: Option<u32>,
}

/// One conversation message (Node's `AgentMessage`).
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// Calls an assistant message made.
    pub tool_calls: Vec<ToolCall>,
    /// The call a tool message answers.
    pub tool_call_id: Option<String>,
    /// The tool a tool message answers (Ollama's `tool_name`).
    pub name: Option<String>,
    /// Chain-of-thought a reasoning model returned, echoed back on later turns
    /// (`DeepSeek`, Mistral, Moonshot, ZAI).
    pub reasoning_content: Option<String>,
    /// Opaque provider payload echoed verbatim on the next turn (Gemini thought
    /// signatures, Anthropic content blocks, `OpenRouter` reasoning).
    pub provider_raw: Option<Map<String, Value>>,
    /// A system message that ends the install tier (an extra Anthropic breakpoint).
    pub cache_break: bool,
    pub media: Vec<Media>,
}

impl Message {
    pub(crate) fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            provider_raw: None,
            cache_break: false,
            media: Vec::new(),
        }
    }
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }
    #[must_use]
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls,
            ..Self::new(Role::Assistant, content)
        }
    }
    #[must_use]
    pub fn tool_result(call: &ToolCall, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(call.id.clone()),
            name: Some(call.name.clone()),
            ..Self::new(Role::Tool, content)
        }
    }
}

/// A tool offered to the model; `parameters` is its JSON Schema.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// `OpenAI` strict mode (`function.strict`; Anthropic `strict`).
    pub strict: bool,
}

/// Whether the model may, must or must not call a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
}

/// One chat completion call (Node's `CompletionOptions`, the fields a
/// provider reads).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// Defaults to `auto` when tools are offered.
    pub tool_choice: Option<ToolChoice>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// `Some(vec![])` is sent as an empty list where Node sends one.
    pub stop: Option<Vec<String>>,
    /// `{ "type": "text" | "json_object" }` or `{ "type": "json_schema", "json_schema": {...} }`.
    pub response_format: Option<Value>,
    /// Merged over the body last (Node's `extraBody`, `Object.assign`).
    pub extra_body: Map<String, Value>,
    pub cache_policy: Option<CachePolicy>,
    /// Logical conversation + clear generation (`root:<gen>`, `child:<role>`).
    pub cache_scope: Option<String>,
    pub cache_pacing: Option<CachePacing>,
    /// `Some(false)`: no breakpoint in the conversation history.
    pub history_cache: Option<bool>,
    /// Leading tools that are the same for every user of the install.
    pub shared_tool_count: Option<usize>,
    /// Tools sent `defer_loading` behind Anthropic's tool search.
    pub deferred_tools: Vec<String>,
    /// Routing / cache affinity (hashed before it is sent).
    pub session_id: Option<String>,
    pub user_id: Option<String>,
    /// Node's per-call `options.endpoint`: the Ollama instance to call instead
    /// of the provider's base URL.
    pub endpoint: Option<String>,
}

impl Request {
    /// Node's `responseFormat?.type`.
    pub(crate) fn response_type(&self) -> Option<&str> {
        self.response_format.as_ref()?.get("type")?.as_str()
    }
}

/// A tool call the model made; `arguments` is the parsed JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// A finished completion (Node's `CompletionResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    /// `stop`, `length`, `tool_calls`, ... (Anthropic stop reasons mapped onto these).
    pub finish_reason: String,
    pub usage: Usage,
    pub model: String,
    pub request_id: Option<String>,
    pub latency_ms: u64,
    /// The model's reasoning, where the provider returns it as text.
    pub reasoning_content: Option<String>,
    /// Payload to echo on the next turn ([`Message::provider_raw`]).
    pub provider_raw: Option<Map<String, Value>>,
}

/// A fragment of a streamed tool call. Arguments arrive in pieces; `id` is
/// empty when the provider sends none (fragments then belong to the last call
/// that carried a name).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCallDelta {
    pub id: String,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

/// One streamed event (Node's `StreamChunk`); any subset of fields is set.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamChunk {
    pub content: Option<String>,
    pub tool_call_delta: Option<ToolCallDelta>,
    pub usage: Option<Usage>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub finish_reason: Option<String>,
    /// A piece of reasoning; [`collect`] concatenates them.
    pub reasoning_content: Option<String>,
    /// Shallow-merged into the completion's `provider_raw` by [`collect`].
    pub provider_raw: Option<Map<String, Value>>,
}
