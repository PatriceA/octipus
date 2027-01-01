//! The HTTP front of the Rust backend (strangler gateway,
//! docs/plans/rust-port-plan.md section 3).
//!
//! The front owns the public port. A request goes to exactly one place:
//!
//! | Route kind | Paths | Served by |
//! | --- | --- | --- |
//! | `native` | `GET /health`, `GET /metrics`, the route groups of [`native_route_table`] | Rust |
//! | `static` | `GET`/`HEAD` outside [`BACKEND_PREFIXES`] with a file in `WEB_DIST_DIR` (or SPA route) | Rust, `web/dist` |
//! | `proxied` | everything else, including every WebSocket upgrade | Node backend |
//!
//! A contract route group moves from `proxied` to `native` by adding its
//! routes to the native route table. Native `/api` routes run behind
//! [`pipeline`], which reproduces Node's authentication, workspace scoping,
//! guards, rate limits, error shapes and audit shadow; without a database
//! (`DATABASE_URL` unset) they are proxied like everything else.

mod agent_host;
mod anonymize;
mod approvals;
pub mod boot_workers;
mod chat_media;
mod cli_host;
pub mod collab_host;
pub mod companion_dispatch;
mod companion_repo;
mod companion_supervisor;
mod connection_changes;
mod context_turns;
pub mod cron;
pub mod data_host;
mod document_export;
mod federation;
pub mod first_account;
pub mod gateway;
mod host_schema;
mod hosted_relay;
#[cfg(test)]
mod hostile;
mod html_tree;
mod install_host;
pub(crate) mod learning;
mod limit_wait;
pub mod listen_tick;
mod mcp_oauth;
pub(crate) mod meta_tools;
mod monitor_delivery;
mod monitor_events;
mod monitor_probe;
mod monitor_sample;
mod monitors;
mod native;
mod note_embed;
pub mod notes_tool;
pub mod oauth;
pub mod pipeline;
mod pipeline_tools;
mod plugin_git;
mod plugin_models;
mod plugin_runtime;
pub mod plugin_ticks;
pub mod policy;
mod project_folder;
mod protection_policy;
pub mod reminders;
mod reply_push;
pub mod repo_graph;
mod root_tools;
mod routes;
#[cfg(test)]
mod run_protection_tests;
/// Node's saved answers, for the tests in this crate.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;
pub mod schedule_actions;
pub mod schedule_fire;
mod schedule_guard;
mod schedule_watch;
mod secret_refs;
mod secret_requests;
mod selected_skills;
mod self_changes;
pub mod session_settle;
mod settings_registry;
mod skill_script;
mod skill_tools;
mod space_bridge;
mod swarm_ext;
mod swarm_host;
mod web_push;
pub use octipus_models::ssrf;
pub mod task_queue;
pub mod task_wakeups;
pub mod telemetry;
mod trace_store;
#[doc(hidden)]
pub mod turn_tools;
pub use routes::evaluations::reports::runs::cli::main as eval_cli;
pub use routes::logs::LogSink;
/// The pipeline walker's environment autonomy, for its production effects.
pub use routes::sessions::pipeline_autonomy;
pub use routes::tasks::tool::Tasks;
mod web;
mod workspace_models;
mod workspace_project;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use octipus_core::Secret;
use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder};
use sqlx::PgPool;

/// Path prefixes that always belong to the Node backend, even when `web/dist`
/// has a file of the same name. Matched on whole path segments (`/a` matches
/// `/a` and `/a/x`, not `/assets`). Together they cover every path of
/// `contract/openapi.json` and the WebSocket endpoints (`/gateway`,
/// `/federation`, `/ws/*`).
pub const BACKEND_PREFIXES: &[&str] = &[
    "/api",
    "/v1",
    "/a",
    "/__artifacts__",
    "/octipus-artifact-client.js",
    "/gateway",
    "/federation",
    "/ws",
];

/// Whether `path` lies under one of [`BACKEND_PREFIXES`].
#[must_use]
pub fn is_backend_path(path: &str) -> bool {
    BACKEND_PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Who answered a request; the `route_kind` metric label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteKind {
    Native,
    Proxied,
    Static,
}

impl RouteKind {
    fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Proxied => "proxied",
            Self::Static => "static",
        }
    }
}

/// Errors building the front.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("cannot register metrics: {0}")]
    Metrics(#[from] prometheus::Error),
}

/// Prometheus metrics of the front.
pub struct Metrics {
    registry: Registry,
    requests: IntCounterVec,
    duration: HistogramVec,
    /// Node's `PROCESS_START`, for `octipus_process_uptime_seconds`.
    started: std::time::Instant,
}

impl Metrics {
    /// # Errors
    /// Only if a metric definition is invalid or registered twice.
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let requests = IntCounterVec::new(
            Opts::new(
                "http_requests_total",
                "HTTP requests handled by the Rust front",
            ),
            &["route_kind", "status"],
        )?;
        let duration = HistogramVec::new(
            HistogramOpts::new(
                "http_request_duration_seconds",
                "Time to produce the response head",
            ),
            &["route_kind"],
        )?;
        registry.register(Box::new(requests.clone()))?;
        registry.register(Box::new(duration.clone()))?;
        Ok(Self {
            registry,
            requests,
            duration,
            started: std::time::Instant::now(),
        })
    }

    fn render(&self) -> Result<String, prometheus::Error> {
        TextEncoder::new().encode_to_string(&self.registry.gather())
    }
}

/// Shared state of all handlers.
pub struct AppState {
    metrics: Metrics,
    metrics_token: Option<Secret>,
    web_dist: Option<PathBuf>,
    native: Option<pipeline::Native>,
    /// The process environment, read where no [`pipeline::Native`] carries it.
    env: octipus_core::config::Env,
    /// The cutover route groups this front serves
    /// ([`gateway::CUTOVER_GROUPS`] unless a test narrows them).
    dark_groups: Vec<String>,
    /// The socket layer, built by [`router`] when a dark group needs it.
    gateway: std::sync::OnceLock<Arc<gateway::Gateway>>,
    /// The gateway's c2s handler, installed with the gateway.
    dispatcher: std::sync::OnceLock<Arc<gateway::handlers::Dispatcher>>,
    /// Shared outbound peer links for REST and gateway requests.
    federation_visitor: std::sync::OnceLock<Arc<federation::Visitor>>,
    federation_host: Arc<federation::host_links::HostLinks>,
    /// The agent runtime of the dark `chat` and `agents` groups.
    agents: std::sync::OnceLock<Arc<agent_host::AgentHost>>,
    approvals: approvals::Manager,
    codex_logins: routes::models::codex_login::Logins,
    bridge: Arc<gateway::BrowserBridge>,
    /// The same extension connection as the `browser-ext` and `visual` tools
    /// see it ([`gateway`] mirrors the socket's frames into it).
    tool_bridge: Arc<octipus_tools::browser_ext::BrowserBridge>,
    /// The embedded cluster's scratch database, where `csv_query` runs
    /// (never the application database).
    scratch_dsn: Option<Secret>,
    /// The plugin package runtime, built on first use ([`plugin_runtime`]).
    plugin_runtime: tokio::sync::OnceCell<Arc<plugin_runtime::PluginRuntime>>,
    /// Where pull requests are asked about.
    github: session_settle::GitHub,
}

impl AppState {
    /// `web_dist` is the built web app, served for non-backend `GET`/`HEAD`
    /// when set.
    ///
    /// # Errors
    /// If metrics cannot be registered.
    pub fn new(metrics_token: Option<Secret>, web_dist: Option<PathBuf>) -> Result<Self, ApiError> {
        Ok(Self {
            metrics: Metrics::new()?,
            metrics_token,
            web_dist,
            native: None,
            env: octipus_core::config::Env::new(),
            dark_groups: gateway::CUTOVER_GROUPS
                .iter()
                .map(|g| (*g).to_owned())
                .collect(),
            gateway: std::sync::OnceLock::new(),
            dispatcher: std::sync::OnceLock::new(),
            federation_visitor: std::sync::OnceLock::new(),
            federation_host: Arc::default(),
            agents: std::sync::OnceLock::new(),
            approvals: approvals::Manager::default(),
            codex_logins: routes::models::codex_login::Logins::default(),
            bridge: Arc::default(),
            tool_bridge: Arc::default(),
            scratch_dsn: None,
            plugin_runtime: tokio::sync::OnceCell::new(),
            github: session_settle::GitHub::default(),
        })
    }

    /// Where pull requests are asked about (a test's own server).
    #[must_use]
    pub fn with_github(mut self, github: session_settle::GitHub) -> Self {
        self.github = github;
        self
    }

    /// The scratch database `csv_query` runs its SQL on (the embedded
    /// cluster's, see `octipus` `embedded.rs`).
    #[must_use]
    pub fn with_scratch_dsn(mut self, dsn: Secret) -> Self {
        self.scratch_dsn = Some(dsn);
        self
    }

    pub(crate) fn scratch_dsn(&self) -> Option<&Secret> {
        self.scratch_dsn.as_ref()
    }

    /// Serve only these of the cutover groups (tests of one group); the rest
    /// go to Node.
    #[must_use]
    pub fn with_dark_groups(mut self, groups: Vec<String>) -> Self {
        self.dark_groups = groups;
        self
    }

    /// Serve the dark socket routes through this gateway instead of one
    /// over the database.
    #[must_use]
    pub fn with_gateway(self, gateway: Arc<gateway::Gateway>) -> Self {
        let _ = self.gateway.set(gateway);
        self
    }

    /// The socket layer, once [`router`] built it.
    #[must_use]
    pub fn gateway(&self) -> Option<&Arc<gateway::Gateway>> {
        self.gateway.get()
    }

    /// The agents of this process, once the agent host runs.
    #[must_use]
    pub fn agent_manager(&self) -> Option<&octipus_agent::agent_manager::AgentManager> {
        Some(&self.agents.get()?.service.runner.manager)
    }

    /// The gateway's c2s handler, once [`router`] built the gateway over the
    /// database (install the agent service on it for the chat frames).
    #[must_use]
    pub fn gateway_handler(&self) -> Option<&Arc<gateway::handlers::Dispatcher>> {
        self.dispatcher.get()
    }

    /// The permission manager every question of this process goes through:
    /// the gateway's, or the agent host's own without a gateway.
    pub(crate) fn permission_manager(
        &self,
    ) -> Option<Arc<octipus_agent::permissions::PermissionManager>> {
        self.dispatcher
            .get()
            .map(|d| Arc::clone(d.permissions()))
            .or_else(|| self.agents.get().map(|a| Arc::clone(&a.permissions)))
    }

    /// Forget the agents that ended more than `max_age` ago; their history is
    /// in the database. The agent host asks for it every few minutes. Answers
    /// how many loops of agents started by themselves it still holds.
    #[doc(hidden)]
    pub fn forget_finished_agents(&self, max_age: chrono::TimeDelta) -> usize {
        self.agents.get().map_or(0, |a| a.forget_finished(max_age))
    }

    pub(crate) fn federation_visitor(self: &Arc<Self>) -> &Arc<federation::Visitor> {
        self.federation_visitor
            .get_or_init(|| federation::Visitor::new(Arc::downgrade(self)))
    }

    /// The browser extension connection as the tools drive it.
    #[must_use]
    pub fn tool_bridge(&self) -> &Arc<octipus_tools::browser_ext::BrowserBridge> {
        &self.tool_bridge
    }

    /// The browser extension bridge of `/ws/browser-bridge`.
    #[must_use]
    pub fn browser_bridge(&self) -> &Arc<gateway::BrowserBridge> {
        &self.bridge
    }

    fn is_dark(&self, group: &str) -> bool {
        self.dark_groups.iter().any(|g| g == group)
    }

    /// Serve the native `/api` route groups from this database; without it
    /// they are proxied to Node.
    #[must_use]
    pub fn with_native(mut self, native: pipeline::Native) -> Self {
        self.native = Some(native);
        self
    }

    /// The process environment (`CORS_ORIGINS`, `PUBLIC_URL`, ...) for a
    /// front without a database.
    #[must_use]
    pub fn with_env(mut self, env: octipus_core::config::Env) -> Self {
        self.env = env;
        self
    }

    pub(crate) fn env(&self) -> &octipus_core::config::Env {
        &self.env
    }

    /// The database of native routes (only reached behind the pipeline,
    /// which proxies when there is none).
    pub(crate) fn db(&self) -> Result<&PgPool, pipeline::Failure> {
        self.native
            .as_ref()
            .map(|n| &n.db)
            .ok_or_else(|| pipeline::Failure::internal("native route without a database"))
    }
}

/// A route Rust answers itself instead of proxying to Node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeRoute {
    pub method: &'static str,
    /// Axum path syntax, which equals the `contract/openapi.json` template (`/api/x/{id}`).
    pub path: &'static str,
    /// Route group = `contract/openapi.json` tag of the operation (or a
    /// `<tag>:<path>` sub-group of it); `None` for front-only
    /// endpoints outside `contract/openapi.json` (`/health`, `/metrics`).
    pub group: Option<&'static str>,
}

