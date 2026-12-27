//! The read-only `/api/agents` dashboard views (src/api/routes/agents.ts):
//! `/overview` and `/pulse` (src/core/mission-control.ts), `/roster`
//! (src/core/roster.ts), `/triggers` (src/core/triggers-overview.ts),
//! `/{id}/run` (src/core/run-detail.ts, src/core/run-outcome.ts) and
//! `/activity` (src/core/agent/activity-tools.ts).
//!
//! Rows go through the principal's scopes as Node's repositories do:
//! `contentRepos` (a space scope, else the personal one) for agents and
//! sessions, `scopedRepos` (the personal door, a 500 for a space principal)
//! for hooks, monitors, goals and pipelines. A live run's status comes from
//! this process's agent manager, a finished one's from its row.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use chrono::{DateTime, Local, NaiveTime, SecondsFormat, TimeZone, Utc};
use octipus_agent::agent_manager::{AgentInfo, AgentManager, AgentStatus};
use octipus_agent::permissions::PermissionManager;
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use octipus_tools::cli_agent::command::redacted_command;
use octipus_tools::credential_redaction::redact_credential_data;
use regex::Regex;
use serde_json::{Map, Value, json};
// Every dynamic SQL string below interpolates only the constants of this module.
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::rows;
use super::notifications::query_map;
use super::sessions::{Session, find_any, find_scoped};
use crate::AppState;
use crate::agent_host::live_manager;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, User, Workspace};

/// `MISSION_RUNS_LIMIT`: runs listed; a busy day past this shows its newest.
const MISSION_RUNS_LIMIT: i64 = 200;
const UPCOMING_LIMIT: usize = 8;
/// `ROOT_ROLE`.
const ROOT_ROLE: &str = "general";
/// `ANSWER_LIMIT` of run-outcome.ts (UTF-16 units).
const ANSWER_LIMIT: usize = 4_000;
/// Companion briefings are internal: never listed.
const NOT_BRIEFING: &str = "coalesce(a.metadata->>'companionBriefing','false') <> 'true'";
const TASK_STATE_BOUNDARY: &str = "task_state stores task/output records, not the complete execution history. collect_children collects live run-local handles; use this tool for historical diagnostics.";
const REDACTION_FAILED: &str = "Agent history unavailable; credential redaction must succeed before diagnostics can be returned";

/// `toISOString` of a timestamptz column.
fn ts(col: &str) -> String {
    format!("to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')")
}

fn iso<Tz: TimeZone>(at: &DateTime<Tz>) -> String {
    at.with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `startOfToday`: midnight today in the server's timezone.
fn start_of_today<Tz: TimeZone>(now: &DateTime<Tz>) -> DateTime<Utc> {
    let midnight = now.date_naive().and_time(NaiveTime::MIN);
    now.timezone()
        .from_local_datetime(&midnight)
        .earliest()
        .map_or_else(|| now.with_timezone(&Utc), |d| d.with_timezone(&Utc))
}

/// Epoch milliseconds of an ISO timestamp.
fn ms(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `x ?? null`.
fn or_null(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

/// `scopedRepos(principal)` throws for a space principal: Node's 500.
fn personal_door() -> Reply {
    Reply::status(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "Personal repositories reached with a space principal; use contentRepos(principal)" }),
    )
}

/// The authenticated caller and where the request acts.
struct Caller<'a> {
    user: &'a User,
    ws: Option<&'a str>,
    space: bool,
}

fn caller(p: &Principal) -> Option<Caller<'_>> {
    let user = p.user.as_ref()?;
    let (ws, space) = match &p.workspace {
        Some(Workspace::Shared { id, .. }) => (Some(id.as_str()), true),
        Some(Workspace::Personal { id }) => (Some(id.as_str()), false),
        None => (None, false),
    };
    Some(Caller { user, ws, space })
}

/// `workspaceFilter(principal, col)` with the workspace at `$w`.
fn ws_filter(col: &str, w: usize) -> String {
    format!(
        "(${w}::uuid IS NULL OR {col} = ${w}::uuid OR {col} IS NULL)
         AND ({col} IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {col} AND pw.kind = 'personal'))"
    )
}

/// `scope.own(t, { byId })` of `contentRepos`: in a space the member's rows
/// there; personally the caller's (any owner's for `$4`, an admin's by-id
/// read) in the request's workspace or none, never a space's. Binds `$1`
/// user, `$2` workspace, `$3` space, `$4` skip owner.
fn own(t: &str) -> String {
    format!(
        "CASE WHEN $3 THEN {t}.workspace_id = $2::uuid AND {t}.user_id::text = $1
         ELSE ($4 OR {t}.user_id::text = $1) AND {} END",
        ws_filter(&format!("{t}.workspace_id"), 2)
    )
}

/// One agents row, jsonb (callers rebuild the shape they answer).
fn agent_json(a: &str) -> String {
    format!(
        "jsonb_build_object('id', {a}.id, 'sessionId', {a}.session_id, 'role', {a}.role, 'model', {a}.model,
          'topic', {a}.topic, 'status', {a}.status, 'durationMs', {a}.duration_ms, 'totalTokens', {a}.total_tokens,
          'error', {a}.error, 'toolCalls', {a}.tool_calls, 'metadata', {a}.metadata,
          'parentAgentId', {a}.parent_agent_id, 'swarmNodeId', {a}.swarm_node_id, 'origin', {a}.origin,
          'createdAt', {}, 'completedAt', {})",
        ts(&format!("{a}.created_at")),
        ts(&format!("{a}.completed_at"))
    )
}

/// `contentRepos(principal).agents.findById`.
async fn find_agent(db: &PgPool, c: &Caller<'_>, id: &str) -> Result<Option<Value>, Failure> {
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {}::text FROM agents a WHERE a.id = $5 AND {} LIMIT 1",
        agent_json("a"),
        own("a")
    )))
    .bind(&c.user.id)
    .bind(c.ws)
    .bind(c.space)
    .bind(c.user.is_admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `agents.listOwnSince(since, limit)`: newest first, with the session title.
async fn list_own_since(db: &PgPool, c: &Caller<'_>, since: &str) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT ({} || jsonb_build_object('sessionTitle', s.title))::text
         FROM agents a LEFT JOIN sessions s ON s.id = a.session_id
         WHERE {} AND a.created_at >= $5::timestamptz AND {NOT_BRIEFING}
         ORDER BY a.created_at DESC LIMIT $6",
        agent_json("a"),
        own("a")
    )))
    .bind(&c.user.id)
    .bind(c.ws)
    .bind(c.space)
    .bind(false)
    .bind(since)
    .bind(MISSION_RUNS_LIMIT)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

/// `agents.costByAgent`: the caller's own priced requests per agent.
async fn cost_by_agent(
    db: &PgPool,
    user: &str,
    ids: &[String],
) -> Result<HashMap<String, f64>, Failure> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let got: Vec<(Option<String>, f64)> = sqlx::query_as(
        "SELECT agent_id, coalesce(sum(total_cost), 0)::float8 FROM cost_log
         WHERE agent_id = ANY($1) AND user_id::text = $2 GROUP BY agent_id",
    )
    .bind(ids)
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(got
        .into_iter()
        .filter_map(|(id, cost)| Some((id?, cost)))
        .collect())
}

/// `hooks.listOwn` (personal door): newest first.
async fn hooks_own(db: &PgPool, c: &Caller<'_>) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM hooks h WHERE h.user_id::text = $1 AND {} ORDER BY h.created_at DESC",
        hook_json(),
        ws_filter("h.workspace_id", 2)
    )))
    .bind(&c.user.id)
    .bind(c.ws)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

fn hook_json() -> String {
    format!(
        "json_build_object('id', h.id, 'name', h.name, 'trigger', h.trigger, 'action', h.action,
          'isEnabled', h.is_enabled, 'triggerConfig', h.trigger_config, 'nextRunAt', {},
          'lastExecutedAt', {}, 'lastError', h.last_error, 'createdAt', {})::text",
        ts("h.next_run_at"),
        ts("h.last_executed_at"),
        ts("h.created_at")
    )
}

/// `hooks.heartbeatChecksSince`: oldest first.
async fn checks_since(
    db: &PgPool,
    user: &str,
    ids: &[String],
    since: &str,
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('hookId', c.hook_id, 'checkedAt', {}, 'ran', c.ran, 'reason', c.reason,
           'readyTasks', c.ready_tasks)::text
         FROM heartbeat_checks c WHERE c.hook_id::text = ANY($1) AND c.user_id::text = $2
           AND c.checked_at >= $3::timestamptz ORDER BY c.checked_at LIMIT 2000",
        ts("c.checked_at")
    )))
    .bind(ids)
    .bind(user)
    .bind(since)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

/// `hooks.companionGoalsOwn(limit)`: newest change first.
async fn goals_own(db: &PgPool, c: &Caller<'_>, limit: i64) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', g.id, 'title', g.title, 'state', g.state, 'updatedAt', {})::text
         FROM companion_goals g WHERE g.user_id::text = $1 AND {} ORDER BY g.updated_at DESC LIMIT $3",
        ts("g.updated_at"),
        ws_filter("g.workspace_id", 2)
    )))
    .bind(&c.user.id)
    .bind(c.ws)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

