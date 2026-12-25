//! `/api/notifications` (src/api/routes/notifications.ts) over
//! `ScopedNotificationRepo` (src/db/repositories/scoped.ts): a member's
//! inbox, personal or the notifications a space filed for them.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use axum::http::{StatusCode, Uri};
use octipus_agent::session_workspace::{OPENABLE, session_workspaces};
use serde_json::{Value, json};
// Every dynamic SQL string below interpolates only the constant filters of `own`.
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// One notification row as Drizzle returns it, `JSON.stringify`-ready (field
/// order of the schema, `createdAt` as `Date.toISOString`).
const ROW_JSON: &str = r#"json_build_object(
    'id', n.id, 'userId', n.user_id, 'workspaceId', n.workspace_id, 'type', n.type, 'title', n.title,
    'body', n.body, 'metadata', n.metadata, 'read', n.read, 'deliveredChannels', n.delivered_channels,
    'createdAt', to_char(n.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// The rows a principal owns (`scope.own(notifications)`); `$1` user id,
/// `$2` workspace id. `by_id_admin`: an admin addressing one row by id is not
/// limited to their own rows in the personal scope (`{ byId: true }`).
fn own(principal: &Principal, by_id_admin: bool) -> (&'static str, Option<String>) {
    match &principal.workspace {
        Some(Workspace::Shared { id, .. }) => (
            "n.workspace_id = $2::uuid AND n.user_id = $1::uuid",
            Some(id.clone()),
        ),
        ws => {
            let id = match ws {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            };
            let filter = if by_id_admin {
                "($1::uuid IS NOT NULL) AND ($2::uuid IS NULL OR n.workspace_id = $2::uuid OR n.workspace_id IS NULL)
                 AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))"
            } else {
                "n.user_id = $1::uuid AND ($2::uuid IS NULL OR n.workspace_id = $2::uuid OR n.workspace_id IS NULL)
                 AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))"
            };
            (filter, id)
        }
    }
}

/// `?workspace=all`: the user's rows of every workspace they may open, for a
/// client that shows them in one list.
fn everywhere() -> String {
    format!(
        "n.user_id = $1::uuid AND $2::uuid IS NULL AND (n.workspace_id IS NULL
           OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = n.workspace_id AND {OPENABLE}))"
    )
}

/// The filter for the rows a request is about, and its `$2`: those of
/// [`everywhere`] with `?workspace=all`, else those of [`own`].
fn rows_of(
    principal: &Principal,
    query: &HashMap<String, String>,
    by_id_admin: bool,
) -> Result<(String, Option<String>), Reply> {
    match query.get("workspace").map(String::as_str) {
        None => {
            let (filter, ws) = own(principal, by_id_admin);
            Ok((filter.to_owned(), ws))
        }
        Some("all") => Ok((everywhere(), None)),
        Some(_) => Err(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "workspace must be \"all\"; a single one is chosen with X-Octipus-Workspace" }),
        )),
    }
}