/// Cutover routes (c9764a53) that carry their method and group, served while
/// their group is one of the front's cutover groups.
// One entry per route, like [`native_routes`].
#[allow(clippy::too_many_lines)]
fn dark_routes() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("tasks"),
    };
    let in_group = |method, path, group| NativeRoute {
        method,
        path,
        group: Some(group),
    };
    vec![
        // Space-scoped note writes go through the native live document hub.
        (
            in_group("POST", "/api/notes/{id}/merge", "notes"),
            post(routes::notes_space::handlers::merge),
        ),
        (
            in_group(
                "POST",
                "/api/notes/{id}/revisions/{revisionId}/restore",
                "notes",
            ),
            post(routes::notes_space::handlers::restore),
        ),
        (
            in_group("POST", "/api/notes/proposals/{proposalId}/accept", "notes"),
            post(routes::notes_space::handlers::accept),
        ),
        (
            in_group("POST", "/api/notes/proposals/{proposalId}/reject", "notes"),
            post(routes::notes_space::handlers::reject),
        ),
        (
            in_group("POST", "/api/skills/reload-mounted", "skills"),
            post(routes::skills::reload_mounted),
        ),
        (
            in_group("POST", "/api/skills/reload-mounted/", "skills"),
            post(routes::skills::reload_mounted),
        ),
        (
            route("POST", "/api/tasks/lists"),
            post(routes::tasks::create_list),
        ),
        (
            route("PATCH", "/api/tasks/lists"),
            patch(routes::tasks::rename_list),
        ),
        (
            route("DELETE", "/api/tasks/lists"),
            delete(routes::tasks::delete_list),
        ),
        (
            route("POST", "/api/tasks/lists/move"),
            post(routes::tasks::move_to_list),
        ),
        (
            route("DELETE", "/api/tasks/{id}"),
            delete(routes::tasks::delete),
        ),
        (
            route("POST", "/api/tasks/{id}/checkout"),
            post(routes::tasks::checkout),
        ),
        (
            route("POST", "/api/tasks/{id}/release"),
            post(routes::tasks::release),
        ),
        (
            route("POST", "/api/tasks/{id}/comments"),
            post(routes::tasks::comment),
        ),
        (route("POST", "/api/tasks"), post(routes::tasks::create)),
        // SCIM provisioning: deactivation closes the user's sockets on the
        // Rust gateway and stops their agents here (`setUserActive`).
        // Admin user management: `isActive` runs the user lifecycle, an
        // `isAdmin` change reconnects the user's gateway sockets.
        (
            in_group("GET", "/api/admin/users", "admin"),
            get(routes::admin_users::list),
        ),
        (
            in_group("POST", "/api/admin/users", "admin"),
            post(routes::admin_users::create),
        ),
        (
            in_group("PATCH", "/api/admin/users/{id}", "admin"),
            patch(routes::admin_users::update),
        ),
        // The rest of admin.ts (ac4f80c9): no gateway effects.
        (
            in_group("GET", "/api/admin/quotas", "admin"),
            get(routes::admin_rest::quotas),
        ),
        (
            in_group("GET", "/api/admin/quotas/{userId}", "admin"),
            get(routes::admin_rest::quota),
        ),
        (
            in_group("PATCH", "/api/admin/quotas/{userId}", "admin"),
            patch(routes::admin_rest::set_quota),
        ),
        (
            in_group("DELETE", "/api/admin/quotas/{userId}", "admin"),
            delete(routes::admin_rest::clear_quota),
        ),
        (
            in_group("GET", "/api/admin/spend-budgets", "admin"),
            get(routes::admin_rest::budgets),
        ),
        (
            in_group("PUT", "/api/admin/spend-budgets", "admin"),
            put(routes::admin_rest::set_budget),
        ),
        (
            in_group("DELETE", "/api/admin/spend-budgets/{id}", "admin"),
            delete(routes::admin_rest::delete_budget),
        ),
        (
            in_group("POST", "/api/admin/spend-budgets/{id}/resume", "admin"),
            post(routes::admin_rest::resume_budget),
        ),
        (
            in_group("GET", "/api/admin/users/{id}/workspaces", "admin"),
            get(routes::admin_rest::user_workspaces),
        ),
        (
            in_group("GET", "/api/admin/group-channels", "admin"),
            get(routes::admin_rest::group_channels),
        ),
        (
            in_group("PATCH", "/api/admin/group-channels/{id}", "admin"),
            patch(routes::admin_rest::set_group_channel),
        ),
        (
            in_group("DELETE", "/api/admin/group-channels/{id}", "admin"),
            delete(routes::admin_rest::delete_group_channel),
        ),
        (
            in_group("GET", "/api/admin/notification-destinations", "admin"),
            get(routes::admin_rest::destinations),
        ),
        (
            in_group("POST", "/api/admin/notification-destinations", "admin"),
            post(routes::admin_rest::add_destination),
        ),
        (
            in_group(
                "DELETE",
                "/api/admin/notification-destinations/{id}",
                "admin",
            ),
            delete(routes::admin_rest::remove_destination),
        ),
        (
            in_group("GET", "/api/admin/impersonate", "admin"),
            get(routes::admin_rest::impersonations),
        ),
        (
            in_group("POST", "/api/admin/impersonate/stop", "admin"),
            post(routes::admin_rest::stop_impersonation),
        ),
        (
            in_group("POST", "/api/admin/impersonate/{userId}", "admin"),
            post(routes::admin_rest::impersonate),
        ),
        // admin-approvals.ts: answers go through this process's permission
        // manager, which wakes the agents running here (4f-4b).
        (
            in_group("GET", "/api/admin/permission-requests", "admin"),
            get(routes::permission_requests::admin_pending),
        ),
        (
            in_group(
                "POST",
                "/api/admin/permission-requests/{id}/resolve",
                "admin",
            ),
            post(routes::permission_requests::admin_resolve),
        ),
        (
            in_group("GET", "/api/admin/approvals", "admin"),
            get(routes::permission_requests::approvals),
        ),
        (
            in_group("POST", "/api/admin/approvals/{id}/resolve", "admin"),
            post(routes::permission_requests::approval_resolve),
        ),
        // `orgAdminRoutes` (orgs.ts): no process state in Node (4f-4b).
        (
            in_group("GET", "/api/admin/orgs", "admin"),
            get(routes::admin_orgs::list),
        ),
        (
            in_group("POST", "/api/admin/orgs", "admin"),
            post(routes::admin_orgs::create),
        ),
        (
            in_group("GET", "/api/admin/orgs/{id}/members", "admin"),
            get(routes::admin_orgs::members),
        ),
        (
            in_group("POST", "/api/admin/orgs/{id}/members", "admin"),
            post(routes::admin_orgs::add_member),
        ),
        (
            in_group("DELETE", "/api/admin/orgs/{id}/members/{userId}", "admin"),
            delete(routes::admin_orgs::remove_member),
        ),
        (
            in_group("POST", "/api/admin/orgs/{id}/models", "admin"),
            post(routes::admin_orgs::add_model),
        ),
        (
            in_group("DELETE", "/api/admin/orgs/{id}/models/{modelId}", "admin"),
            delete(routes::admin_orgs::remove_model),
        ),
        (
            in_group("POST", "/api/admin/orgs/{id}/skills", "admin"),
            post(routes::admin_orgs::add_skill),
        ),
        (
            in_group("DELETE", "/api/admin/orgs/{id}/skills/{skillId}", "admin"),
            delete(routes::admin_orgs::remove_skill),
        ),
        (
            in_group("GET", "/api/admin/orgs/{id}/sso", "admin"),
            get(routes::admin_orgs::sso),
        ),
        (
            in_group("PATCH", "/api/admin/orgs/{id}/sso", "admin"),
            patch(routes::admin_orgs::set_sso),
        ),
        (
            in_group("GET", "/api/admin/orgs/{id}/usage", "admin"),
            get(routes::admin_orgs::usage),
        ),
        (
            in_group("GET", "/api/saml/{orgSlug}/metadata", "saml"),
            get(routes::saml_rest::metadata),
        ),
        (
            in_group("GET", "/api/saml/{orgSlug}/login", "saml"),
            get(routes::saml_rest::login),
        ),
        (
            in_group("POST", "/api/saml/{orgSlug}/acs", "saml"),
            post(routes::saml_rest::acs),
        ),
        (
            in_group("GET", "/api/scim/v2/Users", "scim"),
            get(routes::scim::list_users),
        ),
        (
            in_group("POST", "/api/scim/v2/Users", "scim"),
            post(routes::scim::create_user),
        ),
        (
            in_group("GET", "/api/scim/v2/Users/{id}", "scim"),
            get(routes::scim::get_user),
        ),
        (
            in_group("PATCH", "/api/scim/v2/Users/{id}", "scim"),
            patch(routes::scim::patch_user),
        ),
        (
            in_group("DELETE", "/api/scim/v2/Users/{id}", "scim"),
            delete(routes::scim::delete_user),
        ),
        (
            in_group("GET", "/api/scim/v2/Groups", "scim"),
            get(routes::scim::list_groups),
        ),
        (
            route("PATCH", "/api/tasks/{id}"),
            patch(routes::tasks::update),
        ),
        (
            route("POST", "/api/tasks/{id}/notes"),
            post(routes::tasks::link_note),
        ),
        (
            route("DELETE", "/api/tasks/{id}/notes/{noteId}"),
            delete(routes::tasks::unlink_note),
        ),
        (
            route("GET", "/api/tasks/role-agents"),
            get(routes::tasks::list_role_agents),
        ),
        (
            route("PUT", "/api/tasks/role-agents"),
            put(routes::tasks::role_agents),
        ),
    ]
}

