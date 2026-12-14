//! `routeApprovalFor`'s space branch (src/security/approval-route.ts),
//! for a caller that carries a space scope ([`SpaceScope`], Node's
//! `context.space`): the requester's membership, the space's archive state
//! and the room's door are read again at every decision, then the role cap,
//! the `listen` rule, the personal-only and agent-configuration refusals,
//! the federated audiences (read now, a remote member may have joined) and
//! the I6 rules (a room reading private data, a write after private data)
//! turn the level before the pure route decides.

use serde_json::{Map, Value};
use sqlx::PgPool;

use octipus_agent::swarm::{
    SpaceToolCall, commenter_may_run, is_read_call, personal_only_reason, personal_source_read,
};

use crate::flow_guard;
use crate::middleware::{ApprovalCall, Caller, DispatchError, Route, Routed};
use crate::permissions::Level;
use crate::workspace_fs::is_real_user_id;

/// Node's `context.space` as the approval route reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceScope {
    pub workspace_id: String,
    /// `federationHosts()`: members of other installs may act here.
    pub hosts: bool,
    /// `audienceFederated`: members of other installs read the run.
    pub audience_federated: bool,
}

fn deny(reason: String) -> Routed {
    Routed {
        route: Route::Deny,
        level: Level::Deny,
        reason: Some(reason),
        source: Some("space-role".into()),
    }
}

/// Directory names and files that configure a coding agent run in their
/// directory (`isAgentConfigPath`).
const AGENT_CONFIG_DIRS: &[&str] = &[".claude", ".codex", ".gemini", ".agents", ".vibe", ".muse"];
const AGENT_CONFIG_FILES: &[&str] = &[".mcp.json"];
/// Argument names that carry a path a call writes to.
const PATH_ARGS: &[&str] = &[
    "path",
    "file_path",
    "notebook_path",
    "destination",
    "source",
    "target",
];

/// `isAgentConfigPath`.
#[must_use]
pub fn is_agent_config_path(path: &str) -> bool {
    let segments: Vec<String> = path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_lowercase)
        .collect();
    segments
        .iter()
        .any(|s| AGENT_CONFIG_DIRS.contains(&s.as_str()))
        || segments
            .last()
            .is_some_and(|s| AGENT_CONFIG_FILES.contains(&s.as_str()))
}

/// `agentConfigWriteReason`.
#[must_use]
pub fn agent_config_write_reason(
    call: &SpaceToolCall<'_>,
    args: Option<&Map<String, Value>>,
) -> Option<String> {
    if is_read_call(call) {
        return None;
    }
    let args = args?;
    PATH_ARGS
        .iter()
        .filter_map(|k| args.get(*k).and_then(Value::as_str))
        .find(|p| is_agent_config_path(p))
        .map(|p| {
            format!(
                "{p} is a coding agent's configuration and cannot be written in a shared space, where it would act in other members' runs"
            )
        })
}

/// `can(role, 'run_agent')`, `can(role, 'run_agent_write')`; an unknown
/// role is an error, as Node's `can` throws.
fn grants(role: &str) -> Result<(bool, bool), DispatchError> {
    match role {
        "owner" | "editor" => Ok((true, true)),
        "commenter" | "guest" => Ok((true, false)),
        "viewer" => Ok((false, false)),
        _ => Err(DispatchError::Failed(format!("Unknown space role: {role}"))),
    }
}

fn failed(e: &sqlx::Error) -> DispatchError {
    DispatchError::Failed(e.to_string())
}

/// `getMembership` (the role only) of `user` in `workspace`.
async fn membership(
    db: &PgPool,
    hosts: bool,
    user: &str,
    workspace: &str,
) -> Result<Option<String>, sqlx::Error> {
    if !is_real_user_id(user) || !is_real_user_id(workspace) {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT m.role FROM workspace_members m
           JOIN workspaces w ON w.id = m.workspace_id
           JOIN users u ON u.id = m.user_id
           LEFT JOIN federation_instances f ON f.instance_id = u.remote_instance_id
          WHERE m.workspace_id = $2::uuid AND m.user_id = $1::uuid AND w.kind = 'shared'
            AND u.is_active AND (u.kind = 'local' OR ($3 AND u.kind = 'remote' AND f.status = 'active'))
          LIMIT 1",
    )
    .bind(user)
    .bind(workspace)
    .bind(hosts)
    .fetch_optional(db)
    .await
}

