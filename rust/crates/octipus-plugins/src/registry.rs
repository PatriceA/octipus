//! The plugin server registry: what Node's MCP bridge does for plugin
//! packages (`syncPluginServers`, `serverFor`, `setPluginServers`, the start
//! guard), for the two runtimes this host runs:
//!
//! - `package`: `server.command` in the OS sandbox ([`crate::package`]),
//!   with an egress proxy for its declared hosts and the host API;
//! - `wasm`: a component under wasmtime ([`crate::wasm`]).
//!
//! - `in-process` with a `.wasm` entry: a component exporting the hooks
//!   world ([`crate::in_process`]), loaded while enabled and approved to run
//!   in the server process: its tools are listed like a server's, its
//!   `tool:before`/`tool:after` hooks and prompt sections run through
//!   [`PluginServers::tool_before`], [`PluginServers::tool_after`] and
//!   [`PluginServers::hook_prompt_sections`].
//!
//! `in-process` packages with a JavaScript entry never get a server here
//! (D14); the service lists them disabled.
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
//! the start check again (cached for [`RUN_CHECK_TTL`], `packageRunProblem`).
//! What runs is a copy of the package taken at start and checked against
//! its approved content hash ([`PluginPackages::snapshot_root`]), never the
//! live package directory; and a call runs only while the package's row is
//! enabled and unchanged since its server started (any write to it asks for
//! a sync, which starts it again).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use octipus_models::{ClassifiedError, Completion, Request};
use octipus_tools::egress_proxy::{PluginEgress, ProxyOptions};
use octipus_tools::shell::sandbox::SandboxMode;

use crate::PluginError;
use crate::contributions::{ContributionBinder, ContributionBindings};
use crate::in_process::{Before, HookPlugin, HookRuntime};
use crate::integrity::{CONTENT_MISMATCH_PROBLEM, hash_package_content};
use crate::pack::SIGNATURE_FILE;
use crate::package::{Launch, LaunchEgress};
use crate::provider;
use crate::service::{HostState, PluginPackages, PluginVault, Res, Revocation, ServerSpec};
use crate::trust::TrustedPublisher;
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
    /// An in-process hooks component, compiled from the verified bytes of its approved content.
    Hooks {
        plugin: Arc<HookPlugin>,
        digest: String,
    },
    Wasm {
        plugin: Arc<WasmPlugin>,
        grants: Grants,
        /// The approved content hash it was compiled from.
        digest: String,
    },
}

struct Entry {
    spec: ServerSpec,
    /// The row's revision (`xmin`) the runner was built from.
    revision: String,
    runner: Option<Arc<Runner>>,
    connected: bool,
    problem: Option<String>,
    /// `problem` holds what the plugin's program wrote.
    broken: bool,
    tools: Vec<PluginTool>,
}

impl Entry {
    fn did_not_start(&mut self, e: &PluginError) {
        let said = e.masked();
        tracing::warn!(pkg = %self.spec.package, err = %said, "Plugin package server did not start");
        self.problem = Some(format!("Could not start the server: {said}"));
        self.broken = e.has_last_words() || matches!(e, PluginError::Refused(_));
    }

    /// Its runner, or why it does not run, as a caller may read it.
    fn running(&self, id: &str) -> Result<Arc<Runner>, PluginError> {
        if let Some(runner) = self.runner.as_ref().filter(|_| self.connected) {
            return Ok(Arc::clone(runner));
        }
        let why = if !self.spec.enabled {
            Some("the plugin is disabled")
        } else if self.broken {
            Some(crate::BROKEN)
        } else {
            self.problem.as_deref()
        };
        let why = why.map(|w| format!(": {w}")).unwrap_or_default();
        Err(PluginError::Load(format!("{id} is not running{why}")))
    }
}

