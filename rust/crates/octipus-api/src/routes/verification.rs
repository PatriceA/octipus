//! `GET /api/verification/{sessionId}` (src/api/routes/verification.ts): the
//! completion checks recorded for a session (`verification_evidence`, newest
//! first, at most 100) and whether it counts as verified (at least one check,
//! none failed: `computeSessionVerified`).
//!
//! Ownership is the scoped session lookup shared with the runs group
//! ([`owns_run`]). Reads only, no Node cache (consistency audit:
//! NATIVE-SAFE). A session id that is not a canonical uuid goes to Node
//! (`to_node`): Postgres answers it with an error text Node passes through.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use serde_json::json;

use super::notes::rows;
use super::runs::{owns_run, session_not_found, unauthenticated};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// One `verification_evidence` row as Drizzle returns it (schema order).
const LIST_SQL: &str = r#"SELECT json_build_object(
    'id', e.id, 'sessionId', e.session_id, 'pipelineId', e.pipeline_id, 'stage', e.stage,
    'nodeId', e.node_id, 'kind', e.kind, 'passed', e.passed, 'confidence', e.confidence,
    'detail', e.detail,
    'createdAt', to_char(e.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
  FROM verification_evidence e WHERE e.session_id = $1::uuid ORDER BY e.created_at DESC LIMIT 100"#;

/// Whether Node answers this request: an escaped path or a session id that is
/// not a canonical uuid.
pub(crate) fn to_node(rest: &str) -> bool {
    let id = rest.strip_prefix('/').unwrap_or(rest);
    rest.contains('%') || !is_uuid(id)
}

/// `GET /api/verification/{sessionId}`: `{ sessionId, verified, evidence }`.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(session_id): Path<String>,
) -> Result<Reply, Failure> {
    if !principal.is_authenticated() {
        return Ok(unauthenticated());
    }
    let db = state.db()?;
    match owns_run(db, &principal, &session_id).await? {
        Err(reply) => return Ok(reply),
        Ok(false) => return Ok(session_not_found()),
        Ok(true) => {}
    }
    let texts: Vec<String> = sqlx::query_scalar(LIST_SQL)
        .bind(&session_id)
        .fetch_all(db)
        .await?;
    // `isSessionVerified` reads every row, not only the newest 100.
    let (count, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT passed) FROM verification_evidence WHERE session_id = $1::uuid",
    )
    .bind(&session_id)
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(json!({
        "sessionId": session_id,
        "verified": count > 0 && failed == 0,
        "evidence": rows(&texts)?,
    })))
}

#[cfg(test)]
mod tests {
    use super::to_node;

    #[test]
    fn only_canonical_uuids_stay_native() {
        assert!(!to_node("/6e6e6e6e-6e6e-4e6e-8e6e-6e6e6e6e6e6e"));
        assert!(to_node("/x"));
        assert!(to_node("/6e6e6e6e6e6e4e6e8e6e6e6e6e6e6e6e"));
        assert!(to_node("/6e6e6e6e-6e6e-4e6e-8e6e-6e6e6e6e6e6e/extra"));
        assert!(to_node("/%36e6e6e6e-6e6e-4e6e-8e6e-6e6e6e6e6e6e"));
    }
}
