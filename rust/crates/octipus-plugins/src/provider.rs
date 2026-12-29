//! The wire format of a model a plugin provides
//! (`docs/PLUGIN-PACKAGES.md#model-providers`): one call of the provider's
//! tool per completion, the request as its arguments, the completion as the
//! JSON text of its result. There is no streaming: a plugin's transport
//! carries one whole answer.

use std::time::Duration;

use octipus_core::classification::{RawError, classify};
use octipus_models::registry::PluginModel;
use octipus_models::{
    ClassifiedError, Completion, FailoverReason, RecoveryAction, Request, ToolCall, ToolChoice,
    Usage, parse_tool_call_arguments,
};
use serde_json::{Map, Value, json};

use crate::PluginError;

/// The wall clock of one completion of a `wasm` provider (a `package` one has
/// its own `server.requestTimeoutMs`).
pub const TIMEOUT: Duration = Duration::from_mins(10);

/// The context window and output limit of a model that declares none.
const CONTEXT_WINDOW: i32 = 128_000;
const MAX_TOKENS: i32 = 8_192;

/// What a turn is told of a server that broke.
const BROKEN: &str = "the plugin's server failed; an administrator finds why in the server log";

/// The models `manifest` declares, each with the highest protection level
/// (`max_protection`) its package may receive.
#[must_use]
pub fn declared_models(manifest: &Value, max_protection: u8) -> Vec<PluginModel> {
    list(manifest, "providers")
        .iter()
        .flat_map(|p| {
            list(p, "models").iter().filter_map(move |m| {
                let number = |k: &str, default: i32| {
                    m.get(k)
                        .and_then(Value::as_i64)
                        .and_then(|n| i32::try_from(n).ok())
                        .unwrap_or(default)
                };
                Some(PluginModel {
                    provider: p.get("id")?.as_str()?.to_owned(),
                    id: m.get("id")?.as_str()?.to_owned(),
                    context_window: number("contextWindow", CONTEXT_WINDOW),
                    max_tokens: number("maxTokens", MAX_TOKENS),
                    supports_tools: m.get("tools") != Some(&Value::Bool(false)),
                    max_protection,
                })
            })
        })
        .collect()
}

/// The provider tools of `manifest`: the host's to call, never an agent's.
#[must_use]
pub fn tools(manifest: &Value) -> Vec<&str> {
    list(manifest, "providers")
        .iter()
        .filter_map(|p| p.get("tool")?.as_str())
        .collect()
}

/// The tool that serves the declared provider `provider`.
#[must_use]
pub fn tool_of<'a>(manifest: &'a Value, provider: &str) -> Option<&'a str> {
    list(manifest, "providers")
        .iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(provider))?
        .get("tool")?
        .as_str()
}

/// The problem of a server that does not offer a declared provider tool.
#[must_use]
pub fn missing_tool(manifest: &Value, offered: &[Value]) -> Option<String> {
    tools(manifest)
        .into_iter()
        .find(|tool| {
            !offered
                .iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some(*tool))
        })
        .map(|tool| format!("The server does not offer the provider tool \"{tool}\""))
}

fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The provider tool's arguments for `req`, asked of `model` of the declared
/// provider `provider`.
#[must_use]
pub fn arguments(provider: &str, model: &str, req: &Request) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let mut o = Map::new();
            o.insert("role".into(), m.role.as_str().into());
            o.insert("content".into(), m.content.clone().into());
            if !m.tool_calls.is_empty() {
                o.insert(
                    "toolCalls".into(),
                    m.tool_calls
                        .iter()
                        .map(|c| json!({ "id": c.id, "name": c.name, "arguments": c.arguments }))
                        .collect(),
                );
            }
            if let Some(id) = &m.tool_call_id {
                o.insert("toolCallId".into(), id.clone().into());
            }
            if let Some(name) = &m.name {
                o.insert("name".into(), name.clone().into());
            }
            Value::Object(o)
        })
        .collect();
    let mut out = Map::new();
    out.insert("provider".into(), provider.into());
    out.insert("model".into(), model.into());
    out.insert("messages".into(), messages.into());
    if !req.tools.is_empty() {
        out.insert(
            "tools".into(),
            req.tools
                .iter()
                .map(|t| {
                    json!({ "name": t.name, "description": t.description, "parameters": t.parameters })
                })
                .collect(),
        );
        let choice = match req.tool_choice.unwrap_or(ToolChoice::Auto) {
            ToolChoice::Auto => "auto",
            ToolChoice::None => "none",
            ToolChoice::Required => "required",
        };
        out.insert("toolChoice".into(), choice.into());
    }
    if let Some(n) = req.max_tokens {
        out.insert("maxTokens".into(), n.into());
    }
    if let Some(t) = req.temperature {
        out.insert("temperature".into(), t.into());
    }
    if let Some(p) = req.top_p {
        out.insert("topP".into(), p.into());
    }
    if let Some(stop) = &req.stop {
        out.insert("stop".into(), stop.clone().into());
    }
    if let Some(f) = &req.response_format {
        out.insert("responseFormat".into(), f.clone());
    }
    Value::Object(out)
}

