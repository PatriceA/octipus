//! Marketplace, registries, revocations, listing pins, updates, previews
//! and consent of plugin packages (P3r-d `cc323130`, absorbed by 292b58ab):
//! src/api/routes/plugin-packages.ts (those routes) over
//! src/plugins/packages/{marketplace*,index-v2,registry-*,revocations,listing-pins,consent}.ts.
//!
//! Guard: `pluginAdminDenied` with `api:read` for the reads and `api:admin`
//! for the changes. The pipeline answers 401 before a handler runs; a signed-in
//! request with an invalid body, query or parameter gets 422 before the guard
//! (as Elysia's schema check runs first).
//!
//! Install previews live in this front's memory ([`previews`]), as Node keeps
//! them per process: an install that reaches another instance fails closed.
#![allow(clippy::result_large_err)] // the package service's error, as it is

pub(crate) mod index;
#[cfg(test)]
mod tests_pg;
pub(crate) mod ticks;
mod trust;

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post};
use octipus_plugins::marketplace::{MARKETPLACE_REGISTRY, MarketplaceSettings, iso};
use octipus_plugins::remote::{GuardedFetch, download_package_from};
use octipus_plugins::service::{ConsentRequest, InstallOptions, PluginPackageError, StagedPreview};
use regex::Regex;
use serde_json::{Map, Value, json};

#[allow(unused_imports)] // called by the parent's POST /api/plugin-packages
pub(crate) use index::{RegistryInstall, install_from_registry};
pub(crate) use trust::Trust;

use self::trust::{Cleared, Ctx};
use crate::pipeline::{Failure, Principal, Reply};
use crate::plugin_runtime::Service;
use crate::routes::plugins::plugin_admin_denied;
use crate::{AppState, NativeRoute};

const READ: &str = "api:read";
const ADMIN: &str = "api:admin";
/// `PREVIEW_TTL_MS`.
const PREVIEW_TTL_MS: i64 = 15 * 60_000;
/// `MAX_PREVIEWS`.
const MAX_PREVIEWS: usize = 20;
const MAX_PLUGIN_SECRET_LENGTH: usize = 10_000;

/// The routes of this module, for the parent to mount.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("plugin-packages"),
    };
    vec![
        (
            r("GET", "/api/plugin-packages/marketplace"),
            get(marketplace),
        ),
        (
            r("GET", "/api/plugin-packages/marketplace/asset"),
            get(asset),
        ),
        (r("GET", "/api/plugin-packages/registry"), get(registry)),
        (r("GET", "/api/plugin-packages/updates"), get(updates)),
        (
            r("GET", "/api/plugin-packages/revocations"),
            get(revocations),
        ),
        (
            r("DELETE", "/api/plugin-packages/revocations/{id}"),
            delete(clear_revocation),
        ),
        (r("DELETE", "/api/plugin-packages/pins"), delete(reset_pin)),
        (r("POST", "/api/plugin-packages/preview"), post(preview)),
        (r("POST", "/api/plugin-packages/install"), post(install)),
        (
            r("GET", "/api/plugin-packages/{name}/consent"),
            get(consent_view),
        ),
        (
            r("POST", "/api/plugin-packages/{name}/consent"),
            post(consent),
        ),
    ]
}

// ── Validation (the routes' TypeBox schemas) ────────────────────────────────

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| unreachable!("{e}"))
}
static NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9-]{1,49}$"));
static ID_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-fA-F-]{36}$"));
static HTTPS_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^https://"));
static PATH_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(/|[A-Za-z]:\\)"));
static BUNDLED_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9-]+$"));
static SHA_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(sha256:)?[0-9a-fA-F]{64}$"));
static HASH_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^sha256:[0-9a-f]{64}$"));

fn invalid(what: &str) -> Failure {
    Failure::Validation(what.to_owned())
}

/// A string within `min..=max` UTF-16 units matching `pattern` (`TypeBox` `t.String`).
fn string_ok(v: &str, min: usize, max: usize, pattern: Option<&Regex>) -> bool {
    let n = v.encode_utf16().count();
    (min..=max).contains(&n) && pattern.is_none_or(|p| p.is_match(v))
}

