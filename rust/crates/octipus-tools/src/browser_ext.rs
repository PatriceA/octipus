//! `browser-ext` (src/tools/browser-ext/index.ts) and the bridge it talks
//! through (`BrowserBridgeService`, src/api/browser-bridge.ts): the user's
//! own browser, driven by the Octipus companion extension over a WebSocket.
//!
//! The socket endpoint is the WS gateway's (not native yet); it hands the
//! connection to [`BrowserBridge::register_connection`] as a channel of
//! outgoing frames and feeds the extension's answers to
//! [`BrowserBridge::handle_result`]. Commands are answered in order of their
//! ids, time out after 30 s, and fail at once without a connection.
//!
//! A saved Login filled into the browser (`fill_login`) protects it: only
//! the user who connected it, in the workspace it was filled in, may use it;
//! scripts, cookies, storage and raw captures are refused; answers are
//! masked and errors withheld.
//!
//! No tool acts on Octipus itself ([`OwnAddresses`]): not on a tab that shows
//! it, not on its address, and no answer carries its session cookie. The
//! extension gets the addresses with each command and checks again where it
//! acts, frames and redirects included.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use octipus_models::js::buffer_from_base64;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::browser::SavedLogin;
use crate::credential_redaction::redact_credential_data;
use crate::git::js_string;
use crate::own_address::{OwnAddresses, session_cookie};
use crate::permissions::{Level, Permission};
use crate::tool_media::{TOOL_MEDIA_KEY, keep_tool_image};
use crate::{Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, parameter_schema};

const ID: &str = "browser-ext";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

type Pending = HashMap<String, oneshot::Sender<Result<Value, String>>>;

#[derive(Default)]
struct Link {
    ws: Option<mpsc::UnboundedSender<String>>,
    connected: bool,
    info: Map<String, Value>,
    /// Bumped per connection: Node compares the `extensionInfo` object's identity.
    generation: u64,
    pending: Pending,
}

/// `getStatus()` plus the connection's generation.
#[derive(Debug, Clone)]
pub struct BridgeStatus {
    pub connected: bool,
    pub extension_info: Map<String, Value>,
    pub pending_commands: usize,
    pub generation: u64,
}

/// `BrowserBridgeService`.
#[derive(Default)]
pub struct BrowserBridge {
    link: std::sync::Mutex<Link>,
}

impl BrowserBridge {
    fn link(&self) -> std::sync::MutexGuard<'_, Link> {
        self.link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn reject_all(link: &mut Link, reason: &str) {
        for (_, tx) in link.pending.drain() {
            let _ = tx.send(Err(reason.to_owned()));
        }
    }

    /// A new extension connection replaces the previous one.
    pub fn register_connection(&self, ws: mpsc::UnboundedSender<String>, info: Map<String, Value>) {
        let mut link = self.link();
        if link.ws.take().is_some() {
            Self::reject_all(&mut link, "Browser extension reconnected");
        }
        tracing::info!(version = ?info.get("version"), tab_count = ?info.get("tabCount"), "Browser extension connected");
        link.ws = Some(ws);
        link.connected = true;
        link.info = info;
        link.generation += 1;
    }

    pub fn handle_disconnect(&self) {
        let mut link = self.link();
        link.ws = None;
        link.connected = false;
        Self::reject_all(&mut link, "Browser extension disconnected");
        tracing::info!("Browser extension disconnected");
    }

    /// The extension's answer to command `id` (`error` set = refused).
    pub fn handle_result(&self, id: &str, result: Value, error: Option<&str>) {
        let Some(tx) = self.link().pending.remove(id) else {
            return;
        };
        let _ = tx.send(match error.filter(|e| !e.is_empty()) {
            Some(e) => Err(e.to_owned()),
            None => Ok(result),
        });
    }

    #[must_use]
    pub fn status(&self) -> BridgeStatus {
        let link = self.link();
        BridgeStatus {
            connected: link.connected,
            extension_info: link.info.clone(),
            pending_commands: link.pending.len(),
            generation: link.generation,
        }
    }

    /// `extensionInfo.loginUnsafe = true` on the current connection.
    fn mark_login_unsafe(&self) {
        self.link()
            .info
            .insert("loginUnsafe".into(), Value::Bool(true));
    }

    /// `sendCommand`: send and wait for the extension's answer, but never act
    /// on Octipus itself (`own`) or hand on what it shows.
    ///
    /// # Errors
    /// Not connected, not sent, timed out, the extension's error, or a tab,
    /// address or answer of Octipus itself.
    pub async fn send_command(
        &self,
        command: &str,
        params: Value,
        timeout: Duration,
        own: &OwnAddresses,
    ) -> Result<Value, String> {
        let text = |e: ToolError| e.message().to_owned();
        let generation = self.status().generation;
        let params = match params {
            Value::Object(params) => Value::Object(
                self.keep_off_own(own, generation, command, &params)
                    .await
                    .map_err(text)?,
            ),
            other => other,
        };
        let answer = self
            .send_to_connection(command, params, timeout, Some(generation), own)
            .await?;
        without_own(own, command, answer).map_err(text)
    }

    /// [`Self::send_command`] without its checks, for a caller that did them;
    /// the extension gets `own` and checks again.
    async fn send_to_connection(
        &self,
        command: &str,
        params: Value,
        timeout: Duration,
        generation: Option<u64>,
        own: &OwnAddresses,
    ) -> Result<Value, String> {
        let id = uuid::Uuid::new_v4().to_string();
        let rx = {
            let mut link = self.link();
            if generation.is_some_and(|expected| expected != link.generation) {
                return Err("Browser extension reconnected".into());
            }
            let ws = match (&link.ws, link.connected) {
                (Some(ws), true) => ws.clone(),
                _ => {
                    return Err(
                        "Browser extension is not connected. Open Chromium with Octipus extension installed.".into(),
                    );
                }
            };
            let (tx, rx) = oneshot::channel();
            link.pending.insert(id.clone(), tx);
            let mut frame =
                json!({ "type": "command", "id": id, "command": command, "params": params });
            if !own.is_empty() {
                frame["own"] = own.to_json();
            }
            if let Err(err) = ws.send(frame.to_string()) {
                link.pending.remove(&id);
                return Err(format!("Failed to send command: {err}"));
            }
            rx
        };
        // Removes the entry on every exit, including the caller dropping
        // this future mid-wait (a cancelled tool call).
        let _pending = PendingGuard {
            bridge: self,
            id: &id,
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("Browser extension disconnected".into()),
            Err(_) => Err(format!(
                "Browser command \"{command}\" timed out after {}ms",
                timeout.as_millis()
            )),
        }
    }