/// The native route table: the single source of [`router`]'s native routes and
/// of `native-routes.json`.
// One entry per route: the table grows with every native group.
#[allow(clippy::too_many_lines)]
fn native_routes() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path, group| NativeRoute {
        method,
        path,
        group,
    };
    let notifications = Some("notifications");
    let settings = Some("settings");
    let persona = Some("persona");
    let notes = Some("notes");
    let tasks = Some("tasks");
    let recurring = Some("recurring-tasks");
    let skills = Some("skills");
    let knowledge = Some("knowledge");
    // One operation of the 41-operation `admin` tag (coverage sub-group).
    let audit = Some("admin:/api/admin/audit");
    let vault = Some("vault");
    // One operation of the `tools` tag, and only for the filesystem and shell groups.
    let tools = Some("tools:/api/tools/{toolId}/tools/{toolName}/execute");
    let memory = Some("memory");
    let runs = Some("runs");
    let trajectories = Some("trajectories");
    let orgs = Some("orgs");
    let workspaces = Some("workspaces");
    let sessions = Some("sessions");
    let workspace = Some("workspace");
    let companion = Some("companion");
    let verification = Some("verification");
    let devices = Some("devices");
    let permissions = Some("permissions");
    let auth = Some("auth");
    let calendar = Some("calendar");
    let guest = Some("guest-links");
    let spend_budgets = Some("spend-budgets");
    let protection = Some("protection");
    let graph = Some("graph");
    let artifact_client = Some("octipus-artifact-client.js");
    let context_hooks = Some("context-hooks");
    let evaluations = Some("evaluations");
    let cases = Some("cases");
    let contacts = Some("contacts");
    let records = Some("records");
    let plugins = Some("plugins");
    // The health ops served here (coverage sub-groups); `/detailed` and
    // `/models` wait on the provider health checker.
    let health = |path: &'static str| match path {
        "/api/health" => Some("health:/api/health"),
        "/api/health/live" => Some("health:/api/health/live"),
        "/api/health/ready" => Some("health:/api/health/ready"),
        "/api/health/database" => Some("health:/api/health/database"),
        "/api/health/storage" => Some("health:/api/health/storage"),
        "/api/health/time" => Some("health:/api/health/time"),
        "/api/health/browser-bridge" => Some("health:/api/health/browser-bridge"),
        "/api/health/channels" => Some("health:/api/health/channels"),
        _ => Some("health:/api/health/features"),
    };
    vec![
        (route("GET", "/health", None), get(native::health)),
        (
            route("GET", "/api/health", health("/api/health")),
            get(routes::health::basic),
        ),
        // Elysia's `/health` prefix with route `/` also answers the trailing slash.
        (
            route("GET", "/api/health/", health("/api/health")),
            get(routes::health::basic),
        ),
        (
            route("GET", "/api/health/live", health("/api/health/live")),
            get(routes::health::live),
        ),
        (
            route("GET", "/api/health/ready", health("/api/health/ready")),
            get(routes::health::ready),
        ),
        (
            route(
                "GET",
                "/api/health/database",
                health("/api/health/database"),
            ),
            get(routes::health::database),
        ),
        (
            route("GET", "/api/health/storage", health("/api/health/storage")),
            get(routes::health::storage),
        ),
        (
            route("GET", "/api/health/time", health("/api/health/time")),
            get(routes::health::time),
        ),
        (
            route(
                "GET",
                "/api/health/browser-bridge",
                health("/api/health/browser-bridge"),
            ),
            get(routes::health::browser_bridge),
        ),
        (
            route(
                "GET",
                "/api/health/features",
                health("/api/health/features"),
            ),
            get(routes::health::features),
        ),
        (
            route(
                "GET",
                "/api/health/channels",
                health("/api/health/channels"),
            ),
            get(routes::health::channels),
        ),
        (
            route(
                "GET",
                "/api/health/channels/",
                health("/api/health/channels"),
            ),
            get(routes::health::channels),
        ),
        (route("GET", "/metrics", None), get(native::metrics)),
        // Node's `/api/metrics` (and Elysia's trailing slash): the same token
        // gate on the app's `METRICS_TOKEN`; the exposition is this process's
        // registry, not prom-client's.
        (
            route("GET", "/api/metrics", Some("metrics")),
            get(native::api_metrics),
        ),
        (
            route("GET", "/api/metrics/", Some("metrics")),
            get(native::api_metrics),
        ),
        (
            route("GET", "/api/notifications", notifications),
            get(routes::notifications::list),
        ),
        (route("GET", "/api/me/orgs", orgs), get(routes::orgs::list)),
        (route("GET", "/api/graph", graph), get(routes::graph::graph)),
        (
            route("GET", "/api/graph/canvas", graph),
            get(routes::graph::canvas),
        ),
        (
            route("GET", "/api/context-hooks", context_hooks),
            get(routes::context_hooks::list),
        ),
        (
            route("POST", "/api/context-hooks", context_hooks),
            post(routes::context_hooks::create),
        ),
        (
            route("PATCH", "/api/context-hooks/{id}", context_hooks),
            patch(routes::context_hooks::update),
        ),
        (
            route("DELETE", "/api/context-hooks/{id}", context_hooks),
            delete(routes::context_hooks::delete),
        ),
        (
            route("GET", "/api/context-hooks/stats", context_hooks),
            get(routes::context_hooks::statistics::get),
        ),
        (
            route("POST", "/api/context-hooks/eval", context_hooks),
            post(routes::context_hooks::evaluation::evaluate),
        ),
        (
            route("POST", "/api/context-hooks/eval/sweep", context_hooks),
            post(routes::context_hooks::evaluation::sweep),
        ),
        (
            route("GET", "/api/evaluations/conformance/runs", evaluations),
            get(routes::evaluations::conformance_runs),
        ),
        (
            route("GET", "/api/evaluations/conformance/runs/{id}", evaluations),
            get(routes::evaluations::conformance_run),
        ),
        (
            route("GET", "/api/evaluations/eval/datasets", evaluations),
            get(routes::evaluations::datasets),
        ),
        (
            route("GET", "/api/evaluations/eval/evaluators", evaluations),
            get(routes::evaluations::evaluators),
        ),
        (
            route("GET", "/api/evaluations/eval/runs", evaluations),
            get(routes::evaluations::eval_runs),
        ),
        (
            route("GET", "/api/evaluations/eval/runs/{id}", evaluations),
            get(routes::evaluations::eval_run),
        ),
        (
            route("GET", "/api/evaluations/eval/summary", evaluations),
            get(routes::evaluations::summary),
        ),
        (
            route("GET", "/api/plugins", plugins),
            get(routes::plugins::list),
        ),
        (
            route("GET", "/api/plugins/{name}", plugins),
            get(routes::plugins::get),
        ),
        (
            route("POST", "/api/plugins/{name}/reload", plugins),
            post(routes::plugins::reload),
        ),
        (route("GET", "/api/cases", cases), get(routes::cases::list)),
        (
            route("POST", "/api/cases", cases),
            post(routes::cases::create),
        ),
        (
            route("GET", "/api/cases/linked", cases),
            get(routes::cases::linked),
        ),
        (
            route("GET", "/api/cases/{id}", cases),
            get(routes::cases::get),
        ),
        (
            route("PATCH", "/api/cases/{id}", cases),
            patch(routes::cases::update),
        ),
        (
            route("DELETE", "/api/cases/{id}", cases),
            delete(routes::cases::delete),
        ),
        (
            route("POST", "/api/cases/{id}/links", cases),
            post(routes::cases::link),
        ),
        (
            route("DELETE", "/api/cases/{id}/links/{linkId}", cases),
            delete(routes::cases::unlink),
        ),
        (
            route("GET", "/api/contacts", contacts),
            get(routes::contacts::list),
        ),
        (
            route("POST", "/api/contacts", contacts),
            post(routes::contacts::create),
        ),
        (
            route("GET", "/api/contacts/{id}", contacts),
            get(routes::contacts::get),
        ),
        (
            route("PATCH", "/api/contacts/{id}", contacts),
            patch(routes::contacts::update),
        ),
        (
            route("DELETE", "/api/contacts/{id}", contacts),
            delete(routes::contacts::delete),
        ),
        (
            route("POST", "/api/cases/{id}/follow-ups", cases),
            post(routes::cases::follow_up),
        ),
        (
            route("GET", "/api/forms/{token}", records),
            get(routes::records::public_form),
        ),
        (
            route("POST", "/api/forms/{token}", records),
            post(routes::records::submit_form),
        ),
        (
            route("GET", "/api/record-types", records),
            get(routes::records::list_types),
        ),
        (
            route("POST", "/api/record-types", records),
            post(routes::records::create_type),
        ),
        (
            route("GET", "/api/record-types/{id}", records),
            get(routes::records::get_type),
        ),
        (
            route("PATCH", "/api/record-types/{id}", records),
            patch(routes::records::update_type),
        ),
        (
            route("DELETE", "/api/record-types/{id}", records),
            delete(routes::records::delete_type),
        ),
        (
            route("GET", "/api/record-types/{id}/form-links", records),
            get(routes::records::list_links),
        ),
        (
            route("POST", "/api/record-types/{id}/form-links", records),
            post(routes::records::create_link),
        ),
        (
            route(
                "DELETE",
                "/api/record-types/{id}/form-links/{linkId}",
                records,
            ),
            delete(routes::records::revoke_link),
        ),
        (
            route("GET", "/api/records", records),
            get(routes::records::list_records),
        ),
        (
            route("POST", "/api/records", records),
            post(routes::records::create_record),
        ),
        (
            route("GET", "/api/records/{id}", records),
            get(routes::records::get_record),
        ),
        (
            route("PATCH", "/api/records/{id}", records),
            patch(routes::records::update_record),
        ),
        (
            route("DELETE", "/api/records/{id}", records),
            delete(routes::records::delete_record),
        ),
        (
            route("GET", "/octipus-artifact-client.js", artifact_client),
            get(routes::artifact_client::sdk),
        ),
        (
            route("GET", "/api/verification/{sessionId}", verification),
            get(routes::verification::read),
        ),
        (
            route("POST", "/api/auth/login", auth),
            post(routes::auth_login::login),
        ),
        (
            route("POST", "/api/auth/login-mobile", auth),
            post(routes::auth_login::login_mobile),
        ),
        (
            route("POST", "/api/auth/register", auth),
            post(routes::auth_login::register),
        ),
        (
            route("POST", "/api/auth/totp/setup", auth),
            post(routes::auth_login::totp_setup),
        ),
        (
            route("POST", "/api/auth/totp/enable", auth),
            post(routes::auth_login::totp_enable),
        ),
        (
            route("POST", "/api/auth/totp/disable", auth),
            post(routes::auth_login::totp_disable),
        ),
        (
            route("GET", "/api/auth/oauth/{provider}/authorize", auth),
            get(routes::oauth_rest::authorize),
        ),
        (
            route("GET", "/api/auth/oauth/{provider}/status", auth),
            get(routes::oauth_rest::status),
        ),
        (
            route("GET", "/api/auth/oauth/{provider}/callback", auth),
            get(routes::oauth_rest::callback),
        ),
        (
            route("GET", "/api/auth/oauth/{provider}/client.json", auth),
            get(routes::oauth_rest::client_document),
        ),
        (
            route("GET", "/api/auth/oauth/{provider}/accounts", auth),
            get(routes::oauth_rest::accounts_list),
        ),
        (
            route("POST", "/api/auth/oauth/{provider}/accounts/default", auth),
            post(routes::oauth_rest::accounts_default),
        ),
        (
            route("POST", "/api/auth/oauth/{provider}/disconnect", auth),
            post(routes::oauth_rest::disconnect),
        ),
        (
            route("GET", "/api/calendar/calendars", calendar),
            get(routes::calendar::calendars),
        ),
        (
            route("PUT", "/api/calendar/preferences", calendar),
            put(routes::calendar::put_preferences),
        ),
        (
            route("GET", "/api/calendar/events", calendar),
            get(routes::calendar::events),
        ),
        (
            route("POST", "/api/calendar/events", calendar),
            post(routes::calendar::create),
        ),
        (
            route("PATCH", "/api/calendar/events/{id}", calendar),
            patch(routes::calendar::update),
        ),
        (
            route("DELETE", "/api/calendar/events/{id}", calendar),
            delete(routes::calendar::remove),
        ),
        (
            route("GET", "/api/calendar/events/{id}/details", calendar),
            get(routes::calendar::details),
        ),
        (
            route("POST", "/api/calendar/freebusy", calendar),
            post(routes::calendar::freebusy),
        ),
        (
            route("POST", "/api/calendar/events/{id}/respond", calendar),
            post(routes::calendar::respond),
        ),
        (
            route("GET", "/api/digest/away", Some("digest")),
            get(routes::digest::away),
        ),
        (
            route("GET", "/api/heartbeat/me", Some("heartbeat")),
            get(routes::heartbeat::get_me),
        ),
        (
            route("PUT", "/api/heartbeat/me", Some("heartbeat")),
            put(routes::heartbeat::put_me),
        ),
        (
            route("GET", "/api/search", Some("search")),
            get(routes::search::search),
        ),
        (
            route("GET", "/api/backups", Some("backups")),
            get(routes::backups::overview),
        ),
        (
            route("POST", "/api/backups/run", Some("backups")),
            post(routes::backups::run),
        ),
        (
            route("POST", "/api/backups/{id}/verify", Some("backups")),
            post(routes::backups::verify),
        ),
        (
            route("GET", "/api/logs/recent", Some("logs")),
            get(routes::logs::get_recent),
        ),
        (
            route("GET", "/api/logs/stats", Some("logs")),
            get(routes::logs::get_stats),
        ),
        (
            route("GET", "/api/logs/stream", Some("logs")),
            get(routes::logs::stream),
        ),
        (
            route("GET", "/api/mcp/servers", Some("mcp")),
            get(routes::mcp::list),
        ),
        (
            route("POST", "/api/mcp/servers", Some("mcp")),
            post(routes::mcp::add),
        ),
        (
            route("DELETE", "/api/mcp/servers/{id}", Some("mcp")),
            delete(routes::mcp::delete),
        ),
        (
            route("GET", "/api/mcp/servers/{id}/config", Some("mcp")),
            get(routes::mcp::get_config),
        ),
        (
            route("PUT", "/api/mcp/servers/{id}/config", Some("mcp")),
            put(routes::mcp::put_config),
        ),
        (
            route("POST", "/api/mcp/servers/{id}/connect", Some("mcp")),
            post(routes::mcp::connect),
        ),
        (
            route("PUT", "/api/mcp/servers/{id}/description", Some("mcp")),
            put(routes::mcp::put_description),
        ),
        (
            route("POST", "/api/mcp/servers/{id}/disconnect", Some("mcp")),
            post(routes::mcp::disconnect),
        ),
        (
            route("POST", "/api/mcp/servers/{id}/oauth", Some("mcp")),
            post(routes::mcp::sign_in),
        ),
        (
            route("DELETE", "/api/mcp/servers/{id}/oauth", Some("mcp")),
            delete(routes::mcp::sign_out),
        ),
        (
            route("PUT", "/api/mcp/servers/{id}/exposure", Some("mcp")),
            put(routes::mcp::put_exposure),
        ),
        (
            route("POST", "/api/mcp/servers/{id}/toggle", Some("mcp")),
            post(routes::mcp::toggle),
        ),
        (
            route("GET", "/api/mcp/servers/{id}/tools", Some("mcp")),
            get(routes::mcp::server_tools),
        ),
        (
            route(
                "PUT",
                "/api/mcp/servers/{id}/tools/{tool}/exposure",
                Some("mcp"),
            ),
            put(routes::mcp::put_tool_exposure),
        ),
        (
            route("GET", "/api/mcp/tools", Some("mcp")),
            get(routes::mcp::tools),
        ),
        (
            route("GET", "/api/mcp/circuit", Some("mcp")),
            get(routes::mcp::circuit),
        ),
        (
            route("POST", "/api/mcp/circuit/{serverId}/reset", Some("mcp")),
            post(routes::mcp::circuit_reset),
        ),
        (
            route("POST", "/api/auth/passkey/register/options", auth),
            post(routes::passkey_rest::register_options),
        ),
        (
            route("POST", "/api/auth/passkey/register/verify", auth),
            post(routes::passkey_rest::register_verify),
        ),
        (
            route("POST", "/api/auth/passkey/auth/options", auth),
            post(routes::passkey_rest::auth_options),
        ),
        (
            route("POST", "/api/auth/passkey/auth/verify", auth),
            post(routes::passkey_rest::auth_verify),
        ),
        (
            route("GET", "/api/auth/me", auth),
            get(routes::auth_rest::me),
        ),
        (
            route("GET", "/api/auth/registration", auth),
            get(routes::auth_rest::registration),
        ),
        (
            route("GET", "/api/auth/ws-ticket", auth),
            get(routes::auth_rest::ws_ticket),
        ),
        (
            route("POST", "/api/auth/logout", auth),
            post(routes::auth_rest::logout),
        ),
        (
            route("PUT", "/api/auth/recovery-policy", auth),
            put(routes::auth_rest::recovery_policy),
        ),
        (
            route("PUT", "/api/auth/distill-nudge", auth),
            put(routes::auth_rest::distill_nudge),
        ),
        (
            route("PUT", "/api/auth/timezone", auth),
            put(routes::auth_rest::timezone),
        ),
        (
            route("GET", "/api/auth/api-tokens", auth),
            get(routes::auth_rest::tokens),
        ),
        (
            route("POST", "/api/auth/api-tokens", auth),
            post(routes::auth_rest::issue_token),
        ),
        (
            route("DELETE", "/api/auth/api-tokens/{id}", auth),
            delete(routes::auth_rest::revoke_token),
        ),
        (
            route("GET", "/api/auth/channel-bindings", auth),
            get(routes::auth_rest::bindings),
        ),
        (
            route("POST", "/api/auth/channel-bindings/redeem", auth),
            post(routes::auth_rest::redeem),
        ),
        (
            route(
                "DELETE",
                "/api/auth/channel-bindings/{channelType}/{externalId}",
                auth,
            ),
            delete(routes::auth_rest::unbind),
        ),
        (
            route("POST", "/api/auth/link", auth),
            post(routes::auth_rest::link),
        ),
        (
            route("GET", "/api/permission-requests/pending", permissions),
            get(routes::permission_requests::pending),
        ),
        (
            route("POST", "/api/permission-requests/{id}/respond", permissions),
            post(routes::permission_requests::respond),
        ),
        (
            route("GET", "/api/spend-budgets/me", spend_budgets),
            get(routes::admin_rest::my_budgets),
        ),
        (
            route("PUT", "/api/protection/{entity}/{id}", protection),
            put(routes::protection::set_level),
        ),
        (
            route("POST", "/api/devices/pair/generate", devices),
            post(routes::devices::generate),
        ),
        (
            route("POST", "/api/devices/pair/redeem", devices),
            post(routes::devices::redeem),
        ),
        (
            route("GET", "/api/devices", devices),
            get(routes::devices::list),
        ),
        (
            route("GET", "/api/devices/web-push-key", devices),
            get(routes::devices::web_push_key),
        ),
        (
            route("PUT", "/api/devices/push-token", devices),
            put(routes::devices::put_push_token),
        ),
        // Node's `/:sessionId` route takes `DELETE /api/devices/push-token`.
        (
            route("DELETE", "/api/devices/push-token", devices),
            delete(routes::devices::revoke_push_token_path),
        ),
        (
            route("DELETE", "/api/devices/push-token/{token}", devices),
            delete(routes::devices::delete_push_token),
        ),
        (
            route("DELETE", "/api/devices/{sessionId}", devices),
            delete(routes::devices::revoke),
        ),
        (
            route("GET", "/api/me/workspaces", workspaces),
            get(routes::workspaces::list),
        ),
        (
            route("GET", "/api/me/workspaces/overview", workspaces),
            get(routes::workspace_overview::overview),
        ),
        (
            route("GET", "/api/me/sessions/{id}/workspace", workspaces),
            get(routes::workspace_overview::of_session),
        ),
        (
            route("GET", "/api/me/needs-you", workspaces),
            get(routes::workspace_overview::needs_you),
        ),
        (
            route("GET", "/api/sessions/pull-requests", sessions),
            get(routes::session_settle::list),
        ),
        (
            route("GET", "/api/sessions/{id}/pull-requests", sessions),
            get(routes::session_settle::get),
        ),
        (
            route("POST", "/api/sessions/{id}/pull-requests", sessions),
            post(routes::session_settle::link),
        ),
        (
            route(
                "DELETE",
                "/api/sessions/{id}/pull-requests/{pullRequestId}",
                sessions,
            ),
            delete(routes::session_settle::unlink),
        ),
        (
            route("GET", "/api/me/workspaces/{id}/settle-actions", workspaces),
            get(routes::session_settle::actions),
        ),
        (
            route("PUT", "/api/me/workspaces/{id}/settle-actions", workspaces),
            put(routes::session_settle::set_actions),
        ),
        (
            route("GET", "/api/me/calendar-feed", calendar),
            get(routes::calendar_feed::status),
        ),
        (
            route("POST", "/api/me/calendar-feed", calendar),
            post(routes::calendar_feed::create),
        ),
        (
            route("DELETE", "/api/me/calendar-feed", calendar),
            delete(routes::calendar_feed::remove),
        ),
        (
            route("GET", "/api/feeds/calendar/{file}", calendar),
            get(routes::calendar_feed::feed),
        ),
        (
            route("GET", "/api/sessions/{id}/guest-links", guest),
            get(routes::guest_links::list),
        ),
        (
            route("POST", "/api/sessions/{id}/guest-links", guest),
            post(routes::guest_links::create),
        ),
        (
            route(
                "DELETE",
                "/api/sessions/{id}/guest-links/{guestLinkId}",
                guest,
            ),
            delete(routes::guest_links::revoke),
        ),
        (
            route(
                "POST",
                "/api/sessions/{id}/guest-messages/{guestMessageId}",
                guest,
            ),
            post(routes::guest_links::decide),
        ),
        (
            route("GET", "/api/guest/session", guest),
            get(routes::guest_links::read),
        ),
        (
            route("POST", "/api/guest/messages", guest),
            // Anyone at all may call this, so it reads little.
            post(routes::guest_links::leave).layer(axum::extract::DefaultBodyLimit::max(
                routes::guest_links::MAX_BODY,
            )),
        ),
        (
            route("POST", "/api/me/workspaces", workspaces),
            post(routes::workspaces::create),
        ),
        (
            route("PATCH", "/api/me/workspaces/{id}", workspaces),
            patch(routes::workspaces::update),
        ),
        (
            route("DELETE", "/api/me/workspaces/{id}", workspaces),
            delete(routes::workspace_deletion::delete),
        ),
        (
            route("GET", "/api/me/workspaces/{id}/deletion", workspaces),
            get(routes::workspace_deletion::preview),
        ),
        (
            route("POST", "/api/me/workspaces/{id}/deletion/stop", workspaces),
            post(routes::workspace_deletion::stop_work),
        ),
        (
            route("POST", "/api/me/workspaces/{id}/default", workspaces),
            post(routes::workspaces::set_default),
        ),
        (
            route("POST", "/api/me/workspaces/{id}/transfer", workspaces),
            post(routes::workspaces::transfer),
        ),
        (
            route("GET", "/api/me/workspaces/{id}/project", workspaces),
            get(workspace_project::get),
        ),
        (
            route("PUT", "/api/me/workspaces/{id}/project", workspaces),
            put(workspace_project::put),
        ),
        (
            route("GET", "/api/me/workspaces/{id}/model-options", workspaces),
            get(workspace_models::options),
        ),
        (
            route("GET", "/api/companion/threads", companion),
            get(routes::companion::threads::list),
        ),
        (
            route("POST", "/api/companion/threads", companion),
            post(routes::companion::light::create),
        ),
        (
            route("POST", "/api/companion/threads/{id}/done", companion),
            post(routes::companion::light::mark_done),
        ),
        (
            route("POST", "/api/companion/threads/{id}/cancel", companion),
            post(routes::companion::light::cancel),
        ),
        (
            route("POST", "/api/companion/threads/{id}/promote", companion),
            post(routes::companion::light::promote),
        ),
        (
            route("POST", "/api/companion/threads/{id}/reviewed", companion),
            post(routes::companion::threads::reviewed),
        ),
        (
            route("GET", "/api/companion/settings", companion),
            get(routes::companion::get_settings),
        ),
        (
            route("PUT", "/api/companion/settings", companion),
            put(routes::companion::put_settings),
        ),
        (
            route("GET", "/api/companion/suggestions", companion),
            get(routes::companion::suggestions),
        ),
        (
            route("PUT", "/api/companion/suggestions", companion),
            put(routes::companion::put_suggestions),
        ),
        (
            route("POST", "/api/companion/suggestions/{id}", companion),
            post(routes::companion::decide_suggestion),
        ),
        (
            route("GET", "/api/companion/goals", companion),
            get(routes::companion::list_goals),
        ),
        (
            route("POST", "/api/companion/goals", companion),
            post(routes::companion::create_goal),
        ),
        (
            route("GET", "/api/companion/reports", companion),
            get(routes::companion::all_reports),
        ),
        (
            route("GET", "/api/companion/instructions", companion),
            get(routes::companion::instructions),
        ),
        (
            route("DELETE", "/api/companion/instructions/{id}", companion),
            delete(routes::companion::retire_instruction),
        ),
        (
            route("GET", "/api/companion/goals/{id}", companion),
            get(routes::companion::read_goal),
        ),
        (
            route("PATCH", "/api/companion/goals/{id}", companion),
            patch(routes::companion::update_goal),
        ),
        (
            route("POST", "/api/companion/goals/{id}/adopt", companion),
            post(routes::companion::adopt),
        ),
        (
            route("PUT", "/api/companion/goals/{id}/authorization", companion),
            put(routes::companion::authorize),
        ),
        (
            route(
                "POST",
                "/api/companion/goals/{id}/incident-decision",
                companion,
            ),
            post(routes::companion::incident_decision),
        ),
        (
            route("GET", "/api/companion/goals/{id}/incidents", companion),
            get(routes::companion::incidents),
        ),
        (
            route("GET", "/api/companion/goals/{id}/actions", companion),
            get(routes::companion::actions),
        ),
        (
            route("GET", "/api/companion/goals/{id}/reports", companion),
            get(routes::companion::goal_reports),
        ),
        (
            route(
                "GET",
                "/api/companion/goals/{id}/sessions/{sessionId}",
                companion,
            ),
            get(routes::companion::inspect_session),
        ),
        (
            route("POST", "/api/companion/goals/{id}/sessions", companion),
            post(routes::companion::start_session),
        ),
        (
            route("POST", "/api/companion/goals/{id}/messages", companion),
            post(routes::companion::message),
        ),
        (
            route("POST", "/api/companion/goals/{id}/control", companion),
            post(routes::companion::control),
        ),
        (
            route("GET", "/api/workspace", workspace),
            get(routes::workspace::get),
        ),
        (
            route("PUT", "/api/workspace", workspace),
            put(routes::workspace::put),
        ),
        (
            route("POST", "/api/workspace/validate", workspace),
            post(routes::workspace::validate),
        ),
        (
            route("GET", "/api/workspace/repositories", workspace),
            get(routes::workspace::repositories),
        ),
        (
            route("POST", "/api/workspace/repositories", workspace),
            post(routes::workspace::create_repository),
        ),
        (
            route("GET", "/api/workspace/repos", workspace),
            get(routes::workspace::repos),
        ),
        (
            route("POST", "/api/workspace/repos/scan", workspace),
            post(routes::workspace::scan),
        ),
        (
            route("GET", "/api/workspace/repos/{id}", workspace),
            get(routes::workspace::repo),
        ),
        (
            route("DELETE", "/api/workspace/repos/{id}", workspace),
            delete(routes::workspace::delete_repo),
        ),
        (
            route("POST", "/api/notifications/read-all", notifications),
            post(routes::notifications::mark_all_read),
        ),
        (
            route("POST", "/api/notifications/{id}/read", notifications),
            post(routes::notifications::mark_read),
        ),
        (
            route("GET", "/api/settings", settings),
            get(routes::settings::list),
        ),
        (
            route("PUT", "/api/settings/batch", settings),
            put(routes::settings::batch),
        ),
        (
            route("GET", "/api/settings/category/{category}", settings),
            get(routes::settings::category),
        ),
        (
            route("GET", "/api/settings/registry", settings),
            get(routes::settings::registry_list),
        ),
        (
            route("POST", "/api/settings/setup-complete", settings),
            post(routes::settings::setup_complete),
        ),
        (
            route("GET", "/api/settings/setup-status", settings),
            get(routes::settings::setup_status),
        ),
        (
            route("GET", "/api/settings/egress", settings),
            get(routes::settings_host::egress),
        ),
        (
            route("GET", "/api/settings/execution-environments", settings),
            get(routes::settings_host::environments),
        ),
        (
            route("PUT", "/api/settings/execution-environments/{id}", settings),
            put(routes::settings_host::put_environment),
        ),
        (
            route(
                "DELETE",
                "/api/settings/execution-environments/{id}",
                settings,
            ),
            delete(routes::settings_host::delete_environment),
        ),
        (
            route(
                "POST",
                "/api/settings/execution-environments/{id}/test",
                settings,
            ),
            post(routes::settings_host::test_environment),
        ),
        (
            route("GET", "/api/settings/companion-maintenance", settings),
            get(routes::settings_host::companion),
        ),
        (
            route("PUT", "/api/settings/companion-maintenance", settings),
            put(routes::settings_host::put_companion),
        ),
        (
            route("POST", "/api/settings/companion-maintenance/test", settings),
            post(routes::settings_host::test_companion),
        ),
        (
            route("GET", "/api/settings/cli-tools", settings),
            get(routes::settings_host::cli_tools),
        ),
        (
            route("PUT", "/api/settings/cli-tools-kubeconfig", settings),
            put(routes::settings_host::put_kubeconfig),
        ),
        (
            route("PUT", "/api/settings/cli-tools/{name}", settings),
            put(routes::settings_host::put_cli_tool),
        ),
        (
            route("DELETE", "/api/settings/cli-tools/{name}", settings),
            delete(routes::settings_host::delete_cli_tool),
        ),
        (
            route("GET", "/api/settings/{key}", settings),
            get(routes::settings::get_one),
        ),
        (
            route("PUT", "/api/settings/{key}", settings),
            put(routes::settings::put_one),
        ),
        (
            route("POST", "/api/settings/{key}/reset", settings),
            post(routes::settings::reset),
        ),
        (
            route("GET", "/api/persona", persona),
            get(routes::persona::get),
        ),
        (
            route("PATCH", "/api/persona", persona),
            patch(routes::persona::patch),
        ),
        (
            route("PUT", "/api/persona/appearance", persona),
            put(routes::persona::appearance),
        ),
        (
            route("GET", "/api/persona/arms", persona),
            get(routes::persona::list_arms),
        ),
        (
            route("PUT", "/api/persona/arms/{role}", persona),
            put(routes::persona::put_arm),
        ),
        (
            route("DELETE", "/api/persona/arms/{role}", persona),
            delete(routes::persona::delete_arm),
        ),
        (
            route("POST", "/api/persona/facts", persona),
            post(routes::persona::add_fact_route),
        ),
        (
            route("DELETE", "/api/persona/facts/{idx}", persona),
            delete(routes::persona::delete_fact),
        ),
        (
            route("GET", "/api/persona/presets", persona),
            get(routes::persona::presets),
        ),
        (
            route("POST", "/api/persona/reset", persona),
            post(routes::persona::reset),
        ),
        (route("GET", "/api/notes", notes), get(routes::notes::list)),
        (
            route("POST", "/api/notes", notes),
            post(routes::notes_write::save_route),
        ),
        (
            route("POST", "/api/notes/capture", notes),
            post(routes::notes_write::capture),
        ),
        (
            route("POST", "/api/notes/daily", notes),
            post(routes::notes_write::daily_post),
        ),
        (
            route("GET", "/api/notes/{id}", notes),
            get(routes::notes_write::one),
        ),
        (
            route("DELETE", "/api/notes/{id}", notes),
            delete(routes::notes_write::remove),
        ),
        (
            route("POST", "/api/notes/{id}/move", notes),
            post(routes::notes_write::move_note),
        ),
        (
            route("POST", "/api/notes/{id}/restore", notes),
            post(routes::notes_write::restore),
        ),
        (
            route("POST", "/api/notes/{id}/todos", notes),
            post(routes::tasks::todos_from_note),
        ),
        (
            route("GET", "/api/notes/{id}/suggestions", notes),
            get(routes::notes_write::suggestions),
        ),
        (
            route("POST", "/api/notes/query", notes),
            post(routes::notes::query),
        ),
        (
            route("GET", "/api/notes/index", notes),
            get(routes::notes::index),
        ),
        (
            route("GET", "/api/notes/tags", notes),
            get(routes::notes::tags),
        ),
        (
            route("GET", "/api/notes/daily", notes),
            get(routes::notes::daily),
        ),
        (
            route("GET", "/api/notes/proposals", notes),
            get(routes::notes_space::handlers::proposals),
        ),
        (
            route("GET", "/api/notes/{id}/revisions", notes),
            get(routes::notes_space::handlers::revisions),
        ),
        (
            route("GET", "/api/notes/{id}/revisions/{revisionId}", notes),
            get(routes::notes_space::handlers::one_revision),
        ),
        (
            route("PATCH", "/api/notes/{id}/pin", notes),
            patch(routes::notes::pin),
        ),
        (route("GET", "/api/tasks", tasks), get(routes::tasks::list)),
        (
            route("GET", "/api/tasks/lists", tasks),
            get(routes::tasks::lists),
        ),
        (
            route("GET", "/api/tasks/my-day", tasks),
            get(routes::tasks::my_day),
        ),
        (
            route("POST", "/api/tasks/parse", tasks),
            post(routes::tasks::parse),
        ),
        (
            route("GET", "/api/tasks/{id}", tasks),
            get(routes::tasks::one),
        ),
        (
            route("GET", "/api/tasks/{id}/comments", tasks),
            get(routes::tasks::comments),
        ),
        (
            route("GET", "/api/me/work", tasks),
            get(routes::tasks::my_work),
        ),
        (
            route("GET", "/api/recurring-tasks", recurring),
            get(routes::recurring_tasks::list),
        ),
        (
            route("POST", "/api/recurring-tasks", recurring),
            post(routes::recurring_tasks::create),
        ),
        (
            route("GET", "/api/recurring-tasks/{id}", recurring),
            get(routes::recurring_tasks::get),
        ),
        (
            route("PATCH", "/api/recurring-tasks/{id}", recurring),
            patch(routes::recurring_tasks::update),
        ),
        (
            route("DELETE", "/api/recurring-tasks/{id}", recurring),
            delete(routes::recurring_tasks::delete),
        ),
        (
            route("GET", "/api/recurring-tasks/{id}/executions", recurring),
            get(routes::recurring_tasks::executions),
        ),
        (
            route("GET", "/api/skills", skills),
            get(routes::skills::list),
        ),
        (
            route("POST", "/api/skills", skills),
            post(routes::skills::create_skill),
        ),
        (
            route("GET", "/api/skills/proposals", skills),
            get(routes::skill_proposals::list_route),
        ),
        (
            route("POST", "/api/skills/proposals/bulk-reject", skills),
            post(routes::skill_proposals::bulk_reject_route),
        ),
        (
            route("POST", "/api/skills/proposals/{id}/approve", skills),
            post(routes::skill_proposals::approve_route),
        ),
        (
            route("POST", "/api/skills/proposals/{id}/merge", skills),
            post(routes::skill_proposals::merge_route),
        ),
        (
            route("POST", "/api/skills/proposals/consolidate", skills),
            post(routes::skill_proposals::consolidate_route),
        ),
        (
            route("POST", "/api/skills/proposals/{id}/reject", skills),
            post(routes::skill_proposals::reject_route),
        ),
        (
            route("POST", "/api/skills/proposals/{id}/surface", skills),
            post(routes::skill_proposals::surface_route),
        ),
        (
            route("GET", "/api/skills/usage", skills),
            get(routes::skills::usage),
        ),
        (
            route("PATCH", "/api/skills/usage", skills),
            patch(routes::skills::set_usage),
        ),
        (
            route("GET", "/api/skills/topics", skills),
            get(routes::skills::topics),
        ),
        (
            route("POST", "/api/skills/topics", skills),
            post(routes::skills::assign_topic),
        ),
        (
            route("GET", "/api/skills/{id}", skills),
            get(routes::skills::one),
        ),
        (
            route("DELETE", "/api/skills/{id}", skills),
            delete(routes::skills::delete_skill),
        ),
        (
            route("PATCH", "/api/skills/{id}", skills),
            patch(routes::skills::update_skill),
        ),
        (
            route("GET", "/api/skills/export", skills),
            get(routes::skills::export),
        ),
        (
            route("GET", "/api/skills/{id}/export", skills),
            get(routes::skills::export_one),
        ),
        (
            route("GET", "/api/skills/exchange/export", skills),
            get(routes::skill_exchange::export),
        ),
        (
            route("GET", "/api/skills/exchange/registry", skills),
            get(routes::skill_exchange::registry),
        ),
        (
            route("POST", "/api/skills/exchange/preview", skills),
            post(routes::skill_exchange::preview),
        ),
        (
            route("POST", "/api/skills/exchange/install", skills),
            post(routes::skill_exchange::install),
        ),
        (
            route("PATCH", "/api/skills/topics/{id}", skills),
            patch(routes::skills::topic_update),
        ),
        (
            route("DELETE", "/api/skills/topics/{id}", skills),
            delete(routes::skills::topic_delete),
        ),
        (
            route("PATCH", "/api/skills/topics/bulk/{skillId}", skills),
            patch(routes::skills::topic_bulk),
        ),
        (
            route("GET", "/api/knowledge", knowledge),
            get(routes::knowledge::list),
        ),
        (
            route("GET", "/api/knowledge/readiness", knowledge),
            get(routes::knowledge::readiness),
        ),
        (
            route("GET", "/api/knowledge/stats", knowledge),
            get(routes::knowledge::stats),
        ),
        (
            route("POST", "/api/knowledge/search", knowledge),
            post(routes::knowledge::search),
        ),
        (
            route("POST", "/api/knowledge/index", knowledge),
            post(routes::knowledge::index),
        ),
        (
            route("GET", "/api/knowledge/cleanup-history", knowledge),
            get(routes::knowledge::cleanup_history),
        ),
        (
            route("POST", "/api/knowledge/cleanup", knowledge),
            post(routes::knowledge::cleanup),
        ),
        (
            route("GET", "/api/knowledge/{id}", knowledge),
            get(routes::knowledge::read),
        ),
        (
            route("DELETE", "/api/knowledge/{id}", knowledge),
            delete(routes::knowledge::delete_entry),
        ),
        (
            route("GET", "/api/admin/audit", audit),
            get(routes::audit::list),
        ),
        (route("GET", "/api/vault", vault), get(routes::vault::list)),
        (
            route("POST", "/api/vault", vault),
            post(routes::vault::create),
        ),
        (
            route("PATCH", "/api/vault/{id}", vault),
            patch(routes::vault::update),
        ),
        (
            route("DELETE", "/api/vault/{id}", vault),
            delete(routes::vault::delete),
        ),
        (
            route("POST", "/api/vault/{id}/rotate", vault),
            post(routes::vault::rotate),
        ),
        (
            route("PUT", "/api/vault/{id}/login", vault),
            put(routes::vault::save_login_route),
        ),
        (
            route("PUT", "/api/vault/{id}/api-connection", vault),
            put(routes::vault::api_connection),
        ),
        (
            route("POST", "/api/vault/{id}/api-certificate", vault),
            post(routes::vault::api_certificate),
        ),
        (
            route(
                "POST",
                "/api/tools/{toolId}/tools/{toolName}/execute",
                tools,
            ),
            post(routes::tools::execute),
        ),
        (
            route("GET", "/api/memory", memory),
            get(routes::memory::list),
        ),
        (
            route("GET", "/api/memory/{id}", memory),
            get(routes::memory::read),
        ),
        (
            route("DELETE", "/api/memory/{id}", memory),
            delete(routes::memory::delete),
        ),
        (
            route("GET", "/api/memory/{id}/chain", memory),
            get(routes::memory::chain),
        ),
        (
            route("GET", "/api/runs/{sessionId}/events", runs),
            get(routes::runs::events),
        ),
        (
            route("GET", "/api/runs/{sessionId}/trace", runs),
            get(routes::runs::trace),
        ),
        (
            route("GET", "/api/trajectories", trajectories),
            get(routes::trajectories::list),
        ),
        (
            route("GET", "/api/trajectories/{id}", trajectories),
            get(routes::trajectories::read),
        ),
    ]
    .into_iter()
    // The plugin flip unit (292b58ab): all of it native, or none.
    .chain(routes::plugin_packages::mount())
    .chain(routes::plugin_market::mount())
    .chain(routes::plugin_pages::mount())
    .chain(routes::plugin_host::mount())
    .chain(routes::modules::mount())
    .chain(routes::capabilities::mount())
    .chain(routes::local_engine::mount())
    .chain(routes::onboarding::mount())
    .chain(routes::models::mount())
    .chain(routes::health_checker::mount())
    .chain(routes::channels::mount())
    .chain(routes::documents::mount())
    .chain(routes::scan_folders::mount())
    .chain(routes::agent_packages::mount())
    .chain(routes::media::mount())
    .chain(routes::mail::mount())
    .chain(routes::email::mount())
    .chain(routes::evaluations::reports::mount())
    .chain(routes::evaluations::jobs::mount())
    .chain(routes::openai_compat::mount())
    .chain(routes::recurring_tasks::hooks::mount())
    .chain(routes::recurring_tasks::hooks::webhooks::mount())
    .chain(routes::recurring_tasks::hook_history::mount())
    .chain(federation::admin::mount())
    .chain(hosted_relay::mount())
    .chain(federation::remote_spaces::mount())
    .collect()
}

