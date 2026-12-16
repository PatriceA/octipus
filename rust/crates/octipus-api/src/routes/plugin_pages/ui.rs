//! Plugin pages and dashboards (src/plugins/packages/ui.ts, dashboard-data.ts):
//! the sidebar's list, the static UI files, a dashboard's layout and the
//! check of a widget's data.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_models::js::encode_uri_component;
use octipus_plugins::manifest::is_plain_relative_path;
use octipus_plugins::service::PackageRow;
use octipus_plugins::zod::{ArrCheck, Issue, S, Seg, StrCheck};
use serde_json::{Map, Value, json};

use super::{
    Out, Params, content_mismatch, db, find_row, invalid, max_len, name_ok, ok, param,
    protection_approval, reply, rest_after, run_problem, runtime,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};
use crate::plugin_runtime::PluginRuntime;

const PREFIX: &str = "/api/plugin-ui";

/// `CONTENT_TYPES`: what is served, by extension.
fn content_type(rel: &str) -> Option<&'static str> {
    Some(match ext(rel).as_str() {
        ".html" | ".htm" => "text/html; charset=utf-8",
        ".css" => "text/css; charset=utf-8",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".json" | ".map" => "application/json; charset=utf-8",
        ".txt" => "text/plain; charset=utf-8",
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".ico" => "image/x-icon",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        _ => return None,
    })
}

/// `extname(p).toLowerCase()`: from the last dot of the last segment, not a leading one.
fn ext(p: &str) -> String {
    let base = p.rsplit('/').next().unwrap_or(p);
    match base.rfind('.') {
        Some(i) if i > 0 && base[..i].chars().any(|c| c != '.') => base[i..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const VERIFY_TTL: Duration = Duration::from_mins(1);

/// `uiFileUrl`.
fn file_url(name: &str, rel: &str) -> String {
    let segs: Vec<String> = rel.split('/').map(encode_uri_component).collect();
    format!("{PREFIX}/{}/{}", encode_uri_component(name), segs.join("/"))
}

/// `pluginUiCsp(base)`.
pub(crate) fn csp(base: &str) -> String {
    [
        "default-src 'none'".to_owned(),
        format!("script-src {base}"),
        format!("style-src {base}"),
        format!("img-src {base} data:"),
        format!("font-src {base}"),
        format!("media-src {base}"),
        "connect-src 'none'".to_owned(),
        "frame-src 'none'".to_owned(),
        "worker-src 'none'".to_owned(),
        "object-src 'none'".to_owned(),
        "form-action 'none'".to_owned(),
        "base-uri 'none'".to_owned(),
        "frame-ancestors 'self'".to_owned(),
        "sandbox allow-scripts".to_owned(),
    ]
    .join("; ")
}

/// `HOST_RE`.
fn host_ok(h: &str) -> bool {
    let port_ok = |rest: &str| {
        rest.is_empty()
            || rest.strip_prefix(':').is_some_and(|p| {
                (1..=5).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_digit())
            })
    };
    if let Some(inner) = h.strip_prefix('[') {
        return inner.split_once(']').is_some_and(|(ip, rest)| {
            !ip.is_empty()
                && ip
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() || c == b':' || c == b'.')
                && port_ok(rest)
        });
    }
    let (name, rest) = h.find(':').map_or((h, ""), |i| (&h[..i], &h[i..]));
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
        && port_ok(rest)
}

/// `uiBaseUrl`: forwarded host and protocol count only from a trusted proxy.
pub(crate) fn base_url(headers: &HeaderMap, name: &str, trusted: bool) -> Option<String> {
    let first = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let fwd_host = trusted.then(|| first("x-forwarded-host")).flatten();
    let fwd_proto = trusted
        .then(|| first("x-forwarded-proto").map(|p| p.to_ascii_lowercase()))
        .flatten();
    // `new URL(request.url).host`: lower-cased, the default port dropped.
    let own = || {
        let h = first("host").unwrap_or_default().to_ascii_lowercase();
        h.strip_suffix(":80")
            .map_or_else(|| h.clone(), str::to_owned)
    };
    let host = fwd_host.unwrap_or_else(own);
    let proto = match fwd_proto.as_deref() {
        Some(p @ ("https" | "http")) => p.to_owned(),
        _ => "http".to_owned(),
    };
    host_ok(&host).then(|| format!("{proto}://{host}{PREFIX}/{}/", encode_uri_component(name)))
}

/// `fetchDestAllowed`.
pub(crate) fn fetch_dest_allowed(rel: &str, dest: Option<&str>, secure: bool) -> bool {
    let Some(dest) = dest.filter(|d| !d.is_empty()) else {
        return !secure;
    };
    match ext(rel).as_str() {
        ".html" | ".htm" => dest == "iframe",
        ".js" | ".mjs" => dest == "script",
        ".css" => dest == "style",
        ".woff" | ".woff2" => dest == "font",
        ".svg" | ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".ico" => dest == "image",
        e => dest == "empty" && e == ".map",
    }
}

/// `isSecureOrigin`.
pub(crate) fn secure_origin(base: &str) -> bool {
    let Ok(u) = url::Url::parse(base) else {
        return false;
    };
    let host = u.host_str().unwrap_or("");
    u.scheme() == "https"
        || ["localhost", "127.0.0.1", "[::1]"].contains(&host)
        || host.ends_with(".localhost")
}

static VERIFIED: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(Mutex::default);

/// `contentStillApproved`: the files hash to the approved hash (cached a minute).
async fn content_still_approved(rt: &PluginRuntime, row: &PackageRow) -> bool {
    let Some(hash) = row.content_hash.clone() else {
        return false;
    };
    if let Some((h, at)) = VERIFIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&row.name)
        && *h == hash
        && at.elapsed() < VERIFY_TTL
    {
        return true;
    }
    let dir = rt.svc.package_dir(&row.name);
    let (name, version) = (row.name.clone(), row.version.clone());
    let actual = tokio::task::spawn_blocking(move || {
        octipus_plugins::integrity::hash_package_content(&dir, &name, &version, false)
    })
    .await;
    let mut map = VERIFIED.lock().unwrap_or_else(PoisonError::into_inner);
    match actual {
        Ok(Ok(a)) if a == hash => {
            map.insert(row.name.clone(), (a, Instant::now()));
            true
        }
        Ok(Ok(a)) => {
            map.remove(&row.name);
            tracing::warn!(pkg = %row.name, recorded = %hash, actual = %a, "Plugin page files changed since they were approved; not served");
            false
        }
        err => {
            tracing::warn!(pkg = %row.name, ?err, "Plugin page files could not be hashed; not served");
            false
        }
    }
}

