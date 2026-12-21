//! Hook execution history over the scheduler's persisted execution rows.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::routing::{MethodRouter, get};
use octipus_models::js;
use serde_json::json;
use sqlx::AssertSqlSafe;

use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::routes::{notes::rows, notifications::query_map};
use crate::{AppState, NativeRoute};

use super::{SCOPE, hook_execution_history};

async fn one_hook(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = p.user else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let workspace = match p.workspace.as_ref() {
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        Some(Workspace::Shared { .. }) => {
            return Err(Failure::internal(
                "Personal repositories reached with a space principal; use contentRepos(principal)",
            ));
        }
        None => None,
    };
    if !is_uuid(&id) {
        return Ok(Reply::ok(json!({ "error": "Hook not found" })));
    }
    let db = state.db()?;
    let found: bool = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM hooks h WHERE h.id = $4::uuid AND {SCOPE})"
    )))
    .bind(user.id)
    .bind(workspace)
    .bind(user.is_admin)
    .bind(&id)
    .fetch_one(db)
    .await?;
    if !found {
        return Ok(Reply::ok(json!({ "error": "Hook not found" })));
    }
    hook_execution_history(db, &id, raw.as_deref(), 50.0).await
}

// Match either parent, including rows written before denormalized user_id
// was backfilled. A hook belonging to a different owner never matches by id.
const OWN_PARENT: &str = "(h.user_id = $1::uuid OR EXISTS (
    SELECT 1 FROM recurring_tasks t WHERE t.id = e.recurring_task_id AND t.user_id = $1::uuid
))";

async fn all(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = p.user else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let db = state.db()?;
    let has_parents: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE user_id = $1::uuid)
             OR EXISTS (SELECT 1 FROM recurring_tasks WHERE user_id = $1::uuid)",
    )
    .bind(&user.id)
    .fetch_one(db)
    .await?;
    if !has_parents {
        return Ok(Reply::ok(json!({ "executions": [], "total": 0 })));
    }
    let query = query_map(raw.as_deref());
    let number = |name, default| {
        query
            .get(name)
            .filter(|s| !s.is_empty())
            .map_or(default, |s| js::parse_int(s).unwrap_or(f64::NAN))
    };
    let limit = number("limit", 50.0);
    let offset = number("offset", 0.0);
    let limit = (limit >= 0.0).then(|| bound(limit)).transpose()?;
    let offset = if offset.is_nan() { 0 } else { bound(offset)? };
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', e.id, 'hookId', e.hook_id,
            'recurringTaskId', e.recurring_task_id, 'source', e.source, 'status', e.status,
            'triggerType', e.trigger_type, 'actionType', e.action_type, 'result', e.result,
            'error', e.error, 'durationMs', e.duration_ms, 'triggerContext', e.trigger_context,
            'createdAt', to_char(e.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
            'hookName', h.name)::text
         FROM hook_executions e LEFT JOIN hooks h ON h.id = e.hook_id
         WHERE {OWN_PARENT} ORDER BY e.created_at DESC LIMIT $2 OFFSET $3"
    )))
    .bind(&user.id)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let total: i32 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*)::int
         FROM hook_executions e LEFT JOIN hooks h ON h.id = e.hook_id WHERE {OWN_PARENT}"
    )))
    .bind(&user.id)
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(
        json!({ "executions": rows(&texts)?, "total": total }),
    ))
}

fn bound(value: f64) -> Result<i64, Failure> {
    #[allow(clippy::cast_possible_truncation)]
    (value.abs() < 9.2e18)
        .then_some(value as i64)
        .ok_or_else(|| Failure::internal("bigint out of range"))
}

pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |path| NativeRoute {
        method: "GET",
        path,
        group: Some("hooks"),
    };
    vec![
        (route("/api/hooks/{id}/executions"), get(one_hook)),
        (route("/api/hooks/executions/all"), get(all)),
    ]
}
