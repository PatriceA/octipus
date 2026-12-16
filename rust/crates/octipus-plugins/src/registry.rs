//! The plugin server registry: what Node's MCP bridge does for plugin
//! packages (`syncPluginServers`, `serverFor`, `setPluginServers`, the start
//! guard), for the two runtimes this host runs:
//!
//! - `package`: `server.command` in the OS sandbox ([`crate::package`]),
//!   with an egress proxy for its declared hosts and the host API;
//! - `wasm`: a component under wasmtime ([`crate::wasm`]).
//!
//! `in-process` packages never get a server here (D14); the service lists
//! them disabled.
//!
//! Every installed package gets an entry under `plugin-<name>`
//! ([`PLUGIN_SERVER_PREFIX`]). An enabled one is started on [`PluginServers::sync_with`]:
//! the check before every start ([`PluginPackages::check_before_start`]),
//! then `tools/list`. Its declared tools (and only those: an undeclared name
//! the server offers is hidden) are what [`PluginServers::tools`] lists for
//! the tool registry, with the manifest's descriptions (what the admin
//! agreed to), never the server's. Its state answers the service's
//! [`HostState`] (`connected`, the server problem).
//!
//! Both runtimes start one process or instance per exchange, so a call runs
//! the start check again (cached for [`RUN_CHECK_TTL`], `packageRunProblem`)
//! and only the bytes approved run.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;

use octipus_tools::egress_proxy::{PluginEgress, ProxyOptions};
use octipus_tools::shell::sandbox::SandboxMode;

use crate::PluginError;
use crate::contributions::{ContributionBinder, ContributionBindings};
use crate::package::{Launch, LaunchEgress};
use crate::service::{HostState, PluginPackages, PluginVault, ServerSpec};
use crate::wasm::{Grants, Limits, WasmPlugin, WasmRuntime};

/// Server ids starting with this belong to plugin packages (`PLUGIN_SERVER_PREFIX`).
pub const PLUGIN_SERVER_PREFIX: &str = "plugin-";
/// The host API as a `package` server reaches it, through its egress proxy (`HOST_API_URL`).
pub const HOST_API_URL: &str = "http://octipus-host.internal";
/// The `_meta` key of a call's host API grant (`PLUGIN_HOST_META_KEY`).
pub const PLUGIN_HOST_META_KEY: &str = "octipus/host";
/// How long a start check is kept for calls (`RUN_CHECK_TTL_MS`).
pub const RUN_CHECK_TTL: Duration = Duration::from_secs(30);

/// The server id of a package.
#[must_use]
pub fn server_id(package: &str) -> String {
    format!("{PLUGIN_SERVER_PREFIX}{package}")
}

/// `pluginServerListing`: the host-written description of a plugin server.
#[must_use]
pub fn server_listing(package: &str, title: &str, tools: usize) -> String {
    let s = if tools == 1 { "" } else { "s" };
    format!("{title} (plugin {package}), {tools} tool{s}")
}

/// How the registry starts servers.
#[derive(Clone)]
pub struct RegistryConfig {
    /// The Octipus API (`hostApiTarget`), for packages granted host scopes.
    pub host_api: Option<SocketAddr>,
    /// The `octipus` binary that runs `__egress-bridge` inside the sandbox.
    pub launcher: Option<PathBuf>,
    /// Where egress proxy sockets are made (`pluginRunDir`).
    pub socket_parent: Option<PathBuf>,
    /// The operator's egress policy and resolver, on top of the declared hosts.
    pub proxy: ProxyOptions,
    /// What one wasm call may consume.
    pub limits: Limits,
    /// Where commands, schedules, events, context and roles bind.
    pub binder: Arc<dyn ContributionBinder>,
}

/// One tool a plugin server offers the tool registry.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginTool {
    /// `plugin-<package>`.
    pub server_id: String,
    pub package: String,
    pub name: String,
    /// `read`, `write` or `external`.
    pub effect: String,
    /// The manifest's description, else the server's.
    pub description: String,
    /// The server's `inputSchema`.
    pub input_schema: Value,
}

/// A server's state, as the admin view shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerState {
    pub id: String,
    /// The package's runtime.
    pub runtime: String,
    pub enabled: bool,
    pub connected: bool,
    /// Why it does not run (refused start, failed start, preparation).
    pub problem: Option<String>,
}