/// Say of each row which workspace it is about, by id and name, when `user`
/// may open that one: its own, else that of the session, pipeline or schedule
/// it names. Which inbox a row without a workspace shows in stays the same.
async fn name_rows(db: &PgPool, user: &str, rows: &mut [Value]) -> Result<(), sqlx::Error> {
    let ids = |of: fn(&Value) -> &Value| -> Vec<String> {
        rows.iter()
            .filter_map(|n| of(n).as_str())
            .filter(|id| is_uuid(id))
            .map(str::to_ascii_lowercase)
            .collect()
    };
    let named: Vec<(String, String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT r.ref, w.id::text, w.name FROM (
           SELECT id::text AS ref, id AS workspace_id FROM workspaces WHERE id = ANY($2::text[]::uuid[])
           UNION ALL SELECT id::text, workspace_id FROM pipelines WHERE id = ANY($3::text[]::uuid[]) AND user_id = $1::uuid
           UNION ALL SELECT id::text, workspace_id FROM hooks WHERE id = ANY($4::text[]::uuid[]) AND user_id = $1::uuid
         ) r JOIN workspaces w ON w.id = r.workspace_id WHERE {OPENABLE}"
    )))
    .bind(user)
    .bind(ids(|n| &n["workspaceId"]))
    .bind(ids(|n| &n["metadata"]["pipelineId"]))
    .bind(ids(|n| &n["metadata"]["hookId"]))
    .fetch_all(db)
    .await?;
    let named: HashMap<String, (String, String)> = named
        .into_iter()
        .map(|(r, id, name)| (r, (id, name)))
        .collect();
    let sessions = ids(|n| &n["metadata"]["sessionId"]);
    let refs: Vec<&str> = sessions.iter().map(String::as_str).collect();
    let sessions = session_workspaces(db, user, &refs).await?;
    for row in rows {
        let lower = |v: &Value| v.as_str().map(str::to_ascii_lowercase);
        let meta = &row["metadata"];
        let found = match lower(&row["workspaceId"]) {
            Some(own) => named.get(&own).cloned(),
            None => lower(&meta["sessionId"])
                .and_then(|id| sessions.get(&id))
                .map(|w| (w.id.clone(), w.name.clone()))
                .or_else(|| {
                    ["pipelineId", "hookId"]
                        .into_iter()
                        .filter_map(|key| lower(&meta[key]))
                        .find_map(|id| named.get(&id).cloned())
                }),
        };
        row["workspaceName"] = Value::Null;
        if let Some((id, name)) = found {
            row["workspaceId"] = json!(id);
            row["workspaceName"] = json!(name);
        }
    }
    Ok(())
}

/// `parseInt(text, 10)`; `None` is `NaN`.
pub(crate) fn js_parse_int(text: &str) -> Option<f64> {
    octipus_models::js::parse_int(text)
}

/// `Object.fromEntries(url.searchParams)`: last value wins.
pub(crate) fn query_map(raw: Option<&str>) -> HashMap<String, String> {
    serde_urlencoded::from_str::<Vec<(String, String)>>(raw.unwrap_or_default())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn type_filter_ok(t: &str) -> bool {
    (1..=32).contains(&t.len()) && t.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
}

fn authenticated(principal: &Principal) -> Option<Reply> {
    (!principal.is_authenticated()).then(|| Reply::ok(json!({ "error": "Not authenticated" })))
}

/// `GET /api/notifications?limit&offset&unread&type&workspace=all`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    // Route schema: `type: t.Optional(t.String({ maxLength: 32 }))` (UTF-16 units).
    if q.get("type").is_some_and(|t| t.encode_utf16().count() > 32) {
        return Err(Failure::Validation("query".into()));
    }
    if let Some(reply) = authenticated(&principal) {
        return Ok(reply);
    }
    let db = state.db()?;
    let int_or = |key: &str, fallback: f64| {
        q.get(key)
            .and_then(|v| js_parse_int(v))
            .filter(|n| *n != 0.0)
            .unwrap_or(fallback)
    };
    let limit = int_or("limit", 50.0).clamp(1.0, 200.0);
    let offset = int_or("offset", 0.0).max(0.0);
    if let Some(t) = q.get("type").filter(|t| !type_filter_ok(t)) {
        return Ok(Reply::ok(
            json!({ "error": format!("Invalid type filter \"{t}\"") }),
        ));
    }
    // ponytail: Node sends a JS number as the OFFSET parameter; from 2^63 on
    // Postgres refuses it, so does Rust.
    if offset >= 9_223_372_036_854_775_807.0 {
        return Err(Failure::internal("OFFSET out of range for type bigint"));
    }
    #[allow(clippy::cast_possible_truncation)]
    let (limit, offset) = (limit as i64, offset as i64);
    let unread = q.get("unread").is_some_and(|u| u == "1" || u == "true");
    let prefix = q.get("type").map(|t| format!("{}%", t.replace('_', "\\_")));
    let user_id = principal.user.as_ref().map(|u| u.id.clone());
    let (filter, ws) = match rows_of(&principal, &q, false) {
        Ok(rows) => rows,
        Err(reply) => return Ok(reply),
    };
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notifications n
         WHERE {filter} AND (NOT $3 OR n.read = false) AND ($4::text IS NULL OR n.type LIKE $4)
         ORDER BY n.created_at DESC LIMIT $5 OFFSET $6"
    )))
    .bind(&user_id)
    .bind(&ws)
    .bind(unread)
    .bind(&prefix)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let mut notifications = rows
        .iter()
        .map(|r| serde_json::from_str::<Value>(r).map_err(|e| Failure::internal(e.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(user) = &user_id {
        name_rows(db, user, &mut notifications).await?;
    }
    let unread_count = unread_count(db, &filter, user_id.as_deref(), ws.as_deref()).await?;
    Ok(Reply::ok(
        json!({ "notifications": notifications, "unreadCount": unread_count }),
    ))
}

async fn unread_count(
    db: &PgPool,
    filter: &str,
    user: Option<&str>,
    ws: Option<&str>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM notifications n WHERE {filter} AND n.read = false"
    )))
    .bind(user)
    .bind(ws)
    .fetch_one(db)
    .await
}

