//! An example model provider (`docs/PLUGIN-PACKAGES.md#model-providers`).
//!
//! The service it talks to is made up, and deliberately not `OpenAI`- or
//! Anthropic-compatible: an endpoint that is needs no plugin, Octipus takes it
//! as a custom provider. Replace [`request_body`] and [`completion`] with
//! your API's shapes.
//!
//! `POST <base_url>/v1/generate` with
//! `{model, turns: [{speaker, text, calls?, answers?}], functions?, mustCall?, limit?}`
//! answers `{output: {text?, calls?: [{callId, function, input}]}, cutOff?, tokens: {in, out}}`.

use octipus_plugin_sdk::provider::{
    self, Completion, CompletionRequest, ProviderError, Role, ToolCall, ToolChoice, Usage,
};
use octipus_plugin_sdk::{ToolError, fetch, secret, serve, setting};
use serde_json::{Map, Value, json};

const DEFAULT_URL: &str = "https://llm.example.com";

fn main() {
    let tools = json!([{
        "name": "complete",
        "description": "One completion by an example model",
        "inputSchema": { "type": "object" },
    }]);
    serve(
        "example-provider",
        env!("CARGO_PKG_VERSION"),
        &tools,
        |name, args, _host| match name {
            "complete" => provider::handle(args, |request| complete(&request)),
            _ => Err(ToolError::new(format!("Unknown tool {name}"))),
        },
    );
}

fn complete(request: &CompletionRequest) -> Result<Completion, ProviderError> {
    let Some(key) = secret("EXAMPLE_API_KEY") else {
        return Err(ProviderError {
            status: Some(401),
            ..ProviderError::new("The API key is not set: configure the Example provider plugin")
        });
    };
    let base = setting("base_url").unwrap_or_else(|| DEFAULT_URL.to_owned());
    let url = format!("{}/v1/generate", base.trim_end_matches('/'));
    let authorization = format!("Bearer {key}");
    let response = fetch(
        "POST",
        &url,
        &[
            ("authorization", &authorization),
            ("content-type", "application/json"),
        ],
        Some(request_body(request).to_string().as_bytes()),
    )
    .map_err(|e| ProviderError::new(format!("{url} could not be reached: {e}")))?;
    if !(200..300).contains(&response.status) {
        return Err(ProviderError::http(&response));
    }
    let body: Value = serde_json::from_slice(&response.body)
        .map_err(|e| ProviderError::new(format!("The service did not answer JSON: {e}")))?;
    completion(&body)
}

/// The service's request for `request`.
fn request_body(request: &CompletionRequest) -> Value {
    let turns: Vec<Value> = request
        .messages
        .iter()
        .map(|m| {
            let speaker = match m.role {
                Role::System => "instructions",
                Role::User => "person",
                Role::Assistant => "model",
                Role::Tool => "function",
            };
            let mut turn = Map::new();
            turn.insert("speaker".into(), speaker.into());
            turn.insert("text".into(), m.content.clone().into());
            if !m.tool_calls.is_empty() {
                turn.insert(
                    "calls".into(),
                    m.tool_calls
                        .iter()
                        .map(
                            |c| json!({ "callId": c.id, "function": c.name, "input": c.arguments }),
                        )
                        .collect(),
                );
            }
            if let Some(id) = &m.tool_call_id {
                turn.insert("answers".into(), id.clone().into());
            }
            Value::Object(turn)
        })
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), request.model.clone().into());
    body.insert("turns".into(), turns.into());
    if !request.tools.is_empty() && request.tool_choice != ToolChoice::None {
        body.insert(
            "functions".into(),
            request
                .tools
                .iter()
                .map(|t| json!({ "name": t.name, "about": t.description, "input": t.parameters }))
                .collect(),
        );
        body.insert(
            "mustCall".into(),
            (request.tool_choice == ToolChoice::Required).into(),
        );
    }
    if let Some(n) = request.max_tokens {
        body.insert("limit".into(), n.into());
    }
    Value::Object(body)
}

/// The completion in the service's answer `body`.
fn completion(body: &Value) -> Result<Completion, ProviderError> {
    let Some(output) = body.get("output") else {
        return Err(ProviderError::new("The service's answer has no output"));
    };
    let tool_calls: Vec<ToolCall> = output["calls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|c| ToolCall {
            id: c["callId"].as_str().unwrap_or_default().to_owned(),
            name: c["function"].as_str().unwrap_or_default().to_owned(),
            arguments: c["input"].clone(),
        })
        .collect();
    let count = |k: &str| body["tokens"][k].as_u64().unwrap_or_default();
    Ok(Completion {
        content: output["text"].as_str().map(str::to_owned),
        tool_calls,
        finish_reason: (body["cutOff"] == true).then(|| "length".to_owned()),
        usage: body.get("tokens").map(|_| Usage {
            input_tokens: count("in"),
            output_tokens: count("out"),
            ..Usage::default()
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_answers_are_translated() {
        let request = CompletionRequest::from_arguments(&json!({
            "model": "example-large",
            "messages": [{ "role": "user", "content": "add 2 and 3" }],
            "tools": [{ "name": "add", "description": "Add", "parameters": { "type": "object" } }],
            "toolChoice": "auto",
            "maxTokens": 9,
        }))
        .unwrap();
        assert_eq!(
            request_body(&request),
            json!({
                "model": "example-large",
                "turns": [{ "speaker": "person", "text": "add 2 and 3" }],
                "functions": [{ "name": "add", "about": "Add", "input": { "type": "object" } }],
                "mustCall": false,
                "limit": 9,
            })
        );
        let done = completion(&json!({
            "output": { "calls": [{ "callId": "1", "function": "add", "input": { "a": 2 } }] },
            "tokens": { "in": 5, "out": 2 },
        }))
        .unwrap();
        assert_eq!(done.tool_calls[0].name, "add");
        assert_eq!(done.usage.unwrap().input_tokens, 5);
        assert!(completion(&json!({})).is_err());
    }
}
