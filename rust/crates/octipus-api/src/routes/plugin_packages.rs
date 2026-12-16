//! `/api/plugin-packages` core admin routes (src/api/routes/plugin-packages.ts):
//! the listing, install (directory, bundled, https tarball, registry),
//! the bundled list, the sandbox state, settings/approvals (`PATCH`),
//! secrets and uninstall, over the P3r-a package service of
#![allow(dead_code)] // ponytail: mounted with the whole plugin flip unit (292b58ab); remove then
//! [`crate::plugin_runtime`].

use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use octipus_plugins::remote::{GuardedFetch, UrlInstall, install_from_url};
use octipus_plugins::service::{Change, InstallOptions, PackageRow, PluginPackageError};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::persona::json_body;
use super::plugin_market::{RegistryInstall, install_from_registry};
use super::plugins::plugin_admin_denied;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

const READ: &str = "api:read";
const ADMIN: &str = "api:admin";
/// `MAX_PLUGIN_SECRET_LENGTH` (src/shared/plugin-package.ts).
const MAX_SECRET_LENGTH: usize = 10_000;

/// The routes of this module (group `plugin-packages`).
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("plugin-packages"),
    };
    vec![
        (r("GET", "/api/plugin-packages"), get(list)),
        (r("POST", "/api/plugin-packages"), post(install)),
        (r("GET", "/api/plugin-packages/bundled"), get(bundled)),
        (r("GET", "/api/plugin-packages/sandbox"), get(sandbox)),
        (r("PATCH", "/api/plugin-packages/{name}"), patch(configure)),
        (
            r("DELETE", "/api/plugin-packages/{name}"),
            delete(uninstall),
        ),
        (
            r("PUT", "/api/plugin-packages/{name}/secrets/{key}"),
            put(set_secret),
        ),
    ]
}

/// `refused(err, set)`: a [`PluginPackageError`] with its status and every
/// problem (and what the client can act on); anything else a logged 500.
pub(crate) fn refused(err: &PluginPackageError) -> Reply {
    let status = match err.code {
        "not_found" => StatusCode::NOT_FOUND,
        "exists" | "incomplete" | "conflict" => StatusCode::CONFLICT,
        "invalid" => StatusCode::BAD_REQUEST,
        _ => {
            tracing::error!(err = %err.message, "plugin-packages: change failed");
            return Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "The plugin package could not be changed" }),
            );
        }
    };
    let mut body = Map::new();
    body.insert("error".into(), err.message.clone().into());
    body.insert("problems".into(), json!(err.problems));
    body.extend(err.details.clone());
    Reply::status(status, Value::Object(body))
}

fn actor(principal: &Principal) -> &str {
    principal.user.as_ref().map_or("", |u| u.id.as_str())
}

/// The body as a JSON object, else Elysia's 422.
fn object_body(headers: &HeaderMap, body: &[u8]) -> Result<Map<String, Value>, Failure> {
    match json_body(headers, body) {
        Some(Value::Object(o)) => Ok(o),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// A `t.Optional(t.String({ minLength, maxLength, pattern }))` member.
fn opt_string(
    o: &Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    pattern: Option<&Regex>,
) -> Result<Option<String>, Failure> {
    match o.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => {
            let n = s.encode_utf16().count();
            if n < min || n > max || pattern.is_some_and(|p| !p.is_match(s)) {
                return Err(Failure::Validation(key.into()));
            }
            Ok(Some(s.clone()))
        }
        Some(_) => Err(Failure::Validation(key.into())),
    }
}

/// A `t.Optional(t.Boolean())` member: `Some(true)` only for `true`.
fn opt_bool(o: &Map<String, Value>, key: &str) -> Result<bool, Failure> {
    match o.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(Failure::Validation(key.into())),
    }
}

/// `params: { name: t.String({ maxLength: 50 }) }`.
fn name_param(name: &str) -> Result<(), Failure> {
    if name.encode_utf16().count() > 50 {
        return Err(Failure::Validation("params".into()));
    }
    Ok(())
}

fn rx(p: &str) -> Regex {
    // Static patterns: a failure is a programming error caught by the tests.
    Regex::new(p).unwrap_or_else(|e| panic!("{e}"))
}