enum Runner {
    Package(Launch),
    Wasm {
        plugin: Arc<WasmPlugin>,
        grants: Grants,
        /// sha256 of the component, so an approved change is compiled again.
        digest: String,
    },
}

struct Entry {
    spec: ServerSpec,
    runner: Option<Arc<Runner>>,
    connected: bool,
    problem: Option<String>,
    tools: Vec<PluginTool>,
}

/// The plugin servers of this host.
pub struct PluginServers {
    cfg: RegistryConfig,
    wasm: WasmRuntime,
    entries: Mutex<HashMap<String, Entry>>,
    /// Start checks for calls (`packageRunProblem`): problem and when.
    checked: Mutex<HashMap<String, (Option<String>, Instant)>>,
    /// One sync at a time.
    syncing: tokio::sync::Mutex<()>,
    changed: Notify,
    contributions: ContributionBindings,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PluginServers {
    /// A registry with nothing registered.
    ///
    /// # Errors
    /// When the wasm engine cannot be set up.
    pub fn new(cfg: RegistryConfig) -> Result<Self, PluginError> {
        Ok(Self {
            cfg,
            wasm: WasmRuntime::new()?,
            entries: Mutex::new(HashMap::new()),
            checked: Mutex::new(HashMap::new()),
            syncing: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
            contributions: ContributionBindings::default(),
        })
    }

    /// Resolves after the service reported a change ([`HostState::sync`]):
    /// the owner then runs [`PluginServers::sync_with`].
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// `syncPluginServers`: an entry for every installed package, each
    /// enabled one checked and started, entries of removed packages gone. A
    /// package whose server cannot be prepared keeps what it ran with, and
    /// the reason is its problem.
    ///
    /// # Errors
    /// The installed packages cannot be read.
    pub async fn sync_with<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
    ) -> Result<(), crate::service::PluginPackageError> {
        let _one = self.syncing.lock().await;
        // What may run changed: calls check again.
        lock(&self.checked).clear();
        let rows = svc.installed().await?;
        let mut next = HashMap::new();
        for row in rows.iter().cloned() {
            let id = server_id(&row.name);
            let spec = match svc.server_spec(&row).await {
                Ok(Some(spec)) => spec,
                Ok(None) => continue, // in-process: no server
                Err(e) => {
                    tracing::error!(pkg = %row.name, err = %e, "Plugin package could not be prepared; it keeps its current configuration");
                    let problem = Some(format!("Could not prepare the server: {e}"));
                    if let Some(mut old) = lock(&self.entries).remove(&id) {
                        old.problem = problem;
                        next.insert(id, old);
                    }
                    continue;
                }
            };
            let entry = self.start(svc, spec).await;
            next.insert(id, entry);
        }
        *lock(&self.entries) = next;
        // Commands, schedules, events, prompt, context and roles follow.
        self.contributions
            .apply(&rows, &|name| svc.package_dir(name), &*self.cfg.binder)
            .await;
        Ok(())
    }

    /// `pluginPromptSections`: the bound prompt sections for an agent of `role`.
    #[must_use]
    pub fn prompt_sections(&self, role: &str) -> Vec<(String, String)> {
        self.contributions.prompt_sections(role)
    }

