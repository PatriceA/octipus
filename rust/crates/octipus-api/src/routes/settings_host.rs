//! The host-bound routes of `/api/settings` (src/api/routes/settings.ts):
//! the egress status, execution environments, the companion maintenance
//! runtime and approved CLI tools. They read the host (PATH, kubeconfig
//! files, `realpath`, the sandbox runners) and parse owner profiles
//! ([`crate::host_schema`]); writes go through `SettingsService.update` /
//! `set` ([`Ctx::update`], [`Ctx::store`]).
//!
//! The two probes that run programs in a runtime (`checkEnvironmentReadiness`
//! and the maintenance write probe) are in [`probe`]. Node keeps
//! ([`to_node`]) only bodies that are not plain JSON of the route's shape.

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::settings::{ADMIN_REQUIRED, Ctx, body, ctx, json_body};

#[path = "settings_probe.rs"]
pub(crate) mod probe;
use crate::AppState;
use crate::host_schema;
use crate::pipeline::{Failure, Principal, Reply};

const ENVIRONMENTS: &str = "security.executionEnvironments";
const COMPANION: &str = "security.companionMaintenance";
const CLI_RUNTIMES: &str = "security.cliRuntimes";
const CLI_KUBECONFIGS: &str = "security.cliKubeconfigs";
const SCOPE_READ: &str = "api:read";
const SCOPE_ADMIN: &str = "api:admin";
const KUBECONFIG_REFUSED: &str = "Could not select kubeconfig. Choose a readable, complete kubeconfig with embedded credentials and certificate data.";
const COMPANION_REFUSED: &str = "Choose valid existing directories and runtime options";
const COMPANION_UNAVAILABLE: &str =
    "Maintenance runtime is unavailable; check saved scope and host prerequisites";

// ── hand-over ────────────────────────────────────────────────────────────

/// Whether Node answers this request (`segments`: the path after
/// `/api/settings`, split). Anything that is not one of the twelve routes
/// with a body of its shape goes to Node.
pub(crate) fn to_node(
    method: &Method,
    segments: &[&str],
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    let object = || matches!(json_body(headers, body), Some(Value::Object(_)));
    let path_body = |nullable: bool| match json_body(headers, body) {
        Some(Value::Object(b)) => {
            b.len() == 1
                && match b.get("path") {
                    Some(Value::String(_)) => true,
                    Some(Value::Null) => nullable,
                    _ => false,
                }
        }
        _ => false,
    };
    match (method.as_str(), segments) {
        ("GET", ["execution-environments" | "companion-maintenance" | "cli-tools"])
        | ("DELETE", ["execution-environments" | "cli-tools", _])
        | ("POST", ["companion-maintenance", "test"]) => false,
        ("PUT", ["execution-environments", _] | ["companion-maintenance"]) => !object(),
        ("PUT", ["cli-tools-kubeconfig"]) => !path_body(true),
        ("PUT", ["cli-tools", _]) => !path_body(false),
        ("POST", ["execution-environments", _, "test"]) => !matches!(
            json_body(headers, body),
            Some(Value::Object(b)) if b.iter().all(|(k, v)| {
                k == "command" && v.as_str().is_some_and(|c| c.encode_utf16().count() <= 4000)
            })
        ),
        _ => true,
    }
}

// ── guards ───────────────────────────────────────────────────────────────

fn forbidden() -> Reply {
    Reply::status(StatusCode::FORBIDDEN, json!({ "error": ADMIN_REQUIRED }))
}

fn bad_request(error: impl Into<Value>) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": error.into() }))
}

/// `user?.isAdmin && requireScope(principal, scope)` (`scopesSatisfy`); the
/// admin's id.
fn admin<'a>(p: &'a Principal, scope: Option<&str>) -> Option<&'a str> {
    let u = p.user.as_ref().filter(|u| u.is_admin)?;
    let scoped = scope
        .is_none_or(|s| u.scopes.is_empty() || u.scopes.iter().any(|g| g == SCOPE_ADMIN || g == s));
    scoped.then_some(u.id.as_str())
}

/// A stored list (`?? []`).
fn list(v: Value) -> Value {
    if v.is_null() { json!([]) } else { v }
}

fn entries(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

// ── GET /egress ──────────────────────────────────────────────────────────

const UNJUDGED: &[(&str, &str, &str)] = &[
    (
        "docker",
        "compose_project, start_container, build_image, exec_command",
        "containers and image builds use the Docker daemon's network, not Octipus's",
    ),
    (
        "browser-ext",
        "navigate, new_tab, evaluate, click, press_key, fill, select, drag, fill_login",
        "drives the user's own browser, whose requests do not pass through Octipus",
    ),
    (
        "mcp_admin",
        "mcp_add_server",
        "an added MCP server is its own process with its own network",
    ),
    (
        "test_container",
        "run",
        "the test container runs on Docker's bridge network, not through Octipus",
    ),
];
const UNJUDGED_CLI_NATIVE_TOOLS: &str =
    "CLI-agent models with vendor-native tools (shell, web fetch inside the vendor CLI)";

/// `activeSandboxRunner` on Linux: the first runner binary that exists.
// ponytail: Linux runners only (no sandbox-exec/AppContainer), probed per
// request where Node caches the first answer; add both with the macOS and
// Windows builds.
fn sandbox_runner(mode: &str) -> Option<&'static str> {
    if mode == "off" {
        return None;
    }
    [("bwrap", "bwrap"), ("firejail", "firejail")]
        .into_iter()
        .find(|(_, bin)| {
            ["/usr/bin", "/usr/local/bin", "/bin"]
                .iter()
                .any(|d| FsPath::new(&format!("{d}/{bin}")).exists())
        })
        .map(|(r, _)| r)
}

fn policy_scopes(policy: &Value) -> Vec<&Value> {
    ["tools", "roles"]
        .iter()
        .filter_map(|k| policy.get(k).and_then(Value::as_object))
        .flat_map(Map::values)
        .collect()
}

