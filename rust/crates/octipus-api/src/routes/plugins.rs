//! `/api/plugins`, `/api/plugins/{name}` and `/api/plugins/{name}/reload`
//! (src/api/routes/plugins.ts): the legacy in-process JavaScript plugins of
//! `~/.octipus/legacy-plugins/` (`legacyPluginsDir`).
//!
//! The Rust backend never loads JavaScript (decision D14), so no legacy
//! plugin is ever loaded here. Each directory holding a readable
//! `plugin.json` is listed with `disabled: true` and the reason, so the
//! plugin card says why it does not run; Node lists only plugins it loaded,
//! and with none present both answer the same. A reload always finds the
//! plugin not loaded (Node's `PluginReloadError`, 404).
//!
//! Guard: `pluginAdminDenied` — admin, then the token's scope (`api:read` for
//! the reads, `api:admin` for the reload), then for the reload the cross-site
//! check of a cookie-signed change.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

/// Why a legacy plugin is listed but does not run.
pub(crate) const DISABLED_REASON: &str = "In-process JavaScript plugins do not run on the Rust backend. Repackage it as a plugin package with runtime wasm (docs/PLUGIN-PACKAGES.md).";

const SCOPE_READ: &str = "api:read";
const SCOPE_ADMIN: &str = "api:admin";

/// `DESKTOP_ORIGINS` (src/api/desktop-origins.ts).
const DESKTOP_ORIGINS: [&str; 4] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:3008",
];

/// `legacyPluginsDir()`: `~/.octipus/legacy-plugins`.
fn legacy_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".octipus").join("legacy-plugins"))
}

/// `pluginAdminDenied(ctx, scope)` without the cross-site part.
fn admin_scope_denied(principal: &Principal, scope: &str) -> Option<Reply> {
    if let Some((status, body)) = admin_denied(principal) {
        return Some(Reply::status(status, body));
    }
    let ok = principal.user.as_ref().is_some_and(|u| {
        u.scopes.is_empty() || u.scopes.iter().any(|s| s == SCOPE_ADMIN || s == scope)
    });
    (!ok).then(|| {
        Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": format!("This API token lacks the {scope} scope") }),
        )
    })
}

/// `pluginAdminDenied(ctx, scope)` with the cross-site check
/// (src/api/plugin-route-guard.ts). `scope` is `api:read` or `api:admin`.
/// A bearer request skips the cross-site check; a cookie-signed change needs
/// this site's `Origin`/`Sec-Fetch-Site`.
pub(crate) async fn plugin_admin_denied(
    state: &AppState,
    principal: &Principal,
    method: &Method,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Option<Reply>, Failure> {
    if let Some(r) = admin_scope_denied(principal, scope) {
        return Ok(Some(r));
    }
    cross_site(state, method, headers).await
}

/// `pluginUserDenied(ctx, scope)`: signed in, the token's scope (`api:read`
/// or `api:write`), then the cross-site check.
#[allow(dead_code)] // used by the plugin page routes of this item
pub(crate) async fn plugin_user_denied(
    state: &AppState,
    principal: &Principal,
    method: &Method,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Option<Reply>, Failure> {
    if !principal.is_authenticated() {
        return Ok(Some(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )));
    }
    let ok = principal.user.as_ref().is_some_and(|u| {
        u.scopes.is_empty() || u.scopes.iter().any(|s| s == SCOPE_ADMIN || s == scope)
    });
    if !ok {
        return Ok(Some(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": format!("This API token lacks the {scope} scope") }),
        )));
    }
    cross_site(state, method, headers).await
}

/// `crossSiteDenied`: safe methods (`GET`, `HEAD`, `OPTIONS`) pass.
async fn cross_site(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
) -> Result<Option<Reply>, Failure> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(None);
    }
    let settings = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    Ok(cross_site_denied(headers, &settings.cors_origins))
}

/// `crossSiteDenied` for a non-safe method: a change signed by the session
/// cookie must come from this host, a configured CORS origin or the desktop app.
pub(crate) fn cross_site_denied(headers: &HeaderMap, cors_origins: &[String]) -> Option<Reply> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if header("authorization").is_some_and(|a| a.starts_with("Bearer ")) {
        return None;
    }
    let refuse = || {
        Some(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Cross-site request refused: a change signed by the session cookie must come from this site" }),
        ))
    };
    if let Some(origin) = headers.get("origin") {
        // A header that is not text is never this host nor an allowed origin.
        let Ok(origin) = origin.to_str() else {
            return refuse();
        };
        if origin == "null" {
            return refuse();
        }
        let allowed = cors_origins.iter().any(|o| o != "*" && o == origin)
            || DESKTOP_ORIGINS.contains(&origin);
        return if allowed || same_host(origin, headers) {
            None
        } else {
            refuse()
        };
    }
    match header("sec-fetch-site") {
        Some(site) if site != "same-origin" && site != "none" => refuse(),
        _ => None,
    }
}

