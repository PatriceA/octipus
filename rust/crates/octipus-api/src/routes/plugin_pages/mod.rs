//! Plugin pages, dashboards, page bridge, page store, protected view, setup,
//! data access (protection), runs, usage and companions
//! (src/api/routes/plugin-{ui,setup,protection}.ts, the protected half of
//! src/api/routes/plugins.ts and the per-user routes of plugin-packages.ts).
//!
//! Every handler validates its input first (Elysia's 422 runs before the
//! handler), then runs Node's guards in Node's order.

mod bridge;
pub(crate) use bridge::{call_as, call_in_turn, call_unattended};
#[cfg(test)]
mod db_tests;
mod protection;
#[cfg(test)]
pub(crate) use protection::approve as test_approve;
mod setup;
pub(crate) mod store;
#[cfg(test)]
mod turn_tests;
mod ui;
mod usage;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use octipus_artifacts::page::RateLimiter;
use octipus_plugins::registry::server_id;
use octipus_plugins::service::PackageRow;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::plugin_runtime::PluginRuntime;
use crate::routes::plugins::{plugin_admin_denied, plugin_user_denied};
use crate::{AppState, NativeRoute};

/// Every route of this module with its contract group and path. `{*}` is the
/// contract's wildcard; axum needs it named (`{*rest}`) when mounted.
#[allow(clippy::too_many_lines)] // one entry per route
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let pp = Some("plugin-packages");
    let plugins = Some("plugins");
    let r = |method, path, group| NativeRoute {
        method,
        path,
        group,
    };
    vec![
        (r("GET", "/api/plugin-ui", pp), get(ui::list)),
        (r("GET", "/api/plugin-ui/{name}/{*}", pp), get(ui::file)),
        (
            r("GET", "/api/plugins/{name}/dashboards/{id}", pp),
            get(ui::dashboard),
        ),
        (
            r(
                "POST",
                "/api/plugins/{name}/dashboards/{id}/widgets/{widget}",
                pp,
            ),
            post(bridge::widget),
        ),
        (
            r("POST", "/api/plugins/{name}/call/{tool}", pp),
            post(bridge::page_call),
        ),
        (r("GET", "/api/plugins/{name}/store", pp), get(store::list)),
        (
            r("GET", "/api/plugins/{name}/store/{*}", pp),
            get(store::get_entry),
        ),
        (
            r("PUT", "/api/plugins/{name}/store/{*}", pp),
            put(store::put_entry),
        ),
        (
            r("DELETE", "/api/plugins/{name}/store/{*}", pp),
            delete(store::delete_entry),
        ),
        (
            r("GET", "/api/plugins/{name}/protected", plugins),
            get(bridge::protected_view),
        ),
        (
            r("POST", "/api/plugins/{name}/protected/call/{tool}", plugins),
            post(bridge::protected_call),
        ),
        (
            r("GET", "/api/plugin-packages/setup/resources", pp),
            get(setup::resources),
        ),
        (
            r("GET", "/api/plugin-packages/setup/repositories", pp),
            get(setup::repositories),
        ),
        (
            r("POST", "/api/plugin-packages/setup/{name}/check", pp),
            post(setup::check),
        ),
        (
            r("GET", "/api/plugin-packages/setup/{name}/draft", pp),
            get(setup::get_draft),
        ),
        (
            r("PUT", "/api/plugin-packages/setup/{name}/draft", pp),
            put(setup::put_draft),
        ),
        (
            r("POST", "/api/plugin-packages/setup/{name}/preflight", pp),
            post(setup::preflight),
        ),
        (
            r("GET", "/api/plugin-packages/{name}/protection", pp),
            get(protection::view),
        ),
        (
            r("PUT", "/api/plugin-packages/{name}/protection", pp),
            put(protection::approve),
        ),
        (
            r("GET", "/api/plugin-packages/{name}/runs", pp),
            get(usage::runs),
        ),
        (
            r("DELETE", "/api/plugin-packages/{name}/runs/{id}", pp),
            delete(usage::cancel_run),
        ),
        (
            r("GET", "/api/plugin-packages/{name}/usage", pp),
            get(usage::usage_all),
        ),
        (
            r("GET", "/api/plugin-packages/{name}/usage/me", pp),
            get(usage::usage_me),
        ),
        (
            r("GET", "/api/plugin-packages/my-usage", pp),
            get(usage::my_usage),
        ),
        (
            r("DELETE", "/api/plugin-packages/{name}/store/me", pp),
            delete(usage::delete_my_store),
        ),
        (
            r(
                "GET",
                "/api/plugin-packages/{name}/companions/{id}/{file}",
                pp,
            ),
            get(usage::companion),
        ),
    ]
}