    /// Check and start one server; its entry.
    async fn start<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        spec: ServerSpec,
    ) -> Entry {
        let mut entry = Entry {
            spec,
            runner: None,
            connected: false,
            problem: None,
            tools: Vec::new(),
        };
        if !entry.spec.enabled {
            return entry;
        }
        let name = entry.spec.package.clone();
        match svc.check_before_start(&name).await {
            Ok(None) => {}
            Ok(Some(problem)) => {
                entry.problem = Some(problem);
                return entry;
            }
            Err(e) => {
                entry.problem = Some(format!("Could not check the package: {e}"));
                return entry;
            }
        }
        lock(&self.checked).insert(name.clone(), (None, Instant::now()));
        let runner = match self.runner(&entry.spec) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                tracing::warn!(pkg = %name, err = %e, "Plugin package server could not be prepared");
                entry.problem = Some(e.to_string());
                return entry;
            }
        };
        let listed = match &*runner {
            Runner::Package(launch) => launch.list_tools().await,
            Runner::Wasm { plugin, grants, .. } => {
                plugin.list_tools(grants, &self.cfg.limits).await
            }
        };
        match listed {
            Ok(offered) => {
                entry.tools = declared_tools(&entry.spec, &offered);
                entry.connected = true;
                entry.runner = Some(runner);
            }
            Err(e) => {
                tracing::warn!(pkg = %name, err = %e, "Plugin package server did not start");
                entry.problem = Some(format!("Could not start the server: {e}"));
            }
        }
        entry
    }

    /// How a spec runs here.
    fn runner(&self, spec: &ServerSpec) -> Result<Runner, PluginError> {
        let host_api = (!spec.host_scopes.is_empty())
            .then_some(self.cfg.host_api)
            .flatten();
        if spec.runtime == "wasm" {
            self.wasm_runner(spec, host_api)
        } else {
            Self::package_runner(&self.cfg, spec, host_api)
        }
    }

    /// A `wasm` server: the component compiled once per content.
    fn wasm_runner(
        &self,
        spec: &ServerSpec,
        host_api: Option<SocketAddr>,
    ) -> Result<Runner, PluginError> {
        let entry = spec
            .manifest
            .get("entry")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::Manifest("entry is required".into()))?;
        let bytes = std::fs::read(spec.dir.join(entry))
            .map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
        let digest = hex(&Sha256::digest(&bytes));
        let id = server_id(&spec.package);
        // An unchanged component is not compiled again.
        let cached = lock(&self.entries).get(&id).and_then(|e| {
            e.runner.as_ref().and_then(|r| match &**r {
                Runner::Wasm {
                    plugin, digest: d, ..
                } if *d == digest => Some(Arc::clone(plugin)),
                _ => None,
            })
        });
        let plugin = if let Some(p) = cached {
            p
        } else {
            // The manifest rules first (as `WasmRuntime::load`), then these bytes.
            let problems = octipus_core::plugin_runtime::runtime_problems(&spec.manifest);
            if !problems.is_empty() {
                return Err(PluginError::Manifest(problems.join("; ")));
            }
            Arc::new(self.wasm.load_bytes(&spec.dir, &bytes)?)
        };
        std::fs::create_dir_all(&spec.data_dir)
            .map_err(|e| PluginError::Load(format!("data directory: {e}")))?;
        let mut env = spec.env.clone();
        set_last(&mut env, "OCTIPUS_PLUGIN_DATA_DIR", "/data".into());
        let host_url = host_api.map(|a| format!("http://{a}"));
        if let Some(url) = &host_url {
            set_last(&mut env, "OCTIPUS_HOST_URL", url.clone());
        }
        Ok(Runner::Wasm {
            plugin,
            grants: Grants {
                host_api: host_url,
                network: spec.network.clone(),
                data_dir: Some(spec.data_dir.clone()),
                env,
                label: Some(spec.package.clone()),
            },
            digest,
        })
    }

    /// A `package` server: its command in the sandbox, with its egress proxy.
    fn package_runner(
        cfg: &RegistryConfig,
        spec: &ServerSpec,
        host_api: Option<SocketAddr>,
    ) -> Result<Runner, PluginError> {
        let mut launch = Launch::from_manifest(&spec.dir, &spec.manifest)?;
        std::fs::create_dir_all(&spec.data_dir)
            .map_err(|e| PluginError::Load(format!("data directory: {e}")))?;
        let mut env = spec.env.clone();
        // Set last, so no secret can claim the names.
        set_last(
            &mut env,
            "OCTIPUS_PLUGIN_DATA_DIR",
            spec.data_dir.to_string_lossy().into_owned(),
        );
        if host_api.is_some() {
            set_last(&mut env, "OCTIPUS_HOST_URL", HOST_API_URL.into());
        }
        launch.env = env;
        launch.data_dir = Some(spec.data_dir.clone());
        // plugins.sandbox (or a marketplace origin) required refuses to
        // start without a runner; off runs it unwrapped.
        launch.sandbox = if spec.sandbox_required {
            SandboxMode::Required
        } else {
            SandboxMode::Off
        };
        if !spec.network.is_empty() || host_api.is_some() {
            launch.egress = Some(LaunchEgress {
                egress: PluginEgress {
                    label: spec.package.clone(),
                    allowed: spec.network.clone(),
                    host_api,
                },
                options: cfg.proxy.clone(),
                launcher: cfg.launcher.clone(),
                socket_parent: cfg.socket_parent.clone(),
            });
        }
        Ok(Runner::Package(launch))
    }

    /// The declared tools of every connected server, for the tool registry.
    #[must_use]
    pub fn tools(&self) -> Vec<PluginTool> {
        let entries = lock(&self.entries);
        let mut ids: Vec<&String> = entries.keys().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| entries.get(id))
            .filter(|e| e.connected)
            .flat_map(|e| e.tools.iter().cloned())
            .collect()
    }

    /// Every registered server's state.
    #[must_use]
    pub fn servers(&self) -> Vec<ServerState> {
        let entries = lock(&self.entries);
        let mut out: Vec<ServerState> = entries
            .iter()
            .map(|(id, e)| ServerState {
                id: id.clone(),
                runtime: e.spec.runtime.clone(),
                enabled: e.spec.enabled,
                connected: e.connected,
                problem: e.problem.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// The host-written listing of a server (`description` in Node's bridge).
    #[must_use]
    pub fn listing(&self, id: &str) -> Option<String> {
        lock(&self.entries)
            .get(id)
            .map(|e| server_listing(&e.spec.package, &e.spec.title, e.spec.tools.len()))
    }

    /// One `tools/call` of a declared tool of a connected server. `host` is
    /// the call's host API grant (`token`, `expiresAt`, `scopes`, from the
    /// host API's token issuer); the registry adds the `url` the runtime
    /// reaches the host API by. The MCP result (`content`, `isError`).
    ///
    /// # Errors
    /// An unknown or stopped server, an undeclared tool, a start check that
    /// now refuses, or the runtime's failure.
    pub async fn call<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        id: &str,
        tool: &str,
        arguments: &Value,
        host: Option<Map<String, Value>>,
    ) -> Result<Value, PluginError> {
        let (runner, package) = {
            let entries = lock(&self.entries);
            let e = entries
                .get(id)
                .ok_or_else(|| PluginError::Load(format!("No plugin server {id}")))?;
            let runner = e.runner.clone().filter(|_| e.connected).ok_or_else(|| {
                PluginError::Load(format!(
                    "{id} is not running{}",
                    e.problem
                        .as_deref()
                        .map(|p| format!(": {p}"))
                        .unwrap_or_default()
                ))
            })?;
            if !e.tools.iter().any(|t| t.name == tool) {
                return Err(PluginError::Load(format!(
                    "{tool} is not a tool {} declares",
                    e.spec.package
                )));
            }
            (runner, e.spec.package.clone())
        };
        if let Some(problem) = self.run_problem(svc, &package).await {
            return Err(PluginError::Load(problem));
        }
        let meta = host.map(|mut grant| {
            let url = match &*runner {
                Runner::Wasm { grants, .. } => grants.host_api.clone().unwrap_or_default(),
                Runner::Package(_) => HOST_API_URL.to_owned(),
            };
            grant.insert("url".into(), Value::String(url));
            json!({ PLUGIN_HOST_META_KEY: grant })
        });
        match &*runner {
            Runner::Package(launch) => launch.call_tool(tool, arguments, meta.as_ref()).await,
            Runner::Wasm { plugin, grants, .. } => {
                plugin
                    .call_tool(tool, arguments, meta.as_ref(), grants, &self.cfg.limits)
                    .await
            }
        }
    }

    /// `packageRunProblem`: the start check, cached for [`RUN_CHECK_TTL`].
    async fn run_problem<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        name: &str,
    ) -> Option<String> {
        if let Some((problem, at)) = lock(&self.checked).get(name)
            && at.elapsed() < RUN_CHECK_TTL
        {
            return problem.clone();
        }
        let problem = match svc.check_before_start(name).await {
            Ok(p) => p,
            Err(e) => Some(format!("Could not check the package: {e}")),
        };
        let mut checked = lock(&self.checked);
        if checked.len() >= 1000 {
            checked.clear();
        }
        checked.insert(name.to_owned(), (problem.clone(), Instant::now()));
        problem
    }
}

