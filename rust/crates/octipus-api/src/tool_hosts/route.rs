//! Tool groups that are thin wrappers over a native route (cases, records,
//! `mcp_admin`, `repo_registry`): the agent's call runs the route handler as the
//! agent's user in the turn's workspace, and the route's refusal is the
//! tool's `{ error }` result. One place builds the principal and reads the
//! reply, so a group only maps its arguments.

use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, header};
use octipus_tools::{ToolContext, ToolError};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Credential, Failure, Principal, Reply, User, Workspace};

/// The front a route-backed group calls into.
#[derive(Clone)]
pub(crate) struct Front {
    pub(crate) state: Arc<AppState>,
}

pub(crate) fn failed(m: impl Into<String>) -> ToolError {
    ToolError::Failed(m.into())
}

/// Runs `f` to completion from a tool handler (they run on the blocking pool).
pub(crate) fn block<T>(f: impl std::future::Future<Output = T>) -> Result<T, ToolError> {
    Ok(tokio::runtime::Handle::try_current()
        .map_err(|e| failed(e.to_string()))?
        .block_on(f))
}

impl Front {
    pub(crate) fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    /// `agentPrincipal(context)`: the agent's user in the personal workspace,
    /// or, in a space turn, as the member they are now (fail closed).
    pub(crate) async fn principal(&self, ctx: &ToolContext) -> Result<Principal, ToolError> {
        if !is_uuid(&ctx.user_id) {
            return Err(failed(
                "Agent context has no userId: a tool reading user data needs the user it works for",
            ));
        }
        let user = User {
            id: ctx.user_id.clone(),
            username: String::new(),
            is_admin: false,
            scopes: Vec::new(),
            credential: Credential::ApiToken,
            actor_user_id: None,
        };
        let workspace = if ctx.in_space {
            let space = ctx.workspace_id.as_deref().filter(|w| is_uuid(w));
            let gone = || failed("Space not found");
            let space = space.ok_or_else(gone)?;
            let db = self.state.db().map_err(|e| failed(e.to_string()))?;
            let found: Option<(bool, Option<String>)> = sqlx::query_as(
                "SELECT w.archived_at IS NOT NULL,
                        (SELECT m.role FROM workspace_members m JOIN users u ON u.id = m.user_id
                          WHERE m.workspace_id = w.id AND m.user_id = $2::uuid
                            AND u.is_active = true AND u.kind = 'local' LIMIT 1)
                   FROM workspaces w WHERE w.id = $1::uuid AND w.kind = 'shared'",
            )
            .bind(space)
            .bind(&ctx.user_id)
            .fetch_optional(db)
            .await
            .map_err(|e| failed(e.to_string()))?;
            let Some((archived, Some(role))) = found else {
                return Err(gone());
            };
            Some(Workspace::Shared {
                id: space.to_owned(),
                role,
                archived,
            })
        } else {
            ctx.workspace_id
                .clone()
                .map(|id| Workspace::Personal { id })
        };
        Ok(Principal {
            user: Some(user),
            workspace,
        })
    }
}

impl Front {
    /// The id of the row of `table` in the caller's scope with this
    /// `external_key` (`createOnce`'s lookup).
    pub(crate) async fn by_key(
        &self,
        table: &'static str,
        p: &Principal,
        key: &str,
    ) -> Result<Option<String>, ToolError> {
        let s = crate::routes::cases::scope(p).ok_or_else(|| failed("Not authenticated"))?;
        let db = self.state.db().map_err(|e| failed(e.to_string()))?;
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT x.id::text FROM {table} x WHERE {} AND x.external_key = $4 LIMIT 1",
            s.rows("x")
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(false)
        .bind(key)
        .fetch_optional(db)
        .await
        .map_err(|e| failed(e.to_string()))
    }