/// The JSON object body, else 422.
fn object(headers: &HeaderMap, body: &[u8]) -> Result<Map<String, Value>, Failure> {
    match crate::routes::settings::json_body(headers, body) {
        Some(Value::Object(o)) => Ok(o),
        _ => Err(invalid("body")),
    }
}

/// An optional string field; 422 when present and not fitting.
fn opt_str(
    o: &Map<String, Value>,
    key: &str,
    (min, max): (usize, usize),
    pattern: Option<&Regex>,
) -> Result<Option<String>, Failure> {
    match o.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if string_ok(s, min, max, pattern) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(key)),
    }
}

fn req_str(
    o: &Map<String, Value>,
    key: &str,
    range: (usize, usize),
    pattern: Option<&Regex>,
) -> Result<String, Failure> {
    opt_str(o, key, range, pattern)?.ok_or_else(|| invalid(key))
}

fn opt_bool(o: &Map<String, Value>, key: &str) -> Result<bool, Failure> {
    match o.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid(key)),
    }
}

/// The consent part of `POST /install` and `POST /{name}/consent`.
fn consent_body(o: &Map<String, Value>) -> Result<ConsentRequest, Failure> {
    let content_hash = req_str(o, "contentHash", (0, 71), Some(&HASH_RE))?;
    let accepted = match o.get("accepted") {
        Some(Value::Array(a)) if a.len() <= 1000 => a
            .iter()
            .map(|v| match v {
                Value::String(s) if string_ok(s, 0, 400, None) => Ok(s.clone()),
                _ => Err(invalid("accepted")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(invalid("accepted")),
    };
    let settings = match o.get("settings") {
        None => None,
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => return Err(invalid("settings")),
    };
    let secrets = match o.get("secrets") {
        None => Map::new(),
        Some(Value::Object(s))
            if s.values().all(|v| {
                v.as_str()
                    .is_some_and(|t| string_ok(t, 0, MAX_PLUGIN_SECRET_LENGTH, None))
            }) =>
        {
            s.clone()
        }
        Some(_) => return Err(invalid("secrets")),
    };
    Ok(ConsentRequest {
        content_hash,
        accepted,
        enable: opt_bool(o, "enable")?,
        settings,
        secrets,
    })
}

fn query_map(raw: Option<&str>) -> HashMap<String, String> {
    url::form_urlencoded::parse(raw.unwrap_or("").as_bytes())
        .into_owned()
        .collect()
}

fn name_param(name: &str) -> Result<(), Failure> {
    if string_ok(name, 0, 50, Some(&NAME_RE)) {
        Ok(())
    } else {
        Err(invalid("name"))
    }
}

// ── Shared ──────────────────────────────────────────────────────────────────

/// The refusal of a change (`refused`): its status and every problem; anything else a 500.
fn refused(err: &PluginPackageError) -> Reply {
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

fn internal(err: &PluginPackageError) -> Failure {
    Failure::internal(err.message.clone())
}

fn actor(principal: &Principal) -> String {
    principal
        .user
        .as_ref()
        .map(|u| u.id.clone())
        .unwrap_or_default()
}

async fn ctx(state: &Arc<AppState>) -> Result<Ctx, Failure> {
    let rt = state.plugins().await?;
    Ctx::new(Arc::clone(&rt.svc))
        .await
        .map_err(|e| internal(&e))
}

macro_rules! guard {
    ($state:expr, $principal:expr, $method:expr, $headers:expr, $scope:expr) => {
        if let Some(r) =
            plugin_admin_denied(&$state, &$principal, &$method, &$headers, $scope).await?
        {
            return Ok(r);
        }
    };
}

// ── Reads ───────────────────────────────────────────────────────────────────

/// `GET /marketplace`.
async fn marketplace(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let (text, category) = (q.get("q"), q.get("category"));
    if text.is_some_and(|t| !string_ok(t, 0, 200, None))
        || category.is_some_and(|c| !string_ok(c, 0, 40, None))
    {
        return Err(invalid("query"));
    }
    guard!(state, principal, Method::GET, headers, READ);
    let ctx = ctx(&state).await?;
    index::marketplace_listing(&ctx, text.map(String::as_str), category.map(String::as_str))
        .await
        .map(Reply::ok)
        .map_err(|e| internal(&e))
}

/// `GET /marketplace/asset`: a listed image, under a CSP that runs nothing.
async fn asset(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    let q = query_map(raw.as_deref());
    let Some(url) = q
        .get("url")
        .filter(|u| string_ok(u, 9, 2000, Some(&HTTPS_RE)))
    else {
        return Err(invalid("url"));
    };
    if let Some(r) = plugin_admin_denied(&state, &principal, &Method::GET, &headers, READ).await? {
        return Ok(r.into_response());
    }
    let served = async {
        let ctx = ctx(&state).await.map_err(|_| None)?;
        index::fetch_listing_asset(&ctx, url)
            .await
            .map_err(|e| {
                tracing::error!(err = %e.message, "plugin-packages: listing image failed");
                None
            })?
            .map_err(Some)
    }
    .await;
    Ok(match served {
        Ok((kind, bytes)) => {
            let mut res = Response::new(axum::body::Body::from(bytes.to_vec()));
            let h = res.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            h.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'"),
            );
            h.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("inline"),
            );
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            res
        }
        Err(Some((status, message))) => Reply::status(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            json!({ "error": message }),
        )
        .into_response(),
        Err(None) => Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "The image could not be served" }),
        )
        .into_response(),
    })
}