/// `egressPolicyActive(policy)`: a deny default, required enforcement, or
/// any rule (or deny default) in a tool or role scope.
pub(crate) fn egress_policy_active(policy: &Value) -> bool {
    let rules = |v: &Value| v.get("rules").and_then(Value::as_array).map_or(0, Vec::len);
    str_of(policy, "default") == Some("deny")
        || policy.get("requireEnforcement") == Some(&Value::Bool(true))
        || rules(policy) > 0
        || policy_scopes(policy)
            .iter()
            .any(|s| rules(s) > 0 || str_of(s, "default") == Some("deny"))
}

/// `GET /api/settings/egress`: `egressEnforcementStatus()`.
pub(crate) async fn egress(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if admin(&p, Some(SCOPE_READ)).is_none() {
        return Ok(forbidden());
    }
    let c = ctx(&state).await?;
    let policy = c.get("security.egressPolicy").await?;
    let default = str_of(&policy, "default").unwrap_or("allow");
    let require = policy
        .get("requireEnforcement")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rules = |v: &Value| v.get("rules").and_then(Value::as_array).map_or(0, Vec::len);
    let scopes = policy_scopes(&policy);
    let active = egress_policy_active(&policy);
    let rule_count = rules(&policy) + scopes.iter().map(|s| rules(s)).sum::<usize>();

    let mode = match c.get("security.shellSandbox").await?.as_str() {
        Some(m @ ("auto" | "required")) => m.to_owned(),
        _ => "off".to_owned(),
    };
    let runner = sandbox_runner(&mode);
    let (shell_enforced, shell_detail) = if !active {
        (false, "No egress policy is configured: shell commands that ask for network get it unrestricted (inside the sandbox when one is on).".to_owned())
    } else if let Some(r) = runner {
        (
            true,
            format!(
                "Shell commands run under {r} in a network namespace whose only way out is the egress proxy; commands without network get none."
            ),
        )
    } else if require {
        (false, "No process sandbox confines shell commands here, and requireEnforcement is set: shell commands are refused.".to_owned())
    } else {
        (false, "NOT enforced: no process sandbox confines shell commands here, so they keep the host network. They get HTTP(S)_PROXY pointing at the egress proxy, which only well-behaved HTTP clients honour. Set security.shellSandbox to auto or required with bwrap or firejail installed, or set requireEnforcement.".to_owned())
    };
    let shell_enforcement = if shell_enforced {
        "enforced"
    } else if require {
        "refused"
    } else {
        "advisory"
    };
    let uncovered = |path: String, why: &str| {
        if require {
            json!({ "path": path, "enforcement": "refused", "detail": format!("Refused under requireEnforcement: {why}.") })
        } else {
            json!({ "path": path, "enforcement": "not covered", "detail": format!("NOT judged by the policy: {why}.") })
        }
    };
    let mut paths = vec![
        json!({ "path": "web fetch (websearch page schema, vision, artifact data sources and collectors, plugin web:read; every redirect hop)", "enforcement": "enforced", "detail": "Judged on the canonical host before it is resolved and on the resolved addresses the connection is pinned to; private addresses refused." }),
        json!({ "path": "browser pages (browser, websearch search and fetch_page, visual)", "enforcement": "enforced", "detail": "The browser context is routed through an egress proxy: every request (redirect hops, sub-resources, scripts, clicks) is judged before it is sent. Not through it: WebRTC and the browser's DNS prefetch." }),
        json!({ "path": "shell commands", "enforcement": shell_enforcement, "detail": shell_detail }),
        json!({ "path": "git clone/pull/push, github repo_clone", "enforcement": "partial", "detail": "The remote URL git will use (insteadOf applied) is judged with its addresses before git starts; what git then does (HTTP redirects, submodules, LFS) is not." }),
        json!({ "path": "plugin packages (declared network hosts)", "enforcement": "enforced", "detail": "Applied on top of the manifest in the package egress proxy; where a package runs unsandboxed the proxy itself is advisory (see the package status)." }),
    ];
    paths.extend(
        UNJUDGED
            .iter()
            .map(|(tool, actions, why)| uncovered(format!("{tool}: {actions}"), why)),
    );
    paths.push(uncovered(
        UNJUDGED_CLI_NATIVE_TOOLS.to_owned(),
        "their tools run inside the vendor CLI process",
    ));
    paths.push(json!({ "path": "github tool API calls, websearch through SearXNG, connections tool requests, plugin host collector fetches, operator-configured MCP servers, SSH execution environments", "enforcement": "not covered", "detail": "Fixed or operator/user-configured destinations (the GitHub API, your SearXNG, a configured connection's approved origin, an approved repository's remotes, servers you configured, a remote host's own network), not judged by the tool policy." }));
    if !active {
        for p in &mut paths {
            let detail = str_of(p, "detail").unwrap_or_default().to_owned();
            p["enforcement"] = "not applicable".into();
            p["detail"] = format!("No egress policy is configured. When one is: {detail}").into();
        }
    }
    Ok(Reply::ok(json!({
        "active": active,
        "default": default,
        "ruleCount": rule_count,
        "requireEnforcement": require,
        "paths": paths,
    })))
}

// ── execution environments ───────────────────────────────────────────────

/// `getVault().list(userId)` as these routes read it: user-scope rows.
struct Secret {
    name: String,
    credential_type: String,
    allowed_tools: Option<Vec<String>>,
    allowed_agents: Option<Vec<String>>,
    workspace_id: Option<String>,
}

impl Secret {
    /// Not restricted to agents, and open to `execution-environment`.
    fn runtime_allowed(&self) -> bool {
        self.allowed_agents.as_ref().is_none_or(Vec::is_empty)
            && self
                .allowed_tools
                .as_ref()
                .is_none_or(|t| t.is_empty() || t.iter().any(|t| t == "execution-environment"))
    }
}

async fn secrets(c: &Ctx<'_>, user: &str) -> Result<Vec<Secret>, Failure> {
    type Row = (
        String,
        String,
        Option<Vec<String>>,
        Option<Vec<String>>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT name, credential_type::text, allowed_skills, allowed_agents, workspace_id::text
             FROM vault WHERE user_id = $1 AND scope = 'user' AND is_active = true",
    )
    .bind(user)
    .fetch_all(c.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(name, credential_type, allowed_tools, allowed_agents, workspace_id)| Secret {
                name,
                credential_type,
                allowed_tools,
                allowed_agents,
                workspace_id,
            },
        )
        .collect())
}

