//! Hosted artifact pages, dark (3j-3b-6c): src/api/routes/artifact-pages.ts.
//! `/a/{slug}` (outer chrome), `/embed` (the sandboxed document),
//! `/export/{exportId}` and `/data/{sourceName}` (the embed's live read),
//! at `/a` and again under `/__artifacts__`. Mounted only when
//! `OCTIPUS_RUST_DARK_GROUPS` names `a` / `__artifacts__`; the joint cutover
//! (c9764a53) lists them in `native-routes.json`.
//!
//! Requests that need the artifact toolbox stay with Node ([`to_node`]): an
//! embed of an artifact with widgets or transforms, and an export of one
//! with exports. Everything else (authorization, viewer tokens and their
//! revocations, the data bus of source snapshots, the inlined bundle, rate
//! limits, view recording) is answered here. The `artifact:viewed`
//! lifecycle event is not emitted: Node's bus has no listener.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_TYPE, HeaderName};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use base64::Engine as _;
use octipus_artifacts::page::{
    ARTIFACT_BASE_CSS, Embed, INERT_CSP, RateLimiter, embed_html, entry_page, outer_csp, outer_html,
};
use octipus_artifacts::render::{builtin_template, render_template};
use octipus_artifacts::repository::{ARTIFACT_COLUMNS, Artifact, get_by_id, get_version};
use octipus_artifacts::share_link::verify_share_link_token;
use octipus_artifacts::version_writer::bundle_file_path;
use octipus_artifacts::viewer_access::authorize_artifact_viewer_token;
use octipus_security::artifact_token::{ArtifactClaims, ArtifactTokenKey, sign};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::artifacts::{VIEWER_REVOCATIONS, bundles_root};
use super::spaces::{Sp, iso};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{ClientAddr, Failure, Principal};

/// `TOKEN_TTL_SECONDS`: an embed's viewer token.
const TOKEN_TTL_SECONDS: i64 = 5 * 60;
/// `VIEW_PERSIST_INTERVAL_MS`: a view is written at most this often per artifact.
const VIEW_PERSIST_INTERVAL_MS: i64 = 60 * 60 * 1000;
/// `MAX_TRACKED_VIEWS`.
const MAX_TRACKED_VIEWS: usize = 10_000;
const SDK_FILE: &str = "web/public/octipus-artifact-client.js";
const SDK_SHA_FILE: &str = "web/public/octipus-artifact-client.sha256.txt";

static LIMITS: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::default);
/// artifact id → when this process last wrote its view (`viewPersistedAt`).
static VIEWS: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Mutex::default);

/// The routes `OCTIPUS_RUST_DARK_GROUPS` mounts for `prefix` (`/a` or
/// `/__artifacts__/a`), behind the pipeline.
pub(crate) fn routes(prefix: &str) -> Vec<(&'static str, MethodRouter<Arc<AppState>>)> {
    let fallback = prefix.starts_with("/__artifacts__");
    let p = |a: &'static str, b: &'static str| if fallback { b } else { a };
    vec![
        (p("/a/{slug}", "/__artifacts__/a/{slug}"), get(outer)),
        (
            p("/a/{slug}/embed", "/__artifacts__/a/{slug}/embed"),
            get(embed),
        ),
        (
            p(
                "/a/{slug}/export/{exportId}",
                "/__artifacts__/a/{slug}/export/{exportId}",
            ),
            get(export),
        ),
        (
            p(
                "/a/{slug}/data/{sourceName}",
                "/__artifacts__/a/{slug}/data/{sourceName}",
            ),
            get(data),
        ),
    ]
}