fn ids_of(list: &[Value], key: &str) -> Vec<String> {
    list.iter()
        .filter_map(|v| s(v, key).map(str::to_owned))
        .collect()
}

/// The live worker's status, else the stored one.
fn live_status(m: Option<&AgentManager>, id: &str, stored: &Value) -> Value {
    m.and_then(|m| m.get(id))
        .map_or_else(|| stored.clone(), |h| json!(h.status()))
}

/// `readAgentCompletionReason(metadata) ?? null`.
fn completion_reason(metadata: &Value) -> Value {
    match s(metadata, "completionReason") {
        Some(r @ ("iteration_limit" | "time_limit")) => json!(r),
        _ => Value::Null,
    }
}

fn cost_json(cost: Option<f64>) -> Value {
    cost.map_or(Value::Null, js::number)
}

// ── /overview, /pulse ────────────────────────────────────────────────────

/// `toRun`.
fn to_run(m: Option<&AgentManager>, infos: &[AgentInfo], row: &Value, cost: Option<f64>) -> Value {
    let id = s(row, "id").unwrap_or_default();
    let info = infos.iter().find(|i| i.id == id);
    json!({
        "id": id,
        "sessionId": or_null(row, "sessionId"),
        "role": or_null(row, "role"),
        "model": or_null(row, "model"),
        "status": live_status(m, id, &row["status"]),
        "root": row["metadata"]["root"] == json!(true),
        "parentAgentId": or_null(row, "parentAgentId"),
        "origin": or_null(row, "origin"),
        "title": or_null(row, "sessionTitle"),
        "createdAt": or_null(row, "createdAt"),
        "completedAt": or_null(row, "completedAt"),
        "durationMs": info.map_or_else(|| or_null(row, "durationMs"), |i| json!(i.duration_ms)),
        "totalTokens": info.map_or_else(
            || row.get("totalTokens").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
            |i| json!(i.total_tokens),
        ),
        "costUsd": cost_json(cost),
        "error": or_null(row, "error"),
        "completionReason": completion_reason(&row["metadata"]),
    })
}

/// What waits on the user: approvals and permission requests, as the web app's
/// banner lists them. `null` when they cannot be read.
async fn pending_approvals(state: &AppState, db: &PgPool, user: &str) -> Value {
    match PermissionManager::new(db.clone())
        .pending_requests(user)
        .await
    {
        Ok(requests) => json!(requests.len() + state.approvals.pending(Some(user)).len()),
        Err(err) => {
            tracing::warn!(%err, "the waiting permission requests could not be read");
            Value::Null
        }
    }
}

/// `GET /api/agents/overview` (`readMissionControl`).
pub(crate) async fn overview(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    if c.space {
        return Ok(personal_door());
    }
    let db = state.db()?;
    let m = live_manager(&state);
    let infos = m.as_ref().map(AgentManager::list).unwrap_or_default();
    let since = iso(&start_of_today(&Local::now()));
    let mut list = list_own_since(db, &c, &since).await?;
    // A run still going that started before midnight belongs on today's board.
    let listed: HashSet<String> = ids_of(&list, "id").into_iter().collect();
    for a in infos.iter().filter(|a| {
        a.user_id == c.user.id && !listed.contains(&a.id) && a.status == AgentStatus::Running
    }) {
        if let Some(mut row) = find_agent(db, &c, &a.id).await? {
            row["sessionTitle"] = Value::Null;
            list.push(row);
        }
    }
    let costs = cost_by_agent(db, &c.user.id, &ids_of(&list, "id")).await?;
    let spend: f64 = sqlx::query_scalar(
        "SELECT coalesce(sum(total_cost), 0)::float8 FROM cost_log
         WHERE user_id::text = $1 AND created_at >= $2::timestamptz",
    )
    .bind(&c.user.id)
    .bind(&since)
    .fetch_one(db)
    .await?;
    let hooks = hooks_own(db, &c).await?;

    let runs: Vec<Value> = list
        .iter()
        .map(|r| {
            let cost = s(r, "id").and_then(|id| costs.get(id).copied());
            to_run(m.as_ref(), &infos, r, cost)
        })
        .collect();
    let mut by_source = Map::new();
    for run in &runs {
        let key = s(&run["origin"], "source").unwrap_or("unknown").to_owned();
        let n = by_source.get(&key).and_then(Value::as_u64).unwrap_or(0);
        by_source.insert(key, json!(n + 1));
    }
    let count = |status: &str| runs.iter().filter(|r| r["status"] == status).count();
    let mut upcoming: Vec<Value> = hooks
        .iter()
        .filter(|h| {
            h["isEnabled"] == json!(true)
                && matches!(s(h, "trigger"), Some("schedule" | "heartbeat"))
        })
        .map(|h| {
            let config = &h["triggerConfig"];
            json!({
                "hookId": or_null(h, "id"),
                "name": or_null(h, "name"),
                "kind": or_null(h, "trigger"),
                "role": s(config, "role").map_or(Value::Null, Value::from),
                "nextRunAt": or_null(h, "nextRunAt"),
                "everyMinutes": config.get("intervalMinutes").filter(|v| v.is_number()).cloned().unwrap_or(Value::Null),
                "lastError": or_null(h, "lastError"),
            })
        })
        .collect();
    // Dated runs first, soonest first; heartbeats (checked every tick) after.
    upcoming.sort_by(|a, b| {
        s(a, "nextRunAt")
            .unwrap_or("9999")
            .cmp(s(b, "nextRunAt").unwrap_or("9999"))
    });
    upcoming.truncate(UPCOMING_LIMIT);
    Ok(Reply::ok(json!({
        "since": since,
        "counts": {
            "live": count("running"),
            "today": runs.len(),
            "failedToday": count("failed"),
            "bySource": by_source,
        },
        "runs": runs,
        "spendTodayUsd": js::number(spend),
        "pendingApprovals": pending_approvals(&state, db, &c.user.id).await,
        "upcoming": upcoming,
    })))
}

/// `GET /api/agents/pulse` (`readAgentPulse`): the caller's running workers
/// whose row the scoped repository finds.
pub(crate) async fn pulse(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let running: Vec<AgentInfo> = live_manager(&state)
        .map(|m| m.list())
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.user_id == c.user.id && a.status == AgentStatus::Running)
        .collect();
    let mut live = 0;
    for a in &running {
        if find_agent(db, &c, &a.id).await?.is_some() {
            live += 1;
        }
    }
    let waiting = pending_approvals(&state, db, &c.user.id).await;
    Ok(Reply::ok(
        json!({ "live": live, "pendingApprovals": waiting }),
    ))
}

// ── /roster ──────────────────────────────────────────────────────────────

/// `localeCompare` for role ids (ICU root: `_` < `-` < digits < letters).
// ponytail: twin of roles.rs `locale_key` (private there); ids are ASCII.
fn locale_key(id: &str) -> Vec<u16> {
    id.bytes()
        .map(|c| match c {
            b'_' => 0,
            b'-' => 1,
            b'0'..=b'9' => 10 + u16::from(c - b'0'),
            b'a'..=b'z' | b'A'..=b'Z' => 100 + u16::from(c.to_ascii_lowercase() - b'a'),
            _ => 200 + u16::from(c),
        })
        .collect()
}

/// `ROLE_NAME`: `^[a-z][a-z0-9_-]{0,63}$`.
fn role_name(r: &str) -> bool {
    let b = r.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

/// One row of `listRoleAgents`.
#[derive(Default)]
struct RoleAgent {
    active: i64,
    total: i64,
    enabled: bool,
    inherited: bool,
    hook_id: Option<String>,
}

/// `listRoleAgents(userId)` without its board/heartbeat flags: per user,
/// across every personal workspace.
async fn role_agents(
    db: &PgPool,
    user: &str,
    known: &HashSet<String>,
) -> Result<HashMap<String, RoleAgent>, Failure> {
    let counts: Vec<(Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT t.assignee_ref, count(*)::int8,
                (count(*) FILTER (WHERE t.status::text IN ('open', 'in_progress')))::int8
         FROM tasks t WHERE t.user_id::text = $1 AND t.assignee_kind::text = 'role'
           AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))
         GROUP BY t.assignee_ref",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    // Enabled first, then oldest: the first hook seen is the one that runs.
    let hooks: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT h.id::text, h.trigger_config->>'role', h.is_enabled FROM hooks h
         WHERE h.user_id::text = $1 AND h.trigger::text = 'heartbeat' AND h.trigger_config->>'role' IS NOT NULL
         ORDER BY h.is_enabled DESC, h.created_at, h.id",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let personal_on: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE user_id::text = $1 AND trigger::text = 'heartbeat'
           AND trigger_config->>'role' IS NULL AND is_enabled)",
    )
    .bind(user)
    .fetch_one(db)
    .await?;
    let mut out: HashMap<String, RoleAgent> = HashMap::new();
    for (role, total, active) in counts {
        if let Some(role) = role.filter(|r| !r.is_empty()) {
            let r = out.entry(role).or_default();
            r.active = active;
            r.total = total;
        }
    }
    for (id, role, enabled) in hooks {
        let Some(role) = role.filter(|r| role_name(r)) else {
            continue;
        };
        let r = out.entry(role).or_default();
        if r.hook_id.is_none() {
            r.hook_id = Some(id);
        }
        r.enabled |= enabled;
    }
    for (role, r) in &mut out {
        if r.hook_id.is_none() && known.contains(role) {
            r.inherited = true;
            r.enabled = personal_on;
        }
    }
    Ok(out)
}

