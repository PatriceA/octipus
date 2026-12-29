//! The instance side of the optional hosted relay (docs/RELAY.md): enroll
//! with an invite, long-poll the relay's queue, leave. Not the group-room
//! bridge of `routes/channels/relay.rs`.
//!
//! The token lives in the system vault (`relay_token`); the instance id and
//! the address it enrolled at in `kv_store` (`hosted_relay`), so changing
//! `relay.url` later only affects the next enrollment.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get, post};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};
use crate::routes::{notes::body_object, vault};
use crate::{AppState, NativeRoute};

pub(crate) const DEFAULT_URL: &str = "https://relay.octipus.cc";
const VAULT_NAME: &str = "relay_token";
const KV: &str = "hosted_relay";
/// The last queue id processed, sent as `after` (the relay's acknowledgement).
const KV_AFTER: &str = "hosted_relay:after";
/// The relay holds a poll up to 25 s.
const POLL_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_BACKOFF: Duration = Duration::from_mins(1);

struct Runtime {
    task: Option<tokio::task::AbortHandle>,
    last_ok: Option<String>,
    last_error: Option<String>,
}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    task: None,
    last_ok: None,
    last_error: None,
});

fn runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(PoisonError::into_inner)
}

fn record(result: Result<(), String>) {
    let mut rt = runtime();
    match result {
        Ok(()) => {
            rt.last_ok = Some(chrono::Utc::now().to_rfc3339());
            rt.last_error = None;
        }
        Err(e) => rt.last_error = Some(e),
    }
}

fn policy_off() -> bool {
    crate::policy::current().relay_off
}

/// `{"instanceId", "url"}` of the enrollment, without touching the vault.
async fn enrolled(db: &PgPool) -> Result<Option<Value>, Failure> {
    Ok(octipus_db::kv::get(db, KV)
        .await?
        .and_then(|raw| serde_json::from_str(&raw).ok()))
}

struct Enrollment {
    url: String,
    token: String,
}

/// The enrollment with its token (a vault read, audited: once per task).
async fn enrollment(native: &Native) -> Result<Option<Enrollment>, Failure> {
    let Some(e) = enrolled(&native.db).await? else {
        return Ok(None);
    };
    let keys = native.vault_keys().await?;
    let token = vault::get_by_name(&native.db, &keys, "system", VAULT_NAME).await?;
    Ok(token.map(|token| Enrollment {
        url: e["url"].as_str().unwrap_or(DEFAULT_URL).to_owned(),
        token,
    }))
}

/// Starts the poll task unless the policy forbids it or it runs already. It
/// ends by itself when the install is not enrolled.
pub(crate) fn spawn(state: &Arc<AppState>) {
    if policy_off() || state.native.is_none() {
        return;
    }
    let mut rt = runtime();
    if rt.task.as_ref().is_some_and(|t| !t.is_finished()) {
        return;
    }
    rt.task = Some(tokio::spawn(run(Arc::downgrade(state))).abort_handle());
}

pub(crate) fn stop() {
    if let Some(task) = runtime().task.take() {
        task.abort();
    }
}

async fn run(weak: Weak<AppState>) {
    let start = async {
        let state = weak.upgrade()?;
        let native = state.native.as_ref()?;
        let e = enrollment(native).await.ok().flatten()?;
        let after = octipus_db::kv::get(&native.db, KV_AFTER)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0i64);
        Some((e, after))
    };
    let Some((e, mut after)) = start.await else {
        return;
    };
    let http = match reqwest::Client::builder().timeout(POLL_TIMEOUT).build() {
        Ok(c) => c,
        Err(err) => return record(Err(err.to_string())),
    };
    tracing::info!(url = %e.url, "hosted relay: polling");
    let mut backoff = Duration::from_secs(1);
    loop {
        match poll_once(&http, &e, after).await {
            Ok(rows) => {
                record(Ok(()));
                backoff = Duration::from_secs(1);
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let last = after;
                for row in &rows {
                    dispatch(&state, row).await;
                    after = after.max(row["id"].as_i64().unwrap_or(after));
                }
                if after != last
                    && let Ok(db) = state.db()
                    && let Err(err) = octipus_db::kv::set(db, KV_AFTER, &after.to_string(), 0).await
                {
                    tracing::warn!(%err, "hosted relay: cannot store the poll position");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "hosted relay: poll failed");
                record(Err(err));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
        if weak.strong_count() == 0 {
            return;
        }
    }
}

/// One `GET /v1/poll`: the rows after `after`, or why not.
async fn poll_once(
    http: &reqwest::Client,
    e: &Enrollment,
    after: i64,
) -> Result<Vec<Value>, String> {
    let res = http
        .get(format!("{}/v1/poll?after={after}", e.url))
        .bearer_auth(&e.token)
        .send()
        .await
        .map_err(|err| format!("relay not reachable: {err}"))?;
    match res.status() {
        StatusCode::UNAUTHORIZED => {
            return Err("the relay does not know this install: leave and enroll again".into());
        }
        StatusCode::FORBIDDEN => return Err("the relay operator disabled this install".into()),
        s if !s.is_success() => return Err(format!("relay answered {s}")),
        _ => {}
    }
    let body = res.bytes().await.map_err(|err| err.to_string())?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| "relay answer is not JSON")?;
    match v.get("rows") {
        Some(Value::Array(rows)) => Ok(rows.clone()),
        _ => Err("relay answer has no rows".into()),
    }
}

