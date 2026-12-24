//! Run-scoped stdio server (port of `mcp-server/src/agent-bridge.ts`): a CLI
//! agent started by Octipus sees only the tools its parent issued, reached
//! through the loopback capability in `OCTIPUS_AGENT_URL` / `OCTIPUS_AGENT_KEY`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::Url;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
    PaginatedRequestParams, ProgressNotificationParam, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use crate::auth::env;
use crate::tools::error;

/// Claude Code drops a call with no response or progress for 1800 s; `collect_children` can wait an hour.
const HEARTBEAT: Duration = Duration::from_secs(15);

/// Antigravity shows its model only the names of MCP tools and leaves the
/// parameters in files, which a run without file tools cannot read. A tool with
/// this key arrives in full; other clients ignore it.
const ALWAYS_LOAD: &str = "antigravity/alwaysLoad";

/// Antigravity drops tools without a word once the full ones pass about 60 KB.
/// The rest stay callable by name, and `describe_tool` has their parameters.
const ALWAYS_LOAD_BYTES: usize = 40_000;

/// Marks the tools to show in full, first come first served, up to [`ALWAYS_LOAD_BYTES`].
fn mark_always_load(listed: &mut Value) {
    let mut used = 0;
    for tool in listed["tools"].as_array_mut().into_iter().flatten() {
        let size = tool.to_string().len();
        if used + size <= ALWAYS_LOAD_BYTES {
            used += size;
            tool["_meta"] = json!({ ALWAYS_LOAD: true });
        }
    }
}

/// Collects a call that outlasted [`AgentBridge::call_limit`].
const WAIT_TOOL: &str = "wait_for_tool";

type Running = AbortOnDropHandle<Result<Value, String>>;

#[derive(Clone)]
pub struct AgentBridge {
    url: Url,
    key: String,
    http: reqwest::Client,
    /// Some clients cut every tool call off after a fixed time and let nobody
    /// change it (Antigravity over ACP: 3 minutes). A call that takes longer
    /// than this is answered with "still running" and goes on; the agent
    /// collects its result with [`WAIT_TOOL`].
    call_limit: Option<Duration>,
    /// Calls answered that way, by the id the agent got.
    running: Arc<Mutex<HashMap<String, Running>>>,
}

impl AgentBridge {
    /// Only a plain-HTTP loopback endpoint with a capability key is accepted.
    pub fn from_env() -> Result<Self, String> {
        let url = Url::parse(&env("OCTIPUS_AGENT_URL").unwrap_or_default())
            .map_err(|_| "Invalid URL".to_owned())?;
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("Agent bridge must be an HTTP loopback endpoint".into());
        }
        let key = env("OCTIPUS_AGENT_KEY").ok_or("Missing agent bridge capability")?;
        // No response timeout: the CLI's own tool timeout bounds the call, and
        // its cancellation drops this request. No redirects: node:http does
        // not follow them, and following one would send the capability and
        // tool arguments past the validated loopback endpoint.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let call_limit = env("OCTIPUS_AGENT_CALL_LIMIT_SECONDS")
            .and_then(|s| s.parse().ok())
            .map(Duration::from_secs);
        Ok(Self {
            url,
            key,
            http,
            call_limit,
            running: Arc::default(),
        })
    }

    async fn request(&self, path: &str, body: Option<Value>) -> Result<Value, String> {
        let url = self.url.join(path).map_err(|e| e.to_string())?;
        let req = match body {
            Some(body) => self.http.post(url).body(body.to_string()),
            None => self.http.get(url),
        };
        let res = req
            .header("Authorization", format!("Bearer {}", self.key))
            .header("Content-Type", "application/json")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        let text = res.text().await.map_err(|e| e.to_string())?;
        let result: Value = serde_json::from_str(&text)
            .map_err(|e| crate::v8_json::parse_error(&text).unwrap_or_else(|| e.to_string()))?;
        if !status.is_success() {
            return Err(format!(
                "Agent bridge rejected request ({}): {result}",
                status.as_u16()
            ));
        }
        Ok(result)
    }
}