/// `GET /api/agents/roster` (`readRoster`).
#[allow(clippy::too_many_lines)] // one role object, Node's shape
pub(crate) async fn roster(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    if c.space {
        return Ok(personal_door());
    }
    let db = state.db()?;
    let m = live_manager(&state);
    let since = iso(&start_of_today(&Local::now()));
    let registry = super::roles::registry(db).await?;
    // `ROLE_CONFIGS` holds the built-ins and the operator roles that loaded.
    let configs: Vec<_> = registry.iter().filter(|e| e.loaded()).collect();
    let known: HashSet<String> = configs.iter().map(|e| e.role.clone()).collect();
    let meta: HashMap<String, (Option<String>, bool)> =
        sqlx::query_as::<_, (String, Option<String>, bool)>(
            "SELECT role, description, read_only FROM roles",
        )
        .fetch_all(db)
        .await?
        .into_iter()
        .map(|(r, d, ro)| (r, (d, ro)))
        .collect();
    let view = role_agents(db, &c.user.id, &known).await?;
    let runs = list_own_since(db, &c, &since).await?;
    let hooks = hooks_own(db, &c).await?;
    let settings = super::settings::ctx(&state).await?;
    let heartbeat_enabled =
        crate::pipeline::settings::truthy(&settings.get("heartbeat.enabled").await?);

    let hook_by_id: HashMap<&str, &Value> = hooks
        .iter()
        .filter_map(|h| Some((s(h, "id")?, h)))
        .collect();
    // The settings card controls the owner's plain heartbeat, not a role-task heartbeat.
    let mut plain: Vec<&Value> = hooks
        .iter()
        .filter(|h| {
            s(h, "trigger") == Some("heartbeat")
                && h["triggerConfig"].get("role").is_none_or(Value::is_null)
        })
        .collect();
    plain.sort_by(|a, b| {
        let on = |h: &Value| h["isEnabled"] == json!(true);
        on(b).cmp(&on(a)).then_with(|| {
            let at = |h: &Value| s(h, "createdAt").and_then(ms).unwrap_or(0);
            at(a).cmp(&at(b))
        })
    });
    let personal = plain.first().copied();
    let mut check_ids: Vec<String> = view.values().filter_map(|r| r.hook_id.clone()).collect();
    check_ids.extend(personal.and_then(|h| s(h, "id")).map(str::to_owned));
    check_ids.sort();
    check_ids.dedup();
    let checks = checks_since(db, &c.user.id, &check_ids, &since).await?;
    let last_check: HashMap<&str, &Value> = checks
        .iter()
        .filter_map(|c| Some((s(c, "hookId")?, c)))
        .collect();

    let mut names: Vec<String> = configs.iter().map(|e| e.role.clone()).collect();
    names.extend(view.keys().filter(|r| !known.contains(*r)).cloned());
    let mut roles: Vec<Value> = names
        .iter()
        .map(|role| {
            let config = configs.iter().find(|e| &e.role == role);
            let agent = view.get(role);
            let root = role == ROOT_ROLE;
            let hook = if root {
                personal
            } else if let Some(id) = agent.and_then(|a| a.hook_id.as_deref()) {
                hook_by_id.get(id).copied()
            } else if agent.is_some_and(|a| a.inherited) {
                personal
            } else {
                None
            };
            let enabled = if root {
                personal.is_some_and(|h| h["isEnabled"] == json!(true))
            } else {
                agent.is_some_and(|a| a.enabled)
            };
            let check = hook.and_then(|h| s(h, "id")).and_then(|id| last_check.get(id));
            let interval = hook
                .and_then(|h| h["triggerConfig"].get("intervalMinutes"))
                .filter(|v| v.is_number())
                .cloned()
                .unwrap_or(Value::Null);
            let own: Vec<&Value> = runs.iter().filter(|r| s(r, "role") == Some(role.as_str())).collect();
            let live_runs = own
                .iter()
                .filter(|r| live_status(m.as_ref(), s(r, "id").unwrap_or_default(), &r["status"]) == "running")
                .count();
            let (description, read_only) = meta.get(role).cloned().unwrap_or_default();
            json!({
                "role": role,
                "root": root,
                "description": config.and(description),
                "lane": config.map_or(role.as_str(), |e| e.default_topic.as_str()),
                "toolGroups": config.map_or(0, |e| e.tool_ids.len()),
                "readOnly": config.is_some() && read_only,
                "known": config.is_some(),
                "heartbeat": {
                    "enabled": enabled,
                    "hookId": hook.map_or(Value::Null, |h| or_null(h, "id")),
                    "nextCheckAt": if enabled { hook.map_or(Value::Null, |h| or_null(h, "nextRunAt")) } else { Value::Null },
                    "intervalMinutes": interval,
                    "lastCheck": check.map_or(Value::Null, |c| json!({
                        "at": or_null(c, "checkedAt"),
                        "ran": or_null(c, "ran"),
                        "reason": or_null(c, "reason"),
                    })),
                },
                "tasks": { "active": agent.map_or(0, |a| a.active), "total": agent.map_or(0, |a| a.total) },
                "runsToday": own.len(),
                "liveRuns": live_runs,
                "lastRun": own.first().map_or(Value::Null, |r| json!({
                    "id": or_null(r, "id"),
                    "status": live_status(m.as_ref(), s(r, "id").unwrap_or_default(), &r["status"]),
                    "createdAt": or_null(r, "createdAt"),
                    "title": or_null(r, "sessionTitle"),
                    "source": or_null(&r["origin"], "source"),
                })),
            })
        })
        .collect();
    // The root first, then roles doing something (live, runs, to-dos, a heartbeat), then the rest by name.
    let weight = |r: &Value| {
        let n = |k: &str| r[k].as_u64().unwrap_or(0) > 0;
        u8::from(r["root"] == json!(true)) * 4
            + u8::from(n("liveRuns")) * 2
            + u8::from(
                n("runsToday")
                    || r["tasks"]["active"].as_i64().unwrap_or(0) != 0
                    || r["heartbeat"]["enabled"] == json!(true),
            )
    };
    roles.sort_by(|a, b| {
        weight(b).cmp(&weight(a)).then_with(|| {
            locale_key(s(a, "role").unwrap_or_default())
                .cmp(&locale_key(s(b, "role").unwrap_or_default()))
        })
    });
    // ponytail: boardWritesAllowed is false until `routeApprovalFor` is
    // ported (GET /api/tasks/role-agents stays with Node for the same reason).
    Ok(Reply::ok(json!({
        "roles": roles,
        "boardWritesAllowed": false,
        "heartbeatEnabled": heartbeat_enabled,
    })))
}

// ── /triggers ────────────────────────────────────────────────────────────

fn event(at: &Value, kind: &str, reason: Value, ready: Value) -> Value {
    let mut e = Map::new();
    e.insert("at".into(), at.clone());
    e.insert("kind".into(), json!(kind));
    e.insert("reason".into(), reason);
    e.insert("readyTasks".into(), ready);
    Value::Object(e)
}

fn sorted_events(mut events: Vec<Value>) -> Vec<Value> {
    events.sort_by(|a, b| s(a, "at").cmp(&s(b, "at")));
    events
}

/// `Math.max(1, Math.round(seconds / 60))`.
#[allow(clippy::cast_precision_loss)] // interval_seconds is an int4
fn monitor_minutes(seconds: i64) -> Value {
    js::number((seconds as f64 / 60.0 + 0.5).floor().max(1.0))
}

