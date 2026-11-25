//! Model provider clients for the Octipus Rust backend.
//!
//! Every provider in `src/models/providers` speaks one of three wire dialects
//! ([`Dialect`]): OpenAI-compatible chat completions (`openai`, `gemini`,
//! `deepseek`, `mistral`, `grok`, `openrouter`, `moonshot`, `zai`, `meta`,
//! `litellm`, Ollama `/v1`, custom endpoints), Anthropic Messages, or Ollama's
//! native `/api/chat`.
//! [`Provider`] sends a [`Request`] in its dialect, either whole
//! ([`Provider::complete`]) or streamed ([`Provider::stream`], SSE or NDJSON),
//! and [`collect`] folds a stream into the [`Completion`] `complete` returns,
//! assembling tool calls from their argument fragments. Every failure is a
//! [`ClassifiedError`] (`FailoverReason` + `RecoveryAction`).

mod args;
mod client;
mod usage;
mod wire;

pub use args::{parse_tool_call_arguments, repair_truncated_json};
pub use client::{ChunkStream, Dialect, Provider, collect};
pub use octipus_core::{ClassifiedError, FailoverReason, RecoveryAction};
pub use usage::Usage;

use serde_json::Value;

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

/// One conversation message (text content; media parts are not ported yet).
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
}

impl Message {
    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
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
}

/// Whether the model may, must or must not call a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
}

/// One chat completion call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// Defaults to `auto` when tools are offered.
    pub tool_choice: Option<ToolChoice>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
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
}
