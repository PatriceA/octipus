//! `/api/memory` (src/api/routes/memory.ts): list, read, supersession chain
//! and soft delete of the caller's `memories` rows.
//!
//! The route reads the table directly, owner-filtered and outside shared
//! workspaces, but not workspace-scoped (it is not a space route, and the
//! workspace header changes nothing). No Node cache or queue sees these rows
//! (consistency audit: NATIVE-SAFE).
//!
//! Node answers what ends in its own database or parsing errors: a non-uuid
//! id (uuid input error, 500), a `limit` that `parseInt` makes `NaN`, and
//! the shared query hand-overs ([`shape_to_node`]).

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
// Every dynamic SQL string below interpolates only the constants of this module.
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{escapes_ok, rows};
use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// `notInSharedWorkspace(m.workspace_id)`.
const PERSONAL: &str = "(m.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = m.workspace_id AND pw.kind = 'personal'))";

/// The list projection, in the route's `select({...})` order.
const LIST_JSON: &str = r#"json_build_object(
    'id', m.id, 'factType', m.fact_type, 'agentScope', m.agent_scope, 'content', m.content,
    'confidence', m.confidence, 'supersededBy', m.superseded_by,
    'validUntil', to_char(m.valid_until AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'sourceMessageId', m.source_message_id, 'sourceQuote', m.source_quote, 'kind', m.kind,
    'status', m.status, 'expiresAt', to_char(m.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'archiveReason', m.archive_reason, 'accessCount', m.access_count,
    'lastAccessedAt', to_char(m.last_accessed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'createdAt', to_char(m.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(m.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// A whole row (`select()`), schema order. The vector's text form is JSON
/// (`[0.1,1e-05]`); `::json` keeps its digits, as Drizzle's `parseFloat` does.
const ROW_JSON: &str = r#"json_build_object(
    'id', m.id, 'userId', m.user_id, 'workspaceId', m.workspace_id, 'agentScope', m.agent_scope,
    'factType', m.fact_type, 'content', m.content, 'embedding', m.embedding::text::json,
    'embeddingVersion', m.embedding_version, 'sourceMessageId', m.source_message_id,
    'sourceQuote', m.source_quote, 'kind', m.kind, 'status', m.status,
    'expiresAt', to_char(m.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'archiveReason', m.archive_reason, 'confidence', m.confidence,
    'validUntil', to_char(m.valid_until AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'supersededBy', m.superseded_by, 'accessCount', m.access_count,
    'lastAccessedAt', to_char(m.last_accessed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'createdAt', to_char(m.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(m.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `walk back … Bounded at 64 to defend against a corrupt cycle`.
const CHAIN_DEPTH: usize = 64;

/// The query hand-overs shared by the history groups (memory, runs,
/// trajectories): an escaped path, a bad query escape and a repeated key
/// (Elysia turns it into an array) are Node's.
pub(crate) fn shape_to_node(rest: &str, query: Option<&str>) -> bool {
    if rest.contains('%') {
        return true;
    }
    let Some(q) = query else { return false };
    if !escapes_ok(q) {
        return true;
    }
    let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
    let mut seen = HashSet::new();
    pairs.iter().any(|(k, _)| !seen.insert(k.as_str()))
}

/// `parseInt(query.limit ?? '100', 10)`; `None` is `NaN`.
fn raw_limit(q: &std::collections::HashMap<String, String>) -> Option<f64> {
    js_parse_int(q.get("limit").map_or("100", String::as_str))
}

/// Whether Node answers this request (see the module comment).
pub(crate) fn to_node(rest: &str, query: Option<&str>) -> bool {
    if shape_to_node(rest, query) {
        return true;
    }
    match rest.trim_start_matches('/').split('/').next() {
        Some("") => raw_limit(&query_map(query)).is_none(),
        Some(id) => !is_uuid(id),
        None => false,
    }
}

fn user_id(principal: &Principal) -> Option<&str> {
    principal.user.as_ref().map(|u| u.id.as_str())
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

fn not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Memory not found" }),
    )
}

/// `GET /api/memory?includeHistory&factType&limit`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let q = query_map(raw.as_deref());
    let include_history = q.get("includeHistory").is_some_and(|v| v == "true");
    let fact_type = q.get("factType").filter(|f| !f.is_empty());
    // `NaN` limits are Node's (`to_node`).
    let limit = raw_limit(&q)
        .ok_or_else(|| Failure::internal("memory limit is NaN"))?
        .clamp(1.0, 500.0);
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {LIST_JSON} FROM memories m
         WHERE m.user_id = $1::uuid AND ($2 OR m.superseded_by IS NULL)
           AND ($3::text IS NULL OR m.fact_type = $3) AND {PERSONAL}
         ORDER BY m.updated_at DESC LIMIT $4"
    )))
    .bind(user)
    .bind(include_history)
    .bind(fact_type)
    .bind(limit)
    .fetch_all(db)
    .await?;
    let memories = rows(&texts)?;
    Ok(Reply::ok(json!({
        "memories": memories,
        "total": memories.len(),
        "includeHistory": include_history,
    })))
}

async fn row(db: &PgPool, user: &str, id: &str) -> Result<Option<Value>, Failure> {
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM memories m WHERE m.id = $1::uuid AND m.user_id = $2::uuid AND {PERSONAL} LIMIT 1"
    )))
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `GET /api/memory/{id}`.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    Ok(match row(state.db()?, user, &id).await? {
        Some(r) => Reply::ok(r),
        None => not_found(),
    })
}

/// `DELETE /api/memory/{id}`: soft delete (`valid_until = now`).
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    // Node stamps both columns with a JavaScript `Date` (millisecond precision).
    let found: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE memories m SET valid_until = date_trunc('milliseconds', clock_timestamp()),
                               updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE m.id = $1::uuid AND m.user_id = $2::uuid AND {PERSONAL} RETURNING m.id::text"
    )))
    .bind(&id)
    .bind(user)
    .fetch_optional(state.db()?)
    .await?;
    if found.is_none() {
        return Ok(not_found());
    }
    tracing::info!(memory_id = %id, user_id = %user, "memory soft-deleted via API");
    Ok(Reply::ok(json!({ "deleted": true, "id": id })))
}