/// The plugin servers of this host.
pub struct PluginServers {
    cfg: RegistryConfig,
    wasm: WasmRuntime,
    hooks: HookRuntime,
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
            hooks: HookRuntime::new()?,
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
        // The model rows of the declared providers follow.
        svc.reconcile_models(&rows).await?;
        let mut next = HashMap::new();
        for row in rows.iter().cloned() {
            let id = server_id(&row.name);
            match self.start(svc, row).await {
                Ok(Some(entry)) => {
                    next.insert(id, entry);
                }
                Ok(None) => {} // in-process: no server
                Err((name, e)) => {
                    tracing::error!(pkg = %name, err = %e, "Plugin package could not be prepared; it keeps its current configuration");
                    let problem = Some(format!("Could not prepare the server: {e}"));
                    if let Some(mut old) = lock(&self.entries).remove(&id) {
                        old.problem = problem;
                        old.broken = false;
                        next.insert(id, old);
                    }
                }
            }
        }
        *lock(&self.entries) = next;
        prune_snapshots(&svc.snapshot_root(), &rows);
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

    /// Check and start one server; its entry, `None` for an `in-process`
    /// package, or the package and why its server could not be prepared.
    ///
    /// The spec is built from the row as read after the start check (which
    /// may pin its hash), so the runner, its revision and its copy all
    /// describe the same approved state.
    async fn start<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        row: crate::service::PackageRow,
    ) -> Result<Option<Entry>, (String, crate::service::PluginPackageError)> {
        let name = row.name.clone();
        let fail = |e| (name.clone(), e);
        let Some(spec) = svc.server_spec(&row).await.map_err(fail)? else {
            return Ok(None);
        };
        let mut entry = Entry {
            spec,
            revision: row.revision.clone(),
            runner: None,
            connected: false,
            problem: None,
            broken: false,
            tools: Vec::new(),
        };
        if !entry.spec.enabled {
            return Ok(Some(entry));
        }
        match svc.check_before_start(&name).await {
            Ok(None) => {}
            Ok(Some(problem)) => {
                entry.problem = Some(problem);
                return Ok(Some(entry));
            }
            Err(e) => {
                entry.problem = Some(format!("Could not check the package: {e}"));
                return Ok(Some(entry));
            }
        }
        // The row as it is now: the check may have pinned its hash.
        let row = match svc.find_row(&name).await.map_err(fail)? {
            Some(r) if r.enabled => r,
            _ => {
                entry.problem = Some(format!(
                    "{name} changed while it started; it starts on the next sync"
                ));
                return Ok(Some(entry));
            }
        };
        let Some(spec) = svc.server_spec(&row).await.map_err(fail)? else {
            return Ok(None);
        };
        entry.spec = spec;
        entry.revision = row.revision.clone();
        // The copy the current runner uses stays: a call may still run from it.
        let previous = lock(&self.entries)
            .get(&server_id(&name))
            .map(|e| e.spec.dir.clone());
        let Some(hash) = row.content_hash.clone() else {
            entry.problem = Some(format!("{name} has no approved content hash"));
            return Ok(Some(entry));
        };
        match snapshot(
            &entry.spec.dir,
            &svc.snapshot_root().join(&name),
            &name,
            &row.version,
            &hash,
            previous.as_deref(),
        ) {
            Ok(dir) => entry.spec.dir = dir,
            Err(problem) => {
                tracing::warn!(pkg = %name, %problem, "Plugin package copy could not be verified; not started");
                entry.problem = Some(problem);
                return Ok(Some(entry));
            }
        }
        lock(&self.checked).insert(name.clone(), (None, Instant::now()));
        let runner = match self.runner(&entry.spec, &hash) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                tracing::warn!(pkg = %name, err = %e, "Plugin package server could not be prepared");
                entry.problem = Some(e.to_string());
                return Ok(Some(entry));
            }
        };
        let listed = match &*runner {
            Runner::Package(launch) => launch.list_tools().await,
            Runner::Wasm { plugin, grants, .. } => {
                plugin.list_tools(grants, &self.cfg.limits).await
            }
            Runner::Hooks { plugin, .. } => plugin.tools(&self.cfg.limits).await,
        };
        match listed {
            Ok(offered) => {
                entry.tools = if matches!(&*runner, Runner::Hooks { .. }) {
                    hook_tools(&entry.spec, &offered)
                } else {
                    declared_tools(&entry.spec, &offered)
                };
                entry.problem = provider::missing_tool(&entry.spec.manifest, &offered);
                entry.connected = true;
                entry.runner = Some(runner);
            }
            Err(e) => entry.did_not_start(&e),
        }
        Ok(Some(entry))
    }

    /// How a spec runs here; `hash` is the approved content its copy holds.
    fn runner(&self, spec: &ServerSpec, hash: &str) -> Result<Runner, PluginError> {
        let host_api = (!spec.host_scopes.is_empty())
            .then_some(self.cfg.host_api)
            .flatten();
        if spec.runtime == "wasm" {
            self.wasm_runner(spec, host_api, hash)
        } else if spec.runtime == "in-process" {
            self.hooks_runner(spec, hash)
        } else {
            Self::package_runner(&self.cfg, spec, host_api)
        }
    }

    /// A `wasm` server: the component compiled once per approved content.
    fn wasm_runner(
        &self,
        spec: &ServerSpec,
        host_api: Option<SocketAddr>,
        hash: &str,
    ) -> Result<Runner, PluginError> {
        let entry = spec
            .manifest
            .get("entry")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::Manifest("entry is required".into()))?;
        let id = server_id(&spec.package);
        // Unchanged content (the same copy) is not compiled again.
        let cached = lock(&self.entries).get(&id).and_then(|e| {
            e.runner.as_ref().and_then(|r| match &**r {
                Runner::Wasm {
                    plugin, digest: d, ..
                } if d == hash => Some(Arc::clone(plugin)),
                _ => None,
            })
        });
        let plugin = if let Some(p) = cached {
            p
        } else {
            let bytes = std::fs::read(spec.dir.join(entry))
                .map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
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
                egress: Some(self.cfg.proxy.clone()),
            },
            digest: hash.to_owned(),
        })
    }

    /// An `in-process` hooks component: compiled once per approved content,
    /// from the bytes read once out of the copy verified against `hash`.
    fn hooks_runner(&self, spec: &ServerSpec, hash: &str) -> Result<Runner, PluginError> {
        let entry = spec
            .manifest
            .get("entry")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::Manifest("entry is required".into()))?;
        let id = server_id(&spec.package);
        let cached = lock(&self.entries).get(&id).and_then(|e| {
            e.runner.as_ref().and_then(|r| match &**r {
                Runner::Hooks { plugin, digest } if digest == hash => Some(Arc::clone(plugin)),
                _ => None,
            })
        });
        let plugin = if let Some(p) = cached {
            p
        } else {
            let bytes = std::fs::read(spec.dir.join(entry))
                .map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
            Arc::new(self.hooks.load(&bytes)?)
        };
        Ok(Runner::Hooks {
            plugin,
            digest: hash.to_owned(),
        })
    }

    /// The hook plugins allowed to run now, in package-name order. As for
    /// [`PluginServers::call`], the row is read at dispatch, not trusted from
    /// the last sync: a package disabled, removed or refused by the start
    /// check since then is left out (it is unloaded); one still enabled but
    /// changed since it loaded is an error, so a stale hook never decides
    /// and no hook of an enabled package is silently skipped.
    ///
    /// # Errors
    /// The row cannot be read, or an enabled package changed since it loaded.
    async fn hook_plugins<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
    ) -> Result<Vec<(String, Arc<HookPlugin>)>, PluginError> {
        let mut loaded: Vec<(String, String, Arc<HookPlugin>)> = lock(&self.entries)
            .values()
            .filter(|e| e.connected)
            .filter_map(|e| match e.runner.as_deref() {
                Some(Runner::Hooks { plugin, .. }) => Some((
                    e.spec.package.clone(),
                    e.revision.clone(),
                    Arc::clone(plugin),
                )),
                _ => None,
            })
            .collect();
        loaded.sort_by(|a, b| a.0.cmp(&b.0));
        // ponytail: one row read per loaded hook plugin per dispatch; a revision cache invalidated by HostState::sync if that shows up.
        let mut out = Vec::with_capacity(loaded.len());
        for (name, revision, plugin) in loaded {
            match svc
                .find_row(&name)
                .await
                .map_err(|e| PluginError::Load(format!("Could not check the package: {e}")))?
            {
                Some(row) if row.enabled && row.revision == revision => {}
                Some(row) if row.enabled => {
                    return Err(PluginError::Load(format!(
                        "{name} changed since its hooks loaded; they run again after the next sync"
                    )));
                }
                _ => continue,
            }
            if self.run_problem(svc, &name).await.is_none() {
                out.push((name, plugin));
            }
        }
        Ok(out)
    }

    /// `tool:before` of every loaded in-process plugin, in name order (a
    /// waterfall: each sees the arguments the one before left). Fail-closed,
    /// as Node's: a plugin that fails stops the call.
    ///
    /// # Errors
    /// A plugin failed (trap, fuel, memory, deadline, bad JSON); the message
    /// names it. A package changed since its hooks loaded (see `hook_plugins`).
    pub async fn tool_before<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        tool: &str,
        args: Value,
    ) -> Result<Before, PluginError> {
        let mut args = args;
        let mut rewritten = false;
        for (name, plugin) in self.hook_plugins(svc).await? {
            match plugin
                .tool_before(tool, &args, &self.cfg.limits)
                .await
                .map_err(|e| hook_failed(&name, "tool:before", e))?
            {
                Before::Proceed => {}
                Before::Rewrite(next) => {
                    args = next;
                    rewritten = true;
                }
                done @ (Before::Deny(_) | Before::Answer(_)) => return Ok(done),
            }
        }
        Ok(if rewritten {
            Before::Rewrite(args)
        } else {
            Before::Proceed
        })
    }

    /// `tool:after` of every loaded in-process plugin, in name order: the
    /// result as the last one that replaced it left it.
    ///
    /// # Errors
    /// As [`PluginServers::tool_before`].
    pub async fn tool_after<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        tool: &str,
        args: &Value,
        status: &str,
        result: Option<Value>,
    ) -> Result<Option<Value>, PluginError> {
        let mut result = result;
        for (name, plugin) in self.hook_plugins(svc).await? {
            if let Some(next) = plugin
                .tool_after(tool, args, status, result.as_ref(), &self.cfg.limits)
                .await
                .map_err(|e| hook_failed(&name, "tool:after", e))?
            {
                result = Some(next);
            }
        }
        Ok(result)
    }

    /// The prompt sections loaded in-process plugins add for an agent of
    /// `role`: (package, text). A plugin that fails adds none (logged); so
    /// does every plugin while one changed since it loaded (fail-open, logged).
    pub async fn hook_prompt_sections<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        role: &str,
    ) -> Vec<(String, String)> {
        let plugins = match self.hook_plugins(svc).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(err = %e, "In-process plugin prompt sections skipped");
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for (name, plugin) in plugins {
            match plugin.prompt_section(role, &self.cfg.limits).await {
                Ok(Some(text)) if !text.trim().is_empty() => out.push((name, text)),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(pkg = %name, err = %e.masked(), "In-process plugin prompt section failed; skipped");
                }
            }
        }
        out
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

    /// One completion by `model` of the declared provider `provider` of
    /// `package`: one call of its provider tool, with no host API grant.
    ///
    /// # Errors
    /// A package that is not running or declares no such provider, a start
    /// check that now refuses, the runtime's failure, or the provider's own
    /// error ([`crate::provider::completion`]).
    pub async fn complete<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        package: &str,
        provider: &str,
        model: &str,
        request: &Request,
    ) -> Result<Completion, ClassifiedError> {
        let hint = format!("plugin:{package}");
        let id = server_id(package);
        let failed = |e: &PluginError| provider::failed(&hint, e);
        // A completion may come before the first sync of this process ran.
        if !lock(&self.entries).contains_key(&id) {
            self.sync_with(svc)
                .await
                .map_err(|e| failed(&PluginError::Load(e.to_string())))?;
        }
        let (runner, spec, revision) = self.connected(&id).map_err(|e| {
            // Why one that should run does not is for the log.
            let entries = lock(&self.entries);
            let problem = entries
                .get(&id)
                .filter(|e| e.spec.enabled)
                .map(|e| e.problem.clone().unwrap_or_default());
            drop(entries);
            failed(&problem.map_or(e, |p| {
                PluginError::Protocol(format!("{id} is not running: {p}"))
            }))
        })?;
        let tool = provider::tool_of(&spec.manifest, provider).ok_or_else(|| {
            failed(&PluginError::Load(format!(
                "{package} declares no provider \"{provider}\""
            )))
        })?;
        self.still_approved(svc, package, &revision)
            .await
            .map_err(|e| failed(&e))?;
        let arguments = provider::arguments(provider, model, request);
        let started = Instant::now();
        let result = match &*runner {
            Runner::Package(launch) => {
                let mut launch = launch.clone();
                // An answer takes longer than the minute a tool call gets.
                if spec.manifest.pointer("/server/requestTimeoutMs").is_none() {
                    launch.timeout = provider::TIMEOUT;
                }
                launch.call_tool(tool, &arguments, None).await
            }
            Runner::Wasm { plugin, grants, .. } => {
                let limits = Limits {
                    timeout: provider::TIMEOUT,
                    ..self.cfg.limits
                };
                plugin
                    .call_tool(tool, &arguments, None, grants, &limits)
                    .await
            }
            Runner::Hooks { .. } => Err(PluginError::Load(format!(
                "{package} is an in-process plugin, which provides no models"
            ))),
        }
        .map_err(|e| failed(&e))?;
        let mut done = provider::completion(&hint, model, &result)?;
        done.latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(done)
    }

    /// The runner of a connected server, its spec and the revision it runs.
    fn connected(&self, id: &str) -> Result<(Arc<Runner>, ServerSpec, String), PluginError> {
        let entries = lock(&self.entries);
        let e = entries
            .get(id)
            .ok_or_else(|| PluginError::Load(format!("No plugin server {id}")))?;
        Ok((e.running(id)?, e.spec.clone(), e.revision.clone()))
    }

    /// Disabled, upgraded or reconfigured since it started (the sync that
    /// write asked for has not run yet, so this runner is stale), or refused
    /// by a start check.
    async fn still_approved<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        package: &str,
        revision: &str,
    ) -> Result<(), PluginError> {
        match svc
            .find_row(package)
            .await
            .map_err(|e| PluginError::Load(format!("Could not check the package: {e}")))?
        {
            Some(row) if row.enabled && row.revision == revision => {}
            Some(row) if !row.enabled => {
                return Err(PluginError::Load(format!("{package} is disabled")));
            }
            _ => {
                return Err(PluginError::Load(format!(
                    "{package} changed since its server started; it runs again after the next sync"
                )));
            }
        }
        match self.run_problem(svc, package).await {
            Some(problem) => Err(PluginError::Load(problem)),
            None => Ok(()),
        }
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
    /// now refuses, or the runtime's failure ([`PluginError::for_caller`]).
    pub async fn call<H: HostState, V: PluginVault>(
        &self,
        svc: &PluginPackages<H, V>,
        id: &str,
        tool: &str,
        arguments: &Value,
        host: Option<Map<String, Value>>,
    ) -> Result<Value, PluginError> {
        let (runner, package, revision) = {
            let entries = lock(&self.entries);
            let e = entries
                .get(id)
                .ok_or_else(|| PluginError::Load(format!("No plugin server {id}")))?;
            let runner = e.running(id)?;
            if !e.tools.iter().any(|t| t.name == tool) {
                return Err(PluginError::Load(format!(
                    "{tool} is not a tool {} declares",
                    e.spec.package
                )));
            }
            (runner, e.spec.package.clone(), e.revision.clone())
        };
        self.still_approved(svc, &package, &revision).await?;
        let meta = host.map(|mut grant| {
            let url = match &*runner {
                Runner::Wasm { grants, .. } => grants.host_api.clone().unwrap_or_default(),
                Runner::Package(_) | Runner::Hooks { .. } => HOST_API_URL.to_owned(),
            };
            grant.insert("url".into(), Value::String(url));
            json!({ PLUGIN_HOST_META_KEY: grant })
        });
        let answer = match &*runner {
            Runner::Package(launch) => launch.call_tool(tool, arguments, meta.as_ref()).await,
            Runner::Wasm { plugin, grants, .. } => {
                plugin
                    .call_tool(tool, arguments, meta.as_ref(), grants, &self.cfg.limits)
                    .await
            }
            // No host API grant: an in-process plugin has no host API calls.
            Runner::Hooks { plugin, .. } => plugin
                .call_tool(tool, arguments, &self.cfg.limits)
                .await
                .map(|answer| {
                    let (is_error, value) = match answer {
                        Ok(v) => (false, v),
                        Err(e) => (true, Value::String(e)),
                    };
                    let text = match value {
                        Value::String(t) => t,
                        other => other.to_string(),
                    };
                    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
                }),
        };
        answer.map_err(|e| e.for_caller(&package))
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

/// The tools an in-process plugin registers itself (`octi.registerTool`):
/// each with a name and a valid effect, or left out.
fn hook_tools(spec: &ServerSpec, offered: &[Value]) -> Vec<PluginTool> {
    offered
        .iter()
        .filter_map(|t| {
            let name = t
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())?;
            let effect = t
                .get("effect")
                .and_then(Value::as_str)
                .filter(|e| matches!(*e, "read" | "write" | "external"))?;
            Some(PluginTool {
                server_id: server_id(&spec.package),
                package: spec.package.clone(),
                name: name.to_owned(),
                effect: effect.to_owned(),
                description: t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                input_schema: t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object" })),
            })
        })
        .collect()
}

fn hook_failed(package: &str, hook: &str, e: PluginError) -> PluginError {
    let e = e.for_caller(package);
    PluginError::Crashed(format!("in-process plugin {package} failed in {hook}: {e}"))
}

/// Set `key` last in `env`, dropping any earlier value of it.
fn set_last(env: &mut Vec<(String, String)>, key: &str, value: String) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_owned(), value));
}

