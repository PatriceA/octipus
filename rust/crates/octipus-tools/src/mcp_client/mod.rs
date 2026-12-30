//! The external MCP client bridge (src/mcp/bridge.ts `MCPBridge`): operator
//! configured servers, their connections over stdio, Streamable HTTP or SSE,
//! the catalog each offers, and the config store (`mcp.servers` setting or
//! the `MCP_SERVERS_CONFIG` file).
//!
//! Storage goes through [`Storage`], which the API crate implements on its
//! settings service. Credential-bound sessions are opened by the host connector.
//! Package starts remain owned by the plugin registry.

pub mod apps;
pub mod breaker;
pub mod config;
pub mod dispatch;
mod login;
pub use login::without_secrets;
pub mod rpc;
pub mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use futures_util::future::BoxFuture;
use octipus_models::js;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::breaker::Breaker;
use self::config::{ConfigError, Server, resolve_tool_exposure};
use self::rpc::{PROTOCOL_VERSION, Rpc, is_answer};
use self::transport::{Event, Transport, TrustedConnector, max_message};

/// `PLUGIN_SERVER_PREFIX`.
pub const PLUGIN_SERVER_PREFIX: &str = "plugin-";
/// `MAX_LIST_PAGES`.
const MAX_LIST_PAGES: usize = 50;
const MAX_RECONNECT_ATTEMPTS: u32 = 6;
const RECONNECT_BASE_MS: u64 = 1_000;
const RECONNECT_MAX_MS: u64 = 30_000;
/// `EXIT_GRACE_MS`.
const EXIT_GRACE: Duration = Duration::from_secs(3);
const INITIAL_CONNECT_WAIT: Duration = Duration::from_secs(15);

/// Where the server configs live (`getConfig().mcp` and `SettingsService`).
pub trait Storage: Send + Sync {
    /// `config.mcp.serversConfigPath`, when set.
    fn file_path(&self) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// `config.mcp.autoStart`.
    fn auto_start(&self) -> BoxFuture<'_, Result<bool, String>>;
    /// `settingsService.getFresh('mcp.servers')`.
    fn read(&self) -> BoxFuture<'_, Result<Value, String>>;
    /// `settingsService.update('mcp.servers', change)`: the stored value
    /// after `change`, or what `change` refused with (nothing written).
    #[allow(clippy::type_complexity)]
    fn update(
        &self,
        change: Box<dyn FnOnce(Value) -> Result<Value, ConfigError> + Send>,
    ) -> BoxFuture<'_, Result<Result<Value, ConfigError>, String>>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Connecting,
    Connected,
    Disconnected,
    Error,
}

impl Status {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Error => "error",
        }
    }
}

/// What a connection knows of its server (`MCPServerConnection`).
#[derive(Clone)]
pub struct Catalog {
    pub status: Status,
    pub error: Option<String>,
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub tools: Vec<Value>,
    /// Names of the tools only the server's app may call.
    pub app_only: Vec<Value>,
    pub resources: Vec<Value>,
    pub templates: Vec<Value>,
    pub prompts: Vec<Value>,
}

pub struct Connection {
    pub id: String,
    server: Mutex<Server>,
    transport: Transport,
    rpc: Rpc,
    catalog: Mutex<Catalog>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Connection {
    /// The config the connection runs with (exposure kept current).
    #[must_use]
    pub fn server(&self) -> Server {
        lock(&self.server).clone()
    }

    #[must_use]
    pub fn catalog(&self) -> Catalog {
        lock(&self.catalog).clone()
    }

    fn set_status(&self, status: Status, error: Option<String>) {
        let mut c = lock(&self.catalog);
        c.status = status;
        if error.is_some() {
            c.error = error;
        }
    }

    async fn check_access(
        &self,
        context: Option<&crate::ToolContext>,
    ) -> Result<(), crate::ToolError> {
        if let Transport::Bound(session) = &self.transport {
            let caller = context.ok_or_else(|| {
                crate::ToolError::NotExecuted(
                    "MCP credential connection requires an authenticated agent call".into(),
                )
            })?;
            session
                .check_access(caller)
                .await
                .map_err(crate::ToolError::NotExecuted)?;
        }
        Ok(())
    }

    fn status(&self) -> Status {
        lock(&self.catalog).status
    }

    /// `assertInitializing`.
    fn assert_initializing(&self) -> Result<(), String> {
        let c = lock(&self.catalog);
        if c.status == Status::Connecting {
            Ok(())
        } else {
            Err(c
                .error
                .clone()
                .unwrap_or_else(|| "MCP connection closed".into()))
        }
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        self.rpc.request(&self.transport, method, params).await
    }

    /// The server's tools, without those it keeps for its own app
    /// (MCP Apps: they are never offered to a model).
    async fn load_tools(&self) -> Result<(), String> {
        let tools = self.drain("tools/list", "tools").await?;
        let (tools, app_only): (Vec<_>, Vec<_>) = tools.into_iter().partition(apps::model_visible);
        let mut catalog = lock(&self.catalog);
        catalog.tools = tools;
        catalog.app_only = app_only;
        Ok(())
    }

    /// Read the server's tool list again, for a caller that must know what the
    /// server offers now. Not every server announces a changed list.
    ///
    /// # Errors
    /// The server's error, the timeout or the connection's end.
    pub async fn reload_tools(&self) -> Result<(), String> {
        self.load_tools().await
    }

    fn app_only(&self, tool: &str) -> bool {
        lock(&self.catalog)
            .app_only
            .iter()
            .any(|t| t["name"] == tool)
    }

    /// Whether the server's own page may call `tool`: one it lists, for it.
    fn app_may_call(&self, tool: &str) -> bool {
        let catalog = lock(&self.catalog);
        let mut listed = catalog.tools.iter().chain(&catalog.app_only);
        listed.any(|t| t["name"] == tool && apps::app_visible(t))
    }

    /// `drainPages`: every page of a paginated list, together no larger than
    /// one message may be.
    async fn drain(&self, method: &str, key: &str) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        let mut cursor: Option<Value> = None;
        let mut room = max_message(&self.server());
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.take().map(|c| json!({ "cursor": c }));
            let result = self.request(method, params).await?;
            if let Some(batch) = result.get(key).and_then(Value::as_array) {
                for item in batch {
                    let Some(rest) = room.checked_sub(item.to_string().len()) else {
                        tracing::warn!(
                            method,
                            items = items.len(),
                            "MCP list is too large — the rest of it is left out"
                        );
                        return Ok(items);
                    };
                    room = rest;
                    items.push(item.clone());
                }
            }
            match result.get("nextCursor").filter(|c| js::truthy(c)) {
                Some(c) => cursor = Some(c.clone()),
                None => return Ok(items),
            }
        }
        tracing::warn!(
            method,
            pages = MAX_LIST_PAGES,
            items = items.len(),
            "MCP list pagination hit the page cap — results may be truncated"
        );
        Ok(items)
    }
}

