//! `authorize`, the audit rows and `run` of src/api/routes/plugin-host.ts.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use octipus_artifacts::page::RateLimiter;
use octipus_tools::egress_proxy::{
    HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER, egress_stamp_valid,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    HostGrant, approval_stamp, data_approval, now_ms, read_level_of, session_level_of,
    verify_host_token,
};
use crate::AppState;
use crate::pipeline::{ClientAddr, Failure, Reply, Workspace};

/// One host API request: the front's state, its headers and the caller's address.
pub(crate) struct Host {
    pub(crate) state: Arc<AppState>,
    pub(crate) headers: HeaderMap,
    /// `clientIp`: `unknown` when the pipeline recorded none.
    pub(crate) ip: String,
}

impl FromRequestParts<Arc<AppState>> for Host {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self {
            state: Arc::clone(state),
            headers: parts.headers.clone(),
            ip: parts
                .extensions
                .get::<ClientAddr>()
                .and_then(|a| a.0.clone())
                .unwrap_or_else(|| "unknown".to_owned()),
        })
    }
}

/// The principal a token acts as (`principalOf`), re-resolved per request.
#[derive(Debug, Clone)]
pub(crate) struct HostPrincipal {
    pub(crate) user_id: String,
    pub(crate) workspace: Workspace,
}

impl HostPrincipal {
    pub(crate) fn workspace_id(&self) -> &str {
        match &self.workspace {
            Workspace::Personal { id } | Workspace::Shared { id, .. } => id,
        }
    }

    pub(crate) const fn is_shared(&self) -> bool {
        matches!(self.workspace, Workspace::Shared { .. })
    }
}

pub(crate) struct Authorized {
    pub(crate) grant: Arc<HostGrant>,
    pub(crate) principal: HostPrincipal,
    pub(crate) db: PgPool,
}

/// An endpoint's answer, and what it adds to its audit row.
#[derive(Debug, Default)]
pub(crate) struct Out {
    /// `ctx.set.status`; `None`: 200, not set.
    pub(crate) status: Option<StatusCode>,
    pub(crate) body: Value,
    pub(crate) retry_after: Option<i64>,
    pub(crate) details: Map<String, Value>,
}

impl Out {
    pub(crate) fn ok(body: Value) -> Self {
        Self {
            body,
            ..Self::default()
        }
    }

    /// `ctx.set.status = status; details.code = code; return { error, code }`.
    pub(crate) fn refuse(status: StatusCode, error: impl Into<String>, code: &str) -> Self {
        let mut details = Map::new();
        details.insert("code".into(), code.into());
        Self {
            status: Some(status),
            body: json!({ "error": error.into(), "code": code }),
            details,
            retry_after: None,
        }
    }

    pub(crate) fn detail(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.to_owned(), value.into());
        self
    }

    fn status_code(&self) -> u16 {
        self.status.unwrap_or(StatusCode::OK).as_u16()
    }

    fn into_response(self) -> Response {
        let reply = match self.status {
            Some(s) => Reply::status(s, self.body),
            None => Reply::ok(self.body),
        };
        with_retry_after(reply.into_response(), self.retry_after)
    }
}

fn with_retry_after(mut res: Response, after: Option<i64>) -> Response {
    if let Some(after) = after {
        res.headers_mut()
            .insert("retry-after", HeaderValue::from(after));
    }
    res
}

/// One audit row per request (`audit`).
pub(crate) async fn audit(
    db: &PgPool,
    grant: Option<&HostGrant>,
    plugin: &str,
    op: &str,
    status: u16,
    details: Map<String, Value>,
) {
    let mut d = Map::new();
    d.insert("op".into(), op.into());
    d.insert("status".into(), status.into());
    if let Some(g) = grant {
        d.insert("tool".into(), g.tool.clone().into());
    }
    d.extend(details);
    let result = sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, 'plugin_host', $3, $4::jsonb)",
    )
    .bind(grant.map(|g| g.user_id.as_str()))
    .bind(if status < 400 {
        "tool_executed"
    } else {
        "permission_denied"
    })
    .bind(if plugin.is_empty() { "unknown" } else { plugin })
    .bind(Value::Object(d).to_string())
    .execute(db)
    .await;
    if let Err(err) = result {
        tracing::error!(%err, plugin, op, "plugin-host: audit row could not be written");
    }
}

