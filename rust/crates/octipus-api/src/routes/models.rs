//! The `models` tag (src/api/routes/models.ts over
//! src/services/model-service.ts): presets and endpoint discovery, system
//! health, usage stats, delete and set-default here; the rest in the
//! `models_*` submodules, all mounted by [`mount`].

#[path = "models_admin.rs"]
pub(crate) mod admin;
#[path = "models_cli.rs"]
pub(crate) mod cli;
#[path = "models_codex_login.rs"]
pub(crate) mod codex_login;
#[path = "models_hwfit.rs"]
mod hwfit;
#[path = "models_me.rs"]
mod me;
#[path = "models_probe.rs"]
pub(crate) mod probe;
#[path = "models_discovery.rs"]
mod provider_discovery;
#[path = "models_providers.rs"]
mod providers;
#[path = "models_write.rs"]
mod write;
#[cfg(test)]
pub(crate) use write::{register, update};

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use octipus_models::js;
use octipus_models::registry::{ModelRegistry, is_extension_model_name};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::notes::body_object;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

const PERSONAL_ROW_REFUSAL: &str =
    "This is a personal model; only its owner manages it (Settings → My models)";
const EXTENSION_ROW_REFUSAL: &str = "This model was registered by an extension; it is managed by that extension (removed when the extension is unloaded)";
const PLUGIN_ROW_REFUSAL: &str = "This is a plugin's model: it serves only the lanes it is bound to, is never the default, and goes with its package (disable or remove the plugin)";

/// `LOCAL_RUNTIME_PRESETS` (src/models/providers/presets.ts), recorded.
static PRESETS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("models_presets.json")).unwrap_or_else(|err| {
        tracing::error!(%err, "models_presets.json does not parse");
        json!([])
    })
});

pub(crate) fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(s, b)| Reply::status(s, b))
}

/// Node's `if (!user) return { error: 'Not authenticated' }` (status 200).
pub(crate) fn signed_out(p: &Principal) -> Option<Reply> {
    p.user
        .is_none()
        .then(|| Reply::ok(json!({ "error": "Not authenticated" })))
}

/// This module's operations of the `models` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("models"),
    };
    vec![
        (r("GET", "/api/models/presets"), get(presets)),
        (r("POST", "/api/models/discover"), post(discover)),
        (r("POST", "/api/models/test"), post(probe::connection)),
        (
            r("POST", "/api/models/{name}/check-capabilities"),
            post(probe::capabilities),
        ),
        (r("GET", "/api/models/health"), get(health)),
        (r("GET", "/api/models/usage"), get(usage)),
        (r("GET", "/api/models/usage/daily"), get(usage_daily)),
        (r("GET", "/api/models/usage/global"), get(usage_global)),
        (
            r("GET", "/api/models/usage/session/{sessionId}"),
            get(usage_session),
        ),
        (r("DELETE", "/api/models/{name}"), delete(remove)),
        (r("POST", "/api/models/{name}/default"), post(set_default)),
        (r("GET", "/api/models"), get(admin::list)),
        // The Eval page requests the trailing-slash URL exposed by Node.
        (r("GET", "/api/models/"), get(admin::list)),
        (r("POST", "/api/models"), post(write::register)),
        (r("PATCH", "/api/models/{name}"), patch(write::update)),
        (r("GET", "/api/models/{name}"), get(admin::get_one)),
        (r("GET", "/v1/models"), get(admin::v1_models)),
        (r("GET", "/api/models/cli/quota"), get(admin::cli_quota)),
        (r("GET", "/api/models/cli/status"), get(cli::status)),
        (r("POST", "/api/models/install"), post(hwfit::install)),
        (r("POST", "/api/models/recommend"), post(hwfit::recommend)),
        (
            r("GET", "/api/models/cli/quota/{provider}/history"),
            get(admin::cli_quota_history),
        ),
        (
            r("POST", "/api/models/cli/quota/{provider}/clear"),
            post(admin::cli_quota_clear),
        ),
        (
            r("PUT", "/api/models/providers/{provider}/catalog"),
            put(admin::put_catalog),
        ),
        (
            r("GET", "/api/models/install/{jobId}"),
            get(admin::install_job),
        ),
        (r("GET", "/api/models/billing/report"), get(admin::billing)),
        (
            r("GET", "/api/models/providers/{provider}/known"),
            get(provider_discovery::known),
        ),
        (
            r("GET", "/api/models/providers/{provider}/available"),
            get(provider_discovery::available),
        ),
        (
            r("GET", "/api/models/providers/ollama/models"),
            get(providers::ollama),
        ),
        (
            r("GET", "/api/models/providers/deepseek/models"),
            get(providers::deepseek),
        ),
        (
            r("GET", "/api/models/providers/litellm/models"),
            get(providers::litellm),
        ),
        (
            r("GET", "/api/models/providers/openrouter/search"),
            get(providers::openrouter_search),
        ),
        (
            r("POST", "/api/models/custom/discover-models"),
            post(providers::custom_discover),
        ),
        (r("GET", "/api/me/models"), get(me::list)),
        (r("POST", "/api/me/models"), post(me::post)),
        (
            r("POST", "/api/me/models/codex/login"),
            post(codex_login::start),
        ),
        (
            r("GET", "/api/me/models/codex/login"),
            get(codex_login::status),
        ),
        (
            r("DELETE", "/api/me/models/codex/login"),
            delete(codex_login::cancel),
        ),
        (r("PATCH", "/api/me/models/{slug}"), patch(me::patch)),
        (r("DELETE", "/api/me/models/{slug}"), delete(me::delete)),
    ]
}

