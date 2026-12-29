//! Serve AI models (`docs/PLUGIN-PACKAGES.md#model-providers`): the manifest
//! names a tool under `providers`, and Octipus calls it once per completion.
//! There is no streaming: the answer is sent whole.
//!
//! ```ignore
//! use octipus_plugin_sdk::{provider, serve};
//!
//! serve("acme", "1.0.0", &tools, |name, args, _host| match name {
//!     "complete" => provider::handle(args, |req| {
//!         // Ask your model (`octipus_plugin_sdk::fetch`), then:
//!         Ok(provider::Completion::text("..."))
//!     }),
//!     _ => Err(octipus_plugin_sdk::ToolError::new("Unknown tool")),
//! });
//! ```

use serde_json::{Map, Value, json};

use crate::{HttpResponse, ToolError};

/// Who said a [`Message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    /// The result of a tool call.
    Tool,
}

/// One message of the conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// The calls an assistant message made.
    pub tool_calls: Vec<ToolCall>,
    /// The call a tool message answers.
    pub tool_call_id: Option<String>,
    /// The tool a tool message answers for.
    pub name: Option<String>,
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// Its arguments as a JSON Schema.
    pub parameters: Value,
}

/// Whether the model may, must not or must call a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
}

/// A call of a tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// Pairs the call with its result; empty in a [`Completion`] to have the
    /// host make one.
    pub id: String,
    pub name: String,
    /// A JSON object.
    pub arguments: Value,
}

/// One completion Octipus asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    /// The provider's `id` in the manifest.
    pub provider: String,
    /// The model's `id` in the manifest.
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    /// `OpenAI`'s `response_format`, when the caller wants JSON.
    pub response_format: Option<Value>,
}

/// The tokens of one completion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// The whole prompt, cached tokens included.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
}

/// The model's answer: text, tool calls or both.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// The words of `OpenAI` (`stop`, `length`, `tool_calls`); `None`: from the calls.
    pub finish_reason: Option<String>,
    /// `None` when the model did not say.
    pub usage: Option<Usage>,
}

impl Completion {
    /// An answer of text alone.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: Some(content.into()),
            ..Self::default()
        }
    }
}

/// Why there is no completion. Octipus reads `status`, `code` and
/// `retry_after_seconds` as it does any provider's: a 429 backs off, a 401
/// does not retry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderError {
    pub message: String,
    /// The model's HTTP status.
    pub status: Option<u16>,
    pub code: Option<String>,
    pub retry_after_seconds: Option<u64>,
}

impl ProviderError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// The refusal in a non-2xx answer: its status, `retry-after` and the
    /// start of its body.
    #[must_use]
    pub fn http(response: &HttpResponse) -> Self {
        let body: String = String::from_utf8_lossy(&response.body)
            .chars()
            .take(500)
            .collect();
        Self {
            message: format!("The model answered {}: {body}", response.status),
            status: Some(response.status),
            code: None,
            retry_after_seconds: response.header("retry-after").and_then(|v| v.parse().ok()),
        }
    }
}