/// `GET /api/agents/triggers` (`readTriggers`).
#[allow(clippy::too_many_lines)] // Node's one function
pub(crate) async fn triggers(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    if c.space {
        return Ok(personal_door());
    }
    let db = state.db()?;
    let now = Local::now();
    let since = iso(&start_of_today(&now));
    let user = c.user.id.as_str();
    let hooks = hooks_own(db, &c).await?;
    let monitors: Vec<Value> = rows(
        &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
            "SELECT json_build_object('id', m.id, 'name', m.name, 'role', m.role, 'status', m.status,
               'intervalSeconds', m.interval_seconds, 'nextCheckAt', {}, 'lastCheckedAt', {},
               'lastError', m.last_error, 'sessionId', m.session_id)::text
             FROM monitors m JOIN sessions s ON s.id = m.session_id
             WHERE m.user_id::text = $1 AND {} ORDER BY m.updated_at DESC LIMIT 50",
            ts("m.next_check_at"),
            ts("m.last_checked_at"),
            ws_filter("s.workspace_id", 2)
        )))
        .bind(user)
        .bind(c.ws)
        .fetch_all(db)
        .await?,
    )?;
    let done = |state: Option<&str>| matches!(state, Some("completed" | "cancelled"));
    // Goals still being worked, or touched today: a goal done last week is not a trigger.
    let goals: Vec<Value> = goals_own(db, &c, 50)
        .await?
        .into_iter()
        .filter(|g| !done(s(g, "state")) || s(g, "updatedAt").is_some_and(|u| u >= since.as_str()))
        .collect();
    let ids = ids_of(&hooks, "id");
    let checks = checks_since(db, user, &ids, &since).await?;
    let executions: Vec<Value> = if ids.is_empty() {
        vec![]
    } else {
        rows(
            &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
                "SELECT json_build_object('hookId', x.hook_id, 'status', x.status, 'error', x.error, 'createdAt', {})::text
                 FROM hook_executions x WHERE x.hook_id::text = ANY($1) AND x.user_id::text = $2
                   AND x.created_at >= $3::timestamptz ORDER BY x.created_at LIMIT 2000",
                ts("x.created_at")
            )))
            .bind(&ids)
            .bind(user)
            .bind(&since)
            .fetch_all(db)
            .await?,
        )?
    };
    let goal_ids = ids_of(&goals, "id");
    let actions: Vec<Value> = if goal_ids.is_empty() {
        vec![]
    } else {
        rows(
            &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
                "SELECT json_build_object('goalId', a.goal_id, 'kind', a.kind, 'status', a.status, 'createdAt', {})::text
                 FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
                 WHERE a.goal_id::text = ANY($1) AND g.user_id::text = $2 AND a.created_at >= $3::timestamptz
                 ORDER BY a.created_at LIMIT 2000",
                ts("a.created_at")
            )))
            .bind(&goal_ids)
            .bind(user)
            .bind(&since)
            .fetch_all(db)
            .await?,
        )?
    };

    let mut events: HashMap<String, Vec<Value>> = HashMap::new();
    let mut push = |id: Option<&str>, e: Value| {
        if let Some(id) = id.filter(|i| !i.is_empty()) {
            events.entry(id.to_owned()).or_default().push(e);
        }
    };
    let heartbeat_ids: HashSet<&str> = hooks
        .iter()
        .filter(|h| s(h, "trigger") == Some("heartbeat"))
        .filter_map(|h| s(h, "id"))
        .collect();
    for c in &checks {
        let kind = if c["ran"] == json!(true) {
            "ran"
        } else {
            "skipped"
        };
        push(
            s(c, "hookId"),
            event(
                &c["checkedAt"],
                kind,
                or_null(c, "reason"),
                or_null(c, "readyTasks"),
            ),
        );
    }
    // A heartbeat's run is its check; its execution row adds only a failure.
    for x in &executions {
        let status = s(x, "status").unwrap_or_default();
        if s(x, "hookId").is_some_and(|h| heartbeat_ids.contains(h)) && status != "error" {
            continue;
        }
        if status == "skipped" {
            continue;
        }
        let kind = if status == "error" { "failed" } else { "ran" };
        push(
            s(x, "hookId"),
            event(&x["createdAt"], kind, or_null(x, "error"), Value::Null),
        );
    }
    // A Companion action that reached a session is a run; a failed one a failure.
    for a in &actions {
        let kind = s(a, "kind").unwrap_or_default().replace('_', " ");
        match s(a, "status") {
            Some("completed" | "running") => push(
                s(a, "goalId"),
                event(&a["createdAt"], "ran", json!(kind), Value::Null),
            ),
            Some(st @ ("failed" | "unknown")) => {
                push(
                    s(a, "goalId"),
                    event(
                        &a["createdAt"],
                        "failed",
                        json!(format!("{kind}: {st}")),
                        Value::Null,
                    ),
                );
            }
            _ => {}
        }
    }
    // A monitor keeps its last check, not a history: today's shows as one event.
    let checked_today = |m: &Value| s(m, "lastCheckedAt").is_some_and(|t| t >= since.as_str());
    let shown: Vec<&Value> = monitors
        .iter()
        .filter(|m| !done(s(m, "status")) || checked_today(m))
        .collect();
    for m in &shown {
        if checked_today(m) {
            let err = s(m, "lastError");
            let kind = if err.is_some_and(|e| !e.is_empty()) {
                "failed"
            } else {
                "skipped"
            };
            push(
                s(m, "id"),
                event(
                    &m["lastCheckedAt"],
                    kind,
                    json!(err.unwrap_or("checked")),
                    Value::Null,
                ),
            );
        }
    }
    let mut skipped = Map::new();
    for c in checks.iter().filter(|c| c["ran"] != json!(true)) {
        if let Some(r) = s(c, "reason").filter(|r| !r.is_empty()) {
            let n = skipped.get(r).and_then(Value::as_u64).unwrap_or(0);
            skipped.insert(r.to_owned(), json!(n + 1));
        }
    }
    let mut take = |id: Option<&str>| id.and_then(|i| events.remove(i)).unwrap_or_default();

    let mut list: Vec<Value> = vec![];
    for h in &hooks {
        let config = &h["triggerConfig"];
        list.push(json!({
            "id": or_null(h, "id"),
            "name": or_null(h, "name"),
            "kind": or_null(h, "trigger"),
            "action": or_null(h, "action"),
            "href": "/hooks",
            "state": null,
            "enabled": or_null(h, "isEnabled"),
            "role": s(config, "role").map_or(Value::Null, Value::from),
            "nextRunAt": or_null(h, "nextRunAt"),
            "intervalMinutes": config.get("intervalMinutes").filter(|v| v.is_number()).cloned().unwrap_or(Value::Null),
            "lastExecutedAt": or_null(h, "lastExecutedAt"),
            "lastError": or_null(h, "lastError"),
            "events": sorted_events(take(s(h, "id"))),
        }));
    }
    for m in &shown {
        let status = s(m, "status").unwrap_or_default();
        list.push(json!({
            "id": or_null(m, "id"),
            "name": or_null(m, "name"),
            "kind": "monitor",
            "action": or_null(m, "role"),
            "href": format!("/chat?session={}", js::encode_uri_component(s(m, "sessionId").unwrap_or_default())),
            "state": or_null(m, "status"),
            "enabled": matches!(status, "armed" | "ready" | "delivering"),
            "role": or_null(m, "role"),
            "nextRunAt": if status == "armed" { or_null(m, "nextCheckAt") } else { Value::Null },
            "intervalMinutes": monitor_minutes(m["intervalSeconds"].as_i64().unwrap_or(0)),
            "lastExecutedAt": or_null(m, "lastCheckedAt"),
            "lastError": or_null(m, "lastError"),
            "events": take(s(m, "id")),
        }));
    }
    for g in &goals {
        list.push(json!({
            "id": or_null(g, "id"),
            "name": or_null(g, "title"),
            "kind": "companion",
            "action": "dispatch to a project session",
            "href": "/companion",
            "state": or_null(g, "state"),
            "enabled": !matches!(s(g, "state"), Some("completed" | "cancelled" | "paused")),
            "role": null,
            "nextRunAt": null,
            "intervalMinutes": null,
            "lastExecutedAt": null,
            "lastError": null,
            "events": sorted_events(take(s(g, "id"))),
        }));
    }
    Ok(Reply::ok(json!({
        "since": since,
        "now": iso(&now),
        "triggers": list,
        "funnel": {
            "checks": checks.len(),
            "ran": checks.iter().filter(|c| c["ran"] == json!(true)).count(),
            "skipped": skipped,
        },
    })))
}

// ── /{id}/run ────────────────────────────────────────────────────────────

/// `AGENT_SOURCE_LABEL`.
fn source_label(source: &str) -> Option<&'static str> {
    Some(match source {
        "chat" => "You, in chat",
        "spawned" => "Spawned by an agent",
        "heartbeat" => "Heartbeat",
        "schedule" => "Schedule",
        "webhook" => "Webhook",
        "pipeline" => "Pipeline",
        "companion" => "Companion",
        "monitor" => "Monitor",
        "channel" => "Messaging channel",
        "room" => "Shared room",
        "manual" => "Manual test",
        _ => return None,
    })
}

fn is_composition(v: &Value) -> bool {
    v.get("version") == Some(&json!(1))
        && v.get("sections").is_some_and(Value::is_array)
        && v.get("totals")
            .and_then(|t| t.get("tokens"))
            .is_some_and(Value::is_number)
}

/// `{ ...composition, textAvailable: false }`.
fn stored_prompt(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("textAvailable".into(), json!(false));
    }
    v
}

const FILE: &str = r"[A-Za-z0-9][A-Za-z0-9_.\-/~]*\.[A-Za-z][A-Za-z0-9]{0,7}";
const SAVE_VERBS: &str = r"\b(?:saved|wrote|written|created|exported|generated|stored)\b";

/// `CLAIM_PATTERNS`, lookarounds unrolled for `regex`: the backtick form's
/// gap is checked by [`claimed_paths`] (a `.` must be followed by a non-space),
/// the bare form consumes its delimiter.
static CLAIMS: LazyLock<Result<[Regex; 2], regex::Error>> = LazyLock::new(|| {
    Ok([
        Regex::new(&format!(r"(?i){SAVE_VERBS}([^\n`!?]{{0,40}}?)`({FILE})`"))?,
        Regex::new(&format!(
            r"(?i){SAVE_VERBS}(?:\s+(?:it|this|the\s+[A-Za-z0-9_]+|a\s+[A-Za-z0-9_]+))?\s+(?:(?:to|as|at|in|into)\s+)?({FILE})(?:[\s.,;:)!?]|$)"
        ))?,
    ])
});