/// `GET /registry`.
async fn registry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    guard!(state, principal, Method::GET, headers, READ);
    let ctx = ctx(&state).await?;
    index::list_registry(&ctx)
        .await
        .map(Reply::ok)
        .map_err(|e| internal(&e))
}

/// `GET /updates`.
async fn updates(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    guard!(state, principal, Method::GET, headers, READ);
    let ctx = ctx(&state).await?;
    index::list_updates(&ctx)
        .await
        .map(|u| Reply::ok(json!(u)))
        .map_err(|e| internal(&e))
}

/// `GET /revocations`.
async fn revocations(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    guard!(state, principal, Method::GET, headers, READ);
    let ctx = ctx(&state).await?;
    trust::list_revocations(&ctx.db, &ctx.p)
        .await
        .map(|r| Reply::ok(json!(r)))
        .map_err(|e| internal(&e))
}

// ── Changes ─────────────────────────────────────────────────────────────────

/// `DELETE /revocations/{id}` (audited).
async fn clear_revocation(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if !ID_RE.is_match(&id) {
        return Err(invalid("id"));
    }
    let reason = req_str(&object(&headers, &body)?, "reason", (3, 500), None)?;
    guard!(state, principal, Method::DELETE, headers, ADMIN);
    let ctx = ctx(&state).await?;
    match trust::clear_revocation(&ctx, &id, &actor(&principal), &reason)
        .await
        .map_err(|e| internal(&e))?
    {
        Cleared::Gone => Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "No such revocation in force" }),
        )),
        Cleared::Refused(m) => Ok(Reply::status(StatusCode::CONFLICT, json!({ "error": m }))),
        Cleared::Done(row) => Ok(Reply::ok(json!({
            "cleared": true, "id": row.id, "note": "If the marketplace still lists it, its next index revokes it again.",
        }))),
    }
}

/// `DELETE /pins` (audited): the next index read pins that version afresh.
async fn reset_pin(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply, Failure> {
    let o = object(&headers, &body)?;
    let registry = req_str(&o, "registry", (1, 100), None)?;
    let name = req_str(&o, "name", (1, 50), None)?;
    let version = req_str(&o, "version", (1, 100), None)?;
    let reason = req_str(&o, "reason", (3, 500), None)?;
    guard!(state, principal, Method::DELETE, headers, ADMIN);
    let ctx = ctx(&state).await?;
    let url = if registry == MARKETPLACE_REGISTRY {
        match &ctx.p.marketplace {
            MarketplaceSettings::Off => None,
            s => s.url().map(str::to_owned),
        }
    } else {
        index::configured_registries(&ctx)
            .into_iter()
            .find(|r| r.name == registry)
            .map(|r| r.url)
    };
    let Some(url) = url else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("No registry named \"{registry}\"") }),
        ));
    };
    let removed = index::reset_pin(&ctx.db, &url, &name, &version, &actor(&principal), &reason)
        .await
        .map_err(|e| internal(&e))?;
    let Some(hash) = removed else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("No pin for {name} {version} in {registry}") }),
        ));
    };
    index::clear_registry_cache();
    Ok(Reply::ok(json!({
        "reset": true, "registry": registry, "name": name, "version": version, "contentHash": hash,
        "note": "The next index read pins this version afresh, to the content it lists then.",
    })))
}