// ── shared helpers ───────────────────────────────────────────────────────

type Params = HashMap<String, String>;
type Out = Result<Response, Failure>;

/// `^[a-z][a-z0-9-]{1,49}$`: a package name.
pub(crate) fn name_ok(n: &str) -> bool {
    let b = n.as_bytes();
    (2..=50).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `t.String({ maxLength })` (UTF-16 units).
fn max_len(s: &str, max: usize) -> bool {
    s.encode_utf16().count() <= max
}

fn invalid(what: &str) -> Failure {
    Failure::Validation(what.into())
}

fn param<'a>(p: &'a Params, key: &str) -> &'a str {
    p.get(key).map_or("", String::as_str)
}

fn reply(status: StatusCode, body: Value) -> Response {
    Reply::status(status, body).into_response()
}

fn ok(body: Value) -> Response {
    Reply::ok(body).into_response()
}

fn with_header(mut res: Response, name: &'static str, value: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(value) {
        res.headers_mut().insert(name, v);
    }
    res
}

fn db(state: &AppState) -> Result<PgPool, Failure> {
    Ok(state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("plugin route without a database"))?
        .db
        .clone())
}

async fn runtime(state: &Arc<AppState>) -> Result<Arc<PluginRuntime>, Failure> {
    state.plugins().await
}

async fn find_row(rt: &PluginRuntime, name: &str) -> Result<Option<PackageRow>, Failure> {
    rt.svc
        .find_row(name)
        .await
        .map_err(|e| Failure::internal(e.to_string()))
}

/// The signed-in user's id (empty when anonymous: guards refuse first).
fn user_id(p: &Principal) -> &str {
    p.user.as_ref().map_or("", |u| u.id.as_str())
}

/// `principal.workspaceId`.
fn workspace_id(p: &Principal) -> Option<&str> {
    match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id),
        None => None,
    }
}

fn is_shared(p: &Principal) -> bool {
    matches!(p.workspace, Some(Workspace::Shared { .. }))
}

/// `requireScope`: a session or an unscoped token has every scope; `api:admin` covers the rest.
fn has_scope(p: &Principal, scope: &str) -> bool {
    p.user.as_ref().is_some_and(|u| {
        u.scopes.is_empty() || u.scopes.iter().any(|s| s == "api:admin" || s == scope)
    })
}

async fn user_denied(
    state: &AppState,
    p: &Principal,
    m: &Method,
    h: &HeaderMap,
    scope: &str,
) -> Result<Option<Response>, Failure> {
    Ok(plugin_user_denied(state, p, m, h, scope)
        .await?
        .map(IntoResponse::into_response))
}

async fn admin_denied(
    state: &AppState,
    p: &Principal,
    m: &Method,
    h: &HeaderMap,
    scope: &str,
) -> Result<Option<Response>, Failure> {
    Ok(plugin_admin_denied(state, p, m, h, scope)
        .await?
        .map(IntoResponse::into_response))
}

/// `checkRateLimit` (process-local token buckets, as Node's).
static LIMITS: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::default);