/// `loadRoom(sessionId)` then `accessToRoom(user, room)`: `None` when the
/// session is no room, else whether the user may still enter it.
async fn room_door(
    db: &PgPool,
    hosts: bool,
    user: &str,
    session: &str,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    if !is_real_user_id(session) {
        return Ok(None);
    }
    let room: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id::text, workspace_id::text, room_visibility FROM sessions WHERE id = $1::uuid AND kind = 'room' LIMIT 1",
    )
    .bind(session)
    .fetch_optional(db)
    .await?;
    let Some((id, workspace, visibility)) = room else {
        return Ok(None);
    };
    let Some(workspace) = workspace else {
        return Ok(Some((id, false)));
    };
    let Some(role) = membership(db, hosts, user, &workspace).await? else {
        return Ok(Some((id, false)));
    };
    let inside: bool = if role == "guest" {
        // A guest enters only the rooms its scope names (a malformed scope is empty).
        sqlx::query_scalar(
            "SELECT coalesce(jsonb_typeof(scope->'rooms') = 'array' AND scope->'rooms' ? $3, false)
               FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
        )
        .bind(&workspace)
        .bind(user)
        .bind(&id)
        .fetch_optional(db)
        .await?
        .unwrap_or(false)
    } else if visibility.as_deref() == Some("private") {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM room_members WHERE session_id = $1::uuid AND user_id = $2::uuid)",
        )
        .bind(&id)
        .bind(user)
        .fetch_one(db)
        .await?
    } else {
        true
    };
    Ok(Some((id, inside)))
}

/// `roomHasRemoteMember` (uncached: read at every decision).
async fn room_has_remote_member(
    db: &PgPool,
    room: &str,
    workspace: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM workspace_members m
           JOIN users u ON u.id = m.user_id AND u.kind = 'remote'
           JOIN sessions s ON s.id = $1::uuid AND s.kind = 'room'
           WHERE m.workspace_id = $2::uuid
             AND CASE WHEN m.role = 'guest' THEN coalesce(m.scope->'rooms', '[]'::jsonb) ? $1::text
                      WHEN s.room_visibility = 'private' THEN EXISTS (SELECT 1 FROM room_members rm WHERE rm.session_id = s.id AND rm.user_id = m.user_id)
                      ELSE true END)",
    )
    .bind(room)
    .bind(workspace)
    .fetch_one(db)
    .await
}

/// `spaceHasRemoteMember` (uncached).
async fn space_has_remote_member(db: &PgPool, workspace: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM workspace_members m JOIN users u ON u.id = m.user_id AND u.kind = 'remote'
                         WHERE m.workspace_id = $1::uuid)",
    )
    .bind(workspace)
    .fetch_one(db)
    .await
}