    /// The arguments of a call that keeps off Octipus itself, with the tab it
    /// was checked for.
    async fn keep_off_own(
        &self,
        own: &OwnAddresses,
        generation: u64,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ToolError> {
        if own.is_empty() {
            return Ok(args.clone());
        }
        let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
        if own.holds(text("url")) || (name == "set_cookies" && session_cookie(text("name"))) {
            return Err(failed(OWN_PAGE));
        }
        let mut args = args.clone();
        if TABLESS.contains(&name) {
            return Ok(args);
        }
        let answer = self
            .send_to_connection(
                "get_tabs",
                json!({}),
                COMMAND_TIMEOUT,
                Some(generation),
                own,
            )
            .await
            .map_err(failed)?;
        let tabs = answer
            .get("tabs")
            .and_then(Value::as_array)
            .ok_or_else(|| failed("The browser did not list its tabs"))?;
        let id = |tab: &Value| {
            tab.get("tabId")
                .or_else(|| tab.get("id"))
                .and_then(Value::as_f64)
        };
        let asked = args.get("tabId").filter(|v| crate::truthy(Some(v)));
        // Without a tab the extension takes the active one of its window;
        // each window has one.
        let targets: Vec<&Value> = tabs
            .iter()
            .filter(|tab| match asked {
                Some(asked) => id(tab).is_some() && id(tab) == asked.as_f64(),
                None => tab["active"] == true,
            })
            .collect();
        if asked.is_some() && targets.is_empty() {
            return Err(failed("Target browser tab not found"));
        }
        if targets
            .iter()
            .any(|tab| own.holds(tab["url"].as_str().unwrap_or_default()))
        {
            return Err(failed(OWN_PAGE));
        }
        if let (None, [tab]) = (asked, targets.as_slice())
            && let Some(id) = tab.get("tabId").or_else(|| tab.get("id"))
        {
            args.insert("tabId".into(), id.clone());
        }
        Ok(args)
    }
}

struct PendingGuard<'a> {
    bridge: &'a BrowserBridge,
    id: &'a str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.bridge.link().pending.remove(self.id);
    }
}

/// The services beyond the bridge.
pub trait BrowserExtHost: Send + Sync + 'static {
    /// `getVault().getLoginAuthorized(context, name, origin)`.
    fn login(
        &self,
        ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> impl Future<Output = Result<Option<SavedLogin>, String>> + Send;
    /// `getVault().redactLoginDiagnostics(userId, workspaceId, data)`.
    fn redact_login_diagnostics(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
        data: Value,
    ) -> impl Future<Output = Result<Value, String>> + Send;
    /// Where this install itself is used.
    fn own_addresses(&self) -> impl Future<Output = Result<OwnAddresses, String>> + Send;
    /// `monitorRepository.retainedTab(tabId)`: a monitor keeps the tab open.
    fn retained_tab(&self, tab_id: i64) -> impl Future<Output = Result<bool, String>> + Send;
}

#[derive(Default)]
struct ExtState {
    /// `protectedUsers`: `<userId>:<browserId>` → Login values to mask.
    protected_users: HashMap<String, Vec<String>>,
    /// `protectedScopes`: the workspace a Login was filled in.
    protected_scopes: HashMap<String, Option<String>>,
    /// `agentTabs`: tabs an agent opened (closed when it finishes).
    agent_tabs: HashMap<String, Vec<i64>>,
}

/// The `browser-ext` group.
pub struct BrowserExt<H: BrowserExtHost> {
    bridge: Arc<BrowserBridge>,
    host: H,
    workspace: WorkspaceConfig,
    handlers: Vec<Handler>,
    state: Mutex<ExtState>,
}

const GUARDED: [&str; 9] = [
    "evaluate",
    "screenshot",
    CAPTURE,
    "get_cookies",
    "set_cookies",
    "get_storage",
    "set_storage",
    "get_network",
    "get_console",
];

/// [`PageCapture`]'s command: the extension opens the page in a tab of its own
/// and closes it, whatever happens here meanwhile. No tool has this name.
const CAPTURE: &str = "capture_page";

const OWN_PAGE: &str = "This is Octipus itself. The browser tools do not act on it, whatever is allowed: only a person uses it there. For another page open a new tab, or name the tabId.";

/// Tools that name no tab: the others act on `tabId`, or the active tab.
const TABLESS: [&str; 5] = ["get_tabs", "new_tab", CAPTURE, "get_cookies", "set_cookies"];

fn failed(m: impl Into<String>) -> ToolError {
    ToolError::Failed(m.into())
}

fn http_url(v: &Value) -> Option<bool> {
    v.as_str().map(|u| {
        u.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("http:"))
            || u.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("https:"))
    })
}

impl<H: BrowserExtHost> BrowserExt<H> {
    #[must_use]
    pub fn new(bridge: Arc<BrowserBridge>, host: H, workspace: WorkspaceConfig) -> Self {
        Self {
            bridge,
            host,
            workspace,
            handlers: handlers(),
            state: Mutex::new(ExtState::default()),
        }
    }

