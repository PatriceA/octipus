//! `/api/mcp/*` (src/api/routes/mcp.ts): the operator's MCP servers, their
//! connections, tool catalogs and circuit breakers, served by the bridge in
//! `octipus_tools::mcp_client`. Every route is install-admin only
//! (`adminDenied`); body schemas are checked before that, as Elysia does.

use std::sync::{Arc, Mutex, PoisonError};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use octipus_models::js;
use octipus_tools::mcp_client::config::{
    self, ConfigError, DEFAULT_EXPOSURE, exposure_config_error, resolve_tool_exposure,
};
use octipus_tools::mcp_client::{Storage, bridge, circuit_breaker};
use serde_json::{Map, Value, json};

use super::notes::body_object;
use crate::AppState;
use crate::mcp_oauth;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

/// `MAX_DESCRIPTION_CHARS`.
const MAX_DESCRIPTION_CHARS: usize = 500;
const SETTING: &str = "mcp.servers";

/// The bridge's storage: the settings service of this front.
pub(crate) struct Store(pub(crate) Arc<AppState>);

fn text(f: &Failure) -> String {
    f.to_string()
}

impl Storage for Store {
    fn file_path(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            let c = super::settings::ctx(&self.0).await.map_err(|e| text(&e))?;
            let v = c.get("mcp.serversConfigPath").await.map_err(|e| text(&e))?;
            Ok(v.as_str().filter(|p| !p.is_empty()).map(str::to_owned))
        })
    }

    fn auto_start(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            let c = super::settings::ctx(&self.0).await.map_err(|e| text(&e))?;
            Ok(js::truthy(
                &c.get("mcp.autoStart").await.map_err(|e| text(&e))?,
            ))
        })
    }

    /// `getFresh`: the row, else the registry default (`[]`).
    fn read(&self) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let db = self.0.db().map_err(|e| text(&e))?;
            let row: Option<(String, String)> =
                sqlx::query_as("SELECT value, value_type FROM settings WHERE key = $1 LIMIT 1")
                    .bind(SETTING)
                    .fetch_optional(db)
                    .await
                    .map_err(|e| e.to_string())?;
            Ok(row.map_or_else(
                || json!([]),
                |(raw, t)| crate::pipeline::settings::deserialize(&raw, &t),
            ))
        })
    }

    fn update(
        &self,
        change: Box<dyn FnOnce(Value) -> Result<Value, ConfigError> + Send>,
    ) -> BoxFuture<'_, Result<Result<Value, ConfigError>, String>> {
        Box::pin(async move {
            let c = super::settings::ctx(&self.0).await.map_err(|e| text(&e))?;
            let refused: Arc<Mutex<Option<ConfigError>>> = Arc::default();
            let keep = Arc::clone(&refused);
            let saved = c
                .update(SETTING, "", move |old| {
                    change(old).map_err(|e| {
                        let message = e.message().to_owned();
                        *keep.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                        message
                    })
                })
                .await
                .map_err(|e| text(&e))?;
            Ok(saved.map_err(|message| {
                refused
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .unwrap_or(ConfigError::Invalid(message))
            }))
        })
    }
}

/// Register the bridge deadline before the caller spawns package startup.
pub(crate) fn start(state: Arc<AppState>) -> impl std::future::Future<Output = ()> {
    // `credentialConnection` servers open only through the operator bindings.
    let connector = Arc::new(mcp_oauth::Connector {
        state: Arc::clone(&state),
        bound: super::plugin_host::credential_connections::mcp::connector(Arc::clone(&state)),
    });
    if bridge().set_trusted_connector(connector).is_err() {
        tracing::warn!("MCP trusted connector was already installed");
    }
    bridge().start_connect_all(Arc::new(Store(Arc::clone(&state))));
    async move {
        // Package startup uses the registry's manifest, sandbox and egress checks.
        if let Err(err) = state.plugins().await {
            tracing::warn!(%err, "MCP plugin package registry could not start");
        }
    }
}

/// Shutdown: `mcpBridge.disconnectAll()`.
pub(crate) async fn stop() {
    bridge().disconnect_all().await;
}

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(status, body)| Reply::status(status, body))
}

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn internal(e: &ConfigError) -> Failure {
    Failure::Internal(e.message().to_owned())
}

// ── TypeBox checks ───────────────────────────────────────────────────────