/// Every route this front serves itself by default, without handlers:
/// [`native_routes`], [`dark_routes`] and [`CUTOVER_ROUTES`].
#[must_use]
pub fn native_route_table() -> Vec<NativeRoute> {
    native_routes()
        .into_iter()
        .chain(dark_routes())
        .map(|(r, _)| r)
        .chain(
            CUTOVER_ROUTES
                .iter()
                .map(|&(method, path, group)| NativeRoute {
                    method,
                    path,
                    group: Some(group),
                }),
        )
        .collect()
}

/// `native-routes.json` content for `routes`: every route plus the sorted,
/// distinct native groups.
#[must_use]
pub fn native_registry(routes: &[NativeRoute]) -> serde_json::Value {
    let mut groups: Vec<&str> = routes.iter().filter_map(|r| r.group).collect();
    groups.sort_unstable();
    groups.dedup();
    serde_json::json!({
        "groups": groups,
        "routes": routes
            .iter()
            .map(|r| serde_json::json!({ "method": r.method, "path": r.path, "group": r.group }))
            .collect::<Vec<_>>(),
    })
}

/// `installNarrationBridge` (Node's persona hook at boot): persona lines on
/// swarm spawn, completion and budget events.
fn install_narration(hub: &Arc<octipus_agent::hub::Hub>, db: &PgPool) {
    let source: Arc<dyn octipus_agent::narration::NarrationSource> =
        Arc::new(octipus_agent::narration::PgNarrationSource {
            pool: db.clone(),
            presets: routes::persona::narration_presets(),
        });
    octipus_agent::narration::install_narration_bridge(hub, &source);
}

