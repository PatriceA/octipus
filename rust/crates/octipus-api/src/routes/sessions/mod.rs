//! Sessions, dark (3j-3b-5c): src/api/routes/sessions.ts with the session
//! routes of distill-nudge.ts and inline-ui.ts, over the scoped session
//! repository (src/db/repositories/scoped.ts `ScopedSessionRepo`,
//! `ScopedMessageRepo`), src/core/workspace-desk.ts,
//! src/security/execution-environments.ts, src/core/agent/
//! {session-model-controls,session-context}.ts and the work plan store.
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `sessions`. What Node
//! keeps in process memory (its live agents and root approvals, the gateway
//! replay buffer, the in-memory prompt composition of a running turn) is the
//! Rust process's here; the differences are listed in
//! docs/handoffs/<id>.md with the cutover (c9764a53) as owner.

// Ports of Node functions keep their shape (long handlers, row tuples).
#![allow(
    clippy::redundant_closure_for_method_calls,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::items_after_statements,
    clippy::similar_names,
    clippy::many_single_char_names,
    clippy::single_match_else,
    clippy::cast_possible_wrap,
    clippy::format_push_string,
    clippy::float_cmp,
    clippy::type_complexity,
    clippy::if_not_else
)]

pub(crate) mod answers;
pub(crate) mod files;
mod restart;
mod search;
pub(crate) use restart::restart;

pub(crate) use files::changes_command;

pub(crate) use answers::{
    distill_decide, distill_nudge, inline_ui, inline_ui_promote, mcp_app, mcp_app_call,
};
pub(crate) use files::{
    attachments, change_diff, changes, check_file_access, read_file, write_file,
};

pub(crate) use search::search;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use octipus_agent::prompt::ROOT_ROLE;
use octipus_agent::service::BranchError;
use octipus_agent::work_plan::{WorkPlanState, add_plan_feedback};
use octipus_models::js;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, TOPICS, resolve_by_name, resolve_by_topic};
use octipus_models::workspace::{ResolveError, workspace_settings};
use octipus_tools::cli_agent::worker::cli_tool_for;
use octipus_tools::environment::path_in_environment;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notifications::query_map;
use super::spaces::{Out, Refusal, can as role_can, done, iso, refuse};
use super::work_state::Evidence;
use crate::AppState;
use crate::monitor_events::canonical;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

const SCOPE_CHAT: &str = "api:chat";
const SCOPE_ADMIN: &str = "api:admin";
const ENVIRONMENTS: &str = "security.executionEnvironments";

/// A `sessions` row as Drizzle hands it back (schema order).
pub(crate) fn session_json(s: &str) -> String {
    format!(
        "json_build_object('id', {s}.id, 'userId', {s}.user_id, 'workspaceId', {s}.workspace_id,
          'channelType', {s}.channel_type, 'channelId', {s}.channel_id, 'threadId', {s}.thread_id,
          'groupChannelId', {s}.group_channel_id, 'kind', {s}.kind, 'roomVisibility', {s}.room_visibility,
          'title', {s}.title, 'status', {s}.status, 'context', {s}.context,
          'nativeConversation', {s}.native_conversation, 'metadata', {s}.metadata,
          'messageCount', {s}.message_count, 'tokenCount', {s}.token_count, 'pinned', {s}.pinned,
          'snoozedUntil', {}, 'settledAt', {},
          'flowLabel', {s}.flow_label, 'protectionLevel', {s}.protection_level,
          'createdAt', {}, 'updatedAt', {}, 'completedAt', {})::text",
        iso(&format!("{s}.snoozed_until")),
        iso(&format!("{s}.settled_at")),
        iso(&format!("{s}.created_at")),
        iso(&format!("{s}.updated_at")),
        iso(&format!("{s}.completed_at")),
    )
}

/// A `messages` row as Drizzle hands it back (schema order).
pub(crate) fn message_json(m: &str) -> String {
    format!(
        "json_build_object('id', {m}.id, 'sessionId', {m}.session_id, 'role', {m}.role,
          'content', {m}.content, 'toolCalls', {m}.tool_calls, 'toolCallId', {m}.tool_call_id,
          'toolName', {m}.tool_name, 'agentId', {m}.agent_id, 'authorUserId', {m}.author_user_id,
          'metadata', {m}.metadata, 'createdAt', {})::text",
        iso(&format!("{m}.created_at"))
    )
}

/// `visibleMessages`.
const VISIBLE: &str = "coalesce(m.metadata->>'visibility','visible') <> 'internal'";

/// `ScopedSessionRepo`'s filter over `sessions s`, binding `$2` owner
/// (null: an admin's by-id read), `$3` workspace and `$4` space scope:
/// `personalScope.own` + `personalChat`, or `spaceScope.own`.
pub(crate) const SCOPED: &str = "s.kind = 'chat' AND ($2::uuid IS NULL OR s.user_id = $2::uuid) AND CASE WHEN $4::boolean
    THEN s.workspace_id = $3::uuid
    ELSE ($3::uuid IS NULL OR s.workspace_id = $3::uuid OR s.workspace_id IS NULL)
      AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal')) END";

/// One session row, parsed.
#[derive(Clone, Debug)]
pub(crate) struct Session(pub(crate) Value);

impl Session {
    fn str(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }
    pub(crate) fn id(&self) -> &str {
        self.str("id").unwrap_or_default()
    }
    pub(crate) fn user_id(&self) -> &str {
        self.str("userId").unwrap_or_default()
    }
    pub(crate) fn workspace_id(&self) -> Option<&str> {
        self.str("workspaceId")
    }
    pub(crate) fn kind(&self) -> Option<&str> {
        self.str("kind")
    }
    pub(crate) fn group_channel_id(&self) -> Option<&str> {
        self.str("groupChannelId")
    }
    /// `session.context ?? {}`.
    pub(crate) fn context(&self) -> Value {
        match self.0.get("context") {
            Some(Value::Null) | None => json!({}),
            Some(v) => v.clone(),
        }
    }
    fn ctx_flag(&self, key: &str) -> bool {
        self.0
            .get("context")
            .and_then(|c| c.get(key))
            .is_some_and(js::truthy)
    }
}

fn parse_row(text: &str) -> Result<Value, Failure> {
    serde_json::from_str::<Value>(text)
        .map(js::normalize)
        .map_err(|e| Failure::internal(e.to_string()))
}

/// The scope binds of `p` (`by_id`: an admin's by-id read skips the owner).
pub(crate) fn binds(p: &Principal, by_id: bool) -> (Option<String>, Option<String>, bool) {
    let user = p.user.as_ref();
    match &p.workspace {
        Some(Workspace::Shared { id, .. }) => (user.map(|u| u.id.clone()), Some(id.clone()), true),
        ws => {
            let owner = user
                .filter(|u| !(by_id && u.is_admin))
                .map(|u| u.id.clone());
            let ws = match ws {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            };
            (owner, ws, false)
        }
    }
}

/// `contentRepos(principal).sessions.findById(id)`.
pub(crate) async fn find_scoped(
    db: &PgPool,
    p: &Principal,
    id: &str,
) -> Result<Option<Session>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let (owner, ws, space) = binds(p, true);
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM sessions s WHERE s.id = $1::uuid AND {SCOPED} LIMIT 1",
        session_json("s")
    )))
    .bind(id)
    .bind(owner)
    .bind(ws)
    .bind(space)
    .fetch_optional(db)
    .await?;
    row.map(|r| parse_row(&r).map(Session)).transpose()
}

/// `sessionRepository.findById(id)` (no scope; callers check
/// `canActInSession`).
pub(crate) async fn find_any(db: &PgPool, id: &str) -> Result<Option<Session>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM sessions s WHERE s.id = $1::uuid LIMIT 1",
        session_json("s")
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    row.map(|r| parse_row(&r).map(Session)).transpose()
}

/// `canActInSession(session, user, action)` for the actions these routes
/// use (`settings`, `personal_tool`, `learning`, `chat`): the owner of a
/// chat; never a room.
pub(crate) fn may_act(session: Option<&Session>, user: &str) -> bool {
    session.is_some_and(|s| s.str("kind") != Some("room") && s.user_id() == user)
}

/// `isSharedWorkspaceId`.
pub(crate) async fn is_shared_workspace(
    db: impl sqlx::PgExecutor<'_>,
    ws: Option<&str>,
) -> Result<bool, Failure> {
    let Some(ws) = ws.filter(|w| is_uuid(w)) else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM workspaces WHERE id = $1::uuid AND kind = 'shared')",
    )
    .bind(ws)
    .fetch_one(db)
    .await?)
}

pub(crate) fn user_of(p: &Principal) -> Out<&crate::pipeline::User> {
    p.user
        .as_ref()
        .ok_or_else(|| Refusal::Reply(super::runs::unauthenticated()))
}

pub(crate) fn not_found() -> Refusal {
    Refusal::Reply(super::runs::session_not_found())
}

pub(crate) fn reply(status: StatusCode, body: Value) -> Refusal {
    Refusal::Reply(Reply::status(status, body))
}

/// `requireScope(principal, scope)`.
pub(crate) fn has_scope(p: &Principal, scope: &str) -> bool {
    p.user.as_ref().is_some_and(|u| {
        u.scopes.is_empty() || u.scopes.iter().any(|s| s == SCOPE_ADMIN || s == scope)
    })
}

pub(crate) fn has_chat_scope(p: &Principal) -> bool {
    has_scope(p, SCOPE_CHAT)
}

/// The space the request acts in: `(id, role, archived)`.
pub(crate) fn space_of(p: &Principal) -> Option<(&str, &str, bool)> {
    match &p.workspace {
        Some(Workspace::Shared { id, role, archived }) => Some((id, role, *archived)),
        _ => None,
    }
}

/// `repos.can(action)`: always in personal scope; `assertSpaceCan` in a space.
pub(crate) fn repos_can(p: &Principal, action: &str) -> Out<()> {
    let Some((_, role, archived)) = space_of(p) else {
        return Ok(());
    };
    if archived && action != "read" {
        return refuse("archived", "This space is archived");
    }
    if !role_can(Some(role), action) {
        return refuse(
            "forbidden_role",
            format!(
                "Your role ({role}) cannot {} in this space",
                action.replace('_', " ")
            ),
        );
    }
    if role == "guest" && action == "run_agent" {
        return refuse(
            "forbidden_role",
            "A guest asks Octipus only in the rooms they were given",
        );
    }
    Ok(())
}

/// `repos.assertOpen()`.
pub(crate) fn assert_open(p: &Principal) -> Out<()> {
    match space_of(p) {
        Some((_, _, true)) => refuse("archived", "This space is archived"),
        _ => Ok(()),
    }
}

/// A JSON object body (`t.Object`, extra keys kept), or 422.
pub(crate) fn body_object(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// `t.Optional(t.String({ minLength, maxLength }))` (UTF-16 lengths).
pub(crate) fn opt_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    (min, max): (usize, usize),
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&js::utf16_len(s)) => Ok(Some(s)),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// `params.id` with the uuid `pattern` (422 otherwise).
pub(crate) fn uuid_param(id: &str) -> Result<(), Failure> {
    // `[0-9a-fA-F]`: `is_uuid` takes either case.
    if is_uuid(id) {
        Ok(())
    } else {
        Err(Failure::Validation("params".into()))
    }
}

/// The settings snapshot's value of `key`.
pub(crate) async fn setting(state: &AppState, key: &str) -> Option<Value> {
    let native = state.native.as_ref()?;
    native.settings().current().await?.service.get(key).cloned()
}

/// JavaScript `parseInt(s, 10)`; `None` is `NaN`.
fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let n: i64 = digits[..end].parse().ok()?;
    Some(if neg { -n } else { n })
}

/// A query count the way Node passes it on: `parseInt` or the default; a
/// `NaN` or a negative count fails in the database (500).
fn count_param(q: &HashMap<String, String>, key: &str, default: i64) -> Result<i64, Failure> {
    match q.get(key).filter(|v| !v.is_empty()) {
        None => Ok(default),
        Some(v) => parse_int(v)
            .filter(|n| *n >= 0)
            .ok_or_else(|| Failure::internal(format!("invalid {key}"))),
    }
}