/// One queued row, by kind. Never log bodies.
#[allow(clippy::match_single_binding, clippy::unused_async)] // later phases add awaiting arms
async fn dispatch(_state: &AppState, row: &Value) {
    match row["kind"].as_str().unwrap_or_default() {
        kind => tracing::info!(kind, "hosted relay: no handler for this kind, skipped"),
    }
}

pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("admin"),
    };
    vec![
        (route("GET", "/api/admin/relay"), get(status)),
        (route("POST", "/api/admin/relay/enroll"), post(enroll)),
        (route("POST", "/api/admin/relay/leave"), post(leave)),
    ]
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("relay route without a database"))
}

async fn setting(native: &Native, key: &str) -> Option<Value> {
    native.settings().current().await?.service.get(key).cloned()
}

fn refused(status: StatusCode, error: &str) -> Reply {
    Reply::status(status, json!({ "error": error }))
}

/// `GET /api/admin/relay`.
async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let native = native(&state)?;
    let e = enrolled(&native.db).await?;
    let mut features = json!({});
    for f in ["telegram", "push", "ingress"] {
        features[f] = setting(native, &format!("relay.{f}"))
            .await
            .unwrap_or(Value::Bool(false));
    }
    let url = match &e {
        Some(e) => e["url"].clone(),
        None => setting(native, "relay.url")
            .await
            .unwrap_or_else(|| DEFAULT_URL.into()),
    };
    let rt = runtime();
    Ok(Reply::ok(json!({
        "enrolled": e.is_some(),
        "instanceId": e.as_ref().map(|e| e["instanceId"].clone()),
        "url": url,
        "policyDisabled": policy_off(),
        "running": rt.task.as_ref().is_some_and(|t| !t.is_finished()),
        "lastPollOk": rt.last_ok,
        "lastError": rt.last_error,
        "features": features,
    })))
}

fn trimmed<'a>(
    b: &'a serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().len() <= max => {
            Ok(Some(s.trim()).filter(|s| !s.is_empty()))
        }
        _ => Err(Failure::Validation(key.into())),
    }
}

