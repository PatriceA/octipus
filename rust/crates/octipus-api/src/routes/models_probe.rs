//! Admin connection tests and the live tool-call/JSON capability gate.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{
    Completion, CustomEndpoint, Dialect, Message, Provider, Request, ToolSpec, js,
};
use serde_json::{Value, json};

use super::{
    PERSONAL_ROW_REFUSAL, admin, denied, provider_discovery,
    providers::{Install, custom_api_key, fetch_error},
};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::{notes::body_object, onboarding::summary, settings};

fn failure(message: impl Into<String>) -> Value {
    json!({"success": false, "error": message.into()})
}

fn reply_text(content: &str, via_proxy: bool) -> Value {
    let end = js::utf16_to_byte(content, 100);
    let from = if via_proxy { " via LiteLLM" } else { "" };
    json!({"success": true, "message": format!("Model responded{from}: \"{}\"", &content[..end])})
}

async fn proxy(
    install: &Install<'_>,
    provider: &str,
    model: &str,
    listed: bool,
) -> Result<Option<Value>, String> {
    let (base, key) = install.litellm().await.map_err(|e| e.to_string())?;
    if key.is_empty() && !listed {
        return Ok(Some(failure(format!(
            "No direct provider or LiteLLM proxy configured for \"{provider}\""
        ))));
    }
    let base = base.trim_end_matches('/');
    let client = reqwest::Client::new();
    if listed {
        let req = client
            .get(format!("{base}/v1/models"))
            .timeout(Duration::from_secs(3));
        let req = if key.is_empty() {
            req
        } else {
            req.bearer_auth(&key)
        };
        let found = match req.send().await {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .ok()
                .and_then(|b| {
                    b["data"]
                        .as_array()
                        .map(|rows| rows.iter().any(|m| m["id"] == model))
                })
                .unwrap_or(false),
            _ => false,
        };
        if !found {
            return Ok(None);
        }
    }
    let req = client.post(format!("{base}/v1/chat/completions")).timeout(Duration::from_secs(30))
        .json(&json!({"model":model, "messages":[{"role":"user","content":"Say ok"}], "max_tokens":5}));
    let req = if key.is_empty() {
        req
    } else {
        req.bearer_auth(&key)
    };
    let res = match req.send().await {
        Ok(r) => r,
        Err(_) if listed => return Ok(None),
        Err(_) => {
            return Ok(Some(failure(format!(
                "Cannot reach LiteLLM proxy at {base}"
            ))));
        }
    };
    let status = res.status();
    let body = res.json::<Value>().await.unwrap_or_default();
    if status.is_success() {
        Ok(Some(reply_text(
            body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or_default(),
            true,
        )))
    } else {
        Ok(Some(failure(
            body["error"]["message"].as_str().map_or_else(
                || format!("LiteLLM returned {}", status.as_u16()),
                str::to_owned,
            ),
        )))
    }
}