/// `sameHost`: the origin's `host[:port]` equals the request's `Host` or
/// first `X-Forwarded-Host`, case-insensitively.
fn same_host(origin: &str, headers: &HeaderMap) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    let own = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    [own("host"), own("x-forwarded-host")]
        .into_iter()
        .flatten()
        .any(|h| h.eq_ignore_ascii_case(&host))
}

/// The tools of a manifest (`manifestTools`): `capabilities.tools`, else `tools`, else none.
fn manifest_tools(manifest: &Map<String, Value>) -> Vec<Value> {
    let tools = manifest
        .get("capabilities")
        .and_then(|c| c.get("tools"))
        .filter(|t| !t.is_null())
        .or_else(|| manifest.get("tools"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    tools
        .iter()
        .map(|t| Value::Object(present(t, &["name", "description", "parameters"])))
        .collect()
}

/// The keys of `v` among `keys`, in that order; an absent key stays absent
/// (JavaScript drops `undefined` from JSON).
fn present(v: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| v.get(*k).map(|x| ((*k).to_owned(), x.clone())))
        .collect()
}

/// One legacy plugin as listed: Node's fields, plus `disabled` and its reason.
fn entry(dir: &FsPath, manifest: &Map<String, Value>, with_main: bool) -> Value {
    let m = Value::Object(manifest.clone());
    let keys: &[&str] = if with_main {
        &["name", "version", "description", "author", "main"]
    } else {
        &["name", "version", "description", "author"]
    };
    let mut out = present(&m, keys);
    out.insert("directory".to_owned(), json!(dir.to_string_lossy()));
    out.insert("tools".to_owned(), Value::Array(manifest_tools(manifest)));
    out.insert("disabled".to_owned(), json!(true));
    out.insert("disabledReason".to_owned(), json!(DISABLED_REASON));
    Value::Object(out)
}

/// Every directory of `root` with a `plugin.json` object, in directory-name order.
pub(crate) fn legacy_plugins(root: &FsPath) -> Vec<(PathBuf, Map<String, Value>)> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .filter_map(|dir| {
            let text = std::fs::read_to_string(dir.join("plugin.json")).ok()?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => Some((dir, m)),
                _ => None,
            }
        })
        .collect()
}

fn installed() -> Vec<(PathBuf, Map<String, Value>)> {
    legacy_dir().map(|d| legacy_plugins(&d)).unwrap_or_default()
}

/// `GET /api/plugins`.
pub(crate) async fn list(Extension(principal): Extension<Principal>) -> Result<Reply, Failure> {
    if let Some(r) = admin_scope_denied(&principal, SCOPE_READ) {
        return Ok(r);
    }
    let plugins: Vec<Value> = tokio::task::spawn_blocking(installed)
        .await
        .map_err(|e| Failure::internal(format!("listing legacy plugins: {e}")))?
        .iter()
        .map(|(dir, m)| entry(dir, m, false))
        .collect();
    Ok(Reply::ok(json!({ "plugins": plugins })))
}

/// `GET /api/plugins/{name}`: a 200 with `error` when it is unknown (as Node).
pub(crate) async fn get(
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = admin_scope_denied(&principal, SCOPE_READ) {
        return Ok(r);
    }
    let found = tokio::task::spawn_blocking(installed)
        .await
        .map_err(|e| Failure::internal(format!("listing legacy plugins: {e}")))?
        .into_iter()
        .find(|(_, m)| m.get("name").and_then(Value::as_str) == Some(name.as_str()));
    Ok(Reply::ok(match found {
        Some((dir, m)) => entry(&dir, &m, true),
        None => json!({ "error": format!("Plugin \"{name}\" not found") }),
    }))
}

