//! `GET /api/me/workspaces/overview`, `GET /api/me/sessions/{id}/workspace`
//! and `GET /api/me/needs-you`: what the workspace switcher and the Needs you
//! list need about every workspace and shared space the user may open,
//! whichever one the request itself acts in.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use octipus_agent::session_workspace::{OPENABLE, session_workspaces};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::companion::threads::{self, HOME, OWN_CHAT};
use super::{rooms, spaces};
use crate::AppState;
use crate::pipeline::auth::User;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// The signed-in user; 401 for nobody, 403 for a token without one of `scopes`.
fn reader<'a>(p: &'a Principal, scopes: &[&str]) -> Result<&'a User, Reply> {
    let Some(user) = &p.user else {
        return Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    let allowed = user.scopes.is_empty()
        || user
            .scopes
            .iter()
            .any(|s| s == "api:admin" || scopes.contains(&s.as_str()));
    if allowed {
        Ok(user)
    } else {
        Err(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Read scope required", "code": "scope_unavailable" }),
        ))
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    name: String,
    kind: String,
    is_default: bool,
}

/// When each of `workspaces` was last active: the last change to a goal or a
/// chat of the user's own there (the chats the thread list may show), and in
/// a space also to a room they may enter (`accessToRoom`). One without any is
/// not in the map.
async fn last_activity(
    db: &PgPool,
    user: &str,
    workspaces: &[String],
) -> Result<HashMap<String, String>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        r#"SELECT a.id::text, to_char(max(a.at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') FROM (
             SELECT {HOME} AS id, s.updated_at AS at FROM sessions s
             WHERE {OWN_CHAT} AND coalesce(s.context->'companionMaintenance', 'false'::jsonb) IN ('false'::jsonb, 'null'::jsonb)
             UNION ALL
             SELECT workspace_id, updated_at FROM companion_goals
             WHERE user_id = $1::uuid AND workspace_id = ANY($2::text[]::uuid[])
             UNION ALL
             SELECT s.workspace_id, s.updated_at
             FROM workspace_members m JOIN sessions s ON s.workspace_id = m.workspace_id AND s.kind = 'room'
             WHERE m.user_id = $1::uuid AND m.workspace_id = ANY($2::text[]::uuid[]) AND CASE WHEN m.role = 'guest'
               THEN coalesce(m.scope->'rooms' @> to_jsonb(s.id::text), false)
               ELSE s.room_visibility = 'space' OR EXISTS (
                 SELECT 1 FROM room_members r WHERE r.session_id = s.id AND r.user_id = $1::uuid) END
           ) a GROUP BY a.id"#
    )))
    .bind(user)
    .bind(workspaces)
    // As for the counts: a kept plan converts the list again for every chat.
    .persistent(false)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// `GET /api/me/workspaces/overview`. Threads are personal, so a space has no
/// counts: `null`, not 0.
pub(crate) async fn overview(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    // As `GET /api/companion/threads`, whose groups these are.
    let user = match reader(&p, &["api:read"]) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    let db = state.db()?;
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT w.id::text, w.name, w.kind, w.is_default FROM workspaces w
         WHERE w.archived_at IS NULL AND {OPENABLE}
         ORDER BY w.kind, w.is_default DESC, w.created_at, w.id"
    )))
    .bind(&user.id)
    .fetch_all(db)
    .await?;
    let all: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let active = last_activity(db, &user.id, &all).await?;
    let personal: Vec<String> = rows
        .iter()
        .filter(|r| r.kind == "personal")
        .map(|r| r.id.clone())
        .collect();
    let (counts, warnings) = match threads::counts(&state, &user.id, &personal).await {
        Ok(read) => read,
        Err(reply) => return Ok(reply),
    };
    let workspaces: Vec<Value> = rows
        .iter()
        .map(|r| {
            let own =
                (r.kind == "personal").then(|| counts.get(&r.id).copied().unwrap_or_default());
            json!({
                "id": r.id,
                "name": r.name,
                "kind": r.kind,
                "isDefault": r.is_default,
                "needsYou": own.map(|c| c.needs_you),
                "working": own.map(|c| c.working),
                "lastActivity": active.get(&r.id),
            })
        })
        .collect();
    Ok(Reply::ok(
        json!({ "workspaces": workspaces, "warnings": warnings }),
    ))
}

/// `GET /api/me/needs-you`: the threads of every personal workspace that need
/// the owner, as each project home groups them. The one list behind Today, the
/// bell and the tray.
pub(crate) async fn needs_you(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match reader(&p, &["api:read"]) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    let personal: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT w.id::text FROM workspaces w
         WHERE w.archived_at IS NULL AND w.kind = 'personal' AND {OPENABLE}"
    )))
    .bind(&user.id)
    .fetch_all(state.db()?)
    .await?;
    Ok(
        match threads::needing_you(&state, &user.id, &personal).await {
            Ok((items, warnings)) => Reply::ok(json!({ "items": items, "warnings": warnings })),
            Err(reply) => reply,
        },
    )
}

/// `GET /api/me/sessions/{id}/workspace`. Whatever the user cannot open is the
/// same 404, also when it does not exist or is no id at all.
pub(crate) async fn of_session(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    uri: Uri,
) -> Result<Reply, Failure> {
    spaces::done(workspace_of(&state, &p, &uri).await)
}

async fn workspace_of(state: &AppState, p: &Principal, uri: &Uri) -> spaces::Out<Reply> {
    let user = reader(p, &["api:read", "api:chat"]).map_err(spaces::Refusal::Reply)?;
    // The raw segment: a uuid has no escapes, and a broken one is no other error.
    let id = uri
        .path()
        .strip_prefix("/api/me/sessions/")
        .and_then(|rest| rest.strip_suffix("/workspace"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut found = None;
    if is_uuid(&id) {
        found = session_workspaces(state.db()?, &user.id, &[&id])
            .await?
            .remove(&id);
    }
    if found.as_ref().is_some_and(|w| w.session_kind == "room")
        && rooms::room_workspace_for(state, &user.id, &id)
            .await?
            .is_none()
    {
        found = None;
    }
    Ok(match found {
        Some(w) => Reply::ok(json!({
            "sessionId": id,
            "sessionKind": w.session_kind,
            "workspace": { "id": w.id, "name": w.name, "kind": w.kind, "isDefault": w.is_default },
        })),
        None => Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Session not found" }),
        ),
    })
}