/// The stored environments, parsed (`executionEnvironmentsSchema.parse`;
/// a stored value it refuses throws, like Node).
async fn stored_environments(c: &Ctx<'_>) -> Result<Vec<Value>, Failure> {
    let stored = list(c.get(ENVIRONMENTS).await?);
    host_schema::environments(Some(&stored))
        .map(|v| entries(&v))
        .map_err(|issues| Failure::Internal(host_schema::message(&issues)))
}

fn os_identity() -> (String, String) {
    (
        whoami::hostname().unwrap_or_default(),
        whoami::username().unwrap_or_default(),
    )
}

/// `GET /api/settings/execution-environments`.
pub(crate) async fn environments(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, Some(SCOPE_READ)) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let own: Vec<Value> = stored_environments(&c)
        .await?
        .into_iter()
        .filter(|e| str_of(e, "userId") == Some(user))
        .collect();
    let denials: Vec<(String, String)> = sqlx::query_as(
        "SELECT skill_id, action FROM skill_permissions WHERE user_id = $1::uuid AND level = 'DENY'",
    )
    .bind(user)
    .fetch_all(c.db)
    .await?;
    let denials: Vec<Value> = denials
        .into_iter()
        .map(|(tool, action)| json!({ "toolId": tool, "action": action }))
        .collect();
    let credentials: Vec<Value> = secrets(&c, user)
        .await?
        .iter()
        .filter(|s| s.credential_type != "login")
        .map(|s| json!({ "name": s.name, "runtimeAllowed": s.runtime_allowed() }))
        .collect();
    let (machine, account) = os_identity();
    let kubeconfigs: Vec<Value> = entries(&c.get(CLI_KUBECONFIGS).await?)
        .into_iter()
        .filter(|e| str_of(e, "userId") == Some(user))
        .collect();
    Ok(Reply::ok(json!({
        "environments": own,
        "denials": denials,
        "credentials": credentials,
        "userId": user,
        "machine": machine,
        "account": account,
        "legacy": {
            "sandbox": c.get("security.shellSandbox").await?,
            "cliTools": c.get(CLI_RUNTIMES).await?,
            "kubeconfigs": kubeconfigs,
            "note": "Existing settings remain active for sessions without a configured environment.",
        },
    })))
}

/// `PUT /api/settings/execution-environments/:id`.
pub(crate) async fn put_environment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let input = Value::Object(body(&bytes)?);
    let Some(user) = admin(&p, Some(SCOPE_ADMIN)) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    match save_environment(&c, user, &id, &input).await? {
        Ok(saved) => Ok(Reply::ok(json!({ "environment": saved }))),
        Err(error) => Ok(bad_request(error)),
    }
}

/// The handler's `try` block: `Ok(Err(message))` is what it caught.
// One block in Node; the steps read in its order.
#[allow(clippy::too_many_lines)]
async fn save_environment(
    c: &Ctx<'_>,
    user: &str,
    id: &str,
    input: &Value,
) -> Result<Result<Value, String>, Failure> {
    let mut profile = match host_schema::environment(Some(input)) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return Err(Failure::internal("environment parsed to a non-object")),
        Err(issues) => return Ok(Err(host_schema::message(&issues))),
    };
    let field = |k: &str| profile.get(k).cloned().unwrap_or(Value::Null);
    if field("id").as_str() != Some(id) || field("userId").as_str() != Some(user) {
        return Ok(Err(
            "Choose your own account and the matching environment ID".into(),
        ));
    }
    let enabled = field("enabled").as_bool() == Some(true);
    let workspace = field("workspaceId").as_str().map(str::to_owned);
    let ssh = field("backend").as_str() == Some("ssh");
    let stored_roots = entries(&field("roots"));
    let bindings = if enabled {
        entries(&field("credentials"))
    } else {
        vec![]
    };
    if enabled && let Some(ws) = &workspace {
        let row: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT user_id::text, kind FROM workspaces WHERE id = $1::uuid")
                .bind(ws)
                .fetch_optional(c.db)
                .await?;
        if !row.is_some_and(|(owner, kind)| owner.as_deref() == Some(user) && kind == "personal") {
            return Ok(Err("Choose your own personal workspace".into()));
        }
    }
    if enabled && !ssh {
        let mut roots: Vec<Value> = vec![];
        for root in stored_roots {
            let path = match realpath(root.as_str().unwrap_or_default()) {
                Ok(p) => p,
                Err(e) => return Ok(Err(e)),
            };
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Ok(Err("Choose existing project folders".into())),
                Err(e) => return Ok(Err(node_fs_error(&e, "stat", &path))),
            }
            if !roots.iter().any(|r| r.as_str() == Some(path.as_str())) {
                roots.push(path.into());
            }
        }
        profile.insert("roots".into(), Value::Array(roots));
    }
    let secrets = secrets(c, user).await?;
    for binding in bindings {
        let name = str_of(&binding, "secret").unwrap_or_default();
        let found = secrets
            .iter()
            .find(|s| s.name == name && s.workspace_id == workspace)
            .or_else(|| {
                secrets
                    .iter()
                    .find(|s| s.name == name && s.workspace_id.is_none())
            });
        if !found.is_some_and(|s| s.credential_type != "login" && s.runtime_allowed()) {
            return Ok(Err(format!(
                "Secret {name} is unavailable for execution environments. Allow it in Secrets first."
            )));
        }
    }
    let profile = Value::Object(profile);
    let mut saved = Value::Null;
    let written = c
        .update(ENVIRONMENTS, user, |current| {
            let current = list(current);
            let Some(all) = current.as_array() else {
                return Err("entries.find is not a function".into());
            };
            let previous = all.iter().find(|e| str_of(e, "id") == Some(id));
            if previous.is_some_and(|e| str_of(e, "userId") != Some(user)) {
                return Err("Environment belongs to another account".into());
            }
            let revision = previous.map_or(0.0, |e| {
                e.get("revision").and_then(Value::as_f64).unwrap_or(0.0)
            });
            if previous.is_some()
                && Some(revision) != profile.get("revision").and_then(Value::as_f64)
            {
                return Err("Environment changed. Refresh before saving.".into());
            }
            let mut next = profile.clone();
            next["revision"] = js_number(revision + 1.0);
            let resets = |e: &Value| {
                profile["enabled"] == true
                    && profile["isDefault"] == true
                    && e.get("userId") == profile.get("userId")
                    && e.get("workspaceId") == profile.get("workspaceId")
            };
            let mut out: Vec<Value> = all
                .iter()
                .filter(|e| str_of(e, "id") != Some(id))
                .map(|e| {
                    let mut e = e.clone();
                    if resets(&e)
                        && let Some(m) = e.as_object_mut()
                    {
                        m.insert("isDefault".into(), false.into());
                    }
                    e
                })
                .collect();
            out.push(next.clone());
            saved = next;
            host_schema::environments(Some(&Value::Array(out)))
                .map_err(|issues| host_schema::message(&issues))
        })
        .await?;
    c.settle().await;
    if let Err(e) = written {
        return Ok(Err(e));
    }
    let details = json!({
        "backend": profile["backend"], "roots": profile["roots"], "approval": profile["approval"],
        "background": profile["background"], "authority": profile["authority"],
        "pipelineAutonomy": profile["pipelineAutonomy"], "hostIdentity": profile["hostIdentity"],
    });
    c.audit_as(user, "execution_environment", id, &details)
        .await?;
    Ok(Ok(saved))
}