static PATH_RX: LazyLock<Regex> = LazyLock::new(|| rx(r"^(/|[A-Za-z]:\\)"));
static BUNDLED_RX: LazyLock<Regex> = LazyLock::new(|| rx(r"^[a-z][a-z0-9-]+$"));
static URL_RX: LazyLock<Regex> = LazyLock::new(|| rx(r"^https://"));
static SHA_RX: LazyLock<Regex> = LazyLock::new(|| rx(r"^(sha256:)?[0-9a-fA-F]{64}$"));

/// The install reply (`{ name, version, enabled, contentHash, signedBy, warnings, manifest }`).
fn installed(row: &PackageRow, warnings: &[String]) -> Value {
    json!({
        "name": row.name,
        "version": row.version,
        "enabled": row.enabled,
        "contentHash": row.content_hash,
        "signedBy": row.signed_by,
        "warnings": warnings,
        "manifest": row.manifest,
    })
}

/// `GET /api/plugin-packages`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::GET, &headers, READ).await? {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    match rt.svc.list_packages().await {
        Ok(list) => Ok(Reply::ok(Value::Array(list))),
        Err(e) => Err(Failure::internal(e.message)),
    }
}

/// `GET /api/plugin-packages/bundled`.
pub(crate) async fn bundled(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::GET, &headers, READ).await? {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    match rt.svc.list_bundled().await {
        Ok(list) => Ok(Reply::ok(Value::Array(list))),
        Err(e) => Err(Failure::internal(e.message)),
    }
}

/// `GET /api/plugin-packages/sandbox` (`pluginSandboxView`).
pub(crate) async fn sandbox(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::GET, &headers, READ).await? {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    Ok(Reply::ok(sandbox_view(&rt.svc.config().sandbox)))
}

fn sandbox_view(host: &octipus_plugins::declarations::SandboxHost) -> Value {
    let setting = if host.required { "required" } else { "off" };
    let summary = host.runner.as_ref().map_or_else(
        || {
            format!(
                "unavailable: {}{}",
                host.unavailable.as_deref().unwrap_or("no sandbox runner"),
                if host.required {
                    " (plugin packages do not run)"
                } else {
                    " (plugins.sandbox is off: local plugins run unsandboxed; marketplace plugins do not run)"
                }
            )
        },
        |r| format!("active runner {r}"),
    );
    json!({
        "setting": setting,
        "runner": host.runner,
        "unavailable": host.unavailable,
        "platform": std::env::consts::OS,
        "summary": summary,
    })
}

/// `POST /api/plugin-packages`: install from a directory, a bundled plugin,
/// an https tarball or a registry listing.
#[allow(clippy::too_many_lines)] // Node's schema and branches, in order
pub(crate) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply, Failure> {
    let o = object_body(&headers, &body)?;
    let path = opt_string(&o, "path", 1, 1000, Some(&PATH_RX))?;
    let bundled = opt_string(&o, "bundled", 2, 50, Some(&BUNDLED_RX))?;
    let registry = opt_string(&o, "registry", 1, 100, None)?;
    let allow_source_change = opt_bool(&o, "allowSourceChange")?;
    let allow_incompatible = opt_bool(&o, "allowIncompatible")?;
    let url = opt_string(&o, "url", 9, 2000, Some(&URL_RX))?;
    let sha256 = opt_string(&o, "sha256", 0, 71, Some(&SHA_RX))?;
    let name = opt_string(&o, "name", 1, 50, None)?;
    let version = opt_string(&o, "version", 1, 100, None)?;
    let upgrade = opt_bool(&o, "upgrade")?;
    let allow_signer_change = opt_bool(&o, "allowSignerChange")?;
    let allow_downgrade = opt_bool(&o, "allowDowngrade")?;
    let keep_store_data = opt_bool(&o, "keepStoreData")?;
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::POST, &headers, ADMIN).await?
    {
        return Ok(r);
    }
    let sources = [&path, &url, &bundled, &registry]
        .iter()
        .filter(|v| v.is_some())
        .count();
    if sources != 1 {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Give one of path (a directory on the server), url (an https .tar.gz), bundled (a plugin shipped with Octipus) or registry (with name: \"marketplace\" or a configured registry)" }),
        ));
    }
    let rt = state.plugins().await?;
    let actor = actor(&principal);
    if let Some(registry) = registry {
        let Some(name) = name else {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "A registry install names the package (name), and optionally its version" }),
            ));
        };
        let req = RegistryInstall {
            registry,
            name,
            version,
            upgrade,
            allow_signer_change,
            allow_downgrade,
            allow_source_change,
            allow_incompatible,
            keep_store_data,
        };
        return Ok(match install_from_registry(&rt, actor, &req).await {
            Ok(v) => Reply::ok(v),
            Err(e) => refused(&e),
        });
    }
    if sha256.is_some() && url.is_none() {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "sha256 checks a download; it goes with url" }),
        ));
    }
    let result = if let Some(url) = url {
        let opts = UrlInstall {
            upgrade,
            sha256,
            name,
            version,
            allow_signer_change,
            allow_downgrade,
            keep_store_data,
        };
        install_from_url(&*rt.svc, &GuardedFetch, &url, actor, &opts).await
    } else if let Some(bundled) = bundled {
        rt.svc.install_bundled(&bundled, actor, upgrade).await
    } else {
        let opts = InstallOptions {
            upgrade,
            allow_signer_change,
            allow_downgrade,
            keep_store_data,
            expect_name: name,
            expect_version: version,
            ..InstallOptions::default()
        };
        let dir = path.unwrap_or_default();
        rt.svc
            .install_from_directory(FsPath::new(&dir), actor, &opts)
            .await
    };
    Ok(match result {
        Ok((row, warnings)) => {
            // An install or upgrade ends the calls of the version it replaced.
            super::plugin_host::revoke_plugin_tokens(&row.name);
            Reply::ok(installed(&row, &warnings))
        }
        Err(e) => refused(&e),
    })
}

