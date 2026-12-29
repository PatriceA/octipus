//! `/api/agents*`, dark (3j-3b-5d): src/api/routes/agents.ts over the
//! process's [`AgentHost`] (live agents) and the `agents` /
//! `agent_events` tables (history).
//!
//! The dashboard views (`/activity`, `/overview`, `/pulse`, `/roster`,
//! `/triggers`, `/{id}/run`) live in [`super::agents_views`].

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use octipus_agent::agent_manager::{AgentContext, AgentInfo};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notifications::query_map;
use super::sessions::{Session, body_object, find_any, find_scoped, is_shared_workspace, may_act};
use crate::AppState;
use crate::agent_host::{self, AgentHost, WorkerSpec};
use crate::pipeline::{Failure, Principal, Reply, User, Workspace};

/// `Date.toJSON`.
pub(crate) fn iso(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `toISOString` of a timestamptz column.
fn ts(col: &str) -> String {
    format!("to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')")
}

pub(crate) fn host(state: &AppState) -> Result<&Arc<AgentHost>, Failure> {
    state
        .agents
        .get()
        .ok_or_else(|| Failure::internal("agent runtime not built"))
}

#[allow(clippy::unnecessary_wraps)] // the handlers' return type
fn ok(body: Value) -> Result<Reply, Failure> {
    Ok(Reply::ok(body))
}

fn not_authenticated() -> Result<Reply, Failure> {
    ok(json!({ "error": "Not authenticated" }))
}

fn agent_not_found() -> Result<Reply, Failure> {
    ok(json!({ "error": "Agent not found" }))
}

/// `readAgentCompletionReason`.
fn completion_reason(metadata: &Value) -> Option<&'static str> {
    match metadata.get("completionReason").and_then(Value::as_str) {
        Some("iteration_limit") => Some("iteration_limit"),
        Some("time_limit") => Some("time_limit"),
        _ => None,
    }
}

/// `mayReachLive`: the owner (in a space only while a member); an admin
/// only outside spaces.
async fn may_reach_live(db: &PgPool, user: &User, ctx: &AgentContext) -> Result<bool, Failure> {
    let ws = ctx.workspace_id.as_deref();
    let in_space = is_shared_workspace(db, ws).await?;
    if ctx.user_id == user.id {
        let Some(ws) = ws.filter(|_| in_space) else {
            return Ok(true);
        };
        return Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM workspace_members WHERE workspace_id = $1::uuid AND user_id::text = $2)",
        )
        .bind(ws)
        .bind(&user.id)
        .fetch_one(db)
        .await?);
    }
    Ok(user.is_admin && !in_space)
}

/// A live agent the user may reach.
async fn reachable(
    state: &AppState,
    user: &User,
    id: &str,
) -> Result<Option<Arc<octipus_agent::agent_manager::AgentHandle>>, Failure> {
    let Some(h) = host(state)?.manager().get(id) else {
        return Ok(None);
    };
    Ok(may_reach_live(state.db()?, user, &h.context())
        .await?
        .then_some(h))
}

/// One `list()` entry.
fn info_json(a: &AgentInfo) -> Value {
    let mut o = json!({
        "id": a.id, "sessionId": a.session_id, "userId": a.user_id, "topic": a.topic,
        "model": a.model, "role": a.role, "status": a.status, "createdAt": iso(a.created_at),
        "durationMs": a.duration_ms, "totalTokens": a.total_tokens, "iteration": a.iteration,
    });
    if let (Some(t), Some(m)) = (a.completed_at, o.as_object_mut()) {
        m.insert("completedAt".into(), json!(iso(t)));
    }
    o
}

/// One `agents` row as json text (`AgentRecord` fields the routes read).
fn row_json() -> String {
    format!(
        "json_build_object('id', a.id, 'sessionId', a.session_id, 'userId', a.user_id, 'topic', a.topic,
          'model', a.model, 'role', a.role, 'status', a.status, 'createdAt', {},
          'iteration', coalesce(a.iterations, 0), 'durationMs', a.duration_ms, 'totalTokens', a.total_tokens,
          'error', a.error, 'completedAt', {}, 'metadata', coalesce(a.metadata, '{{}}'::jsonb))::text",
        ts("a.created_at"),
        ts("a.completed_at")
    )
}

