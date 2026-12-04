//! `/api/trajectories` (src/api/routes/trajectories.ts) over
//! `ScopedTrajectoryRepo` (src/db/repositories/scoped.ts): a member's own
//! trajectory runs, every owner's for an admin, never a shared workspace's.
//! Reads only, no Node cache (consistency audit: NATIVE-SAFE).
//!
//! Node answers the requests whose answer is its own database error or date
//! parsing: an `outcome` that is not a `trajectory_outcome` label, a negative
//! `limit`, any `from`/`to` (JavaScript `Date` parsing), and the shared query
//! hand-overs.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use serde_json::json;
// Every dynamic SQL string below interpolates only the constants of this module.
use sqlx::AssertSqlSafe;

use super::memory::shape_to_node;
use super::notes::rows;
use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// One `trajectory_runs` row as Drizzle returns it (schema order).
const ROW_JSON: &str = r#"json_build_object(
    'id', t.id, 'userId', t.user_id, 'workspaceId', t.workspace_id, 'rootSessionId', t.root_session_id,
    'outcome', t.outcome,
    'startedAt', to_char(t.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'endedAt', to_char(t.ended_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'totalTokens', t.total_tokens, 'jsonlPath', t.jsonl_path, 'jsonlLine', t.jsonl_line,
    'createdAt', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// Owner (`$1`, NULL for an admin) and `workspaceFilter` (`$2`, the
/// principal's personal workspace or NULL).
const SCOPE: &str = "($1::uuid IS NULL OR t.user_id = $1::uuid)
    AND ($2::uuid IS NULL OR t.workspace_id = $2::uuid OR t.workspace_id IS NULL)
    AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))";

const OUTCOMES: [&str; 4] = ["success", "failure", "partial", "cancelled"];

/// `query.limit ? Math.min(parseInt(query.limit, 10) || 100, 1000) : 100`.
fn limit(raw: Option<&String>) -> f64 {
    raw.filter(|v| !v.is_empty()).map_or(100.0, |v| {
        js_parse_int(v)
            .filter(|n| *n != 0.0)
            .unwrap_or(100.0)
            .min(1000.0)
    })
}

/// Whether Node answers this request (see the module comment).
pub(crate) fn to_node(rest: &str, query: Option<&str>) -> bool {
    if shape_to_node(rest, query) {
        return true;
    }
    let q = query_map(query);
    let set = |k: &str| q.get(k).is_some_and(|v| !v.is_empty());
    set("from")
        || set("to")
        || q.get("outcome")
            .is_some_and(|o| !o.is_empty() && !OUTCOMES.contains(&o.as_str()))
        || limit(q.get("limit")) < 0.0
}

/// `requireAuth`, then the owner and workspace binds; `Err` is the reply.
fn scope(principal: &Principal) -> Result<(Option<&str>, Option<&str>), Reply> {
    let Some(user) = principal.user.as_ref() else {
        return Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    let ws = match &principal.workspace {
        // Not a space route, so never reached; Node's personal door throws.
        Some(Workspace::Shared { .. }) => {
            return Err(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Personal repositories reached with a space principal; use contentRepos(principal)" }),
            ));
        }
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        None => None,
    };
    Ok(((!user.is_admin).then_some(user.id.as_str()), ws))
}

/// `GET /api/trajectories?outcome&limit&from&to`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let (owner, ws) = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let q = query_map(raw.as_deref());
    let outcome = q.get("outcome").filter(|o| !o.is_empty());
    // Negative limits are Node's (`to_node`); the cast is exact for 1..=1000.
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit(q.get("limit")) as i64;
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM trajectory_runs t
         WHERE {SCOPE} AND ($3::trajectory_outcome IS NULL OR t.outcome = $3::trajectory_outcome)
         ORDER BY t.started_at DESC LIMIT $4"
    )))
    .bind(owner)
    .bind(ws)
    .bind(outcome)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "trajectories": rows(&texts)? })))
}

/// `GET /api/trajectories/{id}`.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (owner, ws) = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let text: Option<String> = if is_uuid(&id) {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM trajectory_runs t WHERE t.id = $3::uuid AND {SCOPE} LIMIT 1"
        )))
        .bind(owner)
        .bind(ws)
        .bind(&id)
        .fetch_optional(state.db()?)
        .await?
    } else {
        None
    };
    Ok(match rows(&text.into_iter().collect::<Vec<_>>())?.pop() {
        Some(row) => Reply::ok(row),
        None => Reply::status(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_and_hand_overs() {
        let l = |v: &str| limit(Some(&v.to_owned()));
        assert!((limit(None) - 100.0).abs() < f64::EPSILON);
        for (raw, want) in [
            ("", 100.0),
            ("0", 100.0),
            ("abc", 100.0),
            ("2.9", 2.0),
            ("5000", 1000.0),
            ("-1", -1.0),
        ] {
            assert!((l(raw) - want).abs() < f64::EPSILON, "{raw}");
        }
        assert!(to_node("", Some("limit=-1")));
        assert!(to_node("", Some("outcome=bogus")));
        assert!(to_node("", Some("from=2099-03-02")));
        assert!(to_node("", Some("to=x")));
        assert!(to_node("", Some("limit=1&limit=2")));
        assert!(!to_node("", Some("outcome=&from=&limit=abc")));
        assert!(!to_node("/nope", None));
    }
}