impl From<ProviderError> for ToolError {
    fn from(e: ProviderError) -> Self {
        let mut error = Map::new();
        error.insert("message".into(), e.message.into());
        if let Some(status) = e.status {
            error.insert("status".into(), status.into());
        }
        if let Some(code) = e.code {
            error.insert("code".into(), code.into());
        }
        if let Some(s) = e.retry_after_seconds {
            error.insert("retryAfterSeconds".into(), s.into());
        }
        Self::new(json!({ "error": error }).to_string())
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn call(v: &Value) -> ToolCall {
    ToolCall {
        id: str_of(v, "id").to_owned(),
        name: str_of(v, "name").to_owned(),
        arguments: v.get("arguments").cloned().unwrap_or_else(|| json!({})),
    }
}

impl CompletionRequest {
    /// The request in a provider tool's arguments.
    ///
    /// # Errors
    /// No model, or a message of an unknown role.
    pub fn from_arguments(args: &Value) -> Result<Self, ProviderError> {
        if str_of(args, "model").is_empty() {
            return Err(ProviderError::new("The request names no model"));
        }
        let messages = list(args, "messages")
            .iter()
            .map(|m| {
                let role = match str_of(m, "role") {
                    "system" => Role::System,
                    "user" => Role::User,
                    "assistant" => Role::Assistant,
                    "tool" => Role::Tool,
                    other => {
                        return Err(ProviderError::new(format!("Unknown role \"{other}\"")));
                    }
                };
                let optional = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_owned);
                Ok(Message {
                    role,
                    content: str_of(m, "content").to_owned(),
                    tool_calls: list(m, "toolCalls").iter().map(call).collect(),
                    tool_call_id: optional("toolCallId"),
                    name: optional("name"),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            provider: str_of(args, "provider").to_owned(),
            model: str_of(args, "model").to_owned(),
            messages,
            tools: list(args, "tools")
                .iter()
                .map(|t| Tool {
                    name: str_of(t, "name").to_owned(),
                    description: str_of(t, "description").to_owned(),
                    parameters: t.get("parameters").cloned().unwrap_or_else(|| json!({})),
                })
                .collect(),
            tool_choice: match str_of(args, "toolChoice") {
                "none" => ToolChoice::None,
                "required" => ToolChoice::Required,
                _ => ToolChoice::Auto,
            },
            max_tokens: args.get("maxTokens").and_then(Value::as_u64),
            temperature: args.get("temperature").and_then(Value::as_f64),
            top_p: args.get("topP").and_then(Value::as_f64),
            stop: list(args, "stop")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            response_format: args.get("responseFormat").cloned(),
        })
    }
}

impl Completion {
    /// The tool result Octipus reads.
    #[must_use]
    pub fn to_result(&self) -> Value {
        let mut out = Map::new();
        if let Some(c) = &self.content {
            out.insert("content".into(), c.clone().into());
        }
        if !self.tool_calls.is_empty() {
            out.insert(
                "toolCalls".into(),
                self.tool_calls
                    .iter()
                    .map(|c| json!({ "id": c.id, "name": c.name, "arguments": c.arguments }))
                    .collect(),
            );
        }
        if let Some(r) = &self.finish_reason {
            out.insert("finishReason".into(), r.clone().into());
        }
        if let Some(u) = self.usage {
            out.insert(
                "usage".into(),
                json!({
                    "inputTokens": u.input_tokens,
                    "outputTokens": u.output_tokens,
                    "cachedInputTokens": u.cached_input_tokens,
                    "reasoningTokens": u.reasoning_tokens,
                }),
            );
        }
        Value::Object(out)
    }
}

/// Answer a provider tool's call with `complete`.
///
/// # Errors
/// The [`ProviderError`] of the request or of `complete`, as the tool's refusal.
pub fn handle(
    args: &Value,
    complete: impl FnOnce(CompletionRequest) -> Result<Completion, ProviderError>,
) -> Result<Value, ToolError> {
    let request = CompletionRequest::from_arguments(args)?;
    Ok(complete(request)?.to_result())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_read_and_an_answer_written() {
        let args = json!({
            "provider": "acme", "model": "large", "maxTokens": 8,
            "messages": [
                { "role": "user", "content": "add" },
                { "role": "assistant", "content": "",
                  "toolCalls": [{ "id": "c1", "name": "add", "arguments": { "a": 1 } }] },
                { "role": "tool", "content": "2", "toolCallId": "c1", "name": "add" },
            ],
            "tools": [{ "name": "add", "description": "Add", "parameters": { "type": "object" } }],
            "toolChoice": "required",
        });
        let out = handle(&args, |req| {
            assert_eq!(req.model, "large");
            assert_eq!(req.tool_choice, ToolChoice::Required);
            assert_eq!(req.messages[1].tool_calls[0].arguments, json!({ "a": 1 }));
            assert_eq!(req.messages[2].tool_call_id.as_deref(), Some("c1"));
            Ok(Completion {
                tool_calls: req.messages[1].tool_calls.clone(),
                usage: Some(Usage {
                    input_tokens: 3,
                    output_tokens: 1,
                    ..Usage::default()
                }),
                ..Completion::default()
            })
        })
        .unwrap();
        assert_eq!(out["toolCalls"][0]["name"], "add");
        assert_eq!(out["usage"]["inputTokens"], 3);
    }

    #[test]
    fn an_error_keeps_its_status_and_wait() {
        let refused = ProviderError::http(&HttpResponse {
            status: 429,
            headers: vec![("retry-after".into(), "7".into())],
            body: b"slow down".to_vec(),
        });
        let text = ToolError::from(refused).message;
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["status"], 429);
        assert_eq!(value["error"]["retryAfterSeconds"], 7);
        let bad = handle(&json!({}), |_| Ok(Completion::text("x"))).unwrap_err();
        assert!(bad.message.contains("names no model"));
    }
}