    /// `closeAgentTabs`: close the tabs an agent opened, except the ones a monitor keeps.
    pub async fn close_agent_tabs(&self, agent_id: &str) {
        let Some(tabs) = self.state.lock().await.agent_tabs.remove(agent_id) else {
            return;
        };
        for tab in tabs {
            let closed = async {
                if self.host.retained_tab(tab).await? {
                    return Ok(Value::Null);
                }
                let own = self.host.own_addresses().await?;
                let params = json!({ "tabId": tab });
                self.bridge
                    .send_command("close_tab", params, COMMAND_TIMEOUT, &own)
                    .await
            };
            if let Err(err) = closed.await {
                tracing::debug!(%err, agent_id, tab, "Failed to auto-close browser tab");
            }
        }
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let mut state = self.state.lock().await;
        let status = self.bridge.status();
        let info = status.extension_info;
        let info_user = info.get("userId").filter(|v| crate::truthy(Some(v)));
        if info_user.is_some_and(|u| u.as_str() != Some(ctx.user_id.as_str())) {
            return Err(failed("Browser extension access denied"));
        }
        let key = browser_key(ctx, &info);
        let protected = state.protected_users.contains_key(&key)
            || info.get("loginProtected") == Some(&Value::Bool(true));
        if protected && info.get("userId").and_then(Value::as_str) != Some(ctx.user_id.as_str()) {
            return Err(failed(
                "Reconnect this saved Login browser with your personal API token",
            ));
        }
        let scope: Option<Value> = match state.protected_scopes.get(&key) {
            Some(s) => Some(s.clone().map_or(Value::Null, Value::String)),
            None => info.get("loginWorkspaceId").cloned(),
        };
        let own_scope = ctx.workspace_id.clone().map_or(Value::Null, Value::String);
        if protected && (ctx.in_space || scope.as_ref() != Some(&own_scope)) {
            return Err(failed(
                "This saved Login browser belongs to another private workspace",
            ));
        }
        let off_http = name == "navigate" && args.get("url").and_then(http_url) == Some(false);
        if protected && off_http {
            return Err(failed("Saved Login browsers only allow HTTP(S) navigation"));
        }
        if protected && GUARDED.contains(&name) {
            return Err(failed(
                "This browser contains a saved Login. Script execution, cookies, storage and raw captures are disabled; use normal page controls.",
            ));
        }
        if name == "evaluate" || off_http {
            self.bridge.mark_login_unsafe();
        }
        let own = self.host.own_addresses().await.map_err(failed)?;
        let args = &self
            .bridge
            .keep_off_own(&own, status.generation, name, args)
            .await?;
        let withheld = || {
            failed(
                "Browser command failed in a protected Login session; credential-bearing details withheld",
            )
        };
        let result = if name == "observe" {
            if status.connected
                && ctx.trigger == "monitor"
                && info_user.and_then(Value::as_str) != Some(ctx.user_id.as_str())
            {
                return Err(failed(
                    "Connect your browser with a personal API token to run a monitor probe",
                ));
            }
            // Observe only the connection whose owner and saved Login scope
            // we just checked. A reconnect may replace it while this runs.
            self.bridge
                .send_to_connection(
                    "observe",
                    Value::Object(args.clone()),
                    COMMAND_TIMEOUT,
                    Some(status.generation),
                    &own,
                )
                .await
                .map_err(failed)
        } else {
            self.handle(&mut state, name, args, ctx, &key, &own).await
        };
        let result = result.and_then(|answer| without_own(&own, name, answer));
        let result = match result {
            Ok(v) => v,
            Err(e) => {
                return Err(if protected || state.protected_users.contains_key(&key) {
                    withheld()
                } else {
                    e
                });
            }
        };
        let safe = match state.protected_users.get(&key) {
            Some(mask) => redact_credential_data(&result, mask),
            None => result,
        };
        if !protected {
            return Ok(safe);
        }
        self.host
            .redact_login_diagnostics(&ctx.user_id, ctx.workspace_id.as_deref(), safe)
            .await
            .map_err(|_| withheld())
    }

    async fn send(
        &self,
        command: &str,
        params: Value,
        own: &OwnAddresses,
    ) -> Result<Value, ToolError> {
        self.bridge
            .send_to_connection(command, params, COMMAND_TIMEOUT, None, own)
            .await
            .map_err(failed)
    }

    async fn handle(
        &self,
        state: &mut ExtState,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        key: &str,
        own: &OwnAddresses,
    ) -> Result<Value, ToolError> {
        let pick = |keys: &[&str]| {
            Value::Object(
                keys.iter()
                    .filter_map(|k| args.get(*k).map(|v| ((*k).to_owned(), v.clone())))
                    .collect(),
            )
        };
        match name {
            "fill_login" => self.fill_login(state, args, ctx, key, own).await,
            "get_tabs" => self.send("get_tabs", json!({}), own).await,
            CAPTURE => match self.send(CAPTURE, pick(&["url", "settle"]), own).await {
                Err(e) if e.message().starts_with("Unknown command") => Err(failed(
                    "Reload the Octipus browser extension to take pictures of pages",
                )),
                answer => answer,
            },
            "new_tab" => {
                let result = self.send("new_tab", pick(&["url", "active"]), own).await?;
                if !ctx.agent_id.is_empty()
                    && let Some(tab) = result
                        .get("tabId")
                        .and_then(Value::as_f64)
                        .and_then(js_integer)
                {
                    let tabs = state.agent_tabs.entry(ctx.agent_id.clone()).or_default();
                    if !tabs.contains(&tab) {
                        tabs.push(tab);
                    }
                }
                Ok(result)
            }
            "close_tab" => {
                let result = self.send("close_tab", pick(&["tabId"]), own).await?;
                if !ctx.agent_id.is_empty()
                    && let Some(tab) = args
                        .get("tabId")
                        .and_then(Value::as_f64)
                        .and_then(js_integer)
                    && let Some(tabs) = state.agent_tabs.get_mut(&ctx.agent_id)
                {
                    tabs.retain(|t| *t != tab);
                    if tabs.is_empty() {
                        state.agent_tabs.remove(&ctx.agent_id);
                    }
                }
                Ok(result)
            }
            "screenshot" => {
                let result = self.send("screenshot", pick(&["tabId"]), own).await?;
                let image = match &result {
                    Value::Null => {
                        return Err(failed("Cannot read properties of null (reading 'image')"));
                    }
                    r => match r.get("image") {
                        Some(Value::String(s)) => s.clone(),
                        _ => {
                            return Err(failed(
                                "Cannot read properties of undefined (reading 'replace')",
                            ));
                        }
                    },
                };
                let bytes = buffer_from_base64(&strip_data_url(&image));
                let fields = |extra: Vec<(&str, Value)>| {
                    let mut out = Map::new();
                    for k in ["tabId", "url", "title"] {
                        if let Some(v) = result.get(k) {
                            out.insert(k.into(), v.clone());
                        }
                    }
                    for (k, v) in extra {
                        out.insert(k.into(), v);
                    }
                    Value::Object(out)
                };
                Ok(
                    match keep_tool_image(&self.workspace, ctx, &bytes, "screenshots")? {
                        None => fields(vec![("image", Value::String(image))]),
                        Some((path, media)) => fields(vec![
                            ("path", Value::String(path)),
                            (TOOL_MEDIA_KEY, json!([media.to_json("tool")])),
                        ]),
                    },
                )
            }
            other => {
                let Some((_, keys)) = COMMAND_PARAMS.iter().find(|(n, _)| *n == other) else {
                    return Ok(json!({ "error": format!("Tool '{ID}__{other}' not found") }));
                };
                self.send(other, pick(keys), own).await
            }
        }
    }