/// The front as served: `/x/` routes like `/x`, as Node's Hono app did with
/// `strict: false` (the mobile app calls `/api/sessions/`, `/api/tasks/`, …).
/// Routing happens inside [`Router`], so the rewrite has to wrap it.
#[must_use]
pub fn trailing_slash_lenient(app: Router) -> tower_http::normalize_path::NormalizePath<Router> {
    use tower::Layer;
    tower_http::normalize_path::NormalizePathLayer::trim_trailing_slash().layer(app)
}

#[cfg(test)]
mod trailing_slash_tests {
    use tower::ServiceExt;

    #[tokio::test]
    async fn trailing_slash_reaches_the_route() {
        let app = super::trailing_slash_lenient(
            axum::Router::new().route("/api/tasks", axum::routing::get(|| async { "ok" })),
        );
        for uri in ["/api/tasks", "/api/tasks/", "/api/tasks/?limit=5"] {
            let req = axum::extract::Request::get(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), 200, "{uri}");
        }
    }
}

/// The whole front. Serve it with
/// `into_make_service_with_connect_info::<SocketAddr>()`: the proxy needs the
/// TCP peer for `X-Forwarded-For`.
// The front's one assembly point, kept in one place.
#[allow(clippy::too_many_lines)]
pub fn router(state: Arc<AppState>) -> Router {
    note_embed::bind(&state);
    // Scheduled hook actions run turns and tools on this install's state.
    schedule_actions::bind(&state);
    let dark_gateway = state.is_dark("gateway");
    let dark_ws = state.is_dark("ws");
    if let Some(native) = state
        .native
        .as_ref()
        .filter(|_| (dark_gateway || dark_ws) && state.gateway.get().is_none())
    {
        let backend = Arc::new(gateway::PgBackend::new(&state));
        let max_frame_bytes = std::env::var("GATEWAY_MAX_FRAME_BYTES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(262_144);
        let config = gateway::GatewayConfig {
            max_frame_bytes: Some(max_frame_bytes),
            ..gateway::GatewayConfig::default()
        };
        let hub = octipus_agent::hub::Hub::new(octipus_agent::hub::DEFAULT_MAX_SESSIONS);
        install_narration(&hub, &native.db);
        let gw = gateway::Gateway::new(hub, backend, config);
        // Every c2s type (d402553c), space and room frames through
        // `RoomFrames` (3j-3b-4).
        let _ = state
            .dispatcher
            .set(gateway::handlers::install(&state, &gw, native.db.clone()));
        let _ = state.gateway.set(gw);
    }
    if let Some(native) = state.native.as_ref().filter(|_| {
        (state.is_dark("chat") || state.is_dark("agents")) && state.agents.get().is_none()
    }) {
        // One runtime per process: the dark gateway's parts when present.
        let shared = state
            .gateway
            .get()
            .zip(state.dispatcher.get())
            .map(|(gw, d)| agent_host::Shared {
                hub: Arc::clone(gw.hub()),
                manager: d.agents().clone(),
                turns: d.turns().clone(),
                permissions: Arc::clone(d.permissions()),
            });
        let host = agent_host::AgentHost::new(&state, native.db.clone(), shared);
        // `chat.send`, `chat.steer` and `chat.interject` on the socket run
        // through the same service as `POST /api/chat`.
        if let Some(dispatcher) = state.dispatcher.get() {
            dispatcher
                .set_chat(Arc::clone(&host.service) as Arc<dyn gateway::handlers::ChatFrames>);
        }
        let _ = state.agents.set(host);
    }
    let mut dark = Router::new().route("/federation", get(federation::link::host_socket::socket));
    if dark_gateway {
        dark = dark.route("/gateway", get(gateway::gateway_socket));
    }
    if dark_ws {
        dark = dark.route("/ws/browser-bridge", get(gateway::bridge_socket));
    }
    if state.is_dark("voice") {
        dark = dark
            .route("/voice", get(routes::voice::voice_socket))
            .route("/voice/media/{provider}", get(routes::voice::media_socket));
    }
    for (path, handler) in dark_api_routes(&state) {
        let handler = handler
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                pipeline::node_pipeline,
            ))
            .layer(node_body_limit());
        dark = dark.route(path, handler);
    }
    // Run unmatched native requests through the request pipeline, including
    // preflight and guards, before returning the same 404 as Node.
    let miss = axum::routing::any(|| async {
        pipeline::json_response(
            axum::http::StatusCode::NOT_FOUND,
            &serde_json::json!({"error": "Not found"}),
        )
    })
    .layer(middleware::from_fn_with_state(
        state.clone(),
        pipeline::node_pipeline,
    ))
    .with_state::<()>(Arc::clone(&state));
    let mut routes = native_routes();
    routes.extend(
        dark_routes()
            .into_iter()
            .filter(|(route, _)| route.group.is_some_and(|g| state.is_dark(g))),
    );
    routes
        .into_iter()
        .fold(Router::new(), |r, (route, handler)| {
            // Contract routes run behind Node's request pipeline.
            let handler = if is_backend_path(route.path) {
                handler
                    .route_layer(middleware::from_fn_with_state(
                        state.clone(),
                        pipeline::node_pipeline,
                    ))
                    .layer(node_body_limit())
            } else {
                handler
            };
            // Axum serves HEAD through the GET handler, like Hono's
            // GET-for-HEAD in Node (D14: no HEAD is handed over).
            // The contract's catch-all `{*}` (Elysia's `/*`) is axum's `{*rest}`.
            r.route(&route.path.replace("{*}", "{*rest}"), handler)
        })
        .merge(dark)
        .fallback({
            let miss = miss.clone();
            move |state: State<Arc<AppState>>, req: Request| async move {
                if is_plugin_path(req.uri().path()) || is_api_preflight(&req) {
                    return native_miss(miss, req).await;
                }
                fallback(state, miss, req).await
            }
        })
        // Keep method misses on registered health, metrics and plugin paths,
        // and every `/api` or `/v1` preflight, in Rust (D14).
        .method_not_allowed_fallback(
            move |state: State<Arc<AppState>>, req: Request| async move {
                let path = req.uri().path();
                if is_plugin_path(path) || routes::health::node_free(path) || is_api_preflight(&req)
                {
                    return native_miss(miss, req).await;
                }
                match pipeline::fallback_host(&state, req).await {
                    Ok(req) => native_miss(miss, req).await,
                    Err(res) => res,
                }
            },
        )
        .layer(middleware::from_fn_with_state(state.clone(), track))
        .with_state(state)
}