/// `t.Optional(t.Union([t.String({ maxLength: 100 }), t.Boolean()]))`.
fn approval(o: &Map<String, Value>, key: &str) -> Result<Option<Value>, Failure> {
    match o.get(key) {
        None => Ok(None),
        Some(v @ Value::Bool(_)) => Ok(Some(v.clone())),
        Some(v @ Value::String(s)) if s.encode_utf16().count() <= 100 => Ok(Some(v.clone())),
        Some(_) => Err(Failure::Validation(key.into())),
    }
}

/// `PATCH /api/plugin-packages/{name}`: settings, enable/disable and approvals in one change.
pub(crate) async fn configure(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    name_param(&name)?;
    let o = object_body(&headers, &body)?;
    let enabled = match o.get("enabled") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(Failure::Validation("enabled".into())),
    };
    let approve_content = approval(&o, "approveContent")?;
    let approve_in_process = approval(&o, "approveInProcess")?;
    let approve_contributions = approval(&o, "approveContributions")?;
    let approve_host_scopes = match o.get("approveHostScopes") {
        None => None,
        Some(Value::Array(a))
            if a.len() <= 20
                && a.iter()
                    .all(|s| s.as_str().is_some_and(|s| s.encode_utf16().count() <= 40)) =>
        {
            Some(Value::Array(a.clone()))
        }
        Some(_) => return Err(Failure::Validation("approveHostScopes".into())),
    };
    let settings = match o.get("settings") {
        None => None,
        Some(Value::Object(m)) if m.keys().all(|k| k.encode_utf16().count() <= 50) => {
            Some(Value::Object(m.clone()))
        }
        Some(_) => return Err(Failure::Validation("settings".into())),
    };
    if let Some(r) =
        plugin_admin_denied(&state, &principal, &Method::PATCH, &headers, ADMIN).await?
    {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    let change = Change {
        settings,
        enabled,
        approve_content,
        approve_in_process,
        approve_host_scopes,
        approve_contributions,
    };
    let scopes_changed = change.approve_host_scopes.is_some();
    match rt.svc.configure(&name, &change, actor(&principal)).await {
        Err(e) => return Ok(refused(&e)),
        // A disabled package, or other host scopes, ends its live calls.
        Ok(row) if !row.enabled || scopes_changed => {
            super::plugin_host::revoke_plugin_tokens(&name);
        }
        Ok(_) => {}
    }
    Ok(match rt.svc.package_view(&name).await {
        Ok(v) => Reply::ok(v),
        Err(e) => refused(&e),
    })
}