/// `claimedPaths`: file paths the answer says were saved, after a save verb only.
fn claimed_paths(answer: &str) -> Vec<String> {
    let re = match CLAIMS.as_ref() {
        Ok(re) => re,
        Err(err) => {
            tracing::error!(%err, "run outcome: claim patterns do not compile");
            return vec![];
        }
    };
    let mut found: Vec<&str> = vec![];
    let mut at = 0;
    while let Some(m) = re[0].captures_at(answer, at) {
        let (Some(whole), Some(gap), Some(path)) = (m.get(0), m.get(1), m.get(2)) else {
            break;
        };
        let g = gap.as_str().as_bytes();
        // `\.(?=\S)`: the gap's dots are followed by a non-space (the backtick ends it).
        let ok = g
            .iter()
            .enumerate()
            .all(|(i, &b)| b != b'.' || g.get(i + 1).is_none_or(|n| !n.is_ascii_whitespace()));
        if ok {
            found.push(path.as_str());
            at = whole.end();
        } else {
            at = whole.start()
                + answer[whole.start()..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
        }
    }
    found.extend(
        re[1]
            .captures_iter(answer)
            .filter_map(|m| m.get(1))
            .map(|m| m.as_str()),
    );
    let mut out: Vec<String> = vec![];
    for p in found {
        let path = p.trim_end_matches(['.', ',', ';', ':']);
        let lower = path.to_ascii_lowercase();
        if !(lower.starts_with("http:")
            || lower.starts_with("https:")
            || out.iter().any(|o| o == path))
        {
            out.push(path.to_owned());
        }
    }
    out
}

fn basename(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or(p)
}

/// `confirmClaims`: a claim is confirmed by a recorded write of the same file.
fn confirm_claims(claims: &[String], written: &[&str]) -> Vec<Value> {
    claims
        .iter()
        .map(|claim| {
            // `claim.replace(/^\.?\/+/, '')`.
            let rel = claim.strip_prefix('.').unwrap_or(claim);
            let rel = if rel.starts_with('/') {
                rel.trim_start_matches('/')
            } else {
                claim.as_str()
            };
            let suffix = format!("/{rel}");
            let confirmed = written
                .iter()
                .any(|w| *w == claim || w.ends_with(&suffix) || basename(w) == basename(claim));
            json!({ "path": claim, "confirmed": confirmed })
        })
        .collect()
}

/// `checkSummary` of one verification row's detail.
fn check_summary(detail: &Value) -> Value {
    let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    if let Some(r) = s(detail, "reason") {
        return json!(r);
    }
    if let Some(f) = detail
        .get("failures")
        .and_then(Value::as_array)
        .filter(|f| !f.is_empty())
    {
        let joined: Vec<&str> = f.iter().filter_map(|x| s(x, "reason")).collect();
        return if joined.is_empty() {
            Value::Null
        } else {
            json!(joined.join("; "))
        };
    }
    if let Some(cmd) = s(detail, "command") {
        let exit = detail["exitCode"].as_f64().map_or_else(String::new, |e| {
            format!(" · exit {}", js::number_to_string(e))
        });
        return json!(format!("{cmd}{exit}"));
    }
    if let Some(i) = detail.get("issues").and_then(Value::as_array) {
        return json!(if i.is_empty() {
            "no issues".to_owned()
        } else {
            plural(i.len(), "issue")
        });
    }
    if let Some(e) = detail.get("schemaErrors").and_then(Value::as_array) {
        return json!(plural(e.len(), "schema error"));
    }
    Value::Null
}

/// `checksForRun`: a worker's checks by its id or swarm node, or its
/// pipeline's within its lifetime; the root's are every check of its turn.
fn checks_for_run(agent: &Value, root: bool, evidence: &[Value], now_ms: i64) -> Vec<Value> {
    let start = s(agent, "createdAt").and_then(ms).unwrap_or(0);
    let end = s(agent, "completedAt").and_then(ms).unwrap_or(now_ms) + 60_000;
    let at = |r: &Value| s(r, "createdAt").and_then(ms).unwrap_or(0);
    let in_lifetime = |r: &Value| (start..=end).contains(&at(r));
    let id = s(agent, "id");
    let node = s(agent, "swarmNodeId").filter(|n| !n.is_empty());
    let pipeline = s(&agent["origin"], "pipelineId").filter(|p| !p.is_empty());
    let mut hit: Vec<&Value> = evidence
        .iter()
        .filter(|r| {
            if root {
                return in_lifetime(r);
            }
            let n = s(r, "nodeId");
            (n.is_some() && n == id)
                || (node.is_some() && n == node)
                || (pipeline.is_some() && s(r, "pipelineId") == pipeline && in_lifetime(r))
        })
        .collect();
    hit.sort_by_key(|r| at(r));
    hit.into_iter()
        .map(|r| {
            json!({
                "kind": or_null(r, "kind"),
                "passed": or_null(r, "passed"),
                "stage": or_null(r, "stage"),
                "summary": check_summary(&r["detail"]),
                "at": or_null(r, "createdAt"),
            })
        })
        .collect()
}

/// `readRunOutcome`.
async fn run_outcome(
    db: &PgPool,
    agent: &Value,
    root: bool,
    status: &Value,
    cost: Option<f64>,
) -> Result<Value, Failure> {
    let id = s(agent, "id").unwrap_or_default();
    let events = rows(
        &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
            "SELECT json_build_object('type', e.type, 'data', e.data, 'createdAt', {})::text FROM agent_events e
             WHERE e.agent_id = $1 AND (e.type IN ('complete', 'error') OR (e.type = 'action' AND e.data->>'type' = 'file_change'))
             ORDER BY e.id LIMIT 500",
            ts("e.created_at")
        )))
        .bind(id)
        .fetch_all(db)
        .await?,
    )?;
    let evidence = rows(
        &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
            "SELECT json_build_object('kind', v.kind, 'passed', v.passed, 'stage', v.stage, 'nodeId', v.node_id,
               'pipelineId', v.pipeline_id, 'detail', v.detail, 'createdAt', {})::text
             FROM verification_evidence v WHERE v.session_id = NULLIF($1, '')::uuid ORDER BY v.created_at DESC LIMIT 200",
            ts("v.created_at")
        )))
        .bind(s(agent, "sessionId").unwrap_or_default())
        .fetch_all(db)
        .await?,
    )?;
    let mut files: Vec<(String, Value)> = vec![];
    let mut answer: Option<&str> = None;
    let mut event_error: Option<&str> = None;
    for e in &events {
        let data = &e["data"];
        match s(e, "type") {
            Some("action") if s(data, "path").is_some() => {
                let path = s(data, "path").unwrap_or_default();
                files.retain(|(p, _)| p != path);
                let action = s(data, "action").unwrap_or("write");
                files.push((
                    path.to_owned(),
                    json!({ "path": path, "action": action, "at": e["createdAt"] }),
                ));
            }
            Some("complete") if s(data, "result").is_some() => answer = s(data, "result"),
            Some("error") if s(data, "error").is_some() => event_error = s(data, "error"),
            _ => {}
        }
    }
    let written: Vec<&str> = files
        .iter()
        .filter(|(_, f)| f["action"] != "delete")
        .map(|(p, _)| p.as_str())
        .collect();
    let answer = answer.filter(|a| !a.is_empty());
    let claims = answer.map_or_else(Vec::new, |a| confirm_claims(&claimed_paths(a), &written));
    let mut tool_calls: Vec<Value> = agent["toolCalls"].as_array().cloned().unwrap_or_default();
    tool_calls.sort_by(|a, b| {
        let n = |v: &Value| v["count"].as_f64().unwrap_or(0.0);
        n(b).total_cmp(&n(a))
    });
    let error = agent
        .get("error")
        .filter(|e| !e.is_null())
        .cloned()
        .unwrap_or_else(|| event_error.map_or(Value::Null, Value::from));
    Ok(json!({
        "status": status,
        "completionReason": completion_reason(&agent["metadata"]),
        "error": error,
        "durationMs": or_null(agent, "durationMs"),
        "totalTokens": agent.get("totalTokens").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
        "costUsd": cost_json(cost),
        "answer": answer.map_or(Value::Null, |a| json!(&a[..js::utf16_to_byte(a, ANSWER_LIMIT)])),
        "answerClipped": answer.is_some_and(|a| js::utf16_len(a) > ANSWER_LIMIT),
        "files": files.into_iter().map(|(_, f)| f).collect::<Vec<_>>(),
        "claims": claims,
        "toolCalls": tool_calls,
        "checks": checks_for_run(agent, root, &evidence, Utc::now().timestamp_millis()),
    }))
}