/// `scope.own(agents, { byId })` of a principal: `$1` owner (null for an
/// admin's by-id read), `$2` workspace, `$3` space scope.
const OWN: &str = "($1::text IS NULL OR a.user_id::text = $1) AND CASE WHEN $3::boolean
    THEN a.workspace_id = $2::uuid
    ELSE ($2::uuid IS NULL OR a.workspace_id = $2::uuid OR a.workspace_id IS NULL)
      AND (a.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = a.workspace_id AND pw.kind = 'personal')) END";

fn own_binds(p: &Principal, by_id: bool) -> (Option<String>, Option<String>, bool) {
    let user = p.user.as_ref();
    match &p.workspace {
        Some(Workspace::Shared { id, .. }) => (user.map(|u| u.id.clone()), Some(id.clone()), true),
        ws => (
            user.filter(|u| !(by_id && u.is_admin))
                .map(|u| u.id.clone()),
            match ws {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            },
            false,
        ),
    }
}

fn parse_rows(rows: &[String]) -> Result<Vec<Value>, Failure> {
    rows.iter()
        .map(|r| serde_json::from_str(r).map_err(|e| Failure::internal(e.to_string())))
        .collect()
}

/// `contentRepos(principal).agents.findById(id)`; and, outside a space, the
/// caller's own agent in any of their personal workspaces: its page opens
/// from any.
async fn find_row(db: &PgPool, p: &Principal, id: &str) -> Result<Option<Value>, Failure> {
    let (owner, ws, space) = own_binds(p, true);
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM agents a WHERE a.id = $4 AND (({OWN}) OR (NOT $3::boolean AND a.user_id::text = $5 AND {})) LIMIT 1",
        row_json(),
        octipus_rag::workspace_rule("a.workspace_id", "NULL")
    )))
    .bind(owner)
    .bind(ws)
    .bind(space)
    .bind(id)
    .bind(p.user.as_ref().map(|u| u.id.as_str()))
    .fetch_optional(db)
    .await?;
    row.map(|r| serde_json::from_str(&r).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

/// The page of history (`listOwn`, `listAllAdmin`, `findBySessions`) and its total.
async fn history(
    db: &PgPool,
    p: &Principal,
    user: &User,
    sessions: Option<&[String]>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<Value>, i64), sqlx::Error> {
    let admin_all = sessions.is_none()
        && user.is_admin
        && !matches!(p.workspace, Some(Workspace::Shared { .. }));
    let (owner, ws, space) = own_binds(p, sessions.is_some());
    let filter = if admin_all {
        // `notInSharedWorkspace`.
        "($1::text IS NULL OR TRUE) AND ($2::uuid IS NULL OR TRUE) AND ($3::boolean OR TRUE)
         AND (a.workspace_id IS NULL OR NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.id = a.workspace_id AND w.kind = 'shared'))"
            .to_owned()
    } else if sessions.is_some() {
        format!(
            "a.session_id::text = ANY($4) AND coalesce(a.metadata->>'companionBriefing','false') <> 'true' AND {OWN}"
        )
    } else {
        OWN.to_owned()
    };
    let ids: Vec<String> = sessions.map(<[String]>::to_vec).unwrap_or_default();
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM agents a WHERE ($4::text[] IS NOT NULL) AND {filter}
         ORDER BY a.created_at DESC LIMIT $5 OFFSET $6",
        row_json()
    )))
    .bind(&owner)
    .bind(&ws)
    .bind(space)
    .bind(&ids)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let total: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM agents a WHERE ($4::text[] IS NOT NULL) AND {filter}"
    )))
    .bind(&owner)
    .bind(&ws)
    .bind(space)
    .bind(&ids)
    .fetch_one(db)
    .await?;
    let rows = rows
        .iter()
        .filter_map(|r| serde_json::from_str(r).ok())
        .collect();
    Ok((rows, total))
}

