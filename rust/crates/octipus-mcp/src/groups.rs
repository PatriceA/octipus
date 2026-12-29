//! Tool handlers of the REST-backed groups (ports of `mcp-server/src/tools/*.ts`
//! besides health, media and the creating tools in `tools.rs`).
//!
//! Each handler reproduces its Node counterpart's request and its result
//! text: the same path, the same body (absent arguments are left out, as
//! `JSON.stringify` drops `undefined`), the same success text and the same
//! `<label>: <message>` on failure. Arguments were already checked against
//! the tool's schema; Zod defaults are applied here, where Node's schema
//! applied them.

use std::fmt::Write as _;

use reqwest::Method;
use rmcp::model::{CallToolResult, JsonObject};
use serde_json::{Map, Value, json};

use crate::client::{ClientError, OctiClient, js_string, pick, truthy};
use crate::tools::{error, json_text, pretty, retry_key, retry_notice, text};

type Res = Result<Value, ClientError>;
/// A backend tool's result; `None` is JavaScript's `undefined` (no `result`).
type ToolRes = Result<Option<Value>, ClientError>;

fn arg<'a>(args: &'a JsonObject, name: &str) -> Option<&'a Value> {
    args.get(name)
}

fn str_arg<'a>(args: &'a JsonObject, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// An argument with its Zod `.default()`.
fn or_default(args: &JsonObject, name: &str, default: Value) -> Value {
    args.get(name).cloned().unwrap_or(default)
}

/// `encodeURIComponent`.
pub fn enc(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `new URLSearchParams(pairs).toString()`.
fn query(pairs: &[(&str, String)]) -> String {
    serde_urlencoded::to_string(pairs).unwrap_or_default()
}

/// `value?.slice(0, n)` on a JavaScript string: `n` UTF-16 code units.
fn slice16(value: &str, n: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(n).collect();
    crate::v8_json::utf16(&units)
}

/// `a ?? b`.
fn nullish<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    a.filter(|v| !v.is_null()).or(b)
}

/// `value || fallback` in a template literal.
fn or_text(value: Option<&Value>, fallback: &str) -> String {
    value
        .filter(|v| truthy(v))
        .map_or_else(|| fallback.to_owned(), |v| js_string(Some(v)))
}

/// `JSON.stringify(value, null, 2)` on success, `<label>: <message>` on failure.
fn shown(label: &str, result: Res) -> CallToolResult {
    match result {
        Ok(value) => text(pretty(&value)),
        Err(e) => error(format!("{label}: {e}")),
    }
}

/// `JSON.stringify(result, null, 2)` of a backend tool's result.
fn shown_tool(label: &str, result: ToolRes) -> CallToolResult {
    match result {
        Ok(value) => json_text(value.as_ref()),
        Err(e) => error(format!("{label}: {e}")),
    }
}

/// `value` for reading property `key`: reading one off `undefined` or `null`
/// throws V8's `TypeError`, which the handler reports as its failure message.
fn base(value: Option<Value>, key: &str) -> Res {
    match value {
        None => Err(ClientError::Other(format!(
            "Cannot read properties of undefined (reading '{key}')"
        ))),
        Some(Value::Null) => Err(ClientError::Other(format!(
            "Cannot read properties of null (reading '{key}')"
        ))),
        Some(v) => Ok(v),
    }
}

/// Node's `'response' in result ? result.response : <receipt>`: an agent
/// still processing answers with an acceptance receipt, and `in` on a
/// primitive throws (caught as a failed message).
fn agent_reply(r: &Value, agent: &str) -> CallToolResult {
    match r {
        Value::Object(o) if o.contains_key("response") => text(js_string(o.get("response"))),
        Value::Object(_) | Value::Array(_) => text(format!(
            "Message accepted for agent {agent} (processing). Use octipus_get_agent_events with agent_id \"{agent}\" to inspect its progress and outcome."
        )),
        other => error(format!(
            "Failed to message agent: Cannot use 'in' operator to search for 'response' in {}",
            js_string(Some(other))
        )),
    }
}

/// A response read for property `key` (see [`base`]).
fn read(result: Res, key: &str) -> Res {
    result.and_then(|v| base(Some(v), key))
}