/// Why a call failed whose server reported an error on its error output. Those
/// words can hold anything, and calls are answered to members and models.
const REPORTED: &str = "The MCP server reported an error. An administrator finds its last lines on the MCP page and in the server log.";

#[derive(Default)]
struct Inner {
    configs: Vec<Value>,
    persisted: Vec<Value>,
    connections: Vec<(String, Arc<Connection>)>,
    intentional: HashSet<String>,
    attempts: HashMap<String, u32>,
    timers: HashMap<String, JoinHandle<()>>,
    /// What a server's program last wrote about an error, since its last
    /// start, for administrators.
    said: HashMap<String, String>,
}

impl Inner {
    fn connection(&self, id: &str) -> Option<Arc<Connection>> {
        self.connections
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, c)| Arc::clone(c))
    }

    fn config(&self, id: &str) -> Option<&Value> {
        self.configs.iter().find(|s| id_of(s) == Some(id))
    }

    fn config_mut(&mut self, id: &str) -> Option<&mut Map<String, Value>> {
        self.configs
            .iter_mut()
            .find(|s| id_of(s) == Some(id))
            .and_then(Value::as_object_mut)
    }

    fn unregister(&mut self, id: &str) -> Option<Arc<Connection>> {
        let i = self.connections.iter().position(|(k, _)| k == id)?;
        Some(self.connections.remove(i).1)
    }

    fn clear_timer(&mut self, id: &str) {
        if let Some(t) = self.timers.remove(id) {
            t.abort();
        }
    }
}

fn id_of(s: &Value) -> Option<&str> {
    s.get("id").and_then(Value::as_str)
}

/// `MCPBridge`.
#[derive(Default)]
pub struct Bridge {
    inner: Mutex<Inner>,
    /// `withConfigMutation`: one config change at a time.
    mutation: tokio::sync::Mutex<()>,
    /// One connect, restart or close per server at a time (`connecting`/`retiring`).
    server_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    initial: Mutex<Option<(Instant, watch::Receiver<()>)>>,
    shutdown: CancellationToken,
    connector: OnceLock<Arc<dyn TrustedConnector>>,
    breaker: Breaker,
}

/// `getMCPBridge()`.
pub fn bridge() -> &'static Arc<Bridge> {
    static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();
    BRIDGE.get_or_init(|| Arc::new(Bridge::default()))
}

/// `getMcpCircuitBreaker()`: the circuits of the install's own servers.
#[must_use]
pub fn circuit_breaker() -> &'static Breaker {
    bridge().breaker()
}

impl Bridge {
    /// Install the host-owned connector before starting the bridge.
    ///
    /// # Errors
    /// Returns the supplied connector if one is already installed.
    pub fn set_trusted_connector(
        &self,
        connector: Arc<dyn TrustedConnector>,
    ) -> Result<(), Arc<dyn TrustedConnector>> {
        self.connector.set(connector)
    }