async fn session_rows(
    db: &PgPool,
    sql: &str,
    p: &Principal,
    first: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>, Failure> {
    let (owner, ws, space) = binds(p, false);
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
        .bind(first)
        .bind(owner)
        .bind(ws)
        .bind(space)
        .bind(limit)
        .fetch_all(db)
        .await?;
    rows.iter().map(|r| parse_row(r)).collect()
}

/// `listOwn(limit)`.
async fn list_own(db: &PgPool, p: &Principal, limit: i64) -> Result<Vec<Value>, Failure> {
    session_rows(
        db,
        &format!(
            "SELECT {} FROM sessions s WHERE $1::text IS NULL AND {SCOPED} ORDER BY s.updated_at DESC LIMIT $5",
            session_json("s")
        ),
        p,
        None,
        limit,
    )
    .await
}

/// `countOwn()`.
async fn count_own(db: &PgPool, p: &Principal) -> Result<i64, Failure> {
    let (owner, ws, space) = binds(p, false);
    Ok(sqlx::query_scalar::<_, i64>(AssertSqlSafe(format!(
        "SELECT count(*) FROM sessions s WHERE $1::text IS NULL AND {SCOPED}"
    )))
    .bind(None::<String>)
    .bind(owner)
    .bind(ws)
    .bind(space)
    .fetch_one(db)
    .await?)
}

// ── list, create, get, update, delete, complete, stats ───────────────────

/// `GET /api/sessions`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    done(
        async {
            let user = user_of(&p)?;
            let limit = count_param(&q, "limit", 50)?;
            let db = state.db()?;
            let all = user.is_admin && q.get("all").map(String::as_str) == Some("true") && space_of(&p).is_none();
            let sessions = if all {
                // `listAllAdmin`: never a session of a space.
                let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT {} FROM sessions s WHERE s.kind = 'chat'
                       AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
                     ORDER BY s.updated_at DESC LIMIT $1",
                    session_json("s")
                )))
                .bind(limit)
                .fetch_all(db)
                .await?;
                rows.iter().map(|r| parse_row(r)).collect::<Result<Vec<_>, _>>()?
            } else {
                list_own(db, &p, limit).await?
            };
            let total = if all {
                sessions.len() as i64
            } else {
                count_own(db, &p).await?
            };
            let budget = setting(&state, "agent.maxTokenBudget").await;
            let retention = setting(&state, "sessions.retentionDays").await;
            Ok(Reply::ok(json!({
                "sessions": sessions,
                "total": total,
                "maxTokenBudget": budget,
                "retentionDays": retention,
            })))
        }
        .await,
    )
}

/// `GET /api/sessions/{id}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let s = find_scoped(state.db()?, &p, &id)
                .await?
                .ok_or_else(not_found)?;
            Ok(Reply::ok(s.0))
        }
        .await,
    )
}

/// `EXTERNAL_CHANNELS`.
const EXTERNAL_CHANNELS: [&str; 6] = [
    "telegram",
    "slack",
    "discord",
    "mattermost",
    "teams",
    "whatsapp",
];

/// `resolveTarget(loadNotifyScope(user), type, id)` for an external
/// channel: the error text when the chat is not the caller's to notify.
// ponytail: the Teams conversation map is Node's in-process channel state;
// here an unowned Teams chat is `unresolved`, and legacy
// `users.channel_bindings` are not read (deviation, owner c9764a53).
async fn external_target_error(
    db: &PgPool,
    user: &str,
    channel_type: &str,
    channel_id: &str,
) -> Result<Option<String>, Failure> {
    let target = format!("{channel_type}:{channel_id}");
    if channel_id.is_empty() {
        return Ok(Some(format!("{target} is {NOT_ALLOWED}")));
    }
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_identities WHERE user_id = $1::uuid AND channel_type = $2
             AND external_id = $3 AND verified_at IS NOT NULL)
         OR EXISTS (SELECT 1 FROM notification_destinations d WHERE d.channel_type = $2 AND d.channel_id = $3
             AND (d.org_id IS NULL OR d.org_id IN (SELECT org_id FROM org_members WHERE user_id = $1::uuid)))",
    )
    .bind(user)
    .bind(channel_type)
    .bind(channel_id)
    .fetch_one(db)
    .await?;
    let allowed = allowed
        || (channel_type == "slack"
            && crate::routes::channels::delivery::owns_slack_dm(db, user, channel_id).await?);
    Ok(if allowed {
        None
    } else if channel_type == "teams" {
        Some(format!("{target}: {TEAMS_UNRESOLVED}"))
    } else {
        Some(format!("{target} is {NOT_ALLOWED}"))
    })
}

const NOT_ALLOWED: &str = "not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations";
const TEAMS_UNRESOLVED: &str = "the Teams conversation cannot be resolved yet; the user must message the bot in Teams once (after a restart or before the first send)";

/// `{ ...v }` in JS: an object's own entries, an array's or string's
/// indexes, nothing for any other value.
// ponytail: string indexes per char, not per UTF-16 unit; differs from Node
// only for astral characters in a string context.
fn js_spread(v: &Value) -> serde_json::Map<String, Value> {
    match v {
        Value::Object(m) => m.clone(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| (i.to_string(), x.clone()))
            .collect(),
        Value::String(s) => s
            .chars()
            .enumerate()
            .map(|(i, c)| (i.to_string(), Value::String(c.to_string())))
            .collect(),
        _ => serde_json::Map::new(),
    }
}

/// `POST /api/sessions` (`idempotent('sessions.create')`).
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<axum::response::Response, Failure> {
    let b = body_object(&bytes)?;
    for key in ["channelType", "channelId", "title"] {
        opt_string(&b, key, (0, usize::MAX))?;
    }
    let Some(user) = p.user.clone() else {
        return Ok(axum::response::IntoResponse::into_response(
            super::runs::unauthenticated(),
        ));
    };
    // Node's fingerprint is `{ ...body, channelId: undefined }`: the body
    // itself, without `channelId` (often minted per call).
    let mut print = b.clone();
    print.remove("channelId");
    let fingerprint = Value::Object(print);
    let db = state.db()?.clone();
    idempotent::run(
        &db,
        &headers,
        &user.id,
        "sessions.create",
        &fingerprint,
        || {
            let state = state.clone();
            let p = p.clone();
            let b = b.clone();
            let user = user.id.clone();
            async move { done(create_session(&state, &p, &user, &b).await) }
        },
    )
    .await
}

async fn create_session(
    state: &AppState,
    p: &Principal,
    user: &str,
    b: &Map<String, Value>,
) -> Out<Reply> {
    let db = state.db()?;
    let text = |k: &str| b.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let channel_type = text("channelType").unwrap_or("api");
    let channel_id = text("channelId").unwrap_or("api");
    if channel_type == "room" {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Rooms are created in a space, not as a chat" }),
        ));
    }
    let ctx = b.get("context");
    if let Some(linked) = ctx.and_then(|c| c.get("linkedRoomId")) {
        let room_ws = match linked.as_str() {
            Some(room) => super::rooms::room_workspace_for(state, user, room).await?,
            None => None,
        };
        if room_ws.is_none() || space_of(p).map(|s| s.0) != room_ws.as_deref() {
            return Err(reply(
                StatusCode::NOT_FOUND,
                json!({ "error": "Room not found" }),
            ));
        }
    }
    if ctx.and_then(|c| c.get("remoteRoom")).is_some() {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": "An agent session for a space on another install is opened from its room (POST /api/remote-spaces/:id/rooms/:roomId/agent)" }),
        ));
    }
    if EXTERNAL_CHANNELS.contains(&channel_type)
        && let Some(error) = external_target_error(db, user, channel_type, channel_id).await?
    {
        return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": error })));
    }
    // `body.context || {}`: a falsy value is an empty object.
    let or_empty = |v: Option<&Value>| match v {
        Some(v) if js::truthy(v) => v.clone(),
        _ => json!({}),
    };
    repos_can(p, "run_agent")?;
    let workspace = match space_of(p) {
        Some((id, ..)) => Some(id.to_owned()),
        None => {
            let ws = match &p.workspace {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            };
            // `assertPersonalWorkspace`.
            if is_shared_workspace(db, ws.as_deref()).await? {
                return Err(Refusal::Fail(Failure::internal(
                    "Personal content cannot be written into a shared workspace",
                )));
            }
            ws
        }
    };
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, context, metadata)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb, $7::jsonb) RETURNING {}",
        session_json("sessions")
    )))
    .bind(user)
    .bind(workspace)
    .bind(channel_type)
    .bind(channel_id)
    .bind(b.get("title").and_then(Value::as_str))
    .bind(or_empty(ctx).to_string())
    .bind(or_empty(b.get("metadata")).to_string())
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(parse_row(&row)?))
}

/// `POST /api/sessions/{id}/branch` `{ messageId }`: a new chat of the caller
/// with this one's conversation up to and including that message.
pub(crate) async fn branch(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let b = body_object(&bytes)?;
    let message = b
        .get("messageId")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::Validation("body".into()))?;
    done(
        async {
            let user = user_of(&p)?;
            let db = state.db()?;
            // An admin reads other users' chats here, but branches only their own.
            let session = find_scoped(db, &p, &id).await?;
            if !may_act(session.as_ref(), &user.id) {
                return Err(not_found());
            }
            repos_can(&p, "run_agent")?;
            let raised = octipus_tools::session_level::raised_level(&id);
            let new = octipus_agent::service::branch(db, &id, message, raised)
                .await
                .map_err(|e| match e {
                    BranchError::Refused(why) => {
                        reply(StatusCode::CONFLICT, json!({ "error": why }))
                    }
                    BranchError::Failed(why) => Refusal::Fail(Failure::internal(why)),
                })?;
            let created = find_scoped(db, &p, &new).await?.ok_or_else(not_found)?;
            Ok(Reply::ok(created.0))
        }
        .await,
    )
}

/// The scoped `update(id, patch)`: the declared columns, `updated_at`;
/// `None` on a miss.
async fn update_scoped(
    state: &AppState,
    p: &Principal,
    id: &str,
    set: &[(&str, Option<String>)],
) -> Out<Option<Value>> {
    if !is_uuid(id) {
        return Ok(None);
    }
    assert_open(p)?;
    let (owner, ws, space) = binds(p, true);
    let mut sql = String::from("UPDATE sessions s SET updated_at = now()");
    for (i, (column, _)) in set.iter().enumerate() {
        sql.push_str(&format!(", {column} = ${}", i + 5));
        sql.push_str(match *column {
            "status" => "::session_status",
            "context" | "metadata" => "::jsonb",
            "pinned" => "::boolean",
            "completed_at" | "snoozed_until" | "settled_at" => "::timestamptz",
            _ => "",
        });
    }
    sql.push_str(&format!(
        " WHERE s.id = $1::uuid AND {SCOPED} RETURNING {}",
        session_json("s")
    ));
    let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
        .bind(id)
        .bind(owner)
        .bind(ws)
        .bind(space);
    for (_, v) in set {
        q = q.bind(v.clone());
    }
    let row = q.fetch_optional(state.db()?).await?;
    let completed = set
        .iter()
        .any(|(c, v)| *c == "status" && v.as_deref() == Some("completed"));
    if row.is_some() && completed {
        sessions_removed(state, &[id.to_owned()]);
    }
    Ok(row.map(|r| parse_row(&r)).transpose()?)
}

/// `sessionsRemoved`: the gateway drops their replay buffers.
pub(crate) fn sessions_removed(state: &AppState, ids: &[String]) {
    if let Some(gw) = state.gateway() {
        for id in ids {
            gw.hub().bus().clear_replay(id);
        }
    }
}

fn timestamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The columns `snoozedUntil` (a time to come, or null) and `settled` set.
/// Setting one aside clears the other.
fn lifecycle_changes(
    b: &Map<String, Value>,
) -> Result<Vec<(&'static str, Option<String>)>, Failure> {
    let invalid = || Failure::Validation("body".into());
    let snooze = match b.get("snoozedUntil") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(at)) => {
            let at = chrono::DateTime::parse_from_rfc3339(at).map_err(|_| invalid())?;
            if at <= chrono::Utc::now() {
                return Err(invalid());
            }
            Some(Some(timestamp(at.to_utc())))
        }
        Some(_) => return Err(invalid()),
    };
    let settle = match b.get("settled") {
        None => None,
        Some(Value::Bool(v)) => Some(v.then(|| timestamp(chrono::Utc::now()))),
        Some(_) => return Err(invalid()),
    };
    Ok(match (snooze, settle) {
        (None, None) => vec![],
        (Some(Some(_)), Some(Some(_))) => return Err(invalid()),
        (Some(until), None) if until.is_some() => {
            vec![("snoozed_until", until), ("settled_at", None)]
        }
        (None, Some(at)) if at.is_some() => vec![("settled_at", at), ("snoozed_until", None)],
        (snooze, settle) => snooze
            .map(|v| ("snoozed_until", v))
            .into_iter()
            .chain(settle.map(|v| ("settled_at", v)))
            .collect(),
    })
}