    async fn fill_login(
        &self,
        state: &mut ExtState,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        key: &str,
        own: &OwnAddresses,
    ) -> Result<Value, ToolError> {
        let status = self.bridge.status();
        let info = &status.extension_info;
        if info.get("loginUnsafe") == Some(&Value::Bool(true)) {
            return Err(failed(
                "Use a fresh browser profile for saved Logins; arbitrary scripts were previously run here",
            ));
        }
        if ctx.in_space
            || !status.connected
            || info.get("userId").and_then(Value::as_str) != Some(ctx.user_id.as_str())
        {
            return Err(failed(
                "Reconnect the browser extension with your personal API token to use Logins",
            ));
        }
        let capable = info
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|v| v == "fill_login"));
        if !info.get("browserId").is_some_and(Value::is_string) || !capable {
            return Err(failed(
                "Reload the Octipus browser extension to enable saved Logins",
            ));
        }
        let tab_id = args
            .get("tabId")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && n.fract() == 0.0);
        let Some(tab_id) = tab_id else {
            return Err(failed("An exact tab ID is required"));
        };
        let tabs = self.send("get_tabs", json!({}), own).await?;
        if tabs.is_null() {
            return Err(failed("Cannot read properties of null (reading 'tabs')"));
        }
        let tab_url = tabs
            .get("tabs")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter().find(|t| {
                    let id = t
                        .get("tabId")
                        .filter(|v| !v.is_null())
                        .or_else(|| t.get("id"));
                    id.and_then(Value::as_f64) == Some(tab_id)
                })
            })
            .and_then(|t| t.get("url"))
            .filter(|u| crate::truthy(Some(u)))
            .map(js_string);
        let Some(tab_url) = tab_url else {
            return Err(failed("Target browser tab not found"));
        };
        let origin = url::Url::parse(&tab_url)
            .map(|u| u.origin().ascii_serialization())
            .map_err(|_| failed("Invalid URL"))?;
        let name = args.get("credential").map(js_string).unwrap_or_default();
        let Some(login) = self.host.login(ctx, &name, &origin).await.map_err(failed)? else {
            return Err(failed(
                "Login unavailable, expired, denied, or bound to a different domain",
            ));
        };
        let not_filled = || {
            failed(
                "Login was not filled. Check the domain and visible same-origin username/password fields.",
            )
        };
        if self.bridge.status().generation != status.generation {
            return Err(not_filled());
        }
        state
            .protected_scopes
            .insert(key.to_owned(), ctx.workspace_id.clone());
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", login.username, login.password));
        state
            .protected_users
            .entry(key.to_owned())
            .or_default()
            .extend([login.username.clone(), login.password.clone(), basic]);
        let mut params = json!({
            "tabId": args.get("tabId"),
            "workspaceId": ctx.workspace_id,
            "origin": origin,
            "username": login.username,
            "password": login.password,
        });
        for k in ["usernameSelector", "passwordSelector"] {
            if let Some(v) = args.get(k) {
                params[k] = v.clone();
            }
        }
        match self.send("fill_login", params, own).await {
            Ok(r) if crate::truthy(r.get("filled")) => {
                Ok(json!({ "filled": true, "origin": origin, "submitted": false }))
            }
            _ => Err(not_filled()),
        }
    }
}

/// A picture of a web page taken in the person's own browser, with every check
/// the `browser-ext` tools have.
pub trait PageCapture: Send + Sync {
    fn connected(&self) -> bool;

    /// Opens `url` in a new tab, lets it `settle`, takes the picture and closes
    /// the tab; the extension's answer (`image`, `url`).
    fn capture<'a>(
        &'a self,
        url: &'a str,
        settle: Duration,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<Value, ToolError>>;
}

impl<H: BrowserExtHost> PageCapture for BrowserExt<H> {
    fn connected(&self) -> bool {
        self.bridge.status().connected
    }

    fn capture<'a>(
        &'a self,
        url: &'a str,
        settle: Duration,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let settle = u64::try_from(settle.as_millis()).unwrap_or(u64::MAX);
            let args = Map::from_iter([
                ("url".to_owned(), url.into()),
                ("settle".to_owned(), settle.into()),
            ]);
            self.run_async(CAPTURE, &args, ctx).await
        })
    }
}