/// `GET /api/models/presets`.
pub(crate) async fn presets(Extension(p): Extension<Principal>) -> Reply {
    signed_out(&p).unwrap_or_else(|| Reply::ok(json!({ "presets": *PRESETS })))
}

/// The local engine wizard only accepts a numeric port on this server.
/// Never forward credentials, redirects, proxy settings or arbitrary paths.
fn engine_port(endpoint: &str) -> Option<u16> {
    let port = endpoint
        .strip_prefix("http://127.0.0.1:")?
        .parse::<u16>()
        .ok()?;
    (port >= 1024 && endpoint == format!("http://127.0.0.1:{port}")).then_some(port)
}

/// `normalizeEndpoint`.
fn normalize(endpoint: &str) -> &str {
    js::trim(endpoint).trim_end_matches('/')
}

/// `parseModelList`.
fn parse_model_list(body: &Value) -> Vec<String> {
    let rows = match (&body["data"], body) {
        (Value::Array(a), _) | (_, Value::Array(a)) => a.as_slice(),
        _ => &[],
    };
    rows.iter()
        .filter_map(|r| r["id"].as_str().filter(|s| !s.is_empty()))
        .map(str::to_owned)
        .collect()
}

/// `POST /api/models/discover` `{ endpoint, apiKey? }`: `discoverModels` and
/// `probeHealth` at once.
pub(crate) async fn discover(
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let b = body_object(&body)?;
    let invalid = || Failure::Validation("body".into());
    let endpoint = b
        .get("endpoint")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let api_key = match b.get("apiKey") {
        None => None,
        Some(Value::String(k)) => Some(k.as_str()),
        Some(_) => return Err(invalid()),
    };
    let url = format!("{}/models", normalize(endpoint));
    let http = if normalize(endpoint)
        .strip_suffix("/v1")
        .and_then(engine_port)
        .is_some()
    {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| Failure::internal(e.to_string()))?
    } else {
        reqwest::Client::new()
    };
    let list = async {
        let mut req = http.get(&url).timeout(Duration::from_secs(5));
        if let Some(k) = api_key.filter(|k| !k.is_empty()) {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .map(|b| parse_model_list(&b))
                .unwrap_or_default(),
            _ => vec![],
        }
    };
    let probe = async {
        http.get(&url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    };
    let (models, healthy) = tokio::join!(list, probe);
    Ok(Reply::ok(json!({ "models": models, "healthy": healthy })))
}

/// `GET /api/models/health` (`getSystemHealth`).
pub(crate) async fn health(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(
        super::health_checker::system_health(&state).await?,
    ))
}