/// `PATCH /api/sessions/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let title = opt_string(&b, "title", (0, usize::MAX))?;
    let status = opt_string(&b, "status", (0, usize::MAX))?;
    let pinned = match b.get("pinned") {
        None => None,
        Some(Value::Bool(v)) => Some(*v),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let lifecycle = lifecycle_changes(&b)?;
    done(
        async {
            user_of(&p)?;
            let mut context = b.get("context").cloned();
            if let Some(ctx) = b.get("context") {
                let current = find_scoped(state.db()?, &p, &id)
                    .await?
                    .ok_or_else(not_found)?;
                let kept = current
                    .0
                    .get("context")
                    .and_then(|c| c.get("remoteRoom"))
                    .cloned();
                // `context.remoteRoom` of a non-object reads `undefined`; of null it throws.
                if ctx.is_null() {
                    return Err(Refusal::Fail(Failure::internal(
                        "Cannot read properties of null (reading 'remoteRoom')",
                    )));
                }
                let given = ctx.get("remoteRoom");
                if given.is_some() && given != kept.as_ref() {
                    return Err(reply(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "remoteRoom cannot be set or changed" }),
                    ));
                }
                if let Some(kept) = kept {
                    let mut m = js_spread(ctx);
                    m.insert("remoteRoom".into(), kept);
                    context = Some(Value::Object(m));
                }
            }
            let mut set: Vec<(&str, Option<String>)> = vec![];
            if let Some(t) = title {
                set.push(("title", Some(t.to_owned())));
            }
            if let Some(s) = status {
                set.push(("status", Some(s.to_owned())));
            }
            if let Some(c) = context {
                set.push(("context", (!c.is_null()).then(|| c.to_string())));
            }
            if let Some(m) = b.get("metadata") {
                set.push(("metadata", (!m.is_null()).then(|| m.to_string())));
            }
            if let Some(v) = pinned {
                set.push(("pinned", Some(v.to_string())));
            }
            let settles = lifecycle
                .iter()
                .any(|(c, v)| *c == "settled_at" && v.is_some());
            // Unsettled, snoozed or made active again.
            let returns = lifecycle
                .iter()
                .any(|(c, v)| *c == "settled_at" && v.is_none())
                || status == Some("active");
            set.extend(lifecycle);
            let row = update_scoped(&state, &p, &id, &set)
                .await?
                .ok_or_else(not_found)?;
            if settles {
                crate::session_settle::actions::spawn(state.db()?, vec![id.clone()]);
            }
            if returns {
                crate::session_settle::brought_back(state.db()?, &id).await?;
            }
            Ok(Reply::ok(row))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/complete`.
pub(crate) async fn complete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let at = chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            let set = [
                ("status", Some("completed".to_owned())),
                ("completed_at", Some(at)),
            ];
            let row = update_scoped(&state, &p, &id, &set)
                .await?
                .ok_or_else(not_found)?;
            Ok(Reply::ok(row))
        }
        .await,
    )
}

/// `DELETE /api/sessions/{id}`: the scoped lookup, then the unscoped
/// cascade (`sessionRepository.delete`).
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let session = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            assert_open(&p)?;
            let deleted = delete_cascade(&state, db, &id).await?;
            if deleted
                && let (Some(group), Some(thread)) =
                    (session.str("groupChannelId"), session.str("threadId"))
            {
                super::channels::group_store::forget_thread(group, thread);
            }
            Ok(Reply::ok(json!({ "deleted": deleted })))
        }
        .await,
    )
}

/// `sessionRepository.delete`: the related rows first (their failure is
/// only logged, like Node), then the session; a removed session is reported
/// to [`sessions_removed`]. Shared by the route and the retention sweep.
pub(crate) async fn delete_cascade(
    state: &AppState,
    db: &sqlx::PgPool,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let deleted = delete_in(&mut tx, id).await?;
    tx.commit().await?;
    if deleted {
        sessions_removed(state, &[id.to_owned()]);
        crate::trace_store::session_deleted(state, id).await;
    }
    Ok(deleted)
}

/// `SessionRepository.delete` inside the caller's transaction: the related
/// records go in a savepoint (a failure there is logged and the session
/// still goes, as Node), the session row last. A failed session delete
/// fails the caller's transaction, so nothing is half-deleted. The caller
/// commits and announces the removal.
///
/// # Errors
/// The database error of the session delete.
pub(crate) async fn delete_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let cleanup = async {
        let mut sp = sqlx::Acquire::begin(&mut **tx).await?;
        for sql in [
            "DELETE FROM pipeline_nodes WHERE pipeline_id IN (SELECT id FROM pipelines WHERE session_id = $1::uuid)",
            "DELETE FROM pipelines WHERE session_id = $1::uuid",
            "DELETE FROM messages WHERE session_id = $1::uuid",
            "DELETE FROM agents WHERE session_id = $1::uuid",
        ] {
            sqlx::query(sql).bind(id).execute(&mut *sp).await?;
        }
        sp.commit().await
    };
    if let Err(err) = cleanup.await {
        tracing::warn!(session_id = %id, %err, "Failed to clean up related records before session delete");
    }
    Ok(sqlx::query("DELETE FROM sessions WHERE id = $1::uuid")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        > 0)
}

/// `GET /api/sessions/stats/active`.
pub(crate) async fn stats_active(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if !p.user.as_ref().is_some_and(|u| u.is_admin) {
        return Ok(Reply::ok(json!({ "error": "Admin access required" })));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE status = 'active'")
        .fetch_one(state.db()?)
        .await?;
    Ok(Reply::ok(json!({ "activeCount": count })))
}

// ── messages ─────────────────────────────────────────────────────────────

const AGGREGATED: [&str; 6] = [
    "telegram",
    "slack",
    "mattermost",
    "whatsapp",
    "teams",
    "discord",
];

/// `ScopedMessageRepo.sessionFilter` over `sessions s`, binding `$2` user,
/// `$3` space, `$4` admin.
const MESSAGE_SCOPE: &str = "s.kind = 'chat' AND CASE WHEN $3::uuid IS NOT NULL
    THEN s.workspace_id = $3::uuid AND s.user_id = $2::uuid
    ELSE (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
      AND ($4::boolean OR s.user_id = $2::uuid) END";

/// `GET /api/sessions/{id}/messages`.
pub(crate) async fn messages(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    if q.get("before").is_some_and(|b| !is_uuid(b)) {
        return Err(Failure::Validation("query".into()));
    }
    done(
        async {
            let user = user_of(&p)?;
            let db = state.db()?;
            let session = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            let limit = count_param(&q, "limit", 100)?;
            let offset = count_param(&q, "offset", 0)?;
            let roles: Option<Vec<String>> = q
                .get("roles")
                .filter(|r| !r.is_empty())
                .map(|r| r.split(',').map(str::to_owned).collect());
            let page = q.get("page").map(String::as_str) == Some("true");
            let channel = session.str("channelType").unwrap_or_default();
            let aggregate = q.get("aggregate").map(String::as_str) != Some("false")
                && AGGREGATED.contains(&channel)
                && session.0.get("groupChannelId").is_none_or(Value::is_null);
            let space = space_of(&p).map(|s| s.0.to_owned());
            let ids: Vec<String> = if aggregate {
                sqlx::query_scalar(
                    "SELECT id::text FROM sessions WHERE user_id = $1::uuid AND channel_type = $2 AND channel_id = $3
                       AND group_channel_id IS NULL AND kind = 'chat' ORDER BY created_at DESC",
                )
                .bind(session.user_id())
                .bind(channel)
                .bind(session.str("channelId"))
                .fetch_all(db)
                .await?
            } else {
                vec![id.clone()]
            };
            // Cast the parameter so Postgres can use the session-history index. One session
            // (Node's `findBySession`) compares by equality: `= ANY(array)` keeps the planner
            // from an ordered index scan, so it sorted a whole 15,850-message session per page.
            let in_sessions = if ids.len() == 1 {
                "m.session_id = ($1::text[])[1]::uuid"
            } else {
                "m.session_id = ANY($1::text[]::uuid[])"
            };
            let filter = format!(
                "{VISIBLE} AND {in_sessions} AND {MESSAGE_SCOPE} AND ($5::text[] IS NULL OR m.role::text = ANY($5))"
            );
            let bind = |sql: String| {
                sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
                    .bind(ids.clone())
                    .bind(user.id.clone())
                    .bind(space.clone())
                    .bind(user.is_admin)
                    .bind(roles.clone())
            };
            if page {
                if !(1..=100).contains(&limit) {
                    return Err(reply(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Page limit must be between 1 and 100" }),
                    ));
                }
                let before = q.get("before").filter(|b| !b.is_empty());
                let rows = bind(format!(
                    "SELECT {} FROM messages m JOIN sessions s ON s.id = m.session_id WHERE {filter}
                       AND ($6::uuid IS NULL OR (m.created_at, m.id) <
                         (SELECT c.created_at, c.id FROM messages c WHERE c.id = $6::uuid AND c.session_id = ANY($1::text[]::uuid[])))
                     ORDER BY m.created_at DESC, m.id DESC LIMIT $7",
                    message_json("m")
                ))
                .bind(before)
                .bind(limit + 1)
                .fetch_all(db)
                .await?;
                let mut rows: Vec<Value> = rows.iter().map(|r| parse_row(r)).collect::<Result<_, _>>()?;
                rows.reverse();
                let has_more = rows.len() as i64 > limit;
                if has_more {
                    rows.remove(0);
                }
                let next = has_more.then(|| rows[0]["id"].clone());
                let mut result = json!({
                    "messages": rows, "hasMore": has_more, "nextCursor": next, "aggregated": aggregate,
                });
                if channel == "webchat" && may_act(Some(&session), &user.id)
                    && let Some(level) = session.0["protectionLevel"].as_i64().max(octipus_tools::session_level::raised_level(&id)).filter(|n| *n >= 3) {
                    result["protectionLevel"] = json!(level);
                }
                if session.ctx_flag("previousCompanion") {
                    result["previousCompanion"] = json!(true);
                }
                return Ok(Reply::ok(result));
            }
            let rows = bind(format!(
                "SELECT {} FROM messages m JOIN sessions s ON s.id = m.session_id WHERE {filter}
                 ORDER BY m.created_at LIMIT $6 OFFSET $7",
                message_json("m")
            ))
            .bind(limit)
            .bind(offset)
            .fetch_all(db)
            .await?;
            let rows: Vec<Value> = rows.iter().map(|r| parse_row(r)).collect::<Result<_, _>>()?;
            let total = if aggregate {
                let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT count(*) FROM messages m JOIN sessions s ON s.id = m.session_id
                     WHERE {VISIBLE} AND m.session_id = ANY($1::text[]::uuid[]) AND {MESSAGE_SCOPE} AND $5::text IS NULL"
                )))
                .bind(ids.clone())
                .bind(user.id.clone())
                .bind(space.clone())
                .bind(user.is_admin)
                .bind(None::<String>)
                .fetch_one(db)
                .await?;
                json!(n)
            } else {
                session.0.get("messageCount").cloned().unwrap_or(Value::Null)
            };
            Ok(Reply::ok(json!({ "messages": rows, "total": total, "aggregated": aggregate })))
        }
        .await,
    )
}

// ── plan ─────────────────────────────────────────────────────────────────

/// `workPlanRepository.read`.
async fn read_plan(db: &PgPool, session: &str, user: &str) -> Result<WorkPlanState, Failure> {
    let stored: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid LIMIT 1",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let stored = stored.ok_or_else(|| Failure::internal("Session not found"))?;
    let value = stored.map(|s| parse_row(&s)).transpose()?;
    WorkPlanState::from_stored(value.as_ref()).map_err(Failure::internal)
}

fn plan_value(state: &WorkPlanState) -> Result<Value, Failure> {
    serde_json::to_value(state).map_err(|e| Failure::internal(e.to_string()))
}

/// `GET /api/sessions/{id}/plan`.
pub(crate) async fn plan(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            let mut out = plan_value(&read_plan(db, s.id(), s.user_id()).await?)?;
            out["planMode"] = json!(s.0["context"].get("planMode") == Some(&Value::Bool(true)));
            Ok(Reply::ok(out))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/plan/feedback`.
pub(crate) async fn plan_feedback(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let text = opt_string(&b, "text", (1, 2000))?;
    let plan_id = opt_string(&b, "planId", (0, usize::MAX))?;
    let revision = b
        .get("revision")
        .and_then(Value::as_f64)
        .filter(|r| *r >= 0.0);
    let (Some(text), Some(plan_id), Some(revision)) = (text, plan_id, revision) else {
        return Err(Failure::Validation("body".into()));
    };
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            repos_can(&p, "run_agent")?;
            let text = js::trim(text);
            if text.is_empty() {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "Feedback cannot be empty" })));
            }
            let changed = || reply(StatusCode::CONFLICT, json!({ "error": "Plan changed. Refresh and try again." }));
            let current = read_plan(db, s.id(), s.user_id()).await?;
            #[allow(clippy::cast_precision_loss)]
            let same = current.current.as_ref().is_some_and(|c| c.id == plan_id)
                && current.revision as f64 == revision;
            if !same {
                return Err(changed());
            }
            if current.current.as_ref().is_some_and(|c| c.feedback.len() >= 50) {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "This plan has reached its feedback limit." })));
            }
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
            let next = add_plan_feedback(&current, plan_id, current.revision, text, &now, uuid::Uuid::new_v4().to_string())
                .map_err(|e| Refusal::Fail(Failure::internal(e)))?;
            let value = plan_value(&next)?;
            // `workPlanRepository.save`: compare-and-set on the revision.
            // Feedback completes no step, so no learning trigger follows.
            let mut tx = db.begin().await?;
            let before: Option<Option<String>> = sqlx::query_scalar(
                "SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
            )
            .bind(s.id())
            .bind(s.user_id())
            .fetch_optional(&mut *tx)
            .await?;
            let before = before.ok_or_else(|| Failure::internal("Session not found"))?;
            let before = WorkPlanState::from_stored(before.map(|b| parse_row(&b)).transpose()?.as_ref())
                .map_err(Failure::internal)?;
            if before.revision != current.revision {
                return Err(changed());
            }
            sqlx::query(
                "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{workPlan}', $2::jsonb),
                   updated_at = now() WHERE id = $1::uuid",
            )
            .bind(s.id())
            .bind(value.to_string())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            publish(&state, "session.plan_updated", "work-plan", s.user_id(), s.id(), json!({ "revision": next.revision }));
            Ok(Reply::ok(value))
        }
        .await,
    )
}

/// Publish to this process's gateway (Node's hub does not see it before
/// the cutover).
pub(crate) fn publish(
    state: &AppState,
    kind: &str,
    source: &str,
    user: &str,
    session: &str,
    payload: Value,
) {
    if let Some(gw) = state.gateway() {
        gw.hub().publish_event(octipus_agent::hub::NewEvent::new(
            kind,
            source,
            Some(user),
            Some(session),
            payload,
        ));
    }
}