/// Whether a page request needs Node: the toolbox renders widgets and
/// transforms (embed) and runs export tools (export). A slug that is not
/// plain (percent-escaped) also goes to Node, which decodes it.
pub(crate) async fn to_node(db: &PgPool, path: &str) -> bool {
    let rest = path.strip_prefix("/__artifacts__").unwrap_or(path);
    let Some(rest) = rest.strip_prefix("/a/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let (Some(slug), tail) = (parts.next(), parts.next()) else {
        return false;
    };
    if slug.contains('%') {
        return true;
    }
    let tables: &[&str] = match tail {
        Some("embed") => &["artifact_widgets", "artifact_transforms"],
        Some("export") => &["artifact_exports"],
        _ => return false,
    };
    let any = tables
        .iter()
        .map(|t| format!("EXISTS (SELECT 1 FROM {t} x WHERE x.artifact_id = a.id)"))
        .collect::<Vec<_>>()
        .join(" OR ");
    // Any live artifact of the slug, in any workspace: Node answers when unsure.
    sqlx::query_scalar::<_, bool>(AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM artifacts a WHERE a.slug = $1 AND a.deleted_at IS NULL AND ({any}))"
    )))
    .bind(slug)
    .fetch_one(db)
    .await
    .unwrap_or_else(|err| {
        tracing::error!(%err, slug, "Artifact page toolbox check failed; Node answers");
        true
    })
}

// ── responses ────────────────────────────────────────────────────────────

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, [(CONTENT_TYPE, "text/plain;charset=utf-8")], body).into_response()
}

fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "Not found")
}