/// Refusals without a token, counted per (code, package): one row per minute.
const REFUSAL_WINDOW_MS: i64 = 60_000;
static REFUSALS: LazyLock<Mutex<HashMap<String, (u64, i64)>>> = LazyLock::new(Mutex::default);
pub(super) static LIMITS: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::default);

/// `auditRefusalAggregate`.
async fn audit_refusal_aggregate(db: &PgPool, code: &str, plugin: &str, now: i64) {
    let count = {
        let mut map = REFUSALS.lock().unwrap_or_else(PoisonError::into_inner);
        let key = format!("{code}\n{plugin}");
        if let Some(entry) = map.get_mut(&key)
            && now - entry.1 < REFUSAL_WINDOW_MS
        {
            entry.0 += 1;
            return;
        }
        let count = 1 + map.get(&key).map_or(0, |e| e.0);
        map.insert(key, (0, now));
        if map.len() > 1000 {
            map.clear();
        }
        count
    };
    let mut d = Map::new();
    d.insert("code".into(), code.into());
    d.insert("count".into(), count.into());
    d.insert("windowMs".into(), REFUSAL_WINDOW_MS.into());
    audit(db, None, plugin, "refused", 401, d).await;
}

/// `/^[a-z][a-z0-9-]{1,49}$/`.
pub(crate) fn package_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=50).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// A refusal before any token is known: limited per address, audited as
/// one aggregate row per kind and minute.
async fn refuse_unknown(
    h: &Host,
    db: &PgPool,
    plugin: &str,
    error: &str,
    code: &str,
    now: i64,
) -> Response {
    let limited = LIMITS.check(&format!("plugin-host-refused:{}", h.ip), 20.0, 2.0, now);
    let named = if package_name_ok(plugin) {
        plugin
    } else {
        "unknown"
    };
    audit_refusal_aggregate(db, code, named, now).await;
    match limited {
        Ok(()) => Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": error, "code": code }),
        )
        .into_response(),
        Err(after) => with_retry_after(
            Reply::status(
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "Too many refused host API requests", "code": "rate_limited" }),
            )
            .into_response(),
            Some(after),
        ),
    }
}

/// `authorize`: the grant and its principal, or the refusal (audited).
/// `scope`: what the endpoint needs; `None` for one that only describes the token.
pub(crate) async fn authorize(
    h: &Host,
    db: &PgPool,
    op: &str,
    scope: Option<&str>,
) -> Result<Result<Authorized, Response>, Failure> {
    let plugin = header(&h.headers, HOST_API_EGRESS_HEADER).unwrap_or("");
    let token = header(&h.headers, "authorization")
        .and_then(|a| a.strip_prefix("Bearer "))
        .map_or("", str::trim);
    let now = now_ms();
    let refuse_unknown =
        |error: &'static str, code: &'static str| refuse_unknown(h, db, plugin, error, code, now);
    if !package_name_ok(plugin)
        || !egress_stamp_valid(plugin, header(&h.headers, HOST_API_EGRESS_KEY_HEADER))
    {
        return Ok(Err(refuse_unknown(
            "The host API is reached through the package's egress proxy",
            "not_via_proxy",
        )
        .await));
    }
    let Some(grant) = (!token.is_empty())
        .then(|| verify_host_token(token, plugin, now))
        .flatten()
    else {
        return Ok(Err(refuse_unknown(
            "A valid host API token for this package is required",
            "invalid_token",
        )
        .await));
    };
    let refuse = |out: Out| async {
        let mut d = out.details.clone();
        if let Some(s) = scope {
            d.insert("scope".into(), s.into());
        }
        audit(db, Some(&grant), plugin, op, out.status_code(), d).await;
        out.into_response()
    };
    if let Err(after) = LIMITS.check(
        &format!("plugin-host:{}:{}", grant.plugin, grant.user_id),
        60.0,
        10.0,
        now,
    ) {
        let mut out = Out::refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many host API requests",
            "rate_limited",
        );
        out.retry_after = Some(after);
        return Ok(Err(refuse(out).await));
    }
    if let Some(s) = scope
        && !grant.scopes.iter().any(|g| g == s)
    {
        return Ok(Err(refuse(Out::refuse(
            StatusCode::FORBIDDEN,
            format!("This call's token does not carry the scope {s}"),
            "scope_missing",
        ))
        .await));
    }
    let Some(principal) = principal_of(db, &grant).await? else {
        return Ok(Err(refuse(Out::refuse(
            StatusCode::FORBIDDEN,
            "The user or workspace of this call is no longer available",
            "principal_gone",
        ))
        .await));
    };
    if grant.data_approval != approval_stamp(data_approval(db, &grant.plugin).await?.as_ref()) {
        return Ok(Err(refuse(Out::refuse(
            StatusCode::FORBIDDEN,
            "The plugin data approval changed; use a fresh call.",
            "data_approval_changed",
        ))
        .await));
    }
    let kept = read_level_of(db, &grant.plugin, &grant.user_id).await?;
    grant.raise_read_level(kept.max(session_level_of(db, grant.session_id.as_deref()).await));
    Ok(Ok(Authorized {
        grant,
        principal,
        db: db.clone(),
    }))
}