// ── learning ─────────────────────────────────────────────────────────────

/// `GET /api/sessions/{id}/learning`.
pub(crate) async fn learning(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('id', id, 'title', title, 'status', status, 'stage', stage,
                   'error', error, 'result', result, 'createdAt', {})::text
                 FROM background_jobs WHERE kind = 'learning' AND user_id = $1::uuid AND payload->>'sessionId' = $2
                 ORDER BY seq DESC LIMIT 30",
                iso("created_at")
            )))
            .bind(s.user_id())
            .bind(s.id())
            .fetch_all(db)
            .await?;
            let checks: Vec<Value> = rows.iter().map(|r| parse_row(r)).collect::<Result<_, _>>()?;
            Ok(Reply::ok(json!({ "checks": checks })))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/learning`: a manual learning check, queued once.
pub(crate) async fn start_learning(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            if !has_chat_scope(&p) {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Chat scope required" })));
            }
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            repos_can(&p, "run_agent")?;
            let mut tx = db.begin().await?;
            sqlx::query("SELECT id FROM sessions WHERE id = $1::uuid FOR UPDATE")
                .bind(s.id())
                .execute(&mut *tx)
                .await?;
            let pending: Option<(String, String)> = sqlx::query_as(
                "SELECT id::text, status FROM background_jobs WHERE kind = 'learning' AND user_id = $1::uuid
                   AND payload->>'sessionId' = $2 AND status IN ('queued', 'running') LIMIT 1",
            )
            .bind(s.user_id())
            .bind(s.id())
            .fetch_optional(&mut *tx)
            .await?;
            let job = match pending {
                Some(job) => job,
                None => {
                    let mut payload = json!({
                        "sessionId": s.id(), "trigger": "manual",
                        "triggerKey": format!("manual:{}", uuid::Uuid::new_v4()),
                        "through": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                    });
                    if let Some(plan) = s.0.get("metadata").and_then(|m| m.get("workPlan")) {
                        payload["plan"] = plan.clone();
                    }
                    sqlx::query_as(
                        "INSERT INTO background_jobs (kind, user_id, workspace_id, title, payload)
                         VALUES ('learning', $1::uuid, $2::uuid, 'Learning check: recent session work', $3::jsonb)
                         RETURNING id::text, status",
                    )
                    .bind(s.user_id())
                    .bind(s.workspace_id())
                    .bind(payload.to_string())
                    .fetch_one(&mut *tx)
                    .await?
                }
            };
            tx.commit().await?;
            Ok(Reply::status(StatusCode::ACCEPTED, json!({ "id": job.0, "status": job.1 })))
        }
        .await,
    )
}

// ── monitors ─────────────────────────────────────────────────────────────

fn monitor_rows(rows: &[String]) -> Result<Vec<Value>, Failure> {
    rows.iter().map(|r| parse_row(r)).collect()
}

/// `GET /api/sessions/{id}/monitors`.
pub(crate) async fn monitors(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM monitors WHERE user_id = $1::uuid AND session_id = $2::uuid ORDER BY created_at",
                octipus_tools::monitor::ROW
            )))
            .bind(s.user_id())
            .bind(s.id())
            .fetch_all(db)
            .await?;
            Ok(Reply::ok(json!({ "monitors": monitor_rows(&rows)? })))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/monitors/events`: `monitorService.event`.
