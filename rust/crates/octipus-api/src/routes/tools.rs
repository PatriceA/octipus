//! `POST /api/tools/filesystem/tools/:toolName/execute` (src/api/routes/tools.ts):
//! a filesystem function run directly over the API, through the tool
//! middleware of [`octipus_tools::middleware::dispatch`]. Every other tool id
//! and every other `/api/tools` route stays with Node.
//!
//! Requests Node answers instead (decided before the pipeline): an
//! `Idempotency-Key` (the replay store is Node's), a body that is not plain
//! JSON, a percent escape in the path, and any install with execution
//! environments configured (they change the workspace root, the approval
//! route and the handlers; not ported).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_tools::middleware::{Caller, DispatchError, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::{Filesystem, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, Value, json};

use super::notes::body_object;
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};

const EXECUTE: &str = "/filesystem/tools/";

/// Whether `rest` (after `/api/tools`) is the native execute route.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    method == Method::POST
        && rest
            .strip_prefix(EXECUTE)
            .and_then(|r| r.strip_suffix("/execute"))
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Whether Node answers this `/api/tools…` request.
pub(crate) async fn to_node(
    native: &Native,
    method: &Method,
    rest: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if !reads_body(method, rest) {
        return false;
    }
    let keyed = ["idempotency-key", "x-idempotency-key"].iter().any(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty())
    });
    if keyed || rest.contains('%') || json_body(headers, body).is_none() {
        return true;
    }
    native.settings().current().await.is_none_or(|s| {
        s.service
            .get("security.executionEnvironments")
            .is_some_and(|e| e.as_array().is_none_or(|a| !a.is_empty()))
    })
}

/// `workspace.*` of the runtime config.
fn workspace_config(service: &std::collections::HashMap<String, Value>) -> WorkspaceConfig {
    let s = |k: &str| {
        service
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    WorkspaceConfig {
        root_path: s("workspace.rootPath"),
        additional_paths: service
            .get("workspace.additionalPaths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        session_folders: service.get("workspace.sessionFolders") != Some(&Value::Bool(false)),
    }
}

/// `Date.now().toString(36)`.
fn now_base36() -> String {
    let mut n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut out = Vec::new();
    loop {
        let d = u32::try_from(n % 36).unwrap_or(0);
        out.push(char::from_digit(d, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.iter().rev().collect()
}

/// `POST /api/tools/filesystem/tools/:toolName/execute`.
pub(crate) async fn execute(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let args: Map<String, Value> = match body.get("args") {
        None => Map::new(),
        Some(Value::Object(a)) => a.clone(),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let Some(user) = &principal.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    // `filesystem` is one of the general agent's own tools: anyone may run it.
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let config = workspace_config(&settings.service);
    let group: Arc<dyn ToolGroup> = Arc::new(Filesystem::new(config));
    if !group.handlers().iter().any(|h| h.name == name) {
        return Ok(Reply::ok(
            json!({ "error": format!("Tool 'filesystem__{name}' not found") }),
        ));
    }
    let workspace_id = match &principal.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.clone()),
        None => None,
    };
    // `workspaceSegment`: the personal workspace's stored `files_dir`.
    let segment = match &principal.workspace {
        Some(Workspace::Personal { id }) => {
            sqlx::query_scalar::<_, String>(
                "SELECT files_dir FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid",
            )
            .bind(id)
            .bind(&user.id)
            .fetch_optional(&native.db)
            .await?
        }
        _ => None,
    };
    let mut metadata = Map::new();
    metadata.insert("source".into(), Value::from("mcp-bridge"));
    metadata.insert("isSystemUser".into(), Value::Bool(user.id == "system"));
    let caller = Caller {
        agent_id: format!("api-{}", now_base36()),
        user_id: user.id.clone(),
        session_id: String::new(),
        workspace_id,
        role: "general".into(),
        root: false,
        attended: Some(false),
        trigger: "user".into(),
        metadata,
    };
    let ctx = ToolContext {
        agent_id: caller.agent_id.clone(),
        user_id: user.id.clone(),
        session_id: String::new(),
        topic: Some("api".into()),
        role: "general".into(),
        project_path: None,
        workspace_segment: segment,
    };
    let rules = Rules::from_setting(Some(&settings.permission_rules));
    match dispatch(&native.db, &rules, &group, &name, &args, &caller, &ctx).await {
        Ok(result) => Ok(Reply::ok(json!({ "result": result }))),
        Err(err) => {
            let (status, code) = match err {
                DispatchError::ApprovalBlocked(_) => (StatusCode::CONFLICT, "approval_required"),
                _ => (StatusCode::BAD_REQUEST, "tool_execution_failed"),
            };
            Ok(Reply::status(
                status,
                json!({ "error": format!("Tool execution failed: {}", err.message()), "code": code }),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_filesystem_execute_route_reads_its_body() {
        assert!(reads_body(
            &Method::POST,
            "/filesystem/tools/read_file/execute"
        ));
        for rest in [
            "/nonexistent/tools/x/execute",
            "/filesystem/tools//execute",
            "/filesystem/tools/a/b/execute",
            "/filesystem",
        ] {
            assert!(!reads_body(&Method::POST, rest), "{rest}");
        }
        assert!(!reads_body(
            &Method::GET,
            "/filesystem/tools/read_file/execute"
        ));
        let t = now_base36();
        assert!(
            t.len() >= 8
                && t.chars()
                    .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        );
    }
}