/// `principalOf`: an active local user, in the workspace the call ran in.
async fn principal_of(db: &PgPool, grant: &HostGrant) -> Result<Option<HostPrincipal>, Failure> {
    let user: Option<(bool, String)> =
        sqlx::query_as("SELECT is_active, kind FROM users WHERE id::text = $1 LIMIT 1")
            .bind(&grant.user_id)
            .fetch_optional(db)
            .await?;
    if !user.is_some_and(|(active, kind)| active && kind == "local") {
        return Ok(None);
    }
    let ws = crate::pipeline::workspace::workspace_named(
        db,
        &grant.user_id,
        grant.workspace_id.as_deref(),
    )
    .await?;
    Ok(ws.map(|workspace| HostPrincipal {
        user_id: grant.user_id.clone(),
        workspace,
    }))
}

/// `launderingRefusal`: a call above level 1 may not write what has no level.
pub(crate) fn laundering_refusal(grant: &HostGrant, what: &str) -> Option<Out> {
    let level = grant.read_level();
    (level > 1).then(|| Out::refuse(
        StatusCode::FORBIDDEN,
        format!("This call works at protection level {level} (what the package has read for this user, or what the calling session holds); {what} have no protection level, so it may not write them (it may write a document, stored at level {level} or higher)"),
        "read_level",
    ))
}

/// `run`: authorize, run the body, audit its outcome (in aggregate with `aggregate`).
pub(crate) async fn run<F, Fut>(
    h: &Host,
    op: &'static str,
    scope: Option<&'static str>,
    aggregate: bool,
    body: F,
) -> Response
where
    F: FnOnce(Authorized) -> Fut,
    Fut: Future<Output = Result<Out, Failure>>,
{
    let db = match h.state.db() {
        Ok(db) => db.clone(),
        Err(f) => return f.into_response(),
    };
    let a = match authorize(h, &db, op, scope).await {
        Ok(Ok(a)) => a,
        Ok(Err(refused)) => return refused,
        Err(f) => return f.into_response(),
    };
    let grant = Arc::clone(&a.grant);
    let scoped = |mut d: Map<String, Value>| {
        if let Some(s) = scope {
            d.insert("scope".into(), s.into());
        }
        d
    };
    match body(a).await {
        Ok(out) => {
            let status = out.status_code();
            let details = scoped(out.details.clone());
            if aggregate {
                super::store::audit_aggregate(&db, &grant, op, status, details).await;
            } else {
                audit(&db, Some(&grant), &grant.plugin, op, status, details).await;
            }
            out.into_response()
        }
        Err(err) => {
            tracing::error!(%err, plugin = grant.plugin, op, "plugin-host: request failed");
            audit(
                &db,
                Some(&grant),
                &grant.plugin,
                op,
                500,
                scoped(Map::new()),
            )
            .await;
            Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "The host API request failed" }),
            )
            .into_response()
        }
    }
}

/// What this front does not serve natively yet: the request fails as Node's
/// `run` answers a thrown error (500, audited). Owner: N1 67921d0e.
pub(crate) fn not_native(op: &str) -> Failure {
    Failure::internal(format!(
        "plugin-host {op}: no native service on this front yet (N1 67921d0e)"
    ))
}