/// `GET /api/agents/{id}/run` (`readRunDetail`).
// ponytail: the prompt is the stored sizes only (`textAvailable: false`);
// no Rust composition cache holds the text of a run in memory yet.
#[allow(clippy::too_many_lines)] // Node's one function
pub(crate) async fn run_detail(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    // `params: t.Object({ id: t.String({ minLength: 1, maxLength: 200 }) })`.
    if !(1..=200).contains(&js::utf16_len(&id)) {
        return Err(Failure::Validation("params".into()));
    }
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let Some(agent) = find_agent(db, &c, &id).await? else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Agent not found" }),
        ));
    };
    if c.space {
        return Ok(personal_door());
    }
    let m = live_manager(&state);
    let admin = c.user.is_admin;
    let root = agent["metadata"]["root"] == json!(true);
    let session_id = s(&agent, "sessionId").unwrap_or_default();
    let session = find_scoped(db, &p, session_id).await?;
    // Compare as uuid: a text-cast column builds JSON for every agent of the session before the top-200 sort.
    let siblings = rows(
        &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
            "SELECT {}::text FROM agents a WHERE a.session_id = NULLIF($5, '')::uuid AND {NOT_BRIEFING} AND {}
             ORDER BY a.created_at DESC LIMIT 200",
            agent_json("a"),
            own("a")
        )))
        .bind(&c.user.id)
        .bind(c.ws)
        .bind(false)
        .bind(admin)
        .bind(session_id)
        .fetch_all(db)
        .await?,
    )?;
    let parent = match s(&agent, "parentAgentId").filter(|p| !p.is_empty()) {
        Some(pid) => find_agent(db, &c, pid).await?,
        None => None,
    };

    // The chain, outermost first.
    let mut chain: Vec<Value> = vec![];
    let origin = &agent["origin"];
    if origin.is_object() {
        let mut first = Map::new();
        first.insert("kind".into(), json!("source"));
        if let Some(label) = s(origin, "source").and_then(source_label) {
            first.insert("label".into(), json!(label));
        }
        first.insert("detail".into(), or_null(origin, "channel"));
        first.insert("href".into(), Value::Null);
        chain.push(Value::Object(first));
        if let Some(hook_id) = s(origin, "hookId").filter(|h| !h.is_empty()) {
            let hook = if is_uuid(hook_id) {
                let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT {} FROM hooks h WHERE h.id = $4::uuid AND ($3 OR h.user_id::text = $1) AND {} LIMIT 1",
                    hook_json(),
                    ws_filter("h.workspace_id", 2)
                )))
                .bind(&c.user.id)
                .bind(c.ws)
                .bind(admin)
                .bind(hook_id)
                .fetch_optional(db)
                .await?;
                rows(&text.into_iter().collect::<Vec<_>>())?.pop()
            } else {
                None
            };
            let label = hook
                .as_ref()
                .and_then(|h| s(h, "name"))
                .or_else(|| s(origin, "hookName"))
                .unwrap_or("A hook since removed");
            chain.push(json!({
                "kind": "hook",
                "label": label,
                "detail": hook.as_ref().map_or(Value::Null, |h| or_null(h, "trigger")),
                "href": "/agents/triggers",
            }));
            if let Some(h) = hook
                .as_ref()
                .filter(|h| s(h, "trigger") == Some("heartbeat"))
            {
                // The decision that started this tree: the last check that ran at or before it.
                let created = s(&agent, "createdAt").unwrap_or_default();
                let from = DateTime::parse_from_rfc3339(created)
                    .map(|d| iso(&(d - chrono::Duration::hours(6))))
                    .unwrap_or_default();
                let checks = checks_since(
                    db,
                    &c.user.id,
                    &ids_of(std::slice::from_ref(h), "id"),
                    &from,
                )
                .await?;
                let decision = checks.iter().rfind(|k| {
                    k["ran"] == json!(true) && s(k, "checkedAt").is_some_and(|t| t <= created)
                });
                if let Some(d) = decision {
                    let ready = d["readyTasks"].as_i64().filter(|n| *n != 0);
                    chain.push(json!({
                        "kind": "heartbeat",
                        "label": "Heartbeat check passed",
                        "detail": ready.map_or(Value::Null, |n| json!(format!("{n} ready to-do{}", if n == 1 { "" } else { "s" }))),
                        "href": "/agents/triggers",
                    }));
                }
            }
        }
        if let Some(pid) = s(origin, "pipelineId").filter(|p| !p.is_empty()) {
            let pipeline: Option<Value> = if is_uuid(pid) {
                let text: Option<String> = sqlx::query_scalar(
                    "SELECT json_build_object('title', p.title, 'status', p.status)::text FROM pipelines p
                     WHERE p.id = $1::uuid AND ($3 OR p.user_id::text = $2)
                       AND (p.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = p.workspace_id AND pw.kind = 'personal'))
                     LIMIT 1",
                )
                .bind(pid)
                .bind(&c.user.id)
                .bind(admin)
                .fetch_optional(db)
                .await?;
                rows(&text.into_iter().collect::<Vec<_>>())?.pop()
            } else {
                None
            };
            chain.push(json!({
                "kind": "pipeline",
                "label": pipeline.as_ref().and_then(|p| s(p, "title")).unwrap_or("A pipeline since removed"),
                "detail": pipeline.as_ref().map_or(Value::Null, |p| or_null(p, "status")),
                "href": "/pipelines",
            }));
        }
        if let Some(gid) = s(origin, "goalId").filter(|g| !g.is_empty()) {
            let goals = goals_own(db, &c, 200).await?;
            let goal = goals.iter().find(|g| s(g, "id") == Some(gid));
            chain.push(json!({
                "kind": "goal",
                "label": goal.and_then(|g| s(g, "title")).unwrap_or("A Companion goal"),
                "detail": goal.map_or(Value::Null, |g| or_null(g, "state")),
                "href": "/companion",
            }));
        }
    }
    if let Some(pa) = &parent {
        let pid = s(pa, "id").unwrap_or_default();
        let label = if pa["metadata"]["root"] == json!(true) {
            json!("Octipus")
        } else {
            or_null(pa, "role")
        };
        chain.push(json!({
            "kind": "parent",
            "label": label,
            "detail": "spawned this run",
            "href": format!("/agents/view?id={}", js::encode_uri_component(pid)),
        }));
    }

    let prompt = if root {
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT (m.metadata->'promptComposition')::text FROM messages m JOIN sessions s ON s.id = m.session_id
             WHERE m.session_id::text = $1 AND m.agent_id = $2 AND m.role::text = 'user' AND m.metadata ? 'promptComposition'
               AND s.kind = 'chat' AND ($4 OR s.user_id::text = $3)
               AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
             ORDER BY m.created_at LIMIT 1",
        )
        .bind(session_id)
        .bind(&id)
        .bind(&c.user.id)
        .bind(admin)
        .fetch_optional(db)
        .await?
        .flatten();
        stored
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(is_composition)
            .map_or(Value::Null, stored_prompt)
    } else {
        Some(&agent["metadata"]["promptComposition"])
            .filter(|v| is_composition(v))
            .map_or(Value::Null, |v| stored_prompt(v.clone()))
    };

    let status = live_status(m.as_ref(), &id, &agent["status"]);
    let cost = cost_by_agent(db, &c.user.id, std::slice::from_ref(&id))
        .await?
        .get(&id)
        .copied();
    let outcome = run_outcome(db, &agent, root, &status, cost).await?;
    let children: Vec<Value> = siblings
        .iter()
        .filter(|a| s(a, "parentAgentId") == Some(id.as_str()))
        .map(|a| {
            json!({
                "id": or_null(a, "id"),
                "role": or_null(a, "role"),
                "status": live_status(m.as_ref(), s(a, "id").unwrap_or_default(), &a["status"]),
                "totalTokens": a.get("totalTokens").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
            })
        })
        .collect();
    Ok(Reply::ok(json!({
        "id": id,
        "role": or_null(&agent, "role"),
        "root": root,
        "status": status,
        "sessionId": session_id,
        "sessionTitle": session.as_ref().map_or(Value::Null, |s| or_null(&s.0, "title")),
        "createdAt": or_null(&agent, "createdAt"),
        "origin": or_null(&agent, "origin"),
        "chain": chain,
        "parent": parent.as_ref().map_or(Value::Null, |pa| json!({
            "id": or_null(pa, "id"),
            "role": or_null(pa, "role"),
            "root": pa["metadata"]["root"] == json!(true),
        })),
        "children": children,
        "outcome": outcome,
        "prompt": prompt,
    })))
}

// ── /activity ────────────────────────────────────────────────────────────

/// `Number(query.limit) || 30`, then `readAgentActivity`'s integer clamp.
#[allow(clippy::cast_possible_truncation)] // clamped to 1..=100
fn activity_limit(raw: Option<&str>) -> i64 {
    let n = raw.and_then(js::string_to_number).unwrap_or(f64::NAN);
    let n = if n.is_nan() || n == 0.0 { 30.0 } else { n };
    if n.is_finite() && n.fract() == 0.0 {
        n.clamp(1.0, 100.0) as i64
    } else {
        30
    }
}

/// `Number(query.afterEventId) || 0`, kept when a safe non-negative integer.
#[allow(clippy::cast_possible_truncation)] // a safe integer
fn after_event_id(raw: Option<&str>) -> i64 {
    let n = raw.and_then(js::string_to_number).unwrap_or(0.0);
    if n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n) {
        n as i64
    } else {
        0
    }
}