pub(crate) async fn monitor_event(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(kind) = opt_string(&b, "type", (1, 100))? else {
        return Err(Failure::Validation("body".into()));
    };
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            repos_can(&p, "run_agent")?;
            // Bound incoming events independently of the stored observation preview.
            if b.get("payload")
                .is_some_and(|payload| payload.to_string().len() > 1_048_576)
            {
                return Err(reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Event payload is too large" }),
                ));
            }
            let value =
                json!({ "payload": b.get("payload"), "sessionId": s.id(), "source": "api" });
            let value = if b.contains_key("payload") {
                value
            } else {
                json!({ "sessionId": s.id(), "source": "api" })
            };
            crate::monitor_events::record(
                db,
                s.user_id(),
                kind,
                Some(s.id()),
                true,
                &value,
                chrono::Utc::now(),
            )
            .await?;
            Ok(Reply::ok(json!({ "accepted": true })))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/monitors/{monitorId}/control`.
pub(crate) async fn monitor_control(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, monitor)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let action = match b.get("action").and_then(Value::as_str) {
        Some(a @ ("pause" | "resume" | "cancel")) => a.to_owned(),
        _ => return Err(Failure::Validation("body".into())),
    };
    done(
        async {
            user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            if action == "resume" {
                repos_can(&p, "run_agent")?;
            }
            let conflict = |m: &str| reply(StatusCode::CONFLICT, json!({ "error": m }));
            if !is_uuid(&monitor) {
                return Err(conflict("Monitor not found"));
            }
            let owner: Option<(String, String)> = sqlx::query_as(
                "SELECT user_id::text, session_id::text FROM monitors WHERE id = $1::uuid",
            )
            .bind(&monitor)
            .fetch_optional(db)
            .await?;
            if owner.is_none_or(|(u, sid)| u != s.user_id() || sid != s.id()) {
                return Err(conflict("Monitor not found"));
            }
            let (from, to): (&[&str], &str) = match action.as_str() {
                "resume" => (&["paused"], "armed"),
                "pause" => (&["armed"], "paused"),
                _ => (&["armed", "paused", "ready", "blocked"], "cancelled"),
            };
            let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE monitors SET status = $2, next_check_at = now(), lease_token = NULL, lease_until = NULL,
                   updated_at = now()
                 WHERE id = $1::uuid AND status = ANY($3) RETURNING {}",
                octipus_tools::monitor::ROW
            )))
            .bind(&monitor)
            .bind(to)
            .bind(from)
            .fetch_optional(db)
            .await?;
            let row = row.ok_or_else(|| conflict("Monitor state changed or continuation has already started"))?;
            Ok(Reply::ok(parse_row(&row)?))
        }
        .await,
    )
}

// ── model controls ───────────────────────────────────────────────────────

/// `cliEfforts(adapter)`.
pub(crate) fn cli_efforts(adapter: &str) -> &'static [&'static str] {
    match adapter {
        "Codex CLI" => &["minimal", "low", "medium", "high", "xhigh"],
        "Claude Code" | "Antigravity" => &["low", "medium", "high", "xhigh", "max"],
        "Copilot" => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        "Muse Code" => &[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ],
        _ => &[],
    }
}

/// `validCliModel`: `/^[a-zA-Z0-9][a-zA-Z0-9._:/@+-]{0,199}$/`.
pub(crate) fn valid_cli_model(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty()
        && b.len() <= 200
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._:/@+-".contains(c))
}

/// `configuredCliEffort(row.metadata.cliAgent, adapter)`.
fn configured_effort(cli: &Value, adapter: &str) -> Value {
    if let Some(e) = cli.get("effort").filter(|e| js::truthy(e)) {
        return e.clone();
    }
    let flag = if adapter == "Muse Code" {
        "--reasoning-effort"
    } else {
        "--effort"
    };
    let args: Vec<&str> = cli
        .get("extraArgs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut found = Value::Null;
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            i += 1;
            found = args.get(i).map_or(Value::Null, |a| json!(a));
        } else if let Some(v) = args[i].strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            found = json!(v);
        }
        i += 1;
    }
    found
}

fn no_space(_: &str) -> bool {
    false
}

fn requester<'a>(user: &'a str, workspace: Option<&'a str>) -> Requester<'a> {
    Requester {
        user_id: Some(user),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace,
        role: None,
    }
}

/// `resolveModel({ userId, name })`.
async fn resolve_named(
    db: &PgPool,
    user: &str,
    name: &str,
) -> Result<Option<ModelConfigRow>, Failure> {
    let registry = ModelRegistry::new(db.clone());
    Ok(resolve_by_name(&registry, &no_space, requester(user, None), user, name).await?)
}

fn binding(
    row: &ModelConfigRow,
    topic: &Value,
    tool: &octipus_tools::cli_agent::worker::CliTool,
) -> Value {
    let cli = row
        .metadata
        .get("cliAgent")
        .cloned()
        .unwrap_or_else(|| json!({}));
    json!({
        "modelName": row.name,
        "topic": topic,
        "adapter": tool.adapter,
        "model": cli.get("model").cloned().unwrap_or(Value::Null),
        "effort": configured_effort(&cli, tool.adapter),
        "efforts": cli_efforts(tool.adapter),
        "modelSelectable": tool.name != "Mistral Vibe",
        "models": [],
    })
}

/// The session for the model-control routes: any session, the caller's
/// own chat only (`canActInSession(…, 'settings')`).
async fn settings_session(state: &AppState, p: &Principal, id: &str) -> Out<Session> {
    let user = user_of(p)?;
    let s = find_any(state.db()?, id).await?;
    if !may_act(s.as_ref(), &user.id) {
        return Err(not_found());
    }
    s.ok_or_else(not_found)
}

/// `GET /api/sessions/{id}/model-controls`: `readSessionModelControls`.
pub(crate) async fn model_controls(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    done(
        async {
            let s = settings_session(&state, &p, &id).await?;
            let user = user_of(&p)?.id.clone();
            let db = state.db()?;
            let runs: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('id', id, 'role', role, 'topic', topic, 'status', status, 'model', model,
                   'metadata', metadata, 'createdAt', {})::text
                 FROM agents WHERE session_id = $1::uuid AND user_id = $2
                 ORDER BY created_at DESC, id DESC LIMIT 100",
                iso("created_at")
            )))
            .bind(s.id())
            .bind(&user)
            .fetch_all(db)
            .await?;
            let runs: Vec<Value> = runs.iter().map(|r| parse_row(r)).collect::<Result<_, _>>()?;
            let registry = ModelRegistry::new(db.clone());
            let mut bindings: Vec<Value> = vec![];
            // Work of the conversation can come to every setting of its
            // workspace: one that cannot be used is shown before it does.
            let mut problems: Vec<String> = vec![];
            for set in workspace_settings(&registry, s.workspace_id(), Some(&user)).await? {
                match set.model(&registry).await {
                    Ok(_) => {}
                    Err(ResolveError::Workspace(why)) => problems.push(why),
                    Err(ResolveError::Db(e)) => return Err(e.into()),
                }
            }
            let lanes = TOPICS.iter().filter(|(_, kind)| *kind == "text");
            // The agents of each topic, and the chat itself where the
            // workspace sets a model for its role.
            for (topic, role) in lanes.flat_map(|(t, _)| [(*t, None), (*t, Some(ROOT_ROLE))]) {
                let who = Requester { role, ..requester(&user, s.workspace_id()) };
                let row = match resolve_by_topic(&registry, &no_space, who, topic, false, false).await {
                    Ok(row) => row,
                    // Among the problems.
                    Err(ResolveError::Workspace(_)) => continue,
                    Err(ResolveError::Db(e)) => return Err(e.into()),
                };
                let Some(row) = row.filter(|r| r.provider == "cli") else { continue };
                let Some(tool) = cli_tool_for(&row.model_id) else { continue };
                let shown = binding(&row, &json!(topic), tool);
                if !bindings.contains(&shown) {
                    bindings.push(shown);
                }
            }
            let ctx = s.context();
            let overrides = ctx.get("cliOverrides").cloned().unwrap_or_else(|| json!([]));
            let mut remembered: Vec<(String, Value)> = runs
                .iter()
                .filter(|r| cli_tool_for(r["model"].as_str().unwrap_or_default()).is_some())
                .filter_map(|r| Some((r["metadata"].get("modelName")?.as_str()?.to_owned(), r["topic"].clone())))
                .collect();
            for o in overrides.as_array().into_iter().flatten() {
                if let Some(name) = o.get("modelName").and_then(Value::as_str) {
                    remembered.push((name.to_owned(), o.get("topic").cloned().unwrap_or(Value::Null)));
                }
            }
            let mut visited = HashSet::new();
            for (name, topic) in remembered {
                let key = json!([name, topic]).to_string();
                if visited.contains(&key)
                    || bindings.iter().any(|b| b["modelName"] == json!(name) && b["topic"] == topic)
                {
                    continue;
                }
                visited.insert(key);
                let Some(row) = resolve_named(db, &user, &name).await? else { continue };
                let Some(tool) = (row.provider == "cli").then(|| cli_tool_for(&row.model_id)).flatten() else {
                    continue;
                };
                bindings.push(binding(&row, &topic, tool));
            }
            let runs: Vec<Value> = runs
                .iter()
                .map(|r| {
                    let info = r["metadata"].get("cliRun");
                    let model = r["model"].as_str().unwrap_or_default();
                    let mut out = json!({
                        "id": r["id"], "role": r["role"], "topic": r["topic"],
                        "root": r["metadata"].get("root") == Some(&Value::Bool(true)),
                        "status": r["status"],
                        "adapter": info.and_then(|i| i.get("adapter")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(model)),
                        "model": info.and_then(|i| i.get("model")).filter(|v| !v.is_null()).cloned()
                            .unwrap_or_else(|| if model.starts_with("cli/") { Value::Null } else { json!(model) }),
                    });
                    if let Some(e) = info.and_then(|i| i.get("effort")) {
                        out["effort"] = e.clone();
                    }
                    if r["metadata"].get("modelSource") == Some(&json!("workspace")) {
                        out["fromWorkspace"] = json!(true);
                    }
                    out["at"] = r["createdAt"].clone();
                    out
                })
                .collect();
            // Without a usable model the chat itself says what is missing.
            let pipelines = crate::agent_host::offers_pipelines(&state, &user, &id, s.workspace_id())
                .await
                .unwrap_or(true);
            Ok(Reply::ok(json!({
                "pipelines": pipelines,
                "editable": !s.ctx_flag("companionSupervisor") && !s.ctx_flag("companionMaintenance"),
                "revision": ctx.get("cliOverridesRevision").cloned().unwrap_or_else(|| json!(0)),
                "overrides": overrides,
                "bindings": bindings,
                "problems": problems,
                "runs": runs,
            })))
        }
        .await,
    )
}

/// The `overrides` items of `PUT …/model-controls`.
fn parse_overrides(b: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, Failure> {
    let bad = || Failure::Validation("body".into());
    let list = b
        .get("overrides")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    if list.len() > 100 {
        return Err(bad());
    }
    list.iter()
        .map(|o| {
            let o = o.as_object().ok_or_else(bad)?;
            let need = |k: &str, max: usize, required: bool| match o.get(k) {
                None if !required => Ok(()),
                Some(Value::String(s)) if (1..=max).contains(&js::utf16_len(s)) => Ok(()),
                _ => Err(bad()),
            };
            need("modelName", 200, true)?;
            need("topic", 100, true)?;
            need("role", 100, false)?;
            need("model", 200, false)?;
            need("effort", 30, false)?;
            Ok(o.clone())
        })
        .collect()
}

/// `PUT /api/sessions/{id}/model-controls`.
pub(crate) async fn set_model_controls(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let b = body_object(&bytes)?;
    let revision = b
        .get("revision")
        .and_then(Value::as_i64)
        .filter(|r| *r >= 0 && b["revision"].as_f64().is_some_and(|f| f.fract() == 0.0))
        .ok_or_else(|| Failure::Validation("body".into()))?;
    let overrides = parse_overrides(&b)?;
    done(
        async {
            user_of(&p)?;
            if !has_chat_scope(&p) {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Chat scope required" })));
            }
            let s = settings_session(&state, &p, &id).await?;
            if s.ctx_flag("companionSupervisor") || s.ctx_flag("companionMaintenance") {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "Choose the Companion model in Companion settings" })));
            }
            let user = user_of(&p)?.id.clone();
            let db = state.db()?;
            // `validateSessionCliOverrides`.
            let mut keys = HashSet::new();
            for o in &overrides {
                let bad = |m: &str| reply(StatusCode::BAD_REQUEST, json!({ "error": m }));
                let name = o["modelName"].as_str().unwrap_or_default();
                let key = json!([name, o["topic"], o.get("role").cloned().unwrap_or(Value::Null)]).to_string();
                if !keys.insert(key) {
                    return Err(bad("Duplicate model/topic/agent override"));
                }
                let row = resolve_named(db, &user, name).await?;
                let tool = row.as_ref().filter(|r| r.provider == "cli").and_then(|r| cli_tool_for(&r.model_id));
                let Some(tool) = tool else {
                    return Err(bad("CLI model is unavailable or not allowed"));
                };
                let model = o.get("model").and_then(Value::as_str).filter(|m| !m.is_empty());
                if model.is_some() && tool.name == "Mistral Vibe" {
                    return Err(bad("Mistral Vibe model changes require its configured runtime profile"));
                }
                if model.is_some_and(|m| !valid_cli_model(m)) {
                    return Err(bad("Use a valid CLI model identifier"));
                }
                if let Some(e) = o.get("effort").and_then(Value::as_str).filter(|e| !e.is_empty())
                    && !cli_efforts(tool.adapter).contains(&e)
                {
                    return Err(bad("Effort is unsupported by this CLI"));
                }
            }
            let patch = json!({ "cliOverrides": overrides, "cliOverridesRevision": revision + 1 });
            let saved = sqlx::query(
                "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $3::jsonb, updated_at = now()
                 WHERE id = $1::uuid AND user_id = $2::uuid AND coalesce((context->>'cliOverridesRevision')::int, 0) = $4",
            )
            .bind(s.id())
            .bind(&user)
            .bind(patch.to_string())
            .bind(i32::try_from(revision).unwrap_or(-1))
            .execute(db)
            .await?
            .rows_affected()
                > 0;
            if !saved {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "Session model settings changed; refresh before saving" })));
            }
            Ok(Reply::ok(json!({ "saved": true, "applies": "next-launch" })))
        }
        .await,
    )
}

/// `GET /api/sessions/{id}/model-controls/catalog?modelName`:
/// `readSessionCliCatalog`.
// ponytail: live discovery (Codex's cached catalog, a CLI's `listModels`)
// runs the vendor CLI in Node; here an install CLI row answers that its
// catalog is unavailable (deviation, owner c9764a53).
pub(crate) async fn model_catalog(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let q = query_map(raw.as_deref());
    let name = q
        .get("modelName")
        .filter(|n| (1..=200).contains(&js::utf16_len(n)))
        .cloned()
        .ok_or_else(|| Failure::Validation("query".into()))?;
    done(
        async {
            settings_session(&state, &p, &id).await?;
            let user = user_of(&p)?.id.clone();
            let row = resolve_named(state.db()?, &user, &name).await?;
            let Some(row) =
                row.filter(|r| r.provider == "cli" && cli_tool_for(&r.model_id).is_some())
            else {
                return Ok(Reply::ok(json!({ "models": [], "error": "This CLI model is not available." })));
            };
            if row.owner_user_id.is_some() {
                return Ok(Reply::ok(json!({ "models": [], "error": "Live discovery is unavailable for personal CLI credentials." })));
            }
            Ok(Reply::ok(json!({ "models": [], "error": "This CLI does not expose a model catalog." })))
        }
        .await,
    )
}

// ── context ──────────────────────────────────────────────────────────────

/// `CONTEXT_TURNS_SHOWN`.
const CONTEXT_TURNS: i64 = 40;

fn is_composition(v: &Value) -> bool {
    v.get("version") == Some(&json!(1))
        && v.get("sections").is_some_and(Value::is_array)
        && v.get("totals")
            .and_then(|t| t.get("tokens"))
            .is_some_and(Value::is_number)
}

/// `tokensByCategory(sections)`.
fn tokens_by_category(sections: &Value) -> Value {
    let mut out = Map::new();
    for cat in [
        "guardrails",
        "role",
        "tools",
        "memory",
        "skills",
        "history",
        "other",
    ] {
        out.insert(cat.into(), json!(0));
    }
    for s in sections.as_array().into_iter().flatten() {
        let Some(cat) = s.get("category").and_then(Value::as_str) else {
            continue;
        };
        let add = s.get("tokens").and_then(Value::as_f64).unwrap_or(0.0);
        let prev = out.get(cat).and_then(Value::as_f64).unwrap_or(0.0);
        out.insert(cat.into(), js::number(prev + add));
    }
    Value::Object(out)
}

/// `contextLimits(contextWindow)`.
fn context_limits(window: f64) -> Value {
    use octipus_agent::{AUTO_COMPACT_FILL, AUTO_COMPACT_TOKENS, TOOL_OUTPUT_COMPACTION_FILL};
    if window <= 0.0 {
        return Value::Null;
    }
    #[allow(clippy::cast_precision_loss)]
    let summary = (AUTO_COMPACT_TOKENS as f64).min(window * AUTO_COMPACT_FILL);
    json!({
        "toolTrimTokens": js::number((window * TOOL_OUTPUT_COMPACTION_FILL).floor()),
        "summaryTokens": js::number(summary.floor()),
    })
}

/// What the measured agent's first request reported (`firstRequestUsage`).
async fn first_usage(db: &PgPool, agent: Option<&str>) -> Result<Value, Failure> {
    let Some(agent) = agent else {
        return Ok(Value::Null);
    };
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('inputTokens', input_tokens, 'cachedInputTokens', cached_input_tokens,
           'cacheCreationTokens', cache_creation_tokens, 'at', {})::text
         FROM cost_log WHERE agent_id = $1 ORDER BY created_at LIMIT 1",
        iso("created_at")
    )))
    .bind(agent)
    .fetch_optional(db)
    .await?;
    row.map_or(Ok(Value::Null), |r| parse_row(&r))
}

/// `GET /api/sessions/{id}/context?agentId`: `readSessionContext`.
// ponytail: Node first reads the composition of a turn it is running from
// process memory (`textAvailable: true`); this process holds none for Node's
// turns, so the stored composition answers (deviation, owner c9764a53).
pub(crate) async fn context(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let q = query_map(raw.as_deref());
    let agent = q.get("agentId").cloned();
    if agent
        .as_ref()
        .is_some_and(|a| !(1..=200).contains(&js::utf16_len(a)))
    {
        return Err(Failure::Validation("query".into()));
    }
    done(
        async {
            settings_session(&state, &p, &id).await?;
            let db = state.db()?;
            if let Some(agent) = agent {
                let row: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT id, metadata::text FROM agents WHERE id = $1 AND session_id = $2::uuid LIMIT 1",
                )
                .bind(&agent)
                .bind(&id)
                .fetch_optional(db)
                .await?;
                let Some((agent_id, metadata)) = row else {
                    return Ok(Reply::ok(json!({ "latest": null, "turns": [], "usage": null, "limits": null })));
                };
                let metadata = metadata.map(|m| parse_row(&m)).transpose()?.unwrap_or(Value::Null);
                let composition = metadata.get("promptComposition").filter(|c| is_composition(c)).cloned();
                let cli = composition.as_ref().is_some_and(|c| c.get("source") == Some(&json!("cli-payload")));
                let usage = if cli { Value::Null } else { first_usage(db, Some(&agent_id)).await? };
                let mut out = json!({
                    "agentId": agent_id,
                    "latest": composition.map(|mut c| { c["textAvailable"] = json!(false); c }),
                    "turns": [], "usage": usage, "limits": null,
                });
                if let Some(c) = metadata.get("cliContext").filter(|c| js::truthy(c)) {
                    out["cliContext"] = c.clone();
                }
                return Ok(Reply::ok(out));
            }
            let rows: Vec<(String, Option<String>, String, String)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT id::text, agent_id, {}, (metadata->'promptComposition')::text FROM messages
                 WHERE session_id = $1::uuid AND role = 'user' AND metadata ? 'promptComposition'
                 ORDER BY created_at DESC, id DESC LIMIT $2",
                iso("created_at")
            )))
            .bind(&id)
            .bind(CONTEXT_TURNS)
            .fetch_all(db)
            .await?;
            let mut stored = vec![];
            for (mid, agent, at, comp) in rows {
                let comp = parse_row(&comp)?;
                if is_composition(&comp) {
                    stored.push((mid, agent, at, comp));
                }
            }
            let turns: Vec<Value> = stored
                .iter()
                .rev()
                .filter(|r| r.3.get("source") != Some(&json!("cli-payload")))
                .map(|(mid, _, at, c)| json!({
                    "messageId": mid, "at": at, "totals": c["totals"],
                    "byCategory": tokens_by_category(&c["sections"]),
                }))
                .collect();
            let Some((mid, agent, _, comp)) = stored.into_iter().next() else {
                return Ok(Reply::ok(json!({ "latest": null, "turns": turns, "usage": null, "limits": null })));
            };
            let mut latest = comp;
            latest["messageId"] = json!(mid);
            latest["textAvailable"] = json!(false);
            let limits = latest
                .get("contextWindow")
                .and_then(Value::as_f64)
                .filter(|w| *w != 0.0)
                .map_or(Value::Null, context_limits);
            if latest.get("source") == Some(&json!("cli-payload"))
                && let Some(agent) = &agent
            {
                let cli: Option<Option<String>> = sqlx::query_scalar(
                    "SELECT (metadata->'cliContext')::text FROM agents WHERE id = $1 AND session_id = $2::uuid LIMIT 1",
                )
                .bind(agent)
                .bind(&id)
                .fetch_optional(db)
                .await?;
                let mut out = json!({ "latest": latest, "turns": turns, "usage": null, "limits": null, "agentId": agent });
                if let Some(c) = cli.flatten() {
                    out["cliContext"] = parse_row(&c)?;
                }
                return Ok(Reply::ok(out));
            }
            let usage = first_usage(db, agent.as_deref()).await?;
            Ok(Reply::ok(json!({ "latest": latest, "turns": turns, "usage": usage, "limits": limits })))
        }
        .await,
    )
}

// ── execution environment ────────────────────────────────────────────────

/// `configuredExecutionEnvironments()`: the stored list, parsed (a value the
/// schema refuses throws, like Node). Settings that could not be read are an
/// error: without its environment, a session would work somewhere else.
pub(crate) async fn configured_environments(state: &AppState) -> Result<Vec<Value>, Failure> {
    let unavailable = || {
        Failure::internal("The execution environments cannot be read: the settings are unavailable")
    };
    let native = state.native.as_ref().ok_or_else(unavailable)?;
    let settings = native.settings().current().await.ok_or_else(unavailable)?;
    let stored = settings
        .service
        .get(ENVIRONMENTS)
        .cloned()
        .unwrap_or_else(|| json!([]));
    crate::host_schema::environments(Some(&stored))
        .map(|v| v.as_array().cloned().unwrap_or_default())
        .map_err(|issues| Failure::Internal(crate::host_schema::message(&issues)))
}

fn s_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn b_of(v: &Value, k: &str) -> bool {
    v.get(k) == Some(&Value::Bool(true))
}

fn roots(v: &Value) -> Vec<&str> {
    v.get("roots")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// `executionEnvironmentFor(caller)` (never in a space).
pub(crate) fn environment_for<'a>(
    all: &'a [Value],
    user: &str,
    ws: Option<&str>,
    metadata: &Value,
) -> Result<Option<&'a Value>, String> {
    let entries: Vec<&Value> = all
        .iter()
        .filter(|e| s_of(e, "userId") == Some(user))
        .filter(|e| e.get("workspaceId").is_none_or(Value::is_null) || s_of(e, "workspaceId") == ws)
        .collect();
    if let Some(requested) = metadata
        .get("executionEnvironmentId")
        .and_then(Value::as_str)
    {
        let selected = entries.iter().find(|e| s_of(e, "id") == Some(requested));
        return match selected {
            Some(e) if b_of(e, "enabled") => Ok(Some(e)),
            _ => Err("Execution environment was removed, disabled or is unavailable for this account/workspace. Open Settings → Environments & Access.".into()),
        };
    }
    if let Some(project) = metadata
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|p| p.starts_with('/'))
    {
        let specificity = |e: &Value| {
            roots(e)
                .into_iter()
                .filter(|r| path_in_environment(r, project))
                .map(|r| r.encode_utf16().count())
                .max()
        };
        let mut matching: Vec<&&Value> = entries
            .iter()
            .filter(|e| b_of(e, "enabled") && specificity(e).is_some())
            .collect();
        matching.sort_by_key(|e| std::cmp::Reverse(specificity(e)));
        if matching.len() > 1 && specificity(matching[0]) == specificity(matching[1]) {
            return Err("Multiple execution environments match this project. Select its environment explicitly.".into());
        }
        if let Some(e) = matching.first() {
            return Ok(Some(e));
        }
        if entries
            .iter()
            .any(|e| !b_of(e, "enabled") && specificity(e).is_some())
        {
            return Err("This project’s execution environment is disabled. Choose an enabled environment in Settings → Environments & Access.".into());
        }
    }
    let default = |scoped: bool| {
        entries.iter().find(|e| {
            b_of(e, "enabled")
                && b_of(e, "isDefault")
                && if scoped {
                    s_of(e, "workspaceId") == ws && ws.is_some()
                } else {
                    e.get("workspaceId").is_none_or(Value::is_null)
                }
        })
    };
    let selected = default(true).or_else(|| default(false));
    if selected.is_none()
        && entries
            .iter()
            .any(|e| b_of(e, "isDefault") && !b_of(e, "enabled"))
    {
        return Err("The default execution environment is disabled. Choose an enabled environment in Settings → Environments & Access.".into());
    }
    Ok(selected.map(|e| &**e))
}

/// `hasPipelineAutonomy(caller) ? executionEnvironmentFor(caller) :
/// undefined` over parsed environments: the selected environment only when
/// it holds account authority, pipeline autonomy and automatic background
/// work. A remote trigger or a space never reaches this (the walker and
/// Node both skip them).
pub(crate) fn autonomy_in(
    all: &[Value],
    user: &str,
    ws: Option<&str>,
    context: &Value,
) -> Result<Option<octipus_agent::pipeline_walk::AutonomyEnvironment>, String> {
    Ok(environment_for(all, user, ws, context)?
        .filter(|e| {
            s_of(e, "authority") == Some("account")
                && b_of(e, "pipelineAutonomy")
                && s_of(e, "background") == Some("automatic")
        })
        .map(|e| octipus_agent::pipeline_walk::AutonomyEnvironment {
            id: s_of(e, "id").unwrap_or_default().to_owned(),
            name: s_of(e, "name").unwrap_or_default().to_owned(),
            revision: e.get("revision").and_then(Value::as_i64).unwrap_or(0),
        }))
}

