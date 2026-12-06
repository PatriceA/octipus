//! `GET /api/me/orgs` (`orgMeRoutes`, src/api/routes/orgs.ts): the orgs the
//! caller is a member of (`OrgWorkspaceManager.listForUser`,
//! src/security/orgs.ts). Read-only and without process state in Node, so it
//! is native while the org admin routes stay with Node (consistency audit:
//! NATIVE-SAFE).

use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// The caller's orgs, one `organizations` row each as Drizzle returns it
/// (schema field order, timestamps as `Date.toISOString`); `$1` user id.
const LIST_SQL: &str = r#"SELECT json_build_object(
    'id', o.id, 'slug', o.slug, 'name', o.name, 'createdBy', o.created_by, 'metadata', o.metadata,
    'createdAt', to_char(o.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(o.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
  FROM org_members m JOIN organizations o ON o.id = m.org_id WHERE m.user_id = $1::uuid"#;

/// `GET /api/me/orgs`: `{ orgs }`; 401 `Authentication required` (`requireAuth`).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    // ponytail: Node's join has no ORDER BY either, so several orgs come in
    // plan order on both sides; add `ORDER BY` on both if a client ever
    // depends on it.
    let rows: Vec<String> = sqlx::query_scalar(LIST_SQL)
        .bind(&user.id)
        .fetch_all(state.db()?)
        .await?;
    let orgs = rows
        .iter()
        .map(|r| serde_json::from_str::<Value>(r).map_err(|e| Failure::internal(e.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Reply::ok(json!({ "orgs": orgs })))
}