    /// The circuits of this bridge's servers.
    #[must_use]
    pub fn breaker(&self) -> &Breaker {
        &self.breaker
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn server_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.server_locks).entry(id.to_owned()).or_default())
    }

    // ── reads ────────────────────────────────────────────────────────────

    /// `getServerConfigs`.
    #[must_use]
    pub fn server_configs(&self) -> Vec<Value> {
        self.inner().configs.clone()
    }

    /// `getConnection`.
    #[must_use]
    pub fn connection(&self, id: &str) -> Option<Arc<Connection>> {
        self.inner().connection(id)
    }

    /// `getAllConnections`.
    #[must_use]
    pub fn connections(&self) -> Vec<Arc<Connection>> {
        self.inner()
            .connections
            .iter()
            .map(|(_, c)| Arc::clone(c))
            .collect()
    }

    /// `getAllTools`: `{serverId, name, description, inputSchema, exposure}`
    /// of every connected server's tools.
    #[must_use]
    pub fn all_tools(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for conn in self.connections() {
            let catalog = conn.catalog();
            if catalog.status != Status::Connected {
                continue;
            }
            let server = conn.server();
            for tool in &catalog.tools {
                let mut t = Map::new();
                t.insert("serverId".into(), Value::from(conn.id.as_str()));
                for k in ["name", "description", "inputSchema"] {
                    if let Some(v) = tool.get(k) {
                        t.insert(k.into(), v.clone());
                    }
                }
                let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
                t.insert("exposure".into(), resolve_tool_exposure(&server, name));
                out.push(Value::Object(t));
            }
        }
        out
    }

    // ── storage ──────────────────────────────────────────────────────────

    /// `loadConfig`: the file when configured and readable, else the setting.
    ///
    /// # Errors
    /// The setting unreadable or not an array.
    pub async fn load_config(&self, store: &dyn Storage) -> Result<(), String> {
        if let Some(path) = store.file_path().await?.filter(|p| !p.is_empty()) {
            match read_file(&path).await {
                Ok(content) => {
                    let servers = content
                        .get("servers")
                        .filter(|s| js::truthy(s))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    tracing::info!(
                        count = servers.len(),
                        source = "file",
                        "MCP server configs loaded"
                    );
                    let mut inner = self.inner();
                    inner.persisted.clone_from(&servers);
                    inner.configs = servers;
                    return Ok(());
                }
                Err(error) => tracing::warn!(error, "Failed to load MCP servers config from file"),
            }
        }
        let stored = store.read().await.inspect_err(|error| {
            tracing::warn!(error, "Failed to load MCP servers config from database");
        })?;
        let servers = match stored {
            Value::Null => Vec::new(),
            Value::Array(a) => a,
            _ => return Err("Stored mcp.servers must be an array".into()),
        };
        let mut inner = self.inner();
        inner.persisted.clone_from(&servers);
        inner.configs = servers;
        Ok(())
    }

    /// `saveConfig`: merge this bridge's changes onto storage.
    async fn save_config(&self, store: &dyn Storage) -> Result<(), ConfigError> {
        let (before, next) = {
            let inner = self.inner();
            (inner.persisted.clone(), inner.configs.clone())
        };
        let merged = if let Some(path) = store
            .file_path()
            .await
            .map_err(ConfigError::Invalid)?
            .filter(|p| !p.is_empty())
        {
            let mut current = if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                read_file(&path).await.map_err(ConfigError::Invalid)?
            } else {
                json!({ "servers": before })
            };
            let stored = current
                .get("servers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let merged = config::merge_server_configs(&before, &next, &stored)?;
            if let Value::Object(m) = &mut current {
                m.insert("servers".into(), Value::Array(merged.clone()));
            } else {
                current = json!({ "servers": merged });
            }
            let text = serde_json::to_string_pretty(&current)
                .map_err(|e| ConfigError::Invalid(e.to_string()))?;
            tokio::fs::write(&path, text)
                .await
                .map_err(|e| ConfigError::Invalid(e.to_string()))?;
            merged
        } else {
            let saved = store
                .update(Box::new(move |stored| match stored {
                    Value::Null => {
                        config::merge_server_configs(&before, &next, &[]).map(Value::Array)
                    }
                    Value::Array(a) => {
                        config::merge_server_configs(&before, &next, &a).map(Value::Array)
                    }
                    _ => Err(ConfigError::Invalid(
                        "Stored mcp.servers must be an array".into(),
                    )),
                }))
                .await
                .map_err(ConfigError::Invalid)?
                .inspect_err(|e| {
                    tracing::error!(
                        error = e.message(),
                        "Failed to save MCP server configs to database"
                    );
                })?;
            match saved {
                Value::Array(a) => a,
                _ => Vec::new(),
            }
        };
        let mut inner = self.inner();
        inner.persisted.clone_from(&merged);
        inner.configs = merged;
        Ok(())
    }

    /// Run `change` on the configs under the mutation queue, save, and undo
    /// the in-memory change if the save fails.
    async fn mutate_one(
        &self,
        store: &dyn Storage,
        id: &str,
        change: impl FnOnce(&mut Map<String, Value>) -> Result<(), ConfigError>,
    ) -> Result<bool, ConfigError> {
        let previous = {
            let mut inner = self.inner();
            let snapshot = inner.configs.clone();
            let Some(server) = inner.config_mut(id) else {
                return Ok(false);
            };
            change(server)?;
            snapshot
        };
        if let Err(e) = self.save_config(store).await {
            self.inner().configs = previous;
            return Err(e);
        }
        Ok(true)
    }

    /// `getEditableConfig`: re-read storage, then the server's view.
    ///
    /// # Errors
    /// Storage unreadable.
    pub async fn editable_config(
        &self,
        store: &dyn Storage,
        id: &str,
    ) -> Result<Option<Value>, String> {
        let _q = self.mutation.lock().await;
        self.load_config(store).await?;
        Ok(self
            .inner()
            .config(id)
            .and_then(Value::as_object)
            .map(config::config_view))
    }

    /// `editServer` with an edit from [`config::parse_edit`].
    ///
    /// # Errors
    /// A conflict, an unusable edit or a failed save.
    pub async fn edit_server(
        &self,
        store: &dyn Storage,
        id: &str,
        edit: &Server,
    ) -> Result<bool, ConfigError> {
        let _q = self.mutation.lock().await;
        self.mutate_one(store, id, |server| {
            *server = config::apply_server_edit(server, edit)?;
            Ok(())
        })
        .await
    }

    /// `addServer`: replace or append, save.
    ///
    /// # Errors
    /// A `plugin-` id, or a failed save.
    pub async fn add_server(&self, store: &dyn Storage, server: Value) -> Result<(), ConfigError> {
        if id_of(&server).is_some_and(|id| id.starts_with(PLUGIN_SERVER_PREFIX))
            || server.get("plugin").is_some()
        {
            return Err(ConfigError::Invalid(format!(
                "Server ids starting with \"{PLUGIN_SERVER_PREFIX}\" belong to plugin packages; install the package instead"
            )));
        }
        let _q = self.mutation.lock().await;
        let previous = {
            let mut inner = self.inner();
            let previous = inner.configs.clone();
            let id = id_of(&server).map(str::to_owned);
            match inner
                .configs
                .iter()
                .position(|s| id_of(s).map(str::to_owned) == id)
            {
                Some(i) => inner.configs[i] = server.clone(),
                None => inner.configs.push(server.clone()),
            }
            previous
        };
        if let Err(e) = self.save_config(store).await {
            self.inner().configs = previous;
            return Err(e);
        }
        tracing::info!(server_id = id_of(&server), "MCP server config added");
        Ok(())
    }

    /// `removeServer`.
    ///
    /// # Errors
    /// A failed save.
    pub async fn remove_server(
        self: &Arc<Self>,
        store: &dyn Storage,
        id: &str,
    ) -> Result<bool, ConfigError> {
        let _q = self.mutation.lock().await;
        let previous = {
            let mut inner = self.inner();
            let Some(i) = inner.configs.iter().position(|s| id_of(s) == Some(id)) else {
                return Ok(false);
            };
            let previous = inner.configs.clone();
            inner.configs.remove(i);
            previous
        };
        if let Err(e) = self.save_config(store).await {
            self.inner().configs = previous;
            return Err(e);
        }
        self.disconnect(id).await;
        tracing::info!(server_id = id, "MCP server config removed");
        Ok(true)
    }

    /// `toggleServer`: save, then connect or disconnect.
    ///
    /// # Errors
    /// A failed save.
    pub async fn toggle_server(
        self: &Arc<Self>,
        store: &dyn Storage,
        id: &str,
        enabled: bool,
    ) -> Result<bool, ConfigError> {
        let _q = self.mutation.lock().await;
        let found = self
            .mutate_one(store, id, |s| {
                s.insert("isEnabled".into(), Value::Bool(enabled));
                Ok(())
            })
            .await?;
        if !found {
            return Ok(false);
        }
        if enabled {
            let saved = self.inner().config(id).and_then(Value::as_object).cloned();
            if let Some(saved) = saved
                && let Err(err) = self.connect(saved).await
            {
                tracing::error!(err, "background task failed in bridge");
            }
        } else {
            self.disconnect(id).await;
        }
        Ok(true)
    }

    /// `setExposure` (already validated); `None` leaves a field alone, an
    /// empty `toolExposure` clears the overrides.
    ///
    /// # Errors
    /// A failed save.
    pub async fn set_exposure(
        &self,
        store: &dyn Storage,
        id: &str,
        exposure: Option<Value>,
        tool_exposure: Option<Value>,
    ) -> Result<bool, ConfigError> {
        self.update_exposure(store, id, move |_| (exposure, tool_exposure))
            .await
    }

    /// `setToolExposure`: set, or with `None` remove, one tool's override.
    ///
    /// # Errors
    /// A blank tool name, or a failed save.
    pub async fn set_tool_exposure(
        &self,
        store: &dyn Storage,
        id: &str,
        tool: &str,
        exposure: Option<Value>,
    ) -> Result<bool, ConfigError> {
        if js::trim(tool).is_empty() {
            return Err(ConfigError::Invalid("A tool name is required".into()));
        }
        let tool = tool.to_owned();
        self.update_exposure(store, id, move |server| {
            let mut rest = server
                .get("toolExposure")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            rest.shift_remove(&tool);
            if let Some(e) = exposure {
                rest.insert(tool, e);
            }
            (None, Some(Value::Object(rest)))
        })
        .await
    }

    async fn update_exposure(
        &self,
        store: &dyn Storage,
        id: &str,
        compute: impl FnOnce(&Map<String, Value>) -> (Option<Value>, Option<Value>),
    ) -> Result<bool, ConfigError> {
        let _q = self.mutation.lock().await;
        let found = self
            .mutate_one(store, id, |server| {
                let (exposure, tool) = compute(server);
                if let Some(e) = exposure {
                    server.insert("exposure".into(), e);
                }
                if let Some(t) = tool {
                    if t.as_object().is_some_and(|m| !m.is_empty()) {
                        server.insert("toolExposure".into(), t);
                    } else {
                        server.shift_remove("toolExposure");
                    }
                }
                Ok(())
            })
            .await?;
        if found {
            self.sync_live(id, &["exposure", "toolExposure"]);
            tracing::info!(server_id = id, "MCP server exposure changed");
        }
        Ok(found)
    }

    /// `setDescription`: set, or with an empty string clear.
    ///
    /// # Errors
    /// A failed save.
    pub async fn set_description(
        &self,
        store: &dyn Storage,
        id: &str,
        description: &str,
    ) -> Result<bool, ConfigError> {
        let _q = self.mutation.lock().await;
        let text = js::trim(description).to_owned();
        let found = self
            .mutate_one(store, id, |server| {
                if text.is_empty() {
                    server.shift_remove("description");
                } else {
                    server.insert("description".into(), Value::from(text));
                }
                Ok(())
            })
            .await?;
        if found {
            self.sync_live(id, &["description"]);
        }
        Ok(found)
    }

    /// Copy `keys` of the stored config onto the live connection's.
    fn sync_live(&self, id: &str, keys: &[&str]) {
        let inner = self.inner();
        let (Some(conn), Some(stored)) = (
            inner.connection(id),
            inner.config(id).and_then(Value::as_object),
        ) else {
            return;
        };
        let mut live = lock(&conn.server);
        for k in keys {
            match stored.get(*k) {
                Some(v) => {
                    live.insert((*k).into(), v.clone());
                }
                None => {
                    live.shift_remove(*k);
                }
            }
        }
    }

    // ── connections ──────────────────────────────────────────────────────

    /// `connect`: the registered connection, else a new one.
    ///
    /// # Errors
    /// Why the server could not be started or initialized.
    pub async fn connect(self: &Arc<Self>, server: Server) -> Result<Arc<Connection>, String> {
        self.connect_until(server, &CancellationToken::new()).await
    }

    /// [`Self::connect`], given up once `stop` is cancelled. A program it
    /// started has ended on return.
    ///
    /// # Errors
    /// Why the server could not be started or initialized.
    pub async fn connect_until(
        self: &Arc<Self>,
        server: Server,
        stop: &CancellationToken,
    ) -> Result<Arc<Connection>, String> {
        let id = server
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.starts_with(PLUGIN_SERVER_PREFIX)
            && server.get("plugin").is_none_or(|p| !js::truthy(p))
        {
            return Err(format!(
                "MCP server id \"{id}\" belongs to plugin packages; it is not started from an MCP server config"
            ));
        }
        let gate = self.server_lock(&id);
        let _g = gate.lock().await;
        if let Some(existing) = self.inner().connection(&id) {
            return Ok(existing);
        }
        self.start_connection(&id, server, stop).await
    }

    /// `startConnection`, under the server's lock.
    async fn start_connection(
        self: &Arc<Self>,
        id: &str,
        server: Server,
        stop: &CancellationToken,
    ) -> Result<Arc<Connection>, String> {
        if self.shutdown.is_cancelled() {
            return Err("MCP bridge is shutting down".into());
        }
        if server.get("plugin").is_some_and(js::truthy) {
            return Err("Plugin package servers are started by the plugin service".into());
        }
        let transport_name = server
            .get("transport")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("stdio");
        tracing::info!(
            server_id = id,
            transport = transport_name,
            "Connecting to MCP server"
        );
        {
            let mut inner = self.inner();
            inner.intentional.remove(id);
            inner.clear_timer(id);
            inner.said.remove(id);
        }
        let (etx, erx) = mpsc::unbounded_channel();
        let transport = if server.contains_key("credentialConnection") {
            let connector = self
                .connector
                .get()
                .ok_or("MCP credential connection requires a trusted connector")?;
            connector
                .open(&server, etx, self.shutdown.child_token())
                .await
                .map(Transport::Bound)
        } else {
            let remote = matches!(transport_name, "sse" | "streamable-http");
            let bearer = match self.connector.get().filter(|_| remote) {
                Some(connector) => connector.bearer(&server).await,
                None => None,
            };
            Transport::start(&server, etx, bearer)
        }
        .inspect_err(|err| {
            tracing::error!(server_id = id, err, "Failed to connect to MCP server");
        })?;
        let (rpc, inbound) = Rpc::new(&server);
        let timeout = server.get("requestTimeoutMs").cloned();
        let conn = Arc::new(Connection {
            id: id.to_owned(),
            server: Mutex::new(server),
            transport,
            rpc,
            catalog: Mutex::new(Catalog {
                status: Status::Connecting,
                error: None,
                capabilities: json!({}),
                instructions: None,
                tools: Vec::new(),
                app_only: Vec::new(),
                resources: Vec::new(),
                templates: Vec::new(),
                prompts: Vec::new(),
            }),
        });
        tokio::spawn(Arc::clone(self).pump(Arc::clone(&conn), erx));
        let initialized = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err("MCP bridge is shutting down".into()),
            () = stop.cancelled() => Err("The connection was given up".into()),
            result = initialize(&conn, timeout) => result,
        };
        match initialized {
            Ok(()) => {
                {
                    let mut inner = self.inner();
                    inner.attempts.remove(id);
                    inner.unregister(id);
                    inner.connections.push((id.to_owned(), Arc::clone(&conn)));
                }
                tokio::spawn(refresh(Arc::downgrade(&conn), inbound));
                let c = conn.catalog();
                tracing::info!(
                    server_id = id,
                    tools = c.tools.len(),
                    resources = c.resources.len(),
                    prompts = c.prompts.len(),
                    "MCP server connected"
                );
                Ok(conn)
            }
            Err(err) => {
                conn.set_status(Status::Error, Some(err.clone()));
                conn.rpc.cleanup("MCP connection closed");
                conn.transport.close_and_wait(EXIT_GRACE).await;
                tracing::error!(server_id = id, err, "Failed to connect to MCP server");
                Err(err)
            }
        }
    }

    /// The transport's handlers: messages to the protocol, errors and the
    /// close to the connection (and an unexpected close to a reconnect).
    async fn pump(
        self: Arc<Self>,
        conn: Arc<Connection>,
        mut events: mpsc::UnboundedReceiver<Event>,
    ) {
        while let Some(event) = events.recv().await {
            match event {
                Event::Message(line) => conn.rpc.handle(&line),
                Event::Failed { id, error } => {
                    let err = conn.rpc.error(&error);
                    tracing::error!(server_id = conn.id, err, "MCP request failed");
                    // Requests of others go on. Without any, the connection is
                    // in doubt, and its next use opens it anew.
                    if conn.rpc.alone(id) {
                        conn.set_status(Status::Error, Some(err.clone()));
                    }
                    conn.rpc.fail(id, &err);
                }
                Event::Error(err) => {
                    let err = conn.rpc.error(&err);
                    tracing::error!(server_id = conn.id, err, "MCP transport error");
                    conn.set_status(Status::Error, Some(err.clone()));
                    conn.rpc.cleanup(&err);
                }
                Event::Reported(said) => {
                    let transport::Said { text, new } = conn.rpc.said(&said);
                    {
                        let mut inner = self.inner();
                        if inner.intentional.contains(&conn.id) {
                            tracing::debug!(server_id = conn.id, text = new, "MCP server stopped");
                            continue;
                        }
                        if !text.is_empty() {
                            inner.said.insert(conn.id.clone(), text);
                        }
                    }
                    if !new.is_empty() {
                        tracing::error!(
                            server_id = conn.id,
                            text = new,
                            "MCP server reported an error"
                        );
                    }
                    conn.set_status(Status::Error, Some(REPORTED.into()));
                    conn.rpc.cleanup(REPORTED);
                }
                Event::Close => {
                    if conn.status() == Status::Connecting {
                        conn.set_status(
                            Status::Error,
                            Some("MCP transport closed during initialization".into()),
                        );
                    }
                    conn.rpc.cleanup("MCP connection closed");
                    let registered = self
                        .inner()
                        .connection(&conn.id)
                        .is_some_and(|c| Arc::ptr_eq(&c, &conn));
                    if registered {
                        tracing::info!(server_id = conn.id, "MCP transport closed");
                        conn.set_status(Status::Disconnected, None);
                        let unexpected = !self.inner().intentional.contains(&conn.id);
                        if unexpected {
                            self.schedule_reconnect(conn.id.clone());
                        }
                    }
                    return;
                }
            }
        }
    }

    /// What the server's program wrote about its last error, without its logins
    /// and what looks like one. For administrators: a call only fails with
    /// [`REPORTED`].
    #[must_use]
    pub fn last_words(&self, id: &str) -> Option<String> {
        self.inner().said.get(id).cloned()
    }

    /// `scheduleReconnect`: exponential backoff, at most 6 attempts.
    fn schedule_reconnect(self: &Arc<Self>, id: String) {
        let mut inner = self.inner();
        inner.clear_timer(&id);
        let attempts = inner.attempts.get(&id).copied().unwrap_or(0);
        if self.shutdown.is_cancelled() || inner.intentional.contains(&id) {
            return;
        }
        if attempts >= MAX_RECONNECT_ATTEMPTS {
            tracing::warn!(
                server_id = id,
                attempts,
                "MCP server reconnect gave up after max attempts"
            );
            return;
        }
        let delay = (RECONNECT_BASE_MS << attempts).min(RECONNECT_MAX_MS);
        inner.attempts.insert(id.clone(), attempts + 1);
        tracing::info!(
            server_id = id,
            attempt = attempts + 1,
            delay_ms = delay,
            "Scheduling MCP server reconnect"
        );
        let me = Arc::clone(self);
        let key = id.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let latest = {
                let mut inner = me.inner();
                inner.timers.remove(&id);
                if inner.intentional.contains(&id) {
                    return;
                }
                inner.config(&id).and_then(Value::as_object).cloned()
            };
            match latest {
                Some(s) if s.get("isEnabled").is_some_and(js::truthy) => {
                    if let Err(err) = me.restart(&id, s).await {
                        tracing::error!(server_id = id, err, "MCP reconnect attempt failed");
                        if !me.inner().intentional.contains(&id) {
                            me.schedule_reconnect(id);
                        }
                    }
                }
                _ => {
                    let gate = me.server_lock(&id);
                    let _g = gate.lock().await;
                    me.retire(&id).await;
                }
            }
        });
        inner.timers.insert(key, timer);
    }

    /// `restart`: close the registered connection, wait for it, connect afresh.
    async fn restart(
        self: &Arc<Self>,
        id: &str,
        server: Server,
    ) -> Result<Arc<Connection>, String> {
        let gate = self.server_lock(id);
        let _g = gate.lock().await;
        if self.inner().intentional.contains(id) {
            return Err(format!("MCP server {id} was disconnected while restarting"));
        }
        // Another caller may have finished reconnecting while we waited.
        if let Some(conn) = self
            .connection(id)
            .filter(|c| c.status() == Status::Connected)
        {
            return Ok(conn);
        }
        self.retire(id).await;
        if self.inner().intentional.contains(id) {
            return Err(format!("MCP server {id} was disconnected while restarting"));
        }
        self.start_connection(id, server, &CancellationToken::new())
            .await
    }

    /// `retire`: unregister and close, waiting for the process (server lock held).
    async fn retire(&self, id: &str) {
        let stale = self.inner().unregister(id);
        if let Some(stale) = stale {
            stale.rpc.cleanup("MCP connection closed");
            stale.transport.close_and_wait(EXIT_GRACE).await;
        }
    }

    /// `disconnect`: no reconnect, `shutdown` sent, process gone on return.
    pub async fn disconnect(&self, id: &str) {
        {
            let mut inner = self.inner();
            inner.intentional.insert(id.to_owned());
            inner.clear_timer(id);
            inner.attempts.remove(id);
        }
        let gate = self.server_lock(id);
        let _g = gate.lock().await;
        let Some(conn) = self.inner().connection(id) else {
            return;
        };
        // ponytail: Node also sends `shutdown` to a dead connection and waits out its 30 s timeout; skipped here.
        if conn.status() == Status::Connected {
            // A server that never answers must not keep its process alive.
            let shutdown = conn.request("shutdown", None);
            if let Ok(Err(err)) = tokio::time::timeout(EXIT_GRACE, shutdown).await {
                tracing::error!(err, "background task failed in bridge");
            }
        }
        self.retire(id).await;
        tracing::info!(server_id = id, "MCP server disconnected");
    }

    /// `ensureConnected`: one fresh connect of an enabled server that is down.
    pub async fn ensure_connected(self: &Arc<Self>, id: &str) {
        if self
            .connection(id)
            .is_some_and(|c| c.status() == Status::Connected)
        {
            return;
        }
        let server = {
            let mut inner = self.inner();
            let server = inner.config(id).and_then(Value::as_object).cloned();
            match server {
                Some(s)
                    if s.get("isEnabled").is_some_and(js::truthy)
                        && !inner.intentional.contains(id)
                        && !id.starts_with(PLUGIN_SERVER_PREFIX) =>
                {
                    inner.clear_timer(id);
                    inner.attempts.remove(id);
                    s
                }
                _ => return,
            }
        };
        match self.restart(id, server).await {
            Ok(_) => self.breaker.reset(id),
            Err(err) => tracing::warn!(server_id = id, err, "On-demand MCP reconnect failed"),
        }
    }

    /// `connectAll`: load, then connect every enabled server in parallel.
    pub async fn connect_all(self: &Arc<Self>, store: &dyn Storage) {
        let enabled = tokio::select! {
            () = self.shutdown.cancelled() => return,
            enabled = store.auto_start() => enabled,
        };
        match enabled {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                tracing::error!(err, "MCP connectAll failed");
                return;
            }
        }
        let loaded = tokio::select! {
            () = self.shutdown.cancelled() => return,
            loaded = self.load_config(store) => loaded,
        };
        if let Err(err) = loaded {
            tracing::error!(err, "MCP connectAll failed");
            return;
        }
        let configs = self.server_configs();
        let mut runs = Vec::new();
        for s in configs {
            let Some(server) = s.as_object().cloned() else {
                continue;
            };
            let id = id_of(&s).unwrap_or_default().to_owned();
            if id.starts_with(PLUGIN_SERVER_PREFIX) {
                tracing::warn!(
                    server_id = id,
                    "Ignoring an MCP server config whose id belongs to plugin packages"
                );
                continue;
            }
            if server.get("isEnabled").is_some_and(js::truthy) {
                let me = Arc::clone(self);
                runs.push(async move { (id, me.connect(server).await) });
            }
        }
        for (id, result) in futures_util::future::join_all(runs).await {
            if let Err(error) = result {
                tracing::error!(error, server_id = id, "Failed to connect to MCP server");
            }
        }
    }

    /// Schedule boot discovery with a shared deadline for consumers.
    pub fn start_connect_all(self: &Arc<Self>, store: Arc<dyn Storage>) {
        let mut initial = lock(&self.initial);
        if initial.is_some() || self.shutdown.is_cancelled() {
            return;
        }
        let (done, pending) = watch::channel(());
        *initial = Some((Instant::now() + INITIAL_CONNECT_WAIT, pending));
        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            bridge.connect_all(&*store).await;
            drop(done);
        });
    }

    /// Wait for initial discovery until the single boot deadline expires.
    pub async fn when_initially_connected(&self) {
        let initial = lock(&self.initial).clone();
        if let Some((deadline, mut pending)) = initial
            && deadline > Instant::now()
        {
            let settled = tokio::select! {
                () = self.shutdown.cancelled() => true,
                result = tokio::time::timeout_at(deadline, pending.changed()) => result.is_ok(),
            };
            if !settled {
                tracing::warn!("MCP servers still connecting after the initial deadline");
            }
        }
    }

    /// `disconnectAll` (shutdown), in parallel, including in-flight starts.
    pub async fn disconnect_all(&self) {
        self.shutdown.cancel();
        let ids: Vec<String> = lock(&self.server_locks).keys().cloned().collect();
        {
            let mut inner = self.inner();
            let pending: Vec<String> = inner.timers.keys().cloned().collect();
            for id in pending {
                inner.intentional.insert(id.clone());
                inner.clear_timer(&id);
            }
        }
        futures_util::future::join_all(ids.iter().map(|id| self.disconnect(id))).await;
        let initial = lock(&self.initial).clone();
        if let Some((_, mut pending)) = initial {
            let _ = pending.changed().await;
        }
    }

    /// Operator-side tool call. Credential-bound calls require agent dispatch.
    ///
    /// # Errors
    /// The request was refused or failed.
    pub async fn call_tool(
        self: &Arc<Self>,
        id: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.call_tool_checked(id, tool, args, None, false)
            .await
            .map_err(|e| e.to_string())
    }

    async fn call_tool_checked(
        self: &Arc<Self>,
        id: &str,
        tool: &str,
        args: Value,
        context: Option<&crate::ToolContext>,
        from_app: bool,
    ) -> Result<Value, crate::ToolError> {
        use crate::ToolError;

        let wrapped = serde_json::Map::from_iter([("arguments".to_owned(), args.clone())]);
        if let Some(refusal) = crate::middleware::credential_refusal("mcp", tool, &wrapped) {
            return Err(ToolError::NotExecuted(refusal));
        }
        if resolve_tool_exposure(&self.config_of(id), tool) == "hidden" {
            return Err(hidden(id, tool));
        }
        self.check_access(id, context).await?;
        self.ensure_connected(id).await;
        let breaker = &self.breaker;
        self.circuit_closed(id)?;
        let Some(conn) = self
            .connection(id)
            .filter(|c| c.status() == Status::Connected)
        else {
            breaker.record_failure(id);
            return Err(ToolError::NotExecuted(format!(
                "MCP server not connected: {id}"
            )));
        };
        self.call_on(&conn, tool, args, context, from_app).await
    }

    /// Calls a tool on `conn` and no other connection of its server: for a
    /// caller that has checked what this one offers.
    ///
    /// # Errors
    /// The request was refused or failed, or `conn` is no longer open.
    pub async fn call_tool_on(
        &self,
        conn: &Arc<Connection>,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let wrapped = serde_json::Map::from_iter([("arguments".to_owned(), args.clone())]);
        if let Some(refusal) = crate::middleware::credential_refusal("mcp", tool, &wrapped) {
            return Err(refusal);
        }
        self.circuit_closed(&conn.id).map_err(|e| e.to_string())?;
        self.call_on(conn, tool, args, None, false)
            .await
            .map_err(|e| e.to_string())
    }

    fn circuit_closed(&self, id: &str) -> Result<(), crate::ToolError> {
        if self.breaker.can_call(id) {
            return Ok(());
        }
        Err(crate::ToolError::NotExecuted(format!(
            "MCP server circuit open: {id} (cooldown {}ms remaining)",
            self.breaker.state(id)["cooldownRemainingMs"]
        )))
    }

    async fn call_on(
        &self,
        conn: &Arc<Connection>,
        tool: &str,
        args: Value,
        context: Option<&crate::ToolContext>,
        from_app: bool,
    ) -> Result<Value, crate::ToolError> {
        use crate::ToolError;

        self.check_current(conn, context).await?;
        let (id, breaker) = (&conn.id, &self.breaker);
        let other_audience = if from_app {
            !conn.app_may_call(tool)
        } else {
            conn.app_only(tool)
        };
        if resolve_tool_exposure(&conn.server(), tool) == "hidden" || other_audience {
            return Err(hidden(id, tool));
        }
        match conn
            .request(
                "tools/call",
                Some(json!({ "name": tool, "arguments": args })),
            )
            .await
        {
            Ok(result) => {
                breaker.record_success(id);
                Ok(result)
            }
            Err(err) => {
                // A refused request is an answer: the server works.
                if is_answer(&err) {
                    breaker.record_success(id);
                } else {
                    breaker.record_failure(id);
                }
                Err(ToolError::Failed(err))
            }
        }
    }

    async fn check_access(
        &self,
        id: &str,
        context: Option<&crate::ToolContext>,
    ) -> Result<(), crate::ToolError> {
        if let Some(conn) = self.connection(id) {
            return conn.check_access(context).await;
        }
        if self.config_of(id).contains_key("credentialConnection") {
            return Err(crate::ToolError::NotExecuted(
                "MCP credential connection is unavailable; connect it through the operator first"
                    .into(),
            ));
        }
        Ok(())
    }

    async fn check_current(
        &self,
        conn: &Arc<Connection>,
        context: Option<&crate::ToolContext>,
    ) -> Result<(), crate::ToolError> {
        conn.check_access(context).await?;
        if self.shutdown.is_cancelled()
            || conn.status() != Status::Connected
            || self
                .connection(&conn.id)
                .is_none_or(|current| !Arc::ptr_eq(&current, conn))
        {
            return Err(crate::ToolError::NotExecuted(
                "MCP connection changed before dispatch".into(),
            ));
        }
        Ok(())
    }
}

