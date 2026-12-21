//! The `mcp_admin` tool group (src/tools/mcp-admin/index.ts): the agent
//! registers an MCP server from chat. Two gates, because a server is
//! process-wide and a `stdio` one is a command this host runs: the caller
//! must be an admin (the bar of `POST /api/mcp/servers`), and the call is
//! `configure`, ASK and dangerous, so it always raises a prompt showing the
//! exact command or URL.

use std::sync::Arc;

use octipus_models::js;
use octipus_tools::mcp_client::bridge;
use octipus_tools::mcp_client::config::{self, exposure_config_error};
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};

use super::route::{Front, block, failed, string_of};
use crate::routes::mcp::Store;

const ID: &str = "mcp_admin";

const PERMISSIONS: &[Permission] = &[Permission {
    action: "configure",
    description: "Register and connect an MCP server",
    default_level: Level::Ask,
    dangerous: true,
}];

pub(crate) struct McpAdmin {
    front: Front,
    handlers: Vec<Handler>,
}

impl McpAdmin {
    pub(crate) fn new(front: Front) -> Self {
        let p = |name, ty, description| (name, ty, description, false, None);
        let mut params = vec![
            ("name", "string", "Display name for the server", true, None),
            p(
                "transport",
                "string",
                "'stdio' (default), 'sse', or 'streamable-http'",
            ),
            p(
                "command",
                "string",
                "The command to run when transport='stdio'",
            ),
            p("args", "array", "Arguments for the command"),
            p(
                "url",
                "string",
                "Endpoint URL when transport is 'sse' or 'streamable-http'",
            ),
            p("env", "object", "Environment variables for a stdio server"),
            p("headers", "object", "HTTP headers for an http transport"),
            p(
                "requestTimeoutMs",
                "number",
                "Per-call timeout in ms, 1..3600000 (default 30000). Raise it for servers with slow tools; works for every transport.",
            ),
        ];
        let mut parameters = parameter_schema(&params);
        parameters["properties"]["args"]["items"] = json!({ "type": "string" });
        params.clear();
        Self {
            front,
            handlers: vec![Handler {
                name: "mcp_add_server",
                description: "Register an MCP server so its tools become callable through mcp_call_tool. Requires the user to approve, and only an admin may do it. Use transport=stdio with a `command`, or transport=sse / streamable-http with a `url`.",
                parameters,
                permission_action: "configure",
            }],
        }
    }
}

fn is_string_record(v: Option<&Value>) -> bool {
    v.and_then(Value::as_object)
        .is_some_and(|m| m.values().all(Value::is_string))
}

/// `buildServerConfig`: the arguments as a stored config, or what is missing.
fn build_server(args: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let s = |k: &str| match args.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(v) => js::trim(&string_of(v)).to_owned(),
    };
    let name = s("name");
    if name.is_empty() {
        return Err("A `name` is required.".into());
    }
    let transport = match args.get("transport") {
        None | Some(Value::Null) => "stdio".to_owned(),
        Some(v) => string_of(v),
    };
    if !["stdio", "sse", "streamable-http"].contains(&transport.as_str()) {
        return Err(format!(
            "Unknown transport \"{transport}\". Use stdio, sse, or streamable-http."
        ));
    }
    let (command, url) = (s("command"), s("url"));
    // Models fill optional fields with null; null means "not set".
    let exposure = args.get("exposure").filter(|v| !v.is_null());
    let tool_exposure = args.get("toolExposure").filter(|v| !v.is_null());
    if let Some(e) = exposure_config_error(exposure, tool_exposure) {
        return Err(e);
    }
    if transport == "stdio" && command.is_empty() {
        return Err("transport='stdio' needs a `command` to run.".into());
    }
    if transport != "stdio" {
        if url.is_empty() {
            return Err(format!("transport='{transport}' needs a `url`."));
        }
        let parsed =
            url::Url::parse(&url).map_err(|_| format!("`url` is not a valid URL: {url}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("`url` must be http(s), got {}:", parsed.scheme()));
        }
    }
    let mut m = Map::new();
    let id = s("id");
    m.insert(
        "id".into(),
        if id.is_empty() { slug(&name) } else { id }.into(),
    );
    m.insert("name".into(), name.into());
    m.insert(
        "command".into(),
        if transport == "stdio" {
            command
        } else {
            String::new()
        }
        .into(),
    );
    if let Some(a) = args.get("args").and_then(Value::as_array) {
        m.insert(
            "args".into(),
            a.iter().map(|v| Value::from(string_of(v))).collect(),
        );
    }
    for k in ["env", "headers"] {
        if is_string_record(args.get(k)) {
            m.insert(k.into(), args[k].clone());
        }
    }
    m.insert("transport".into(), transport.clone().into());
    if transport == "sse" {
        m.insert("sseUrl".into(), url.clone().into());
    }
    if transport == "streamable-http" {
        m.insert("postUrl".into(), url.into());
    }
    if let Some(t) = args
        .get("requestTimeoutMs")
        .filter(|v| v.as_f64().is_some_and(|n| (1.0..=3_600_000.0).contains(&n)))
    {
        m.insert("requestTimeoutMs".into(), t.clone());
    }
    if let Some(e) = exposure.filter(|e| config::is_exposure(e)) {
        m.insert("exposure".into(), e.clone());
    }
    if let Some(d) = args
        .get("description")
        .and_then(Value::as_str)
        .map(js::trim)
        .filter(|d| !d.is_empty())
    {
        m.insert(
            "description".into(),
            d.chars().take(500).collect::<String>().into(),
        );
    }
    if let Some(t) = tool_exposure {
        m.insert("toolExposure".into(), t.clone());
    }
    m.insert("isEnabled".into(), true.into());
    Ok(m)
}