/// `POST /api/admin/relay/enroll` `{ invite, url?, name? }`.
async fn enroll(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    if policy_off() {
        return Ok(refused(
            StatusCode::FORBIDDEN,
            "The policy file of this Octipus turns the relay off",
        ));
    }
    let b = body_object(&bytes)?;
    let invite = trimmed(&b, "invite", 200)?.ok_or_else(|| Failure::Validation("invite".into()))?;
    let name = trimmed(&b, "name", 100)?.unwrap_or("octipus");
    let native = native(&state)?;
    if enrolled(&native.db).await?.is_some() {
        return Ok(refused(
            StatusCode::CONFLICT,
            "Already enrolled. Leave the relay first.",
        ));
    }
    let url = match trimmed(&b, "url", 500)? {
        Some(u) => u.to_owned(),
        None => setting(native, "relay.url")
            .await
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_URL.into()),
    };
    let url = url.trim_end_matches('/').to_owned();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(Failure::Validation("url".into()));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| Failure::internal(e.to_string()))?;
    let Ok(res) = http
        .post(format!("{url}/v1/enroll"))
        .header("content-type", "application/json")
        .body(json!({ "invite": invite, "name": name }).to_string())
        .send()
        .await
    else {
        return Ok(refused(
            StatusCode::BAD_GATEWAY,
            &format!("The relay at {url} is not reachable"),
        ));
    };
    let ok = res.status().is_success();
    let code = res.status();
    let answer: Value =
        serde_json::from_slice(&res.bytes().await.unwrap_or_default()).unwrap_or_default();
    let (Some(id), Some(token)) = (answer["instance_id"].as_str(), answer["token"].as_str()) else {
        let why = answer["error"]
            .as_str()
            .map_or_else(|| code.to_string(), str::to_owned);
        let status = if ok {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::BAD_REQUEST
        };
        return Ok(refused(status, &format!("The relay refused: {why}")));
    };
    let keys = native.vault_keys().await?;
    crate::routes::settings::set_system_secret(
        &native.db,
        &keys,
        VAULT_NAME,
        token,
        "Hosted relay token (docs/RELAY.md)",
        &["system"],
    )
    .await?
    .map_err(Failure::internal)?;
    octipus_db::kv::delete(&native.db, KV_AFTER).await?;
    octipus_db::kv::set(
        &native.db,
        KV,
        &json!({ "instanceId": id, "url": url }).to_string(),
        0,
    )
    .await?;
    tracing::info!(instance_id = id, %url, "hosted relay: enrolled");
    stop();
    spawn(&state);
    Ok(Reply::ok(json!({ "enrolled": true, "instanceId": id })))
}

/// `POST /api/admin/relay/leave`: tells the relay (best effort), then forgets
/// the token and the enrollment.
async fn leave(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    stop();
    let native = native(&state)?;
    let mut notified = false;
    if let Some(e) = enrollment(native).await? {
        let res = reqwest::Client::new()
            .delete(format!("{}/v1/me", e.url))
            .bearer_auth(&e.token)
            .timeout(Duration::from_secs(15))
            .send()
            .await;
        // 401: the relay already forgot this install.
        notified =
            res.is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::UNAUTHORIZED);
    }
    let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE vault SET is_active = false, updated_at = {}
         WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active
         RETURNING id::text",
        vault::NOW_MS
    )))
    .bind(VAULT_NAME)
    .fetch_all(&native.db)
    .await?;
    for id in ids {
        vault::audit(&native.db, "system", "credential_deleted", &id, None).await?;
    }
    octipus_db::kv::delete(&native.db, KV).await?;
    octipus_db::kv::delete(&native.db, KV_AFTER).await?;
    {
        let mut rt = runtime();
        rt.last_ok = None;
        rt.last_error = None;
    }
    tracing::info!(notified, "hosted relay: left");
    Ok(Reply::ok(
        json!({ "left": true, "relayNotified": notified }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in relay answering `/v1/poll` with `status` and `body`.
    async fn fake(status: u16, body: &'static str) -> String {
        let app = axum::Router::new().route(
            "/v1/poll",
            get(
                move |headers: axum::http::HeaderMap, q: axum::extract::RawQuery| async move {
                    assert_eq!(headers["authorization"], "Bearer tok");
                    assert_eq!(q.0.as_deref(), Some("after=7"));
                    (StatusCode::from_u16(status).unwrap(), body)
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[tokio::test]
    async fn a_poll_returns_rows_or_says_why_not() {
        let http = reqwest::Client::new();
        let e = |url| Enrollment {
            url,
            token: "tok".into(),
        };
        let rows = poll_once(
            &http,
            &e(fake(200, r#"{"rows":[{"id":8,"kind":"x","body":{}}]}"#).await),
            7,
        )
        .await;
        assert_eq!(rows.map(|r| r.len()), Ok(1));
        let disabled = poll_once(&http, &e(fake(403, "{}").await), 7).await;
        assert!(disabled.is_err_and(|m| m.contains("disabled")));
        let unknown = poll_once(&http, &e(fake(401, "{}").await), 7).await;
        assert!(unknown.is_err_and(|m| m.contains("enroll again")));
        let broken = poll_once(&http, &e(fake(200, "nope").await), 7).await;
        assert!(broken.is_err());
    }
}