/// `res.<key> || []` as a list.
fn list(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// `JSON.parse(text)` with V8's error message.
fn js_parse(text: &str) -> Result<Value, ClientError> {
    serde_json::from_str(text).map_err(|e| {
        ClientError::Other(crate::v8_json::parse_error(text).unwrap_or_else(|| e.to_string()))
    })
}

async fn get(client: &OctiClient, path: &str) -> Res {
    client.get(path).await
}

async fn send(client: &OctiClient, method: Method, path: &str, body: Option<Value>) -> Res {
    client.request(method, path, body.as_ref(), None).await
}

async fn tool(client: &OctiClient, id: &str, name: &str, args: Map<String, Value>) -> ToolRes {
    client.execute_tool(id, name, args, None).await
}

/// The handler of `name`, or `None` when this module does not own it.
#[allow(clippy::too_many_lines)]
pub async fn call(client: &OctiClient, name: &str, args: &JsonObject) -> Option<CallToolResult> {
    let id = |key: &str| str_arg(args, key).to_owned();
    let as_text = |r: ToolRes| shown_tool("Failed", r);
    Some(match name {
        // ─── agents ───
        "octipus_get_agent_activity" => agent_activity(client, args).await,
        "octipus_list_agents" => match read(get(client, "/api/agents").await, "agents") {
            Ok(r) => {
                let agents = list(&r, "agents");
                text(if agents.is_empty() {
                    "No agents currently running.".into()
                } else {
                    pretty(&Value::Array(agents))
                })
            }
            Err(e) => error(format!("Failed to list agents: {e}")),
        },
        "octipus_stop_agent" => {
            let agent = id("agent_id");
            match send(
                client,
                Method::POST,
                &format!("/api/agents/{agent}/stop"),
                None,
            )
            .await
            {
                Ok(_) => text(format!("Agent {agent} stopped.")),
                Err(e) => error(format!("Failed to stop agent: {e}")),
            }
        }
        "octipus_send_agent_message" => {
            let agent = id("agent_id");
            let body = json!({ "message": arg(args, "message") });
            match send(
                client,
                Method::POST,
                &format!("/api/agents/{agent}/message"),
                Some(body),
            )
            .await
            {
                Ok(r) => agent_reply(&r, &agent),
                Err(e) => error(format!("Failed to message agent: {e}")),
            }
        }
        "octipus_get_agent_events" => agent_events(client, args).await,

        // ─── artifacts ───
        "octipus_list_artifacts" => shown(
            "Failed to list artifacts",
            get(client, "/api/artifacts").await,
        ),
        "octipus_get_artifact" => shown(
            "Failed to get artifact",
            get(client, &format!("/api/artifacts/{}", id("id"))).await,
        ),
        "octipus_get_artifact_spec" => shown(
            "Failed to get artifact spec",
            get(
                client,
                &format!("/api/artifacts/spec/{}", enc(str_arg(args, "slugOrId"))),
            )
            .await,
        ),
        "octipus_create_artifact" => {
            let body = pick(
                args,
                &[
                    ("slug", "slug"),
                    ("title", "title"),
                    ("type", "type"),
                    ("visibility", "visibility"),
                    ("htmlTemplate", "htmlTemplate"),
                    ("css", "css"),
                    ("createdByAgentId", "createdByAgentId"),
                ],
            );
            shown(
                "Failed to create artifact",
                send(
                    client,
                    Method::POST,
                    "/api/artifacts",
                    Some(Value::Object(body)),
                )
                .await,
            )
        }
        "octipus_update_artifact" => {
            let body = pick(
                args,
                &[
                    ("title", "title"),
                    ("visibility", "visibility"),
                    ("htmlTemplate", "htmlTemplate"),
                    ("css", "css"),
                    ("changeSummary", "changeSummary"),
                ],
            );
            shown(
                "Failed to update artifact",
                send(
                    client,
                    Method::PUT,
                    &format!("/api/artifacts/{}", id("id")),
                    Some(Value::Object(body)),
                )
                .await,
            )
        }
        "octipus_delete_artifact" => shown(
            "Failed to delete artifact",
            send(
                client,
                Method::DELETE,
                &format!("/api/artifacts/{}", id("id")),
                None,
            )
            .await,
        ),
        "octipus_list_artifact_versions" => shown(
            "Failed to list versions",
            get(client, &format!("/api/artifacts/{}/versions", id("id"))).await,
        ),
        "octipus_refresh_artifact" => shown(
            "Failed to refresh artifact",
            send(
                client,
                Method::POST,
                &format!("/api/artifacts/{}/refresh", id("id")),
                None,
            )
            .await,
        ),
        "octipus_list_artifact_share_links" => shown(
            "Failed to list share links",
            get(client, &format!("/api/artifacts/{}/share-links", id("id"))).await,
        ),
        "octipus_mint_artifact_share_link" => {
            let body = pick(args, &[("ttlSeconds", "ttlSeconds"), ("scope", "scope")]);
            shown(
                "Failed to mint share link",
                send(
                    client,
                    Method::POST,
                    &format!("/api/artifacts/{}/share-links", id("id")),
                    Some(Value::Object(body)),
                )
                .await,
            )
        }

        // ─── audit ───
        "octipus_list_audit_log" => {
            let limit = js_string(Some(&or_default(args, "limit", json!(50))));
            shown(
                "Failed to list audit log",
                get(client, &format!("/api/admin/audit?limit={limit}")).await,
            )
        }

        // ─── documents ───
        "octipus_list_documents" => shown(
            "Failed to list documents",
            get(client, "/api/documents").await,
        ),
        "octipus_upload_document" => shown(
            "Failed to upload document",
            send(
                client,
                Method::POST,
                "/api/knowledge/index",
                Some(json!({ "path": arg(args, "path") })),
            )
            .await,
        ),
        "octipus_get_document" => shown(
            "Failed to get document",
            get(client, &format!("/api/documents/{}", id("document_id"))).await,
        ),
        "octipus_delete_document" => {
            let doc = id("document_id");
            match send(
                client,
                Method::DELETE,
                &format!("/api/documents/{doc}"),
                None,
            )
            .await
            {
                Ok(_) => text(format!("Document {doc} deleted.")),
                Err(e) => error(format!("Failed to delete document: {e}")),
            }
        }

        // ─── email ───
        "octipus_process_emails" => as_text(
            tool(
                client,
                "email-processor",
                "process_emails",
                pick(
                    args,
                    &[
                        ("provider", "provider"),
                        ("query", "query"),
                        ("batchSize", "batch_size"),
                        ("pageToken", "page_token"),
                    ],
                ),
            )
            .await,
        ),
        "octipus_get_email_summary" => as_text(
            tool(
                client,
                "email-processor",
                "get_email_summary",
                pick(args, &[("provider", "provider"), ("id", "id")]),
            )
            .await,
        ),

        // ─── gateway ───
        "octipus_gateway_status" => shown(
            "Failed to get gateway status",
            get(client, "/api/gateway/status").await,
        ),
        "octipus_gateway_connections" => shown(
            "Failed to get gateway connections",
            get(client, "/api/gateway/connections").await,
        ),
        "octipus_gateway_adapters" => shown(
            "Failed to get gateway adapters",
            get(client, "/api/gateway/adapters").await,
        ),

        // ─── knowledge ───
        "octipus_search_knowledge" => search_knowledge(client, args).await,
        "octipus_read_knowledge" => {
            let mut body = Map::new();
            body.insert("id".into(), json!(str_arg(args, "id")));
            match tool(client, "knowledge", "read_knowledge", body)
                .await
                .and_then(|r| base(r, "error"))
            {
                Ok(r) if r.get("error").is_some_and(truthy) => text(js_string(r.get("error"))),
                Ok(r) => {
                    let kind = nullish(r.get("purpose"), r.get("sourceType"))
                        .filter(|v| !v.is_null())
                        .map_or_else(|| "document".to_owned(), |v| js_string(Some(v)));
                    let file = knowledge_location(&r);
                    text(format!(
                        "**{kind}**{file}\n\n{}",
                        js_string(r.get("content"))
                    ))
                }
                Err(e) => error(format!("Failed: {e}")),
            }
        }
        "octipus_index_file" => {
            let path = str_arg(args, "path");
            let kind = or_text(arg(args, "type"), "document");
            let mut body = Map::new();
            body.insert("path".into(), json!(path));
            body.insert("type".into(), json!(kind));
            match tool(client, "knowledge", "index_file", body)
                .await
                .and_then(|r| base(r, "chunks"))
            {
                Ok(r) => text(format!(
                    "Indexed {path}: {} chunks stored",
                    js_string(r.get("chunks"))
                )),
                Err(e) => error(format!("Failed: {e}")),
            }
        }

        // ─── memory ───
        "octipus_list_memories" => list_memories(client, args).await,
        "octipus_forget_memory" => {
            let memory = id("id");
            match send(
                client,
                Method::DELETE,
                &format!("/api/memory/{memory}"),
                None,
            )
            .await
            {
                Ok(_) => text(format!("Deleted memory {memory}")),
                Err(e) => error(format!("Failed: {e}")),
            }
        }

        // ─── messaging ───
        "octipus_send_channel_message" => {
            let body = pick(
                args,
                &[
                    ("channel", "channel"),
                    ("target", "target"),
                    ("message", "message"),
                    ("reply_to", "reply_to"),
                ],
            );
            match tool(client, "messaging", "send_message", body)
                .await
                .and_then(|r| base(r, "success"))
            {
                Ok(r) if r.get("success").is_some_and(truthy) => text(format!(
                    "Message sent to {}/{} (ID: {})",
                    str_arg(args, "channel"),
                    str_arg(args, "target"),
                    js_string(r.get("messageId"))
                )),
                Ok(r) => error(format!("Failed: {}", js_string(r.get("error")))),
                Err(e) => error(format!("Failed: {e}")),
            }
        }
        "octipus_list_channels" => {
            match tool(client, "messaging", "list_channels", Map::new())
                .await
                .and_then(|r| base(r, "channels"))
            {
                Ok(r) => {
                    let channels = list(&r, "channels");
                    if channels.is_empty() {
                        text("No channels registered.")
                    } else {
                        text(
                            channels
                                .iter()
                                .map(|c| {
                                    format!(
                                        "- **{}** ({}): {}",
                                        js_string(c.get("type")),
                                        js_string(c.get("name")),
                                        if c.get("connected").is_some_and(truthy) {
                                            "connected"
                                        } else {
                                            "disconnected"
                                        }
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    }
                }
                Err(e) => error(format!("Failed: {e}")),
            }
        }

        // ─── models ───
        "octipus_list_models" => match read(get(client, "/api/models").await, "models") {
            Ok(r) => text(pretty(&Value::Array(list(&r, "models")))),
            Err(e) => error(format!("Failed to list models: {e}")),
        },
        "octipus_model_health" => shown(
            "Failed to get model health",
            get(client, "/api/models/health").await,
        ),

        // ─── notes ───
        "octipus_write_note" => as_text(
            tool(
                client,
                "notes",
                "write_note",
                pick(
                    args,
                    &[
                        ("title", "title"),
                        ("body", "body"),
                        ("id", "id"),
                        ("slug", "slug"),
                        ("noteKind", "note_kind"),
                        ("tags", "tags"),
                    ],
                ),
            )
            .await,
        ),
        "octipus_read_note" => as_text(
            tool(
                client,
                "notes",
                "read_note",
                pick(args, &[("id", "id"), ("slug", "slug")]),
            )
            .await,
        ),
        "octipus_list_notes" => as_text(
            tool(
                client,
                "notes",
                "list_notes",
                pick(
                    args,
                    &[("kind", "kind"), ("tag", "tag"), ("limit", "limit")],
                ),
            )
            .await,
        ),
        "octipus_search_notes" => as_text(
            tool(
                client,
                "notes",
                "search_notes",
                pick(args, &[("query", "query"), ("limit", "limit")]),
            )
            .await,
        ),
        "octipus_capture_note" => as_text(
            tool(
                client,
                "notes",
                "capture_note",
                pick(args, &[("text", "text"), ("date", "date")]),
            )
            .await,
        ),

        // ─── pipelines ───
        "octipus_list_pipeline_templates" => shown(
            "Failed to list pipeline templates",
            get(client, "/api/pipelines/templates").await,
        ),
        "octipus_create_pipeline" => {
            let key = retry_key(args);
            let body = pick(
                args,
                &[
                    ("templateName", "templateName"),
                    ("description", "description"),
                ],
            );
            match client
                .post("/api/pipelines", &Value::Object(body), Some(key.clone()))
                .await
            {
                Ok(r) => text(pretty(&r)),
                Err(e) => retry_notice(&e, "octipus_create_pipeline", &key)
                    .map_or_else(|| error(format!("Failed to create pipeline: {e}")), error),
            }
        }
        "octipus_list_pipelines" => shown(
            "Failed to list pipelines",
            get(client, "/api/pipelines").await,
        ),
        "octipus_get_pipeline" => shown(
            "Failed to get pipeline",
            get(client, &format!("/api/pipelines/{}", id("pipeline_id"))).await,
        ),
        "octipus_stop_pipeline" => {
            let pipeline = id("pipeline_id");
            match send(
                client,
                Method::POST,
                &format!("/api/pipelines/{pipeline}/stop"),
                None,
            )
            .await
            {
                Ok(_) => text(format!("Pipeline {pipeline} stopped.")),
                Err(e) => error(format!("Failed to stop pipeline: {e}")),
            }
        }

        // ─── plugins ───
        "octipus_list_plugins" => list_plugins(client).await,
        "octipus_reload_plugin" => match send(
            client,
            Method::POST,
            &format!("/api/plugins/{}/reload", enc(str_arg(args, "name"))),
            None,
        )
        .await
        .and_then(|r| base(Some(r), "error"))
        {
            Ok(r) if r.get("error").is_some_and(truthy) => error(format!(
                "Plugin reload failed: {}",
                js_string(r.get("error"))
            )),
            Ok(r) => text(format!(
                "{}\nVersion: {}, Tools: {}",
                js_string(r.get("message")),
                js_string(r.get("version")),
                js_string(r.get("tools"))
            )),
            Err(e) => error(format!("Failed to reload plugin: {e}")),
        },

        // ─── profiles ───
        "octipus_list_profiles" => {
            profiles(
                client,
                "list_profiles",
                Map::new(),
                "Failed to list profiles",
                "No profiles found.",
                false,
            )
            .await
        }
        "octipus_search_profiles" => {
            profiles(
                client,
                "search_profiles",
                pick(args, &[("query", "query")]),
                "Failed to search profiles",
                "No profiles found matching the query.",
                true,
            )
            .await
        }
        "octipus_get_profile" => shown_tool(
            "Failed to get profile",
            tool(
                client,
                "profiles",
                "get_profile",
                truthy_fields(args, &["id", "name"], Map::new()),
            )
            .await,
        ),
        "octipus_create_profile" => {
            let mut base = Map::new();
            base.insert("name".into(), json!(str_arg(args, "name")));
            let mut with_default = args.clone();
            with_default
                .entry("category")
                .or_insert_with(|| json!("person"));
            shown_tool(
                "Failed to create profile",
                tool(
                    client,
                    "profiles",
                    "create_profile",
                    truthy_fields(&with_default, &["relationship", "category"], base),
                )
                .await,
            )
        }
        "octipus_add_profile_fact" => {
            let base = pick(args, &[("id", "id"), ("key", "key"), ("value", "value")]);
            shown_tool(
                "Failed to add fact",
                tool(
                    client,
                    "profiles",
                    "add_fact",
                    truthy_fields(args, &["source"], base),
                )
                .await,
            )
        }

        // ─── recurring tasks (hooks) ───
        "octipus_list_recurring_tasks" => list_hooks(client).await,
        "octipus_create_recurring_task" => create_hook(client, args).await,
        "octipus_update_recurring_task" => update_hook(client, args).await,
        "octipus_delete_recurring_task" => {
            let hook = id("hook_id");
            match send(client, Method::DELETE, &format!("/api/hooks/{hook}"), None).await {
                Ok(_) => text(format!("Deleted hook {hook}")),
                Err(e) => error(format!("Failed: {e}")),
            }
        }
        "octipus_toggle_hook" => {
            let hook = id("hook_id");
            let enabled = arg(args, "enabled").is_some_and(truthy);
            match send(
                client,
                Method::POST,
                &format!("/api/hooks/{hook}/toggle"),
                Some(json!({ "enabled": enabled })),
            )
            .await
            {
                Ok(_) => text(format!(
                    "Hook {hook} {}",
                    if enabled { "enabled" } else { "disabled" }
                )),
                Err(e) => error(format!("Failed: {e}")),
            }
        }

        // ─── search ───
        "octipus_search" => {
            let mut body = Map::new();
            body.insert("query".into(), json!(str_arg(args, "query")));
            body.insert(
                "max_results".into(),
                or_default(args, "max_results", json!(10)),
            );
            shown_tool(
                "Search failed",
                tool(client, "websearch", "search", body).await,
            )
        }
        "octipus_fetch_page" => {
            let mut body = Map::new();
            body.insert("url".into(), json!(str_arg(args, "url")));
            body.insert(
                "max_length".into(),
                or_default(args, "max_length", json!(10000)),
            );
            shown_tool(
                "Page fetch failed",
                tool(client, "websearch", "fetch_page", body).await,
            )
        }

        // ─── sessions ───
        "octipus_list_sessions" => {
            let limit = js_string(Some(&or_default(args, "limit", json!(20))));
            match read(
                get(client, &format!("/api/sessions?limit={limit}")).await,
                "sessions",
            ) {
                Ok(r) => {
                    let sessions = list(&r, "sessions");
                    text(if sessions.is_empty() {
                        "No sessions found.".into()
                    } else {
                        pretty(&Value::Array(sessions))
                    })
                }
                Err(e) => error(format!("Failed to list sessions: {e}")),
            }
        }
        "octipus_get_messages" => {
            let limit = js_string(Some(&or_default(args, "limit", json!(50))));
            let offset = js_string(Some(&or_default(args, "offset", json!(0))));
            let path = format!(
                "/api/sessions/{}/messages?limit={limit}&offset={offset}",
                id("session_id")
            );
            match read(get(client, &path).await, "messages") {
                Ok(r) => {
                    let mut messages = list(&r, "messages");
                    for m in &mut messages {
                        if m.get("role").and_then(Value::as_str) == Some("assistant")
                            && let Some(Value::String(content)) = m.get_mut("content")
                        {
                            *content = with_inline_ui_lines(content);
                        }
                    }
                    text(if messages.is_empty() {
                        "No messages in this session.".into()
                    } else {
                        pretty(&Value::Array(messages))
                    })
                }
                Err(e) => error(format!("Failed to get messages: {e}")),
            }
        }

        // ─── settings ───
        "octipus_list_settings" => shown(
            "Failed to list settings",
            get(client, "/api/settings").await,
        ),
        "octipus_get_setting" => shown(
            "Failed to get setting",
            get(
                client,
                &format!("/api/settings/{}", enc(str_arg(args, "key"))),
            )
            .await,
        ),
        "octipus_update_setting" => {
            let raw = str_arg(args, "value");
            let value = serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!(raw));
            shown(
                "Failed to update setting",
                send(
                    client,
                    Method::PUT,
                    &format!("/api/settings/{}", enc(str_arg(args, "key"))),
                    Some(json!({ "value": value })),
                )
                .await,
            )
        }
        "octipus_reset_setting" => shown(
            "Failed to reset setting",
            send(
                client,
                Method::POST,
                &format!("/api/settings/{}/reset", enc(str_arg(args, "key"))),
                None,
            )
            .await,
        ),

        // ─── skills ───
        "octipus_list_skills" | "list_skills" => {
            match read(get(client, "/api/skills").await, "skills") {
                Ok(r) => {
                    let summary = list(&r, "skills")
                        .iter()
                        .map(|s| {
                            format!(
                                "- **{}** (id: {}; {}): {}",
                                js_string(s.get("name")),
                                js_string(s.get("id")),
                                js_string(s.get("category")),
                                js_string(s.get("description"))
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    text(if summary.is_empty() {
                        "No skills found.".into()
                    } else {
                        summary
                    })
                }
                Err(e) => error(format!("Failed to list skills: {e}")),
            }
        }
        "octipus_get_skill" | "get_skill" => shown(
            "Failed to get skill",
            get(client, &format!("/api/skills/{}", id("skill_id"))).await,
        ),
        "octipus_create_skill" => {
            let mut with_default = args.clone();
            with_default
                .entry("category")
                .or_insert_with(|| json!("engineering"));
            let body = pick(&with_default, SKILL_FIELDS);
            shown(
                "Failed to create skill",
                send(
                    client,
                    Method::POST,
                    "/api/skills",
                    Some(Value::Object(body)),
                )
                .await,
            )
        }
        "octipus_update_skill" | "update_skill" => shown(
            "Failed to update skill",
            send(
                client,
                Method::PATCH,
                &format!("/api/skills/{}", id("skill_id")),
                Some(Value::Object(pick(args, SKILL_FIELDS))),
            )
            .await,
        ),
        "octipus_delete_skill" => {
            let skill = id("skill_id");
            match send(
                client,
                Method::DELETE,
                &format!("/api/skills/{skill}"),
                None,
            )
            .await
            {
                Ok(_) => text(format!("Skill \"{skill}\" deleted successfully.")),
                Err(e) => error(format!("Failed to delete skill: {e}")),
            }
        }

        // ─── tasks ───
        "octipus_list_tasks" => as_text(
            tool(
                client,
                "tasks",
                "list_tasks",
                pick(
                    args,
                    &[
                        ("status", "status"),
                        ("dueToday", "dueToday"),
                        ("category", "category"),
                        ("view", "view"),
                    ],
                ),
            )
            .await,
        ),
        "octipus_update_task" => as_text(
            tool(
                client,
                "tasks",
                "update_task",
                pick(
                    args,
                    &[
                        ("id", "id"),
                        ("title", "title"),
                        ("notes", "notes"),
                        ("status", "status"),
                        ("priority", "priority"),
                        ("category", "category"),
                        ("dueAt", "dueAt"),
                    ],
                ),
            )
            .await,
        ),
        "octipus_complete_task" => as_text(
            tool(
                client,
                "tasks",
                "complete_task",
                pick(args, &[("id", "id")]),
            )
            .await,
        ),

        // ─── tool modules ───
        "octipus_list_tools" => list_tool_modules(client).await,
        "octipus_execute_tool" => {
            let tool_args = match or_default(args, "args", json!({})) {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            match tool(
                client,
                str_arg(args, "tool_id"),
                str_arg(args, "tool_name"),
                tool_args,
            )
            .await
            {
                Ok(Some(Value::String(s))) => text(s),
                Ok(r) => json_text(r.as_ref()),
                Err(e) => error(format!("Tool execution failed: {e}")),
            }
        }
        _ => return None,
    })
}

/// Skill fields a create or update forwards (the Zod shape; unknown keys are stripped).
const SKILL_FIELDS: &[(&str, &str)] = &[
    ("name", "name"),
    ("description", "description"),
    ("category", "category"),
    ("content", "content"),
    ("principles", "principles"),
    ("bestPractices", "bestPractices"),
    ("antiPatterns", "antiPatterns"),
    ("frameworks", "frameworks"),
];

/// `if (args.x) out.x = args.x` for each key, onto `base`.
fn truthy_fields(
    args: &JsonObject,
    keys: &[&str],
    mut base: Map<String, Value>,
) -> Map<String, Value> {
    for key in keys {
        if let Some(v) = args.get(*key).filter(|v| truthy(v)) {
            base.insert((*key).to_owned(), v.clone());
        }
    }
    base
}

async fn agent_activity(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let pairs: Vec<(&str, String)> = [
        ("session_id", "sessionId"),
        ("agent_id", "agentId"),
        ("dispatch_id", "dispatchId"),
        ("after_agent_id", "afterAgentId"),
        ("after_event_id", "afterEventId"),
        ("include_events", "includeEvents"),
        ("limit", "limit"),
    ]
    .iter()
    .filter_map(|(from, to)| Some((*to, js_string(Some(args.get(*from)?)))))
    .collect();
    let result = get(client, &format!("/api/agents/activity?{}", query(&pairs))).await;
    match result {
        Ok(r) if !r.get("error").is_some_and(truthy) => text(r.to_string()),
        _ => error(
            "Agent history could not be retrieved. Check session/workspace authorization and diagnostic availability.",
        ),
    }
}

async fn agent_events(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let qs = arg(args, "after_seq")
        .map(|a| format!("?after={}", js_string(Some(a))))
        .unwrap_or_default();
    let path = format!("/api/agents/{}/events{qs}", enc(str_arg(args, "agent_id")));
    let events = match read(get(client, &path).await, "error") {
        Ok(r) if r.get("error").is_some_and(truthy) => Err(js_string(r.get("error"))),
        Ok(r) => match r.get("events") {
            Some(Value::Array(events)) => Ok(events.clone()),
            _ => Err("Agent events response is missing its event list".into()),
        },
        Err(e) => Err(e.to_string()),
    };
    match events {
        Ok(events) if events.is_empty() => text("No new events."),
        Ok(events) => text(pretty(&Value::Array(events))),
        Err(e) => error(format!("Failed to get events: {e}")),
    }
}

fn knowledge_location(r: &Value) -> String {
    let mut file = r
        .get("filePath")
        .filter(|v| truthy(v))
        .map(|v| format!(" — {}", js_string(Some(v))))
        .unwrap_or_default();
    if let Some(path) = r.get("sectionPath").and_then(Value::as_array) {
        for heading in path
            .iter()
            .filter_map(Value::as_str)
            .skip(usize::from(!file.is_empty()))
        {
            file.push_str(" — ");
            file.push_str(heading);
        }
    }
    file
}

async fn search_knowledge(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let mut body = Map::new();
    body.insert("query".into(), json!(str_arg(args, "query")));
    body.insert(
        "limit".into(),
        arg(args, "limit")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!(5)),
    );
    body.insert("mode".into(), json!(or_text(arg(args, "mode"), "hybrid")));
    let result = match tool(client, "knowledge", "search_knowledge", body)
        .await
        .and_then(|r| base(r, "results"))
    {
        Ok(r) => r,
        Err(e) => return error(format!("Failed: {e}")),
    };
    let results = list(&result, "results");
    if results.is_empty() {
        return text("No relevant knowledge found.");
    }
    let formatted = results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let kind = nullish(r.get("purpose"), r.get("sourceType"))
                .filter(|v| !v.is_null())
                .map_or_else(|| "document".to_owned(), |v| js_string(Some(v)));
            let file = knowledge_location(r);
            let summary = match r.get("abstract").filter(|v| truthy(v)) {
                Some(a) => js_string(Some(a)),
                None => match r.get("content") {
                    Some(Value::String(c)) => slice16(c, 200),
                    None | Some(Value::Null) => "undefined".into(),
                    other => js_string(other),
                },
            };
            format!(
                "**{}.** [{}] {kind}{file}\nID: {}\n{summary}",
                i + 1,
                js_string(r.get("similarity")),
                js_string(r.get("id"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    text(format!(
        "{formatted}\n\n_Use octipus_read_knowledge with an ID to get full content._"
    ))
}

async fn list_memories(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let mut pairs = Vec::new();
    if let Some(v) = arg(args, "factType").filter(|v| truthy(v)) {
        pairs.push(("factType", js_string(Some(v))));
    }
    if let Some(v) = arg(args, "limit").filter(|v| truthy(v)) {
        pairs.push(("limit", js_string(Some(v))));
    }
    if arg(args, "includeHistory").is_some_and(truthy) {
        pairs.push(("includeHistory", "true".into()));
    }
    let qs = query(&pairs);
    let path = if qs.is_empty() {
        "/api/memory".to_owned()
    } else {
        format!("/api/memory?{qs}")
    };
    match read(get(client, &path).await, "memories") {
        Ok(r) => {
            let memories = list(&r, "memories");
            if memories.is_empty() {
                return text("No memories stored.");
            }
            let lines = memories
                .iter()
                .map(|m| {
                    format!(
                        "- [{}] {} (id: {})",
                        js_string(m.get("factType")),
                        js_string(m.get("content")),
                        js_string(m.get("id"))
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            text(format!("{} memories:\n{lines}", js_string(r.get("total"))))
        }
        Err(e) => error(format!("Failed: {e}")),
    }
}

async fn list_plugins(client: &OctiClient) -> CallToolResult {
    let plugins = match read(get(client, "/api/plugins").await, "plugins") {
        Ok(r) => list(&r, "plugins"),
        Err(e) => return error(format!("Failed to list plugins: {e}")),
    };
    if plugins.is_empty() {
        return text("No plugins loaded.");
    }
    let summary = plugins
        .iter()
        .map(|p| {
            let tools = list(p, "tools")
                .iter()
                .map(|t| {
                    format!(
                        "  - {}: {}",
                        js_string(t.get("name")),
                        js_string(t.get("description"))
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let author = p
                .get("author")
                .filter(|v| truthy(v))
                .map(|a| format!(" by {}", js_string(Some(a))))
                .unwrap_or_default();
            format!(
                "**{}** v{}{author}\n{}\nTools:\n{tools}",
                js_string(p.get("name")),
                js_string(p.get("version")),
                js_string(p.get("description"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    text(summary)
}

/// The list and search tools of the profiles group: `result?.profiles || result`.
async fn profiles(
    client: &OctiClient,
    name: &str,
    args: Map<String, Value>,
    label: &str,
    empty: &str,
    with_facts: bool,
) -> CallToolResult {
    let result = match tool(client, "profiles", name, args).await {
        Ok(r) => r.unwrap_or(Value::Null),
        Err(e) => return error(format!("{label}: {e}")),
    };
    let profiles = result
        .get("profiles")
        .filter(|v| truthy(v))
        .unwrap_or(&result);
    let Some(profiles) = profiles.as_array().filter(|p| !p.is_empty()) else {
        return text(or_text(result.get("message"), empty));
    };
    let lines = profiles
        .iter()
        .map(|p| {
            let relation = p
                .get("relationship")
                .filter(|v| truthy(v))
                .map(|r| format!(", {}", js_string(Some(r))))
                .unwrap_or_default();
            let head = format!(
                "- **{}** ({}{relation})",
                js_string(p.get("name")),
                js_string(p.get("category"))
            );
            if with_facts {
                let facts = list(p, "facts")
                    .iter()
                    .map(|f| format!("{}: {}", js_string(f.get("key")), js_string(f.get("value"))))
                    .collect::<Vec<_>>()
                    .join(", ");
                let facts = if facts.is_empty() {
                    String::new()
                } else {
                    format!("\n  Facts: {facts}")
                };
                format!("{head} [ID: {}]{facts}", js_string(p.get("id")))
            } else {
                let count = nullish(p.get("factCount"), None)
                    .map_or_else(|| "0".to_owned(), |c| js_string(Some(c)));
                format!("{head} — {count} facts [ID: {}]", js_string(p.get("id")))
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    text(lines)
}

async fn list_hooks(client: &OctiClient) -> CallToolResult {
    let hooks = match read(get(client, "/api/hooks").await, "hooks") {
        Ok(r) => list(&r, "hooks"),
        Err(e) => return error(format!("Failed: {e}")),
    };
    if hooks.is_empty() {
        return text("No hooks configured.");
    }
    let lines = hooks
        .iter()
        .map(|h| {
            let cron = h
                .get("triggerConfig")
                .and_then(|c| c.get("cronExpression"))
                .filter(|v| truthy(v))
                .map(|c| format!(" [{}]", js_string(Some(c))))
                .unwrap_or_default();
            format!(
                "- **{}** ({}→{}){cron} — {}, runs: {}, next: {} [id: {}]",
                js_string(h.get("name")),
                js_string(h.get("trigger")),
                js_string(h.get("action")),
                if h.get("isEnabled").is_some_and(truthy) {
                    "enabled"
                } else {
                    "disabled"
                },
                js_string(h.get("executionCount")),
                or_text(h.get("nextRunAt"), "N/A"),
                js_string(h.get("id"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    text(lines)
}

async fn create_hook(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let key = retry_key(args);
    let created = async {
        let mut body = pick(
            args,
            &[
                ("name", "name"),
                ("description", "description"),
                ("trigger", "trigger"),
            ],
        );
        body.insert(
            "triggerConfig".into(),
            js_parse(str_arg(args, "trigger_config"))?,
        );
        body.extend(pick(args, &[("action", "action")]));
        body.insert(
            "actionConfig".into(),
            js_parse(str_arg(args, "action_config"))?,
        );
        body.insert(
            "isEnabled".into(),
            or_default(args, "is_enabled", json!(true)),
        );
        read(
            client
                .post("/api/hooks", &Value::Object(body), Some(key.clone()))
                .await,
            "nextRunAt",
        )
    };
    match created.await {
        Ok(hook) => {
            let next = hook
                .get("nextRunAt")
                .filter(|v| truthy(v))
                .map(|n| format!("\nNext run: {}", js_string(Some(n))))
                .unwrap_or_default();
            text(format!(
                "Created hook \"{}\" ({}→{}){next}\nID: {}",
                str_arg(args, "name"),
                str_arg(args, "trigger"),
                str_arg(args, "action"),
                js_string(hook.get("id"))
            ))
        }
        Err(e) => retry_notice(&e, "octipus_create_recurring_task", &key)
            .map_or_else(|| error(format!("Failed: {e}")), error),
    }
}

async fn update_hook(client: &OctiClient, args: &JsonObject) -> CallToolResult {
    let updated = async {
        let mut body = pick(args, &[("name", "name"), ("description", "description")]);
        if let Some(Value::String(t)) = arg(args, "trigger_config") {
            body.insert("triggerConfig".into(), js_parse(t)?);
        }
        if let Some(Value::String(a)) = arg(args, "action_config") {
            body.insert("actionConfig".into(), js_parse(a)?);
        }
        body.extend(pick(args, &[("is_enabled", "isEnabled")]));
        read(
            send(
                client,
                Method::PATCH,
                &format!("/api/hooks/{}", str_arg(args, "hook_id")),
                Some(Value::Object(body)),
            )
            .await,
            "name",
        )
    };
    match updated.await {
        Ok(hook) => text(format!(
            "Updated hook \"{}\" — {}",
            js_string(hook.get("name")),
            if hook.get("isEnabled").is_some_and(truthy) {
                "enabled"
            } else {
                "disabled"
            }
        )),
        Err(e) => error(format!("Failed: {e}")),
    }
}

async fn list_tool_modules(client: &OctiClient) -> CallToolResult {
    let modules = match read(get(client, "/api/tools").await, "tools") {
        Ok(r) => list(&r, "tools"),
        Err(e) => return error(format!("Failed to list tools: {e}")),
    };
    let summary: Vec<Value> = modules
        .iter()
        .map(|s| {
            let id = js_string(s.get("id"));
            let mut out = Map::new();
            for key in ["id", "name", "version", "description"] {
                if let Some(v) = s.get(key) {
                    out.insert(key.into(), v.clone());
                }
            }
            out.insert(
                "status".into(),
                s.get("status")
                    .filter(|v| truthy(v))
                    .cloned()
                    .unwrap_or(json!("active")),
            );
            if let Some(v) = s.get("statusReason") {
                out.insert("statusReason".into(), v.clone());
            }
            let tools: Vec<Value> = list(s, "tools")
                .iter()
                .map(|t| {
                    json!(format!(
                        "{id}.{}: {}",
                        js_string(t.get("name")),
                        js_string(t.get("description"))
                    ))
                })
                .collect();
            out.insert("tools".into(), Value::Array(tools));
            Value::Object(out)
        })
        .collect();
    text(pretty(&Value::Array(summary)))
}

/// A reply's interactive answer is stored apart and shown in the web app; the
/// message keeps a marker line `[[octi-ui:<id>|<title>]]`, which an MCP
/// client gets as a readable line. Same matches as Node's
/// `/^\[\[octi-ui:[0-9a-f-]{36}\|([^\]\n]*)\]\]$/gim`: a marker is a whole
/// line, where JavaScript's `^`/`$` see `\n`, `\r`, U+2028 and U+2029 as
/// line ends.
pub fn with_inline_ui_lines(content: &str) -> String {
    const OPEN: &str = "[[octi-ui:";
    let is_end = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    let mut at_line_start = true;
    while !rest.is_empty() {
        if at_line_start && let Some((title, len)) = marker(rest, OPEN, is_end) {
            let _ = write!(
                out,
                "▸ Interactive answer “{title}” — open this conversation in the Octipus web app to use it."
            );
            rest = &rest[len..];
            at_line_start = false;
            continue;
        }
        let Some(c) = rest.chars().next() else { break };
        out.push(c);
        rest = &rest[c.len_utf8()..];
        at_line_start = is_end(c);
    }
    out
}

/// The title and byte length of a marker at the start of `s`, if one ends at a line end.
fn marker<'a>(s: &'a str, open: &str, is_end: impl Fn(char) -> bool) -> Option<(&'a str, usize)> {
    let head = s.get(..open.len())?;
    if !head.eq_ignore_ascii_case(open) {
        return None;
    }
    let id = s.get(open.len()..open.len() + 36)?;
    if !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let after = &s[open.len() + 36..];
    let body = after.strip_prefix('|')?;
    let title_len = body.find([']', '\n']).unwrap_or(body.len());
    let tail = body[title_len..].strip_prefix("]]")?;
    if !tail.chars().next().is_none_or(&is_end) {
        return None;
    }
    let len = s.len() - tail.len();
    Some((&body[..title_len], len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knowledge_location_preserves_the_workbook_worksheet() {
        assert_eq!(
            knowledge_location(&json!({"filePath": "memo.md"})),
            " — memo.md"
        );
        let hit = json!({"filePath": "Finance.xlsx", "sectionPath": ["Workbook: \"Finance.xlsx\"", "Sheet: \"Actuals\""]});
        assert_eq!(
            knowledge_location(&hit),
            " — Finance.xlsx — Sheet: \"Actuals\""
        );
    }

    #[test]
    fn inline_ui_marker_becomes_the_readable_line() {
        let text = "Here it is:\n[[octi-ui:11111111-1111-4111-8111-111111111111|Loan calculator]]\nDone. [[not a marker]]";
        assert_eq!(
            with_inline_ui_lines(text),
            "Here it is:\n▸ Interactive answer “Loan calculator” — open this conversation in the Octipus web app to use it.\nDone. [[not a marker]]"
        );
        assert_eq!(with_inline_ui_lines("plain"), "plain");
        // `$` before `\r`, case-insensitive prefix and id; a marker not alone on its line stays.
        let m = "[[OCTI-UI:AAAAAAAA-1111-4111-8111-111111111111|a\rb]]\r x [[octi-ui:11111111-1111-4111-8111-111111111111|t]]";
        assert_eq!(
            with_inline_ui_lines(m),
            "▸ Interactive answer “a\rb” — open this conversation in the Octipus web app to use it.\r x [[octi-ui:11111111-1111-4111-8111-111111111111|t]]"
        );
    }

    /// KI #60: the reply text of `octipus_send_agent_message` as the pinned
    /// Node reference gives it (`mcp-server/src/tools/agents.ts`).
    #[test]
    fn send_agent_message_reply_matches_node() {
        let txt = |r: &CallToolResult| {
            (
                r.is_error == Some(true),
                r.content[0].as_text().unwrap().text.clone(),
            )
        };
        assert_eq!(
            txt(&agent_reply(&json!({ "response": "done" }), "a1")),
            (false, "done".into())
        );
        let receipt = "Message accepted for agent a1 (processing). Use octipus_get_agent_events with agent_id \"a1\" to inspect its progress and outcome.";
        for accepted in [json!({ "status": "processing" }), json!([])] {
            assert_eq!(txt(&agent_reply(&accepted, "a1")), (false, receipt.into()));
        }
        assert_eq!(
            txt(&agent_reply(&Value::Null, "a1")),
            (
                true,
                "Failed to message agent: Cannot use 'in' operator to search for 'response' in null"
                    .into()
            )
        );
    }

    #[test]
    fn javascript_string_helpers() {
        assert_eq!(enc("a b/ü?*"), "a%20b%2F%C3%BC%3F*");
        assert_eq!(
            query(&[("a", "x y".into()), ("b", "&=*".into())]),
            "a=x+y&b=%26%3D*"
        );
        assert_eq!(slice16("ab", 200), "ab");
        assert_eq!(slice16("a😀", 2).chars().count(), 1 + 1 + 16 + 4);
    }

    #[test]
    fn component_encoding_covers_every_ascii_byte_and_utf8_boundaries() {
        // Golden output from Node encodeURIComponent over ASCII 0..=127.
        let ascii: String = (0u8..=127).map(char::from).collect();
        assert_eq!(
            enc(&ascii),
            concat!(
                "%00%01%02%03%04%05%06%07%08%09%0A%0B%0C%0D%0E%0F",
                "%10%11%12%13%14%15%16%17%18%19%1A%1B%1C%1D%1E%1F",
                "%20!%22%23%24%25%26'()*%2B%2C-.%2F0123456789%3A%3B%3C%3D%3E%3F%40",
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ%5B%5C%5D%5E_%60abcdefghijklmnopqrstuvwxyz%7B%7C%7D~%7F"
            )
        );
        assert_eq!(
            enc("\u{80}\u{7ff}\u{800}😀"),
            "%C2%80%DF%BF%E0%A0%80%F0%9F%98%80"
        );
        assert_eq!(enc(""), "");
    }

    #[test]
    fn utf16_slice_preserves_whole_pairs_and_represents_split_pairs() {
        assert_eq!(slice16("a😀z", 0), "");
        assert_eq!(slice16("a😀z", 1), "a");
        assert_eq!(slice16("a😀z", 2), crate::v8_json::utf16(&[0x61, 0xd83d]));
        assert_eq!(slice16("a😀z", 3), "a😀");
        assert_eq!(slice16("a😀z", 4), "a😀z");
        assert_eq!(slice16("a😀z", usize::MAX), "a😀z");
        assert_eq!(slice16("", 1), "");
    }
}