async fn ollama(
    install: &Install<'_>,
    model: &str,
    endpoint: Option<&str>,
) -> Result<Value, String> {
    if endpoint.is_none()
        && let Some(reply) = proxy(install, "ollama", model, true).await?
    {
        return Ok(reply);
    }
    let config = install
        .setting("ollama.url")
        .await
        .map_err(|e| e.to_string())?;
    let base = endpoint
        .or(config.as_deref())
        .unwrap_or("http://localhost:11434")
        .trim_end_matches('/');
    let client = reqwest::Client::new();
    let tags = client
        .get(format!("{base}/api/tags"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| fetch_error(&e))?;
    if !tags.status().is_success() {
        return Ok(failure(format!("Cannot reach Ollama at {base}")));
    }
    let tags = tags.json::<Value>().await.map_err(|e| e.to_string())?;
    let available: Vec<&str> = tags["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["name"].as_str())
        .collect();
    let Some(actual) = available.iter().find(|m| {
        **m == model
            || m.strip_prefix(model)
                .is_some_and(|tail| tail.starts_with(':'))
            || m.trim_end_matches(":latest") == model.trim_end_matches(":latest")
    }) else {
        let names = if available.is_empty() {
            "none".into()
        } else {
            available.join(", ")
        };
        return Ok(failure(format!(
            "Model \"{model}\" not found on Ollama. Available: {names}"
        )));
    };
    let res = client.post(format!("{base}/api/chat")).timeout(Duration::from_secs(30))
        .json(&json!({"model":actual, "messages":[{"role":"user","content":"Say ok"}], "stream":false, "options":{"num_predict":5}}))
        .send().await.map_err(|e| fetch_error(&e))?;
    if !res.status().is_success() {
        return Ok(failure(format!(
            "Ollama returned {} when testing model",
            res.status().as_u16()
        )));
    }
    let reply: Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(reply_text(
        reply["message"]["content"].as_str().unwrap_or_default(),
        false,
    ))
}

fn custom_dialect(name: &str) -> Option<Dialect> {
    match name {
        "custom-openai" => Some(Dialect::OpenAi),
        "custom-anthropic" => Some(Dialect::Anthropic),
        "custom-gemini" => Some(Dialect::Gemini),
        _ => None,
    }
}

async fn client(
    install: &Install<'_>,
    provider: &str,
    row: Option<&ModelConfigRow>,
    owner: &str,
) -> Result<Provider, String> {
    if provider == "vertex" {
        return crate::routes::health_checker::Probes::new(install.state)
            .await
            .map_err(|e| e.to_string())?
            .vertex_client()
            .await;
    }
    if provider == "litellm" {
        let (base, key) = install.litellm().await.map_err(|e| e.to_string())?;
        let base = base.trim_end_matches('/');
        let base = if base.ends_with("/v1") {
            base.into()
        } else {
            format!("{base}/v1")
        };
        return Provider::new("litellm", Dialect::OpenAi, base, Some(key))
            .map_err(|e| e.to_string());
    }
    if let Some(dialect) = custom_dialect(provider) {
        let row = row.ok_or("Missing custom model config")?;
        let endpoint = row
            .endpoint
            .as_deref()
            .ok_or("Endpoint URL is required for custom providers")?;
        let reference = row.api_key_ref.as_deref();
        let key = custom_api_key(install.state, reference, owner).await;
        return Provider::new(provider, dialect, endpoint, key)
            .map(|p| {
                p.with_custom(CustomEndpoint::from_metadata(
                    &row.metadata["customProvider"],
                ))
            })
            .map_err(|e| e.to_string());
    }
    let (dialect, base) = Provider::preset(provider)
        .ok_or_else(|| format!("Provider '{provider}' does not support chat completions"))?;
    let mut credential = None;
    let mut base = base.to_owned();
    if provider == "ollama" {
        if let Some(url) = row.and_then(|r| r.endpoint.as_ref()).cloned().or(install
            .setting("ollama.url")
            .await
            .map_err(|e| e.to_string())?)
        {
            base = url;
        } else {
            return Err("Ollama URL not configured".into());
        }
    } else if let Some((_, _, var, vault)) = provider_discovery::vendor(provider) {
        credential = provider_discovery::key(install, "system", var, vault).await;
        if credential.is_none() {
            return Err(format!(
                "{provider} API key is not configured. Add it on the Secrets page."
            ));
        }
        let override_var = match provider {
            "zai" => Some("ZAI_BASE_URL"),
            "moonshot" => Some("MOONSHOT_BASE_URL"),
            "meta" => Some("META_BASE_URL"),
            _ => None,
        };
        if let Some(url) = override_var.and_then(|var| provider_discovery::env(install.state, var))
        {
            base = url;
        }
    }
    if let Some(reference) = row
        .and_then(|r| r.api_key_ref.as_deref())
        .filter(|r| !r.is_empty())
    {
        credential = custom_api_key(install.state, Some(reference), owner).await;
    }
    Provider::new(provider, dialect, base, credential).map_err(|e| e.to_string())
}

/// The chat provider of a row `provider_for`'s presets miss: vertex,
/// litellm, custom-gemini, and an Ollama row without an endpoint (the
/// install's `ollama.url`), as the probe builds it.
pub(crate) async fn chat_client(
    state: &AppState,
    row: &ModelConfigRow,
) -> Result<Provider, String> {
    let owner = row.owner_user_id.as_deref().unwrap_or("system");
    client(&Install { state }, &row.provider, Some(row), owner).await
}

/// The model id a request names (vertex strips its publisher prefix).
pub(crate) fn chat_model_id(row: &ModelConfigRow) -> String {
    request_model(&row.provider, &row.model_id)
}

fn request_model(provider: &str, model: &str) -> String {
    if provider != "vertex" {
        return model.to_owned();
    }
    let stripped = match model.split_once('/') {
        Some((head, tail))
            if head.eq_ignore_ascii_case("vertex") || head.eq_ignore_ascii_case("vertex_ai") =>
        {
            tail
        }
        _ => model,
    };
    if stripped.contains('/') {
        stripped.into()
    } else {
        format!("google/{stripped}")
    }
}

async fn complete(client: &Provider, request: &Request) -> Result<Completion, String> {
    tokio::time::timeout(Duration::from_secs(30), client.complete(request))
        .await
        .map_err(|_| "Test timed out after 30000ms".to_owned())?
        .map_err(|e| e.to_string())
}

/// What chat does with a CLI row: the binary check, then one real completion
/// through the agent path's `KeyedProvider` (a detected binary alone said
/// nothing of a login or a spawn that fails).
async fn cli_connection(state: &Arc<AppState>, model: &str) -> Result<Value, String> {
    let Some(tool) = octipus_tools::cli_agent::worker::cli_tool_for(model) else {
        return Ok(failure(format!("No CLI tool found for model \"{model}\"")));
    };
    let ctx = settings::ctx(state).await.map_err(|e| e.to_string())?;
    if summary::cli_binary(&ctx, tool.name).await.is_none() {
        return Ok(failure(format!(
            "CLI tool \"{}\" is not installed on this system",
            tool.name
        )));
    }
    let req = Request {
        model: model.to_owned(),
        messages: vec![Message::user("Say ok")],
        ..Request::default()
    };
    // ponytail: a personal CLI row's owner login is not probed here (chat
    // refuses personal CLI rows too, so this matches it).
    let chat = crate::agent_host::KeyedProvider::new(
        state,
        crate::agent_host::raw_row("cli", model),
        Content::unprotected(),
    );
    Ok(
        match tokio::time::timeout(
            Duration::from_mins(1),
            octipus_agent::ChatModel::complete(&chat, &req),
        )
        .await
        {
            Ok(Ok(done)) => reply_text(&done.content, false),
            Ok(Err(e)) => failure(format!("Direct cli test failed: {}", e.message)),
            Err(_) => failure("Test timed out after 60000ms"),
        },
    )
}

fn keyless_local(provider: &str, endpoint: &str, meta: &Value) -> bool {
    provider == "custom-openai"
        && super::engine_port(endpoint).is_some()
        && meta["customProvider"] == json!({"auth":{"type":"bearer"}})
}

async fn test_connection(
    state: &Arc<AppState>,
    user: &str,
    provider: &str,
    model: &str,
    endpoint: Option<&str>,
    reference: Option<&str>,
    meta: &Value,
) -> Result<Value, String> {
    let install = Install { state };
    let mut max = 5;
    let client = match provider {
        "ollama" => return ollama(&install, model, endpoint).await,
        "cli" => return cli_connection(state, model).await,
        "plugin" => {
            return Ok(failure(
                "A plugin's model is not tested here: it answers only the lanes it is bound to",
            ));
        }
        "voyage" => {
            if provider_discovery::key(&install, "system", "VOYAGE_API_KEY", "voyage_api_key")
                .await
                .is_none()
            {
                return Ok(failure(
                    "voyage API key is not configured. Add it on the Secrets page.",
                ));
            }
            return Ok(failure(
                "Direct voyage test failed: Voyage AI only supports embeddings, not chat completions",
            ));
        }
        other if custom_dialect(other).is_some() => {
            let Some(endpoint) = endpoint else {
                return Ok(failure("Endpoint URL is required for custom providers"));
            };
            if !js::truthy(&meta["customProvider"]) {
                return Ok(failure(
                    "metadata.customProvider config is required for custom providers",
                ));
            }
            let key = custom_api_key(state, reference, user).await;
            if key.is_none() && (reference.is_some() || !keyless_local(provider, endpoint, meta)) {
                return Ok(failure(format!(
                    "Could not resolve API key (apiKeyRef='{}'). Use 'env:VAR_NAME' or store in vault.",
                    reference.unwrap_or("<none>")
                )));
            }
            let dialect = custom_dialect(other).ok_or("Missing custom protocol")?;
            max = 16;
            Provider::new(provider, dialect, endpoint, key)
                .map_err(|e| e.to_string())?
                .with_custom(CustomEndpoint::from_metadata(&meta["customProvider"]))
        }
        other if Provider::preset(other).is_some() => client(&install, other, None, user).await?,
        "vertex" => client(&install, provider, None, user).await?,
        "typesafe" => {
            let configured =
                provider_discovery::key(&install, "system", "TYPESAFE_API_KEY", "typesafe_api_key")
                    .await
                    .is_some()
                    || provider_discovery::key(
                        &install,
                        "system",
                        "AI_GATEWAY_API_KEY",
                        "ai_gateway_api_key",
                    )
                    .await
                    .is_some();
            return Ok(failure(if configured {
                "Direct typesafe test failed: TypeSafe Jev is a decision model; it has no chat completions"
            } else {
                "typesafe API key is not configured. Add it on the Secrets page."
            }));
        }
        "local-audio" => {
            return Ok(failure(format!(
                "Direct local-audio test failed: {model} is a local speech engine, not a chat model. Bind it to the Transcription or Speech lane."
            )));
        }
        "local-engine" => {
            return Ok(failure(format!(
                "Direct local-engine test failed: {model} is a local embedding model, not a chat model. Bind it to the embedding lane."
            )));
        }
        _ => {
            return Ok(proxy(&install, provider, model, false)
                .await?
                .unwrap_or_else(|| failure("LiteLLM did not answer")));
        }
    };
    let req = Request {
        model: request_model(provider, model),
        messages: vec![Message::user("Say ok")],
        max_tokens: Some(max),
        temperature: Some(0.0),
        ..Request::default()
    };
    Ok(match complete(&client, &req).await {
        Ok(result) => reply_text(&result.content, provider == "litellm"),
        Err(e) => failure(format!("Direct {provider} test failed: {e}")),
    })
}

pub(super) async fn connection(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let invalid = || Failure::Validation("body".into());
    let provider = b
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let model = b
        .get("modelId")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let optional = |key| {
        b.get(key)
            .map(|v| v.as_str().ok_or_else(invalid))
            .transpose()
    };
    let endpoint = optional("endpoint")?.filter(|s| !s.is_empty());
    let reference = optional("apiKeyRef")?;
    if let Some(reply) = denied(&p) {
        return Ok(reply);
    }
    let user = p.user.as_ref().map_or("", |u| u.id.as_str());
    let metadata = b.get("metadata").unwrap_or(&Value::Null);
    let result =
        test_connection(&state, user, provider, model, endpoint, reference, metadata).await;
    Ok(Reply::ok(result.unwrap_or_else(failure)))
}

fn validate_tool(result: &Completion) -> Result<(), String> {
    let Some(tool) = result.tool_calls.first() else {
        return Err("No tool calls returned".into());
    };
    if tool.name != "add_numbers" {
        return Err(format!(
            "Expected tool \"add_numbers\", got \"{}\"",
            tool.name
        ));
    }
    let num = |key| {
        let v = &tool.arguments[key];
        v.as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .unwrap_or(f64::NAN)
    };
    let (a, b) = (num("a"), num("b"));
    #[allow(clippy::float_cmp)]
    if a != 5.0 || b != 3.0 {
        return Err(format!("Expected args {{a:5, b:3}}, got {{a:{a}, b:{b}}}"));
    }
    Ok(())
}

fn validate_json(result: &Completion) -> Result<(), String> {
    let text = result.content.trim();
    match serde_json::from_str::<Value>(text) {
        Ok(_) => Ok(()),
        Err(err) => {
            if let Some((_, rest)) = text.split_once("\x60\x60\x60")
                && let Some((body, _)) = rest.split_once("\x60\x60\x60")
                && serde_json::from_str::<Value>(body.strip_prefix("json").unwrap_or(body).trim())
                    .is_ok()
            {
                return Ok(());
            }
            let end = js::utf16_to_byte(text, 200);
            Err(format!(
                "Invalid JSON: {err}. Content: \"{}\"",
                &text[..end]
            ))
        }
    }
}

async fn gate(
    client: &Result<Provider, String>,
    enabled: bool,
    req: &Request,
    validate: fn(&Completion) -> Result<(), String>,
) -> Value {
    if !enabled {
        return json!({"status":"skipped"});
    }
    let start = Instant::now();
    let result = match client {
        Ok(client) => complete(client, req).await.and_then(|r| validate(&r)),
        Err(err) => Err(err.clone()),
    };
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(()) => json!({"status":"passed","latencyMs":elapsed}),
        Err(error) => json!({"status":"failed","latencyMs":elapsed,"error":error}),
    }
}

static PARAMS: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)(?:(\d+)x)?(\d+(?:\.\d+)?)\s*b\b").ok());

