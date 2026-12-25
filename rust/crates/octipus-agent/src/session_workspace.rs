//! Which workspace a session belongs to, for the user who wants to open it.
//! Everything that names a workspace to a user (permission requests,
//! approvals, notifications, links to a session) reads it here, so that
//! nobody is told the name of a workspace they cannot open.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

/// The workspaces `w` that user `$1` may open: their own, and the spaces they
/// are a member of (as the `X-Octipus-Workspace` header is resolved).
pub const OPENABLE: &str = "(w.kind = 'personal' AND w.user_id = $1::uuid
    OR w.kind = 'shared' AND EXISTS (SELECT 1 FROM workspace_members m JOIN users mu ON mu.id = m.user_id
      WHERE m.workspace_id = w.id AND m.user_id = $1::uuid AND mu.is_active AND mu.kind = 'local'))";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionWorkspace {
    pub session_id: String,
    /// `sessions.kind`: `chat` or `room`.
    pub session_kind: String,
    pub id: String,
    pub name: String,
    /// `personal` or `shared`.
    pub kind: String,
    pub is_default: bool,
}

impl SessionWorkspace {
    /// Add `workspaceId` and `workspaceName` to `target`, a JSON object.
    pub fn name_in(&self, target: &mut Value) {
        target["workspaceId"] = json!(self.id);
        target["workspaceName"] = json!(self.name);
    }
}

/// The workspaces of those of `sessions` that `user` owns or that are rooms,
/// by session id, as far as the user may open the workspace. A session from
/// before workspaces belongs to its owner's default one. Whether the user may
/// enter a private room is not decided here.
///
/// # Errors
/// The query failed.
pub async fn session_workspaces(
    pool: &PgPool,
    user: &str,
    sessions: &[&str],
) -> Result<HashMap<String, SessionWorkspace>, sqlx::Error> {
    let ids: Vec<String> = sessions
        .iter()
        .filter_map(|s| uuid::Uuid::parse_str(s).ok())
        .map(|id| id.to_string())
        .collect();
    if ids.is_empty() || uuid::Uuid::parse_str(user).is_err() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, String, String, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.id::text, s.kind, w.id::text, w.name, w.kind, w.is_default
         FROM sessions s JOIN workspaces w ON w.id = coalesce(s.workspace_id,
           CASE WHEN s.user_id = $1::uuid THEN (SELECT d.id FROM workspaces d WHERE d.user_id = $1::uuid AND d.is_default) END)
         WHERE s.id = ANY($2::text[]::uuid[]) AND (s.user_id = $1::uuid OR s.kind = 'room') AND {OPENABLE}"
    )))
    .bind(user)
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(session_id, session_kind, id, name, kind, is_default)| {
            let found = SessionWorkspace {
                session_id: session_id.clone(),
                session_kind,
                id,
                name,
                kind,
                is_default,
            };
            (session_id, found)
        })
        .collect())
}

/// How long a request to the user waits for the name of its workspace. Long
/// for this query, also on a busy server, and short for someone who has to
/// answer.
const NAME_WAIT: Duration = Duration::from_secs(5);

/// [`session_workspaces`] for a request that has to reach the user with or
/// without the name: a failed read, or one that takes too long, is logged and
/// finds nothing.
pub async fn request_workspaces(
    pool: &PgPool,
    user: &str,
    sessions: &[&str],
) -> HashMap<String, SessionWorkspace> {
    match tokio::time::timeout(NAME_WAIT, session_workspaces(pool, user, sessions)).await {
        Ok(Ok(found)) => return found,
        Ok(Err(err)) => tracing::warn!(%err, "Workspace of a request to the user unavailable"),
        Err(_) => tracing::warn!("Workspace of a request to the user not read in time"),
    }
    HashMap::new()
}

/// Tell `user` the workspace of each of `items` that has a `sessionId`. See
/// [`request_workspaces`] for a read that fails.
pub async fn name_workspaces(pool: &PgPool, user: &str, items: &mut [Value]) {
    let sessions: Vec<&str> = items
        .iter()
        .filter_map(|v| v["sessionId"].as_str())
        .collect();
    let found = request_workspaces(pool, user, &sessions).await;
    for item in items {
        if let Some(w) = item["sessionId"].as_str().and_then(|s| found.get(s)) {
            w.name_in(item);
        }
    }
}