fn limited(key: &str, capacity: f64, refill: f64) -> Result<(), i64> {
    LIMITS.check(key, capacity, refill, chrono::Utc::now().timestamp_millis())
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `JSON.stringify(v).length` (UTF-16 units).
fn json_len(v: &Value) -> usize {
    v.to_string().encode_utf16().count()
}

/// `RUN_CHECK_TTL_MS`.
const RUN_CHECK_TTL: Duration = Duration::from_secs(30);
type Checked = HashMap<String, (Option<String>, Instant)>;
static RUN_CHECKS: LazyLock<Mutex<Checked>> = LazyLock::new(Mutex::default);

/// `packageRunProblem`: why `name` may not run now (cached for 30 s).
async fn run_problem(rt: &PluginRuntime, name: &str) -> Option<String> {
    if let Some((p, at)) = RUN_CHECKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        && at.elapsed() < RUN_CHECK_TTL
    {
        return p.clone();
    }
    let problem = match rt.svc.check_before_start(name).await {
        Ok(p) => p,
        Err(e) => Some(format!("Could not check the package: {e}")),
    };
    let mut map = RUN_CHECKS.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() >= 1000 {
        map.clear();
    }
    map.insert(name.to_owned(), (problem.clone(), Instant::now()));
    problem
}

/// The bridge's problem of a package's server (`pluginProblem`).
fn server_problem(rt: &PluginRuntime, name: &str) -> Option<String> {
    let id = server_id(name);
    rt.servers
        .servers()
        .into_iter()
        .find(|s| s.id == id)
        .and_then(|s| s.problem)
}

fn content_mismatch(rt: &PluginRuntime, name: &str) -> bool {
    server_problem(rt, name).as_deref()
        == Some(octipus_plugins::integrity::CONTENT_MISMATCH_PROBLEM)
}

fn str_list(v: Option<&Value>) -> Vec<&str> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// `grantedHostScopes`: declared and approved.
fn granted_host_scopes(row: &PackageRow) -> Vec<String> {
    let approved = row.approved_host_scopes.clone().unwrap_or_default();
    str_list(row.manifest.get("host"))
        .into_iter()
        .filter(|s| approved.iter().any(|a| a == s))
        .map(str::to_owned)
        .collect()
}

/// `defaultMaxProtection` (src/plugins/packages/permissions.ts).
// ponytail: a copy of octipus-plugins' private one; export it there when that crate is next touched.
fn default_max_protection(m: &Value) -> u8 {
    let pages = m
        .get("ui")
        .and_then(|u| u.get("pages"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if pages {
        return 1;
    }
    if let Some(level) = m.get("maxProtection").and_then(Value::as_u64) {
        return u8::try_from(level).unwrap_or(4);
    }
    let host = str_list(m.get("host"));
    let network = m
        .get("network")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if network
        || ["web:read", "agent:run", "mail:send"]
            .iter()
            .any(|s| host.contains(s))
    {
        1
    } else {
        4
    }
}

const EGRESS_HOST_SCOPES: [&str; 6] = [
    "web:read",
    "model:complete",
    "agent:run",
    "mail:send",
    "connections:read",
    "repos:collect",
];

/// `effectiveMaxProtection`.
fn effective_max_protection(m: &Value, granted: &[String]) -> u8 {
    if granted
        .iter()
        .any(|s| EGRESS_HOST_SCOPES.contains(&s.as_str()))
    {
        1
    } else {
        default_max_protection(m)
    }
}

/// The declared tool of a manifest (`Object.hasOwn(manifest.tools, tool)`).
fn declared_tool<'a>(m: &'a Value, tool: &str) -> Option<&'a Value> {
    m.get("tools")
        .and_then(Value::as_object)
        .and_then(|t| t.get(tool))
}

fn tool_effect<'a>(m: &'a Value, tool: &str) -> Option<&'a str> {
    declared_tool(m, tool)
        .and_then(|d| d.get("effect"))
        .and_then(Value::as_str)
}