/// `^[a-zA-Z0-9_-]{8,64}$`.
fn agent_id_shape(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// `like(agents.id, prefix%)` with `\`, `_` and `%` escaped.
fn like_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 1);
    for ch in prefix.chars() {
        if matches!(ch, '\\' | '_' | '%') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// `canActInSession(session, user, 'control')`: a chat's owner; a room's
/// members.
async fn may_control(state: &AppState, session: &Session, user: &str) -> Result<bool, Failure> {
    if s(&session.0, "kind") != Some("room") {
        return Ok(session.user_id() == user);
    }
    super::rooms::room_workspace_for(state, user, session.id())
        .await
        .map(|w| w.is_some())
        .map_err(|_| Failure::internal("room access check failed"))
}

/// Scope, credential metadata and ciphertext for diagnostic masking.
type VaultRow = (
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    i32,
    String,
    bool,
    String,
);

/// The vault values to mask (`redactAgentDiagnostics` then
/// `redactLoginDiagnostics`): the caller's and the system's credentials, and
/// the caller's Logins with their username, password and Basic pair.
// Match Node's audited name reads, including workspace overrides. The direct
// decrypt also masks expired rows and same-name duplicates as defense in depth;
// Login masking remains unaudited, like `redactLoginDiagnostics`.
pub(crate) async fn vault_values(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
) -> Result<Vec<String>, Failure> {
    read_vault_values(state, user, ws, true).await
}

/// The values of [`vault_values`], read without an audit row or access count:
/// the records of a turn read them twice, which would bury the real accesses.
/// They cannot be taken out again; all a caller gets is a function that hides
/// them ([`MaskOnly::mask`]). Whoever needs a value uses the vault.
pub(crate) struct MaskOnly(Vec<String>);

impl MaskOnly {
    /// What `user` could have seen in workspace `ws`.
    pub(crate) async fn read(
        state: &AppState,
        user: &str,
        ws: Option<&str>,
    ) -> Result<Self, Failure> {
        read_vault_values(state, user, ws, false).await.map(Self)
    }

    /// Replaces the values of all `reads`, and their secret parts, in a text.
    pub(crate) fn mask(reads: &[&Self]) -> impl Fn(&str) -> String + use<> {
        use octipus_tools::credential_redaction as redaction;
        let values = reads.iter().flat_map(|r| r.0.iter().cloned());
        let needles = redaction::credential_variants(&redaction::with_secret_parts(values));
        move |text| redaction::mask_credentials(text, &needles)
    }
}

async fn read_vault_values(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    audited: bool,
) -> Result<Vec<String>, Failure> {
    use base64::Engine as _;
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let mut values = vec![];
    for owner in [user, "system"] {
        let found: Vec<VaultRow> = sqlx::query_as(
            "SELECT scope::text, workspace_id::text, credential_type::text, encrypted_value, encryption_iv,
                    encryption_auth_tag, key_version, name, is_active, id::text
             FROM vault WHERE user_id = $1
               AND (scope = $2::vault_scope OR ($3::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $3::uuid))
               AND CASE WHEN credential_type::text = 'login' THEN $4 ELSE is_active END",
        )
        .bind(owner)
        .bind(super::vault::infer_scope(owner))
        .bind(ws)
        .bind(owner == user && owner != "system")
        .fetch_all(&native.db)
        .await?;
        if found.is_empty() {
            // An install without a MASTER_KEY has no credentials to hide.
            continue;
        }
        let keys = native.vault_keys().await?;
        for (
            scope,
            workspace_id,
            kind,
            encrypted_value,
            encryption_iv,
            encryption_auth_tag,
            key_version,
            name,
            active,
            id,
        ) in found
        {
            if audited
                && active
                && !(owner == "system" && name == "federation.identity")
                && let Some(value) =
                    super::vault::get_by_name_scoped(&native.db, &keys, owner, ws, &name).await?
            {
                values.push(value);
            }
            let row = VaultKeyRow {
                scope: &scope,
                user_id: owner,
                workspace_id: workspace_id.as_deref(),
            };
            let ct = VaultCiphertext {
                encrypted_value,
                encryption_iv,
                encryption_auth_tag,
                key_version,
            };
            let plain = keys
                .decrypt_row(row, &ct)
                .map_err(|e| Failure::internal(e.to_string()))?
                .plaintext;
            if kind == "login" {
                let login = serde_json::from_str::<Value>(&plain).ok();
                let field = |k: &str| {
                    login
                        .as_ref()
                        .and_then(|l| s(l, k))
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                if let (Some(name), Some(pass)) = (field("username"), field("password")) {
                    let pair =
                        base64::engine::general_purpose::STANDARD.encode(format!("{name}:{pass}"));
                    values.extend([name, pass, pair]);
                }
            }
            if kind != "login"
                && let Some(value) =
                    crate::secret_refs::hidden(&native.db, &keys, (owner, &id), &plain).await
            {
                values.push(value);
            }
            values.push(plain);
        }
    }
    Ok(values)
}

/// `GET /api/agents/activity?sessionId&agentId&dispatchId&afterAgentId&afterEventId&includeEvents&limit`.
pub(crate) async fn activity(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let Some(session_id) = q.get("sessionId") else {
        return Err(Failure::Validation("query".into()));
    };
    let Some(c) = caller(&p) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let session = find_scoped(db, &p, session_id).await?;
    let reachable = match &session {
        Some(s) if s.workspace_id() == c.ws => may_control(&state, s, &c.user.id).await?,
        _ => false,
    };
    if !reachable {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Session not found" }),
        ));
    }
    match read_activity(&state, db, &c.user.id, c.ws, Some(session_id), &q).await {
        Ok(v) => Ok(Reply::ok(v)),
        Err(err) => {
            tracing::warn!(
                ?err,
                session_id,
                "agent activity: read or credential redaction failed"
            );
            Ok(Reply::status(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": REDACTION_FAILED }),
            ))
        }
    }
}