/// A JavaScript number as JSON: an integer when it is one.
#[allow(clippy::cast_possible_truncation)]
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// `DELETE /api/settings/execution-environments/:id`.
pub(crate) async fn delete_environment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, Some(SCOPE_ADMIN)) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let written = c
        .update(ENVIRONMENTS, user, |current| match list(current) {
            Value::Array(all) => Ok(Value::Array(
                all.into_iter()
                    .filter(|e| {
                        str_of(e, "id") != Some(id.as_str()) || str_of(e, "userId") != Some(user)
                    })
                    .collect(),
            )),
            _ => Err("(current ?? []).filter is not a function".into()),
        })
        .await?;
    c.settle().await;
    written.map_err(Failure::Internal)?;
    c.audit_as(
        user,
        "execution_environment",
        &id,
        &json!({ "operation": "remove" }),
    )
    .await?;
    Ok(Reply::ok(json!({ "success": true })))
}

/// `POST /api/settings/execution-environments/:id/test` `{ command? }`:
/// `checkEnvironmentReadiness` of the caller's enabled environment.
pub(crate) async fn test_environment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut input = body(&bytes)?;
    let Some(user) = admin(&p, Some(SCOPE_ADMIN)) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let profile = stored_environments(&c)
        .await?
        .into_iter()
        .find(|e| str_of(e, "id") == Some(id.as_str()) && str_of(e, "userId") == Some(user));
    let Some(profile) = profile.filter(|e| e["enabled"] == true) else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Enabled environment not found" }),
        ));
    };
    let command = match input.remove("command") {
        Some(Value::String(c)) => Some(c),
        _ => None,
    };
    Ok(Reply::ok(probe::readiness(&c, &profile, command).await?))
}

// ── companion maintenance ────────────────────────────────────────────────

/// `GET /api/settings/companion-maintenance`.
pub(crate) async fn companion(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let stored = c.get(COMPANION).await?;
    let stored = if stored.is_null() { json!({}) } else { stored };
    let runtime = host_schema::companion(Some(&stored))
        .map_err(|issues| Failure::Internal(host_schema::message(&issues)))?;
    Ok(Reply::ok(json!({ "runtime": runtime, "userId": user })))
}

/// `PUT /api/settings/companion-maintenance`.
pub(crate) async fn put_companion(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut input = body(&bytes)?;
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    input.insert("userId".into(), user.into());
    let Ok(Value::Object(mut runtime)) = host_schema::companion(Some(&Value::Object(input))) else {
        return Ok(bad_request(COMPANION_REFUSED));
    };
    let mut roots: Vec<Value> = vec![];
    for root in entries(&runtime["roots"]) {
        let Ok(path) = realpath(root.as_str().unwrap_or_default()) else {
            return Ok(bad_request(COMPANION_REFUSED));
        };
        if !std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            return Ok(bad_request(COMPANION_REFUSED));
        }
        if !roots.iter().any(|r| r.as_str() == Some(path.as_str())) {
            roots.push(path.into());
        }
    }
    runtime.insert("roots".into(), Value::Array(roots));
    let runtime = Value::Object(runtime);
    // `set` checks the boot schema (this one) again: a canonical root can
    // outgrow the 2000-character limit the requested path met.
    if host_schema::companion(Some(&runtime)).is_err() {
        return Ok(bad_request(COMPANION_REFUSED));
    }
    let c = ctx(&state).await?;
    let written = c.store(COMPANION, runtime.clone(), user).await;
    c.settle().await;
    if written.is_err() {
        return Ok(bad_request(COMPANION_REFUSED));
    }
    let details = json!({
        "enabled": runtime["enabled"], "roots": runtime["roots"], "hostServices": runtime["hostServices"],
        "sshAgent": runtime["sshAgent"], "allowActivation": runtime["allowActivation"],
    });
    c.audit_as(user, "setting", COMPANION, &details).await?;
    Ok(Reply::ok(json!({ "runtime": runtime, "userId": user })))
}