/// The server's tools that its manifest declares, with the manifest's words.
fn declared_tools(spec: &ServerSpec, offered: &[Value]) -> Vec<PluginTool> {
    spec.tools
        .iter()
        .filter_map(|(name, effect)| {
            let found = offered
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name.as_str()))?;
            let description = spec
                .descriptions
                .get(name)
                .and_then(Value::as_str)
                .or_else(|| found.get("description").and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            Some(PluginTool {
                server_id: server_id(&spec.package),
                package: spec.package.clone(),
                name: name.clone(),
                effect: effect.clone(),
                description,
                input_schema: found
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object" })),
            })
        })
        .collect()
}

/// Set `key` last in `env`, dropping any earlier value of it.
fn set_last(env: &mut Vec<(String, String)>, key: &str, value: String) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_owned(), value));
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The registry is what runs packages for the service: its connected and
/// problem state feed the package views; a change asks for a sync.
impl HostState for Arc<PluginServers> {
    fn server_problem(&self, name: &str) -> Option<String> {
        lock(&self.entries)
            .get(&server_id(name))
            .and_then(|e| e.problem.clone())
    }

    fn connected(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(&server_id(name))
            .is_some_and(|e| e.connected)
    }

    fn contribution_binding(&self, name: &str) -> Option<(Vec<String>, Vec<String>)> {
        self.contributions.binding(name)
    }