/// `GET /api/memory/{id}/chain`: the row, then each row superseded by the
/// previous one, newest first.
pub(crate) async fn chain(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let mut out = Vec::new();
    let mut current = Some(id);
    while let Some(cur) = current.take() {
        if out.len() >= CHAIN_DEPTH {
            break;
        }
        let Some(r) = row(db, user, &cur).await? else {
            break;
        };
        out.push(r);
        current = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT m.id::text FROM memories m
             WHERE m.superseded_by = $1::uuid AND m.user_id = $2::uuid AND {PERSONAL} LIMIT 1"
        )))
        .bind(&cur)
        .bind(user)
        .fetch_optional(db)
        .await?;
    }
    Ok(Reply::ok(json!({ "chain": out })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_overs() {
        // Non-uuid ids and NaN limits end in Node's own errors.
        assert!(to_node("/nope", None));
        assert!(to_node("/nope/chain", None));
        assert!(to_node("", Some("limit=abc")));
        assert!(to_node("", Some("limit=")));
        assert!(to_node("", Some("limit=1&limit=2")));
        assert!(to_node("", Some("factType=%zz")));
        assert!(!to_node("", None));
        assert!(!to_node("", Some("limit=-5&factType=x")));
        assert!(!to_node(
            "/3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b03/chain",
            None
        ));
        assert!(!to_node("/3B3B3B3B-3B3B-4B3B-8B3B-3B3B3B3B3B03", None));
    }

    #[test]
    fn limit_follows_parse_int_and_clamps() {
        let l = |v: Option<&str>| {
            let mut q = std::collections::HashMap::new();
            if let Some(v) = v {
                q.insert("limit".to_owned(), v.to_owned());
            }
            raw_limit(&q).map(|n| n.clamp(1.0, 500.0))
        };
        assert_eq!(l(None), Some(100.0));
        assert_eq!(l(Some("0")), Some(1.0));
        assert_eq!(l(Some("-5")), Some(1.0));
        assert_eq!(l(Some("2.9")), Some(2.0));
        assert_eq!(l(Some("9999")), Some(500.0));
        assert_eq!(l(Some("abc")), None);
    }
}