/// A failure of the call itself (the runtime, not the provider's answer).
/// The words a program left when it broke are for the log: any turn that uses
/// the model gets this error, also one of a shared space.
#[must_use]
pub fn failed(hint: &str, error: &PluginError) -> ClassifiedError {
    let (message, code) = match error {
        PluginError::Crashed(_) | PluginError::Protocol(_) | PluginError::Engine(_) => {
            let said = octipus_tools::mcp_client::without_secrets(&error.to_string());
            tracing::error!(plugin = hint, %said, "The server of a plugin's model failed");
            (BROKEN.to_owned(), "")
        }
        PluginError::Timeout(_) => (error.to_string(), "ETIMEDOUT"),
        _ => (error.to_string(), ""),
    };
    classify(
        &RawError {
            message: format!("{hint}: {message}"),
            code: code.to_owned(),
            status: None,
            retry_after_ms: None,
        },
        Some(hint),
    )
}

/// The completion in the tool result `result` of the model `model`.
///
/// # Errors
/// The provider's error (`isError`: a text, or
/// `{"error": {message, status, code, retryAfterSeconds}}`), classified as
/// any provider's is; or an answer that is not a completion.
pub fn completion(hint: &str, model: &str, result: &Value) -> Result<Completion, ClassifiedError> {
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if result.get("isError") == Some(&Value::Bool(true)) {
        let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let error = &parsed["error"];
        let raw = RawError {
            message: format!(
                "{hint}: {}",
                error["message"].as_str().unwrap_or(if text.is_empty() {
                    "the provider refused without saying why"
                } else {
                    text
                })
            ),
            code: error["code"].as_str().unwrap_or_default().to_owned(),
            status: error["status"].as_u64().and_then(|s| u16::try_from(s).ok()),
            retry_after_ms: error["retryAfterSeconds"]
                .as_u64()
                .map(|s| s.saturating_mul(1000)),
        };
        return Err(classify(&raw, Some(hint)));
    }
    let invalid = |why: &str| {
        ClassifiedError::new(
            FailoverReason::AbortFatal,
            RecoveryAction::Abort,
            format!("{hint}: the plugin did not answer with a completion: {why}"),
        )
        .with_provider(hint)
    };
    let body: Value =
        serde_json::from_str(text).map_err(|e| invalid(&format!("not JSON ({e})")))?;
    let Some(body) = body.as_object() else {
        return Err(invalid("not a JSON object"));
    };
    let content = match body.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid("content is not a string")),
    };
    let calls = match body.get("toolCalls") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(a)) => a.as_slice(),
        Some(_) => return Err(invalid("toolCalls is not a list")),
    };
    if content.is_none() && calls.is_empty() {
        return Err(invalid("it has neither content nor toolCalls"));
    }
    let mut tool_calls = Vec::with_capacity(calls.len());
    for call in calls {
        let Some(name) = call["name"].as_str().filter(|n| !n.is_empty()) else {
            return Err(invalid("a tool call has no name"));
        };
        let arguments = match &call["arguments"] {
            Value::Null => json!({}),
            Value::String(raw) => parse_tool_call_arguments(raw, name, hint)?,
            v @ Value::Object(_) => v.clone(),
            _ => return Err(invalid("a tool call's arguments are not an object")),
        };
        tool_calls.push(ToolCall {
            id: call["id"].as_str().filter(|id| !id.is_empty()).map_or_else(
                || format!("call_{}", uuid::Uuid::new_v4().simple()),
                str::to_owned,
            ),
            name: name.to_owned(),
            arguments,
        });
    }
    let finish_reason = body
        .get("finishReason")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
        .map_or_else(
            || {
                if tool_calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                }
                .to_owned()
            },
            str::to_owned,
        );
    Ok(Completion {
        content: content.unwrap_or_default(),
        tool_calls,
        finish_reason,
        usage: usage(body.get("usage")),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_owned(),
        request_id: None,
        latency_ms: 0,
        reasoning_content: None,
        provider_raw: None,
    })
}

/// The most tokens one call of a plugin may report: its word is all there is,
/// and the counts are added up and stored as int4.
const MAX_COUNT: u64 = 100_000_000;

/// `inputTokens` is the whole prompt; the cache counts are parts of it.
fn usage(raw: Option<&Value>) -> Usage {
    let Some(raw) = raw.filter(|r| r.is_object()) else {
        return Usage::default();
    };
    let count = |k: &str| raw.get(k).and_then(Value::as_u64).map(|n| n.min(MAX_COUNT));
    let cache_read = count("cachedInputTokens").filter(|n| *n > 0);
    let cache_write = count("cacheWriteTokens").unwrap_or_default();
    let input = count("inputTokens")
        .unwrap_or_default()
        .max(cache_read.unwrap_or_default().saturating_add(cache_write))
        .min(MAX_COUNT);
    let output = count("outputTokens").unwrap_or_default();
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input.saturating_add(output),
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_write,
        reasoning_tokens: count("reasoningTokens").unwrap_or_default(),
        reported_cost: None,
        available: true,
    }
}