fn opt<'a>(
    b: &'a Map<String, Value>,
    k: &str,
    ok: impl Fn(&Value) -> bool,
) -> Result<Option<&'a Value>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(v) if ok(v) => Ok(Some(v)),
        Some(_) => Err(invalid()),
    }
}

fn record(v: &Value, item: impl Fn(&Value) -> bool) -> bool {
    v.as_object().is_some_and(|m| m.values().all(item))
}

fn is_string_record(v: &Value) -> bool {
    record(v, Value::is_string)
}

fn positive_int(v: &Value) -> bool {
    v.as_f64().is_some_and(|n| n.fract() == 0.0 && n >= 1.0)
}

fn description_ok(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| js::utf16_len(s) <= MAX_DESCRIPTION_CHARS)
}

/// `name.toLowerCase().replace(/\s+/g, '-')`.
pub(crate) fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in name.to_lowercase().chars() {
        if c.is_whitespace() || c == '\u{feff}' {
            if !space {
                out.push('-');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

/// The POST body, checked, as the stored config Node builds from it.
fn new_server(b: &Map<String, Value>) -> Result<Value, Failure> {
    let s = Value::is_string;
    let name = b.get("name").and_then(Value::as_str).ok_or_else(invalid)?;
    for k in [
        "id",
        "command",
        "cwd",
        "transport",
        "sseUrl",
        "postUrl",
        "exposure",
    ] {
        opt(b, k, s)?;
    }
    opt(b, "args", |v| {
        v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
    })?;
    for k in ["env", "headers", "toolExposure"] {
        opt(b, k, is_string_record)?;
    }
    opt(b, "requestTimeoutMs", |v| {
        v.as_f64().is_some_and(|n| (1.0..=3_600_000.0).contains(&n))
    })?;
    opt(b, "stderrAsError", Value::is_boolean)?;
    opt(b, "isEnabled", Value::is_boolean)?;
    opt(b, "maxResultChars", positive_int)?;
    opt(b, "toolMaxResultChars", |v| record(v, positive_int))?;
    opt(b, "description", description_ok)?;

    let mut server = Map::new();
    let id = b
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| !i.is_empty())
        .map_or_else(|| slug(name), str::to_owned);
    server.insert("id".into(), Value::from(id));
    server.insert("name".into(), Value::from(name));
    let command = b.get("command").and_then(Value::as_str).unwrap_or_default();
    server.insert("command".into(), Value::from(command));
    let copy = |server: &mut Map<String, Value>, k: &str| {
        if let Some(v) = b.get(k) {
            server.insert(k.into(), v.clone());
        }
    };
    for k in [
        "args",
        "env",
        "cwd",
        "requestTimeoutMs",
        "stderrAsError",
        "maxResultChars",
        "toolMaxResultChars",
    ] {
        copy(&mut server, k);
    }
    server.insert(
        "isEnabled".into(),
        b.get("isEnabled").cloned().unwrap_or(Value::Bool(true)),
    );
    for k in [
        "transport",
        "sseUrl",
        "postUrl",
        "headers",
        "exposure",
        "toolExposure",
    ] {
        copy(&mut server, k);
    }
    if let Some(d) = b
        .get("description")
        .and_then(Value::as_str)
        .map(js::trim)
        .filter(|d| !d.is_empty())
    {
        server.insert("description".into(), Value::from(d));
    }
    Ok(Value::Object(server))
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/mcp/servers`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    // The servers are shown also when their sign-ins cannot be read.
    let signed_in = mcp_oauth::signed_in(&state).await.unwrap_or_else(|e| {
        tracing::warn!(%e, "MCP sign-ins cannot be read");
        std::collections::HashMap::new()
    });
    let b = bridge();
    let connections = b.connections();
    let servers: Vec<Value> = b
        .server_configs()
        .iter()
        .filter_map(Value::as_object)
        .map(|cfg| {
            let id = cfg.get("id").and_then(Value::as_str);
            let conn = connections
                .iter()
                .find(|c| Some(c.id.as_str()) == id)
                .map(|c| c.catalog());
            let mut m = Map::new();
            for k in [
                "id",
                "name",
                "command",
                "args",
                "cwd",
                "requestTimeoutMs",
                "stderrAsError",
                "maxResultChars",
                "toolMaxResultChars",
            ] {
                if let Some(v) = cfg.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            let transport = cfg
                .get("transport")
                .filter(|t| js::truthy(t))
                .cloned()
                .unwrap_or_else(|| "stdio".into());
            m.insert("transport".into(), transport);
            for k in ["sseUrl", "postUrl", "isEnabled"] {
                if let Some(v) = cfg.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            if let Some(sign_in) = sign_in_state(cfg, &signed_in) {
                m.insert("signIn".into(), sign_in.into());
            }
            let or = |k: &str, d: Value| cfg.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
            m.insert("description".into(), or("description", json!("")));
            m.insert("exposure".into(), or("exposure", json!(DEFAULT_EXPOSURE)));
            m.insert("toolExposure".into(), or("toolExposure", json!({})));
            m.insert(
                "status".into(),
                json!(conn.as_ref().map_or("disconnected", |c| c.status.name())),
            );
            let error = id
                .and_then(|id| b.last_words(id))
                .or_else(|| conn.as_ref().and_then(|c| c.error.clone()));
            if let Some(e) = error {
                m.insert("error".into(), json!(e));
            }
            m.insert(
                "toolCount".into(),
                json!(conn.as_ref().map_or(0, |c| c.tools.len())),
            );
            m.insert(
                "resourceCount".into(),
                json!(conn.as_ref().map_or(0, |c| c.resources.len())),
            );
            m.insert(
                "promptCount".into(),
                json!(conn.as_ref().map_or(0, |c| c.prompts.len())),
            );
            Value::Object(m)
        })
        .collect();
    Ok(Reply::ok(json!({ "servers": servers })))
}

/// The OAuth sign-in of a remote server: a state of [`mcp_oauth::signed_in`],
/// or `none` where one is possible because the server has no `Authorization`
/// header of its own.
fn sign_in_state(
    server: &config::Server,
    signed_in: &std::collections::HashMap<String, (String, String)>,
) -> Option<String> {
    let text = |k: &str| server.get(k).and_then(Value::as_str).unwrap_or_default();
    if !matches!(text("transport"), "sse" | "streamable-http")
        || server.contains_key("credentialConnection")
    {
        return None;
    }
    match signed_in.get(text("id")) {
        Some((url, state)) if url == text("sseUrl") => Some(state.clone()),
        _ => (!mcp_oauth::own_authorization(server)).then(|| "none".to_owned()),
    }
}

/// `POST /api/mcp/servers/{id}/oauth` `{ clientId?, clientSecret?, scope? }`:
/// the address where the administrator signs in. `needsClient` says that a
/// client ID has to be entered, `redirectUri` what to allow for it.
pub(crate) async fn sign_in(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let body = if bytes.is_empty() {
        Map::new()
    } else {
        body_object(&bytes)?
    };
    let text = |k: &str| -> Result<Option<String>, Failure> {
        match body.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.len() <= 4096 => {
                Ok(Some(s.trim().to_owned()).filter(|s| !s.is_empty()))
            }
            Some(_) => Err(invalid()),
        }
    };
    let entered = mcp_oauth::Entered {
        client_id: text("clientId")?,
        client_secret: text("clientSecret")?,
        scope: text("scope")?,
    };
    if let Some(r) = denied(&principal) {
        return Ok(r.into_response());
    }
    let server = bridge()
        .server_configs()
        .into_iter()
        .filter_map(|s| s.as_object().cloned())
        .find(|s| s.get("id").and_then(Value::as_str) == Some(id.as_str()));
    let Some(server) = server else {
        return Ok(error(StatusCode::NOT_FOUND, "Server not found").into_response());
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let (base, public) = match super::oauth_rest::return_address(native, &headers).await? {
        Ok(address) => address,
        Err(message) => return Ok(error(StatusCode::BAD_REQUEST, &message).into_response()),
    };
    let (binding, cookie) = super::oauth_rest::bind_browser(&headers)?;
    Ok(
        match mcp_oauth::start(&state, &server, &entered, &base, public, &binding).await {
            Ok(started) => (
                [(
                    header::SET_COOKIE,
                    HeaderValue::from_str(&cookie).map_err(|e| Failure::internal(e.to_string()))?,
                )],
                Reply::ok(json!({ "url": started.url, "redirectUri": started.redirect })),
            )
                .into_response(),
            Err(refused) => Reply::status(
                StatusCode::BAD_REQUEST,
                json!({
                    "error": refused.message,
                    "needsClient": refused.needs_client,
                    "redirectUri": refused.redirect,
                }),
            )
            .into_response(),
        },
    )
}

/// `DELETE /api/mcp/servers/{id}/oauth`: disconnect and forget the sign-in.
pub(crate) async fn sign_out(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    // In this order no new connection can still get the token.
    mcp_oauth::forget(&state, &id).await?;
    bridge().disconnect(&id).await;
    Ok(Reply::ok(json!({ "success": true })))
}

/// `POST /api/mcp/servers`: save, then connect when enabled (a failure is
/// not the caller's).
pub(crate) async fn add(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let server = new_server(&body)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    if let Some(e) = exposure_config_error(body.get("exposure"), body.get("toolExposure")) {
        return Ok(error(StatusCode::BAD_REQUEST, &e));
    }
    let b = bridge();
    b.add_server(&Store(state), server.clone())
        .await
        .map_err(|e| internal(&e))?;
    if server.get("isEnabled").is_some_and(js::truthy)
        && let Some(cfg) = server.as_object().cloned()
    {
        let _ = b.connect(cfg).await;
    }
    Ok(Reply::ok(json!({ "server": server })))
}

/// `GET /api/mcp/servers/{id}/config`: storage re-read, secrets left out.
pub(crate) async fn get_config(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    match bridge()
        .editable_config(&Store(state), &id)
        .await
        .map_err(Failure::Internal)?
    {
        Some(server) => Ok(Reply::ok(json!({ "server": server }))),
        None => Ok(error(StatusCode::NOT_FOUND, "Server not found")),
    }
}

/// `PUT /api/mcp/servers/{id}/config`.
pub(crate) async fn put_config(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let body = serde_json::from_slice(&bytes).map_or(Value::Null, js::normalize);
    let Some(edit) = config::parse_edit(&body) else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "Invalid server configuration",
        ));
    };
    match bridge().edit_server(&Store(state), &id, &edit).await {
        Ok(true) => Ok(Reply::ok(json!({ "success": true }))),
        Ok(false) => Ok(error(StatusCode::NOT_FOUND, "Server not found")),
        Err(ConfigError::Conflict(m)) => Ok(error(StatusCode::CONFLICT, &m)),
        Err(ConfigError::Invalid(m)) => Ok(error(StatusCode::BAD_REQUEST, &m)),
    }
}

/// `POST /api/mcp/servers/{id}/toggle`.
pub(crate) async fn toggle(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let enabled = body
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    if bridge()
        .toggle_server(&Store(state), &id, enabled)
        .await
        .map_err(|e| internal(&e))?
    {
        Ok(Reply::ok(json!({ "success": true })))
    } else {
        Ok(Reply::ok(json!({ "error": "Server not found" })))
    }
}

/// `PUT /api/mcp/servers/{id}/exposure`.
pub(crate) async fn put_exposure(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let exposure = opt(&body, "exposure", Value::is_string)?.cloned();
    let tools = opt(&body, "toolExposure", is_string_record)?.cloned();
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    if let Some(e) = exposure_config_error(exposure.as_ref(), tools.as_ref()) {
        return Ok(error(StatusCode::BAD_REQUEST, &e));
    }
    if bridge()
        .set_exposure(&Store(state), &id, exposure, tools)
        .await
        .map_err(|e| internal(&e))?
    {
        Ok(Reply::ok(json!({ "success": true })))
    } else {
        Ok(error(StatusCode::NOT_FOUND, "Server not found"))
    }
}

/// `PUT /api/mcp/servers/{id}/description`.
pub(crate) async fn put_description(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let description = body
        .get("description")
        .filter(|d| description_ok(d))
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    if bridge()
        .set_description(&Store(state), &id, description)
        .await
        .map_err(|e| internal(&e))?
    {
        Ok(Reply::ok(json!({ "success": true })))
    } else {
        Ok(error(StatusCode::NOT_FOUND, "Server not found"))
    }
}

/// `PUT /api/mcp/servers/{id}/tools/{tool}/exposure`: set, or with `null`
/// remove, one tool's override.
pub(crate) async fn put_tool_exposure(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((id, tool)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let exposure = body
        .get("exposure")
        .filter(|e| e.is_string() || e.is_null())
        .ok_or_else(invalid)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let exposure = (!exposure.is_null()).then(|| exposure.clone());
    if let Some(e) = exposure
        .as_ref()
        .and_then(|e| exposure_config_error(Some(e), None))
    {
        return Ok(error(StatusCode::BAD_REQUEST, &e));
    }
    if bridge()
        .set_tool_exposure(&Store(state), &id, &tool, exposure)
        .await
        .map_err(|e| internal(&e))?
    {
        Ok(Reply::ok(json!({ "success": true })))
    } else {
        Ok(error(StatusCode::NOT_FOUND, "Server not found"))
    }
}

/// `POST /api/mcp/servers/{id}/connect`.
pub(crate) async fn connect(
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let b = bridge();
    let Some(server) = b
        .server_configs()
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_str) == Some(id.as_str()))
    else {
        return Ok(Reply::ok(json!({ "error": "Server not found" })));
    };
    let server = server.as_object().cloned().unwrap_or_default();
    Ok(Reply::ok(match b.connect(server).await {
        Ok(_) => json!({ "success": true }),
        // What the program itself wrote says more.
        Err(e) => json!({ "error": b.last_words(&id).unwrap_or(e) }),
    }))
}

/// `POST /api/mcp/servers/{id}/disconnect`.
pub(crate) async fn disconnect(
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    bridge().disconnect(&id).await;
    Ok(Reply::ok(json!({ "success": true })))
}

/// `DELETE /api/mcp/servers/{id}`.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let deleted = bridge()
        .remove_server(&Store(Arc::clone(&state)), &id)
        .await
        .map_err(|e| internal(&e))?;
    // Also for a server that is gone: an earlier attempt may have failed here.
    if let Err(e) = mcp_oauth::forget(&state, &id).await {
        tracing::error!(server_id = id, %e, "The sign-in of a deleted MCP server is still stored");
    }
    Ok(Reply::ok(json!({ "deleted": deleted })))
}

/// `GET /api/mcp/tools`.
pub(crate) async fn tools(Extension(principal): Extension<Principal>) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    Ok(Reply::ok(json!({ "tools": bridge().all_tools() })))
}

/// `GET /api/mcp/servers/{id}/tools`: any registered connection, whatever its status.
pub(crate) async fn server_tools(
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let Some(conn) = bridge().connection(&id) else {
        return Ok(Reply::ok(json!({ "error": "Server not connected" })));
    };
    let server = conn.server();
    let catalog = conn.catalog();
    let tools: Vec<Value> = catalog
        .tools
        .iter()
        .map(|t| {
            let mut m = Map::new();
            for k in ["name", "description", "inputSchema"] {
                if let Some(v) = t.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
            m.insert("exposure".into(), resolve_tool_exposure(&server, name));
            Value::Object(m)
        })
        .collect();
    Ok(Reply::ok(
        json!({ "tools": tools, "resources": catalog.resources, "prompts": catalog.prompts }),
    ))
}

/// `GET /api/mcp/circuit`.
pub(crate) async fn circuit(Extension(principal): Extension<Principal>) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    Ok(Reply::ok(json!({ "circuits": circuit_breaker().all() })))
}

/// `POST /api/mcp/circuit/{serverId}/reset`.
pub(crate) async fn circuit_reset(
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let breaker = circuit_breaker();
    breaker.reset(&id);
    Ok(Reply::ok(
        json!({ "reset": true, "state": breaker.state(&id) }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_body_becomes_nodes_server_object() {
        let body = json!({"name": "My  Server", "description": "  d  ", "isEnabled": false, "args": ["a"], "transport": "streamable-http", "extra": 1});
        let server = new_server(body.as_object().unwrap()).unwrap();
        assert_eq!(
            js::stringify(&server),
            r#"{"id":"my-server","name":"My  Server","command":"","args":["a"],"isEnabled":false,"transport":"streamable-http","description":"d"}"#
        );
        for bad in [
            json!({}),
            json!({"name": "x", "requestTimeoutMs": 0}),
            json!({"name": "x", "maxResultChars": 1.5}),
            json!({"name": "x", "env": {"A": 1}}),
        ] {
            assert!(new_server(bad.as_object().unwrap()).is_err(), "{bad}");
        }
        let long = "é".repeat(501);
        assert!(
            new_server(
                json!({"name": "x", "description": long})
                    .as_object()
                    .unwrap()
            )
            .is_err()
        );
    }
}