/// `POST /api/notifications/{id}/read?workspace=all`: `{ success }`, false for a row the
/// caller does not own (no enumeration).
pub(crate) async fn mark_read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> Result<Reply, Failure> {
    if let Some(reply) = authenticated(&principal) {
        return Ok(reply);
    }
    // The raw segment: a uuid has no escapes the pipeline lets through.
    let id = uri
        .path()
        .strip_prefix("/api/notifications/")
        .and_then(|r| r.strip_suffix("/read"))
        .unwrap_or_default();
    if !is_uuid(id) {
        return Ok(Reply::ok(json!({ "success": false })));
    }
    let shared = matches!(principal.workspace, Some(Workspace::Shared { .. }));
    let by_id_admin = !shared && principal.is_admin();
    let (filter, ws) = match rows_of(&principal, &query_map(uri.query()), by_id_admin) {
        Ok(rows) => rows,
        Err(reply) => return Ok(reply),
    };
    let updated: Option<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE notifications n SET read = true WHERE n.id = $3::uuid AND {filter} RETURNING 1"
    )))
    .bind(principal.user.as_ref().map(|u| u.id.clone()))
    .bind(ws)
    .bind(id)
    .fetch_optional(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "success": updated.is_some() })))
}

/// `POST /api/notifications/read-all?workspace=all`.
pub(crate) async fn mark_all_read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(reply) = authenticated(&principal) {
        return Ok(reply);
    }
    let (filter, ws) = match rows_of(&principal, &query_map(raw.as_deref()), false) {
        Ok(rows) => rows,
        Err(reply) => return Ok(reply),
    };
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE notifications n SET read = true WHERE {filter} AND n.read = false"
    )))
    .bind(principal.user.as_ref().map(|u| u.id.clone()))
    .bind(ws)
    .execute(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "success": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_int_matches_javascript() {
        assert_eq!(js_parse_int("12abc"), Some(12.0));
        assert_eq!(js_parse_int("  -5"), Some(-5.0));
        assert_eq!(js_parse_int("+7"), Some(7.0));
        assert_eq!(js_parse_int("1e3"), Some(1.0));
        assert_eq!(js_parse_int("0x10"), Some(0.0));
        assert_eq!(js_parse_int(""), None);
        assert_eq!(js_parse_int("abc"), None);
        assert_eq!(js_parse_int("-"), None);
    }

    #[test]
    fn type_filter_alphabet() {
        assert!(type_filter_ok("agent"));
        assert!(type_filter_ok("pipeline_summary"));
        assert!(!type_filter_ok(""));
        assert!(!type_filter_ok("Agent"));
        assert!(!type_filter_ok("a%"));
        assert!(!type_filter_ok(&"a".repeat(33)));
    }

    #[test]
    fn query_last_value_wins_and_plus_is_space() {
        let q = query_map(Some("limit=1&limit=2&type=a+b"));
        assert_eq!(q["limit"], "2");
        assert_eq!(q["type"], "a b");
    }
}