/// `POST /api/plugins/{name}/reload`: nothing is loaded, so always the 404 of
/// `reloadPlugin` for a plugin that is not loaded.
pub(crate) async fn reload(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) =
        plugin_admin_denied(&state, &principal, &Method::POST, &headers, SCOPE_ADMIN).await?
    {
        return Ok(r);
    }
    Ok(Reply::status(
        StatusCode::NOT_FOUND,
        json!({
            "error": format!("Failed to reload plugin: Plugin \"{name}\" is not loaded"),
            "restored": false,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn cross_site_rules() {
        let cors = vec!["https://app.example".to_owned(), "*".to_owned()];
        let denied = |p: &[(&'static str, &str)]| cross_site_denied(&headers(p), &cors).is_some();
        assert!(!denied(&[]));
        assert!(!denied(&[
            ("authorization", "Bearer x"),
            ("origin", "https://evil")
        ]));
        assert!(denied(&[("origin", "null")]));
        assert!(denied(&[
            ("origin", "https://evil"),
            ("host", "octi.local")
        ]));
        assert!(!denied(&[
            ("origin", "https://octi.local"),
            ("host", "OCTI.local")
        ]));
        assert!(!denied(&[
            ("origin", "http://h:8080"),
            ("x-forwarded-host", "h:8080, other")
        ]));
        assert!(!denied(&[("origin", "https://app.example")]));
        assert!(!denied(&[("origin", "tauri://localhost")]));
        assert!(denied(&[("sec-fetch-site", "same-site")]));
        assert!(!denied(&[("sec-fetch-site", "none")]));
    }

    #[test]
    fn legacy_plugins_are_listed_disabled() {
        let root = std::env::temp_dir().join(format!("octipus-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("b-plugin")).unwrap();
        std::fs::create_dir_all(root.join("a-plugin")).unwrap();
        std::fs::create_dir_all(root.join("no-manifest")).unwrap();
        std::fs::write(
            root.join("b-plugin/plugin.json"),
            r#"{"name":"b","version":"1.0.0","main":"index.js","capabilities":{"tools":[{"name":"t","description":"d","extra":1}]}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("a-plugin/plugin.json"),
            r#"{"name":"a","tools":[]}"#,
        )
        .unwrap();
        let found = legacy_plugins(&root);
        let names: Vec<_> = found.iter().map(|(_, m)| m["name"].clone()).collect();
        assert_eq!(names, [json!("a"), json!("b")]);
        let b = entry(&found[1].0, &found[1].1, true);
        assert_eq!(b["disabled"], json!(true));
        assert_eq!(b["disabledReason"], json!(DISABLED_REASON));
        assert_eq!(b["main"], json!("index.js"));
        assert_eq!(b["tools"], json!([{ "name": "t", "description": "d" }]));
        assert!(b.get("author").is_none());
        assert!(entry(&found[0].0, &found[0].1, false).get("main").is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Node's `loadPlugins` skips what it cannot load: a missing root, plain
    /// files, symlinks (`Dirent.isDirectory()` does not follow them) and
    /// directories whose `plugin.json` is absent, malformed or not an object.
    #[test]
    fn legacy_scan_skips_what_node_cannot_load() {
        let root = std::env::temp_dir().join(format!("octipus-legacy-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(legacy_plugins(&root).is_empty(), "missing root");
        for d in ["ok", "bad-json", "array", "manifest-dir"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("ok/plugin.json"), r#"{"name":"ok"}"#).unwrap();
        std::fs::write(root.join("bad-json/plugin.json"), "{not json").unwrap();
        std::fs::write(root.join("array/plugin.json"), "[]").unwrap();
        std::fs::create_dir_all(root.join("manifest-dir/plugin.json")).unwrap();
        std::fs::write(root.join("plugin.json"), r#"{"name":"root-file"}"#).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("ok"), root.join("link")).unwrap();
        let names: Vec<_> = legacy_plugins(&root)
            .into_iter()
            .map(|(dir, m)| (dir.file_name().unwrap().to_owned(), m["name"].clone()))
            .collect();
        assert_eq!(names, [("ok".into(), json!("ok"))]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `manifestTools` is `capabilities?.tools ?? tools ?? []`: only an absent
    /// or null `capabilities.tools` falls back; each tool keeps only `name`,
    /// `description` and `parameters`.
    #[test]
    fn manifest_tools_fallback_and_filtering() {
        let tools = |m: Value| manifest_tools(m.as_object().unwrap());
        let top = json!([{ "name": "top", "description": "d", "parameters": {} }]);
        let names = |v: Vec<Value>| v.iter().map(|t| t["name"].clone()).collect::<Vec<_>>();

        // Absent, null or non-object `capabilities`, or a null `tools` in it: fall back.
        for m in [
            json!({ "tools": top }),
            json!({ "capabilities": null, "tools": top }),
            json!({ "capabilities": "x", "tools": top }),
            json!({ "capabilities": {}, "tools": top }),
            json!({ "capabilities": { "tools": null }, "tools": top }),
        ] {
            assert_eq!(names(tools(m.clone())), [json!("top")], "{m}");
        }
        // An empty list wins over the top-level tools (`??` keeps `[]`).
        assert!(tools(json!({ "capabilities": { "tools": [] }, "tools": top })).is_empty());
        // A malformed (non-null, non-list) `capabilities.tools` does not fall
        // back either: it lists no tools.
        for bad in [json!("t"), json!({ "name": "t" }), json!(3), json!(false)] {
            let m = json!({ "capabilities": { "tools": bad }, "tools": top });
            assert!(tools(m.clone()).is_empty(), "{m}");
        }
        // Nothing anywhere, or a malformed top-level `tools`: none.
        assert!(tools(json!({})).is_empty());
        assert!(tools(json!({ "tools": "x" })).is_empty());
        assert!(tools(json!({ "tools": null })).is_empty());

        // Filtering: extra keys dropped, absent keys stay absent, null kept,
        // key order name/description/parameters; a non-object entry is `{}`.
        let listed = tools(json!({ "capabilities": { "tools": [
            { "parameters": { "type": "object" }, "extra": 1, "description": "d", "name": "a" },
            { "name": "b", "description": null },
            "junk",
        ] } }));
        assert_eq!(
            listed,
            [
                json!({ "name": "a", "description": "d", "parameters": { "type": "object" } }),
                json!({ "name": "b", "description": null }),
                json!({}),
            ]
        );
        let keys: Vec<_> = listed[0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["name", "description", "parameters"]);
    }
}