#[cfg(test)]
mod tests {
    use octipus_models::{Message, ToolSpec};

    use super::*;

    fn ok(body: &Value) -> Value {
        json!({ "content": [{ "type": "text", "text": body.to_string() }] })
    }

    #[test]
    fn the_last_words_of_a_server_stay_in_the_log() {
        let said = "no answer: Traceback: key sk-live-0123456789abcdef";
        for error in [
            PluginError::Crashed(said.into()),
            PluginError::Protocol(said.into()),
        ] {
            let error = failed("plugin:acme", &error).to_string();
            assert!(
                error.contains(BROKEN) && !error.contains("Traceback"),
                "{error}"
            );
        }
        let slow = failed("plugin:acme", &PluginError::Timeout(TIMEOUT)).to_string();
        assert!(slow.contains("did not answer within"), "{slow}");
    }

    #[test]
    fn a_request_carries_messages_tools_and_calls() {
        let call = ToolCall {
            id: "c1".into(),
            name: "add".into(),
            arguments: json!({ "a": 1 }),
        };
        let req = Request {
            messages: vec![
                Message::system("be brief"),
                Message::user("add"),
                Message::assistant("", vec![call.clone()]),
                Message::tool_result(&call, "2"),
            ],
            tools: vec![ToolSpec {
                name: "add".into(),
                description: "Add".into(),
                parameters: json!({ "type": "object" }),
                strict: true,
            }],
            max_tokens: Some(64),
            ..Request::default()
        };
        assert_eq!(
            arguments("acme", "large", &req),
            json!({
                "provider": "acme", "model": "large",
                "messages": [
                    { "role": "system", "content": "be brief" },
                    { "role": "user", "content": "add" },
                    { "role": "assistant", "content": "",
                      "toolCalls": [{ "id": "c1", "name": "add", "arguments": { "a": 1 } }] },
                    { "role": "tool", "content": "2", "toolCallId": "c1", "name": "add" },
                ],
                "tools": [{ "name": "add", "description": "Add", "parameters": { "type": "object" } }],
                "toolChoice": "auto", "maxTokens": 64,
            })
        );
    }

    #[test]
    fn a_completion_is_read_with_its_tool_calls_and_usage() {
        let done = completion(
            "plugin:x",
            "large",
            &ok(&json!({
                "toolCalls": [{ "name": "add", "arguments": "{\"a\":1}" }],
                "usage": { "inputTokens": 10, "outputTokens": 3, "cachedInputTokens": 4 },
            })),
        )
        .unwrap();
        assert_eq!(done.finish_reason, "tool_calls");
        assert_eq!(done.model, "large");
        assert_eq!(done.tool_calls[0].arguments, json!({ "a": 1 }));
        assert!(done.tool_calls[0].id.starts_with("call_"));
        assert_eq!(done.usage.total_tokens, 13);
        assert_eq!(done.usage.cache_read_tokens, Some(4));
        assert!(done.usage.available);
    }

    #[test]
    fn errors_are_classified_and_junk_refused() {
        let refused = |text: &str| {
            completion(
                "plugin:x",
                "m",
                &json!({ "isError": true, "content": [{ "type": "text", "text": text }] }),
            )
            .unwrap_err()
        };
        let limited =
            refused(r#"{"error":{"message":"slow down","status":429,"retryAfterSeconds":7}}"#);
        assert_eq!(limited.status, Some(429));
        assert_eq!(limited.retry_after_ms, Some(7000));
        assert!(limited.message.contains("slow down"));
        assert!(refused("boom").message.contains("boom"));
        for junk in [
            json!("text"),
            json!({}),
            json!({ "content": 1 }),
            json!({ "toolCalls": [{ "arguments": {} }] }),
        ] {
            let e = completion("plugin:x", "m", &ok(&junk)).unwrap_err();
            assert_eq!(e.recovery, RecoveryAction::Abort, "{junk}");
        }
    }
}

#[cfg(test)]
mod usage_tests {
    use serde_json::json;

    #[test]
    fn token_counts_a_plugin_makes_up_stay_storable() {
        let u = super::usage(Some(&json!({
            "inputTokens": u64::MAX, "outputTokens": u64::MAX,
            "cachedInputTokens": u64::MAX, "cacheWriteTokens": u64::MAX,
            "reasoningTokens": u64::MAX,
        })));
        // `cost_log` keeps them as int4, and billing adds them up.
        for n in [
            u.input_tokens,
            u.output_tokens,
            u.total_tokens,
            u.cache_read_tokens.unwrap(),
            u.cache_creation_tokens,
            u.reasoning_tokens,
        ] {
            assert!(i32::try_from(n).is_ok(), "{n}");
        }
    }
}
