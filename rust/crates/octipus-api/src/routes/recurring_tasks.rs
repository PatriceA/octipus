//! `/api/recurring-tasks` (src/api/routes/recurring-tasks.ts): recurring
//! tasks as the schedule hooks they are, through `scopedRepos(principal).hooks`
//! and `HookManager` (src/hooks/manager.ts) as SQL, with `getNextCronDate`
//! (src/core/cron-runner.ts) for the next run.
//!
//! Native-safe (consistency audit §3): the cron loop reads hook rows every
//! tick and fires them by id; Node's hook cache only serves event fan-out,
//! which never reaches a schedule hook. Node keeps a create whose action
//! config names a tool or a delivery target (`notifyTargetsError` reads the
//! module switches and the user's linked chats), a create without an action
//! config, a cron expression whose next run Node would compute as an
//! invalid date (a 500 there), and a cron change on a hook with a
//! `scheduledAt` (Node parses it with `new Date`).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method};
use chrono::{DateTime, Local, Utc};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{body_object, escapes_ok, js_ws, opt_str, rows, utf16_len};
use super::notifications::{js_parse_int, query_map};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

/// The hook members `hookToTask` reads, as Drizzle returns them.
const HOOK_JSON: &str = "json_build_object('id', h.id, 'userId', h.user_id, 'name', h.name,
    'description', h.description, 'triggerConfig', h.trigger_config, 'action', h.action,
    'actionConfig', h.action_config, 'isEnabled', h.is_enabled, 'executionCount', h.execution_count,
    'lastExecutedAt', to_char(h.last_executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'nextRunAt', to_char(h.next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'lastError', h.last_error,
    'createdAt', to_char(h.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'updatedAt', to_char(h.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text";

/// `ScopedHookRepo` past the id: the owner (dropped for an admin by id, `$3`)
/// and `workspaceFilter` on `$2`.
const SCOPE: &str = "($3 OR h.user_id = $1::uuid)
    AND ($2::uuid IS NULL OR h.workspace_id = $2::uuid OR h.workspace_id IS NULL)
    AND (h.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = h.workspace_id AND pw.kind = 'personal'))";

/// `SERVER_TRIGGER_CONFIG_KEYS` (src/db/schema/hooks.ts).
const SERVER_KEYS: [&str; 7] = [
    "heartbeatDayKey",
    "heartbeatRunsToday",
    "heartbeatSeen",
    "heartbeatPermissionNotified",
    "heartbeatInFlightUntil",
    "heartbeatInFlightToken",
    "watchState",
];

/// Action config keys `notifyTargetsError` acts on.
const TARGET_KEYS: [&str; 4] = ["toolId", "notifyChannels", "channelType", "channelId"];

// ── getNextCronDate ──────────────────────────────────────────────────────

/// JavaScript `Date` arithmetic on a local wall clock, in ms (`NaN` = an
/// invalid date). Every setter keeps the other fields, overflow carries.
#[derive(Clone, Copy)]
struct LocalMs(f64);

const DAY: f64 = 86_400_000.0;
const HOUR: f64 = 3_600_000.0;
const MINUTE: f64 = 60_000.0;

impl LocalMs {
    fn day(self) -> f64 {
        (self.0 / DAY).floor()
    }
    fn tod(self) -> f64 {
        self.0 - self.day() * DAY
    }
    fn hours(self) -> f64 {
        (self.tod() / HOUR).floor()
    }
    fn minutes(self) -> f64 {
        (self.tod() % HOUR / MINUTE).floor()
    }
    fn sub_minute(self) -> f64 {
        self.tod() % MINUTE
    }
    /// `TimeClip`, as far as the local offset goes.
    fn clip(v: f64) -> Self {
        Self(if v.is_finite() && v.abs() <= 8.64e15 {
            v
        } else {
            f64::NAN
        })
    }
    fn set_minutes(self, m: f64) -> Self {
        Self::clip(self.day() * DAY + self.hours() * HOUR + m.trunc() * MINUTE + self.sub_minute())
    }
    fn set_hours(self, h: f64) -> Self {
        Self::clip(
            self.day() * DAY + h.trunc() * HOUR + self.minutes() * MINUTE + self.sub_minute(),
        )
    }
    fn next_day(self) -> Self {
        Self::clip(self.0 + DAY)
    }
    /// `setSeconds(0); setMilliseconds(0)`.
    fn whole_minute(self) -> Self {
        Self::clip(self.day() * DAY + self.hours() * HOUR + self.minutes() * MINUTE)
    }
}

/// `parseInt(text, 10)` as a number (`NaN` for none).
fn parse_int(text: &str) -> f64 {
    js_parse_int(text).unwrap_or(f64::NAN)
}

/// `^\*\/(\d+)$`.
fn every(part: &str) -> Option<f64> {
    let n = part.strip_prefix("*/")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| parse_int(n))
}

/// `getNextCronDate(expr)` on the local wall clock `now` (ms); `NaN` where
/// Node's `Date` would be invalid.
fn next_cron_local(expr: &str, now: LocalMs) -> LocalMs {
    let parts: Vec<&str> = js_trim(expr)
        .split(js_ws)
        .filter(|p| !p.is_empty())
        .collect();
    let [min_part, hour_part, _, _, _, ..] = parts[..] else {
        // Fallback: an interval in minutes (`parseInt(digits) || 60`).
        let digits: String = expr.chars().filter(char::is_ascii_digit).collect();
        let n = parse_int(&digits);
        let n = if n.is_nan() || n == 0.0 { 60.0 } else { n };
        return LocalMs::clip(now.0 + n * MINUTE);
    };
    if let Some(interval) = every(min_part) {
        let next_min = ((now.minutes() + 1.0) / interval).ceil() * interval;
        let next = if next_min >= 60.0 {
            now.set_hours(now.hours() + 1.0)
                .set_minutes(next_min - 60.0)
        } else {
            now.set_minutes(next_min)
        };
        return next.whole_minute();
    }
    if let Some(interval) = every(hour_part) {
        let next_hour = ((now.hours() + 1.0) / interval).ceil() * interval;
        let next = if next_hour >= 24.0 {
            now.next_day().set_hours(next_hour - 24.0)
        } else {
            now.set_hours(next_hour)
        };
        let m = if min_part == "*" {
            0.0
        } else {
            parse_int(min_part)
        };
        return next
            .set_minutes(if m.is_nan() { 0.0 } else { m })
            .whole_minute();
    }
    let target_min = if min_part == "*" {
        0.0
    } else {
        parse_int(min_part)
    };
    let next = now.set_minutes(target_min).whole_minute();
    if hour_part == "*" {
        if now.minutes() >= target_min {
            return next.set_hours(next.hours() + 1.0);
        }
        return next;
    }
    let next = next.set_hours(parse_int(hour_part));
    if next.0 <= now.0 {
        next.next_day()
    } else {
        next
    }
}

/// `getNextCronDate(expr)` now, as `toISOString`; `None` where Node's date
/// is invalid (or past what chrono holds).
// ponytail: one local offset (now's) for the whole computation; a run across
// a DST change lands an hour off where Node re-reads the offset per setter.
pub(crate) fn next_cron(expr: &str) -> Option<String> {
    let now = Utc::now();
    let offset = f64::from(Local::now().offset().local_minus_utc()) * 1000.0;
    #[allow(clippy::cast_precision_loss)]
    let local = LocalMs(now.timestamp_millis() as f64 + offset);
    let next = next_cron_local(expr, local).0 - offset;
    if !next.is_finite() {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let at = DateTime::<Utc>::from_timestamp_millis(next as i64)?;
    Some(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

// ── hand-over ────────────────────────────────────────────────────────────

/// Requests whose body the route reads (`rest` follows `/api/recurring-tasks`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    (method == Method::POST && rest.is_empty())
        || (method == Method::PATCH && rest.len() > 1 && !rest[1..].contains('/'))
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline. Escaped paths and query strings and bodies that are
/// not plain JSON go to Node as well.
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') || query.is_some_and(|q| !escapes_ok(q)) {
        return true;
    }
    if !reads_body(method, rest) {
        return false;
    }
    let Some(Value::Object(b)) = json_body(headers, body) else {
        return true;
    };
    let cron = b.get("cronExpression").and_then(Value::as_str);
    if *method == Method::POST {
        let config = b.get("actionConfig");
        let targets = match config {
            None | Some(Value::Null) => true,
            Some(Value::Object(c)) => TARGET_KEYS.iter().any(|k| c.contains_key(*k)),
            Some(_) => false,
        };
        return targets || cron.is_some_and(|c| !c.is_empty() && next_cron(c).is_none());
    }
    let Some(cron) = cron else { return false };
    if !cron.is_empty() && next_cron(cron).is_none() {
        return true;
    }
    let id = &rest[1..];
    // A `scheduledAt` already on the hook wins over the new cron in Node.
    !is_uuid(id)
        || sqlx::query_scalar::<_, bool>(
            "SELECT coalesce(trigger_config ? 'scheduledAt', false) FROM hooks WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_optional(db)
        .await
        .map_or(true, |found| found.unwrap_or(false))
}

// ── helpers ──────────────────────────────────────────────────────────────

/// `(user id, workspace id, admin)`; every route here answers anonymity with
/// 200 `Not authenticated` (the API guard refuses it first).
fn scope(p: &Principal) -> Result<(&str, Option<&str>, bool), Reply> {
    let Some(user) = &p.user else {
        return Err(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let ws = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    Ok((&user.id, ws, user.is_admin))
}

macro_rules! scope_or_reply {
    ($p:expr) => {
        match scope(&$p) {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        }
    };
}

fn not_found() -> Reply {
    Reply::ok(json!({ "error": "Task not found" }))
}

/// JavaScript truthiness.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `a || b` over JSON values.
fn or(a: Option<&Value>, b: Value) -> Value {
    if truthy(a) {
        a.cloned().unwrap_or(b)
    } else {
        b
    }
}

/// `hookToTask`: the old recurring-task shape of a schedule hook.
fn hook_to_task(hook: &Value) -> Value {
    let tc = hook.get("triggerConfig").filter(|v| v.is_object());
    let enabled = hook.get("isEnabled").cloned().unwrap_or(Value::Null);
    let status = if !truthy(Some(&enabled)) {
        "paused"
    } else if truthy(hook.get("lastError")) {
        "error"
    } else {
        "active"
    };
    let get = |k: &str| hook.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "id": get("id"),
        "userId": get("userId"),
        "name": get("name"),
        "description": get("description"),
        "cronExpression": or(tc.and_then(|t| t.get("cronExpression")), json!("")),
        "timezone": or(tc.and_then(|t| t.get("timezone")), json!("UTC")),
        "actionType": get("action"),
        "actionConfig": get("actionConfig"),
        "isEnabled": enabled,
        "lastRunAt": get("lastExecutedAt"),
        "nextRunAt": get("nextRunAt"),
        "runCount": get("executionCount"),
        "lastError": get("lastError"),
        "status": status,
        "createdAt": get("createdAt"),
        "updatedAt": get("updatedAt"),
    })
}

fn one_row(text: String) -> Result<Value, Failure> {
    Ok(rows(&[text])?.pop().unwrap_or(Value::Null))
}

/// `ScopedHookRepo.findById` of a schedule hook.
async fn find(
    db: &PgPool,
    (user, ws, admin): (&str, Option<&str>, bool),
    id: &str,
) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {HOOK_JSON} FROM hooks h WHERE h.id = $4::uuid AND {SCOPE} AND h.trigger = 'schedule' LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    text.map(one_row).transpose()
}

/// An optional `t.String()` member of an optional-only body.
fn strings<'a>(b: &'a Map<String, Value>, keys: &[&str]) -> Result<Vec<Option<&'a str>>, Failure> {
    keys.iter().map(|k| opt_str(b, k)).collect()
}

/// A required `t.String({ minLength: 1 })` member.
fn required<'a>(b: &'a Map<String, Value>, key: &str) -> Result<&'a str, Failure> {
    match opt_str(b, key)? {
        Some(s) if utf16_len(s) >= 1 => Ok(s),
        _ => Err(Failure::Validation("body".into())),
    }
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/recurring-tasks`: the caller's schedule hooks, newest first.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, ws, _) = scope_or_reply!(principal);
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {HOOK_JSON} FROM hooks h WHERE {SCOPE} AND h.trigger = 'schedule' ORDER BY h.created_at DESC"
    )))
    .bind(user)
    .bind(ws)
    .bind(false)
    .fetch_all(state.db()?)
    .await?;
    let tasks: Vec<Value> = rows(&texts)?.iter().map(hook_to_task).collect();
    Ok(Reply::ok(json!({ "tasks": tasks })))
}

/// `GET /api/recurring-tasks/{id}`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let scope = scope_or_reply!(principal);
    Ok(match find(state.db()?, scope, &id).await? {
        Some(hook) => Reply::ok(json!({ "task": hook_to_task(&hook) })),
        None => not_found(),
    })
}

/// `POST /api/recurring-tasks`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let name = required(&b, "name")?;
    let cron = required(&b, "cronExpression")?;
    let action = required(&b, "actionType")?;
    let [description, timezone] = strings(&b, &["description", "timezone"])?[..] else {
        return Err(Failure::internal("body members"));
    };
    let Some(config) = b.get("actionConfig") else {
        return Err(Failure::Validation("body".into()));
    };
    let (user, _, _) = scope_or_reply!(principal);
    let timezone = timezone.filter(|t| !t.is_empty()).unwrap_or("UTC");
    let action = if matches!(action, "spawn_agent" | "execute_tool" | "webhook") {
        action
    } else {
        "spawn_agent"
    };
    let next = next_cron(cron).ok_or_else(|| Failure::internal("Invalid time value"))?;
    let trigger = json!({ "cronExpression": cron, "timezone": timezone });
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO hooks AS h (user_id, name, description, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, $2, $3, 'schedule', $4::jsonb, $5::action_type, $6::jsonb, true, $7::timestamptz)
         RETURNING {HOOK_JSON}"
    )))
    .bind(user)
    .bind(name)
    .bind(description)
    .bind(js::stringify(&trigger))
    .bind(action)
    .bind(js::stringify(config))
    .bind(next)
    .fetch_one(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "task": hook_to_task(&one_row(text)?) })))
}

/// `PATCH /api/recurring-tasks/{id}` `{ name?, description?, cronExpression?, timezone?, isEnabled? }`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let [name, description, cron, timezone] =
        strings(&b, &["name", "description", "cronExpression", "timezone"])?[..]
    else {
        return Err(Failure::internal("body members"));
    };
    let enabled = match b.get("isEnabled") {
        None => None,
        Some(Value::Bool(e)) => Some(*e),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let scope = scope_or_reply!(principal);
    let db = state.db()?;
    let Some(existing) = find(db, scope, &id).await? else {
        return Ok(not_found());
    };
    // `{ ...existing.triggerConfig, cronExpression, timezone }` without the
    // server-owned keys, which the UPDATE keeps from the row.
    // ponytail: a trigger config that is not an object is read as `{}`;
    // Node spreads a string's characters. Only other code could store one.
    let (trigger, next) = match cron {
        None => (None, None),
        Some(cron) => {
            let tc = existing.get("triggerConfig").and_then(Value::as_object);
            let mut user_keys = tc.cloned().unwrap_or_default();
            let tz = if let Some(t) = timezone.filter(|t| !t.is_empty()) {
                json!(t)
            } else {
                or(tc.and_then(|t| t.get("timezone")), json!("UTC"))
            };
            user_keys.insert("cronExpression".into(), json!(cron));
            user_keys.insert("timezone".into(), tz.clone());
            let next = if cron.is_empty() {
                None
            } else {
                // `(timezone as string) || 'UTC'`: the next run ignores it.
                Some(next_cron(cron).ok_or_else(|| Failure::internal("Invalid time value"))?)
            };
            for k in SERVER_KEYS {
                user_keys.remove(k);
            }
            (Some(js::stringify(&Value::Object(user_keys))), next)
        }
    };
    let keys: Vec<&str> = SERVER_KEYS.to_vec();
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE hooks AS h SET
           name = CASE WHEN $2 THEN $3 ELSE h.name END,
           description = CASE WHEN $4 THEN $5 ELSE h.description END,
           is_enabled = coalesce($6, h.is_enabled),
           last_error = CASE WHEN $6 THEN NULL ELSE h.last_error END,
           trigger_config = CASE WHEN $7::jsonb IS NULL THEN h.trigger_config ELSE $7::jsonb || coalesce(
             (SELECT jsonb_object_agg(kv.key, kv.value) FROM jsonb_each(h.trigger_config) AS kv WHERE kv.key = ANY($9::text[])),
             '{{}}'::jsonb) END,
           next_run_at = CASE WHEN $8::timestamptz IS NULL THEN h.next_run_at ELSE $8::timestamptz END,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE h.id = $1::uuid RETURNING {HOOK_JSON}"
    )))
    .bind(&id)
    .bind(name.is_some())
    .bind(name)
    .bind(description.is_some())
    .bind(description)
    .bind(enabled)
    .bind(trigger)
    .bind(next)
    .bind(&keys)
    .fetch_optional(db)
    .await?;
    Ok(match text {
        Some(t) => Reply::ok(json!({ "task": hook_to_task(&one_row(t)?) })),
        None => not_found(),
    })
}

/// `GET /api/recurring-tasks/{id}/executions?limit&offset`: newest first.
pub(crate) async fn executions(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let scope = scope_or_reply!(principal);
    let db = state.db()?;
    if find(db, scope, &id).await?.is_none() {
        return Ok(not_found());
    }
    // `query.x ? parseInt(x) : default`, then the manager's `|| 50` / `|| 0`;
    // Drizzle drops a negative (or `NaN`) limit and any falsy offset.
    let num = |k: &str, d: f64| match q.get(k).filter(|v| !v.is_empty()) {
        Some(v) => parse_int(v),
        None => d,
    };
    let limit = num("limit", 20.0);
    let limit = if limit.is_nan() || limit == 0.0 {
        50.0
    } else {
        limit
    };
    let offset = num("offset", 0.0);
    let offset = if offset.is_nan() { 0.0 } else { offset };
    // `parseInt` gives integers; past `bigint` Postgres refuses the bound.
    let bound = |n: f64| {
        #[allow(clippy::cast_possible_truncation)]
        (n.abs() < 9.2e18)
            .then_some(n as i64)
            .ok_or_else(|| Failure::internal("bigint out of range"))
    };
    let limit = if limit >= 0.0 {
        Some(bound(limit)?)
    } else {
        None
    };
    let offset = bound(offset)?;
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('id', e.id, 'hookId', e.hook_id, 'recurringTaskId', e.recurring_task_id,
            'userId', e.user_id, 'source', e.source, 'status', e.status, 'triggerType', e.trigger_type,
            'actionType', e.action_type, 'result', e.result, 'error', e.error, 'durationMs', e.duration_ms,
            'triggerContext', e.trigger_context,
            'createdAt', to_char(e.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text
         FROM hook_executions e WHERE e.hook_id = $1::uuid
         ORDER BY e.created_at DESC LIMIT $2 OFFSET $3",
    )
    .bind(&id)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let total: i32 =
        sqlx::query_scalar("SELECT count(*)::int FROM hook_executions WHERE hook_id = $1::uuid")
            .bind(&id)
            .fetch_one(db)
            .await?;
    Ok(Reply::ok(
        json!({ "executions": rows(&texts)?, "total": total }),
    ))
}

/// `DELETE /api/recurring-tasks/{id}`.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let scope = scope_or_reply!(principal);
    let db = state.db()?;
    if find(db, scope, &id).await?.is_none() {
        return Ok(not_found());
    }
    let gone = sqlx::query("DELETE FROM hooks WHERE id = $1::uuid")
        .bind(&id)
        .execute(db)
        .await?
        .rows_affected();
    Ok(Reply::ok(json!({ "deleted": gone > 0 })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-25T10:20:30.400 on the local clock.
    const NOW: f64 = 1_795_602_030_400.0;

    fn at(expr: &str) -> String {
        let v = next_cron_local(expr, LocalMs(NOW)).0;
        if v.is_nan() {
            return "NaN".into();
        }
        #[allow(clippy::cast_possible_truncation)]
        DateTime::<Utc>::from_timestamp_millis(v as i64)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3f")
            .to_string()
    }

    #[test]
    fn next_cron_matches_node() {
        // Expected values: src/core/cron-runner.ts run under TZ=UTC with this clock.
        for (expr, want) in [
            ("0 9 * * *", "2026-11-26T09:00:00.000"),
            ("30 11 * * *", "2026-11-25T11:30:00.000"),
            ("20 10 * * *", "2026-11-26T10:20:00.000"),
            ("*/15 * * * *", "2026-11-25T10:30:00.000"),
            ("*/7 * * * *", "2026-11-25T10:21:00.000"),
            ("*/50 * * * *", "2026-11-25T10:50:00.000"),
            ("*/90 * * * *", "2026-11-25T11:30:00.000"),
            ("30 */2 * * *", "2026-11-25T12:30:00.000"),
            ("x */5 * * *", "2026-11-25T15:00:00.000"),
            ("0 */30 * * *", "2026-11-26T06:00:00.000"),
            ("45 * * * *", "2026-11-25T10:45:00.000"),
            ("10 * * * *", "2026-11-25T11:10:00.000"),
            ("75 23 * * *", "2026-11-25T23:15:00.000"),
            ("every 5", "2026-11-25T10:25:30.400"),
            ("nothing", "2026-11-25T11:20:30.400"),
            ("", "2026-11-25T11:20:30.400"),
            ("*/0 * * * *", "NaN"),
            ("abc 9 * * *", "NaN"),
            ("5 abc * * *", "NaN"),
        ] {
            assert_eq!(at(expr), want, "{expr}");
        }
    }

    #[test]
    fn hook_to_task_reads_like_node() {
        let t = hook_to_task(&json!({
            "id": "i", "triggerConfig": { "cronExpression": "", "timezone": 0 },
            "isEnabled": true, "lastError": "", "action": "webhook",
        }));
        assert_eq!(t["cronExpression"], "");
        assert_eq!(t["timezone"], "UTC");
        assert_eq!(t["status"], "active");
        let t =
            hook_to_task(&json!({ "triggerConfig": "x", "isEnabled": true, "lastError": "boom" }));
        assert_eq!(
            (t["cronExpression"].clone(), t["status"].clone()),
            (json!(""), json!("error"))
        );
        assert_eq!(
            hook_to_task(&json!({ "isEnabled": false, "lastError": "boom" }))["status"],
            "paused"
        );
    }

    #[test]
    fn body_routes() {
        assert!(reads_body(&Method::POST, ""));
        assert!(reads_body(&Method::PATCH, "/abc"));
        assert!(!reads_body(&Method::PATCH, "/abc/executions"));
        assert!(!reads_body(&Method::GET, ""));
    }
}
