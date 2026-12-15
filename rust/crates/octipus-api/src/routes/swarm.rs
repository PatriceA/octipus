//! `/api/swarm/nodes*`, dark (3j-3b-5): src/api/routes/swarm.ts over the
//! `swarm_nodes` table.
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `swarm`. A cancel stops
//! the tree the way `AgentManager.stop` treats an id that is not in memory
//! (the zombie row is marked `stopped`): before the cutover (c9764a53) the
//! live agents are Node's, and this process holds none.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notifications::query_map;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// `toISOString` of a timestamptz column.
fn ts(col: &str) -> String {
    format!("to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')")
}

/// `serializeNodeListItem` (with `result`, as Node's list keeps it).
fn node_json() -> String {
    format!(
        "json_build_object('id', n.id, 'rootSessionId', n.root_session_id, 'parentNodeId', n.parent_node_id,
          'depth', n.depth, 'kind', n.kind, 'role', n.role, 'expertId', n.expert_id, 'topicPath', n.topic_path,
          'subtopic', n.subtopic, 'model', n.model, 'status', n.status, 'tokenCap', n.token_cap,
          'tokensUsed', n.tokens_used, 'wallClockCapMs', n.wall_clock_cap_ms, 'fanOutCap', n.fan_out_cap,
          'fanOutUsed', n.fan_out_used, 'cacheHits', n.cache_hits, 'briefHash', n.brief_hash,
          'taskBriefPreview', n.task_brief_preview, 'result', n.result, 'createdAt', {},
          'completedAt', {}, 'error', n.error)::text",
        ts("n.created_at"),
        ts("n.completed_at")
    )
}

fn not_authenticated() -> Reply {
    Reply::ok(json!({ "error": "Not authenticated" }))
}

fn not_authorized() -> Reply {
    Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Not authorized" }))
}

/// `canAccessRootSession`: the caller's own personal chat (the scoped
/// session repo), or, for an admin, any user's personal chat outside a
/// shared workspace. Any failure reads as "no access", as in Node.
async fn can_access_root_session(db: &PgPool, p: &Principal, root: &str) -> bool {
    let Some(user) = p.user.as_ref() else {
        return false;
    };
    if !is_uuid(root) {
        return false;
    }
    // `personalScope` throws for a space principal; Node's catch answers false.
    let ws = match &p.workspace {
        Some(Workspace::Shared { .. }) => return false,
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        None => None,
    };
    // `scope.own(sessions, { byId: true })`: an admin's by-id read skips the owner.
    let owner = (!user.is_admin).then_some(user.id.as_str());
    let own: Result<Option<i32>, _> = sqlx::query_scalar(
        "SELECT 1 FROM sessions s WHERE s.id = $1::uuid AND s.kind = 'chat'
           AND ($2::text IS NULL OR s.user_id = $2::uuid)
           AND ($3::uuid IS NULL OR s.workspace_id = $3::uuid OR s.workspace_id IS NULL)
           AND (s.workspace_id IS NULL OR EXISTS
             (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
         LIMIT 1",
    )
    .bind(root)
    .bind(owner)
    .bind(ws)
    .fetch_optional(db)
    .await;
    match own {
        Ok(Some(_)) => return true,
        Ok(None) => {}
        Err(err) => {
            tracing::error!(%err, root, "Failed to check session ownership for swarm node");
            return false;
        }
    }
    if !user.is_admin {
        return false;
    }
    // i2: admin bypass, by id — refused for rooms and space sessions.
    let row: Result<Option<bool>, _> = sqlx::query_scalar(
        "SELECT s.kind = 'chat' AND NOT EXISTS
           (SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id AND w.kind = 'shared')
         FROM sessions s WHERE s.id = $1::uuid LIMIT 1",
    )
    .bind(root)
    .fetch_optional(db)
    .await;
    match row {
        Ok(found) => found == Some(true),
        Err(err) => {
            tracing::error!(%err, root, "Failed to check session ownership for swarm node");
            false
        }
    }
}

/// `(node json, root session id)` of one node.
async fn find(db: &PgPool, id: &str) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {}, n.root_session_id::text FROM swarm_nodes n WHERE n.id = $1 LIMIT 1",
        node_json()
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

fn parse(text: &str) -> Result<Value, Failure> {
    serde_json::from_str(text).map_err(|e| Failure::internal(e.to_string()))
}

/// `GET /api/swarm/nodes?rootSessionId`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    // `query: t.Object({ rootSessionId: t.String() })`.
    let Some(root) = q.get("rootSessionId") else {
        return Err(Failure::Validation("query".into()));
    };
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    if root.is_empty() {
        return Ok(Reply::ok(json!({ "error": "rootSessionId is required" })));
    }
    let db = state.db()?;
    if !can_access_root_session(db, &p, root).await {
        return Ok(not_authorized());
    }
    let rows: Result<Vec<String>, _> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM swarm_nodes n WHERE n.root_session_id = $1::uuid
         ORDER BY n.created_at DESC LIMIT 500",
        node_json()
    )))
    .bind(root)
    .fetch_all(db)
    .await;
    match rows {
        Ok(rows) => {
            let nodes = rows
                .iter()
                .map(|r| parse(r))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Reply::ok(json!({ "nodes": nodes })))
        }
        Err(err) => {
            tracing::error!(%err, root, "Failed to list swarm nodes");
            Ok(Reply::ok(json!({ "error": "Failed to list swarm nodes" })))
        }
    }
}