// ── Install previews (consent.ts) ───────────────────────────────────────────

/// A held install preview.
pub(crate) struct Held {
    actor: String,
    /// ms since the epoch.
    expires_at: i64,
    /// The preview's own directory; the staged package is inside it.
    dir: PathBuf,
    staged: StagedPreview,
}

impl Held {
    fn live(&self, actor: &str, now: i64) -> bool {
        self.actor == actor && self.expires_at > now
    }
}

/// The install previews of this front (`previews`).
#[derive(Default)]
pub(crate) struct Previews {
    held: Mutex<HashMap<String, Held>>,
    swept: std::sync::atomic::AtomicBool,
}

/// This front's preview store.
pub(crate) fn previews() -> &'static Previews {
    static P: LazyLock<Previews> = LazyLock::new(Previews::default);
    &P
}

fn remove_dir(dir: &FsPath) {
    if let Err(err) = std::fs::remove_dir_all(dir)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%err, dir = %dir.display(), "Could not remove a plugin install preview");
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Previews {
    /// Drop expired previews and, once per process, preview directories older than the TTL.
    fn sweep(&self, root: &FsPath, now: i64) {
        let expired: Vec<Held> = {
            let mut held = trust::lock(&self.held);
            let ids: Vec<String> = held
                .iter()
                .filter(|(_, p)| p.expires_at <= now)
                .map(|(k, _)| k.clone())
                .collect();
            ids.iter().filter_map(|id| held.remove(id)).collect()
        };
        for p in expired {
            remove_dir(&p.dir);
        }
        if self.swept.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let ttl = std::time::Duration::from_millis(PREVIEW_TTL_MS.unsigned_abs());
        for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > ttl);
            if old {
                remove_dir(&entry.path());
            }
        }
    }

    /// Hold a preview, dropping the one expiring first when full.
    fn insert(&self, id: String, p: Held) {
        let oldest = {
            let mut held = trust::lock(&self.held);
            let oldest = if held.len() >= MAX_PREVIEWS {
                let id = held
                    .iter()
                    .min_by_key(|(_, p)| p.expires_at)
                    .map(|(k, _)| k.clone());
                id.and_then(|id| held.remove(&id))
            } else {
                None
            };
            held.insert(id, p);
            oldest
        };
        if let Some(o) = oldest {
            remove_dir(&o.dir);
        }
    }

    /// The manifest and content hash of the caller's live preview (`setupPreview`).
    pub(crate) fn manifest(&self, id: &str, actor: &str) -> Option<(Value, String)> {
        let held = trust::lock(&self.held);
        let p = held.get(id).filter(|p| p.live(actor, now_ms()))?;
        Some((p.staged.manifest.clone(), p.staged.content_hash.clone()))
    }

    /// The caller's live preview once `check` passes; spent from then on.
    /// A refused check leaves it held.
    fn take(
        &self,
        id: &str,
        actor: &str,
        now: i64,
        check: impl FnOnce(&Held) -> Result<(), PluginPackageError>,
    ) -> Result<Held, PluginPackageError> {
        let mut held = trust::lock(&self.held);
        match held.get(id) {
            Some(p) if p.live(actor, now) => check(p)?,
            _ => {
                // Behind a load balancer without sticky sessions the install can reach another instance: it fails closed.
                return Err(PluginPackageError::new(
                    "not_found",
                    "No such install preview: it expired, was used, belongs to someone else, or was made on another server instance. Preview the package again",
                ));
            }
        }
        held.remove(id)
            .ok_or_else(|| PluginPackageError::new("internal", "preview vanished"))
    }
}

fn previews_root(svc: &Service) -> PathBuf {
    svc.config().workspace_root.join("plugin-previews")
}