fn int_param(v: Option<&String>) -> Option<i64> {
    // `Number.parseInt`: leading digits.
    let s = v?.trim();
    let (sign, digits) = s.strip_prefix('-').map_or((1, s), |d| (-1, d));
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|n| n * sign)
}

/// Channels whose sibling sessions share one agent list.
const AGGREGATED_CHANNELS: [&str; 6] = [
    "telegram",
    "slack",
    "mattermost",
    "whatsapp",
    "teams",
    "discord",
];

/// `GET /api/agents`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    let q = query_map(raw.as_deref());
    let db = state.db()?;
    let manager = host(&state)?.manager();
    let mut live = Vec::new();
    // Asked once for each space, and whether the agent is the user's own.
    let mut known: HashMap<(Option<String>, bool), bool> = HashMap::new();
    for a in manager.list() {
        let Some(h) = manager.get(&a.id) else {
            continue;
        };
        let ctx = h.context();
        if ctx.companion_briefing {
            continue;
        }
        let key = (ctx.workspace_id.clone(), ctx.user_id == user.id);
        let may = match known.get(&key) {
            Some(may) => *may,
            None => may_reach_live(db, user, &ctx).await?,
        };
        known.insert(key, may);
        if may {
            live.push(a);
        }
    }
    let session_id = q.get("sessionId").filter(|s| !s.is_empty());
    let default_limit = if session_id.is_some() { 200 } else { 50 };
    let limit = int_param(q.get("limit"))
        .filter(|n| *n != 0)
        .unwrap_or(default_limit)
        .clamp(1, 200);
    let offset = int_param(q.get("offset")).unwrap_or(0).max(0);
    let first_page = offset == 0;
    let mut allowed: Option<Vec<String>> = None;
    if let Some(sid) = session_id {
        let Some(session) = find_scoped(db, &p, sid).await? else {
            return ok(
                json!({ "agents": [], "total": 0, "limit": limit, "offset": offset, "hasMore": false }),
            );
        };
        let s = &session.0;
        let channel = s["channelType"].as_str().unwrap_or_default();
        let ids = if AGGREGATED_CHANNELS.contains(&channel) && s["groupChannelId"].is_null() {
            sqlx::query_scalar::<_, String>(
                "SELECT id::text FROM sessions WHERE user_id = $1::uuid AND channel_type = $2 AND channel_id = $3",
            )
            .bind(session.user_id())
            .bind(channel)
            .bind(s["channelId"].as_str().unwrap_or_default())
            .fetch_all(db)
            .await?
        } else {
            vec![sid.clone()]
        };
        live.retain(|a| ids.contains(&a.session_id));
        allowed = Some(ids);
    }
    let live_json: Vec<Value> = live.iter().map(info_json).collect();
    match history(db, &p, user, allowed.as_deref(), limit, offset).await {
        Ok((rows, total)) => {
            let page = i64::try_from(rows.len()).unwrap_or(i64::MAX);
            let historical = rows
                .into_iter()
                .filter(|r| !live.iter().any(|a| r["id"].as_str() == Some(a.id.as_str())))
                .map(|mut r| {
                    let reason = completion_reason(&r["metadata"]);
                    if let Some(m) = r.as_object_mut() {
                        m.remove("metadata");
                        if let Some(reason) = reason {
                            m.insert("completionReason".into(), json!(reason));
                        }
                    }
                    r
                });
            let agents: Vec<Value> = if first_page {
                live_json.into_iter().chain(historical).collect()
            } else {
                historical.collect()
            };
            ok(json!({
                "agents": agents, "total": total, "limit": limit, "offset": offset,
                "hasMore": offset + page < total,
            }))
        }
        Err(err) => {
            tracing::error!(%err, "Failed to fetch agent history from DB");
            let total = live_json.len();
            ok(json!({
                "agents": if first_page { live_json } else { vec![] },
                "total": total, "limit": limit, "offset": offset, "hasMore": false,
            }))
        }
    }
}