/// The first value of `key` in the query string, decoded.
pub(crate) fn query_value(query: Option<&str>, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// `query.since ? new Date(query.since) : undefined` as an ISO string; an
/// invalid date throws in Node (500).
fn since(query: Option<&str>) -> Result<Option<String>, Failure> {
    match query_value(query, "since").filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => js::date::parse(&s)
            .and_then(js::date::iso_string)
            .map(Some)
            .ok_or_else(|| Failure::internal("RangeError: Invalid time value")),
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<Value, Failure> {
    serde_json::to_value(v).map_err(|e| Failure::internal(e.to_string()))
}

/// `GET /api/models/usage?since`.
pub(crate) async fn usage(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = signed_out(&p) {
        return Ok(r);
    }
    let user = p.user.as_ref().map(|u| u.id.as_str()).unwrap_or_default();
    let since = since(q.as_deref())?;
    let reg = ModelRegistry::new(state.db()?.clone());
    // Two full aggregates over cost_log, polled by the phone: run side by side.
    let (totals, by_model) = tokio::try_join!(
        reg.get_user_stats(user, since.as_deref()),
        reg.get_user_stats_by_model(user, since.as_deref()),
    )?;
    Ok(Reply::ok(
        json!({ "stats": to_json(&totals)?, "byModel": to_json(&by_model)? }),
    ))
}

/// `GET /api/models/usage/daily?days` (default 30).
pub(crate) async fn usage_daily(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = signed_out(&p) {
        return Ok(r);
    }
    let user = p.user.as_ref().map(|u| u.id.as_str()).unwrap_or_default();
    let days = match query_value(q.as_deref(), "days").filter(|d| !d.is_empty()) {
        None => 30.0,
        // `parseInt` NaN makes an Invalid Date that Drizzle throws on.
        Some(d) => js::parse_int(&d).ok_or_else(|| Failure::internal("Invalid time value"))?,
    };
    // A negative count puts `since` in the future: no rows.
    if days < 0.0 {
        return Ok(Reply::ok(json!({ "daily": [] })));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped
    let days = days.min(f64::from(u32::MAX)) as u32;
    let daily = ModelRegistry::new(state.db()?.clone())
        .get_daily_usage(user, days)
        .await?;
    Ok(Reply::ok(json!({ "daily": to_json(&daily)? })))
}

/// `GET /api/models/usage/global?since` (admin).
pub(crate) async fn usage_global(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let since = since(q.as_deref())?;
    let totals = ModelRegistry::new(state.db()?.clone())
        .get_global_stats(since.as_deref())
        .await?;
    Ok(Reply::ok(to_json(&totals)?))
}

fn is_uuid_pattern(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `GET /api/models/usage/session/{sessionId}`: the owner of a chat
/// (`canActInSession(…, 'settings')`; never a room).
pub(crate) async fn usage_session(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(session): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    if !is_uuid_pattern(&session) {
        return Err(Failure::Validation("params".into()));
    }
    let db = state.db()?;
    let owner: Option<(String, String)> =
        sqlx::query_as("SELECT kind, user_id::text FROM sessions WHERE id = $1::uuid")
            .bind(&session)
            .fetch_optional(db)
            .await?;
    if !owner.is_some_and(|(kind, u)| kind != "room" && u == user.id) {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Session not found" }),
        ));
    }
    let totals = ModelRegistry::new(db.clone())
        .get_session_stats(&session)
        .await?;
    Ok(Reply::ok(json!({ "stats": to_json(&totals)? })))
}

/// `isPersonalRow` / extension refusal, shared by delete and default.
async fn refusal(db: &PgPool, name: &str) -> Result<Option<&'static str>, Failure> {
    if is_extension_model_name(name) {
        return Ok(Some(EXTENSION_ROW_REFUSAL));
    }
    let plugin: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_config WHERE name = $1 AND provider = 'plugin')",
    )
    .bind(name)
    .fetch_one(db)
    .await?;
    if plugin {
        return Ok(Some(PLUGIN_ROW_REFUSAL));
    }
    Ok(ModelRegistry::new(db.clone())
        .is_personal_model_name(name)
        .await?
        .then_some(PERSONAL_ROW_REFUSAL))
}

/// `DELETE /api/models/{name}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let db = state.db()?;
    if let Some(e) = refusal(db, &name).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "deleted": false, "error": e }),
        ));
    }
    let gone: Option<String> =
        sqlx::query_scalar("DELETE FROM model_config WHERE name = $1 RETURNING model_id")
            .bind(&name)
            .fetch_optional(db)
            .await?;
    if let Some(model_id) = &gone {
        ModelRegistry::new(db.clone())
            .invalidate_node_cache(&name, model_id)
            .await?;
    }
    Ok(Reply::ok(json!({ "deleted": gone.is_some() })))
}

/// `POST /api/models/{name}/default`.
pub(crate) async fn set_default(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let db = state.db()?;
    if let Some(e) = refusal(db, &name).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "success": false, "error": e }),
        ));
    }
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM model_config WHERE name = $1)")
            .bind(&name)
            .fetch_one(db)
            .await?;
    if !exists {
        return Ok(Reply::ok(json!({ "success": false })));
    }
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE model_config SET is_default = false WHERE is_default = true")
        .execute(&mut *tx)
        .await?;
    let done = sqlx::query(
        "UPDATE model_config SET is_default = true, updated_at = now() WHERE name = $1",
    )
    .bind(&name)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    octipus_db::kv::delete(db, "model:default").await?;
    Ok(Reply::ok(json!({ "success": done })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_follow_node() {
        assert_eq!(
            parse_model_list(&json!({"data":[{"id":"a"},{"id":""},{"x":1}]})),
            vec!["a"]
        );
        assert_eq!(parse_model_list(&json!([{"id":"b"}])), vec!["b"]);
        assert!(parse_model_list(&json!({"data":"x"})).is_empty());
        assert_eq!(normalize(" http://h/v1// "), "http://h/v1");
        assert!(is_uuid_pattern("0123abcd-0000-4000-8000-00000000000F"));
        assert!(!is_uuid_pattern("nope"));
        assert_eq!(since(Some("since=")).unwrap(), None);
        assert!(since(Some("since=garbage")).is_err());
        assert!(PRESETS.as_array().is_some_and(|a| !a.is_empty()));
    }
}