/// `POST /api/settings/companion-maintenance/test`: `maintenanceRuntime`
/// for the caller, then a write probe in its first directory. Any throw is
/// the one refusal.
pub(crate) async fn test_companion(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let stored = c.get(COMPANION).await?;
    let Ok(config) = host_schema::companion(Some(&stored)) else {
        return Ok(bad_request(COMPANION_UNAVAILABLE));
    };
    let flag = |k: &str| config[k] == true;
    let configured: Vec<&str> = config["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !flag("enabled") || str_of(&config, "userId") != Some(user) || configured.is_empty() {
        return Ok(bad_request(COMPANION_UNAVAILABLE));
    }
    let mut roots = vec![];
    for root in configured {
        // `realpathSync` + `statSync().isDirectory()`; a saved path whose
        // target changed is refused.
        match realpath(root) {
            Ok(path) if path == root && std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) => {
                roots.push(path);
            }
            _ => return Ok(bad_request(COMPANION_UNAVAILABLE)),
        }
    }
    let host = probe::HostShell::read(&c).await?;
    let Some(result) =
        probe::maintenance(roots, flag("hostServices"), flag("sshAgent"), host).await?
    else {
        return Ok(bad_request(COMPANION_UNAVAILABLE));
    };
    let passed = result.exit_code == Some(0) && !result.killed;
    Ok(Reply::ok(json!({
        "passed": passed,
        "exitCode": result.exit_code,
        "summary": if result.exit_code == Some(0) {
            "Maintenance runtime launched and wrote to the approved directory."
        } else {
            "Maintenance runtime failed its write probe. Inspect server sandbox configuration."
        },
        "capabilities": {
            "hostServices": flag("hostServices"),
            "sshAgent": flag("sshAgent"),
            "activation": flag("allowActivation"),
        },
    })))
}

// ── CLI tools ────────────────────────────────────────────────────────────

/// `GET /api/settings/cli-tools`.
pub(crate) async fn cli_tools(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let approved: Vec<Value> = entries(&c.get(CLI_RUNTIMES).await?)
        .into_iter()
        .map(|tool| {
            let path = str_of(&tool, "path").unwrap_or_default();
            let available = inspect_cli_runtime(path).is_ok_and(|now| {
                Some(now.0.as_str()) == str_of(&tool, "name")
                    && Some(now.2.as_str()) == str_of(&tool, "resolvedPath")
            });
            let mut tool = tool;
            if let Some(m) = tool.as_object_mut() {
                m.insert("available".into(), available.into());
            }
            tool
        })
        .collect();
    let identities = entries(&c.get(CLI_KUBECONFIGS).await?);
    let own = identities
        .iter()
        .find(|e| str_of(e, "userId") == Some(user))
        .map_or(
            Value::Null,
            |e| json!({ "path": e.get("path"), "context": e.get("context") }),
        );
    let discovered = discover_cli_runtimes(&c).await?;
    let candidates: Vec<Value> = kubeconfig_paths()
        .into_iter()
        .filter_map(|p| inspect_kubeconfig(&p).ok())
        .collect();
    Ok(Reply::ok(json!({
        "approved": approved,
        "discovered": discovered,
        "kubeconfig": own,
        "kubeconfigCandidates": candidates,
    })))
}

/// `PUT /api/settings/cli-tools-kubeconfig` `{ path: string | null }`.
pub(crate) async fn put_kubeconfig(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let selected = match b.get("path") {
        Some(Value::String(path)) => match inspect_kubeconfig(path) {
            Ok(k) => Some(k),
            Err(()) => return Ok(bad_request(KUBECONFIG_REFUSED)),
        },
        _ => None,
    };
    let c = ctx(&state).await?;
    // The handler catches every failure, storage included, as this refusal.
    let written = c
        .update(CLI_KUBECONFIGS, user, |current| {
            let mut all: Vec<Value> = entries(&list(current))
                .into_iter()
                .filter(|e| str_of(e, "userId") != Some(user))
                .collect();
            if let Some(Value::Object(k)) = &selected {
                let mut k = k.clone();
                k.insert("userId".into(), user.into());
                all.push(Value::Object(k));
            }
            // The boot schema's checks a selection can fail.
            let valid = all.len() <= 200
                && all
                    .iter()
                    .all(|e| str_of(e, "context").is_some_and(|c| !c.is_empty()));
            if valid {
                Ok(Value::Array(all))
            } else {
                Err(KUBECONFIG_REFUSED.into())
            }
        })
        .await;
    c.settle().await;
    if !matches!(written, Ok(Ok(_))) {
        return Ok(bad_request(KUBECONFIG_REFUSED));
    }
    let mut details = Map::new();
    details.insert(
        "operation".into(),
        if selected.is_some() {
            "approve"
        } else {
            "remove"
        }
        .into(),
    );
    if let Some(k) = &selected {
        details.insert("path".into(), k["path"].clone());
        details.insert("context".into(), k["context"].clone());
    }
    c.audit_as(user, "setting", CLI_KUBECONFIGS, &Value::Object(details))
        .await?;
    let kubeconfig = selected.as_ref().map_or(
        Value::Null,
        |k| json!({ "path": k["path"], "context": k["context"] }),
    );
    Ok(Reply::ok(
        json!({ "success": true, "kubeconfig": kubeconfig }),
    ))
}

/// `PUT /api/settings/cli-tools/:name` `{ path }`.
pub(crate) async fn put_cli_tool(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let path = b.get("path").and_then(Value::as_str).unwrap_or_default();
    let (tool_name, path, resolved) = match inspect_cli_runtime(path) {
        Ok(t) => t,
        Err(e) => return Ok(bad_request(e)),
    };
    if tool_name != name {
        return Ok(bad_request(
            "Command name must match the executable filename.",
        ));
    }
    let tool = json!({ "name": tool_name, "path": path, "resolvedPath": resolved });
    let c = ctx(&state).await?;
    let written = c
        .update(CLI_RUNTIMES, user, |current| {
            let mut all: Vec<Value> = entries(&list(current))
                .into_iter()
                .filter(|e| str_of(e, "name") != Some(tool_name.as_str()))
                .collect();
            all.push(tool.clone());
            host_schema::cli_runtimes(Some(&Value::Array(all)))
                .map_err(|issues| host_schema::setting_error(CLI_RUNTIMES, &issues))
        })
        .await?;
    c.settle().await;
    if let Err(e) = written {
        return Ok(bad_request(e));
    }
    c.audit_as(
        user,
        "setting",
        CLI_RUNTIMES,
        &json!({ "operation": "approve", "tool": tool }),
    )
    .await?;
    Ok(Reply::ok(json!({ "success": true, "tool": tool })))
}