/// Closes what the previous process left open: questions nobody waits for any
/// more, and pipeline runs, which are paused. To be awaited before anything
/// can start a run, or that one is paused as well.
pub async fn settle_previous(state: &AppState) {
    if state.native.is_none() {
        return;
    }
    if let Ok(db) = state.db()
        && let Err(err) = state.approvals.expire_previous(db).await
    {
        tracing::warn!(%err, "Could not expire approvals from the previous Rust process");
    }
    // Node's boot `reconcileInterrupted`: runs a restart cut off.
    if let Some(host) = state.agents.get() {
        host.reconcile_pipelines().await;
    }
}

/// Boot work of the native groups that Node starts in `src/index.ts`:
/// connect the configured MCP servers (`startConnectAll`, not awaited).
pub fn start_background(state: &Arc<AppState>) {
    if state.native.is_some() {
        let _ = state.federation_visitor();
        tokio::spawn(routes::health_checker::warm_provider_health(Arc::clone(
            state,
        )));
        tokio::spawn(routes::mcp::start(Arc::clone(state)));
        tokio::spawn(routes::documents_worker::start(Arc::clone(state)));
        tokio::spawn(routes::channels::start(Arc::clone(state)));
    }
}

/// Fix the dark gateway's frame limit from the saved settings before the
/// front serves anything, as Node's `setupGatewayWebSocket` does at boot:
/// `auth_ok`, the socket and the live document hub (built on the first space
/// note request, HTTP or socket) then all see the same value. An invalid
/// limit, or no settings snapshot (database down), refuses the start, as in
/// Node. Without a database the router's `GATEWAY_MAX_FRAME_BYTES` stays.
///
/// # Errors
///
/// No settings snapshot, or the message of Node's boot check when
/// `gateway.maxFrameBytes` or `spaces.noteMaxBytes` is out of range or the
/// note is over half the frame.
pub async fn resolve_gateway_limits(state: &AppState) -> Result<(), String> {
    let (Some(gw), Some(native)) = (state.gateway.get(), state.native.as_ref()) else {
        return Ok(());
    };
    // Node loads its config before the listener; no snapshot, no start.
    let settings = native.settings().current().await.ok_or_else(|| {
        "Settings unavailable at start: the native gateway needs gateway.maxFrameBytes from the database".to_owned()
    })?;
    let max = gateway::checked_frame_limit(
        settings.service.get("gateway.maxFrameBytes"),
        settings.service.get("spaces.noteMaxBytes"),
    )?;
    gw.fix_max_frame_bytes(max);
    Ok(())
}

/// Shutdown counterpart of [`start_background`] (`disconnectAll`).
pub async fn stop_background() {
    routes::local_engine::stop().await;
    if !routes::recurring_tasks::hooks::webhooks::shutdown(Duration::from_secs(1)).await {
        tracing::warn!("Background webhook runs still in flight at shutdown");
    }
    routes::channels::stop();
    tokio::join!(routes::mcp::stop(), space_bridge::stop());
}

/// The module sweeps of Node's `startModuleSweeps` for the cron owner's
/// tick: scan folders, mail sync, mail indexes and snoozes. Each failure is
/// logged and does not stop the others.
pub async fn sweep_modules(state: &Arc<AppState>) {
    if let Err(err) = routes::scan_folders::sweep_due(state).await {
        tracing::warn!(error = %err, "scan-folder sweep failed");
    }
    if let Err(err) = routes::mail::sync::sync_due(state).await {
        tracing::warn!(error = %err, "mail sync sweep failed");
    }
    if let Err(err) = routes::email::sync_due_mail_indexes(state).await {
        tracing::warn!(error = %err, "mail index sweep failed");
    }
    if let Err(err) = routes::email::wake_due_snoozes(state).await {
        tracing::warn!(error = %err, "snooze sweep failed");
    }
    if let Err(err) = routes::email::auto_triage_tick(state).await {
        tracing::warn!(error = %err, "automatic triage sweep failed");
    }
    routes::channels::email::tick(state).await;
    // Node's `maybeRunScheduledBackup` (review M1).
    cron::state_tick(state).await;
}

/// Retry storage cleanup for spaces whose owner-authorized purge committed.
pub async fn sweep_purged_space_files(state: &AppState) {
    routes::spaces::sweep_purged_files(state).await;
}

/// Stop the resident speech workers (faster-whisper, Kokoro) at shutdown.
pub async fn stop_speech_workers() {
    routes::voice::stop_speech_workers().await;
}

/// Save every open live document (`flushAll` at shutdown). Failures are
/// logged; the edits stay in memory until the process exits.
pub async fn flush_documents(state: &AppState) {
    if let Some(docs) = state.gateway_handler().and_then(|d| d.built_docs())
        && let Err(err) = docs.flush_all().await
    {
        tracing::error!(%err, "Saving open live documents at shutdown failed");
    }
}