/// `GET /api/agents/{id}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    if let Some(h) = host(&state)?.manager().get(&id) {
        let ctx = h.context();
        if !may_reach_live(state.db()?, user, &ctx).await? {
            return agent_not_found();
        }
        let info = host(&state)?
            .manager()
            .list()
            .into_iter()
            .find(|a| a.id == id);
        let mut o = json!({
            "id": ctx.id, "sessionId": ctx.session_id, "userId": ctx.user_id, "topic": ctx.topic,
            "model": ctx.model, "status": h.status(), "iteration": h.iteration(),
            "createdAt": iso(ctx.created_at), "durationMs": info.map_or(0, |i| i.duration_ms),
            "totalTokens": h.total_tokens(),
            // ponytail: the live context's metadata is not kept in Rust; Node's
            // REST spawn shows `{}` too.
            "metadata": {},
        });
        if let (Some(t), Some(m)) = (ctx.completed_at, o.as_object_mut()) {
            m.insert("completedAt".into(), json!(iso(t)));
        }
        return ok(o);
    }
    let Some(mut row) = find_row(state.db()?, &p, &id).await? else {
        return agent_not_found();
    };
    if let Some(m) = row.as_object_mut() {
        // Node's history branch (src/api/routes/agents.ts:300) has no `role`;
        // the list (`history`) does. Found by the Phase 6 soak.
        m.remove("role");
        if let Some(reason) = completion_reason(&m["metadata"]) {
            m.insert("completionReason".into(), json!(reason));
        }
    }
    ok(row)
}

/// `t.Object({ ... })` string fields of a body.
fn string_field<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None if !required => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// `POST /api/agents` (idempotent `agents.spawn`).
pub(crate) async fn spawn(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let b = body_object(&body)?;
    let session_id = string_field(&b, "sessionId", true)?
        .unwrap_or_default()
        .to_owned();
    let topic = string_field(&b, "topic", false)?.map(str::to_owned);
    let model = string_field(&b, "model", false)?.map(str::to_owned);
    let system_prompt = string_field(&b, "systemPrompt", false)?.map(str::to_owned);
    let message = string_field(&b, "message", false)?.map(str::to_owned);
    let Some(user) = p.user.clone() else {
        return not_authenticated().map(IntoResponse::into_response);
    };
    let db = state.db()?.clone();
    let fingerprint = Value::Object(b.clone());
    super::sessions::idempotent::run(
        &db,
        &headers,
        &user.id,
        "agents.spawn",
        &fingerprint,
        || {
            spawn_inner(
                &state,
                &db,
                &user,
                &session_id,
                topic.as_deref(),
                model.as_deref(),
                system_prompt.clone(),
                message.clone(),
            )
        },
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // the body's fields, one each
async fn spawn_inner(
    state: &Arc<AppState>,
    db: &PgPool,
    user: &User,
    session_id: &str,
    topic: Option<&str>,
    model: Option<&str>,
    system_prompt: Option<String>,
    message: Option<String>,
) -> Result<Reply, Failure> {
    let session: Option<Session> = find_any(db, session_id).await?;
    if !may_act(session.as_ref(), &user.id) {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Session not found" }),
        ));
    }
    let workspace = session
        .as_ref()
        .and_then(|s| s.workspace_id().map(str::to_owned));
    // ponytail: a space session's agent scope (`resolveAgentScope`: role,
    // archive, sponsor) is not ported; a space session is refused as Node
    // refuses a role that may not run agents.
    if is_shared_workspace(db, workspace.as_deref()).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Your role in this space cannot run the agent", "code": "forbidden" }),
        ));
    }
    let registry = octipus_models::registry::ModelRegistry::new(db.clone());
    let row = if let Some(name) = model {
        let who = octipus_models::resolve::Requester {
            user_id: Some(&user.id),
            in_space: false,
            space_role: None,
            sponsor: None,
            workspace: None,
            role: None,
        };
        match octipus_models::resolve::resolve_by_name(&registry, &|_| false, who, &user.id, name)
            .await?
        {
            Some(row) => Some(row),
            None => {
                return Ok(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Model '{name}' is not available") }),
                ));
            }
        }
    } else {
        None
    };
    let (row, topic) = if let Some(row) = row {
        (row, topic.unwrap_or("general").to_owned())
    } else {
        let routed = match agent_host::route(
            db,
            &user.id,
            topic.unwrap_or_default(),
            None,
            workspace.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => return Ok(Reply::ok(json!({ "error": e }))),
        };
        let topic = routed["topic"].as_str().unwrap_or("general").to_owned();
        let Some(name) = routed["modelName"].as_str() else {
            return Ok(Reply::ok(
                json!({ "error": "No model configured. Please add one in the Models page." }),
            ));
        };
        match registry.get_model(name).await? {
            Some(mut row) => {
                row.from_workspace = routed["source"] == "workspace";
                (row, topic)
            }
            None => {
                return Ok(Reply::ok(json!({
                    "error": format!("Model '{name}' is not registered or is disabled")
                })));
            }
        }
    };
    let h = host(state)?;
    // The caller's own task in their own session: the context hooks run
    // against it as for any agent start, before the spawn; their block goes
    // before the message. A refused spawn closes their record.
    let hooks = match &message {
        Some(query) => {
            crate::context_turns::context_for_agent_start(
                state,
                crate::context_turns::Start {
                    event: "worker_start",
                    user_id: user.id.clone(),
                    workspace_id: workspace.clone(),
                    session_id: session_id.to_owned(),
                    query: query.clone(),
                    role: Some("general".into()),
                    channel: Some("api".into()),
                    access_on_start: true,
                },
            )
            .await
        }
        None => crate::context_turns::Outcome::default(),
    };
    let handle = match h
        .spawn_worker(WorkerSpec {
            session_id: session_id.to_owned(),
            user_id: user.id.clone(),
            workspace_id: workspace,
            topic,
            row,
            system_prompt,
            asked: crate::turn_tools::Asked::Nobody,
        })
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            if let Some(turn) = hooks.turn {
                turn.finish_later(db, None, None, "error");
            }
            return Ok(Reply::ok(json!({ "error": e })));
        }
    };
    let ctx = handle.context();
    let reply = json!({
        "id": ctx.id, "sessionId": ctx.session_id, "topic": ctx.topic,
        "model": ctx.model, "status": handle.status(),
    });
    if let Some(message) = message {
        h.run_worker_with(handle, message, hooks).await;
    }
    Ok(Reply::ok(reply))
}