/// `DELETE /api/settings/cli-tools/:name`.
pub(crate) async fn delete_cli_tool(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = admin(&p, None) else {
        return Ok(forbidden());
    };
    let c = ctx(&state).await?;
    let written = c
        .update(CLI_RUNTIMES, user, |current| match list(current) {
            Value::Array(all) => Ok(Value::Array(
                all.into_iter()
                    .filter(|e| str_of(e, "name") != Some(name.as_str()))
                    .collect(),
            )),
            _ => Err("(current ?? []).filter is not a function".into()),
        })
        .await?;
    c.settle().await;
    written.map_err(Failure::Internal)?;
    c.audit_as(
        user,
        "setting",
        CLI_RUNTIMES,
        &json!({ "operation": "remove", "name": name }),
    )
    .await?;
    Ok(Reply::ok(json!({ "success": true })))
}

// ── host inspection (src/security/cli-runtimes.ts, cli-kubeconfig.ts) ────

static EXECUTABLE_NAME: std::sync::LazyLock<Option<Regex>> =
    std::sync::LazyLock::new(|| Regex::new("^[a-zA-Z0-9][a-zA-Z0-9._+-]*$").ok());

fn has_control(s: &str) -> bool {
    s.chars().any(|c| c < '\u{20}')
}

/// Node's fs error text: `ENOENT: no such file or directory, lstat '<path>'`.
fn node_fs_error(err: &io::Error, syscall: &str, path: &str) -> String {
    use rustix::io::Errno;
    let Some(errno) = err.raw_os_error().map(Errno::from_raw_os_error) else {
        return err.to_string();
    };
    let (code, text) = match errno {
        Errno::NOENT => ("ENOENT", "no such file or directory"),
        Errno::ACCESS => ("EACCES", "permission denied"),
        Errno::PERM => ("EPERM", "operation not permitted"),
        Errno::NOTDIR => ("ENOTDIR", "not a directory"),
        Errno::LOOP => ("ELOOP", "too many symbolic links encountered"),
        Errno::NAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        Errno::INVAL => ("EINVAL", "invalid argument"),
        Errno::IO => ("EIO", "i/o error"),
        _ => return err.to_string(),
    };
    format!("{code}: {text}, {syscall} '{path}'")
}

/// `path.resolve` of one path (POSIX): absolute against the working
/// directory, `.`/`..`/empty segments folded, no trailing slash.
fn resolve(path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        let cwd = std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{cwd}/{path}")
    };
    let mut parts: Vec<&str> = vec![];
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `fs.realpathSync` (Node's JavaScript walk): each prefix is `lstat`ed, a
/// link is `stat`ed then read and the walk starts over on its target; the
/// error names the prefix that failed.
fn realpath(path: &str) -> Result<String, String> {
    let mut p = resolve(path);
    let mut known_hard: HashSet<String> = HashSet::new();
    let mut seen_links: std::collections::HashMap<(u64, u64), String> =
        std::collections::HashMap::new();
    let mut current = "/".to_owned();
    let mut pos = 1;
    while pos < p.len() {
        let previous = current.clone();
        let base = match p[pos..].find('/') {
            None => {
                let last = &p[pos..];
                current.push_str(last);
                pos = p.len();
                format!("{previous}{last}")
            }
            Some(i) => {
                let part = &p[pos..pos + i];
                current.push_str(&p[pos..=pos + i]);
                pos += i + 1;
                format!("{previous}{part}")
            }
        };
        if known_hard.contains(&base) {
            continue;
        }
        let stat =
            std::fs::symlink_metadata(&base).map_err(|e| node_fs_error(&e, "lstat", &base))?;
        if !stat.file_type().is_symlink() {
            known_hard.insert(base);
            continue;
        }
        let id = (stat.dev(), stat.ino());
        let target = if let Some(t) = seen_links.get(&id) {
            t.clone()
        } else {
            std::fs::metadata(&base).map_err(|e| node_fs_error(&e, "stat", &base))?;
            let t = std::fs::read_link(&base)
                .map_err(|e| node_fs_error(&e, "readlink", &base))?
                .to_string_lossy()
                .into_owned();
            seen_links.insert(id, t.clone());
            t
        };
        let resolved = if target.starts_with('/') {
            resolve(&target)
        } else {
            resolve(&format!("{previous}/{target}"))
        };
        p = resolve(&format!("{resolved}/{}", &p[pos.min(p.len())..]));
        "/".clone_into(&mut current);
        pos = 1;
    }
    Ok(p)
}

/// `inspectCliRuntime(path)`: `(name, path, resolvedPath)` or the error text.
fn inspect_cli_runtime(path: &str) -> Result<(String, String, String), String> {
    if !path.starts_with('/') || has_control(path) {
        return Err("Choose an absolute executable path on the Octipus server.".into());
    }
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    if !EXECUTABLE_NAME.as_ref().is_some_and(|r| r.is_match(&name)) {
        return Err("Unsupported executable name.".into());
    }
    let resolved = realpath(path)?;
    let meta = std::fs::metadata(&resolved).map_err(|e| node_fs_error(&e, "stat", &resolved))?;
    if !meta.is_file() {
        return Err("Choose an executable file, not a directory.".into());
    }
    rustix::fs::access(resolved.as_str(), rustix::fs::Access::EXEC_OK)
        .map_err(|e| node_fs_error(&io::Error::from(e), "access", &resolved))?;
    Ok((name, path.to_owned(), resolved))
}

/// `discoverCliRuntimes()` over `runtimePath()`: the first executable of
/// each name on PATH, sorted with `localeCompare`.
// ponytail: PostgreSQL's ICU root collation stands in for `localeCompare`
// (same as notes tags); sort with an ICU crate if a deployment lacks it.
async fn discover_cli_runtimes(c: &Ctx<'_>) -> Result<Vec<Value>, Failure> {
    let path = octipus_tools::environment::runtime_path(&server_path(c).await?);
    let mut found: Vec<(String, String, String)> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    for dir in path.split(':').filter(|d| d.starts_with('/')) {
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = read
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            if seen.contains(&name) {
                continue;
            }
            if let Ok(tool) = inspect_cli_runtime(&resolve(&format!("{dir}/{name}"))) {
                seen.insert(name);
                found.push(tool);
            }
        }
    }
    let names: Vec<&str> = found.iter().map(|t| t.0.as_str()).collect();
    let order: Vec<String> =
        sqlx::query_scalar("SELECT n FROM unnest($1::text[]) n ORDER BY n COLLATE \"und-x-icu\"")
            .bind(&names)
            .fetch_all(c.db)
            .await?;
    Ok(order
        .iter()
        .filter_map(|n| found.iter().find(|t| &t.0 == n))
        .map(|(name, path, resolved)| json!({ "name": name, "path": path, "resolvedPath": resolved }))
        .collect())
}