/// `get_agent_activity` of an agent turn: `readAgentActivity` for `user` in
/// workspace `ws`, scoped to one session they may control.
pub(crate) async fn tool_activity(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    current: &str,
    session_id: Option<&str>,
    q: &HashMap<String, String>,
) -> Result<Value, Failure> {
    let db = state.db()?;
    // The caller's own session, and the one asked for, must be reachable;
    // without one a lookup by agent or dispatch id spans the user's sessions
    // (each row is checked below).
    for id in std::iter::once(current).chain(session_id) {
        let reachable = match find_any(db, id).await? {
            Some(s) => s.workspace_id() == ws && may_control(state, &s, user).await?,
            None => false,
        };
        if !reachable {
            return Ok(json!({ "error": "Session not found" }));
        }
    }
    read_activity(state, db, user, ws, session_id, q).await
}
/// `readAgentActivity` past the route's session check. Its own session
/// re-reads find the session the route just authorized, so they are skipped.
#[allow(clippy::too_many_lines)] // Node's one function
async fn read_activity(
    state: &AppState,
    db: &PgPool,
    user_id: &str,
    workspace: Option<&str>,
    session_id: Option<&str>,
    q: &HashMap<String, String>,
) -> Result<Value, Failure> {
    let limit = activity_limit(q.get("limit").map(String::as_str));
    let agent_id = q.get("agentId").map(String::as_str);
    if agent_id.is_some_and(|a| !agent_id_shape(a)) {
        return Ok(json!({ "error": "Use a full agent id or a prefix of at least 8 characters" }));
    }
    let batch = (limit + 1).max(32);
    let mut cursor = q.get("afterAgentId").cloned();
    let mut authorized: Vec<Value> = vec![];
    let mut access: HashMap<String, bool> = HashMap::new();
    let (mut scanned, mut complete) = (0_usize, false);
    let cap = usize::try_from(limit).unwrap_or(30);
    // Page over authorized rows. Inaccessible gaps cannot cause a returned
    // lookahead row to repeat, or expose an inaccessible id as a cursor.
    while !complete && authorized.len() <= cap && scanned < 1000 {
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {}::text FROM agents a
             WHERE a.user_id = $1 AND (CASE WHEN $2::uuid IS NULL THEN a.workspace_id IS NULL ELSE a.workspace_id = $2::uuid END)
               AND ($3::text IS NULL OR a.session_id::text = $3)
               AND ($4::text IS NULL OR a.metadata->>'delegationDispatchId' = $4)
               AND ($5::text IS NULL OR a.id LIKE $5)
               AND ($6::text IS NULL OR a.id > $6)
             ORDER BY a.id LIMIT $7",
            agent_json("a")
        )))
        .bind(user_id)
        .bind(workspace)
        .bind(session_id)
        .bind(q.get("dispatchId"))
        .bind(agent_id.map(like_prefix))
        .bind(cursor.as_deref().filter(|c| !c.is_empty()))
        .bind(batch)
        .fetch_all(db)
        .await?;
        complete = i64::try_from(texts.len()).unwrap_or(i64::MAX) < batch;
        for row in rows(&texts)? {
            scanned += 1;
            cursor = s(&row, "id").map(str::to_owned);
            let sid = s(&row, "sessionId").unwrap_or_default().to_owned();
            if !access.contains_key(&sid) {
                let ok = match find_any(db, &sid).await? {
                    Some(t) if t.workspace_id() == workspace => {
                        may_control(state, &t, user_id).await?
                    }
                    _ => false,
                };
                access.insert(sid.clone(), ok);
            }
            if access.get(&sid) == Some(&true) {
                authorized.push(row);
            }
            if authorized.len() > cap || (agent_id.is_some() && authorized.len() > 1) {
                break;
            }
        }
    }
    if !complete && authorized.len() <= cap && scanned >= 1000 {
        return Ok(
            json!({ "error": "Too many inaccessible results; narrow the session or use a full agent id" }),
        );
    }
    if let Some(a) = agent_id
        && authorized.len() > 1
        && !authorized.iter().any(|r| s(r, "id") == Some(a))
    {
        return Ok(
            json!({ "error": "Ambiguous agent id prefix", "candidates": ids_of(&authorized, "id") }),
        );
    }
    let exact = agent_id.and_then(|a| authorized.iter().find(|r| s(r, "id") == Some(a)));
    let selected: Vec<&Value> =
        exact.map_or_else(|| authorized.iter().take(cap).collect(), |e| vec![e]);
    let after = after_event_id(q.get("afterEventId").map(String::as_str));
    let events: Vec<Value> = if q.get("includeEvents").map(String::as_str) == Some("true")
        && !selected.is_empty()
    {
        let ids: Vec<String> = selected
            .iter()
            .filter_map(|r| s(r, "id").map(str::to_owned))
            .collect();
        rows(
            &sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
                "SELECT json_build_object('id', e.id, 'agentId', e.agent_id, 'sessionId', e.session_id, 'userId', e.user_id,
                   'workspaceId', e.workspace_id, 'runId', e.run_id, 'type', e.type, 'data', e.data, 'createdAt', {})::text
                 FROM agent_events e WHERE e.agent_id = ANY($1) AND e.id > $2 ORDER BY e.id LIMIT 101",
                ts("e.created_at")
            )))
            .bind(&ids)
            .bind(after)
            .fetch_all(db)
            .await?,
        )?
    } else {
        vec![]
    };
    let mut attempts: Vec<Value> = selected
        .iter()
        .filter_map(|r| r["metadata"]["delegationAttempts"].as_array())
        .flatten()
        .cloned()
        .collect();
    // ponytail: `localeCompare` as code-point order; dispatch ids and ISO
    // times are ASCII.
    attempts.sort_by(|a, b| {
        s(a, "dispatchId")
            .cmp(&s(b, "dispatchId"))
            .then_with(|| {
                let n = |v: &Value| v["sequence"].as_f64().unwrap_or(0.0);
                n(a).total_cmp(&n(b))
            })
            .then_with(|| s(a, "startedAt").cmp(&s(b, "startedAt")))
    });
    let agents: Vec<Value> = selected
        .iter()
        .map(|r| {
            let id = s(r, "id").unwrap_or_default();
            let meta = &r["metadata"];
            let recorded = meta.get("delegationAttempts").is_some_and(js::truthy);
            json!({
                "agentId": id,
                "uiAgentId": id,
                "uiPath": format!("/agents/view?id={}", js::encode_uri_component(id)),
                "sessionId": or_null(r, "sessionId"),
                "parentAgentId": or_null(r, "parentAgentId"),
                "dispatchId": or_null(meta, "delegationDispatchId"),
                "model": or_null(r, "model"),
                "topic": or_null(r, "topic"),
                "status": or_null(r, "status"),
                "createdAt": or_null(r, "createdAt"),
                "completedAt": or_null(r, "completedAt"),
                "error": s(r, "error").filter(|e| !e.is_empty()).map_or(Value::Null, |e| json!(redacted_command(e))),
                "attempts": meta.get("delegationAttempts").filter(|v| !v.is_null()).cloned().unwrap_or(json!([])),
                "historicalAttemptCoverage": if recorded { "recorded" } else { "legacy: original provider attempts may not have been recorded" },
            })
        })
        .collect();
    let shown = &events[..events.len().min(100)];
    let result = json!({
        "workspaceId": workspace,
        "attempts": attempts,
        "agents": agents,
        "hasMoreAgents": exact.is_none() && authorized.len() > cap,
        "nextAgentCursor": selected.last().map_or(Value::Null, |r| or_null(r, "id")),
        "events": shown,
        "hasMoreEvents": events.len() > 100,
        "nextEventCursor": shown.last().map_or(json!(after), |e| or_null(e, "id")),
        "taskStateBoundary": TASK_STATE_BOUNDARY,
    });
    let secrets = vault_values(state, user_id, workspace).await?;
    Ok(redact_credential_data(&result, &secrets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn today_starts_at_local_midnight() {
        let tz = FixedOffset::east_opt(3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 12, 12, 0, 30, 0).unwrap();
        assert_eq!(iso(&start_of_today(&now)), "2026-12-11T23:00:00.000Z");
        let utc = Utc.with_ymd_and_hms(2026, 12, 12, 23, 59, 59).unwrap();
        assert_eq!(iso(&start_of_today(&utc)), "2026-12-12T00:00:00.000Z");
    }

    #[test]
    fn claims_follow_save_verbs_only() {
        let got = claimed_paths(
            "I saved the report to `out/report.md`. Wrote notes.txt, then read data.csv. \
             Saved it. Then `skip.md`. Created https://x.io/a.html and stored it as final.pdf",
        );
        assert_eq!(got, ["out/report.md", "notes.txt", "final.pdf"]);
        // A later verb inside a rejected gap still matches.
        assert_eq!(claimed_paths("saved it. Wrote `x.md`"), ["x.md"]);
    }

    #[test]
    fn claims_confirm_by_path_suffix_or_name() {
        let claims = vec![
            "./a/b.md".to_owned(),
            "c.txt".to_owned(),
            "d.csv".to_owned(),
        ];
        let got = confirm_claims(&claims, &["/ws/out/a/b.md", "/ws/x/c.txt"]);
        let flags: Vec<bool> = got.iter().map(|c| c["confirmed"] == json!(true)).collect();
        assert_eq!(flags, [true, true, false]);
    }

    #[test]
    fn check_summaries() {
        assert_eq!(check_summary(&json!({ "reason": "r" })), json!("r"));
        assert_eq!(
            check_summary(&json!({ "failures": [{ "reason": "a" }, {}, { "reason": "b" }] })),
            json!("a; b")
        );
        assert_eq!(check_summary(&json!({ "failures": [{}] })), Value::Null);
        assert_eq!(
            check_summary(&json!({ "command": "npm test", "exitCode": 1 })),
            json!("npm test · exit 1")
        );
        assert_eq!(check_summary(&json!({ "issues": [] })), json!("no issues"));
        assert_eq!(check_summary(&json!({ "issues": [1] })), json!("1 issue"));
        assert_eq!(
            check_summary(&json!({ "schemaErrors": [1, 2] })),
            json!("2 schema errors")
        );
        assert_eq!(check_summary(&json!({})), Value::Null);
    }

    #[test]
    fn worker_checks_by_node_or_pipeline_lifetime() {
        let agent = json!({ "id": "w1", "swarmNodeId": "n1", "origin": { "pipelineId": "p1" },
            "createdAt": "2026-12-12T10:00:00.000Z", "completedAt": "2026-12-12T10:10:00.000Z" });
        let ev = |node: &str, pipe: &str, at: &str| {
            json!({ "kind": "test", "passed": true, "nodeId": node,
            "pipelineId": pipe, "detail": {}, "createdAt": at })
        };
        let rows = [
            ev("x", "p1", "2026-12-12T10:20:00.000Z"),
            ev("n1", "", "2026-12-12T09:00:00.000Z"),
            ev("x", "p1", "2026-12-12T10:05:00.000Z"),
            ev("w1", "", "2026-12-12T11:00:00.000Z"),
        ];
        let got: Vec<Value> = checks_for_run(&agent, false, &rows, 0)
            .iter()
            .map(|c| c["at"].clone())
            .collect();
        assert_eq!(
            got,
            [
                json!("2026-12-12T09:00:00.000Z"),
                json!("2026-12-12T10:05:00.000Z"),
                json!("2026-12-12T11:00:00.000Z")
            ]
        );
        assert_eq!(checks_for_run(&agent, true, &rows, 0).len(), 1);
    }

    #[test]
    fn activity_query_numbers_follow_node() {
        assert_eq!(activity_limit(None), 30);
        assert_eq!(activity_limit(Some("0")), 30);
        assert_eq!(activity_limit(Some("abc")), 30);
        assert_eq!(activity_limit(Some("2.5")), 30);
        assert_eq!(activity_limit(Some("-4")), 1);
        assert_eq!(activity_limit(Some("500")), 100);
        assert_eq!(activity_limit(Some("5")), 5);
        assert_eq!(after_event_id(Some("12")), 12);
        assert_eq!(after_event_id(Some("-1")), 0);
        assert_eq!(after_event_id(Some("1.5")), 0);
        assert_eq!(after_event_id(None), 0);
    }

    #[test]
    fn agent_id_prefixes() {
        assert!(agent_id_shape("abcd_1-2"));
        assert!(!agent_id_shape("abc"));
        assert!(!agent_id_shape("abcdefgh%"));
        assert_eq!(like_prefix(r"a_b%c\"), r"a\_b\%c\\%");
    }

    #[test]
    fn monitor_interval_and_role_order() {
        assert_eq!(monitor_minutes(10), json!(1));
        assert_eq!(monitor_minutes(90), json!(2));
        assert_eq!(monitor_minutes(150), json!(3));
        let mut ids = ["data", "a-b", "a_b", "a1"];
        ids.sort_by_key(|i| locale_key(i));
        assert_eq!(ids, ["a_b", "a-b", "a1", "data"]);
    }
}