/// `POST /api/agents/{id}/message`.
pub(crate) async fn message(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let text = string_field(&b, "message", true)?
        .unwrap_or_default()
        .to_owned();
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    let Some(h) = reachable(&state, user, &id).await? else {
        return agent_not_found();
    };
    let ctx = h.context();
    if is_shared_workspace(state.db()?, ctx.workspace_id.as_deref()).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Your role in this space cannot run the agent, the space is archived, or its sponsor no longer pays for this agent" }),
        ));
    }
    if !AgentHost::may_run(&h) || !host(&state)?.has_worker(&id) {
        // A root agent has no REST loop here: Node's would run it again.
        // ponytail: answered busy until root agents keep their loop.
        return ok(json!({ "error": "Agent is busy" }));
    }
    if !h.keep() {
        return agent_not_found();
    }
    // The owner's new task: their context hooks run against it, in the
    // agent's session; never for an admin reaching another user's agent.
    let hooks = if user.id == ctx.user_id {
        crate::context_turns::context_for_agent_start(
            &state,
            crate::context_turns::Start {
                event: "worker_start",
                user_id: ctx.user_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                session_id: ctx.session_id.clone(),
                query: text.clone(),
                role: Some(ctx.role.clone()),
                channel: Some("api".into()),
                access_on_start: true,
            },
        )
        .await
    } else {
        crate::context_turns::Outcome::default()
    };
    // The hooks took time: another message may have started the agent meanwhile.
    if !AgentHost::may_run(&h) {
        if let Some(turn) = hooks.turn {
            turn.finish_later(state.db()?, Some(id), None, "error");
        }
        return ok(json!({ "error": "Agent is busy" }));
    }
    host(&state)?.run_worker_with(h, text, hooks).await;
    ok(json!({ "status": "processing" }))
}