fn hidden(id: &str, tool: &str) -> crate::ToolError {
    crate::ToolError::NotExecuted(format!(
        "MCP tool '{tool}' on server '{id}' is hidden by the server's exposure setting."
    ))
}

/// The handshake and the catalog (`startConnection`'s try block).
async fn initialize(conn: &Connection, timeout: Option<Value>) -> Result<(), String> {
    conn.assert_initializing()?;
    // Whoever gives the whole start a limit does not want a shorter one here.
    if let Some(ms) = conn.server().get("startTimeoutMs") {
        conn.rpc.set_timeout(ms)?;
    }
    let init = conn
        .request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}, "resources": {}, "prompts": {},
                    "extensions": { apps::UI_EXTENSION: { "mimeTypes": [apps::UI_MIME] } },
                },
                "clientInfo": { "name": "assistant", "version": "1.0.0" },
            })),
        )
        .await?;
    let capabilities = init
        .get("capabilities")
        .filter(|c| js::truthy(c))
        .cloned()
        .unwrap_or_else(|| json!({}));
    {
        let mut c = lock(&conn.catalog);
        c.instructions = init
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        c.capabilities = capabilities.clone();
    }
    conn.rpc
        .notify(&conn.transport, "notifications/initialized")?;
    let has = |k: &str| capabilities.get(k).is_some_and(js::truthy);
    if has("tools") {
        conn.load_tools().await?;
    }
    if has("resources") {
        let resources = conn.drain("resources/list", "resources").await?;
        let templates = conn
            .drain("resources/templates/list", "resourceTemplates")
            .await
            .unwrap_or_default();
        let mut c = lock(&conn.catalog);
        c.resources = resources;
        c.templates = templates;
    }
    if has("prompts") {
        let prompts = conn.drain("prompts/list", "prompts").await?;
        lock(&conn.catalog).prompts = prompts;
    }
    if let Some(ms) = timeout {
        conn.rpc.set_timeout(&ms)?;
    }
    conn.assert_initializing()?;
    conn.set_status(Status::Connected, None);
    Ok(())
}