    /// Stamps a row the route just created with what only the agent path
    /// knows: its `external_key` and, for `agent_source`, `source = 'agent'`
    /// with the session as `source_ref`.
    // ponytail: two writes (route insert, then stamp) where Node inserts once; a
    // concurrent call with the same key loses the stamp, not the row. Move the
    // route's insert into a shared function taking source/key to make it atomic.
    pub(crate) async fn stamp(
        &self,
        table: &'static str,
        id: &str,
        key: Option<&str>,
        agent_source: Option<&str>,
    ) -> Result<(), ToolError> {
        let db = self.state.db().map_err(|e| failed(e.to_string()))?;
        let sql = match agent_source {
            Some(_) => format!(
                "UPDATE {table} SET source = 'agent', source_ref = $3::jsonb, external_key = COALESCE($2, external_key) WHERE id = $1::uuid"
            ),
            None => format!(
                "UPDATE {table} SET external_key = COALESCE($2, external_key) WHERE id = $1::uuid"
            ),
        };
        let source_ref = agent_source
            .filter(|s| !s.is_empty())
            .map(|s| json!({ "sessionId": s }).to_string());
        let q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).bind(key);
        let q = if agent_source.is_some() {
            q.bind(source_ref)
        } else {
            q
        };
        q.execute(db).await.map_err(|e| failed(e.to_string()))?;
        Ok(())
    }
}

/// A route's answer as the tool's result: its body, or `{ error }` (with the
/// route's `problems`) for an error status; a validation refusal is
/// `Invalid request data`, a server failure is logged and answered plainly.
pub(crate) fn value(r: Result<Reply, Failure>) -> Result<Value, ToolError> {
    match r {
        Ok(reply) if reply.is_error() => {
            let body = reply.body();
            let mut out = Map::new();
            out.insert(
                "error".into(),
                body.get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("Request failed")),
            );
            if let Some(p) = body.get("problems") {
                out.insert("problems".into(), p.clone());
            }
            Ok(Value::Object(out))
        }
        Ok(reply) => Ok(reply.body().clone()),
        Err(Failure::Validation(_)) => Ok(json!({ "error": "Invalid request data" })),
        Err(Failure::Taken(_)) => Ok(json!({ "error": "That already exists" })),
        Err(Failure::Full(_)) => Err(failed("The server's disk is full. Nothing was saved.")),
        Err(Failure::Internal(m)) => {
            tracing::error!(error = %m, "route-backed tool failed");
            Err(failed("The request failed."))
        }
    }
}

/// A JSON request body as the routes read it.
pub(crate) fn json_body(m: Map<String, Value>) -> (HeaderMap, Bytes) {
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (h, Bytes::from(Value::Object(m).to_string()))
}

/// A query string from pairs, percent-encoded (an `Option` as `RawQuery` takes it).
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn query(pairs: &[(&str, String)]) -> Option<String> {
    let q: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", octipus_models::js::encode_uri_component(v)))
        .collect();
    Some(q.join("&"))
}

/// JavaScript's `String(v)` for the argument types a model sends.
pub(crate) fn string_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => octipus_models::js::stringify(other),
    }
}

/// `typeof v === 'string'` → the string.
pub(crate) fn str_arg<'a>(args: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str)
}

/// `normalizeLabel(value, max)`: trimmed, bounded, empty → none.
pub(crate) fn label(v: Option<&Value>, max: usize) -> Option<String> {
    let s = octipus_models::js::trim(v?.as_str()?);
    (!s.is_empty()).then(|| s.chars().take(max).collect())
}

/// `clampLimit(v, fallback)` for a tool's `limit`.
pub(crate) fn limit(v: Option<&Value>, fallback: i64) -> i64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => octipus_models::js::parse_int(s),
        _ => None,
    };
    #[allow(clippy::cast_possible_truncation)]
    n.filter(|n| n.is_finite())
        .map_or(fallback, |n| (n.trunc() as i64).clamp(1, 200))
}

/// The group's JSON-Schema `parameters` from a property object and its
/// required names.
pub(crate) fn schema(properties: &Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_and_limit_follow_node() {
        assert_eq!(label(Some(&json!("  ab ")), 1).as_deref(), Some("a"));
        assert_eq!(label(Some(&json!("  ")), 5), None);
        assert_eq!(label(Some(&json!(3)), 5), None);
        assert_eq!(limit(Some(&json!(999)), 50), 200);
        assert_eq!(limit(Some(&json!("x")), 50), 50);
        assert_eq!(limit(None, 50), 50);
        assert_eq!(limit(Some(&json!(0)), 50), 1);
    }

    #[test]
    fn error_reply_is_an_error_result() {
        let r = Reply::status(
            axum::http::StatusCode::NOT_FOUND,
            json!({ "error": "Case not found" }),
        );
        assert_eq!(
            value(Ok(r)).ok(),
            Some(json!({ "error": "Case not found" }))
        );
        assert_eq!(value(Ok(Reply::ok(json!([1])))).ok(), Some(json!([1])));
    }
}