/// The space branch of `routeApprovalFor`, steps 1–3: `Some` refuses the
/// call; otherwise `level`, `reason` and `source` are what the pure route
/// decides on. Every read is live (Node caches the federated audiences
/// under the membership version for up to 30 s; this asks more, never less).
///
/// # Errors
/// A database failure, a space id that names no space, an unknown role.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
pub async fn step(
    db: &PgPool,
    caller: &Caller,
    space: &SpaceScope,
    call: &ApprovalCall,
    level: &mut Level,
    reason: &mut Option<String>,
    source: &mut Option<String>,
) -> Result<Option<Routed>, DispatchError> {
    let (user_id, session_id) = (caller.user_id.as_str(), caller.session_id.as_str());
    let sc = SpaceToolCall {
        tool_id: &call.tool_id,
        action: &call.action,
        tool_name: call.tool_name.as_deref(),
    };
    let name = format!(
        "{}.{}",
        call.tool_id,
        call.tool_name.as_deref().unwrap_or(&call.action)
    );
    let ws = space.workspace_id.as_str();
    let Some(role) = membership(db, space.hosts, user_id, ws)
        .await
        .map_err(|e| failed(&e))?
    else {
        return Ok(Some(deny(
            "you are no longer a member of this space".into(),
        )));
    };
    let archived: Option<bool> = if is_real_user_id(ws) {
        sqlx::query_scalar(
            "SELECT archived_at IS NOT NULL FROM workspaces WHERE id = $1::uuid AND kind = 'shared' LIMIT 1",
        )
        .bind(ws)
        .fetch_optional(db)
        .await
        .map_err(|e| failed(&e))?
    } else {
        None
    };
    match archived {
        None => return Err(DispatchError::Failed("Space not found".into())),
        Some(true) => return Ok(Some(deny("this space is archived".into()))),
        Some(false) => {}
    }
    let (run_agent, run_agent_write) = grants(&role)?;
    if !run_agent {
        return Ok(Some(deny(format!(
            "your role ({role}) cannot run the agent in this space"
        ))));
    }
    let room = room_door(db, space.hosts, user_id, session_id)
        .await
        .map_err(|e| failed(&e))?;
    if room.as_ref().is_some_and(|(_, inside)| !inside) {
        return Ok(Some(deny("you no longer have access to this room".into())));
    }
    let room_id = room.map(|(id, _)| id);
    if !run_agent_write && !commenter_may_run(&sc) {
        return Ok(Some(deny(format!(
            "your role ({role}) can only read and comment in this space; {name} is not allowed"
        ))));
    }
    let read = is_read_call(&sc);
    if caller.trigger == "listen" && !read {
        return Ok(Some(deny(format!(
            "nobody asked for this turn, so it only reads; {name} is not allowed"
        ))));
    }
    if let Some(personal) =
        personal_only_reason(&sc).or_else(|| agent_config_write_reason(&sc, call.args.as_ref()))
    {
        return Ok(Some(deny(personal)));
    }
    let session = flow_guard::session(db, session_id).await;
    let run_federated = space.audience_federated
        || match &room_id {
            Some(r) => room_has_remote_member(db, r, ws)
                .await
                .map_err(|e| failed(&e))?,
            None => false,
        };
    let space_federated = run_federated
        || space_has_remote_member(db, ws)
            .await
            .map_err(|e| failed(&e))?;
    let federated = |reason: String| {
        Some(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some(reason),
            source: Some("space-federated".into()),
        })
    };
    let personal_read = personal_source_read(&sc);
    if run_federated && *level != Level::Deny {
        let contract = flow_guard::classify(&call.tool_id, &call.action, call.args.as_ref());
        if let Some(r) = flow_guard::federated_audience_reason(
            &session.label,
            &call.tool_id,
            &call.action,
            &contract,
            personal_read,
            !read,
        ) {
            return Ok(federated(r));
        }
    } else if space_federated
        && *level != Level::Deny
        && !read
        && let Some(r) =
            flow_guard::federated_space_write_reason(&session.label, &call.tool_id, &call.action)
    {
        return Ok(federated(r));
    }
    if *level != Level::Deny
        && (session.shared || session.unconfirmed)
        && (flow_guard::classify(&call.tool_id, &call.action, None)
            .taints
            .contains(&"private")
            || personal_read)
    {
        *level = Level::Ask;
        *source = Some("space-room".into());
        *reason = Some(format!(
            "{name} reads your private data, and the answer is posted in this room where every member reads it: approving shares it with them"
        ));
    }
    if *level != Level::Deny && !read && flow_guard::label_holds(&session.label, "private") {
        let space_name: String =
            sqlx::query_scalar("SELECT name FROM workspaces WHERE id = $1::uuid")
                .bind(ws)
                .fetch_one(db)
                .await
                .map_err(|e| failed(&e))?;
        *level = Level::Ask;
        *source = Some("space-flow".into());
        *reason = Some(format!(
            "{name} writes data from your personal sources ({}) into {space_name}{}",
            flow_guard::label_source(&session.label, "private"),
            if space_federated {
                "; members of this space on other installs will read it"
            } else {
                ""
            }
        ));
    }
    Ok(None)
}