fn json_reply(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(CONTENT_TYPE, "application/json;charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

fn with(mut res: Response, headers: &[(&'static str, String)]) -> Response {
    for (name, value) in headers {
        if let Ok(v) = HeaderValue::from_str(value) {
            res.headers_mut().insert(HeaderName::from_static(name), v);
        }
    }
    res
}

/// `setArtifactDocumentHeaders`.
fn document_headers() -> [(&'static str, String); 2] {
    [
        ("referrer-policy", "no-referrer".into()),
        ("cache-control", "private, no-store".into()),
    ]
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::internal(e.to_string())
}

/// `checkRateLimit(`<kind>:<ip>`, …)`: `Err` holds the 429.
fn limited(kind: &str, addr: &ClientAddr, capacity: f64, refill: f64) -> Result<(), i64> {
    let ip = addr.0.as_deref().unwrap_or("unknown");
    LIMITS.check(
        &format!("{kind}:{ip}"),
        capacity,
        refill,
        chrono::Utc::now().timestamp_millis(),
    )
}

fn too_many(retry: i64) -> Response {
    with(
        text(StatusCode::TOO_MANY_REQUESTS, "Too many requests"),
        &[("retry-after", retry.to_string())],
    )
}

/// `ctx.query[key]` when it is one string (a repeated key is an array in Node).
fn query_one(uri: &Uri, key: &str) -> Option<String> {
    let mut found = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

// ── authorization ────────────────────────────────────────────────────────

/// `authorizeForRequest`: the artifact and the share link that admitted it.
async fn authorize(
    db: &PgPool,
    slug: &str,
    user: Option<&str>,
    share_token: Option<&str>,
) -> Result<Option<(Artifact, Option<String>)>, Failure> {
    if let Some(user) = user
        && let Some(a) = viewable_by_slug(db, user, slug).await?
    {
        return Ok(Some((a, None)));
    }
    if let Some(token) = share_token {
        let Some(link) = verify_share_link_token(db, token).await.map_err(internal)? else {
            return Ok(None);
        };
        let a = get_by_id(db, &link.artifact_id).await.map_err(internal)?;
        return Ok(a
            .filter(|a| a.slug == slug)
            .map(|a| (a, Some(link.share_link_id))));
    }
    let public: Option<Artifact> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE slug = $1 AND visibility = 'public' AND deleted_at IS NULL
         ORDER BY created_at, id LIMIT 1"
    )))
    .bind(slug)
    .fetch_optional(db)
    .await?;
    Ok(public.map(|a| (a, None)))
}

/// `findViewableArtifactBySlug`: the viewer's personal workspaces first,
/// then the spaces where they hold a non-guest role.
async fn viewable_by_slug(
    db: &PgPool,
    user: &str,
    slug: &str,
) -> Result<Option<Artifact>, Failure> {
    if !is_uuid(user) {
        return Ok(None);
    }
    for scope in [
        "SELECT id FROM workspaces WHERE user_id = $2::uuid AND kind = 'personal'",
        "SELECT workspace_id FROM workspace_members WHERE user_id = $2::uuid AND role <> 'guest'",
    ] {
        let found: Option<Artifact> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE slug = $1 AND deleted_at IS NULL
               AND (visibility IN ('workspace', 'signed', 'public') OR created_by_user_id = $2::uuid)
               AND workspace_id IN ({scope})
             ORDER BY updated_at DESC LIMIT 1"
        )))
        .bind(slug)
        .bind(user)
        .fetch_optional(db)
        .await?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

// ── settings ─────────────────────────────────────────────────────────────

/// `getSigningKey` of token.ts.
fn token_key(sp: &Sp<'_>) -> Result<ArtifactTokenKey, Failure> {
    let secret = sp.setting("artifacts.tokenSecret").and_then(Value::as_str);
    let jwt = std::env::var("JWT_SECRET").ok();
    ArtifactTokenKey::resolve(secret, jwt.as_deref()).map_err(internal)
}

/// `settings.sdkSha256`: the sidecar on disk, else the stored setting.
fn sdk_sha256(sp: &Sp<'_>) -> String {
    std::fs::read_to_string(SDK_SHA_FILE)
        .ok()
        .map(|s| octipus_models::js::trim(&s).to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            sp.setting("artifacts.sdkSha256")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// `settings.gatewayWss`: the setting as a `ws:`/`wss:` URL (`https` → `wss`).
fn gateway_wss(sp: &Sp<'_>) -> Result<String, Failure> {
    let raw = sp
        .setting("artifacts.gatewayWss")
        .and_then(Value::as_str)
        .map(octipus_models::js::trim)
        .unwrap_or_default();
    if raw.is_empty() {
        return Ok(String::new());
    }
    let mut url = url::Url::parse(raw).map_err(|_| internal("Invalid URL"))?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        s @ ("ws" | "wss") => s,
        _ => return Err(internal("Artifact gateway must use WS or WSS")),
    }
    .to_owned();
    url.set_scheme(&scheme)
        .map_err(|()| internal("Artifact gateway must use WS or WSS"))?;
    Ok(url.into())
}

/// `sdkAvailable`: memoised, as the file cannot appear at runtime.
fn sdk_available() -> bool {
    static PRESENT: OnceLock<bool> = OnceLock::new();
    *PRESENT.get_or_init(|| {
        let present = FsPath::new(SDK_FILE).exists();
        if !present {
            tracing::warn!(
                path = SDK_FILE,
                "artifact.sdk.missing — embeds will render without live refresh"
            );
        }
        present
    })
}

/// `recordArtifactView`: `artifacts.last_viewed_at`, at most hourly per
/// artifact from this process; not awaited by the page.
fn record_view(db: &PgPool, artifact_id: &str) {
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut views = VIEWS.lock().unwrap_or_else(PoisonError::into_inner);
        if views
            .get(artifact_id)
            .is_some_and(|last| now - last < VIEW_PERSIST_INTERVAL_MS)
        {
            return;
        }
        // ponytail: clears all past the bound, where Node drops the oldest;
        // only extra (throttled) writes follow.
        if views.len() >= MAX_TRACKED_VIEWS {
            views.clear();
        }
        views.insert(artifact_id.to_owned(), now);
    }
    let (db, id) = (db.clone(), artifact_id.to_owned());
    #[allow(clippy::cast_precision_loss)] // milliseconds since the epoch, exact in f64
    let (at, unless) = (now as f64, (now - VIEW_PERSIST_INTERVAL_MS) as f64);
    tokio::spawn(async move {
        let res = sqlx::query(
            "UPDATE artifacts SET last_viewed_at = to_timestamp($2::float8 / 1000)
             WHERE id = $1::uuid AND (last_viewed_at IS NULL OR last_viewed_at < to_timestamp($3::float8 / 1000))",
        )
        .bind(&id)
        .bind(at)
        .bind(unless)
        .execute(&db)
        .await;
        if let Err(err) = res {
            VIEWS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            tracing::error!(%err, artifact_id = id, "artifact.view.persist_failed");
        }
    });
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `handleOuter`.
pub(crate) async fn outer(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(addr): Extension<ClientAddr>,
    Path(slug): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if let Err(retry) = limited("a", &addr, 30.0, 1.0) {
        return Ok(too_many(retry));
    }
    let sp = Sp::new(&state)
        .await
        .map_err(|_| internal("native route without a database"))?;
    let user = p.user.as_ref().map(|u| u.id.as_str());
    let t = query_one(&uri, "t");
    let Some((artifact, _)) = authorize(sp.db, &slug, user, t.as_deref()).await? else {
        // A cross-site navigation omits SameSite=Strict cookies: establish
        // this origin, then retry with cookies. Embeds and the retry fail closed.
        // `!ctx.query.t`: absent or empty; a repeated key is a (truthy) array.
        let ts: Vec<_> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .filter(|(k, _)| k == "t")
            .map(|(_, v)| v.into_owned())
            .collect();
        let has_t = ts.len() > 1 || ts.first().is_some_and(|v| !v.is_empty());
        if user.is_none()
            && !has_t
            && headers
                .get("x-octipus-artifact-entry")
                .and_then(|v| v.to_str().ok())
                != Some("1")
        {
            let (html, csp) = entry_page(&format!(
                "{}/login?returnTo=%2Fartifacts",
                sp.public_link_base()
            ));
            return Ok(with(
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/html; charset=utf-8")],
                    html,
                )
                    .into_response(),
                &[
                    ("content-security-policy", csp),
                    ("cache-control", "no-store".into()),
                ],
            ));
        }
        return Ok(not_found());
    };
    let embed_qs = t
        .map(|t| format!("?t={}", octipus_models::js::encode_uri_component(&t)))
        .unwrap_or_default();
    let embed_src = format!("{}/embed{embed_qs}", uri.path().trim_end_matches_once('/'));
    let origins = string_list(&artifact.allowed_embed_origins);
    let mut extra = vec![
        ("content-security-policy", outer_csp(&origins)),
        ("cross-origin-opener-policy", "same-origin".into()),
    ];
    extra.extend(document_headers());
    Ok(with(
        (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/html; charset=utf-8")],
            outer_html(&artifact.title, &embed_src),
        )
            .into_response(),
        &extra,
    ))
}

/// `handleEmbed`.
pub(crate) async fn embed(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(addr): Extension<ClientAddr>,
    Path(slug): Path<String>,
    uri: Uri,
) -> Result<Response, Failure> {
    if let Err(retry) = limited("embed", &addr, 30.0, 1.0) {
        return Ok(too_many(retry));
    }
    let sp = Sp::new(&state)
        .await
        .map_err(|_| internal("native route without a database"))?;
    let db = sp.db;
    let user = p.user.as_ref().map(|u| u.id.as_str());
    let Some((a, share_link)) = authorize(db, &slug, user, query_one(&uri, "t").as_deref()).await?
    else {
        return Ok(not_found());
    };
    let version = match &a.current_version_id {
        Some(v) => get_version(db, v).await.map_err(internal)?,
        None => None,
    };
    // ponytail: the bus holds source snapshots only; an artifact with
    // transforms or widgets is Node's (`to_node`), checked before the request.
    let data = data_bus(db, &a.id).await?;
    let template = version
        .as_ref()
        .map(|v| v.html_template.as_str())
        .filter(|t| !t.is_empty())
        .or_else(|| builtin_template(&a.kind))
        .or_else(|| builtin_template("dashboard"))
        .unwrap_or_default();
    let css = format!(
        "{}\n\n{}",
        *ARTIFACT_BASE_CSS,
        version.as_ref().map_or("", |v| v.css.as_str())
    );
    let css = octipus_models::js::trim(&css);
    let body = match render_template(template, &data, Some(&a.title)) {
        Ok(b) => b,
        Err(err) => {
            tracing::error!(%err, artifact_id = a.id, "artifact.render.failed");
            return Ok(text(StatusCode::INTERNAL_SERVER_ERROR, "Render error"));
        }
    };
    let now = chrono::Utc::now().timestamp();
    let token = sign(
        &ArtifactClaims {
            aid: a.id.clone(),
            wid: a.workspace_id.clone(),
            iat: now,
            exp: now + TOKEN_TTL_SECONDS,
            slid: share_link,
        },
        &token_key(&sp)?,
    )
    .map_err(internal)?;
    record_view(db, &a.id);
    let bundle = match &version {
        Some(v) => tokio::fs::read(bundle_file_path(&bundles_root(&sp), &a.id, &v.id))
            .await
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        None => None,
    };
    let origins = string_list(&a.allowed_embed_origins);
    let (sha, gateway) = (sdk_sha256(&sp), gateway_wss(&sp)?);
    let (html, csp) = embed_html(&Embed {
        artifact_id: &a.id,
        title: &a.title,
        closed: a.network == "none",
        allowed_embed_origins: &origins,
        sdk_sha256: &sha,
        sdk_available: sdk_available(),
        gateway_wss: &gateway,
        token: &token,
        css,
        body: &body,
        bundle: bundle.as_deref(),
    })
    .map_err(internal)?;
    let mut extra = vec![(
        "content-security-policy",
        octipus_artifacts::csp::embed_csp_header(&csp),
    )];
    extra.extend(document_headers());
    Ok(with(
        (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/html; charset=utf-8")],
            html,
        )
            .into_response(),
        &extra,
    ))
}

/// `handleExport`. An artifact with exports is Node's (`to_node`): the
/// export tools are the toolbox's.
pub(crate) async fn export(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(addr): Extension<ClientAddr>,
    Path((slug, export_id)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, Failure> {
    if let Err(retry) = limited("export", &addr, 30.0, 1.0) {
        return Ok(too_many(retry));
    }
    let sp = Sp::new(&state)
        .await
        .map_err(|_| internal("native route without a database"))?;
    let user = p.user.as_ref().map(|u| u.id.as_str());
    let Some((a, _)) = authorize(sp.db, &slug, user, query_one(&uri, "t").as_deref()).await? else {
        return Ok(not_found());
    };
    let found: Option<String> = sqlx::query_scalar(
        "SELECT tool_id FROM artifact_exports WHERE artifact_id = $1::uuid AND export_id = $2 LIMIT 1",
    )
    .bind(&a.id)
    .bind(&export_id)
    .fetch_optional(sp.db)
    .await?;
    let Some(tool_id) = found else {
        return Ok(text(StatusCode::NOT_FOUND, "Export not found"));
    };
    // ponytail: only an export added after `to_node` looked reaches this;
    // answered as Node answers a tool it does not have.
    tracing::error!(
        artifact_id = a.id,
        export_id,
        tool_id,
        "artifact.export.unknown_tool"
    );
    Ok(text(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Export tool not registered",
    ))
}

/// `handleData`: one source's latest snapshot for the embed's viewer token.
pub(crate) async fn data(
    State(state): State<Arc<AppState>>,
    Extension(addr): Extension<ClientAddr>,
    Path((slug, source)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, Failure> {
    let mut extra = vec![
        ("access-control-allow-origin", "*".to_owned()),
        ("content-security-policy", INERT_CSP.to_owned()),
    ];
    extra.extend(document_headers());
    let reply = |status, body: Value| with(json_reply(status, &body), &extra);
    if let Err(retry) = limited("data", &addr, 60.0, 2.0) {
        let mut res = reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "Too many requests" }),
        );
        if let Ok(v) = HeaderValue::from_str(&retry.to_string()) {
            res.headers_mut().insert("retry-after", v);
        }
        return Ok(res);
    }
    let denied = || {
        reply(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "invalid or expired viewer token" }),
        )
    };
    let token = query_one(&uri, "vt").unwrap_or_default();
    let Some(claimed) = claimed_artifact(&token) else {
        return Ok(denied());
    };
    let sp = Sp::new(&state)
        .await
        .map_err(|_| internal("native route without a database"))?;
    let authorized = authorize_artifact_viewer_token(
        sp.db,
        &VIEWER_REVOCATIONS,
        &token_key(&sp)?,
        &token,
        &claimed,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .map_err(internal)?;
    let Some((_, artifact)) = authorized.filter(|(_, a)| a.slug == slug) else {
        return Ok(denied());
    };
    let source_id: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM artifact_data_sources WHERE artifact_id = $1::uuid AND name = $2 LIMIT 1",
    )
    .bind(&artifact.id)
    .bind(&source)
    .fetch_optional(sp.db)
    .await?;
    let Some(source_id) = source_id else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "source not found" }),
        ));
    };
    let snap: Option<(String, String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT payload_json::text, {}, id::text FROM artifact_data_snapshots
         WHERE source_id = $1::uuid ORDER BY captured_at DESC LIMIT 1",
        iso("captured_at")
    )))
    .bind(&source_id)
    .fetch_optional(sp.db)
    .await?;
    Ok(match snap {
        None => reply(
            StatusCode::OK,
            json!({ "payload": null, "capturedAt": null }),
        ),
        Some((payload, captured, id)) => reply(
            StatusCode::OK,
            json!({
                "payload": serde_json::from_str::<Value>(&payload).map_err(internal)?,
                "capturedAt": captured,
                "snapshotId": id,
            }),
        ),
    })
}