/// What a preview source resolves to: options, guidance, a version needing a
/// newer Octipus, a download (url, sha256, same origin) or a directory.
type Resolved = (
    InstallOptions,
    Vec<Value>,
    Option<String>,
    Option<(String, Option<String>, bool)>,
    Option<PathBuf>,
);

/// One preview source of `POST /preview`.
enum PreviewSource {
    Registry {
        registry: String,
        name: String,
        version: Option<String>,
    },
    Url {
        url: String,
        sha256: Option<String>,
        name: Option<String>,
        version: Option<String>,
    },
    Bundled(String),
    Dir(String),
}

/// `previewInstall`: download (or copy), verify and stage a package for the admin's consent.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
async fn preview_install(
    state: &Arc<AppState>,
    source: PreviewSource,
    actor: &str,
) -> Result<Value, PluginPackageError> {
    let rt = state
        .plugins()
        .await
        .map_err(|f| PluginPackageError::new("internal", format!("{f:?}")))?;
    let svc = &rt.svc;
    let root = previews_root(svc);
    previews().sweep(&root, now_ms());
    // `resolveSource`: the options, guidance, a version needing a newer Octipus, and where the files come from.
    let (options, guidance, incompatible, download, dir): Resolved = match source {
        PreviewSource::Registry {
            registry,
            name,
            version,
        } => {
            let ctx = Ctx::new(Arc::clone(svc)).await?;
            let req = RegistryInstall {
                registry,
                name,
                version,
                ..RegistryInstall::default()
            };
            let r = index::resolve_registry_install(&ctx, &req).await?;
            let dl = (
                r.entry.url.clone(),
                Some(r.entry.sha256.clone()),
                r.same_origin,
            );
            (r.options, r.guidance, r.incompatible, Some(dl), None)
        }
        PreviewSource::Url {
            url,
            sha256,
            name,
            version,
        } => {
            let opts = InstallOptions {
                require_trusted_signature: true,
                source: Some(url.clone()),
                expect_name: name,
                expect_version: version,
                origin: Some(json!({ "source": "url", "url": url })),
                ..InstallOptions::default()
            };
            (opts, Vec::new(), None, Some((url, sha256, false)), None)
        }
        PreviewSource::Bundled(name) => {
            let (dir, opts) = svc.bundled_source(&name).await?;
            (opts, Vec::new(), None, None, Some(dir))
        }
        PreviewSource::Dir(path) => (
            InstallOptions::default(),
            Vec::new(),
            None,
            None,
            Some(PathBuf::from(path)),
        ),
    };
    let id = uuid::Uuid::new_v4().to_string();
    let simple = uuid::Uuid::new_v4().simple().to_string();
    let area = root.join(format!("{}-{}", std::process::id(), &simple[..12]));
    std::fs::create_dir_all(&area)
        .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&area, std::fs::Permissions::from_mode(0o700));
    }
    let staged = async {
        let fetched = match &download {
            Some((url, sha, same)) => Some(
                download_package_from(&**svc, &GuardedFetch, url, sha.as_deref(), *same).await?,
            ),
            None => None,
        };
        let from = fetched
            .as_ref()
            .map_or_else(|| dir.clone().unwrap_or_default(), |d| d.root.clone());
        svc.stage_preview(
            &from,
            actor,
            &options,
            &area,
            guidance,
            incompatible.as_deref(),
        )
        .await
    }
    .await;
    let mut staged = match staged {
        Ok(s) => s,
        Err(e) => {
            remove_dir(&area);
            return Err(e);
        }
    };
    let expires_at = now_ms() + PREVIEW_TTL_MS;
    staged.view.insert("previewId".into(), id.clone().into());
    staged
        .view
        .insert("expiresAt".into(), iso(expires_at).into());
    let view = Value::Object(staged.view.clone());
    previews().insert(
        id,
        Held {
            actor: actor.to_owned(),
            expires_at,
            dir: area,
            staged,
        },
    );
    Ok(view)
}

