//! The MCP server a client connects to (port of `mcp-server/src/server.ts`,
//! `compact.ts` and `tool-deadline.ts`).
//!
//! Tools of a module that is off, or needing a capability that is not
//! configured, are hidden and refused; the state is read from `/api/modules`
//! as a session opens and every minute. With the `compact` toolset the client sees
//! three tools that search, describe and call the full set.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RunningService};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler};
use serde_json::{Value, json};

use crate::catalog::{Catalog, Entry};
use crate::client::{ModulesState, OctiClient};
use crate::tools::{self, error, pretty, text};

/// How often the modules that are on are read again.
const MODULES_REFRESH: Duration = Duration::from_mins(1);
/// Bound on a whole tool handler, including auth and local work.
pub const TOOL_DEADLINE: Duration = Duration::from_secs(30);
const SEARCH_LIMIT: usize = 10;

/// The first module read of a session and when the session opened, which
/// anchors the periodic refresh as Node's `setInterval` in `createServer` does.
pub struct FirstSync {
    pub read: tokio::task::JoinHandle<bool>,
    opened: tokio::time::Instant,
}

impl FirstSync {
    /// Refresh ticks every [`MODULES_REFRESH`] from session open, however long
    /// the first read or the handshake took.
    fn refresh_ticks(&self) -> tokio::time::Interval {
        tokio::time::interval_at(self.opened + MODULES_REFRESH, MODULES_REFRESH)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toolset {
    Full,
    Compact,
}

/// The toolset named by `--toolset` / `OCTIPUS_MCP_TOOLSET`; an unknown name is an error, not a silent full set.
pub fn parse_toolset(value: Option<&str>) -> Result<Toolset, String> {
    match value {
        None | Some("" | "full") => Ok(Toolset::Full),
        Some("compact") => Ok(Toolset::Compact),
        Some(other) => Err(format!(
            "Unknown toolset \"{other}\". Use \"full\" or \"compact\"."
        )),
    }
}

/// The handler's result, or an explicit timeout instead of hanging the client.
pub async fn with_deadline(
    run: impl Future<Output = CallToolResult>,
    limit: Duration,
) -> CallToolResult {
    tokio::time::timeout(limit, run).await.unwrap_or_else(|_| {
        error(format!(
            "Octipus tool timed out after {}ms. Its outcome may be unknown; inspect status before repeating a mutation.",
            limit.as_millis()
        ))
    })
}

/// Tools whose name or description holds the most query words; ties keep name order.
pub fn rank_tools<'a>(tools: &[&'a Tool], query: &str, limit: usize) -> Vec<&'a Tool> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|w| w.len() > 1)
        .collect();
    let mut scored: Vec<(usize, &Tool)> = tools
        .iter()
        .map(|tool| {
            let hay = format!(
                "{} {}",
                tool.name.replace('_', " "),
                tool.description.as_deref().unwrap_or_default()
            )
            .to_lowercase();
            (words.iter().filter(|w| hay.contains(**w)).count(), *tool)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, tool)| tool)
        .collect()
}