/// Method, path and group of the sockets [`router`] mounts and of every route
/// [`dark_api_routes`] mounts (axum's `MethodRouter` does not expose its
/// methods), for `native-routes.json`. The test
/// `cutover_table_matches_the_mounted_routes` keeps both in step. The
/// WebSocket upgrades (`/gateway`, `/ws/browser-bridge`, `/voice`,
/// `/voice/media/{provider}`) are outside the HTTP contract: group `ws`.
const CUTOVER_ROUTES: &[(&str, &str, &str)] = &[
    ("GET", "/gateway", "ws"),
    ("GET", "/ws/browser-bridge", "ws"),
    ("GET", "/voice", "ws"),
    ("GET", "/voice/media/{provider}", "ws"),
    ("GET", "/api/spaces", "spaces"),
    ("POST", "/api/spaces", "spaces"),
    ("GET", "/api/spaces/{id}", "spaces"),
    ("PATCH", "/api/spaces/{id}", "spaces"),
    ("DELETE", "/api/spaces/{id}", "spaces"),
    ("PUT", "/api/spaces/{id}/agent-edit-mode", "spaces"),
    ("PUT", "/api/spaces/{id}/funding", "spaces"),
    ("GET", "/api/spaces/{id}/budget", "spaces"),
    ("PUT", "/api/spaces/{id}/budget", "spaces"),
    ("POST", "/api/spaces/{id}/archive", "spaces"),
    ("POST", "/api/spaces/{id}/unarchive", "spaces"),
    ("GET", "/api/spaces/{id}/members", "spaces"),
    ("PATCH", "/api/spaces/{id}/members/{userId}", "spaces"),
    ("DELETE", "/api/spaces/{id}/members/{userId}", "spaces"),
    ("GET", "/api/spaces/{id}/invites", "spaces"),
    ("POST", "/api/spaces/{id}/invites", "spaces"),
    ("DELETE", "/api/spaces/{id}/invites/{inviteId}", "spaces"),
    ("GET", "/api/spaces/{id}/activity", "spaces"),
    ("GET", "/api/spaces/{id}/github", "spaces"),
    ("PUT", "/api/spaces/{id}/github", "spaces"),
    ("DELETE", "/api/spaces/{id}/github", "spaces"),
    ("GET", "/api/spaces/{id}/changes", "spaces"),
    (
        "GET",
        "/api/spaces/{id}/changes/{connectionChangeId}",
        "spaces",
    ),
    (
        "POST",
        "/api/spaces/{id}/changes/{connectionChangeId}/decision",
        "spaces",
    ),
    (
        "POST",
        "/api/spaces/{id}/changes/{connectionChangeId}/withdraw",
        "spaces",
    ),
    (
        "POST",
        "/api/spaces/{id}/changes/{connectionChangeId}/resolve",
        "spaces",
    ),
    ("GET", "/api/spaces/{id}/connections", "spaces"),
    ("POST", "/api/spaces/{id}/connections", "spaces"),
    (
        "PATCH",
        "/api/spaces/{id}/connections/{connectionId}",
        "spaces",
    ),
    (
        "DELETE",
        "/api/spaces/{id}/connections/{connectionId}",
        "spaces",
    ),
    (
        "PUT",
        "/api/spaces/{id}/connections/{connectionId}/endpoint",
        "spaces",
    ),
    (
        "GET",
        "/api/spaces/{id}/connections/{connectionId}/tools",
        "spaces",
    ),
    (
        "PUT",
        "/api/spaces/{id}/connections/{connectionId}/tools",
        "spaces",
    ),
    ("GET", "/api/spaces/{id}/file-leases", "spaces"),
    ("POST", "/api/spaces/{id}/file-leases", "spaces"),
    ("DELETE", "/api/spaces/{id}/file-leases", "spaces"),
    ("GET", "/api/invites/{token}", "spaces"),
    ("POST", "/api/invites/{token}/accept", "spaces"),
    ("GET", "/api/spaces/{id}/rooms", "rooms"),
    ("POST", "/api/spaces/{id}/rooms", "rooms"),
    ("PATCH", "/api/spaces/{id}/rooms/{roomId}", "rooms"),
    ("GET", "/api/spaces/{id}/rooms/{roomId}/messages", "rooms"),
    ("POST", "/api/spaces/{id}/rooms/{roomId}/messages", "rooms"),
    ("GET", "/api/spaces/{id}/rooms/{roomId}/mode", "rooms"),
    ("PUT", "/api/spaces/{id}/rooms/{roomId}/mode", "rooms"),
    (
        "PUT",
        "/api/spaces/{id}/rooms/{roomId}/messages/{messageId}/feedback",
        "rooms",
    ),
    ("GET", "/api/spaces/{id}/rooms/{roomId}/members", "rooms"),
    (
        "POST",
        "/api/spaces/{id}/rooms/{roomId}/members/{userId}",
        "rooms",
    ),
    (
        "DELETE",
        "/api/spaces/{id}/rooms/{roomId}/members/{userId}",
        "rooms",
    ),
    ("PATCH", "/api/spaces/{id}/rooms/{roomId}/me", "rooms"),
    ("GET", "/api/spaces/{id}/memory", "rooms"),
    ("POST", "/api/spaces/{id}/memory", "rooms"),
    ("DELETE", "/api/spaces/{id}/memory/{entryId}", "rooms"),
    ("GET", "/api/gateway/status", "gateway"),
    ("GET", "/api/gateway/connections", "gateway"),
    ("GET", "/api/gateway/events/stats", "gateway"),
    ("GET", "/api/gateway/adapters", "gateway"),
    ("GET", "/api/agents", "agents"),
    ("POST", "/api/agents", "agents"),
    ("GET", "/api/agents/activity", "agents"),
    ("GET", "/api/agents/overview", "agents"),
    ("GET", "/api/agents/pulse", "agents"),
    ("GET", "/api/agents/roster", "agents"),
    ("GET", "/api/agents/triggers", "agents"),
    ("POST", "/api/agents/route", "agents"),
    ("GET", "/api/agents/{id}", "agents"),
    ("DELETE", "/api/agents/{id}", "agents"),
    ("GET", "/api/agents/{id}/run", "agents"),
    ("POST", "/api/agents/{id}/message", "agents"),
    ("POST", "/api/agents/{id}/stop", "agents"),
    ("GET", "/api/agents/{id}/events", "agents"),
    ("POST", "/api/chat", "chat"),
    ("GET", "/api/chat/commands", "chat"),
    ("POST", "/api/chat/approve", "chat"),
    ("GET", "/api/chat/approvals/pending", "chat"),
    ("POST", "/api/chat/approvals/{id}/secret", "chat"),
    ("GET", "/api/swarm/nodes", "swarm"),
    ("GET", "/api/swarm/nodes/{id}", "swarm"),
    ("POST", "/api/swarm/nodes/{id}/cancel", "swarm"),
    ("GET", "/api/roles", "roles"),
    ("POST", "/api/roles", "roles"),
    ("PATCH", "/api/roles/{role}", "roles"),
    ("DELETE", "/api/roles/{role}", "roles"),
    ("GET", "/api/tools", "tools"),
    ("GET", "/api/tools/all", "tools"),
    ("GET", "/api/tools/role-map", "tools"),
    ("GET", "/api/tools/permissions", "tools"),
    ("PUT", "/api/tools/permissions", "tools"),
    (
        "DELETE",
        "/api/tools/permissions/{toolId}/{action}",
        "tools",
    ),
    ("POST", "/api/tools/reload", "tools"),
    ("GET", "/api/tools/{id}", "tools"),
    ("GET", "/api/topics", "topics"),
    ("PATCH", "/api/topics/{topic}/config", "topics"),
    ("PUT", "/api/topics/{topic}/binding", "topics"),
    ("POST", "/api/topics/assign-all", "topics"),
    ("GET", "/api/sessions", "sessions"),
    ("POST", "/api/sessions", "sessions"),
    ("GET", "/api/sessions/desk", "sessions"),
    ("GET", "/api/sessions/search", "sessions"),
    ("GET", "/api/sessions/stats/active", "sessions"),
    ("GET", "/api/sessions/{id}", "sessions"),
    ("PATCH", "/api/sessions/{id}", "sessions"),
    ("DELETE", "/api/sessions/{id}", "sessions"),
    ("GET", "/api/sessions/{id}/messages", "sessions"),
    ("POST", "/api/sessions/{id}/complete", "sessions"),
    ("POST", "/api/sessions/{id}/branch", "sessions"),
    ("POST", "/api/sessions/{id}/restart", "sessions"),
    ("GET", "/api/sessions/{id}/plan", "sessions"),
    ("POST", "/api/sessions/{id}/plan/feedback", "sessions"),
    ("GET", "/api/sessions/{id}/learning", "sessions"),
    ("POST", "/api/sessions/{id}/learning", "sessions"),
    ("GET", "/api/sessions/{id}/monitors", "sessions"),
    ("POST", "/api/sessions/{id}/monitors/events", "sessions"),
    (
        "POST",
        "/api/sessions/{id}/monitors/{monitorId}/control",
        "sessions",
    ),
    ("GET", "/api/sessions/{id}/model-controls", "sessions"),
    ("PUT", "/api/sessions/{id}/model-controls", "sessions"),
    (
        "GET",
        "/api/sessions/{id}/model-controls/catalog",
        "sessions",
    ),
    ("GET", "/api/sessions/{id}/context", "sessions"),
    (
        "GET",
        "/api/sessions/{id}/execution-environment",
        "sessions",
    ),
    (
        "PUT",
        "/api/sessions/{id}/execution-environment",
        "sessions",
    ),
    ("GET", "/api/sessions/{id}/files", "sessions"),
    ("PUT", "/api/sessions/{id}/files", "sessions"),
    ("GET", "/api/sessions/{id}/files/access", "sessions"),
    ("GET", "/api/sessions/{id}/changes", "sessions"),
    ("GET", "/api/sessions/{id}/changes/diff", "sessions"),
    ("POST", "/api/sessions/{id}/attachments", "sessions"),
    ("GET", "/api/sessions/{id}/distill-nudge", "sessions"),
    ("GET", "/api/sessions/{id}/self-changes", "sessions"),
    (
        "POST",
        "/api/sessions/{id}/self-changes/{changeId}/undo",
        "sessions",
    ),
    (
        "POST",
        "/api/sessions/{id}/distill-nudge/{messageId}",
        "sessions",
    ),
    ("GET", "/api/sessions/{id}/inline-ui/{blockId}", "sessions"),
    ("GET", "/api/sessions/{id}/apps/{appId}", "sessions"),
    ("POST", "/api/sessions/{id}/apps/{appId}/call", "sessions"),
    (
        "POST",
        "/api/sessions/{id}/inline-ui/{blockId}/promote",
        "sessions",
    ),
    ("POST", "/api/voice/transcribe", "voice"),
    ("POST", "/api/voice/speak", "voice"),
    ("GET", "/api/voice/voices", "voice"),
    ("POST", "/api/voice/profiles/active", "voice"),
    ("PUT", "/api/voice/profiles/{name}", "voice"),
    ("DELETE", "/api/voice/profiles/{name}", "voice"),
    ("GET", "/api/voice/profiles/{name}/clip", "voice"),
    ("GET", "/api/voice/status", "voice"),
    ("GET", "/api/voice/engines", "voice"),
    ("POST", "/api/voice/engines/use", "voice"),
    ("POST", "/api/voice/engines/server", "voice"),
    ("POST", "/api/voice/engines/install", "voice"),
    ("PATCH", "/api/voice/engines/{name}", "voice"),
    ("DELETE", "/api/voice/engines/{name}", "voice"),
    ("GET", "/api/voice/webhook/audio/{id}", "voice"),
    ("POST", "/api/voice/webhook/{provider}", "voice"),
    ("POST", "/api/voice/webhook/{provider}/status", "voice"),
    ("GET", "/api/voice/calls", "voice"),
    ("GET", "/api/voice/telephony/health", "voice"),
    ("GET", "/api/artifacts", "artifacts"),
    ("POST", "/api/artifacts", "artifacts"),
    ("GET", "/api/artifacts/_meta", "artifacts"),
    ("GET", "/api/artifacts/spec/{slugOrId}", "artifacts"),
    ("GET", "/api/artifacts/{id}", "artifacts"),
    ("PUT", "/api/artifacts/{id}", "artifacts"),
    ("DELETE", "/api/artifacts/{id}", "artifacts"),
    ("GET", "/api/artifacts/{id}/versions", "artifacts"),
    (
        "POST",
        "/api/artifacts/{id}/versions/{versionId}/restore",
        "artifacts",
    ),
    ("GET", "/api/artifacts/{id}/data-sources", "artifacts"),
    ("POST", "/api/artifacts/{id}/data-sources", "artifacts"),
    (
        "DELETE",
        "/api/artifacts/{id}/data-sources/{sourceId}",
        "artifacts",
    ),
    ("GET", "/api/artifacts/{id}/data/{sourceName}", "artifacts"),
    ("POST", "/api/artifacts/{id}/refresh", "artifacts"),
    ("GET", "/api/artifacts/{id}/agent-refresh", "artifacts"),
    ("PUT", "/api/artifacts/{id}/agent-refresh", "artifacts"),
    ("POST", "/api/artifacts/{id}/agent-refresh/run", "artifacts"),
    ("GET", "/api/artifacts/{id}/share-links", "artifacts"),
    ("POST", "/api/artifacts/{id}/share-links", "artifacts"),
    (
        "DELETE",
        "/api/artifacts/{id}/share-links/{linkId}",
        "artifacts",
    ),
    ("GET", "/api/artifacts/{id}/feed.rss", "artifacts"),
    ("GET", "/api/pipelines", "pipelines"),
    ("POST", "/api/pipelines", "pipelines"),
    ("GET", "/api/pipelines/types", "pipelines"),
    ("GET", "/api/pipelines/templates", "pipelines"),
    ("POST", "/api/pipelines/templates", "pipelines"),
    ("POST", "/api/pipelines/templates/import", "pipelines"),
    ("PUT", "/api/pipelines/templates/{id}", "pipelines"),
    ("DELETE", "/api/pipelines/templates/{id}", "pipelines"),
    ("GET", "/api/pipelines/templates/{id}/export", "pipelines"),
    ("GET", "/api/pipelines/{id}", "pipelines"),
    ("POST", "/api/pipelines/{id}/approve/{stageId}", "pipelines"),
    ("GET", "/api/pipelines/{id}/plan", "pipelines"),
    ("POST", "/api/pipelines/{id}/plan", "pipelines"),
    ("PATCH", "/api/pipelines/{id}/plan/{itemId}", "pipelines"),
    ("DELETE", "/api/pipelines/{id}/plan/{itemId}", "pipelines"),
    ("PATCH", "/api/pipelines/{id}/settings", "pipelines"),
    ("GET", "/api/pipelines/{id}/checkpoints", "pipelines"),
    (
        "PATCH",
        "/api/pipelines/{id}/checkpoints/{seq}",
        "pipelines",
    ),
    ("POST", "/api/pipelines/{id}/pause", "pipelines"),
    ("POST", "/api/pipelines/{id}/resume", "pipelines"),
    ("PUT", "/api/pipelines/{id}/permission-profile", "pipelines"),
    ("POST", "/api/pipelines/{id}/stop", "pipelines"),
    ("GET", "/a/{slug}", "a"),
    ("GET", "/a/{slug}/embed", "a"),
    ("GET", "/a/{slug}/export/{exportId}", "a"),
    ("GET", "/a/{slug}/data/{sourceName}", "a"),
    ("GET", "/__artifacts__/a/{slug}", "__artifacts__"),
    ("GET", "/__artifacts__/a/{slug}/embed", "__artifacts__"),
    (
        "GET",
        "/__artifacts__/a/{slug}/export/{exportId}",
        "__artifacts__",
    ),
    (
        "GET",
        "/__artifacts__/a/{slug}/data/{sourceName}",
        "__artifacts__",
    ),
];