/// `POST /preview`.
async fn preview(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply, Failure> {
    let o = object(&headers, &body)?;
    let path = opt_str(&o, "path", (1, 1000), Some(&PATH_RE))?;
    let bundled = opt_str(&o, "bundled", (2, 50), Some(&BUNDLED_RE))?;
    let registry = opt_str(&o, "registry", (1, 100), None)?;
    let url = opt_str(&o, "url", (9, 2000), Some(&HTTPS_RE))?;
    let sha256 = opt_str(&o, "sha256", (0, 71), Some(&SHA_RE))?;
    let name = opt_str(&o, "name", (1, 50), None)?;
    let version = opt_str(&o, "version", (1, 100), None)?;
    guard!(state, principal, Method::POST, headers, ADMIN);
    let given = [
        path.is_some(),
        url.is_some(),
        bundled.is_some(),
        registry.is_some(),
    ];
    if given.iter().filter(|g| **g).count() != 1 {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Give one of path, url (with sha256), bundled or registry (with name)" }),
        ));
    }
    let source = if let Some(registry) = registry {
        let Some(name) = name else {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "A registry preview names the package (name), and optionally its version" }),
            ));
        };
        PreviewSource::Registry {
            registry,
            name,
            version,
        }
    } else if let Some(url) = url {
        PreviewSource::Url {
            url,
            sha256,
            name,
            version,
        }
    } else if let Some(b) = bundled {
        PreviewSource::Bundled(b)
    } else {
        PreviewSource::Dir(path.unwrap_or_default())
    };
    Ok(
        match preview_install(&state, source, &actor(&principal)).await {
            Ok(v) => Reply::ok(v),
            Err(e) => refused(&e),
        },
    )
}