/// `uiDirOf`.
fn ui_dir(m: &Value) -> String {
    m.get("ui")
        .and_then(|u| u.get("dir"))
        .and_then(Value::as_str)
        .unwrap_or("ui")
        .to_owned()
}

/// `readUiFile`: the bytes and type, or `None` for a 404.
async fn read_ui_file(
    rt: &PluginRuntime,
    name: &str,
    rel: &str,
) -> Result<Option<(Vec<u8>, &'static str)>, Failure> {
    if !name_ok(name) || !is_plain_relative_path(rel) {
        return Ok(None);
    }
    let Some(ct) = content_type(rel) else {
        return Ok(None);
    };
    let Some(row) = find_row(rt, name).await?.filter(|r| r.enabled) else {
        return Ok(None);
    };
    if row.manifest.get("ui").is_none_or(Value::is_null) || content_mismatch(rt, name) {
        return Ok(None);
    }
    if !content_still_approved(rt, &row).await || run_problem(rt, name).await.is_some() {
        return Ok(None);
    }
    let pkg = rt.svc.package_dir(name);
    let dir = ui_dir(&row.manifest);
    let rel = rel.to_owned();
    Ok(
        tokio::task::spawn_blocking(move || safe_read(&pkg, &dir, &rel))
            .await
            .ok()
            .flatten()
            .map(|b| (b, ct)),
    )
}