/// `auditRepository.log`.
async fn audit(
    db: &PgPool,
    user: &str,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    details: Value,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, $3, $4, $5::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// The package service's `audit`: `settings_changed` / `plugin_package` with `op`.
async fn package_audit(
    db: &PgPool,
    user: &str,
    op: &str,
    name: &str,
    details: Value,
) -> Result<(), Failure> {
    let mut d = Map::new();
    d.insert("op".into(), op.into());
    if let Value::Object(o) = details {
        d.extend(o);
    }
    audit(
        db,
        user,
        "settings_changed",
        "plugin_package",
        name,
        Value::Object(d),
    )
    .await
}

/// A JSON object body, or the schema's 422 (no body, not JSON, not an object).
fn body_object(bytes: &[u8]) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(octipus_models::js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid("body")),
    }
}

/// `t.Optional(t.Record(t.String(), t.Any()))`.
fn opt_record(b: &Map<String, Value>, key: &str) -> Result<Option<Map<String, Value>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m.clone())),
        Some(_) => Err(invalid("body")),
    }
}

/// `t.Optional(t.Boolean())`.
fn opt_bool(b: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid("body")),
    }
}

/// `Object.fromEntries(url.searchParams)`.
fn query_map(raw: Option<&str>) -> HashMap<String, String> {
    crate::routes::notifications::query_map(raw)
}

/// `decodeURIComponent`, `None` where it throws.
fn decode_uri_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            let v = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `storeKeyFromPath` / the UI file path: the raw path after `marker`, decoded once.
fn rest_after(path: &str, marker: &str) -> String {
    path.find(marker)
        .and_then(|at| decode_uri_component(&path[at + marker.len()..]))
        .unwrap_or_default()
}

/// `pluginProtectionRepository.get`: the package's data access approval.
async fn protection_approval(db: &PgPool, name: &str) -> Result<Option<Value>, Failure> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(format!("plugin-protection:{name}"))
        .fetch_optional(db)
        .await?;
    raw.map(|r| {
        serde_json::from_str::<Value>(&r)
            .ok()
            .filter(protection::approval_ok)
            .ok_or_else(|| Failure::internal("stored plugin protection approval is invalid"))
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_and_decoding() {
        assert!(name_ok("ab"));
        assert!(name_ok("reader-2"));
        assert!(!name_ok("a"));
        assert!(!name_ok("Reader"));
        assert!(!name_ok("1ab"));
        assert!(!name_ok(&"a".repeat(51)));
        assert_eq!(decode_uri_component("a%2Fb"), Some("a/b".into()));
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("%E2%82"), None);
        assert_eq!(rest_after("/api/plugins/x/store/a%3Ab", "/x/store/"), "a:b");
        assert_eq!(rest_after("/api/plugins/x/store/%", "/x/store/"), "");
    }

    #[test]
    fn protection_levels() {
        assert_eq!(default_max_protection(&json!({})), 4);
        assert_eq!(default_max_protection(&json!({"maxProtection": 3})), 3);
        assert_eq!(
            default_max_protection(&json!({"maxProtection": 3, "ui": {"pages": [{}]}})),
            1
        );
        assert_eq!(default_max_protection(&json!({"network": ["a.com"]})), 1);
        assert_eq!(default_max_protection(&json!({"host": ["mail:send"]})), 1);
        let m = json!({"maxProtection": 4});
        assert_eq!(effective_max_protection(&m, &["notes:read".into()]), 4);
        assert_eq!(effective_max_protection(&m, &["repos:collect".into()]), 1);
    }

    #[test]
    fn mount_paths_are_the_contracts() {
        let spec: Value = serde_json::from_str(
            &std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../contract/openapi.json"
            ))
            .unwrap_or_default(),
        )
        .unwrap_or(Value::Null);
        if spec.is_null() {
            return;
        }
        let routes = mount();
        assert_eq!(routes.len(), 26);
        for (r, _) in routes {
            let op = &spec["paths"][r.path][r.method.to_lowercase()];
            assert_eq!(op["tags"][0].as_str(), r.group, "{} {}", r.method, r.path);
        }
    }
}