/// `POST /install`: a preview, with every item not carried agreed to, for the hash shown.
async fn install(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply, Failure> {
    let o = object(&headers, &body)?;
    let preview_id = req_str(&o, "previewId", (36, 36), None)?;
    let mut req = consent_body(&o)?;
    guard!(state, principal, Method::POST, headers, ADMIN);
    let rt = state.plugins().await?;
    let svc = &rt.svc;
    let who = actor(&principal);
    previews().sweep(&previews_root(svc), now_ms());
    let held = match previews().take(&preview_id, &who, now_ms(), |p| {
        svc.check_staged(&p.staged, &mut req)
    }) {
        Ok(h) => h,
        Err(e) => return Ok(refused(&e)),
    };
    let result = svc
        .install_staged(&held.staged, req, &who, &preview_id)
        .await;
    remove_dir(&held.dir);
    Ok(match result {
        Ok(v) => Reply::ok(v),
        Err(e) => refused(&e),
    })
}

/// `GET /{name}/consent`.
async fn consent_view(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    name_param(&name)?;
    guard!(state, principal, Method::GET, headers, READ);
    let rt = state.plugins().await?;
    Ok(match rt.svc.consent_view(&name).await {
        Ok(v) => Reply::ok(v),
        Err(e) => refused(&e),
    })
}

/// `POST /{name}/consent`.
async fn consent(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    name_param(&name)?;
    let req = consent_body(&object(&headers, &body)?)?;
    guard!(state, principal, Method::POST, headers, ADMIN);
    let rt = state.plugins().await?;
    Ok(
        match rt
            .svc
            .consent_to_installed(&name, req, &actor(&principal))
            .await
        {
            Ok(v) => Reply::ok(v),
            Err(e) => refused(&e),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(actor: &str, expires_at: i64, dir: PathBuf) -> Held {
        Held {
            actor: actor.into(),
            expires_at,
            dir,
            staged: StagedPreview {
                dir: PathBuf::new(),
                manifest: json!({}),
                content_hash: "sha256:x".into(),
                options: InstallOptions::default(),
                base: Vec::new(),
                items: Vec::new(),
                baseline: None,
                view: Map::new(),
            },
        }
    }

    fn not_found(r: Result<Held, PluginPackageError>) -> bool {
        r.err().is_some_and(|e| e.code == "not_found")
    }

    #[test]
    fn a_preview_is_its_owners_once_and_until_it_expires() {
        let p = Previews::default();
        let tmp = tempfile::tempdir().unwrap();
        let ok = |_: &Held| Ok(());
        p.insert("a".into(), held("u1", 1_000, tmp.path().join("a")));
        assert!(not_found(p.take("a", "u2", 0, ok)), "another user's");
        assert!(not_found(p.take("a", "u1", 1_000, ok)), "expired");
        assert!(not_found(p.take("b", "u1", 0, ok)), "unknown");
        p.insert("c".into(), held("u1", i64::MAX, tmp.path().join("c")));
        assert_eq!(
            p.manifest("c", "u1"),
            Some((json!({}), "sha256:x".to_owned())),
            "setup reads it without using it up"
        );
        assert_eq!(p.manifest("c", "u2"), None, "another user's");
        assert_eq!(p.manifest("a", "u1"), None, "expired");
        let refusal = p.take("a", "u1", 0, |_| {
            Err(PluginPackageError::new("conflict", "hash"))
        });
        assert_eq!(refusal.err().map(|e| e.code), Some("conflict"));
        assert!(
            p.take("a", "u1", 0, ok).is_ok(),
            "a refused check leaves it held"
        );
        assert!(not_found(p.take("a", "u1", 0, ok)), "used");
    }

    #[test]
    fn sweeping_drops_expired_previews_and_their_directories() {
        let p = Previews::default();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("x");
        std::fs::create_dir_all(&dir).unwrap();
        p.insert("x".into(), held("u", 5, dir.clone()));
        p.insert("y".into(), held("u", 50, tmp.path().join("y")));
        p.sweep(tmp.path(), 10);
        assert!(!dir.exists());
        assert!(not_found(p.take("x", "u", 0, |_| Ok(()))));
        assert!(p.take("y", "u", 0, |_| Ok(())).is_ok());
    }

    #[test]
    fn a_full_store_drops_the_preview_expiring_first() {
        let p = Previews::default();
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..MAX_PREVIEWS {
            p.insert(
                format!("p{i}"),
                held(
                    "u",
                    100 + i64::try_from(i).unwrap(),
                    tmp.path().join(format!("p{i}")),
                ),
            );
        }
        p.insert("new".into(), held("u", 999, tmp.path().join("new")));
        assert!(not_found(p.take("p0", "u", 0, |_| Ok(()))));
        assert!(p.take("p1", "u", 0, |_| Ok(())).is_ok());
        assert!(p.take("new", "u", 0, |_| Ok(())).is_ok());
    }

    #[test]
    fn bodies_follow_the_route_schemas() {
        let o = |v: Value| v.as_object().cloned().unwrap();
        let hash = format!("sha256:{}", "a".repeat(64));
        assert!(consent_body(&o(json!({ "contentHash": hash, "accepted": [] }))).is_ok());
        assert!(consent_body(&o(json!({ "accepted": [] }))).is_err());
        assert!(
            consent_body(&o(
                json!({ "contentHash": hash.to_uppercase(), "accepted": [] })
            ))
            .is_err()
        );
        assert!(consent_body(&o(json!({ "contentHash": hash, "accepted": [1] }))).is_err());
        assert!(
            consent_body(&o(
                json!({ "contentHash": hash, "accepted": [], "secrets": { "k": 1 } })
            ))
            .is_err()
        );
        assert!(
            consent_body(&o(
                json!({ "contentHash": hash, "accepted": [], "enable": "yes" })
            ))
            .is_err()
        );
        assert!(
            name_param("reader").is_ok()
                && name_param("Reader").is_err()
                && name_param("r").is_err()
        );
        assert!(ID_RE.is_match("0f8fad5b-d9cb-469f-a165-70867728950e") && !ID_RE.is_match("x"));
        assert!(
            PATH_RE.is_match("/srv/p") && PATH_RE.is_match("C:\\p") && !PATH_RE.is_match("rel")
        );
    }

    #[test]
    fn refusals_carry_their_status_problems_and_details() {
        let mut e = PluginPackageError::new("conflict", "changed");
        e.details.insert("actualHash".into(), json!("sha256:y"));
        let r = refused(&e);
        assert_eq!(
            r.body(),
            &json!({ "error": "changed", "problems": ["changed"], "actualHash": "sha256:y" })
        );
        let r = refused(&PluginPackageError::new("internal", "db down"));
        assert_eq!(
            r.body(),
            &json!({ "error": "The plugin package could not be changed" })
        );
    }
}