/// The API routes of the cutover groups (c9764a53), served behind the
/// pipeline like the native routes.
#[allow(clippy::too_many_lines)] // one block per dark group
fn dark_api_routes(state: &AppState) -> Vec<(&'static str, MethodRouter<Arc<AppState>>)> {
    let mut dark_api: Vec<(&'static str, MethodRouter<Arc<AppState>>)> = vec![];
    if state.native.is_some() && state.is_dark("spaces") {
        use routes::space_changes as ch;
        use routes::space_connections as sc;
        use routes::spaces as s;
        dark_api.extend([
            ("/api/spaces", get(s::list).post(s::create)),
            (
                "/api/spaces/{id}",
                get(s::get_one).patch(s::rename).delete(s::purge),
            ),
            ("/api/spaces/{id}/agent-edit-mode", put(s::agent_edit_mode)),
            ("/api/spaces/{id}/funding", put(s::funding)),
            ("/api/spaces/{id}/budget", get(s::budget).put(s::set_budget)),
            ("/api/spaces/{id}/archive", post(s::archive)),
            ("/api/spaces/{id}/unarchive", post(s::unarchive)),
            ("/api/spaces/{id}/members", get(s::members)),
            (
                "/api/spaces/{id}/members/{userId}",
                patch(s::set_role).delete(s::remove_member),
            ),
            (
                "/api/spaces/{id}/invites",
                get(s::invites).post(s::create_invite),
            ),
            (
                "/api/spaces/{id}/invites/{inviteId}",
                delete(s::revoke_invite),
            ),
            ("/api/spaces/{id}/activity", get(s::activity)),
            (
                "/api/spaces/{id}/github",
                get(s::github).put(s::set_github).delete(s::remove_github),
            ),
            (
                "/api/spaces/{id}/connections",
                get(sc::list).post(sc::create),
            ),
            (
                "/api/spaces/{id}/connections/{connectionId}",
                patch(sc::update).delete(sc::remove),
            ),
            (
                "/api/spaces/{id}/connections/{connectionId}/endpoint",
                put(sc::set_endpoint),
            ),
            (
                "/api/spaces/{id}/connections/{connectionId}/tools",
                get(sc::tools).put(sc::release),
            ),
            ("/api/spaces/{id}/changes", get(ch::list)),
            (
                "/api/spaces/{id}/changes/{connectionChangeId}",
                get(ch::get_one),
            ),
            (
                "/api/spaces/{id}/changes/{connectionChangeId}/decision",
                post(ch::decide),
            ),
            (
                "/api/spaces/{id}/changes/{connectionChangeId}/withdraw",
                post(ch::withdraw),
            ),
            (
                "/api/spaces/{id}/changes/{connectionChangeId}/resolve",
                post(ch::resolve),
            ),
            (
                "/api/spaces/{id}/file-leases",
                get(s::file_leases)
                    .post(s::take_lease)
                    .delete(s::release_lease),
            ),
            ("/api/invites/{token}", get(s::preview_invite)),
            ("/api/invites/{token}/accept", post(s::accept_invite)),
        ]);
    }
    if state.native.is_some() && state.is_dark("rooms") {
        use routes::rooms as r;
        dark_api.extend([
            ("/api/spaces/{id}/rooms", get(r::list).post(r::create)),
            ("/api/spaces/{id}/rooms/{roomId}", patch(r::update)),
            (
                "/api/spaces/{id}/rooms/{roomId}/messages",
                get(r::messages).post(r::post),
            ),
            (
                "/api/spaces/{id}/rooms/{roomId}/mode",
                get(r::mode).put(r::set_mode),
            ),
            (
                "/api/spaces/{id}/rooms/{roomId}/messages/{messageId}/feedback",
                put(r::feedback),
            ),
            ("/api/spaces/{id}/rooms/{roomId}/members", get(r::members)),
            (
                "/api/spaces/{id}/rooms/{roomId}/members/{userId}",
                post(r::add_member).delete(r::remove_member),
            ),
            ("/api/spaces/{id}/rooms/{roomId}/me", patch(r::me)),
            (
                "/api/spaces/{id}/memory",
                get(r::memory).post(r::add_memory),
            ),
            (
                "/api/spaces/{id}/memory/{entryId}",
                delete(r::retract_memory),
            ),
        ]);
    }
    if state.native.is_some() && state.is_dark("gateway") {
        use routes::gateway_routes as g;
        dark_api.extend([
            ("/api/gateway/status", get(g::status)),
            ("/api/gateway/connections", get(g::connections)),
            ("/api/gateway/events/stats", get(g::event_stats)),
            ("/api/gateway/adapters", get(g::adapters)),
        ]);
    }
    if state.native.is_some() && state.is_dark("voice") {
        dark_api.extend(routes::voice::api_routes());
    }
    if state.native.is_some() && state.is_dark("artifacts") {
        dark_api.extend(routes::artifacts::api_routes());
    }
    // The hosted pages, at both mounts (`a`, `__artifacts__`).
    if state.native.is_some() && state.is_dark("a") {
        dark_api.extend(routes::artifact_pages::routes("/a"));
    }
    if state.native.is_some() && state.is_dark("__artifacts__") {
        dark_api.extend(routes::artifact_pages::routes("/__artifacts__/a"));
    }
    if state.native.is_some() && state.is_dark("pipelines") {
        dark_api.extend(routes::pipelines::api_routes());
    }
    if state.native.is_some() && state.agents.get().is_some() && state.is_dark("agents") {
        use routes::agents as a;
        use routes::agents_views as v;
        dark_api.extend([
            ("/api/agents", get(a::list).post(a::spawn)),
            ("/api/agents/activity", get(v::activity)),
            ("/api/agents/overview", get(v::overview)),
            ("/api/agents/pulse", get(v::pulse)),
            ("/api/agents/roster", get(v::roster)),
            ("/api/agents/triggers", get(v::triggers)),
            ("/api/agents/route", post(a::route)),
            ("/api/agents/{id}", get(a::get_one).delete(a::remove)),
            ("/api/agents/{id}/run", get(v::run_detail)),
            ("/api/agents/{id}/message", post(a::message)),
            ("/api/agents/{id}/stop", post(a::stop)),
            ("/api/agents/{id}/events", get(a::events)),
        ]);
    }
    if state.native.is_some() && state.agents.get().is_some() && state.is_dark("chat") {
        use routes::chat as c;
        dark_api.extend([
            ("/api/chat", post(c::chat)),
            ("/api/chat/commands", get(c::commands)),
            ("/api/chat/approve", post(c::approve)),
            ("/api/chat/approvals/pending", get(c::pending)),
            (
                "/api/chat/approvals/{id}/secret",
                post(secret_requests::provide),
            ),
        ]);
    }
    if state.native.is_some() && state.is_dark("swarm") {
        use routes::swarm as s;
        dark_api.extend([
            ("/api/swarm/nodes", get(s::list)),
            ("/api/swarm/nodes/{id}", get(s::get_one)),
            ("/api/swarm/nodes/{id}/cancel", post(s::cancel)),
        ]);
    }
    if state.native.is_some() && state.is_dark("roles") {
        use routes::roles as r;
        dark_api.extend([
            ("/api/roles", get(r::list_roles).post(r::create)),
            ("/api/roles/{role}", patch(r::update).delete(r::remove)),
        ]);
    }
    if state.native.is_some() && state.is_dark("tools") {
        use routes::tool_registry as t;
        dark_api.extend([
            ("/api/tools", get(t::list)),
            ("/api/tools/all", get(t::list_all)),
            ("/api/tools/role-map", get(t::role_map)),
            (
                "/api/tools/permissions",
                get(t::permissions).put(t::set_permission),
            ),
            (
                "/api/tools/permissions/{toolId}/{action}",
                delete(t::delete_permission),
            ),
            ("/api/tools/reload", post(t::reload)),
            ("/api/tools/{id}", get(t::get_one)),
        ]);
    }
    if state.native.is_some() && state.is_dark("topics") {
        use routes::topics as t;
        dark_api.extend([
            ("/api/topics", get(t::list)),
            ("/api/topics/{topic}/config", patch(t::set_config)),
            ("/api/topics/{topic}/binding", put(t::set_binding)),
            ("/api/topics/assign-all", post(t::assign_all)),
        ]);
    }
    if state.native.is_some() && state.is_dark("sessions") {
        use routes::sessions as s;
        // Node sets no body limit; axum's 2 MiB default would refuse uploads Node takes.
        dark_api.extend(
            [
                ("/api/sessions", get(s::list).post(s::create)),
                ("/api/sessions/desk", get(s::desk)),
                ("/api/sessions/search", get(s::search)),
                ("/api/sessions/stats/active", get(s::stats_active)),
                (
                    "/api/sessions/{id}",
                    get(s::get_one).patch(s::update).delete(s::delete),
                ),
                ("/api/sessions/{id}/messages", get(s::messages)),
                ("/api/sessions/{id}/complete", post(s::complete)),
                ("/api/sessions/{id}/branch", post(s::branch)),
                ("/api/sessions/{id}/restart", post(s::restart)),
                ("/api/sessions/{id}/plan", get(s::plan)),
                ("/api/sessions/{id}/plan/feedback", post(s::plan_feedback)),
                (
                    "/api/sessions/{id}/learning",
                    get(s::learning).post(s::start_learning),
                ),
                ("/api/sessions/{id}/monitors", get(s::monitors)),
                ("/api/sessions/{id}/monitors/events", post(s::monitor_event)),
                (
                    "/api/sessions/{id}/monitors/{monitorId}/control",
                    post(s::monitor_control),
                ),
                (
                    "/api/sessions/{id}/model-controls",
                    get(s::model_controls).put(s::set_model_controls),
                ),
                (
                    "/api/sessions/{id}/model-controls/catalog",
                    get(s::model_catalog),
                ),
                ("/api/sessions/{id}/context", get(s::context)),
                (
                    "/api/sessions/{id}/execution-environment",
                    get(s::execution_environment).put(s::set_execution_environment),
                ),
                (
                    "/api/sessions/{id}/files",
                    get(s::read_file).put(s::write_file),
                ),
                ("/api/sessions/{id}/files/access", get(s::check_file_access)),
                ("/api/sessions/{id}/changes", get(s::changes)),
                ("/api/sessions/{id}/changes/diff", get(s::change_diff)),
                ("/api/sessions/{id}/attachments", post(s::attachments)),
                ("/api/sessions/{id}/distill-nudge", get(s::distill_nudge)),
                (
                    "/api/sessions/{id}/self-changes",
                    get(crate::self_changes::list),
                ),
                (
                    "/api/sessions/{id}/self-changes/{changeId}/undo",
                    post(crate::self_changes::undo),
                ),
                (
                    "/api/sessions/{id}/distill-nudge/{messageId}",
                    post(s::distill_decide),
                ),
                ("/api/sessions/{id}/inline-ui/{blockId}", get(s::inline_ui)),
                ("/api/sessions/{id}/apps/{appId}", get(s::mcp_app)),
                (
                    "/api/sessions/{id}/apps/{appId}/call",
                    post(s::mcp_app_call),
                ),
                (
                    "/api/sessions/{id}/inline-ui/{blockId}/promote",
                    post(s::inline_ui_promote),
                ),
            ]
            .map(|(path, r)| {
                (
                    path,
                    r.layer(axum::extract::DefaultBodyLimit::max(
                        routes::voice::NODE_BODY_LIMIT,
                    )),
                )
            }),
        );
    }
    dark_api
}

/// Node reads any body up to its string limit, and so does `hand_over`;
/// a handler's `Bytes` extractor must not refuse one above axum's 2 MiB.
fn node_body_limit() -> axum::extract::DefaultBodyLimit {
    axum::extract::DefaultBodyLimit::max(routes::voice::NODE_BODY_LIMIT)
}

/// The plugin route groups' prefixes: none of their requests reaches Node.
const PLUGIN_PREFIXES: &[&str] = &[
    "/api/plugins",
    "/api/plugin-packages",
    "/api/plugin-host",
    "/api/plugin-ui",
];

/// Whether `path` lies under one of [`PLUGIN_PREFIXES`] (whole segments).
fn is_plugin_path(path: &str) -> bool {
    PLUGIN_PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// A CORS preflight on an `/api` or `/v1` path: Node's cors hook answers it
/// before any route matches, so it never reaches Node (D14). Root artifact
/// pages (`/a/...`) keep Node's subdomain rule.
fn is_api_preflight(req: &Request) -> bool {
    let path = req.uri().path();
    req.method() == Method::OPTIONS
        && (path == "/api"
            || path == "/v1"
            || path.starts_with("/api/")
            || path.starts_with("/v1/"))
}

async fn native_miss(miss: MethodRouter, req: Request) -> Response {
    match tower::ServiceExt::oneshot(miss, req).await {
        Ok(res) => res,
        Err(never) => match never {},
    }
}

/// Not a native route: the built web app if it has the file, else Node's
/// `{"error":"Not found"}` 404 through the request pipeline (D14).
async fn fallback(
    State(state): State<Arc<AppState>>,
    miss: MethodRouter,
    req: Request,
) -> Response {
    let req = match pipeline::fallback_host(&state, req).await {
        Ok(req) => req,
        Err(res) => return res,
    };
    // As the app's router matches it: any case, with or without a slash.
    let guest = req
        .uri()
        .path()
        .trim_end_matches('/')
        .eq_ignore_ascii_case("/guest");
    if let Some(dir) = &state.web_dist
        && web::eligible(&req)
        && let Some(mut res) = web::serve(dir, &req).await
    {
        if guest {
            // The page of a guest link (`routes::guest_links`): not for search
            // engines, it names itself to nobody and no page frames it.
            for (name, value) in [
                ("x-robots-tag", "noindex, nofollow"),
                ("referrer-policy", "no-referrer"),
                ("x-frame-options", "DENY"),
            ] {
                res.headers_mut()
                    .insert(name, axum::http::HeaderValue::from_static(value));
            }
        }
        res.extensions_mut().insert(RouteKind::Static);
        return res;
    }
    native_miss(miss, req).await
}

/// Counts every response by route kind and status; handlers tag non-native
/// responses with a [`RouteKind`] extension.
async fn track(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    use tracing::Instrument as _;
    let started = Instant::now();
    let span = server_span(&req);
    let res = match &span {
        Some(span) => next.run(req).instrument(span.clone()).await,
        None => next.run(req).await,
    };
    if let Some(span) = &span {
        octipus_core::telemetry::record_server_status(span, res.status().as_u16());
    }
    let kind = res
        .extensions()
        .get::<RouteKind>()
        .copied()
        .unwrap_or(RouteKind::Native)
        .label();
    let m = &state.metrics;
    m.duration
        .with_label_values(&[kind])
        .observe(started.elapsed().as_secs_f64());
    m.requests
        .with_label_values(&[kind, res.status().as_str()])
        .inc();
    res
}

/// The `<METHOD> <route>` span of an application request: not for health
/// checks, metrics scrapes or the web app's files. The route is the matched
/// template, written as Node wrote it (`/api/invites/:token`); an unmatched
/// request records its redacted path. `None` while tracing is off.
fn server_span(req: &Request) -> Option<tracing::Span> {
    let path = req.uri().path();
    if untraced(path) || !is_backend_path(path) {
        return None;
    }
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| node_route(m.as_str()));
    let span = octipus_core::telemetry::http_server(
        req.method().as_str(),
        route.as_deref(),
        path,
        req.uri().scheme_str().unwrap_or("http"),
    );
    if span.is_disabled() {
        return None;
    }
    let traceparent = req
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok());
    telemetry::inbound(&span, traceparent);
    Some(span)
}

/// Health checks and metrics scrapes, under `/api` or not (Node's
/// `UNTRACED_PATH`).
fn untraced(path: &str) -> bool {
    let rest = path.strip_prefix("/api").unwrap_or(path);
    ["/health", "/metrics"].iter().any(|p| {
        rest.strip_prefix(p)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
}

/// An axum route template as Node wrote it: `{id}` → `:id`, `{*rest}` → `*`.
fn node_route(template: &str) -> String {
    template
        .split('/')
        .map(
            |segment| match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) if name.starts_with('*') => "*".to_owned(),
                Some(name) => format!(":{name}"),
                None => segment.to_owned(),
            },
        )
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_and_metrics_are_not_traced() {
        for path in [
            "/health",
            "/api/health",
            "/api/health/channels",
            "/metrics",
            "/api/metrics",
        ] {
            assert!(untraced(path), "{path}");
        }
        for path in [
            "/api/healthy",
            "/api/chat",
            "/metricsx",
            "/api/sessions/health",
        ] {
            assert!(!untraced(path), "{path}");
        }
    }

    #[test]
    fn route_templates_are_written_as_node_wrote_them() {
        assert_eq!(node_route("/api/invites/{token}"), "/api/invites/:token");
        assert_eq!(node_route("/a/{slug}/{*rest}"), "/a/:slug/*");
        assert_eq!(node_route("/api/health"), "/api/health");
    }

    #[test]
    fn backend_prefixes_match_whole_segments() {
        for path in [
            "/api",
            "/api/",
            "/api/health",
            "/v1/chat/completions",
            "/a/slug",
            "/__artifacts__/a/x",
            "/octipus-artifact-client.js",
            "/gateway",
            "/federation",
            "/ws/browser-bridge",
        ] {
            assert!(is_backend_path(path), "{path}");
        }
        for path in [
            "/",
            "/assets/app.js",
            "/apix",
            "/v10",
            "/octipus-artifact-client.json",
            "/gateways",
            "/login",
        ] {
            assert!(!is_backend_path(path), "{path}");
        }
    }

    /// Every method each [`dark_api_routes`] path mounts natively equals
    /// [`CUTOVER_ROUTES`]. Reads the methods from `MethodRouter`'s `Debug`
    /// (`get: None` when unset), the only place axum exposes them.
    #[tokio::test]
    #[allow(clippy::unwrap_used)] // test: a panic fails it
    async fn cutover_table_matches_the_mounted_routes() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://x@127.0.0.1:1/x")
            .unwrap();
        let state = Arc::new(AppState::new(None, None).unwrap().with_native(
            pipeline::Native::new(pool, octipus_core::config::Env::new()),
        ));
        // Builds the agent host the `agents` and `chat` blocks need.
        let _ = router(Arc::clone(&state));
        // The socket's chat frames run through that host's service.
        assert!(state.gateway_handler().and_then(|d| d.chat()).is_some());
        // `GET /api/gateway/events/stats` counts what Node's boot leaves on
        // its bus: the narration bridge (3) and the monitors' `*` (here the
        // socket fan-out's `*`).
        let bus = state.gateway().unwrap().hub().bus().stats();
        assert_eq!(bus.active_subscriptions, 4);
        let mut mounted: Vec<(String, String)> = vec![];
        for (path, handler) in dark_api_routes(&state) {
            let debug = format!("{handler:?}");
            for method in ["get", "delete", "patch", "post", "put"] {
                let upper = method.to_uppercase();
                if !debug.contains(&format!("{method}: None")) {
                    mounted.push((upper, path.to_owned()));
                }
            }
        }
        let mut table: Vec<(String, String)> = CUTOVER_ROUTES
            .iter()
            .filter(|(_, path, _)| !is_socket(path))
            .map(|(m, p, _)| ((*m).to_owned(), (*p).to_owned()))
            .collect();
        mounted.sort();
        table.sort();
        assert_eq!(mounted, table);
    }

    fn is_socket(path: &str) -> bool {
        matches!(
            path,
            "/gateway" | "/ws/browser-bridge" | "/voice" | "/voice/media/{provider}"
        )
    }
}