/// `PUT /api/plugin-packages/{name}/secrets/{key}` `{ value: string | null }`.
pub(crate) async fn set_secret(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((name, key)): Path<(String, String)>,
    body: Bytes,
) -> Result<Reply, Failure> {
    name_param(&name)?;
    if key.encode_utf16().count() > 64 {
        return Err(Failure::Validation("params".into()));
    }
    let o = object_body(&headers, &body)?;
    let value = match o.get("value") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if s.encode_utf16().count() <= MAX_SECRET_LENGTH => Some(s.clone()),
        _ => return Err(Failure::Validation("value".into())),
    };
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::PUT, &headers, ADMIN).await? {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    Ok(
        match rt
            .svc
            .set_secret(&name, &key, value.as_deref(), actor(&principal))
            .await
        {
            Ok(()) => Reply::ok(json!({ "saved": true })),
            Err(e) => refused(&e),
        },
    )
}

/// `DELETE /api/plugin-packages/{name}`.
pub(crate) async fn uninstall(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    name_param(&name)?;
    if let Some(r) =
        plugin_admin_denied(&state, &principal, &Method::DELETE, &headers, ADMIN).await?
    {
        return Ok(r);
    }
    let rt = state.plugins().await?;
    Ok(match rt.svc.uninstall(&name, actor(&principal)).await {
        Ok(()) => {
            super::plugin_host::revoke_plugin_tokens(&name);
            Reply::ok(json!({ "uninstalled": true }))
        }
        Err(e) => refused(&e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_map_codes_to_node_statuses() {
        for (code, status) in [
            ("not_found", 404),
            ("exists", 409),
            ("invalid", 400),
            ("incomplete", 409),
            ("conflict", 409),
            ("internal", 500),
        ] {
            let r = refused(&PluginPackageError::new(code, "x"));
            let res = axum::response::IntoResponse::into_response(r);
            assert_eq!(res.status().as_u16(), status, "{code}");
        }
        let body = refused(&PluginPackageError::new(
            "not_found",
            "Plugin package not found: a",
        ));
        assert_eq!(
            body.body(),
            &json!({ "error": "Plugin package not found: a", "problems": ["Plugin package not found: a"] })
        );
    }

    #[test]
    fn install_schema_matches_elysia() {
        let o = |v: Value| v.as_object().cloned().unwrap_or_default();
        assert!(
            opt_string(
                &o(json!({"path": "rel/dir"})),
                "path",
                1,
                1000,
                Some(&PATH_RX)
            )
            .is_err()
        );
        assert!(opt_string(&o(json!({"path": "/abs"})), "path", 1, 1000, Some(&PATH_RX)).is_ok());
        assert!(
            opt_string(
                &o(json!({"path": "C:\\x"})),
                "path",
                1,
                1000,
                Some(&PATH_RX)
            )
            .is_ok()
        );
        assert!(
            opt_string(
                &o(json!({"url": "http://x.example"})),
                "url",
                9,
                2000,
                Some(&URL_RX)
            )
            .is_err()
        );
        assert!(opt_string(&o(json!({"sha256": "ab"})), "sha256", 0, 71, Some(&SHA_RX)).is_err());
        assert!(
            opt_string(
                &o(json!({"bundled": "a"})),
                "bundled",
                2,
                50,
                Some(&BUNDLED_RX)
            )
            .is_err()
        );
        assert!(opt_bool(&o(json!({"upgrade": "yes"})), "upgrade").is_err());
        assert!(approval(&o(json!({"approveContent": 1})), "approveContent").is_err());
        assert!(name_param(&"a".repeat(51)).is_err());
    }

    #[test]
    fn sandbox_view_says_why_nothing_runs() {
        use octipus_plugins::declarations::SandboxHost;
        let v = sandbox_view(&SandboxHost {
            required: true,
            runner: Some("bwrap".into()),
            unavailable: None,
        });
        assert_eq!(v["summary"], "active runner bwrap");
        assert_eq!(v["setting"], "required");
        let v = sandbox_view(&SandboxHost {
            required: false,
            runner: None,
            unavailable: None,
        });
        assert_eq!(
            v["summary"],
            "unavailable: no sandbox runner (plugins.sandbox is off: local plugins run unsandboxed; marketplace plugins do not run)"
        );
    }
}