fn first_line(text: &str) -> String {
    let line = text.split('\n').next().unwrap_or_default().trim();
    if line.chars().count() > 200 {
        format!("{}...", line.chars().take(197).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn invalid_params(message: &str) -> CallToolResult {
    // How the Node SDK reported an McpError to the model: as a tool error.
    error(format!("MCP error -32602: {message}"))
}

/// Zod's issues for a text item without `text` at `content[0]`, captured from
/// the Node server (`@modelcontextprotocol/sdk` 1.x, Zod 4).
const UNDEFINED_TEXT_ISSUES: &str = include_str!("undefined-text-issues.txt");

#[derive(Clone)]
pub struct OctipusServer {
    catalog: Arc<Catalog>,
    client: Arc<OctiClient>,
    toolset: Toolset,
    /// Until the backend answers, every gated tool stays hidden.
    modules: Arc<Mutex<Option<ModulesState>>>,
}

impl OctipusServer {
    pub fn new(catalog: Arc<Catalog>, client: Arc<OctiClient>, toolset: Toolset) -> Self {
        Self {
            catalog,
            client,
            toolset,
            modules: Arc::default(),
        }
    }

    fn visible(&self, entry: &Entry) -> bool {
        if entry.modules.is_empty() && entry.capabilities.is_empty() {
            return true;
        }
        let state = self.modules.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = state.as_ref() else {
            return false;
        };
        // A tool under a module and a capability is on only when both are; not configured is off.
        entry.modules.iter().all(|m| state.enabled.contains(m))
            && entry.capabilities.iter().all(|c| {
                state
                    .capabilities
                    .as_ref()
                    .is_none_or(|caps| caps.get(c) == Some(&true))
            })
    }

    fn visible_tools(&self) -> Vec<&Tool> {
        self.catalog
            .full
            .iter()
            .filter(|e| self.visible(e))
            .map(|e| &e.tool)
            .collect()
    }

    /// Read which modules are on; true when the visible tools changed. A
    /// failed read keeps the last answer.
    pub async fn sync_modules(&self) -> bool {
        let Ok(state) = self.client.modules_state().await else {
            return false;
        };
        let before: BTreeSet<_> = self
            .visible_tools()
            .iter()
            .map(|t| t.name.clone())
            .collect();
        *self.modules.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        let after: BTreeSet<_> = self
            .visible_tools()
            .iter()
            .map(|t| t.name.clone())
            .collect();
        before != after
    }

    /// Start the first module read as the session opens, before the client
    /// initializes, as Node's `createServer` does: a `tools/list` sent before it
    /// answers sees every gated tool hidden, one sent after sees the answer.
    pub fn start_sync(&self) -> FirstSync {
        let server = self.clone();
        FirstSync {
            opened: tokio::time::Instant::now(),
            read: tokio::spawn(async move { server.sync_modules().await }),
        }
    }

    /// Keep the gating current for one connection and tell the client when its list changed.
    async fn keep_modules_synced(self, peer: Peer<RoleServer>, first: FirstSync) {
        let mut tick = first.refresh_ticks();
        let FirstSync { read, .. } = first;
        // Like Node, a first read that lands after the client connected is announced; one
        // that landed during the handshake is not, the client lists after it anyway.
        let announce_first = async {
            if !read.is_finished() && read.await.unwrap_or(false) {
                let _ = peer.notify_tool_list_changed().await;
            }
        };
        // Node's `setInterval` runs beside the first read, never after it.
        let refresh = async {
            loop {
                tick.tick().await;
                if self.sync_modules().await {
                    // The client may be gone; the next list still answers correctly.
                    let _ = peer.notify_tool_list_changed().await;
                }
            }
        };
        tokio::join!(announce_first, refresh);
    }

    /// Serve one connection until it closes, with the module refresh beside it.
    /// `first` is the read [`Self::start_sync`] began when the session opened.
    pub async fn run(self, service: RunningService<RoleServer, Self>, first: FirstSync) {
        let sync = tokio::spawn(self.keep_modules_synced(service.peer().clone(), first));
        let _ = service.waiting().await;
        sync.abort();
    }

    /// A call on the full set: unknown, disabled and invalid calls are tool errors.
    pub async fn call_full(&self, name: &str, args: JsonObject) -> CallToolResult {
        let Some(entry) = self.catalog.full_entry(name) else {
            return invalid_params(&format!("Tool {name} not found"));
        };
        if !self.visible(entry) {
            return invalid_params(&format!("Tool {name} disabled"));
        }
        if let Some(why) = entry.invalid(&Value::Object(args.clone())) {
            return invalid_params(&format!(
                "Input validation error: Invalid arguments for tool {name}: {why}"
            ));
        }
        with_deadline(tools::call(&self.client, name, &args), TOOL_DEADLINE).await
    }

    async fn call_compact(&self, name: &str, args: JsonObject) -> CallToolResult {
        let Some(entry) = self.catalog.compact_entry(name) else {
            return invalid_params(&format!("Tool {name} not found"));
        };
        if let Some(why) = entry.invalid(&Value::Object(args.clone())) {
            return invalid_params(&format!(
                "Input validation error: Invalid arguments for tool {name}: {why}"
            ));
        }
        let str_arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
        match name {
            "octipus_search_tools" => {
                let tools = self.visible_tools();
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(SEARCH_LIMIT);
                let hits = rank_tools(&tools, str_arg("query"), limit);
                let mut out = json!({
                    "tools": hits.iter().map(|t| json!({ "name": t.name, "description": first_line(t.description.as_deref().unwrap_or_default()) })).collect::<Vec<_>>(),
                    "available": tools.len(),
                });
                if hits.is_empty()
                    && let Some(map) = out.as_object_mut()
                {
                    map.insert("hint".into(), json!("No tool matched these words. Try other words, or a broader one such as \"agent\", \"session\" or \"task\"."));
                }
                text(pretty(&out))
            }
            "octipus_describe_tool" => {
                let wanted = str_arg("name");
                match self.visible_tools().into_iter().find(|t| t.name == wanted) {
                    Some(tool) => text(pretty(&json!({
                        "name": tool.name,
                        "description": tool.description.as_deref().unwrap_or_default(),
                        "inputSchema": Value::Object((*tool.input_schema).clone()),
                    }))),
                    None => error(format!(
                        "Unknown or unavailable Octipus tool \"{wanted}\". Find tools with octipus_search_tools."
                    )),
                }
            }
            _ => {
                let target = str_arg("name");
                if self.catalog.compact_entry(target).is_some() {
                    return error(format!(
                        "\"{target}\" is called directly, not through octipus_call_tool."
                    ));
                }
                let inner = args
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                Box::pin(self.call_full(target, inner)).await
            }
        }
    }
}

impl ServerHandler for OctipusServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        );
        info.server_info = Implementation::new("octipus", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = match self.toolset {
            Toolset::Full => self.visible_tools().into_iter().cloned().collect(),
            Toolset::Compact => self
                .catalog
                .compact
                .iter()
                .map(|e| e.tool.clone())
                .collect(),
        };
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let result = match self.toolset {
            Toolset::Full => self.call_full(&request.name, args).await,
            Toolset::Compact => self.call_compact(&request.name, args).await,
        };
        if tools::is_undefined_text(&result) {
            // The Node SDK's own check of the handler's result, Zod issues and all.
            return Err(ErrorData::invalid_params(
                format!("MCP error -32602: Invalid tools/call result: {UNDEFINED_TEXT_ISSUES}"),
                None,
            ));
        }
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initial_sync_starts_without_a_peer_and_preserves_state_on_failed_reads() {
        use std::collections::VecDeque;

        use axum::http::StatusCode;
        use axum::routing::get;
        use tokio::sync::Notify;

        let ready = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let replies = Arc::new(Mutex::new(VecDeque::from([
            (
                StatusCode::OK,
                r#"{"enabled":[],"capabilities":[{"id":"embedding","on":true}]}"#,
            ),
            (
                StatusCode::OK,
                r#"{"enabled":[],"capabilities":[{"id":"embedding","on":true}]}"#,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"fixture unavailable"}"#,
            ),
            (StatusCode::OK, "not-json"),
            (StatusCode::OK, r#"{"enabled":[],"capabilities":[]}"#),
        ])));
        let app = axum::Router::new().route(
            "/api/modules",
            get({
                let (ready, release, replies) = (ready.clone(), release.clone(), replies.clone());
                move || {
                    let (ready, release, replies) =
                        (ready.clone(), release.clone(), replies.clone());
                    async move {
                        let (first, reply) = {
                            let mut replies = replies.lock().expect("fixture replies");
                            (
                                replies.len() == 5,
                                replies.pop_front().expect("one reply per read"),
                            )
                        };
                        if first {
                            ready.notify_one();
                            release.notified().await;
                        }
                        reply
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let backend = tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        let server = OctipusServer::new(
            Arc::new(crate::catalog::load().expect("catalog")),
            Arc::new(OctiClient::new(&url, crate::auth::AuthConfig::default())),
            Toolset::Full,
        );
        let entry = server
            .catalog
            .full_entry("octipus_search_knowledge")
            .expect("gated tool");
        let first = server.start_sync();
        tokio::time::timeout(Duration::from_secs(2), ready.notified())
            .await
            .expect("read before handshake");
        assert!(!first.read.is_finished());
        assert!(!server.visible(entry));
        release.notify_one();
        assert!(first.read.await.expect("initial read"));
        assert!(server.visible(entry));
        assert!(
            !server.sync_modules().await,
            "identical state needs no notification"
        );
        assert!(
            !server.sync_modules().await,
            "HTTP failure keeps the last state"
        );
        assert!(server.visible(entry));
        assert!(
            !server.sync_modules().await,
            "invalid JSON keeps the last state"
        );
        assert!(server.visible(entry));
        assert!(
            server.sync_modules().await,
            "capability removal changes the list"
        );
        assert!(!server.visible(entry));
        assert!(replies.lock().expect("fixture replies").is_empty());
        backend.abort();
        assert!(backend.await.expect_err("backend stopped").is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_is_anchored_at_session_open_not_at_the_first_read() {
        let server = OctipusServer::new(
            Arc::new(crate::catalog::load().expect("catalog")),
            Arc::new(OctiClient::new(
                "http://127.0.0.1:9",
                crate::auth::AuthConfig::default(),
            )),
            Toolset::Full,
        );
        let opened = tokio::time::Instant::now();
        let first = server.start_sync();
        // A slow first read and handshake: the refresh loop only starts now.
        tokio::time::advance(Duration::from_secs(45)).await;
        let mut tick = first.refresh_ticks();
        assert_eq!(tick.tick().await, opened + MODULES_REFRESH);
        assert_eq!(tick.tick().await, opened + 2 * MODULES_REFRESH);
        first.read.abort();
    }

    #[test]
    fn parse_toolset_rejects_unknown_names() {
        assert_eq!(parse_toolset(None), Ok(Toolset::Full));
        assert_eq!(parse_toolset(Some("compact")), Ok(Toolset::Compact));
        assert!(
            parse_toolset(Some("tiny"))
                .expect_err("unknown")
                .contains("Unknown toolset")
        );
    }

    #[test]
    fn rank_tools_orders_by_matched_words_then_name() {
        let tools = [
            Tool::new(
                "octipus_spawn_agent",
                "Spawn a new autonomous agent",
                Arc::new(JsonObject::new()),
            ),
            Tool::new(
                "octipus_list_agents",
                "List running agents",
                Arc::new(JsonObject::new()),
            ),
            Tool::new(
                "octipus_health",
                "Health status",
                Arc::new(JsonObject::new()),
            ),
        ];
        let refs: Vec<&Tool> = tools.iter().collect();
        let names: Vec<_> = rank_tools(&refs, "spawn agent", 5)
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["octipus_spawn_agent", "octipus_list_agents"]);
        assert!(rank_tools(&refs, "zzz", 5).is_empty());
    }

    #[tokio::test]
    async fn deadline_answers_with_a_timeout_and_keeps_results() {
        let hung = with_deadline(std::future::pending(), Duration::from_millis(10)).await;
        assert_eq!(hung.is_error, Some(true));
        assert!(format!("{:?}", hung.content).contains("outcome may be unknown"));
        let done = with_deadline(async { text("3") }, Duration::from_millis(10)).await;
        assert_ne!(done.is_error, Some(true));
    }

    #[test]
    fn first_line_is_trimmed_and_bounded() {
        assert_eq!(first_line("  one\ntwo"), "one");
        assert_eq!(first_line(&"x".repeat(250)).len(), 200);
    }
}