/// The `list_changed` notifications, one refresh at a time. Ends when the
/// connection is dropped (its protocol holds the sender).
async fn refresh(conn: Weak<Connection>, mut inbound: mpsc::UnboundedReceiver<Value>) {
    while let Some(message) = inbound.recv().await {
        let Some(conn) = conn.upgrade() else { return };
        // A server request (it has an id) gets no answer, as in Node.
        if message.get("id").is_some() || conn.status() != Status::Connected {
            continue;
        }
        let outcome: Result<(), String> = async {
            match message.get("method").and_then(Value::as_str) {
                Some("notifications/tools/list_changed") => conn.load_tools().await?,
                Some("notifications/prompts/list_changed") => {
                    let prompts = conn.drain("prompts/list", "prompts").await?;
                    lock(&conn.catalog).prompts = prompts;
                }
                Some("notifications/resources/list_changed") => {
                    let resources = conn.drain("resources/list", "resources").await?;
                    let templates = conn
                        .drain("resources/templates/list", "resourceTemplates")
                        .await
                        .unwrap_or_default();
                    let mut c = lock(&conn.catalog);
                    c.resources = resources;
                    c.templates = templates;
                }
                _ => {}
            }
            Ok(())
        }
        .await;
        if let Err(err) = outcome {
            tracing::warn!(err, server_id = conn.id, "MCP catalog refresh failed");
        }
    }
}

async fn read_file(path: &str) -> Result<Value, String> {
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_str::<Value>(&text)
        .map(js::normalize)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod trouble_tests;