/// `artifactIdClaimedBy`: the `aid` a token claims, unverified.
fn claimed_artifact(token: &str) -> Option<String> {
    let body = token.split('.').nth(1).filter(|b| !b.is_empty())?;
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let parsed: Value = serde_json::from_slice(&engine.decode(body).ok()?).ok()?;
    parsed
        .get("aid")
        .and_then(Value::as_str)
        .filter(|a| is_uuid(a))
        .map(str::to_owned)
}

/// `buildDataBus` without transforms: each source's latest snapshot by name.
async fn data_bus(db: &PgPool, artifact_id: &str) -> Result<Value, Failure> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT s.name, (SELECT d.payload_json::text FROM artifact_data_snapshots d
                          WHERE d.source_id = s.id ORDER BY d.captured_at DESC LIMIT 1)
         FROM artifact_data_sources s WHERE s.artifact_id = $1::uuid",
    )
    .bind(artifact_id)
    .fetch_all(db)
    .await?;
    let mut bus = Map::new();
    for (name, payload) in rows {
        let v = match payload {
            Some(p) => serde_json::from_str(&p).map_err(internal)?,
            None => Value::Null,
        };
        bus.insert(name, v);
    }
    Ok(Value::Object(bus))
}

fn string_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

trait TrimOnce {
    fn trim_end_matches_once(&self, c: char) -> &str;
}

impl TrimOnce for str {
    /// `.replace(/\/$/, '')`: one trailing character at most.
    fn trim_end_matches_once(&self, c: char) -> &str {
        self.strip_suffix(c).unwrap_or(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_and_encoding() {
        let aid = "123e4567-e89b-12d3-a456-426614174000";
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("{{\"aid\":\"{aid}\"}}"));
        assert_eq!(
            claimed_artifact(&format!("h.{body}.s")).as_deref(),
            Some(aid)
        );
        assert_eq!(claimed_artifact("a.b.c"), None);
        assert_eq!(claimed_artifact(""), None);
        assert_eq!("/a/x/".trim_end_matches_once('/'), "/a/x");
        let uri: Uri = "/a/x?t=1&t=2&vt=v".parse().unwrap();
        assert_eq!(query_one(&uri, "t"), None);
        assert_eq!(query_one(&uri, "vt").as_deref(), Some("v"));
    }
}
