//! Tool handlers (ports of `mcp-server/src/tools/*.ts`) and the retry key of
//! tools that create work (`tools/retry-key.ts`).
//!
//! Here: the health and media groups and the three creating tools that carry
//! a `clientRequestId` (chat, spawn agent, create task); every other tool is
//! in `groups.rs`.

use base64::Engine as _;
use rmcp::model::{CallToolResult, ContentBlock as Content, JsonObject, MetaObject};
use serde_json::{Map, Value, json};

use crate::client::{ClientError, OctiClient, js_string, pick, truthy};

pub fn text(value: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![Content::text(value)])
}

pub fn error(value: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(value)])
}

// Out of band: handlers never set `_meta`, so no tool output can collide with
// this marker (an in-band text sentinel could). `server.rs` turns the result
// into a protocol error before it is serialized.
const UNDEFINED_TEXT_META: &str = "octipus/undefinedText";

/// A result whose text JavaScript left `undefined` (`JSON.stringify(undefined)`,
/// a missing field). The Node SDK refuses such a result with a protocol
/// error; `server.rs` answers the same way (see [`is_undefined_text`]).
pub fn undefined_text() -> CallToolResult {
    let mut result = text("");
    let mut meta = JsonObject::new();
    meta.insert(UNDEFINED_TEXT_META.into(), Value::Bool(true));
    result.meta = Some(MetaObject(meta));
    result
}

pub fn is_undefined_text(result: &CallToolResult) -> bool {
    result
        .meta
        .as_ref()
        .is_some_and(|m| m.0.contains_key(UNDEFINED_TEXT_META))
}

/// `JSON.stringify(value, null, 2)` as the text, `undefined` for `None`.
pub fn json_text(value: Option<&Value>) -> CallToolResult {
    value.map_or_else(undefined_text, |v| text(pretty(v)))
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn arg<'a>(args: &'a JsonObject, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

/// The caller's retry key, or a generated one for this call.
pub fn retry_key(args: &JsonObject) -> String {
    arg(args, "clientRequestId")
        .filter(|k| !k.is_empty())
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned)
}

/// What to tell the model when a creating call timed out on the client or is
/// still running on the server; `None` for an ordinary failure.
pub fn retry_notice(err: &ClientError, tool: &str, key: &str) -> Option<String> {
    let retry = format!(
        "To get its result, call {tool} again with the same arguments and clientRequestId \"{key}\"; do not send it as a new request."
    );
    match err {
        ClientError::Timeout => Some(format!(
            "No answer within the client timeout, but Octipus may still be working on it (the request was not cancelled on the server). {retry}"
        )),
        ClientError::Api {
            status: 409, body, ..
        } if body.get("code").and_then(Value::as_str) == Some("idempotency_in_progress") => {
            let place = body
                .get("sessionId")
                .filter(|s| truthy(s))
                .map(|s| {
                    format!(
                        " in session {} (octipus_get_messages shows its progress)",
                        js_string(Some(s))
                    )
                })
                .unwrap_or_default();
            Some(format!(
                "Octipus is still working on this request{place}. {retry}"
            ))
        }
        _ => None,
    }
}

/// Base64 from a bare string or a `data:` URL.
fn base64_of(value: &str) -> String {
    let value = value.trim();
    let data = value
        .strip_prefix("data:")
        .and_then(|rest| {
            let end = rest.find([';', ','])?;
            rest[end..].strip_prefix(";base64,")
        })
        .unwrap_or(value);
    data.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Run tool `name`. Arguments were already checked against its schema.
pub async fn call(client: &OctiClient, name: &str, args: &JsonObject) -> CallToolResult {
    let fetched = |label: &'static str, result: Result<Value, ClientError>| match result {
        Ok(value) => text(pretty(&value)),
        Err(e) => error(format!("Failed to get {label}: {e}")),
    };
    match name {
        "octipus_health" => fetched("health", client.get("/api/health/detailed").await),
        "octipus_health_models" => fetched("model health", client.get("/api/health/models").await),
        "octipus_health_channels" => {
            fetched("channel health", client.get("/api/health/channels").await)
        }
        "octipus_server_time" => fetched("server time", client.get("/api/health/time").await),
        "octipus_generate_image" => generate_image(client, args).await,
        "octipus_describe_image" => describe_image(client, args).await,
        "octipus_transcribe_audio" => transcribe_audio(client, args).await,
        "octipus_speak" => speak(client, args).await,
        "octipus_chat" => chat(client, args).await,
        "octipus_spawn_agent" => spawn_agent(client, args).await,
        "octipus_create_task" => create_task(client, args).await,
        _ => crate::groups::call(client, name, args)
            .await
            .unwrap_or_else(|| error(format!("Unknown tool: {name}"))),
    }
}