/// The file `rel` under `pkg/dir`, only as a regular file reached without a link.
pub(crate) fn safe_read(pkg: &FsPath, dir: &str, rel: &str) -> Option<Vec<u8>> {
    let join = |base: &FsPath, p: &str| p.split('/').fold(base.to_path_buf(), |acc, s| acc.join(s));
    let root = join(pkg, dir);
    let file = join(&root, rel);
    if !file.starts_with(&root) || file == root {
        return None;
    }
    let real_pkg = std::fs::canonicalize(pkg).ok()?;
    let real_root = std::fs::canonicalize(&root).ok()?;
    let real_file: PathBuf = std::fs::canonicalize(&file).ok()?;
    if real_root != join(&real_pkg, dir)
        || real_file != join(&real_root, rel)
        || !real_file.starts_with(&real_root)
    {
        return None;
    }
    let meta = std::fs::symlink_metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    std::fs::read(&file).ok()
}

fn not_found_text() -> Response {
    let mut res = crate::pipeline::explicit(StatusCode::NOT_FOUND, "Not found".into_response());
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain;charset=utf-8"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; sandbox"),
    );
    res
}

/// Whether the socket peer is a trusted proxy (`isTrustedProxy`).
async fn peer_trusted(state: &AppState, peer: Option<SocketAddr>) -> bool {
    let Some(peer) = peer else { return false };
    let Some(settings) = (match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    }) else {
        return false;
    };
    let ip = peer.ip().to_canonical();
    crate::pipeline::client_ip::parse_trusted(&settings.trusted_proxies)
        .is_ok_and(|list| list.iter().any(|n| n.contains(&ip)))
}

/// `GET /api/plugin-ui/{name}/{*}`: public, as Node's.
pub(crate) async fn file(State(state): State<Arc<AppState>>, req: Request) -> Out {
    let path = req.uri().path().to_owned();
    // `/api/plugin-ui/<name>/…`: the name as the router decoded it.
    let raw_name = path
        .strip_prefix("/api/plugin-ui/")
        .and_then(|r| r.split('/').next())
        .unwrap_or("");
    let name = super::decode_uri_component(raw_name).unwrap_or_default();
    let rel = rest_after(&path, &format!("/plugin-ui/{name}/"));
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let trusted = peer_trusted(&state, peer).await;
    let headers = req.headers();
    let Some(base) = base_url(headers, &name, trusted) else {
        return Ok(not_found_text());
    };
    let dest = headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok());
    if !fetch_dest_allowed(&rel, dest, secure_origin(&base)) {
        return Ok(not_found_text());
    }
    let rt = runtime(&state).await?;
    let Some((bytes, ct)) = read_ui_file(&rt, &name, &rel).await? else {
        return Ok(not_found_text());
    };
    let mut res = Response::new(Body::from(bytes));
    let h = res.headers_mut();
    let csp = csp(&base);
    for (k, v) in [
        ("content-type", ct),
        ("content-security-policy", csp.as_str()),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-cache"),
        ("cross-origin-opener-policy", "same-origin"),
        ("access-control-allow-origin", "*"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=(), usb=(), clipboard-read=(), clipboard-write=()",
        ),
        ("vary", "Sec-Fetch-Dest"),
    ] {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k, v);
        }
    }
    Ok(res)
}