/// The copy of a package its server runs from: its files (never the
/// signature file, links or special files) copied to `root/<hash>` and
/// checked against the approved `hash`. A change to the live directory then
/// cannot change what runs; the start check refuses it at the next call.
/// Other copies are removed, but `keep` (the copy the current runner runs
/// from), so a call in flight across an upgrade keeps its files.
fn snapshot(
    src: &Path,
    root: &Path,
    name: &str,
    version: &str,
    hash: &str,
    keep: Option<&Path>,
) -> Result<PathBuf, String> {
    let dest = root.join(hash.trim_start_matches("sha256:"));
    let hashed = |dir: &Path| hash_package_content(dir, name, version, false).ok();
    if dest.is_dir() && hashed(&dest).as_deref() == Some(hash) {
        return Ok(dest);
    }
    let io = |e: std::io::Error| format!("Could not copy the package to run it: {e}");
    std::fs::create_dir_all(root).map_err(io)?;
    let tmp = tempfile::Builder::new()
        .prefix(".copy-")
        .tempdir_in(root)
        .map_err(io)?;
    copy_files(src, tmp.path()).map_err(io)?;
    if hashed(tmp.path()).as_deref() != Some(hash) {
        return Err(CONTENT_MISMATCH_PROBLEM.to_owned());
    }
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(io)?;
    }
    std::fs::rename(tmp.keep(), &dest).map_err(io)?;
    // Copies of earlier content are not run any more, but the one in use.
    // ponytail: only the previous copy is kept; a call outliving two upgrades loses its files, refcount the copies if that shows up.
    if let Ok(read) = std::fs::read_dir(root) {
        for item in read.flatten() {
            let path = item.path();
            if path != dest && Some(path.as_path()) != keep {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
    Ok(dest)
}

/// Copy the regular files and directories under `src` (links and special
/// files are refused, as install refuses them).
fn copy_files(src: &Path, dst: &Path) -> std::io::Result<()> {
    for item in std::fs::read_dir(src)? {
        let item = item?;
        let kind = std::fs::symlink_metadata(item.path())?.file_type();
        let to = dst.join(item.file_name());
        if kind.is_dir() {
            std::fs::create_dir(&to)?;
            copy_files(&item.path(), &to)?;
        } else if kind.is_file() {
            if src.join(SIGNATURE_FILE) != item.path() {
                std::fs::copy(item.path(), &to)?;
            }
        } else {
            return Err(std::io::Error::other(format!(
                "{} is not a regular file",
                item.path().display()
            )));
        }
    }
    Ok(())
}

/// Drop the copies of packages no longer installed.
fn prune_snapshots(root: &Path, rows: &[crate::service::PackageRow]) {
    let Ok(read) = std::fs::read_dir(root) else {
        return;
    };
    for item in read.flatten() {
        let name = item.file_name();
        if !rows.iter().any(|r| name.to_str() == Some(r.name.as_str())) {
            let _ = std::fs::remove_dir_all(item.path());
        }
    }
}

/// The host a [`PluginPackages`] runs with once the registry runs its
/// packages: connected and problem state, bound contributions and the sync
/// signal come from `servers`; the marketplace's trust (signing keys,
/// revocations) and the contributions' last runs from `trust`, the
/// marketplace state the host already keeps. Without `trust` a marketplace
/// package would be checked against no publisher at all.
pub struct RegistryHost<T> {
    pub servers: Arc<PluginServers>,
    pub trust: T,
}

impl<T: HostState> HostState for RegistryHost<T> {
    fn server_problem(&self, name: &str) -> Option<String> {
        lock(&self.servers.entries)
            .get(&server_id(name))
            .and_then(|e| e.problem.clone())
    }

    fn connected(&self, name: &str) -> bool {
        lock(&self.servers.entries)
            .get(&server_id(name))
            .is_some_and(|e| e.connected)
    }

    fn contribution_binding(&self, name: &str) -> Option<(Vec<String>, Vec<String>)> {
        self.servers.contributions.binding(name)
    }

    fn last_runs(&self, name: &str) -> Map<String, Value> {
        self.trust.last_runs(name)
    }

    fn bound_prompt_chars(&self, name: &str) -> Option<usize> {
        self.servers.contributions.bound_prompt_chars(name)
    }

    fn package_revocation(
        &self,
        name: &str,
        version: &str,
    ) -> impl Future<Output = Res<Option<Revocation>>> + Send {
        self.trust.package_revocation(name, version)
    }

    fn key_revocation(&self, key_id: &str) -> impl Future<Output = Res<Option<Revocation>>> + Send {
        self.trust.key_revocation(key_id)
    }

    fn revoked_key_ids(&self) -> impl Future<Output = Res<Vec<String>>> + Send {
        self.trust.revoked_key_ids()
    }

    fn marketplace_publishers(&self) -> impl Future<Output = Res<Vec<TrustedPublisher>>> + Send {
        self.trust.marketplace_publishers()
    }

    async fn sync(&self) {
        lock(&self.servers.checked).clear();
        self.servers.changed.notify_one();
        self.trust.sync().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octipus_tools::egress_proxy::PLUGIN_HOST_ALIAS;

    #[test]
    fn a_new_copy_keeps_the_one_in_use_and_drops_older_ones() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let copy = |text: &str, keep: Option<&Path>| {
            std::fs::write(src.path().join("server.js"), text).unwrap();
            let hash = hash_package_content(src.path(), "p", "1.0.0", false).unwrap();
            snapshot(src.path(), root.path(), "p", "1.0.0", &hash, keep).unwrap()
        };
        let first = copy("one", None);
        // An upgrade while a call runs from `first`: both copies exist.
        let second = copy("two", Some(&first));
        assert_ne!(first, second);
        assert!(first.join("server.js").is_file() && second.join("server.js").is_file());
        // The next one keeps only the copy then in use.
        let third = copy("three", Some(&second));
        assert!(!first.exists());
        assert!(second.is_dir() && third.is_dir());
        assert_eq!(
            std::fs::read_to_string(third.join("server.js")).unwrap(),
            "three"
        );
    }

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