/// `process.env.PATH` as `initializeCliExecutables` sets it at Node's boot:
/// `cliModels.path` when set, else the login shell's PATH (`$SHELL -lc`,
/// 3 s), else the server's, then `~/.local/bin` and `~/.npm-global/bin`.
// ponytail: taken at the first request, not at boot; differs only when
// `cliModels.path` changed in between. Moves to the ops CLI's startup in
// Phase 5.
async fn server_path(c: &Ctx<'_>) -> Result<String, Failure> {
    static PATH: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    let configured = c.get("cliModels.path").await?;
    let configured = configured
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    Ok(PATH
        .get_or_init(|| async move {
            if let Some(p) = configured {
                return p;
            }
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/bin/sh".into());
            let run = tokio::process::Command::new(shell)
                .args(["-lc", "printf \"\\nOCTIPUS_LOGIN_PATH=%s\\n\" \"$PATH\""])
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            let login = match tokio::time::timeout(std::time::Duration::from_secs(3), run).await {
                Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .find_map(|l| l.strip_prefix("OCTIPUS_LOGIN_PATH=").map(str::to_owned)),
                _ => None,
            };
            let home = std::env::var("HOME").unwrap_or_default();
            let base = login.unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
            let mut out: Vec<String> = vec![];
            for p in base
                .split(':')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .chain([
                    format!("{home}/.local/bin"),
                    format!("{home}/.npm-global/bin"),
                ])
            {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            out.join(":")
        })
        .await
        .clone())
}

/// `KUBECONFIG` entries, then `~/.kube/config`, first occurrence kept.
fn kubeconfig_paths() -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut out: Vec<String> = vec![];
    for p in std::env::var("KUBECONFIG")
        .unwrap_or_default()
        .split(':')
        .map(str::to_owned)
        .chain([format!("{home}/.kube/config")])
    {
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// `inspectCliKubeconfig(path)`: `{ path, resolvedPath, context }`; every
/// refusal looks the same to the routes.
fn inspect_kubeconfig(path: &str) -> Result<Value, ()> {
    use yaml_rust2::Yaml;
    if !path.starts_with('/') || has_control(path) {
        return Err(());
    }
    let resolved = realpath(path).map_err(|_| ())?;
    let meta = std::fs::metadata(&resolved).map_err(|_| ())?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return Err(());
    }
    let text = std::fs::read_to_string(&resolved).map_err(|_| ())?;
    let docs = yaml_rust2::YamlLoader::load_from_str(&text).map_err(|_| ())?;
    let [data] = docs.as_slice() else {
        return Err(());
    };
    let get = |y: &Yaml, k: &str| -> Option<Yaml> {
        match y {
            Yaml::Hash(h) => h.get(&Yaml::String(k.to_owned())).cloned(),
            _ => None,
        }
    };
    // `list?.find(entry => entry.name === want)?.[field]`: a missing list is
    // no match, a list that is not an array or a null entry before the
    // match throws.
    let find = |list: Option<Yaml>, want: &Option<Yaml>, field: &str| -> Result<Option<Yaml>, ()> {
        let items = match list {
            None | Some(Yaml::Null) => return Ok(None),
            Some(Yaml::Array(items)) => items,
            Some(_) => return Err(()),
        };
        for item in items {
            if matches!(item, Yaml::Null | Yaml::BadValue) {
                return Err(());
            }
            if js_strict_eq(get(&item, "name").as_ref(), want.as_ref()) {
                return Ok(get(&item, field));
            }
        }
        Ok(None)
    };
    let context = get(data, "current-context");
    let selected = find(get(data, "contexts"), &context, "context")?.filter(truthy);
    let cluster_name = selected.as_ref().and_then(|s| get(s, "cluster"));
    let user_name = selected.as_ref().and_then(|s| get(s, "user"));
    let cluster = find(get(data, "clusters"), &cluster_name, "cluster")?.filter(truthy);
    let user = find(get(data, "users"), &user_name, "user")?.filter(truthy);
    let (Some(Yaml::String(context)), Some(_), Some(cluster), Some(user)) =
        (context, selected, cluster, user)
    else {
        return Err(());
    };
    if !matches!(get(&cluster, "server"), Some(Yaml::String(_))) {
        return Err(());
    }
    let external = [
        get(&cluster, "certificate-authority"),
        get(&user, "client-certificate"),
        get(&user, "client-key"),
        get(&user, "tokenFile"),
    ];
    if external.iter().flatten().any(truthy) {
        return Err(());
    }
    Ok(json!({ "path": path, "resolvedPath": resolved, "context": context }))
}

/// JavaScript truthiness of a YAML value.
fn truthy(y: &yaml_rust2::Yaml) -> bool {
    use yaml_rust2::Yaml;
    match y {
        Yaml::Null | Yaml::BadValue => false,
        Yaml::Boolean(b) => *b,
        Yaml::String(s) => !s.is_empty(),
        Yaml::Integer(i) => *i != 0,
        Yaml::Real(r) => r.parse::<f64>().is_ok_and(|f| f != 0.0 && !f.is_nan()),
        _ => true,
    }
}

/// `===` of two YAML scalars (absent = `undefined`); objects never match.
fn js_strict_eq(a: Option<&yaml_rust2::Yaml>, b: Option<&yaml_rust2::Yaml>) -> bool {
    use yaml_rust2::Yaml;
    match (a, b) {
        (None, None) | (Some(Yaml::Null), Some(Yaml::Null)) => true,
        (Some(Yaml::String(x)), Some(Yaml::String(y))) => x == y,
        (Some(Yaml::Boolean(x)), Some(Yaml::Boolean(y))) => x == y,
        (Some(Yaml::Integer(x)), Some(Yaml::Integer(y))) => x == y,
        (Some(Yaml::Real(x)), Some(Yaml::Real(y))) => {
            x.parse::<f64>().ok() == y.parse::<f64>().ok()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realpath_names_the_failing_prefix_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let root = realpath(&root).unwrap();
        std::fs::create_dir(format!("{root}/d")).unwrap();
        std::fs::write(format!("{root}/f"), "x").unwrap();
        std::os::unix::fs::symlink(format!("{root}/d"), format!("{root}/link")).unwrap();
        std::os::unix::fs::symlink("missing", format!("{root}/dangling")).unwrap();
        assert_eq!(
            realpath(&format!("{root}/link/")).unwrap(),
            format!("{root}/d")
        );
        assert_eq!(
            realpath(&format!("{root}/link/../f")).unwrap(),
            format!("{root}/f")
        );
        assert_eq!(
            realpath(&format!("{root}/nope/x")).unwrap_err(),
            format!("ENOENT: no such file or directory, lstat '{root}/nope'")
        );
        assert_eq!(
            realpath(&format!("{root}/f/x")).unwrap_err(),
            format!("ENOTDIR: not a directory, lstat '{root}/f/x'")
        );
        assert_eq!(
            realpath(&format!("{root}/dangling")).unwrap_err(),
            format!("ENOENT: no such file or directory, stat '{root}/dangling'")
        );
    }

    #[test]
    fn cli_runtime_inspection_refuses_like_node() {
        assert_eq!(
            inspect_cli_runtime("rel/x").unwrap_err(),
            "Choose an absolute executable path on the Octipus server."
        );
        assert_eq!(
            inspect_cli_runtime("/x/.hidden").unwrap_err(),
            "Unsupported executable name."
        );
        assert_eq!(
            inspect_cli_runtime("/nonexistent-conformance-tool").unwrap_err(),
            "ENOENT: no such file or directory, lstat '/nonexistent-conformance-tool'"
        );
        assert_eq!(
            inspect_cli_runtime("/tmp").unwrap_err(),
            "Choose an executable file, not a directory."
        );
        let sh = inspect_cli_runtime("/bin/sh").unwrap();
        assert_eq!(sh.0, "sh");
    }

    #[test]
    fn kubeconfig_needs_a_complete_embedded_context() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p.to_string_lossy().into_owned()
        };
        let good = "current-context: c\ncontexts:\n- name: c\n  context: {cluster: k, user: u}\nclusters:\n- name: k\n  cluster: {server: 'https://k'}\nusers:\n- name: u\n  user: {token: t}\n";
        let ok = file("ok", good);
        let value = inspect_kubeconfig(&ok).unwrap();
        assert_eq!(value["context"], "c");
        assert!(
            inspect_kubeconfig(&file(
                "ext",
                &good.replace("{token: t}", "{client-key: /k}")
            ))
            .is_err()
        );
        assert!(
            inspect_kubeconfig(&file(
                "noserver",
                &good.replace("{server: 'https://k'}", "{x: 1}")
            ))
            .is_err()
        );
        assert!(
            inspect_kubeconfig(&file(
                "nullfirst",
                &good.replace("contexts:\n", "contexts:\n- null\n")
            ))
            .is_err()
        );
        assert!(inspect_kubeconfig(&file("two", "a: 1\n---\nb: 2\n")).is_err());
        assert!(inspect_kubeconfig("/nonexistent-kubeconfig").is_err());
        assert!(inspect_kubeconfig("relative").is_err());
    }

    #[test]
    fn cli_runtime_tracks_permissions_and_symlink_targets() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("qa-tool");
        std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &link).unwrap();
        let path = link.to_str().unwrap();
        assert!(
            inspect_cli_runtime(path)
                .unwrap_err()
                .starts_with("EACCES:")
        );
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = inspect_cli_runtime(path).unwrap();
        assert_eq!(
            result,
            (
                "qa-tool".into(),
                path.into(),
                target.to_str().unwrap().into()
            )
        );
        for invalid in ["/x/qa-tool\n", "/x/qa-tool\0", "relative"] {
            assert_eq!(
                inspect_cli_runtime(invalid).unwrap_err(),
                "Choose an absolute executable path on the Octipus server."
            );
        }
        std::fs::remove_file(&target).unwrap();
        assert!(
            inspect_cli_runtime(path)
                .unwrap_err()
                .starts_with("ENOENT:")
        );
    }

    #[test]
    fn kubeconfig_refuses_each_external_file_reference_and_malformed_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let path = path.to_str().unwrap();
        let good = "current-context: c\ncontexts: [{name: c, context: {cluster: k, user: u}}]\nclusters: [{name: k, cluster: {server: 'https://k'}}]\nusers: [{name: u, user: {}}]\n";
        std::fs::write(path, good).unwrap();
        assert_eq!(inspect_kubeconfig(path).unwrap()["context"], "c");
        for (from, to) in [
            (
                "server: 'https://k'",
                "server: 'https://k', certificate-authority: /ca",
            ),
            ("user: {}", "user: {client-certificate: /cert}"),
            ("user: {}", "user: {client-key: /key}"),
            ("user: {}", "user: {tokenFile: /token}"),
            ("contexts: [", "contexts: [null, "),
            ("current-context: c", "current-context: absent"),
            ("server: 'https://k'", "server: 1"),
            ("users: [{name: u, user: {}}]", "users: {}"),
        ] {
            std::fs::write(path, good.replace(from, to)).unwrap();
            assert!(inspect_kubeconfig(path).is_err(), "{to}");
        }
        std::fs::write(path, good.replace("user: {}", "user: {tokenFile: ''}")).unwrap();
        assert!(inspect_kubeconfig(path).is_ok());
    }
}