/// `POST /api/agents/{id}/stop`.
pub(crate) async fn stop(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    let Some(h) = reachable(&state, user, &id).await? else {
        return agent_not_found();
    };
    let ctx = h.context();
    // ponytail: no Companion owner-stop record and no queued-turn drop; they
    // come with the gateway cutover (c9764a53) that owns `/stop`.
    let stopped = host(&state)?
        .manager()
        .stop_session(&ctx.session_id, Some(&user.id));
    ok(json!({ "stopped": stopped > 0 }))
}

/// `DELETE /api/agents/{id}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    if reachable(&state, user, &id).await?.is_none() {
        return agent_not_found();
    }
    let h = host(&state)?;
    let removed = h.manager().remove(&id);
    h.forget(&id);
    ok(json!({ "removed": removed }))
}

/// A cursor from here on is a time in microseconds: it is from an answer out
/// of memory. The agent may be forgotten by the next question.
const LIVE_CURSORS: i64 = 1_000_000_000_000_000;

/// `GET /api/agents/{id}/events`.
pub(crate) async fn events(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let persisted = match q.get("source").map(String::as_str) {
        None | Some("live") => false,
        Some("persisted") => true,
        Some(_) => return Err(Failure::Validation("query".into())),
    };
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    let after = int_param(q.get("after")).filter(|n| *n > 0).unwrap_or(0);
    let live = host(&state)?.manager().get(&id);
    if let Some(h) = live.filter(|_| !persisted) {
        if !may_reach_live(state.db()?, user, &h.context()).await? {
            return agent_not_found();
        }
        let buffered = host(&state)?
            .manager()
            .events(&id, u64::try_from(after).unwrap_or(0));
        let next = buffered.last().map_or(json!(after), |b| json!(b.seq));
        let events: Vec<Value> = buffered
            .iter()
            .map(|b| {
                json!({
                    "seq": b.seq, "type": b.event.kind.as_str(), "agentId": b.event.agent_id,
                    "data": b.event.data, "timestamp": iso(b.event.timestamp),
                })
            })
            .collect();
        return ok(
            json!({ "source": "live", "nextCursor": next, "hasMore": false, "events": events }),
        );
    }
    let db = state.db()?;
    if find_row(db, &p, &id).await?.is_none() {
        return agent_not_found();
    }
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('seq', e.id, 'type', e.type, 'agentId', e.agent_id, 'data', e.data,
           'timestamp', {})::text
         FROM agent_events e WHERE e.agent_id = $1 AND CASE WHEN $2::bigint < {LIVE_CURSORS} THEN e.id > $2
           ELSE e.created_at > 'epoch'::timestamptz + $2 * interval '1 microsecond' END
         ORDER BY e.id ASC LIMIT 200",
        ts("e.created_at")
    )))
    .bind(&id)
    .bind(after)
    .fetch_all(db)
    .await?;
    let events = parse_rows(&rows)?;
    let next = events.last().map_or(json!(after), |e| e["seq"].clone());
    ok(json!({
        "source": "persisted", "nextCursor": next, "hasMore": events.len() == 200, "events": events,
    }))
}

/// `POST /api/agents/route`.
pub(crate) async fn route(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let message = string_field(&b, "message", true)?.unwrap_or_default();
    let preferred = string_field(&b, "preferredModel", false)?;
    let Some(user) = p.user.as_ref() else {
        return not_authenticated();
    };
    let workspace = match &p.workspace {
        Some(crate::pipeline::Workspace::Personal { id }) => Some(id.as_str()),
        _ => None,
    };
    match agent_host::route(state.db()?, &user.id, message, preferred, workspace).await {
        Ok(decision) => ok(decision),
        Err(e) => ok(json!({ "error": e })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_int_like_node() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(int_param(s("20").as_ref()), Some(20));
        assert_eq!(int_param(s("12abc").as_ref()), Some(12));
        assert_eq!(int_param(s("-3").as_ref()), Some(-3));
        assert_eq!(int_param(s("x").as_ref()), None);
        assert_eq!(int_param(None), None);
    }

    #[test]
    fn completion_reason_reads_known_values() {
        assert_eq!(
            completion_reason(&json!({"completionReason": "time_limit"})),
            Some("time_limit")
        );
        assert_eq!(completion_reason(&json!({"completionReason": "x"})), None);
    }
}