/// The names of the enabled packages, in the database's order.
async fn enabled_names(state: &AppState) -> Result<Vec<String>, Failure> {
    Ok(
        sqlx::query_scalar("SELECT name FROM plugin_packages WHERE enabled ORDER BY name")
            .fetch_all(&db(state)?)
            .await?,
    )
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn title(row: &PackageRow) -> Value {
    row.manifest.get("title").cloned().unwrap_or(Value::Null)
}

/// `servable`: files unchanged and runnable here.
async fn servable(rt: &PluginRuntime, row: &PackageRow) -> bool {
    row.content_hash.is_some()
        && !content_mismatch(rt, &row.name)
        && run_problem(rt, &row.name).await.is_none()
}

/// `GET /api/plugin-ui`: `{ pages, dashboards }` of the enabled packages.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Out {
    if !principal.is_authenticated() {
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    }
    let names = enabled_names(&state).await?;
    if names.is_empty() {
        return Ok(ok(json!({ "pages": [], "dashboards": [] })));
    }
    let rt = runtime(&state).await?;
    let db = db(&state)?;
    let mut rows = Vec::new();
    for n in &names {
        if let Some(r) = find_row(&rt, n).await?.filter(|r| r.enabled) {
            rows.push(r);
        }
    }
    let mut pages = Vec::new();
    for row in &rows {
        let ui = row.manifest.get("ui").filter(|u| !u.is_null());
        let approval = protection_approval(&db, &row.name).await?;
        if (ui.is_none() && approval.is_none()) || row.content_hash.is_none() {
            continue;
        }
        if content_mismatch(&rt, &row.name) || run_problem(&rt, &row.name).await.is_some() {
            continue;
        }
        let list: Vec<Value> = ui
            .and_then(|u| u.get("pages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if approval.is_some() {
            let first = list.first();
            pages.push(json!({
                "plugin": row.name, "pluginTitle": title(row),
                "path": first.and_then(|p| p.get("path")).cloned().unwrap_or_else(|| "_protected".into()),
                "title": first.and_then(|p| p.get("title")).cloned().unwrap_or_else(|| title(row)),
                "icon": first.and_then(|p| p.get("icon")).cloned().unwrap_or(Value::Null),
                "src": "", "protected": true,
            }));
            continue;
        }
        for page in &list {
            pages.push(json!({
                "plugin": row.name, "pluginTitle": title(row),
                "path": page.get("path"), "title": page.get("title"),
                "icon": page.get("icon").cloned().unwrap_or(Value::Null),
                "src": file_url(&row.name, s(page, "entry").unwrap_or("")),
            }));
        }
    }
    let mut dashboards = Vec::new();
    for row in &rows {
        let ds = row
            .manifest
            .get("dashboards")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if ds.is_empty() || !servable(&rt, row).await {
            continue;
        }
        for d in &ds {
            dashboards.push(json!({
                "plugin": row.name, "pluginTitle": title(row), "id": d.get("id"),
                "title": d.get("title"), "icon": d.get("icon").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Ok(ok(json!({ "pages": pages, "dashboards": dashboards })))
}

/// `enabledDashboard`: the row and the dashboard, of an enabled, servable package.
pub(crate) async fn enabled_dashboard(
    rt: &PluginRuntime,
    name: &str,
    id: &str,
) -> Result<Option<(PackageRow, Value)>, Failure> {
    let Some(row) = find_row(rt, name).await?.filter(|r| r.enabled) else {
        return Ok(None);
    };
    let Some(d) = row
        .manifest
        .get("dashboards")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|d| s(d, "id") == Some(id)))
        .cloned()
    else {
        return Ok(None);
    };
    Ok(servable(rt, &row).await.then_some((row, d)))
}

/// `dashboardView`.
fn dashboard_view(row: &PackageRow, d: &Value) -> Value {
    let widgets: Vec<Value> = d
        .get("widgets")
        .and_then(Value::as_array)
        .map(|ws| {
            ws.iter()
                .map(|w| {
                    json!({
                        "id": w.get("id"), "type": w.get("type"), "title": w.get("title"),
                        "width": w.get("width").cloned().unwrap_or_else(|| 1.into()),
                        "refreshSeconds": w.get("refreshSeconds").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "plugin": row.name, "pluginTitle": title(row), "id": d.get("id"), "title": d.get("title"),
        "icon": d.get("icon").cloned().unwrap_or(Value::Null), "widgets": widgets,
    })
}

/// `GET /api/plugins/{name}/dashboards/{id}`.
pub(crate) async fn dashboard(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
) -> Out {
    let (name, id) = (param(&p, "name"), param(&p, "id"));
    if !max_len(name, 50) || !max_len(id, 40) {
        return Err(invalid("params"));
    }
    if !principal.is_authenticated() {
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    }
    let rt = runtime(&state).await?;
    Ok(match enabled_dashboard(&rt, name, id).await? {
        Some((row, d)) => ok(dashboard_view(&row, &d)),
        None => reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "No such dashboard", "code": "not_found" }),
        ),
    })
}

// ── widget data (src/plugins/packages/dashboard-data.ts) ─────────────────

pub(crate) const MAX_WIDGET_JSON: usize = 256 * 1024;

fn text(max: usize) -> S {
    S::Str(vec![StrCheck::Max(max, None)])
}

fn opt(key: &'static str, s: S) -> (&'static str, S, bool) {
    (key, s, true)
}

fn req(key: &'static str, s: S) -> (&'static str, S, bool) {
    (key, s, false)
}

fn tone() -> S {
    S::Enum(&["good", "warn", "bad", "neutral"], None)
}

fn wkey() -> S {
    S::Str(vec![StrCheck::Min(1, None), StrCheck::Max(64, None)])
}

/// `value`: string ≤ 500, number, boolean or null (null stands in as `false`, see [`nulls_as_false`]).
fn wvalue() -> S {
    S::Union(vec![
        text(500),
        S::Num {
            int: None,
            min: None,
            max: None,
        },
        S::Bool,
    ])
}

fn link() -> S {
    S::Obj(
        vec![req("url", text(2000)), opt("label", text(200))],
        vec![],
    )
}

#[allow(clippy::too_many_lines)] // the five zod schemas of dashboard-data.ts
fn widget_schema(kind: &str) -> Option<S> {
    let updated = || opt("updatedAt", text(40));
    Some(match kind {
        "stat" => S::Obj(
            vec![
                req(
                    "value",
                    S::Union(vec![
                        S::Num {
                            int: None,
                            min: None,
                            max: None,
                        },
                        text(40),
                    ]),
                ),
                opt("label", text(100)),
                opt("unit", text(20)),
                opt(
                    "delta",
                    S::Num {
                        int: None,
                        min: None,
                        max: None,
                    },
                ),
                opt("tone", tone()),
                opt("caption", text(200)),
                updated(),
            ],
            vec![],
        ),
        "list" => S::Obj(
            vec![
                req(
                    "items",
                    S::Arr(
                        Box::new(S::Obj(
                            vec![
                                req("title", text(200)),
                                opt("subtitle", text(300)),
                                opt("value", text(60)),
                                opt("tone", tone()),
                                opt("link", link()),
                            ],
                            vec![],
                        )),
                        vec![ArrCheck::Max(100, None)],
                    ),
                ),
                updated(),
            ],
            vec![],
        ),
        "table" => S::Obj(
            vec![
                req(
                    "columns",
                    S::Arr(
                        Box::new(S::Obj(
                            vec![
                                req("key", wkey()),
                                req("label", text(100)),
                                opt("align", S::Enum(&["left", "right"], None)),
                            ],
                            vec![],
                        )),
                        vec![ArrCheck::Min(1, None), ArrCheck::Max(20, None)],
                    ),
                ),
                req(
                    "rows",
                    S::Arr(
                        Box::new(S::Obj(
                            vec![
                                req(
                                    "values",
                                    S::Rec(Box::new(wkey()), Box::new(wvalue()), vec![]),
                                ),
                                opt("tone", tone()),
                                opt("link", link()),
                            ],
                            vec![],
                        )),
                        vec![ArrCheck::Max(500, None)],
                    ),
                ),
                updated(),
            ],
            vec![],
        ),
        "chart" => S::Obj(
            vec![
                req("kind", S::Enum(&["bar", "line", "area", "pie"], None)),
                req("x", wkey()),
                req(
                    "series",
                    S::Arr(
                        Box::new(S::Obj(
                            vec![req("key", wkey()), req("label", text(100))],
                            vec![],
                        )),
                        vec![ArrCheck::Min(1, None), ArrCheck::Max(8, None)],
                    ),
                ),
                req(
                    "points",
                    S::Arr(
                        Box::new(S::Rec(Box::new(wkey()), Box::new(wvalue()), vec![])),
                        vec![ArrCheck::Max(500, None)],
                    ),
                ),
                updated(),
            ],
            vec![],
        ),
        "text" => S::Obj(vec![req("text", text(20_000)), updated()], vec![]),
        _ => return None,
    })
}

/// The record values (`rows[].values`, `points[]`) with `null` as `false`:
/// the zod port has no `z.null()`, and `false` passes exactly where `null` does.
// ponytail: add `S::Null` to octipus-plugins' zod when that crate is next touched.
fn nulls_as_false(kind: &str, v: &Value) -> Value {
    let mut v = v.clone();
    let fix = |m: &mut Value| {
        if let Some(o) = m.as_object_mut() {
            for x in o.values_mut() {
                if x.is_null() {
                    *x = Value::Bool(false);
                }
            }
        }
    };
    let list = match kind {
        "table" => v.get_mut("rows"),
        "chart" => v.get_mut("points"),
        _ => None,
    };
    if let Some(Value::Array(items)) = list {
        for item in items {
            if kind == "table" {
                if let Some(values) = item.get_mut("values") {
                    fix(values);
                }
            } else {
                fix(item);
            }
        }
    }
    v
}

fn issue_path(i: &Issue) -> String {
    let p: Vec<String> = i
        .path
        .iter()
        .map(|s| match s {
            Seg::Key(k) => k.clone(),
            Seg::Index(n) => n.to_string(),
        })
        .collect();
    if p.is_empty() {
        "(root)".into()
    } else {
        p.join(".")
    }
}

/// `payloadOf`: the tool result's structured content, else its first text block as JSON.
fn payload_of(result: &Value) -> Result<Value, String> {
    let Some(r) = result.as_object() else {
        return Err("The tool returned nothing".into());
    };
    let first_text = r
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .find(|x| x.get("type").and_then(Value::as_str) == Some("text"))
        })
        .and_then(|x| x.get("text"));
    if r.get("isError") == Some(&Value::Bool(true)) {
        let why = first_text.and_then(Value::as_str).map_or_else(
            || "no reason given".to_owned(),
            |t| t.chars().take(300).collect(),
        );
        return Err(format!("The tool failed: {why}"));
    }
    if let Some(sc) = r
        .get("structuredContent")
        .filter(|v| v.is_object() || v.is_array())
    {
        return Ok(sc.clone());
    }
    let Some(t) = first_text.and_then(Value::as_str) else {
        return Err("The tool returned no JSON (structured content, or a text block)".into());
    };
    if t.encode_utf16().count() > MAX_WIDGET_JSON {
        return Err(format!(
            "The widget's data is over {MAX_WIDGET_JSON} characters"
        ));
    }
    serde_json::from_str(t)
        .map(octipus_models::js::normalize)
        .map_err(|_| "The tool's text is not JSON".into())
}

/// `linkAllowed`: https, no credentials, a host of `network`.
pub(crate) fn link_allowed(url: &str, network: &[String]) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let host = u.host_str().unwrap_or("");
    octipus_tools::egress_proxy::host_allowed(network, host, u.port().unwrap_or(443))
}

static PUBLIC: LazyLock<Mutex<HashMap<String, (bool, Instant)>>> = LazyLock::new(Mutex::default);

/// `linkHostPublic`: not an IP literal or local name, resolving to public addresses only.
async fn link_host_public(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let h = h.strip_suffix('.').unwrap_or(&h).to_owned();
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() || !h.contains('.') || local_name(&h) {
        return false;
    }
    if let Some((p, at)) = PUBLIC
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&h)
        && at.elapsed() < Duration::from_mins(5)
    {
        return *p;
    }
    let ok = octipus_models::ssrf::system_resolve(h.clone())
        .await
        .is_ok_and(|a| {
            !a.is_empty() && a.iter().all(|ip| !octipus_models::ssrf::is_private_ip(*ip))
        });
    let mut map = PUBLIC.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() > 1000 {
        map.clear();
    }
    map.insert(h, (ok, Instant::now()));
    ok
}

/// `LOCAL_NAME_RE`.
fn local_name(h: &str) -> bool {
    [
        "localhost",
        "local",
        "internal",
        "intranet",
        "lan",
        "home",
        "corp",
        "home.arpa",
    ]
    .iter()
    .any(|n| h == *n || h.ends_with(&format!(".{n}")))
}

/// `widgetData`: the data to draw, or why it cannot be drawn.
pub(crate) async fn widget_data(
    result: &Value,
    kind: &str,
    network: &[String],
) -> Result<Value, String> {
    let payload = payload_of(result)?;
    if super::json_len(&payload) > MAX_WIDGET_JSON {
        return Err(format!(
            "The widget's data is over {MAX_WIDGET_JSON} characters"
        ));
    }
    let mut value = payload;
    if let Some(o) = value.as_object_mut()
        && let Some(t) = o.get("type")
    {
        if t.as_str() != Some(kind) {
            let shown = match t {
                Value::String(s) => s.clone(),
                Value::Null => "null".into(),
                Value::Object(_) => "[object Object]".into(),
                Value::Array(a) => a
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
                    .collect::<Vec<_>>()
                    .join(","),
                other => other.to_string(),
            };
            return Err(format!(
                "The tool returned {shown} data for a {kind} widget"
            ));
        }
        o.remove("type");
    }
    let schema = widget_schema(kind).ok_or_else(|| format!("Unknown widget type {kind}"))?;
    if let Err(issues) = schema.parse(&nulls_as_false(kind, &value)) {
        let first = issues.first();
        return Err(format!(
            "The data does not fit a {kind} widget: {}",
            first.map_or_else(
                || "invalid".to_owned(),
                |i| format!("{}: {}", issue_path(i), i.message)
            )
        ));
    }
    let mut data = Map::new();
    data.insert("type".into(), kind.into());
    if let Value::Object(o) = value {
        data.extend(o);
    }
    let data = Value::Object(data);
    let links: Vec<&str> = match kind {
        "list" => data["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i["link"]["url"].as_str())
            .collect(),
        "table" => data["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["link"]["url"].as_str())
            .collect(),
        _ => vec![],
    };
    if links.iter().any(|u| !link_allowed(u, network)) {
        return Err("A link goes to a host the plugin does not declare (links are https, to its network hosts only)".into());
    }
    let mut hosts: Vec<String> = links
        .iter()
        .filter_map(|u| url::Url::parse(u).ok()?.host_str().map(str::to_owned))
        .collect();
    hosts.dedup();
    for h in hosts {
        if !link_host_public(&h).await {
            return Err(
                "A link goes to a private or local address (links go to public hosts only)".into(),
            );
        }
    }
    if kind == "chart" {
        let series = data["series"].as_array().cloned().unwrap_or_default();
        let mut keys: Vec<&str> = series.iter().filter_map(|s| s["key"].as_str()).collect();
        keys.push(data["x"].as_str().unwrap_or(""));
        keys.sort_unstable();
        keys.dedup();
        if keys.len() != series.len() + 1 {
            return Err("The chart's x and series keys are not distinct".into());
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_and_dest() {
        assert_eq!(ext("a/b.HTML"), ".html");
        assert_eq!(ext(".hidden"), "");
        assert_eq!(ext("x"), "");
        assert_eq!(content_type("index.html"), Some("text/html; charset=utf-8"));
        assert_eq!(content_type("a.exe"), None);
        assert!(fetch_dest_allowed("index.html", Some("iframe"), true));
        assert!(!fetch_dest_allowed("index.html", Some("document"), true));
        assert!(!fetch_dest_allowed("index.html", None, true));
        assert!(fetch_dest_allowed("index.html", None, false));
        assert!(fetch_dest_allowed("a.map", Some("empty"), true));
        assert!(!fetch_dest_allowed("a.json", Some("empty"), true));
        assert!(fetch_dest_allowed("a.js", Some("script"), true));
    }

    #[test]
    fn base_urls() {
        let mut h = HeaderMap::new();
        h.insert("host", HeaderValue::from_static("Octi.Example:80"));
        h.insert("x-forwarded-host", HeaderValue::from_static("evil.test"));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(
            base_url(&h, "reader", false).as_deref(),
            Some("http://octi.example/api/plugin-ui/reader/")
        );
        assert_eq!(
            base_url(&h, "reader", true).as_deref(),
            Some("https://evil.test/api/plugin-ui/reader/")
        );
        h.insert("host", HeaderValue::from_static("bad host"));
        assert_eq!(base_url(&h, "reader", false), None);
        assert!(host_ok("[::1]:3000"));
        assert!(!host_ok("a:123456"));
        assert!(secure_origin("http://localhost:3000/x/"));
        assert!(secure_origin("http://app.localhost/x/"));
        assert!(!secure_origin("http://192.168.1.2/x/"));
        assert!(
            csp("https://h/api/plugin-ui/x/").contains("script-src https://h/api/plugin-ui/x/; ")
        );
        assert_eq!(file_url("x", "a b/c.html"), "/api/plugin-ui/x/a%20b/c.html");
    }

    #[test]
    fn ui_paths_never_leave_the_ui_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir_all(pkg.join("ui/sub")).unwrap();
        std::fs::write(pkg.join("ui/index.html"), "hi").unwrap();
        std::fs::write(pkg.join("ui/sub/a.js"), "js").unwrap();
        std::fs::write(pkg.join("secret.txt"), "no").unwrap();
        std::fs::write(tmp.path().join("outside.txt"), "no").unwrap();
        assert_eq!(
            safe_read(&pkg, "ui", "index.html").as_deref(),
            Some(&b"hi"[..])
        );
        assert_eq!(
            safe_read(&pkg, "ui", "sub/a.js").as_deref(),
            Some(&b"js"[..])
        );
        // The route refuses these before reading; the reader refuses them too.
        for rel in [
            "../secret.txt",
            "sub/../../secret.txt",
            "../../outside.txt",
            "missing.html",
            "sub",
        ] {
            assert!(safe_read(&pkg, "ui", rel).is_none(), "{rel}");
            assert!(!is_plain_relative_path(rel) || rel == "missing.html" || rel == "sub");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(pkg.join("secret.txt"), pkg.join("ui/link.txt")).unwrap();
            assert!(safe_read(&pkg, "ui", "link.txt").is_none());
            std::os::unix::fs::symlink(tmp.path(), pkg.join("ui/up")).unwrap();
            assert!(safe_read(&pkg, "ui", "up/outside.txt").is_none());
        }
    }

    #[tokio::test]
    async fn widget_data_checks() {
        let wrap = |v: Value| json!({ "content": [{ "type": "text", "text": v.to_string() }] });
        let stat = widget_data(&wrap(json!({"value": 3, "label": "x"})), "stat", &[])
            .await
            .unwrap();
        assert_eq!(stat, json!({"type": "stat", "value": 3, "label": "x"}));
        let e = widget_data(&wrap(json!({"type": "list", "value": 1})), "stat", &[])
            .await
            .unwrap_err();
        assert_eq!(e, "The tool returned list data for a stat widget");
        let e = widget_data(&wrap(json!({"value": 1, "extra": 1})), "stat", &[])
            .await
            .unwrap_err();
        assert!(
            e.starts_with("The data does not fit a stat widget: "),
            "{e}"
        );
        let t = json!({"columns": [{"key": "a", "label": "A"}], "rows": [{"values": {"a": null}}]});
        assert!(widget_data(&wrap(t), "table", &[]).await.is_ok());
        let l = json!({"items": [{"title": "t", "link": {"url": "https://x.example/"}}]});
        let e = widget_data(&wrap(l), "list", &[]).await.unwrap_err();
        assert!(e.starts_with("A link goes to a host the plugin does not declare"));
        let c =
            json!({"kind": "bar", "x": "a", "series": [{"key": "a", "label": "A"}], "points": []});
        assert_eq!(
            widget_data(&wrap(c), "chart", &[]).await.unwrap_err(),
            "The chart's x and series keys are not distinct"
        );
        let e = widget_data(
            &json!({"isError": true, "content": [{"type": "text", "text": "boom"}]}),
            "text",
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(e, "The tool failed: boom");
        assert_eq!(
            widget_data(&json!({"content": []}), "text", &[])
                .await
                .unwrap_err(),
            "The tool returned no JSON (structured content, or a text block)"
        );
        assert!(!link_host_public("127.0.0.1").await);
        assert!(!link_host_public("printer.local").await);
        assert!(!link_host_public("intranet").await);
    }
}