/// `GET /api/swarm/nodes/{id}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    let db = state.db()?;
    match find(db, &id).await {
        Ok(None) => Ok(Reply::ok(json!({ "error": "Swarm node not found" }))),
        Ok(Some((node, root))) => {
            if !can_access_root_session(db, &p, &root).await {
                return Ok(not_authorized());
            }
            Ok(Reply::ok(json!({ "node": parse(&node)? })))
        }
        Err(err) => {
            tracing::error!(%err, id, "Failed to fetch swarm node");
            Ok(Reply::ok(json!({ "error": "Failed to fetch swarm node" })))
        }
    }
}

/// `findDescendants`: breadth-first over `parent_node_id`, each id once.
async fn descendants(db: &PgPool, id: &str) -> Result<Vec<String>, sqlx::Error> {
    let mut out: Vec<String> = vec![];
    let mut queue = std::collections::VecDeque::from([id.to_owned()]);
    let mut seen = std::collections::HashSet::from([id.to_owned()]);
    while let Some(parent) = queue.pop_front() {
        let children: Vec<String> =
            sqlx::query_scalar("SELECT id FROM swarm_nodes WHERE parent_node_id = $1")
                .bind(&parent)
                .fetch_all(db)
                .await?;
        for child in children {
            if seen.insert(child.clone()) {
                out.push(child.clone());
                queue.push_back(child);
            }
        }
    }
    Ok(out)
}

/// `POST /api/swarm/nodes/{id}/cancel`: the node and its descendants.
pub(crate) async fn cancel(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let db = state.db()?;
    let failed = || Ok(Reply::ok(json!({ "error": "Failed to cancel swarm node" })));
    let root = match find(db, &id).await {
        Ok(None) => return Ok(Reply::ok(json!({ "error": "Swarm node not found" }))),
        Ok(Some((_, root))) => root,
        Err(err) => {
            tracing::error!(%err, id, "Failed to cancel swarm node");
            return failed();
        }
    };
    if !can_access_root_session(db, &p, &root).await {
        return Ok(not_authorized());
    }
    let desc = match descendants(db, &id).await {
        Ok(d) => d,
        Err(err) => {
            tracing::error!(%err, id, "Failed to cancel swarm node");
            return failed();
        }
    };
    let targets: Vec<&String> = std::iter::once(&id).chain(&desc).collect();
    // `AgentManager.stop(id)` of an id not in memory: the zombie agent row
    // is marked stopped, and `stop` answers true.
    // ponytail: no live agent or permission wait lives in this process
    // before the cutover; c9764a53 routes this through the Rust AgentManager.
    for t in &targets {
        if let Err(err) = sqlx::query(
            "UPDATE agents SET status = 'stopped', error = $2, completed_at = now() WHERE id = $1",
        )
        .bind(t.as_str())
        .bind(octipus_agent::persistence::ZOMBIE_STOP_ERROR)
        .execute(db)
        .await
        {
            tracing::error!(%err, id = t.as_str(), "Failed to update zombie agent status");
        }
    }
    for t in &targets {
        if let Err(err) = sqlx::query(
            "UPDATE swarm_nodes SET status = 'cancelled', error = 'cancelled_by_user', completed_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(t.as_str())
        .execute(db)
        .await
        {
            tracing::warn!(%err, id = t.as_str(), "Failed to persist cancel status for swarm node");
        }
    }
    tracing::info!(
        node_id = id,
        root_session_id = root,
        descendants = desc.len(),
        actor = user.id,
        "Swarm node cancelled via admin API"
    );
    Ok(Reply::ok(json!({
        "cancelled": true,
        "nodeId": id,
        "descendantIds": desc,
        "stoppedLive": targets.len(),
    })))
}