/// `answer` without what Octipus itself showed: a page the browser was sent on
/// to it by is refused, and its session is no cookie to read.
fn without_own(own: &OwnAddresses, name: &str, mut answer: Value) -> Result<Value, ToolError> {
    if own.holds(answer["url"].as_str().unwrap_or_default()) {
        return Err(failed(OWN_PAGE));
    }
    if name == "get_tabs"
        && let Some(tabs) = answer.get_mut("tabs").and_then(Value::as_array_mut)
    {
        // The title names the chat, the address can carry a token.
        for tab in tabs {
            if own.holds(tab["url"].as_str().unwrap_or_default()) {
                tab["url"] = "".into();
                tab["title"] = "".into();
            }
        }
    }
    if name == "get_cookies"
        && let Some(cookies) = answer.get_mut("cookies").and_then(Value::as_array_mut)
    {
        cookies.retain(|c| !c["name"].as_str().is_some_and(session_cookie));
    }
    Ok(answer)
}

/// `${context.userId}:${extensionInfo.browserId ?? 'legacy'}`.
fn browser_key(ctx: &ToolContext, info: &Map<String, Value>) -> String {
    let id = info
        .get("browserId")
        .filter(|v| !v.is_null())
        .map_or_else(|| "legacy".to_owned(), js_string);
    format!("{}:{id}", ctx.user_id)
}

/// A JSON number that is a whole `i64` (`typeof n === 'number'` for a tab id).
#[allow(clippy::cast_possible_truncation)] // a safe integer
fn js_integer(n: f64) -> Option<i64> {
    (n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15).then_some(n as i64)
}

/// `image.replace(/^data:image\/\w+;base64,/, '')`.
fn strip_data_url(image: &str) -> String {
    if let Some(rest) = image.strip_prefix("data:image/")
        && let Some((kind, body)) = rest.split_once(";base64,")
        && !kind.is_empty()
        && kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return body.to_owned();
    }
    image.to_owned()
}

impl<H: BrowserExtHost> ToolGroup for BrowserExt<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        const P: &[Permission] = &[
            Permission {
                action: "navigate",
                description: "Navigate your real browser tabs to URLs via the Chrome extension",
                default_level: Level::Ask,
                dangerous: false,
            },
            Permission {
                action: "interact",
                description: "Click, hover, type, scroll, select, drag, and press keys in your real browser",
                default_level: Level::Ask,
                dangerous: false,
            },
            Permission {
                action: "screenshot",
                description: "Capture screenshots of your real browser tabs",
                default_level: Level::Allow,
                dangerous: false,
            },
            Permission {
                action: "extract",
                description: "Extract text, links, forms, console logs, and network requests",
                default_level: Level::Allow,
                dangerous: false,
            },
            Permission {
                action: "evaluate",
                description: "Run arbitrary JavaScript in your real browser page context",
                default_level: Level::Ask,
                dangerous: true,
            },
            Permission {
                action: "cookies",
                description: "Read/write cookies and localStorage/sessionStorage",
                default_level: Level::Ask,
                dangerous: true,
            },
            Permission {
                action: "tabs",
                description: "Create, close, and switch browser tabs",
                default_level: Level::Ask,
                dangerous: false,
            },
        ];
        P
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|e| failed(e.to_string()))?;
        if name == "observe" && ctx.trigger == "monitor" {
            // Cancel waiting for the browser state lock as well as waiting
            // for the reply, even after the dispatcher drops this worker.
            return runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), self.run_async(name, args, ctx))
                    .await
                    .map_err(|_| failed("Browser monitor probe timed out"))?
            });
        }
        runtime.block_on(self.run_async(name, args, ctx))
    }
}

/// The handlers that forward their arguments as is: the keys sent, in order.
const COMMAND_PARAMS: &[(&str, &[&str])] = &[
    ("navigate", &["url", "tabId"]),
    ("select_tab", &["tabId"]),
    ("extract_content", &["selector", "tabId"]),
    ("click", &["selector", "doubleClick", "tabId"]),
    ("fill", &["selector", "value", "tabId"]),
    ("select", &["selector", "value", "tabId"]),
    ("hover", &["selector", "tabId"]),
    ("press_key", &["key", "modifiers", "tabId"]),
    ("scroll", &["direction", "amount", "selector", "tabId"]),
    ("drag", &["sourceSelector", "targetSelector", "tabId"]),
    ("wait_for", &["selector", "text", "timeout", "tabId"]),
    ("highlight", &["selector", "color", "duration", "tabId"]),
    ("evaluate", &["expression", "tabId"]),
    ("get_cookies", &["domain"]),
    (
        "set_cookies",
        &[
            "name", "value", "url", "domain", "path", "secure", "httpOnly",
        ],
    ),
    ("get_storage", &["storageType", "key", "tabId"]),
    ("set_storage", &["storageType", "key", "value", "tabId"]),
    ("get_console", &["level", "clear", "tabId"]),
    ("get_network", &["filter", "clear", "tabId"]),
    ("handle_dialog", &["action", "text", "tabId"]),
];