/// `name.trim().toLowerCase().replace(/\s+/g, '-')` (the REST route's slug).
fn slug(name: &str) -> String {
    name.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

impl McpAdmin {
    /// `addMcpServer(args, userId)`.
    async fn add(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        // Admin gate first: a non-admin must not even get a prompt they could
        // talk the owner into approving.
        let db = self.front.state.db().map_err(|e| failed(e.to_string()))?;
        let admin: Option<bool> = if crate::pipeline::workspace::is_uuid(&ctx.user_id) {
            sqlx::query_scalar("SELECT is_admin FROM users WHERE id = $1::uuid")
                .bind(&ctx.user_id)
                .fetch_optional(db)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        if admin != Some(true) {
            return Ok(
                json!({ "error": "Only an admin can register an MCP server. Ask the owner to add it on the MCP page." }),
            );
        }
        let server = match build_server(args) {
            Ok(s) => s,
            Err(error) => return Ok(json!({ "error": error })),
        };
        let id = server["id"].as_str().unwrap_or_default().to_owned();
        let b = bridge();
        if b.server_configs()
            .iter()
            .any(|s| s.get("id").and_then(Value::as_str) == Some(id.as_str()))
        {
            return Ok(json!({
                "error": format!("An MCP server with id \"{id}\" already exists. Pick another name, or remove it on the MCP page.")
            }));
        }
        b.add_server(
            &Store(Arc::clone(&self.front.state)),
            Value::Object(server.clone()),
        )
        .await
        .map_err(|e| failed(e.message().to_owned()))?;
        tracing::info!(server_id = %id, transport = ?server.get("transport"), "MCP server registered by agent");
        Ok(match b.connect(server).await {
            Ok(connection) => {
                let tools: Vec<Value> = connection
                    .catalog()
                    .tools
                    .iter()
                    .map(|t| t.get("name").cloned().unwrap_or(Value::Null))
                    .collect();
                json!({ "added": true, "serverId": id, "connected": true, "toolCount": tools.len(), "tools": tools })
            }
            // The config is saved either way: a server that is merely down is
            // retried with /mcp reconnect rather than re-added.
            Err(e) => json!({
                "added": true,
                "serverId": id,
                "connected": false,
                "error": format!("Saved, but the connection failed: {e}"),
            }),
        })
    }
}

impl ToolGroup for McpAdmin {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "mcp_add_server" => block(self.add(args, ctx))?,
            _ => Ok(json!({ "error": format!("Tool 'mcp_admin__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        serde_json::from_value(v).expect("object")
    }

    #[test]
    fn server_config_follows_node() {
        let ok = build_server(&args(
            json!({ "name": " My Server ", "command": "npx", "args": ["a", 1] }),
        ))
        .expect("stdio");
        assert_eq!(ok["id"], "my-server");
        assert_eq!(ok["args"], json!(["a", "1"]));
        assert_eq!(ok["isEnabled"], true);
        let http = build_server(&args(json!({ "name": "n", "transport": "sse", "url": "https://x.test/sse", "command": "ignored" }))).expect("sse");
        assert_eq!(http["sseUrl"], "https://x.test/sse");
        assert_eq!(http["command"], "");
        assert!(build_server(&args(json!({ "name": "n" }))).is_err());
        assert!(
            build_server(&args(
                json!({ "name": "n", "transport": "sse", "url": "ftp://x" })
            ))
            .is_err()
        );
        assert!(build_server(&args(json!({ "name": "n", "transport": "ws" }))).is_err());
    }
}