/// The pipeline walker's `PipelineEffects::pipeline_autonomy`, from the
/// live `security.executionEnvironments` setting (re-read on every call).
/// A shared workspace grants nothing, checked fresh on every call like the
/// session routes do (`executionEnvironmentFor` never answers in a space).
///
/// # Errors
/// The stored setting fails its schema, the shared-workspace lookup fails,
/// or `executionEnvironmentFor` refuses (removed, disabled or ambiguous
/// environment).
pub async fn pipeline_autonomy(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    context: &Value,
) -> Result<Option<octipus_agent::pipeline_walk::AutonomyEnvironment>, String> {
    let db = state.db().map_err(|f| f.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|f| f.to_string())?
    {
        return Ok(None);
    }
    let all = configured_environments(state)
        .await
        .map_err(|f| f.to_string())?;
    autonomy_in(&all, user, ws, context)
}

/// `executionEnvironmentFor` for one call of a native turn: the live
/// setting and the session's context (`metadata`: `executionEnvironmentId`,
/// `projectPath`), re-read on every call so revocation and edits reach a
/// running turn. A shared workspace selects none. Answers the profile and
/// the session's context.
///
/// # Errors
/// As [`pipeline_autonomy`], and an unreadable session row.
pub(crate) async fn turn_environment(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<(Value, Value)>, String> {
    let db = state.db().map_err(|f| f.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|f| f.to_string())?
    {
        return Ok(None);
    }
    // No shortcut for an account without environments: a session that
    // still selects a deleted one must fail, not fall back to this server.
    let all = configured_environments(state)
        .await
        .map_err(|f| f.to_string())?;
    let context = sqlx::query_scalar::<_, Option<String>>(
        "SELECT context::text FROM sessions WHERE id::text = $1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?
    .flatten()
    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    .filter(Value::is_object)
    .unwrap_or_else(|| json!({}));
    Ok(environment_for(&all, user, ws, &context)?.map(|e| (e.clone(), context)))
}

/// `executionEnvironmentDescription`.
pub(crate) fn environment_description(profile: Option<&Value>) -> Value {
    let Some(p) = profile else {
        return json!({ "backend": "legacy", "note": "No environment selected. Existing sandbox, CLI and credential settings apply. Configure Settings → Environments & Access for a consistent runtime." });
    };
    let backend = s_of(p, "backend").unwrap_or_default();
    let ssh = backend == "ssh";
    let (machine, account) = if ssh {
        (p["ssh"]["host"].clone(), p["ssh"]["user"].clone())
    } else {
        (
            json!(whoami::hostname().unwrap_or_default()),
            json!(whoami::username().unwrap_or_default()),
        )
    };
    let note = match backend {
        "host" if s_of(p, "authority") == Some("account") => {
            "Commands and files use the workstation account’s access, including its installed tools and SSH logins. Project folders select the starting location."
        }
        "host" => {
            "Host commands are not a process sandbox. File tools and working directories remain restricted to the configured folders."
        }
        "sandbox" => {
            "Commands require a process sandbox. Approved folders and runtimes are exposed; host login files are not inherited."
        }
        _ => {
            "Commands, Git and filesystem tools run on this SSH host. Host API integrations remain separate connections. Remote filesystem tools require Node.js."
        }
    };
    json!({
        "id": p["id"], "name": p["name"], "backend": p["backend"], "roots": p["roots"],
        "machine": machine, "account": account,
        "hostIdentity": p["hostIdentity"], "network": p["network"], "hostServices": p["hostServices"],
        "authority": p["authority"], "pipelineAutonomy": p["pipelineAutonomy"], "approval": p["approval"],
        "background": p["background"], "note": note,
    })
}

/// `GET /api/sessions/{id}/execution-environment`.
pub(crate) async fn execution_environment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let user = user_of(&p)?.id.clone();
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?;
            if !may_act(s.as_ref(), &user) {
                return Err(not_found());
            }
            let s = s.ok_or_else(not_found)?;
            let space = space_of(&p).is_some() || is_shared_workspace(db, s.workspace_id()).await?;
            let metadata = s.context();
            let all = configured_environments(&state).await?;
            let ws = s.workspace_id();
            let mine = |e: &&Value| b_of(e, "enabled") && s_of(e, "userId") == Some(user.as_str());
            let available: Vec<Value> = if space {
                vec![]
            } else {
                all.iter()
                    .filter(mine)
                    .filter(|e| e.get("workspaceId").is_none_or(Value::is_null) || s_of(e, "workspaceId") == ws)
                    .map(|e| json!({ "id": e["id"], "name": e["name"], "backend": e["backend"], "roots": e["roots"], "authority": e["authority"] }))
                    .collect()
            };
            let fallback = if space {
                None
            } else {
                all.iter()
                    .filter(mine)
                    .find(|e| b_of(e, "isDefault") && ws.is_some() && s_of(e, "workspaceId") == ws)
                    .or_else(|| all.iter().filter(mine).find(|e| b_of(e, "isDefault") && e.get("workspaceId").is_none_or(Value::is_null)))
            };
            let default_id = fallback.map_or(Value::Null, |e| e["id"].clone());
            let selected = metadata.get("executionEnvironmentId").cloned().unwrap_or(Value::Null);
            let mut out = Map::new();
            let described = if space { Ok(None) } else { environment_for(&all, &user, ws, &metadata) };
            match described {
                Ok(env) => {
                    out.insert("defaultEnvironmentId".into(), default_id);
                    if let Some(pp) = metadata.get("projectPath").filter(|v| v.is_string()) {
                        out.insert("projectPath".into(), pp.clone());
                    }
                    out.insert("environment".into(), environment_description(env));
                    out.insert("selectedEnvironmentId".into(), selected);
                    out.insert("available".into(), json!(available));
                }
                Err(error) => {
                    let mut env = Map::new();
                    if let Some(id) = metadata.get("executionEnvironmentId") {
                        env.insert("id".into(), id.clone());
                    }
                    env.insert("backend".into(), json!("unavailable"));
                    out.insert("environment".into(), Value::Object(env));
                    out.insert("defaultEnvironmentId".into(), default_id);
                    if let Some(pp) = metadata.get("projectPath").filter(|v| v.is_string()) {
                        out.insert("projectPath".into(), pp.clone());
                    }
                    out.insert("selectedEnvironmentId".into(), selected);
                    out.insert("available".into(), json!(available));
                    out.insert("error".into(), json!(error));
                }
            }
            Ok(Reply::ok(Value::Object(out)))
        }
        .await,
    )
}

/// `withEnvironmentSessionLock`: one switch per session at a time in this
/// process (the CAS below guards against Node's).
static ENV_LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

fn env_lock(session: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = ENV_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, l| Arc::strong_count(l) > 1);
    locks.entry(session.to_owned()).or_default().clone()
}

/// `environmentCwd(profile, requested, account)`.
pub(crate) fn environment_cwd(
    profile: &Value,
    requested: Option<&str>,
    account: bool,
) -> Result<String, String> {
    let roots = roots(profile);
    let cwd = octipus_tools::paths::resolve(&[
        roots.first().copied().unwrap_or("/"),
        requested.filter(|r| !r.is_empty()).unwrap_or("."),
    ]);
    if !account && !roots.iter().any(|r| path_in_environment(r, &cwd)) {
        return Err("Working directory is outside this environment’s approved folders. Open Settings → Environments & Access.".into());
    }
    Ok(cwd)
}

/// `PUT /api/sessions/{id}/execution-environment`.
pub(crate) async fn set_execution_environment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let bad = || Failure::Validation("body".into());
    let environment_id = match b.get("environmentId") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) => None,
        _ => return Err(bad()),
    };
    let project = opt_string(&b, "projectPath", (0, usize::MAX))?.map(str::to_owned);
    let expected = match b.get("expectedEnvironmentId") {
        None => None,
        Some(v @ (Value::String(_) | Value::Null)) => Some(v.clone()),
        Some(_) => return Err(bad()),
    };
    done(
        async {
            if !has_chat_scope(&p) {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Chat scope required to change execution environments" })));
            }
            let user = user_of(&p)?.id.clone();
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?;
            let personal = may_act(s.as_ref(), &user)
                && space_of(&p).is_none()
                && !is_shared_workspace(db, s.as_ref().and_then(Session::workspace_id)).await?;
            let Some(s) = s.filter(|_| personal) else {
                return Err(reply(StatusCode::NOT_FOUND, json!({ "error": "Personal session not found" })));
            };
            let ctx = s.context();
            let current = ctx.get("executionEnvironmentId").cloned().unwrap_or(Value::Null);
            if expected.as_ref().is_some_and(|e| *e != current) {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "Environment changed; refresh before selecting" })));
            }
            let lock = env_lock(s.id());
            let _held = lock.lock().await;
            let running = state
                .gateway_handler()
                .is_some_and(|d| d.agents().get_by_session(s.id()).iter().any(|a| a.status() == octipus_agent::agent_manager::AgentStatus::Running));
            if running {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "Stop active work before switching its environment" })));
            }
            let all = configured_environments(&state).await?;
            let metadata = match &environment_id {
                Some(e) => json!({ "executionEnvironmentId": e }),
                None => json!({}),
            };
            let picked = environment_for(&all, &user, s.workspace_id(), &metadata).and_then(|env| {
                let mut patch = json!({ "executionEnvironmentId": environment_id, "projectPath": null, "projectName": null, "devMode": false });
                if let Some(env) = env {
                    let account = s_of(env, "authority") == Some("account");
                    let roots = roots(env);
                    let previous = ctx.get("projectPath").and_then(Value::as_str).filter(|p| !p.is_empty());
                    let fits = |p: &str| roots.iter().any(|r| path_in_environment(r, p));
                    if project.as_deref().is_none_or(str::is_empty) && previous.is_some_and(|p| !account && !fits(p)) {
                        return Err("Choose the project folder on the selected machine".to_owned());
                    }
                    let requested = project
                        .as_deref()
                        .filter(|p| !p.is_empty())
                        .or_else(|| previous.filter(|p| account || fits(p)));
                    patch["projectPath"] = json!(environment_cwd(env, requested, account)?);
                }
                Ok(patch)
            });
            let patch = match picked {
                Ok(patch) => patch,
                Err(error) => return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": error }))),
            };
            // `switchSessionEnvironment`: whole-context compare-and-set, no running agent.
            let saved = sqlx::query(
                "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $3::jsonb, updated_at = now()
                 WHERE id = $1::uuid AND user_id = $2::uuid AND coalesce(context, '{}'::jsonb) = $4::jsonb
                   AND NOT EXISTS (SELECT 1 FROM agents WHERE session_id = $1::uuid AND status = 'running')",
            )
            .bind(s.id())
            .bind(&user)
            .bind(patch.to_string())
            .bind(ctx.to_string())
            .execute(db)
            .await?
            .rows_affected()
                > 0;
            if !saved {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "Session changed or work started; refresh before selecting an environment" })));
            }
            Ok(Reply::ok(json!({ "success": true })))
        }
        .await,
    )
}