#[allow(clippy::too_many_lines)] // the schema table
fn handlers() -> Vec<Handler> {
    let tab = || ("tabId", "number", "Specific tab ID (optional)", false, None);
    let h = |name: &'static str,
             description: &'static str,
             parameters: Value,
             permission_action: &'static str| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    vec![
        h(
            "fill_login",
            "Fill a saved Login on its exact domain. Credentials remain in the vault. Does not submit.",
            parameter_schema(&[
                ("credential", "string", "Vault Login entry name", true, None),
                ("tabId", "number", "Exact tab ID", true, None),
                (
                    "usernameSelector",
                    "string",
                    "Unique username input selector",
                    true,
                    None,
                ),
                (
                    "passwordSelector",
                    "string",
                    "Unique password input selector",
                    true,
                    None,
                ),
            ]),
            "interact",
        ),
        h(
            "observe",
            "Read a specific status element only if the tab still has the expected URL. Suitable for persistent monitors.",
            parameter_schema(&[
                ("tabId", "number", "Exact browser tab ID", true, None),
                ("url", "string", "Exact expected page URL", true, None),
                (
                    "selector",
                    "string",
                    "CSS selector for the status element",
                    true,
                    None,
                ),
            ]),
            "extract",
        ),
        h(
            "navigate",
            "Navigate the active browser tab to a URL. Uses the user's real browser with existing sessions.",
            parameter_schema(&[
                ("url", "string", "URL to navigate to", true, None),
                (
                    "tabId",
                    "number",
                    "Specific tab ID (optional, uses active tab if omitted)",
                    false,
                    None,
                ),
            ]),
            "navigate",
        ),
        h(
            "new_tab",
            "Open a new browser tab, optionally navigating to a URL.",
            parameter_schema(&[
                (
                    "url",
                    "string",
                    "URL to open (optional, defaults to blank tab)",
                    false,
                    None,
                ),
                (
                    "active",
                    "boolean",
                    "Whether to focus the new tab (default: true)",
                    false,
                    None,
                ),
            ]),
            "tabs",
        ),
        h(
            "close_tab",
            "Close a browser tab. Closes the active tab if no tabId specified.",
            parameter_schema(&[(
                "tabId",
                "number",
                "Tab ID to close (optional, closes active tab)",
                false,
                None,
            )]),
            "tabs",
        ),
        h(
            "select_tab",
            "Switch to a specific browser tab by its ID. Use get_tabs to find tab IDs.",
            parameter_schema(&[("tabId", "number", "Tab ID to switch to", true, None)]),
            "tabs",
        ),
        h(
            "get_tabs",
            "List all open browser tabs with their URLs, titles, and IDs.",
            parameter_schema(&[]),
            "extract",
        ),
        h(
            "screenshot",
            "Take a screenshot of the active browser tab. It is saved in the workspace (path returned); if you can see images it is shown to you, otherwise look at it with vision__view_image.",
            parameter_schema(&[("tabId", "number", "Specific tab ID (optional)", false, None)]),
            "screenshot",
        ),
        h(
            "extract_content",
            "Extract text content, links, and forms from the current page. Optionally scope to a CSS selector.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector to scope extraction (optional)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "extract",
        ),
        h(
            "click",
            "Click an element on the page by CSS selector. Supports double-click.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector of the element to click",
                    true,
                    None,
                ),
                (
                    "doubleClick",
                    "boolean",
                    "Double-click instead of single click",
                    false,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "fill",
            "Fill an input field with a value. Dispatches input and change events for React/Vue/Angular compatibility.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector of the input to fill",
                    true,
                    None,
                ),
                (
                    "value",
                    "string",
                    "Value to fill into the input",
                    true,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "select",
            "Select an option from a dropdown <select> element by value or visible text.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector of the <select> element",
                    true,
                    None,
                ),
                (
                    "value",
                    "string",
                    "Option value or visible text to select",
                    true,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "hover",
            "Hover over an element by CSS selector. Triggers mouseenter, mouseover, and mousemove events.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector of the element to hover",
                    true,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "press_key",
            "Press a keyboard key. Supports named keys (Enter, Tab, Escape, Backspace, ArrowDown, etc.) and characters. Supports Ctrl/Shift/Alt/Meta modifiers.",
            parameter_schema(&[
                (
                    "key",
                    "string",
                    "Key to press (e.g., Enter, Tab, Escape, a, 1)",
                    true,
                    None,
                ),
                (
                    "modifiers",
                    "object",
                    "Modifier keys: { ctrl: boolean, shift: boolean, alt: boolean, meta: boolean }",
                    false,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "scroll",
            "Scroll the page in a direction, to an absolute position, or to a specific element.",
            parameter_schema(&[
                (
                    "direction",
                    "string",
                    "Scroll direction: up, down, left, right, top, bottom",
                    false,
                    None,
                ),
                (
                    "amount",
                    "number",
                    "Pixels to scroll (default: 500)",
                    false,
                    None,
                ),
                (
                    "selector",
                    "string",
                    "CSS selector to scroll into view (overrides direction)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "drag",
            "Drag an element from source to target using HTML5 drag and drop events.",
            parameter_schema(&[
                (
                    "sourceSelector",
                    "string",
                    "CSS selector of the element to drag",
                    true,
                    None,
                ),
                (
                    "targetSelector",
                    "string",
                    "CSS selector of the drop target",
                    true,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
        h(
            "wait_for",
            "Wait for an element to appear or text to be present on the page. Polls every 200ms until found or timeout.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector to wait for",
                    false,
                    None,
                ),
                (
                    "text",
                    "string",
                    "Text content to wait for on the page",
                    false,
                    None,
                ),
                (
                    "timeout",
                    "number",
                    "Max wait time in ms (default: 10000)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "extract",
        ),
        h(
            "highlight",
            "Visually highlight an element on the page for debugging. Shows a colored overlay that fades after a duration.",
            parameter_schema(&[
                (
                    "selector",
                    "string",
                    "CSS selector of the element to highlight",
                    true,
                    None,
                ),
                (
                    "color",
                    "string",
                    "Highlight color (default: rgba(66, 133, 244, 0.3))",
                    false,
                    None,
                ),
                (
                    "duration",
                    "number",
                    "Duration in ms (default: 2000)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "extract",
        ),
        h(
            "evaluate",
            "Execute a JavaScript expression in the page context and return the result.",
            parameter_schema(&[
                (
                    "expression",
                    "string",
                    "JavaScript expression to evaluate",
                    true,
                    None,
                ),
                tab(),
            ]),
            "evaluate",
        ),
        h(
            "get_cookies",
            "Get cookies for a specific domain from the user's browser.",
            parameter_schema(&[(
                "domain",
                "string",
                "Domain to get cookies for (e.g., \"github.com\")",
                true,
                None,
            )]),
            "cookies",
        ),
        h(
            "set_cookies",
            "Set a cookie in the user's browser.",
            parameter_schema(&[
                ("name", "string", "Cookie name", true, None),
                ("value", "string", "Cookie value", true, None),
                ("url", "string", "URL context for the cookie", true, None),
                ("domain", "string", "Cookie domain (optional)", false, None),
                (
                    "path",
                    "string",
                    "Cookie path (optional, default: /)",
                    false,
                    None,
                ),
                ("secure", "boolean", "Secure flag (optional)", false, None),
                (
                    "httpOnly",
                    "boolean",
                    "HttpOnly flag (optional)",
                    false,
                    None,
                ),
            ]),
            "cookies",
        ),
        h(
            "get_storage",
            "Read localStorage or sessionStorage entries from the current page.",
            parameter_schema(&[
                (
                    "storageType",
                    "string",
                    "Storage type: \"local\" or \"session\" (default: local)",
                    false,
                    None,
                ),
                (
                    "key",
                    "string",
                    "Specific key to read (optional — returns all entries if omitted)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "cookies",
        ),
        h(
            "set_storage",
            "Write to localStorage or sessionStorage on the current page. Set value to null to remove.",
            parameter_schema(&[
                ("key", "string", "Storage key", true, None),
                (
                    "value",
                    "string",
                    "Value to set (null to remove)",
                    true,
                    None,
                ),
                (
                    "storageType",
                    "string",
                    "Storage type: \"local\" or \"session\" (default: local)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "cookies",
        ),
        h(
            "get_console",
            "Get captured console log entries from the page. Installs an interceptor on first call. Captures log, warn, error, and info levels.",
            parameter_schema(&[
                (
                    "level",
                    "string",
                    "Filter by level: log, warn, error, info (optional — returns all if omitted)",
                    false,
                    None,
                ),
                (
                    "clear",
                    "boolean",
                    "Clear the buffer after reading (default: false)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "extract",
        ),
        h(
            "get_network",
            "Get captured network requests from the page via the Performance Resource Timing API. Installs a PerformanceObserver on first call.",
            parameter_schema(&[
                (
                    "filter",
                    "string",
                    "Filter by URL substring or resource type (optional)",
                    false,
                    None,
                ),
                (
                    "clear",
                    "boolean",
                    "Clear the buffer after reading (default: false)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "extract",
        ),
        h(
            "handle_dialog",
            "Set up a handler for the next browser dialog (alert, confirm, or prompt). Must be called before the dialog appears.",
            parameter_schema(&[
                (
                    "action",
                    "string",
                    "Action: \"accept\" or \"dismiss\"",
                    true,
                    None,
                ),
                (
                    "text",
                    "string",
                    "Text to enter in a prompt dialog (optional)",
                    false,
                    None,
                ),
                tab(),
            ]),
            "interact",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_browser_probe_never_sends_to_replacement_connection() {
        let bridge = BrowserBridge::default();
        let (first, _first_rx) = mpsc::unbounded_channel();
        bridge.register_connection(first, Map::new());
        let generation = bridge.status().generation;
        let (replacement, mut replacement_rx) = mpsc::unbounded_channel();
        bridge.register_connection(replacement, Map::new());

        assert_eq!(
            bridge
                .send_to_connection(
                    "observe",
                    json!({}),
                    COMMAND_TIMEOUT,
                    Some(generation),
                    &OwnAddresses::default(),
                )
                .await,
            Err("Browser extension reconnected".into())
        );
        assert!(replacement_rx.try_recv().is_err());
    }

    struct OwnHost;

    impl BrowserExtHost for OwnHost {
        async fn login(
            &self,
            _: &ToolContext,
            _: &str,
            _: &str,
        ) -> Result<Option<SavedLogin>, String> {
            Ok(None)
        }
        async fn redact_login_diagnostics(
            &self,
            _: &str,
            _: Option<&str>,
            data: Value,
        ) -> Result<Value, String> {
            Ok(data)
        }
        async fn own_addresses(&self) -> Result<OwnAddresses, String> {
            Ok(OwnAddresses::new(vec![3005], ["https://octi.example.com"]))
        }
        async fn retained_tab(&self, _: i64) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// A browser with an Octipus tab (1), another page (2) and a page that leads
    /// to Octipus (3); 2 is active unless `front` names 1. The commands it got but `get_tabs`.
    fn browser() -> (BrowserExt<OwnHost>, Arc<std::sync::Mutex<Vec<Value>>>) {
        let bridge = Arc::new(BrowserBridge::default());
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        bridge.register_connection(tx, Map::new());
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (answers, log) = (Arc::clone(&bridge), Arc::clone(&got));
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let frame: Value = serde_json::from_str(&frame).unwrap();
                let params = &frame["params"];
                let front = answers
                    .link()
                    .info
                    .get("front")
                    .map_or(2, |id| id.as_i64().unwrap());
                let result = match frame["command"].as_str().unwrap() {
                    "get_tabs" => json!({ "tabs": [
                        { "id": 1, "url": "http://LocalHost.:3005/chat", "title": "My chat", "active": front == 1 },
                        { "id": 2, "url": "https://example.com/", "active": front == 2 },
                        { "id": 3, "url": "https://example.com/go", "active": false },
                    ] }),
                    "navigate" => json!({ "url": "https://octi.example.com/", "title": "Approve" }),
                    CAPTURE if params["url"] == "https://example.com/go" => {
                        json!({ "url": "https://octi.example.com/", "image": "" })
                    }
                    "extract_content" if params["tabId"] == 3 => {
                        json!({ "url": "http://127.0.0.1:3005/", "text": "Approve" })
                    }
                    "get_cookies" => json!({ "cookies": [
                        { "name": "session_token", "value": "own", "httpOnly": true },
                        { "name": "theme", "value": "dark" },
                    ] }),
                    _ => json!({ "ok": true }),
                };
                if frame["command"] != "get_tabs" {
                    log.lock().unwrap().push(frame.clone());
                }
                answers.handle_result(frame["id"].as_str().unwrap(), result, None);
            }
        });
        let workspace = WorkspaceConfig {
            root_path: "/nonexistent".into(),
            additional_paths: Vec::new(),
            session_folders: true,
        };
        (BrowserExt::new(bridge, OwnHost, workspace), got)
    }

    async fn run(tools: &BrowserExt<OwnHost>, name: &str, args: Value) -> Result<Value, String> {
        let ctx = ToolContext {
            user_id: "u".into(),
            ..ToolContext::default()
        };
        tools
            .run_async(name, args.as_object().unwrap(), &ctx)
            .await
            .map_err(|e| e.message().to_owned())
    }

    /// Whatever is allowed: there is no level left to ask at this point.
    #[tokio::test]
    async fn no_tool_acts_on_octipus_itself() {
        let (tools, got) = browser();
        for (name, args) in [
            ("click", json!({ "selector": "#approve", "tabId": 1 })),
            ("evaluate", json!({ "expression": "1", "tabId": 1 })),
            ("screenshot", json!({ "tabId": 1 })),
            ("get_storage", json!({ "tabId": 1 })),
            (
                "navigate",
                json!({ "url": "https://example.com", "tabId": 1 }),
            ),
            (
                "navigate",
                json!({ "url": "http://[::1]:3005/", "tabId": 2 }),
            ),
            ("new_tab", json!({ "url": "http://127.1:3005/" })),
            ("new_tab", json!({ "url": "localhost:3005" })),
            (
                "observe",
                json!({ "url": "https://OCTI.example.com./", "tabId": 2 }),
            ),
            (
                "set_cookies",
                json!({ "name": "a", "value": "b", "url": "http://localhost:3005" }),
            ),
            (
                "set_cookies",
                json!({ "name": "session_token", "value": "b", "url": "http://localhost" }),
            ),
        ] {
            let out = run(&tools, name, args.clone()).await;
            assert_eq!(out, Err(OWN_PAGE.into()), "{name} {args}");
        }
        assert!(
            got.lock().unwrap().is_empty(),
            "nothing reached the browser"
        );

        // Other pages work as before, on the tab that was checked.
        run(&tools, "click", json!({ "selector": "a" }))
            .await
            .unwrap();
        let sent = got.lock().unwrap().pop().unwrap();
        assert_eq!(sent["params"], json!({ "selector": "a", "tabId": 2 }));
        assert_eq!(sent["own"]["ports"], json!([3005]));
    }

    #[tokio::test]
    async fn nothing_octipus_shows_comes_back() {
        let (tools, _) = browser();
        // Sent on to it by the page asked for.
        for (name, args) in [
            (
                "navigate",
                json!({ "url": "https://example.com/go", "tabId": 2 }),
            ),
            ("extract_content", json!({ "tabId": 3 })),
        ] {
            assert_eq!(run(&tools, name, args).await, Err(OWN_PAGE.into()));
        }
        let cookies = run(&tools, "get_cookies", json!({ "domain": "localhost" }))
            .await
            .unwrap();
        assert_eq!(
            cookies,
            json!({ "cookies": [{ "name": "theme", "value": "dark" }] })
        );
    }

    #[tokio::test]
    async fn the_tab_list_does_not_say_what_octipus_shows() {
        let (tools, _) = browser();
        let list = run(&tools, "get_tabs", json!({})).await.unwrap();
        assert_eq!(
            list["tabs"][0],
            json!({ "id": 1, "url": "", "title": "", "active": false })
        );
        assert_eq!(list["tabs"][1]["url"], "https://example.com/");
    }

    /// The `visual` tools' pictures of pages come from here without a Chromium.
    #[tokio::test]
    async fn a_page_capture_keeps_off_octipus_itself() {
        let (tools, got) = browser();
        let ctx = ToolContext {
            user_id: "u".into(),
            ..ToolContext::default()
        };
        let sent = || {
            let got = got.lock().unwrap();
            got.iter().map(|f| f["command"].clone()).collect::<Vec<_>>()
        };
        let own = tools
            .capture("https://octi.example.com/chat", Duration::ZERO, &ctx)
            .await;
        assert_eq!(own.unwrap_err().message(), OWN_PAGE);
        assert!(sent().is_empty(), "nothing reached the browser");
        // This page leads to Octipus: no picture is taken.
        let led = tools
            .capture("https://example.com/go", Duration::ZERO, &ctx)
            .await;
        assert_eq!(led.unwrap_err().message(), OWN_PAGE);
        assert_eq!(sent(), [CAPTURE]);

        // The chat that asked is the tab in front: the picture is taken in
        // another one.
        tools.bridge.link().info.insert("front".into(), 1.into());
        let taken = tools
            .capture("https://example.com/", Duration::from_secs(1), &ctx)
            .await;
        assert_eq!(taken.unwrap()["ok"], true);
        let last = got.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            last["params"],
            json!({ "url": "https://example.com/", "settle": 1000 })
        );
        assert_eq!(last["own"]["ports"], json!([3005]));

        // The checks of the browser's owner count too.
        tools
            .bridge
            .link()
            .info
            .insert("userId".into(), "other".into());
        let foreign = tools
            .capture("https://example.com/", Duration::ZERO, &ctx)
            .await;
        assert_eq!(
            foreign.unwrap_err().message(),
            "Browser extension access denied"
        );
    }

    #[tokio::test]
    async fn a_finished_agent_closes_no_tab_of_octipus() {
        let (tools, got) = browser();
        let opened = HashMap::from([("a".to_owned(), vec![1, 2])]);
        tools.state.lock().await.agent_tabs = opened;
        tools.close_agent_tabs("a").await;
        let sent: Vec<Value> = std::mem::take(&mut *got.lock().unwrap());
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["params"], json!({ "tabId": 2 }));
    }

    #[test]
    fn data_urls_and_http_schemes() {
        assert_eq!(strip_data_url("data:image/png;base64,QUJD"), "QUJD");
        assert_eq!(
            strip_data_url("data:image/svg+xml;base64,QUJD"),
            "data:image/svg+xml;base64,QUJD"
        );
        assert_eq!(http_url(&json!("HTTPS://x")), Some(true));
        assert_eq!(http_url(&json!("javascript:1")), Some(false));
        assert_eq!(http_url(&json!(1)), None);
        assert_eq!(js_integer(3.0), Some(3));
        assert_eq!(js_integer(3.5), None);
    }
}