async fn warnings(state: &AppState, row: &ModelConfigRow) -> Result<Vec<String>, Failure> {
    if row.provider != "ollama" {
        return Ok(Vec::new());
    }
    let max = settings::ctx(state)
        .await?
        .get("agent.smallModelMaxParams")
        .await?
        .as_f64()
        .unwrap_or(1e10);
    let inferred = || {
        let re = PARAMS.as_ref()?;
        let caps = row
            .model_id
            .split_once(':')
            .and_then(|(_, tag)| re.captures(tag))
            .or_else(|| re.captures(&row.model_id))?;
        let experts = caps
            .get(1)
            .and_then(|n| n.as_str().parse::<f64>().ok())
            .unwrap_or(1.0);
        Some(experts * caps.get(2)?.as_str().parse::<f64>().ok()? * 1e9)
    };
    Ok(row.metadata["paramCount"].as_f64().filter(|n| *n > 0.0).or_else(inferred)
        .filter(|n| *n < max)
        .map(|n| format!("Small local model (~{:.0}B): tool-calling and JSON output are often unreliable below ~10B. Run a capability check (POST /api/models/:name/check-capabilities) before relying on it for agent work.", (n / 1e9).round()))
        .into_iter().collect())
}

pub(super) async fn capabilities(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref().filter(|u| u.is_admin) else {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({"error":"Admin access required"}),
        ));
    };
    if octipus_models::registry::is_plugin_model_name(&name) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({"error":"A plugin's model is not tested here: it answers only the lanes it is bound to"}),
        ));
    }
    let Some(row) = ModelRegistry::new(state.db()?.clone())
        .get_model(&name)
        .await?
    else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({"error":format!("Model \"{name}\" not found")}),
        ));
    };
    if row.is_personal() {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({"error": PERSONAL_ROW_REFUSAL}),
        ));
    }
    let chat = !row.topics.as_ref().is_some_and(|a| {
        a.iter()
            .any(|t| matches!(t.as_str(), "embedding" | "ocr" | "vision"))
    });
    let available = Provider::preset(&row.provider).is_some()
        || custom_dialect(&row.provider).is_some()
        || matches!(row.provider.as_str(), "litellm" | "vertex");
    let tools = row.supports_tools && chat && available;
    let structured = tools
        && (row.provider != "anthropic"
            || js::truthy(&admin::capabilities(&row)["structuredOutput"]));
    let install = Install { state: &state };
    let client = if tools || structured {
        client(&install, &row.provider, Some(&row), &user.id).await
    } else {
        Err(String::new())
    };
    let mut extra = row.metadata["extraBody"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if row.provider == "ollama" || row.provider == "litellm" {
        extra.insert("think".into(), json!(true));
    }
    let mut req = Request {
        model: request_model(&row.provider, &row.model_id),
        messages: vec![Message::user(
            "Please add 5 and 3 using the add_numbers tool.",
        )],
        temperature: Some(0.0),
        max_tokens: Some(256),
        extra_body: extra,
        tools: vec![ToolSpec {
            name: "add_numbers".into(),
            description: "Add two numbers together and return the sum.".into(),
            strict: false,
            parameters: json!({"type":"object", "properties":{"a":{"type":"number","description":"First number"},"b":{"type":"number","description":"Second number"}},"required":["a","b"]}),
        }],
        ..Request::default()
    };
    let (tool, output) = if row.provider == "openrouter" && !row.model_id.contains('/') {
        (json!({"status":"failed"}), json!({"status":"failed"}))
    } else {
        let tool = gate(&client, tools, &req, validate_tool).await;
        req.tools.clear();
        let anthropic = row.provider == "anthropic";
        req.messages = vec![Message::user(if anthropic {
            "Return an object with a colors array containing three color names."
        } else {
            "List 3 colors as a JSON array of strings. Return only valid JSON, no explanation."
        })];
        req.response_format = Some(if anthropic {
            json!({"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object","properties":{"colors":{"type":"array","items":{"type":"string"}}},"required":["colors"],"additionalProperties":false}}})
        } else {
            json!({"type":"json_object"})
        });
        (tool, gate(&client, structured, &req, validate_json).await)
    };
    let verdict = if tool["status"] == "failed" || output["status"] == "failed" {
        "incapable"
    } else if tool["status"] == "passed" {
        "capable"
    } else {
        "unknown"
    };
    Ok(Reply::ok(json!({
        "model":row.model_id, "provider":row.provider, "verdict":verdict, "toolCalling":tool,
        "structuredOutput":output, "warnings":warnings(&state, &row).await?,
    })))
}