// ── desk ─────────────────────────────────────────────────────────────────

/// `GET /api/sessions/desk`: `readWorkspaceDesk`.
// ponytail: Node's live agents and root-agent approvals are in its process;
// here the live set is this process's agent manager and pending requests
// are the stored permission requests only (deviation, owner c9764a53).
pub(crate) async fn desk(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    done(
        async {
            let user = user_of(&p)?.id.clone();
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
            if query_map(raw.as_deref()).get("view").is_some_and(|view| view == "live") {
                return live_desk(&state, &p, &user, &now).await;
            }
            if space_of(&p).is_some() {
                return Ok(Reply::ok(json!({ "observedAt": now, "sessions": [], "total": 0, "warnings": [] })));
            }
            let db = state.db()?;
            let mut warnings: Vec<String> = vec![];
            let mut recent = list_own(db, &p, 30).await?;
            let total = count_own(db, &p).await?;
            let mut pending: Vec<String> = match octipus_agent::permissions::PermissionManager::new(db.clone())
                .pending_requests(&user)
                .await
            {
                Ok(rows) => rows.into_iter().filter_map(|r| r.session_id).collect(),
                Err(err) => {
                    tracing::warn!(%err, "Workspace desk: requests unavailable");
                    warnings.push("Pending requests could not be checked.".into());
                    vec![]
                }
            };
            let requests_ok = warnings.is_empty();
            let mut pending_set: HashSet<String> = HashSet::new();
            pending.retain(|id| pending_set.insert(id.clone()));
            let live: Vec<String> = state
                .gateway_handler()
                .map(|d| {
                    d.agents()
                        .get_by_user(&user)
                        .into_iter()
                        .filter(|a| a.status() == octipus_agent::agent_manager::AgentStatus::Running)
                        .filter(|a| !a.context().companion_briefing)
                        .map(|a| a.context().session_id.clone())
                        .collect()
                })
                .unwrap_or_default();
            let mut ids: HashSet<String> = recent.iter().filter_map(|s| s["id"].as_str().map(str::to_owned)).collect();
            let mut candidates: Vec<String> = vec![];
            for id in pending.iter().take(30).chain(live.iter().take(30)) {
                if !candidates.contains(id) {
                    candidates.push(id.clone());
                }
            }
            if pending_set.len() > 30 {
                warnings.push("More pending sessions are available in Activity.".into());
            }
            let ws = match &p.workspace {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            };
            for id in candidates {
                if ids.contains(&id) {
                    continue;
                }
                if let Some(s) = find_scoped(db, &p, &id).await?
                    && s.user_id() == user
                    && (s.workspace_id().is_none() || s.workspace_id() == ws.as_deref())
                {
                    ids.insert(id);
                    recent.push(s.0);
                }
            }
            let mut sessions = vec![];
            for s in &recent {
                let sid = s["id"].as_str().unwrap_or_default();
                let stored = s.get("metadata").and_then(|m| m.get("workPlan"));
                let parsed = stored.map(|v| WorkPlanState::from_stored(Some(v)));
                let plan = match &parsed {
                    Some(Ok(state)) => state.current.clone(),
                    _ => None,
                };
                if matches!(parsed, Some(Err(_))) {
                    let title = s["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("a session");
                    warnings.push(format!("Plan unavailable for {title}."));
                }
                let runs: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT json_build_object('role', role, 'status', status, 'origin', origin,
                       'createdAt', {}, 'completedAt', {})::text FROM agents
                     WHERE session_id = $1::uuid AND coalesce(metadata->>'companionBriefing','false') <> 'true'
                       AND user_id = $2 AND workspace_id IS NOT DISTINCT FROM $3::uuid
                     ORDER BY created_at DESC LIMIT 4",
                    iso("created_at"),
                    iso("completed_at")
                )))
                .bind(sid)
                .bind(&user)
                .bind(s["workspaceId"].as_str())
                .fetch_all(db)
                .await?;
                let runs: Vec<Value> = runs.iter().map(|r| parse_row(r)).collect::<Result<_, _>>()?;
                let pipeline_id = plan
                    .as_ref()
                    .and_then(|p| p.source_pipeline_id.clone())
                    .or_else(|| runs.iter().find_map(|r| r["origin"].get("pipelineId").and_then(Value::as_str).map(str::to_owned)));
                let mut available = requests_ok && !matches!(parsed, Some(Err(_)));
                let mut pipeline: Option<(String, String)> = None;
                if let Some(pid) = pipeline_id {
                    let row: Option<(String, String, String, Option<String>, Option<String>)> = if !is_uuid(&pid) {
                        None
                    } else {
                        sqlx::query_as(
                        "SELECT id::text, status::text, user_id::text, session_id::text, workspace_id::text
                         FROM pipelines WHERE id = $1::uuid AND user_id = $2::uuid
                           AND ($3::uuid IS NULL OR workspace_id = $3::uuid OR workspace_id IS NULL)
                           AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))",
                    )
                    .bind(&pid)
                    .bind(&user)
                    .bind(ws.as_deref())
                    .fetch_optional(db)
                    .await?
                    };
                    match row {
                        None => {
                            available = false;
                            warnings.push("A saved pipeline state is unavailable.".into());
                        }
                        Some((id, status, owner, session, pws)) => {
                            if owner != s["userId"].as_str().unwrap_or_default()
                                || session.as_deref() != Some(sid)
                                || pws.as_deref() != s["workspaceId"].as_str()
                            {
                                available = false;
                                warnings.push("A saved pipeline reference does not belong to this session.".into());
                            } else {
                                pipeline = Some((id, status));
                            }
                        }
                    }
                }
                sessions.push(project_desk(s, plan.as_ref(), &runs, live.iter().any(|l| l == sid), pending_set.contains(sid), pipeline.as_ref(), available));
            }
            let rank = |s: &Value| match s["state"].as_str().unwrap_or_default() {
                "needs_you" => 0,
                "working" => 1,
                "blocked" => 2,
                "paused" => 3,
                "unknown" => 4,
                "updated" => 5,
                _ => 6,
            };
            sessions.sort_by(|a, b| {
                rank(a).cmp(&rank(b)).then_with(|| {
                    b["updatedAt"].as_str().unwrap_or_default().cmp(a["updatedAt"].as_str().unwrap_or_default())
                })
            });
            let mut seen = HashSet::new();
            warnings.retain(|w| seen.insert(w.clone()));
            Ok(Reply::ok(json!({ "observedAt": now, "total": total, "sessions": sessions, "warnings": warnings })))
        }
        .await,
    )
}

/// The user's sessions with a running turn or worker, and how many turns wait.
pub(crate) fn live_activity(state: &AppState, user: &str) -> HashMap<String, (bool, usize)> {
    // The agent service owns chat reservations. The gateway dispatcher also
    // has a queue, but socket and HTTP chat execution use the service's.
    let mut activity = state
        .agents
        .get()
        .map(|host| host.service.turns.activity_for(user))
        .unwrap_or_default();
    if let Some(manager) = crate::agent_host::live_manager(state) {
        for agent in manager.get_by_user(user) {
            if agent.status() == octipus_agent::agent_manager::AgentStatus::Running
                && !agent.context().companion_briefing
            {
                activity
                    .entry(agent.context().session_id.clone())
                    .or_default()
                    .0 = true;
            }
        }
    }
    activity
}

/// The user's sessions with a request or question that waits for an answer.
/// What could not be read is said in `warnings`.
pub(crate) async fn pending_sessions(
    db: &PgPool,
    user: &str,
    warnings: &mut Vec<&'static str>,
) -> HashSet<String> {
    let mut pending: HashSet<String> =
        match octipus_agent::permissions::PermissionManager::new(db.clone())
            .pending_requests(user)
            .await
        {
            Ok(requests) => requests
                .into_iter()
                .filter_map(|request| request.session_id)
                .collect(),
            Err(err) => {
                tracing::warn!(%err, "Live workspace: pending requests unavailable");
                warnings.push("Pending requests could not be checked.");
                HashSet::new()
            }
        };
    match sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT session_id::text FROM agent_approvals
         WHERE user_id = $1::uuid AND status = 'pending' AND session_id IS NOT NULL",
    )
    .bind(user)
    .fetch_all(db)
    .await
    {
        Ok(ids) => pending.extend(ids),
        Err(err) => {
            tracing::warn!(%err, "Live workspace: pending approvals unavailable");
            warnings.push("Pending approvals could not be checked.");
        }
    }
    pending
}

/// Compact workspace view for the dock. Runtime candidates and pipeline rows
/// both pass the same owner and workspace filter as the session list.
async fn live_desk(state: &AppState, p: &Principal, user: &str, observed_at: &str) -> Out<Reply> {
    let db = state.db()?;
    let (owner, workspace, shared) = binds(p, false);
    let activity = live_activity(state, user);
    let mut warnings = Vec::new();
    let pending = pending_sessions(db, user, &mut warnings).await;
    let ids: Vec<&str> = activity
        .keys()
        .chain(pending.iter())
        .map(String::as_str)
        .collect();
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>, bool)> =
        sqlx::query_as(AssertSqlSafe(format!(
            "WITH active_pipelines AS (
                 SELECT DISTINCT ON (p.session_id) p.session_id, p.id::text, p.status::text,
                     coalesce(p.metadata->'pauseRequested' = 'true'::jsonb, false) AS pausing
                 FROM pipelines p
                 JOIN sessions linked ON linked.id = p.session_id AND linked.user_id = p.user_id
                     AND linked.workspace_id IS NOT DISTINCT FROM p.workspace_id
                 WHERE p.user_id = $2::uuid AND p.status IN ('running', 'awaiting_approval', 'paused')
                 ORDER BY p.session_id, (p.status = 'paused'), p.updated_at DESC, p.id
             )
             SELECT s.id::text, s.title, p.id, p.status, coalesce(p.pausing, false)
             FROM sessions s
             LEFT JOIN active_pipelines p ON p.session_id = s.id
             WHERE ({SCOPED}) AND (s.id::text = ANY($1::text[]) OR p.id IS NOT NULL)
             ORDER BY s.updated_at DESC, s.id"
        )))
        .bind(&ids)
        .bind(owner)
        .bind(workspace)
        .bind(shared)
        .fetch_all(db)
        .await?;
    let sessions: Vec<Value> = rows
        .into_iter()
        .map(|(id, title, pipeline_id, pipeline_state, pausing)| {
            let (running, queued) = activity.get(&id).copied().unwrap_or_default();
            let needs_input = pending.contains(&id) || pipeline_state.as_deref() == Some("awaiting_approval");
            let pipeline = pipeline_id.zip(pipeline_state).map(|(id, status)| {
                json!({ "id": id, "status": status, "pausing": pausing })
            });
            json!({
                "id": id, "title": title.filter(|t| !t.is_empty()).unwrap_or_else(|| "Untitled session".into()),
                "running": running, "queued": queued, "needsInput": needs_input, "pipeline": pipeline,
            })
        })
        .collect();
    Ok(Reply::ok(json!({
        "observedAt": observed_at, "sessions": sessions, "warnings": warnings,
    })))
}