    fn bound_prompt_chars(&self, name: &str) -> Option<usize> {
        self.contributions.bound_prompt_chars(name)
    }

    async fn sync(&self) {
        lock(&self.checked).clear();
        self.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octipus_tools::egress_proxy::PLUGIN_HOST_ALIAS;

    #[test]
    fn listing_and_ids_are_nodes() {
        assert_eq!(server_id("reader"), "plugin-reader");
        assert_eq!(
            server_listing("reader", "Reader", 4),
            "Reader (plugin reader), 4 tools"
        );
        assert_eq!(server_listing("x", "X", 1), "X (plugin x), 1 tool");
        // The alias the package runtime reaches the host API by is the proxy's.
        assert_eq!(HOST_API_URL, format!("http://{PLUGIN_HOST_ALIAS}"));
    }

    #[test]
    fn tools_use_manifest_order_and_only_include_offered_declarations() {
        let schema = json!({ "type": "object", "required": ["text"] });
        let spec = ServerSpec {
            package: "fixture".into(),
            version: "1.0.0".into(),
            title: "Fixture".into(),
            runtime: "package".into(),
            manifest: json!({}),
            dir: PathBuf::new(),
            data_dir: PathBuf::new(),
            env: vec![],
            network: vec![],
            host_scopes: vec![],
            sandbox_required: true,
            enabled: true,
            tools: vec![
                ("write".into(), "write".into()),
                ("missing".into(), "read".into()),
                ("read".into(), "read".into()),
            ],
            descriptions: Map::from_iter([("write".into(), json!("Manifest description"))]),
            max_protection: 0,
            model_cli_tools: false,
        };
        let offered = [
            json!({ "name": 42 }),
            json!({ "name": "read", "description": "Server description" }),
            json!({ "name": "extra" }),
            json!({
                "name": "write",
                "description": "Ignored server description",
                "inputSchema": schema
            }),
        ];

        assert!(declared_tools(&spec, &[]).is_empty());
        let tools = declared_tools(&spec, &offered);
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["write", "read"]
        );
        assert_eq!(tools[0].effect, "write");
        assert_eq!(tools[0].description, "Manifest description");
        assert_eq!(tools[0].input_schema, schema);
        assert_eq!(tools[1].description, "Server description");
        assert_eq!(tools[1].input_schema, json!({ "type": "object" }));
    }

    #[test]
    fn a_later_value_replaces_an_earlier_one() {
        let mut env = vec![
            ("OCTIPUS_PLUGIN_DATA_DIR".to_owned(), "/evil".to_owned()),
            ("A".to_owned(), "1".to_owned()),
        ];
        set_last(&mut env, "OCTIPUS_PLUGIN_DATA_DIR", "/data".into());
        assert_eq!(
            env,
            [
                ("A".to_owned(), "1".to_owned()),
                ("OCTIPUS_PLUGIN_DATA_DIR".to_owned(), "/data".to_owned())
            ]
        );
    }
}