fn failed(e: &ClientError) -> CallToolResult {
    error(format!("Failed: {e}"))
}

async fn generate_image(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let body = pick(
        args,
        &[
            ("prompt", "prompt"),
            ("aspect_ratio", "aspect_ratio"),
            ("n", "n"),
        ],
    );
    let result = match client
        .post("/api/media/images", &Value::Object(body), None)
        .await
    {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let Some(images) = result.get("images").and_then(Value::as_array) else {
        return error("Failed: Cannot read properties of undefined (reading 'length')");
    };
    let mut summary = format!(
        "{} image{} drawn by {}.",
        images.len(),
        if images.len() == 1 { "" } else { "s" },
        js_string(result.get("model"))
    );
    if let Some(revised) = result.get("revisedPrompt").filter(|v| truthy(v)) {
        summary = format!(
            "{summary}\nPrompt as the model used it: {}",
            js_string(Some(revised))
        );
    }
    let mut content: Vec<Content> = images
        .iter()
        .map(|i| Content::image(js_string(i.get("base64")), js_string(i.get("mimeType"))))
        .collect();
    content.push(Content::text(summary));
    CallToolResult::success(content)
}

async fn describe_image(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let mut body = Map::new();
    body.insert(
        "image".into(),
        json!(base64_of(arg(args, "image").unwrap_or_default())),
    );
    body.extend(pick(
        args,
        &[("mime_type", "mimeType"), ("question", "question")],
    ));
    match client
        .post("/api/media/describe", &Value::Object(body), None)
        .await
    {
        Ok(r) => text(format!(
            "{}\n\n---\nDescribed by {}; another model's reading may be wrong.",
            js_string(r.get("description")),
            js_string(r.get("model"))
        )),
        Err(e) => failed(&e),
    }
}

async fn transcribe_audio(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let mut body = Map::new();
    body.insert(
        "audio".into(),
        json!(base64_of(arg(args, "audio").unwrap_or_default())),
    );
    body.extend(pick(args, &[("format", "format")]));
    let r = match client
        .post("/api/voice/transcribe", &Value::Object(body), None)
        .await
    {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    if let Some(e) = r.get("error").filter(|e| truthy(e)) {
        return error(format!("Failed: {}", js_string(Some(e))));
    }
    let mut meta = Vec::new();
    if let Some(m) = r.get("model").filter(|v| truthy(v)) {
        meta.push(format!("Model: {}", js_string(Some(m))));
    }
    if let Some(l) = r.get("language").filter(|v| truthy(v)) {
        meta.push(format!("Language: {}", js_string(Some(l))));
    }
    if let Some(d) = r.get("duration").and_then(Value::as_f64) {
        // Math.round: halves round up.
        meta.push(format!("Duration: {}s", (d + 0.5).floor()));
    }
    if meta.is_empty() && r.get("text").is_none() {
        return undefined_text();
    }
    let said = js_string(r.get("text"));
    text(if meta.is_empty() {
        said
    } else {
        format!("{said}\n\n---\n{}", meta.join(" | "))
    })
}

async fn speak(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let body = pick(
        args,
        &[
            ("text", "text"),
            ("voice", "voice"),
            ("style", "instructions"),
            ("speed", "speed"),
            ("format", "format"),
        ],
    );
    let res = match client
        .send(
            reqwest::Method::POST,
            "/api/voice/speak",
            Some(&Value::Object(body)),
            None,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let mime = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map_or("audio/mpeg", |v| {
            v.split(';').next().unwrap_or_default().trim()
        })
        .to_owned();
    match res.bytes().await {
        Ok(bytes) => CallToolResult::success(vec![
            Content::audio(
                base64::engine::general_purpose::STANDARD.encode(bytes),
                mime.clone(),
            ),
            Content::text(format!("Spoken ({mime}).")),
        ]),
        Err(_) => error("Failed: fetch failed"),
    }
}

async fn chat(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    // Always keyed: a turn outlives the client timeout, and the answer to a
    // timeout names this key so the retry joins the turn instead of starting another.
    let key = retry_key(args);
    let mut session_id = arg(args, "session_id").map(str::to_owned);
    if session_id.is_none()
        && let Some(project) = arg(args, "project_path")
    {
        let normalized = project.replace('\\', "/");
        let name = normalized
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or("project");
        let context = json!({ "devMode": true, "projectPath": project, "projectName": name });
        // A failed dev session falls back to a plain chat, as before.
        if let Ok(session) = client
            .create_session(
                "webchat",
                &format!("Dev: {name}"),
                Some(context),
                Some(&key),
            )
            .await
        {
            session_id = session.get("id").and_then(Value::as_str).map(str::to_owned);
        }
    }
    let mut body = Map::new();
    body.insert(
        "message".into(),
        args.get("message").cloned().unwrap_or(Value::Null),
    );
    if let Some(id) = session_id {
        body.insert("sessionId".into(), json!(id));
    }
    body.insert("channel".into(), json!("mcp"));
    // S9: how the message meets a turn already running in the session.
    if let Some(mode) = arg(args, "mode") {
        body.insert("mode".into(), json!(mode));
    }
    match client
        .post("/api/chat", &Value::Object(body), Some(key.clone()))
        .await
    {
        // Into the running turn, or refused: there is no answer of its own.
        Ok(r)
            if matches!(
                r.get("delivery").and_then(Value::as_str),
                Some("steered" | "refused")
            ) =>
        {
            let how = js_string(r.get("delivery"));
            let mut out = if how == "steered" {
                "Steered into the running turn: it reads the message at its next step.".to_owned()
            } else {
                "Not steered and not sent.".to_owned()
            };
            if let Some(why) = r.get("reason").filter(|v| truthy(v)) {
                out = format!("{out}\nReason: {}", js_string(Some(why)));
            }
            text(format!(
                "{out}\n\n---\nSession: {} | Delivery: {how}",
                js_string(r.get("sessionId"))
            ))
        }
        Ok(r) => {
            let meta = r.get("metadata");
            let field = |name: &str| meta.and_then(|m| m.get(name));
            let mut parts = vec![format!("Session: {}", js_string(r.get("sessionId")))];
            if let Some(v) = r.get("agentId").filter(|v| truthy(v)) {
                parts.push(format!("Agent: {}", js_string(Some(v))));
            }
            if let Some(v) = r.get("classification").filter(|v| truthy(v)) {
                parts.push(format!("Classification: {}", js_string(Some(v))));
            }
            if let Some(v) = field("model").filter(|v| truthy(v)) {
                parts.push(format!("Model: {}", js_string(Some(v))));
            }
            if let Some(v) = field("tokens").filter(|v| !v.is_null()) {
                parts.push(format!("Tokens: {}", js_string(Some(v))));
            }
            if let Some(v) = field("latencyMs").filter(|v| !v.is_null()) {
                parts.push(format!("Latency: {}ms", js_string(Some(v))));
            }
            if field("cached").is_some_and(truthy) {
                parts.push("Cached: yes".into());
            }
            if let Some(v) = r.get("delivery").filter(|v| truthy(v)) {
                parts.push(format!("Delivery: {}", js_string(Some(v))));
            }
            if let Some(v) = r.get("steerReason").filter(|v| truthy(v)) {
                parts.push(format!("Not steered: {}", js_string(Some(v))));
            }
            text(format!(
                "{}\n\n---\n{}",
                js_string(r.get("response")),
                parts.join(" | ")
            ))
        }
        Err(e) => retry_notice(&e, "octipus_chat", &key)
            .map_or_else(|| error(format!("Chat failed: {e}")), text),
    }
}

async fn spawn_agent(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let key = retry_key(args);
    let spawned = async {
        // POST /api/agents needs a session for the agent's messages and events.
        let session = client
            .create_session("mcp", "MCP agent", None, Some(&key))
            .await?;
        let mut body = Map::new();
        if let Some(id) = session.get("id") {
            body.insert("sessionId".into(), id.clone());
        }
        body.extend(pick(
            args,
            &[
                ("message", "message"),
                ("model", "model"),
                ("topic", "topic"),
            ],
        ));
        client
            .post("/api/agents", &Value::Object(body), Some(key.clone()))
            .await
    };
    match spawned.await {
        Ok(agent) => {
            let mut out = pick(
                agent.as_object().unwrap_or(&Map::new()),
                &[
                    ("id", "agentId"),
                    ("sessionId", "sessionId"),
                    ("model", "model"),
                    ("topic", "topic"),
                    ("status", "status"),
                ],
            );
            let id = js_string(agent.get("id"));
            out.insert("message".into(), json!(format!("Agent spawned. Use octipus_get_agent_events with agentId \"{id}\" to monitor progress.")));
            text(pretty(&Value::Object(out)))
        }
        Err(e) => retry_notice(&e, "octipus_spawn_agent", &key)
            .map_or_else(|| error(format!("Failed to spawn agent: {e}")), error),
    }
}

async fn create_task(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let key = retry_key(args);
    let mut task = pick(
        args,
        &[
            ("title", "title"),
            ("notes", "notes"),
            ("priority", "priority"),
            ("category", "category"),
            ("dueAt", "dueAt"),
        ],
    );
    task.insert("source".into(), json!("agent"));
    match client
        .execute_tool("tasks", "create_task", task, Some(&key))
        .await
    {
        Ok(result) => json_text(result.as_ref()),
        Err(e) => retry_notice(&e, "octipus_create_task", &key).map_or_else(|| failed(&e), error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_notice_names_the_key_on_timeouts_and_in_progress_conflicts() {
        let timeout = retry_notice(&ClientError::Timeout, "octipus_chat", "k1").expect("notice");
        assert!(
            timeout.contains("may still be working") && timeout.contains("clientRequestId \"k1\"")
        );
        let busy = ClientError::Api {
            message: String::new(),
            status: 409,
            body: json!({ "code": "idempotency_in_progress", "sessionId": "s1" }),
        };
        assert!(
            retry_notice(&busy, "octipus_chat", "k1")
                .expect("notice")
                .contains("still working on this request in session s1")
        );
        let plain = ClientError::Api {
            message: String::new(),
            status: 500,
            body: json!({}),
        };
        assert!(retry_notice(&plain, "octipus_chat", "k1").is_none());
    }

    #[test]
    fn retry_key_keeps_the_callers_key_or_makes_one() {
        let mut args = JsonObject::new();
        assert_eq!(retry_key(&args).len(), 36);
        args.insert("clientRequestId".into(), json!("k-agent"));
        assert_eq!(retry_key(&args), "k-agent");
    }

    #[test]
    fn base64_from_data_urls_and_bare_strings() {
        assert_eq!(base64_of("data:image/png;base64,iVBO Rw0K\n"), "iVBORw0K");
        assert_eq!(base64_of(" AAAA "), "AAAA");
        assert_eq!(base64_of("data:text/plain,hello"), "data:text/plain,hello");
    }
}