/// `projectDeskSession`.
fn project_desk(
    s: &Value,
    plan: Option<&octipus_agent::work_plan::WorkPlan>,
    runs: &[Value],
    live: bool,
    pending: bool,
    pipeline: Option<&(String, String)>,
    available: bool,
) -> Value {
    use octipus_agent::work_plan::StepStatus;
    let at = |r: &Value| {
        r["completedAt"]
            .as_str()
            .or_else(|| r["createdAt"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let latest = runs.iter().max_by(|a, b| at(a).cmp(&at(b)));
    let step = |status: StepStatus| plan.and_then(|p| p.steps.iter().find(|s| s.status == status));
    let current = step(StepStatus::Working);
    let blocked = step(StepStatus::Blocked);
    let next = step(StepStatus::Pending);
    let done_step = plan.and_then(|p| p.steps.iter().rev().find(|s| s.status == StepStatus::Done));
    let evidence = Evidence {
        session: s["status"].as_str().unwrap_or_default(),
        pending,
        live,
        pipeline: pipeline.map(|p| p.1.as_str()),
        run: latest.and_then(|r| r["status"].as_str()),
        current_step: current.map(|c| c.title.as_str()),
        blocked_step: blocked.map(|b| b.title.as_str()),
    };
    let found = evidence.desk(available);
    let (state, activity) = (found.desk_state(), evidence.text(found));
    let mut events: Vec<Value> = runs
        .iter()
        .take(4)
        .map(|r| {
            let role = r["role"].as_str().unwrap_or_default();
            let text = match r["status"].as_str() {
                Some("completed") => format!("{role} run finished"),
                Some("failed") => format!("{role} run failed"),
                Some("stopped") => format!("{role} run stopped"),
                _ => format!("{role} run started"),
            };
            json!({ "at": at(r), "text": text })
        })
        .collect();
    events.sort_by(|a, b| b["at"].as_str().cmp(&a["at"].as_str()));
    let next = match state {
        "needs_you" => json!("Open the session to review the request and its impact."),
        "paused" => json!("Review the checkpoint when you are ready to continue."),
        _ => next.map_or(Value::Null, |n| json!(n.title)),
    };
    json!({
        "id": s["id"],
        "title": s["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Untitled session"),
        "state": state,
        "activity": activity,
        "outcome": done_step.map_or(Value::Null, |d| json!(format!("Recorded in plan: {}", d.title))),
        "next": next,
        "updatedAt": s["updatedAt"],
        "pipelineId": pipeline.map_or(Value::Null, |p| json!(p.0)),
        "plan": plan.map_or(Value::Null, |p| json!({
            "title": p.title, "revision": p.revision, "updatedAt": p.updated_at,
            "changes": p.history.iter().rev().take(3).map(|c| json!({ "at": c.at, "summary": c.summary })).collect::<Vec<_>>(),
        })),
        "events": events,
    })
}

pub(crate) mod idempotent {
    //! `idempotent(scope, handler)` (src/api/idempotency.ts over
    //! src/core/idempotency.ts `runIdempotent`), on the shared `kv_store`.

    use std::future::Future;
    use std::time::{Duration, Instant};

    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::{IntoResponse, Response};
    use serde_json::{Value, json};
    use sqlx::PgPool;

    use crate::pipeline::{Failure, Reply};

    const IN_PROGRESS_TTL: i64 = 600;
    const RENEW: Duration = Duration::from_secs(150);
    const DONE_TTL: i64 = 86_400;
    const JOIN_WAIT: Duration = Duration::from_secs(20);
    const MAX_KEY: usize = 255;

    fn sha256(s: &str) -> String {
        octipus_security::crypto::sha256_hex(s.as_bytes())
    }

    /// The reply's status and body, read back from the response.
    async fn capture(res: Response) -> (StatusCode, Value) {
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn fails(body: &Value) -> bool {
        body.as_object().is_some_and(|o| {
            o.contains_key("error") || o.get("success") == Some(&Value::Bool(false))
        })
    }

    // A mobile client can retry for hours after a restart. Keep a chat
    // claim as long as a completed answer, even if its heartbeat stops.
    // The short lease tells callers when to check history instead of polling.
    const CHAT_PENDING: &str = "chat_pending";

    async fn lookup(db: &PgPool, key: &str) -> Result<Option<Value>, sqlx::Error> {
        let row: Option<(String, bool)> = sqlx::query_as(
            "SELECT value, coalesce(expires_at <= now() + make_interval(secs => $2::bigint), false)
               FROM kv_store WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())",
        )
        .bind(key)
        .bind(DONE_TTL - IN_PROGRESS_TTL)
        .fetch_optional(db)
        .await?;
        Ok(row.and_then(|(raw, stale)| {
            let mut stored: Value = serde_json::from_str(&raw).ok()?;
            if stale && stored["s"] == CHAT_PENDING {
                stored["s"] = json!("interrupted");
            }
            Some(stored)
        }))
    }

    /// `work`, with its claim on `key` kept alive however long it takes.
    async fn held<T>(db: &PgPool, key: &str, ttl: i64, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        let mut renew = tokio::time::interval(RENEW);
        renew.tick().await;
        loop {
            tokio::select! {
                out = &mut work => return out,
                _ = renew.tick() => {
                    if let Err(err) = octipus_db::kv::expire(db, key, ttl).await {
                        tracing::warn!(%err, "A running request's idempotency claim was not renewed");
                    }
                }
            }
        }
    }

    async fn in_progress(db: &PgPool, k: &str) -> Result<Response, Failure> {
        let meta: Value = octipus_db::kv::get(db, &format!("{k}:meta"))
            .await?
            .and_then(|r| serde_json::from_str(&r).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mut body = meta;
        body["error"] = json!(
            "A request with this Idempotency-Key is still running; retry with the same key for its result"
        );
        body["code"] = json!("idempotency_in_progress");
        body["status"] = json!("in_progress");
        let mut res = Reply::status(StatusCode::CONFLICT, body).into_response();
        res.headers_mut()
            .insert("retry-after", HeaderValue::from_static("5"));
        Ok(res)
    }

    /// Run `handler` once per (user, scope, key); a retry replays its result.
    pub(crate) async fn run<F, Fut>(
        db: &PgPool,
        headers: &HeaderMap,
        user: &str,
        scope: &str,
        fingerprint: &Value,
        handler: F,
    ) -> Result<Response, Failure>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Reply, Failure>>,
    {
        let key = ["idempotency-key", "x-idempotency-key"]
            .iter()
            .find_map(|h| {
                headers
                    .get(*h)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            });
        let Some(key) = key else {
            return handler().await.map(IntoResponse::into_response);
        };
        if key.encode_utf16().count() > MAX_KEY {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("Idempotency-Key is longer than {MAX_KEY} characters"), "code": "idempotency_key_invalid" }),
            )
            .into_response());
        }
        let k = format!("idempotency:{scope}:{user}:{}", sha256(key));
        let print = sha256(&super::canonical(fingerprint));
        let deadline = Instant::now() + JOIN_WAIT;
        let (pending, ttl) = if scope == "chat" {
            (CHAT_PENDING, DONE_TTL)
        } else {
            ("p", IN_PROGRESS_TTL)
        };
        let claim =
            json!({ "s": pending, "t": uuid::Uuid::new_v4().to_string(), "f": print }).to_string();
        loop {
            if octipus_db::kv::set_if_absent(db, &k, &claim, ttl).await? {
                let res = match held(db, &k, ttl, Box::pin(handler())).await {
                    Ok(reply) => reply.into_response(),
                    Err(failure) => {
                        octipus_db::kv::delete(db, &k).await?;
                        return Err(failure);
                    }
                };
                let (status, body) = capture(res).await;
                if status.as_u16() < 400 && !fails(&body) {
                    let done = json!({ "s": "d", "f": print, "v": { "status": status.as_u16(), "body": body } });
                    octipus_db::kv::set(db, &k, &done.to_string(), DONE_TTL).await?;
                } else {
                    octipus_db::kv::delete(db, &k).await?;
                }
                let reply = if status == StatusCode::OK {
                    Reply::ok(body)
                } else {
                    Reply::status(status, body)
                };
                return Ok(reply.into_response());
            }
            if let Some(stored) = lookup(db, &k).await? {
                if stored.get("f").and_then(Value::as_str) != Some(print.as_str()) {
                    return Ok(Reply::status(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        json!({ "error": "This Idempotency-Key was already used for a different request", "code": "idempotency_key_reused" }),
                    )
                    .into_response());
                }
                if stored["s"] == "interrupted" {
                    return Ok(Reply::status(StatusCode::CONFLICT, json!({
                        "error": "The original request stopped reporting progress. Check the conversation before sending it again.",
                        "code": "idempotency_interrupted"
                    })).into_response());
                }
                if stored["s"] == "d" {
                    let v = &stored["v"];
                    let status = v["status"]
                        .as_u64()
                        .and_then(|s| StatusCode::from_u16(u16::try_from(s).ok()?).ok())
                        .unwrap_or(StatusCode::OK);
                    let mut res = Reply::status(status, v["body"].clone()).into_response();
                    res.headers_mut()
                        .insert("idempotent-replayed", HeaderValue::from_static("true"));
                    return Ok(res);
                }
            }
            if Instant::now() >= deadline {
                return in_progress(db, &k).await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_int_is_javascripts() {
        assert_eq!(parse_int("20"), Some(20));
        assert_eq!(parse_int(" 20x"), Some(20));
        assert_eq!(parse_int("-3"), Some(-3));
        assert_eq!(parse_int("abc"), None);
        assert_eq!(parse_int(""), None);
    }

    #[test]
    fn monitor_conditions_match_like_node() {
        use crate::monitor_events::{condition_matches, field};
        let eq = json!({ "operator": "equals", "value": { "b": 1, "a": 2 } });
        assert!(condition_matches(
            &eq,
            Some(&json!({ "a": 2, "b": 1 })),
            None
        ));
        assert!(!condition_matches(&eq, None, None));
        let changed = json!({ "operator": "changed" });
        assert!(!condition_matches(&changed, Some(&json!(1)), None));
        assert!(condition_matches(
            &changed,
            Some(&json!(1)),
            Some(&json!(2))
        ));
        let contains = json!({ "operator": "contains", "value": "ok" });
        assert!(condition_matches(&contains, Some(&json!("is ok")), None));
        let v = json!({ "payload": { "n": 1 } });
        assert_eq!(field(Some(&v), "payload.n"), Some(&json!(1)));
        assert_eq!(field(Some(&v), ""), Some(&v));
        assert_eq!(field(Some(&v), "payload.x"), None);
        let jobs = json!({ "payload": { "jobs": [{ "attempt": 1.0 }] } });
        let selected = field(Some(&jobs), "payload.jobs.0.attempt");
        assert!(condition_matches(
            &json!({"operator": "equals", "value": 1}),
            selected,
            None
        ));
        assert_eq!(field(Some(&jobs), "payload.jobs.00"), None);
    }

    #[test]
    fn cli_model_ids_and_efforts() {
        assert!(valid_cli_model("gpt-5.1/codex@v2"));
        assert!(!valid_cli_model("-x"));
        assert!(!valid_cli_model("a b"));
        let cli = json!({ "extraArgs": ["--effort", "high"] });
        assert_eq!(configured_effort(&cli, "Claude Code"), json!("high"));
        let cli = json!({ "extraArgs": ["--reasoning-effort=low"] });
        assert_eq!(configured_effort(&cli, "Muse Code"), json!("low"));
        assert_eq!(configured_effort(&json!({}), "Codex CLI"), Value::Null);
    }

    #[test]
    fn environments_resolve_like_node() {
        let all = vec![
            json!({ "id": "a", "userId": "u", "workspaceId": null, "enabled": true, "isDefault": true, "roots": ["/w"] }),
            json!({ "id": "b", "userId": "u", "workspaceId": null, "enabled": true, "isDefault": false, "roots": ["/w/p"] }),
            json!({ "id": "c", "userId": "u", "workspaceId": null, "enabled": false, "isDefault": false, "roots": ["/x"] }),
        ];
        let pick =
            |m: Value| environment_for(&all, "u", None, &m).map(|e| e.map(|e| e["id"].clone()));
        assert_eq!(pick(json!({})), Ok(Some(json!("a"))));
        assert_eq!(
            pick(json!({ "projectPath": "/w/p/q" })),
            Ok(Some(json!("b")))
        );
        assert!(pick(json!({ "projectPath": "/x/y" })).is_err());
        assert!(pick(json!({ "executionEnvironmentId": "c" })).is_err());
        assert_eq!(
            pick(json!({ "executionEnvironmentId": "b" })),
            Ok(Some(json!("b")))
        );
        assert_eq!(environment_for(&all, "v", None, &json!({})), Ok(None));
    }

    #[test]
    fn pipeline_autonomy_needs_account_authority_autonomy_and_automatic_background() {
        let env = |id: &str, autonomy: bool, background: &str, authority: &str| {
            json!({ "id": id, "name": "Box", "revision": 4, "userId": "u", "workspaceId": null, "enabled": true,
                    "isDefault": false, "roots": ["/"], "authority": authority, "pipelineAutonomy": autonomy,
                    "background": background })
        };
        let all = vec![
            env("full", true, "automatic", "account"),
            env("tools", true, "automatic", "tools"),
            env("asks", true, "ask", "account"),
            env("off", false, "automatic", "account"),
        ];
        let pick =
            |id: &str| autonomy_in(&all, "u", None, &json!({ "executionEnvironmentId": id }));
        let granted = pick("full").unwrap().unwrap();
        assert_eq!(
            (granted.id.as_str(), granted.name.as_str(), granted.revision),
            ("full", "Box", 4)
        );
        for id in ["tools", "asks", "off"] {
            assert_eq!(pick(id), Ok(None), "{id}");
        }
        // Another account's environment, or none selected, grants nothing;
        // a removed one refuses like Node's throw.
        assert_eq!(
            autonomy_in(
                &all,
                "v",
                None,
                &json!({ "executionEnvironmentId": "full" })
            )
            .map(|e| e.is_some())
            .ok(),
            None
        );
        assert_eq!(autonomy_in(&all, "u", None, &json!({})), Ok(None));
        assert!(pick("gone").is_err());
    }
}