impl AgentBridge {
    async fn call(&self, name: &str, arguments: Map<String, Value>) -> Result<Value, String> {
        let body = json!({ "name": name, "arguments": arguments });
        let Some(limit) = self.call_limit else {
            return self.request("/call", Some(body)).await;
        };
        let running = || self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let (id, mut call) = if name == WAIT_TOOL {
            let id = body["arguments"]["call"].as_str().unwrap_or_default();
            let call = running().remove(id).ok_or_else(|| {
                format!("No call \"{id}\" is running. Its result was already returned, or the id is wrong.")
            })?;
            (id.to_owned(), call)
        } else {
            let bridge = self.clone();
            let call = tokio::spawn(async move { bridge.request("/call", Some(body)).await });
            (Uuid::new_v4().to_string(), AbortOnDropHandle::new(call))
        };
        if let Ok(done) = tokio::time::timeout(limit, &mut call).await {
            return done.map_err(|e| e.to_string())?;
        }
        running().insert(id.clone(), call);
        let text = format!(
            "Still running, this is not a result. The call goes on. Call {WAIT_TOOL} with {{\"call\":\"{id}\"}} now, and again while it says so. Do not repeat the original call, and do not finish before you have its result."
        );
        Ok(json!({ "content": [{ "type": "text", "text": text }] }))
    }
}

/// Shell fallback for CLIs without a per-run MCP configuration interface
/// (port of `mcp-server/src/agent-bridge-client.ts`):
/// `tools` | `call <tool-name> <JSON arguments>`. Prints the bridge's answer
/// as one JSON line; exit 1 on an error or a tool result with `isError`.
pub async fn client(args: &[String]) -> Result<bool, String> {
    let operation = args.first().map(String::as_str);
    let body = match operation {
        Some("tools") => None,
        Some("call") => {
            let raw = args
                .get(2)
                .map(String::as_str)
                .filter(|a| !a.is_empty())
                .unwrap_or("{}");
            let arguments: Value = serde_json::from_str(raw)
                .map_err(|e| crate::v8_json::parse_error(raw).unwrap_or_else(|| e.to_string()))?;
            Some(json!({ "name": args.get(1), "arguments": arguments }))
        }
        _ => return Err("Usage: tools | call <tool-name> <JSON arguments>".into()),
    };
    let bridge = AgentBridge::from_env()?;
    let path = if body.is_some() { "/call" } else { "/tools" };
    let result = bridge.request(path, body).await?;
    println!("{result}");
    Ok(!result.get("isError").is_some_and(crate::client::truthy))
}

impl ServerHandler for AgentBridge {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("octipus-agent", "1.0.0");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = self
            .request("/tools", None)
            .await
            .map_err(|e| ErrorData::internal_error(e, None))?;
        if self.call_limit.is_some()
            && let Some(list) = tools["tools"].as_array_mut()
        {
            // First, so that it is always shown in full.
            list.insert(0, json!({ "name": WAIT_TOOL,
                "description": "Keep waiting for a tool call that was answered with \"still running\". Returns that call's result, or \"still running\" again.",
                "inputSchema": { "type": "object", "required": ["call"],
                    "properties": { "call": { "type": "string", "description": "The id from the \"still running\" answer" } } } }));
        }
        mark_always_load(&mut tools);
        serde_json::from_value(tools).map_err(|e| ErrorData::internal_error(e.to_string(), None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Aborted on drop, also when the client cancels the call.
        let _heartbeat = context.meta.get_progress_token().map(|token| {
            let peer = context.peer.clone();
            AbortOnDropHandle::new(tokio::spawn(async move {
                let mut tick = tokio::time::interval(HEARTBEAT);
                tick.tick().await;
                for progress in 1u32..=u32::MAX {
                    tick.tick().await;
                    // The response itself still reports the outcome.
                    let _ = peer
                        .notify_progress(ProgressNotificationParam::new(
                            token.clone(),
                            f64::from(progress),
                        ))
                        .await;
                }
            }))
        });
        let arguments = request.arguments.unwrap_or_default();
        // Pass cancellation through so the backend sees the drop and keeps the
        // result; rmcp does not drop this future on notifications/cancelled.
        let call = tokio::select! {
            r = self.call(&request.name, arguments) => r,
            () = context.ct.cancelled() => Err("This operation was aborted".to_owned()),
        };
        let result = call
            .and_then(|r| serde_json::from_value::<CallToolResult>(r).map_err(|e| e.to_string()))
            .unwrap_or_else(error);
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_are_shown_in_full_up_to_the_limit() {
        let tool = |name: &str, size: usize| json!({ "name": name, "description": "d".repeat(size), "inputSchema": {} });
        let mut listed = json!({ "tools": [tool("a", 10), tool("b", 30_000), tool("c", 30_000), tool("d", 10)] });
        mark_always_load(&mut listed);
        let marked: Vec<bool> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["_meta"][ALWAYS_LOAD] == true)
            .collect();
        assert_eq!(marked, [true, true, false, true]);
        let mut none = json!({});
        mark_always_load(&mut none);
    }
}
