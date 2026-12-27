//! `/api/hooks` (src/api/routes/hooks.ts): the user's hooks through
//! `scopedRepos(principal).hooks` and `HookManager`'s CRUD
//! (src/hooks/manager.ts) as SQL, the daily briefing
//! (src/core/briefing.ts), suggestions (src/hooks/suggestions.ts) and the
//! test fire, which runs through the scheduler's hook pipeline
//! ([`crate::schedule_fire::trigger_by_id`]).
//!
//! Node's `HookManager` reloads an in-process cache after each write; Rust
//! has none: the cron loop and the webhook receivers read hook rows fresh.
//! The two hook-history reads live in `hook_history.rs`, the inbound
//! webhooks in `hooks/webhooks.rs`.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post};
use chrono::{DateTime, Utc};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::SCOPE;
use super::next_cron;
use crate::pipeline::auth::User;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};
use crate::routes::notes::{body_object, rows};
use crate::schedule_fire::{self, Fire};
use crate::{AppState, NativeRoute};

#[path = "hooks/rules.rs"]
pub(crate) mod rules;
#[path = "hooks/suggestions.rs"]
mod suggestions;
#[path = "hooks/webhooks.rs"]
pub(crate) mod webhooks;

use rules::{WatchHook, js_string};

/// `VALID_TRIGGERS`.
const VALID_TRIGGERS: [&str; 9] = [
    "message_received",
    "agent_started",
    "agent_completed",
    "agent_failed",
    "tool_executed",
    "permission_requested",
    "schedule",
    "webhook",
    "heartbeat",
];
/// `VALID_ACTIONS`.
const VALID_ACTIONS: [&str; 5] = [
    "notify",
    "spawn_agent",
    "webhook",
    "n8n_workflow",
    "execute_tool",
];
/// `TEST_CHANNEL_TYPES`.
const TEST_CHANNEL_TYPES: [&str; 9] = [
    "telegram",
    "teams",
    "slack",
    "discord",
    "mattermost",
    "whatsapp",
    "webchat",
    "api",
    "qa-demo",
];

/// A hook row as Drizzle's `select()` returns it.
const HOOK_ROW: &str = r#"json_build_object('id', h.id, 'userId', h.user_id,
    'workspaceId', h.workspace_id, 'name', h.name, 'description', h.description,
    'trigger', h.trigger, 'triggerConfig', h.trigger_config, 'action', h.action,
    'actionConfig', h.action_config, 'conditions', h.conditions, 'isEnabled', h.is_enabled,
    'priority', h.priority, 'maxExecutions', h.max_executions,
    'executionCount', h.execution_count, 'cooldownMs', h.cooldown_ms,
    'lastExecutedAt', to_char(h.last_executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'nextRunAt', to_char(h.next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'lastError', h.last_error, 'sessionId', h.session_id, 'metadata', h.metadata,
    'createdAt', to_char(h.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(h.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

fn not_authenticated() -> Reply {
    Reply::ok(json!({ "error": "Not authenticated" }))
}

fn bad_request(error: impl Into<String>) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": error.into() }))
}

fn not_found() -> Reply {
    Reply::ok(json!({ "error": "Hook not found" }))
}

/// `scopedRepos(principal)` past the auth check: the user and the personal
/// workspace filter, or the personal door's 500 for a space principal.
fn caller(p: &Principal) -> Result<Result<(&User, Option<&str>), Reply>, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Err(not_authenticated()));
    };
    match p.workspace.as_ref() {
        Some(Workspace::Shared { .. }) => Err(Failure::internal(
            "Personal repositories reached with a space principal; use contentRepos(principal)",
        )),
        Some(Workspace::Personal { id }) => Ok(Ok((user, Some(id.as_str())))),
        None => Ok(Ok((user, None))),
    }
}

/// `scopedRepos(principal).hooks.findById(id)`.
async fn find(
    db: &PgPool,
    user: &User,
    ws: Option<&str>,
    id: &str,
) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {HOOK_ROW} FROM hooks h WHERE h.id = $4::uuid AND {SCOPE} LIMIT 1"
    )))
    .bind(&user.id)
    .bind(ws)
    .bind(user.is_admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `withInvalidTargets(rows)`: each hook with the targets it may no longer
/// send to.
async fn with_invalid_targets(db: &PgPool, hooks: Vec<Value>) -> Result<Vec<Value>, Failure> {
    let mut out = Vec::with_capacity(hooks.len());
    for mut h in hooks {
        let config = h["actionConfig"].clone();
        let invalid: Vec<Value> = if rules::hook_config_targets(&config).is_empty() {
            vec![]
        } else {
            let owner = h["userId"].as_str().unwrap_or_default().to_owned();
            rules::invalid_hook_targets(db, &owner, &config, None)
                .await?
                .into_iter()
                .map(|(t, _)| Value::String(t))
                .collect()
        };
        h["invalidTargets"] = Value::Array(invalid);
        out.push(h);
    }
    Ok(out)
}

// ── body schemas (TypeBox) ───────────────────────────────────────────────

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// Check one member: `Ok(())` when absent and optional, or of the kind.
fn member(
    b: &Map<String, Value>,
    key: &str,
    required: bool,
    ok: fn(&Value) -> bool,
) -> Result<(), Failure> {
    match b.get(key) {
        None if required => Err(invalid()),
        None => Ok(()),
        Some(v) if ok(v) => Ok(()),
        Some(_) => Err(invalid()),
    }
}

/// `t.Object({ name, description?, trigger, triggerConfig: Any, action,
/// actionConfig: Any, conditions?, isEnabled?, priority?, maxExecutions?,
/// cooldownMs? })`; only the declared members are kept (Elysia's normalize).
fn create_body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    let b = body_object(bytes)?;
    member(&b, "name", true, Value::is_string)?;
    member(&b, "description", false, Value::is_string)?;
    member(&b, "trigger", true, Value::is_string)?;
    member(&b, "triggerConfig", true, |_| true)?;
    member(&b, "action", true, Value::is_string)?;
    member(&b, "actionConfig", true, |_| true)?;
    common_members(&b)?;
    Ok(keep(
        b,
        &[
            "name",
            "description",
            "trigger",
            "triggerConfig",
            "action",
            "actionConfig",
            "conditions",
            "isEnabled",
            "priority",
            "maxExecutions",
            "cooldownMs",
        ],
    ))
}

fn common_members(b: &Map<String, Value>) -> Result<(), Failure> {
    member(b, "conditions", false, Value::is_array)?;
    member(b, "isEnabled", false, Value::is_boolean)?;
    member(b, "priority", false, Value::is_number)?;
    member(b, "maxExecutions", false, |v| v.is_number() || v.is_null())?;
    member(b, "cooldownMs", false, Value::is_number)
}

/// The PATCH body: every member optional.
fn patch_body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    let b = body_object(bytes)?;
    member(&b, "name", false, Value::is_string)?;
    member(&b, "description", false, Value::is_string)?;
    common_members(&b)?;
    Ok(keep(
        b,
        &[
            "name",
            "description",
            "triggerConfig",
            "actionConfig",
            "conditions",
            "isEnabled",
            "priority",
            "maxExecutions",
            "cooldownMs",
        ],
    ))
}

fn keep(mut b: Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    b.retain(|k, _| keys.contains(&k.as_str()));
    b
}

// ── HookManager writes ───────────────────────────────────────────────────

/// `new Date(scheduledAt)` as ISO text, or Drizzle's `Invalid time value`.
// ponytail: RFC 3339 only, as octipus-tools' scheduling does; JavaScript's
// Date parser also takes date-only and zone-less forms.
fn js_date(v: &Value) -> Result<String, Failure> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|at| {
            at.with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        })
        .ok_or_else(|| Failure::internal("Invalid time value"))
}

/// `getNextCronDate(cronExpression)`: a non-string has no `trim` (Node's
/// `TypeError`), an invalid date is Drizzle's error.
fn cron_next(v: &Value) -> Result<String, Failure> {
    let cron = v
        .as_str()
        .ok_or_else(|| Failure::internal("cronExpr.trim is not a function"))?;
    next_cron(cron).ok_or_else(|| Failure::internal("Invalid time value"))
}

/// What `createHook` / `updateHook` set for a schedule: `nextRunAt` from
/// `scheduledAt` (which wins) or `cronExpression`.
pub(super) fn next_run(config: &Map<String, Value>) -> Result<Option<String>, Failure> {
    if config.get("scheduledAt").is_some_and(js::truthy) {
        js_date(&config["scheduledAt"]).map(Some)
    } else if config.get("cronExpression").is_some_and(js::truthy) {
        cron_next(&config["cronExpression"]).map(Some)
    } else {
        Ok(None)
    }
}

/// A JSON scalar as the text node-postgres sends for it.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(js::number_to_string(n.as_f64().unwrap_or(f64::NAN))),
        other => Some(other.to_string()),
    }
}

/// The fields of `HookManager.createHook(data)`.
struct NewHook<'a> {
    user: &'a str,
    name: &'a Value,
    description: Option<&'a Value>,
    trigger: &'a str,
    trigger_config: Map<String, Value>,
    action: &'a str,
    action_config: &'a Value,
    conditions: Option<&'a Value>,
    is_enabled: bool,
    priority: Option<&'a Value>,
    max_executions: Option<&'a Value>,
    cooldown_ms: Option<&'a Value>,
}

/// `HookManager.createHook(data)`: the stored row.
async fn create_hook(db: &PgPool, h: NewHook<'_>) -> Result<Value, Failure> {
    let mut max = h.max_executions.and_then(text);
    let mut next = None;
    if h.trigger == "schedule" {
        next = next_run(&h.trigger_config)?;
        // A one-time datetime task runs once unless told otherwise.
        if h.trigger_config.get("scheduledAt").is_some_and(js::truthy)
            && !h.max_executions.is_some_and(js::truthy)
        {
            max = Some("1".into());
        }
    }
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO hooks AS h (user_id, name, description, trigger, trigger_config, action, action_config,
            conditions, is_enabled, priority, max_executions, cooldown_ms, next_run_at)
         VALUES ($1::uuid, $2, $3, $4::trigger_type, $5::jsonb, $6::action_type, $7::jsonb,
            coalesce($8::jsonb, '[]'::jsonb), $9, coalesce($10::integer, 0), $11::integer,
            coalesce($12::integer, 0), $13::timestamptz)
         RETURNING {HOOK_ROW}"
    )))
    .bind(h.user)
    .bind(text(h.name))
    .bind(h.description.and_then(text))
    .bind(h.trigger)
    .bind(Value::Object(h.trigger_config).to_string())
    .bind(h.action)
    .bind(h.action_config.to_string())
    .bind(h.conditions.map(Value::to_string))
    .bind(h.is_enabled)
    .bind(h.priority.and_then(text))
    .bind(max)
    .bind(h.cooldown_ms.and_then(text))
    .bind(next)
    .fetch_one(db)
    .await?;
    Ok(rows(&[row])?.remove(0))
}

/// `HookManager.updateHook(id, patch)`: the row after the edit, or `null`
/// when it is gone. The server-held trigger config keys are kept from the
/// stored row in the same statement.
async fn update_hook(db: &PgPool, id: &str, patch: &Map<String, Value>) -> Result<Value, Failure> {
    let mut sets: Vec<String> = Vec::new();
    let mut binds: Vec<Option<String>> = Vec::new();
    let mut set = |expr: &str, bind: Option<String>| {
        binds.push(bind);
        sets.push(expr.replace("$n", &format!("${}", binds.len())));
    };
    if let Some(Value::Object(c)) = patch.get("triggerConfig") {
        if let Some(at) = next_run(c)? {
            set("next_run_at = $n::timestamptz", Some(at));
        }
        let keys = super::SERVER_KEYS.map(|k| format!("'{k}'")).join(", ");
        set(
            &format!(
                "trigger_config = $n::jsonb || coalesce((SELECT jsonb_object_agg(kv.key, kv.value) \
                 FROM jsonb_each(h.trigger_config) AS kv WHERE kv.key IN ({keys})), '{{}}'::jsonb)"
            ),
            Some(Value::Object(c.clone()).to_string()),
        );
    }
    for (key, expr) in [
        ("name", "name = $n"),
        ("description", "description = $n"),
        ("actionConfig", "action_config = $n::jsonb"),
        ("conditions", "conditions = $n::jsonb"),
        ("isEnabled", "is_enabled = $n::boolean"),
        ("priority", "priority = $n::integer"),
        ("maxExecutions", "max_executions = $n::integer"),
        ("cooldownMs", "cooldown_ms = $n::integer"),
    ] {
        if let Some(v) = patch.get(key) {
            let bind = if expr.ends_with("::jsonb") {
                Some(v.to_string())
            } else {
                text(v)
            };
            set(expr, bind);
        }
    }
    sets.push("updated_at = now()".into());
    let sql = format!(
        "UPDATE hooks AS h SET {} WHERE h.id = ${}::uuid RETURNING {HOOK_ROW}",
        sets.join(", "),
        binds.len() + 1
    );
    let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql));
    for b in binds {
        q = q.bind(b);
    }
    let row = q.bind(id).fetch_optional(db).await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?
        .pop()
        .unwrap_or(Value::Null))
}

/// Set or drop `triggerConfig.watch` after [`rules::check_schedule_watch`].
fn apply_watch(config: &mut Map<String, Value>, watch: Option<Vec<Value>>) {
    match watch {
        Some(list) => {
            config.insert("watch".into(), Value::Array(list));
        }
        None => {
            config.remove("watch");
        }
    }
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/hooks`.
async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {HOOK_ROW} FROM hooks h WHERE h.user_id = $1::uuid AND {SCOPE} ORDER BY h.created_at DESC"
    )))
    .bind(&user.id)
    .bind(ws)
    .bind(false)
    .fetch_all(db)
    .await?;
    let hooks = with_invalid_targets(db, rows(&texts)?).await?;
    Ok(Reply::ok(json!({ "hooks": hooks })))
}

/// `GET /api/hooks/{id}`.
async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    let Some(hook) = find(db, user, ws, &id).await? else {
        return Ok(not_found());
    };
    let mut out = with_invalid_targets(db, vec![hook]).await?;
    Ok(Reply::ok(out.remove(0)))
}

/// `POST /api/hooks` (`idempotent('hooks.create')`).
async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let b = create_body(&bytes)?;
    let Some(user) = p.user.clone() else {
        return Ok(not_authenticated().into_response());
    };
    let fingerprint = json!({ "params": {}, "body": b });
    let db = state.db()?.clone();
    crate::routes::sessions::idempotent::run(
        &db,
        &headers,
        &user.id,
        "hooks.create",
        &fingerprint,
        || {
            let state = state.clone();
            let b = b.clone();
            let user = user.id.clone();
            async move { create_inner(&state, &user, &b).await }
        },
    )
    .await
}

async fn create_inner(
    state: &AppState,
    user: &str,
    b: &Map<String, Value>,
) -> Result<Reply, Failure> {
    let trigger = b["trigger"].as_str().unwrap_or_default();
    let action = b["action"].as_str().unwrap_or_default();
    if !VALID_TRIGGERS.contains(&trigger) {
        return Ok(Reply::ok(
            json!({ "error": format!("Invalid trigger type: {trigger}") }),
        ));
    }
    if !VALID_ACTIONS.contains(&action) {
        return Ok(Reply::ok(
            json!({ "error": format!("Invalid action type: {action}") }),
        ));
    }
    let native = native(state)?;
    let db = &native.db;
    let mut trigger_config = rules::sanitize_trigger_config(b.get("triggerConfig"));
    if let Some(e) = rules::role_heartbeat_error(db, user, trigger, &trigger_config, None).await? {
        return Ok(bad_request(e));
    }
    let tc = Value::Object(trigger_config.clone());
    if let Some(e) = rules::run_limit_error(&tc) {
        return Ok(bad_request(e));
    }
    let watch = rules::check_schedule_watch(&WatchHook {
        trigger,
        trigger_config: &tc,
        action,
        action_config: &b["actionConfig"],
    });
    match watch {
        Err(e) => return Ok(bad_request(e)),
        Ok(w) => apply_watch(&mut trigger_config, w),
    }
    if let Some(e) = rules::notify_targets_error(native, user, &b["actionConfig"], None).await? {
        return Ok(bad_request(e));
    }
    let hook = create_hook(
        db,
        NewHook {
            user,
            name: &b["name"],
            description: b.get("description"),
            trigger,
            trigger_config,
            action,
            action_config: &b["actionConfig"],
            conditions: b.get("conditions"),
            is_enabled: b.get("isEnabled").and_then(Value::as_bool).unwrap_or(true),
            priority: b.get("priority"),
            max_executions: b.get("maxExecutions"),
            cooldown_ms: b.get("cooldownMs"),
        },
    )
    .await?;
    Ok(Reply::ok(hook))
}

/// `PATCH /api/hooks/{id}`.
async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = patch_body(&bytes)?;
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let native = native(&state)?;
    let db = &native.db;
    let Some(existing) = find(db, user, ws, &id).await? else {
        return Ok(not_found());
    };
    let owner = existing["userId"].as_str().unwrap_or_default();
    let trigger = existing["trigger"].as_str().unwrap_or_default();
    let action = existing["action"].as_str().unwrap_or_default();
    let mut patch = body.clone();
    let tc_changed = body.contains_key("triggerConfig");
    if tc_changed {
        let clean = rules::sanitize_trigger_config(body.get("triggerConfig"));
        if let Some(e) = rules::role_heartbeat_error(db, owner, trigger, &clean, Some(&id)).await? {
            return Ok(bad_request(e));
        }
        let clean = Value::Object(clean);
        if let Some(e) = rules::run_limit_error(&clean) {
            return Ok(bad_request(e));
        }
        patch.insert("triggerConfig".into(), clean);
    }
    if !tc_changed
        && body.get("isEnabled") == Some(&Value::Bool(true))
        && let Value::Object(mut config) = existing["triggerConfig"].clone()
        && config.remove("proposal").is_some()
    {
        // Switched on elsewhere: an agent's proposal is accepted with it.
        patch.insert("triggerConfig".into(), Value::Object(config));
    }
    if tc_changed || body.contains_key("actionConfig") {
        // `after`, with `??` falling back to the stored configs.
        let next_trigger_config = patch
            .get("triggerConfig")
            .cloned()
            .unwrap_or_else(|| existing["triggerConfig"].clone());
        let next_action_config = body
            .get("actionConfig")
            .filter(|v| !v.is_null())
            .unwrap_or(&existing["actionConfig"]);
        let before = WatchHook {
            trigger,
            trigger_config: &existing["triggerConfig"],
            action,
            action_config: &existing["actionConfig"],
        };
        let after = WatchHook {
            trigger,
            trigger_config: &next_trigger_config,
            action,
            action_config: next_action_config,
        };
        if let Some(e) = rules::watch_edit_error(&before, &after, tc_changed) {
            return Ok(bad_request(e));
        }
        if tc_changed && let Some(Value::Object(c)) = patch.get_mut("triggerConfig") {
            apply_watch(c, rules::check_schedule_watch(&after).ok().flatten());
        }
    }
    if let Some(ac) = body.get("actionConfig")
        && let Some(e) =
            rules::notify_targets_error(native, owner, ac, Some(&existing["actionConfig"])).await?
    {
        return Ok(bad_request(e));
    }
    if body.get("isEnabled") == Some(&Value::Bool(true)) {
        octipus_tools::resume_schedule(db, &id).await?;
    }
    Ok(Reply::ok(update_hook(db, &id, &patch).await?))
}

/// `DELETE /api/hooks/{id}`.
async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    if find(db, user, ws, &id).await?.is_none() {
        return Ok(not_found());
    }
    let deleted = sqlx::query("DELETE FROM hooks WHERE id = $1::uuid")
        .bind(&id)
        .execute(db)
        .await?
        .rows_affected()
        > 0;
    Ok(Reply::ok(json!({ "deleted": deleted })))
}

/// `POST /api/hooks/{id}/toggle`.
async fn toggle(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::Bool(enabled)) = b.get("enabled") else {
        return Err(invalid());
    };
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    if find(db, user, ws, &id).await?.is_none() {
        return Ok(not_found());
    }
    if *enabled {
        octipus_tools::resume_schedule(db, &id).await?;
    }
    let success =
        sqlx::query(
            "UPDATE hooks SET is_enabled = $1, updated_at = now(),
                trigger_config = CASE WHEN $1 THEN trigger_config - 'proposal' ELSE trigger_config END
             WHERE id = $2::uuid",
        )
            .bind(enabled)
            .bind(&id)
            .execute(db)
            .await?
            .rows_affected()
            > 0;
    Ok(Reply::ok(json!({ "success": success, "enabled": enabled })))
}

// ── daily briefing ───────────────────────────────────────────────────────

/// `DAILY_BRIEFING_HOOK_NAME`, `DAILY_BRIEFING_CRON`.
const BRIEFING_NAME: &str = "Daily Briefing";
const BRIEFING_CRON: &str = "0 8 * * 1-5";

/// `LEGACY_PROMPTS`: the seeded prompts a row may still hold unedited.
fn legacy_prompts() -> [String; 3] {
    const HEAD: &str = "Prepare my daily briefing for today. Use only what tools actually return; skip any section whose integration is not connected, and say so in one line instead of inventing content.";
    const AWAY: &str = "0. While I was away: a \"While you were away\" block precedes this message with what finished, failed or is waiting on me since yesterday. Lead with it — approvals and failures first — and do not re-query what it already lists.";
    const TODO_1: &str = "1. To-dos: list_tasks — overdue first, then due today, then the top open items by priority. Name the ones that came from email or research so I know where they came from.";
    const TODO_2: &str = "1. To-dos: list_tasks with view \"next\" — it returns open tasks already ranked (overdue, due today, high priority, new from email/research, due this week) with a reason each. Show the top items in that order with their reasons; do not re-sort them.";
    const TAIL: [&str; 6] = [
        "2. Calendar: if a calendar tool is available, today's events with times; flag conflicts and anything without an agenda.",
        "3. Inbox: if a mail tool is available, unread mail since yesterday — the ones that need a reply or a decision, grouped by sender. Do not summarize newsletters.",
        "4. Code: if GitHub is available, my open pull requests (review state, failing checks) and issues assigned to me.",
        "5. Notifications: anything unread that needs me.",
        "",
        "Finish with \"Next three\": the three actions I should take first today, one line each, with the reason. Keep the whole briefing scannable — bullets, not paragraphs.",
    ];
    let build = |lines: &[&str]| {
        let mut all = vec![HEAD, ""];
        all.extend_from_slice(lines);
        all.extend_from_slice(&TAIL);
        all.join("\n")
    };
    [build(&[TODO_1]), build(&[TODO_2]), build(&[AWAY, TODO_2])]
}

/// `ensureDailyBriefingHook(userId, { timezone, cronExpression })`: the id.
async fn ensure_daily_briefing(
    db: &PgPool,
    user: &str,
    timezone: Option<&str>,
    cron: Option<&str>,
) -> Result<String, Failure> {
    let timezone = timezone.unwrap_or("UTC");
    let cron = cron.unwrap_or(BRIEFING_CRON);
    let existing: Option<(String, bool, String, String)> = sqlx::query_as(
        "SELECT id::text, is_enabled, trigger_config::text, action_config::text FROM hooks
          WHERE user_id = $1::uuid AND trigger = 'schedule' AND name = $2 LIMIT 1",
    )
    .bind(user)
    .bind(BRIEFING_NAME)
    .fetch_optional(db)
    .await?;
    let prompt = crate::routes::auth_login::daily_briefing_prompt();
    let parse =
        |t: &str| serde_json::from_str::<Value>(t).map_err(|e| Failure::internal(e.to_string()));
    let Some((id, enabled, tc, ac)) = existing else {
        let next = next_cron(cron).ok_or_else(|| Failure::internal("Invalid time value"))?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
             VALUES ($1::uuid, $2, $3, 'schedule'::trigger_type, $4::jsonb, 'spawn_agent'::action_type, $5::jsonb, true, $6::timestamptz)
             RETURNING id::text",
        )
        .bind(user)
        .bind(BRIEFING_NAME)
        .bind("Weekday-morning digest: to-dos, calendar, inbox, code, notifications — and the three things to do first.")
        .bind(json!({ "cronExpression": cron, "timezone": timezone }).to_string())
        .bind(json!({ "agentPrompt": prompt, "orchestrated": true, "notifyRoot": true, "awayDigestHours": 24 }).to_string())
        .bind(next)
        .fetch_one(db)
        .await?;
        return Ok(id);
    };
    // Rows seeded before the away digest: the flag always, the prompt only
    // while it is still the seed's text.
    let (tc, ac) = (parse(&tc)?, parse(&ac)?);
    let mut cfg = ac.as_object().cloned().unwrap_or_default();
    let mut upgraded = false;
    if !cfg.contains_key("awayDigestHours") {
        cfg.insert("awayDigestHours".into(), json!(24));
        upgraded = true;
    }
    if let Some(Value::String(p)) = cfg.get("agentPrompt")
        && legacy_prompts().contains(p)
    {
        cfg.insert("agentPrompt".into(), prompt.into());
        upgraded = true;
    }
    let action_config = upgraded.then(|| Value::Object(cfg).to_string());
    if !enabled {
        let stored = tc.get("cronExpression").filter(|v| !v.is_null());
        let next = match stored {
            Some(v) => cron_next(v)?,
            None => next_cron(cron).ok_or_else(|| Failure::internal("Invalid time value"))?,
        };
        sqlx::query(
            "UPDATE hooks SET action_config = coalesce($2::jsonb, action_config), is_enabled = true,
                next_run_at = $3::timestamptz, last_error = NULL, updated_at = now()
              WHERE id = $1::uuid",
        )
        .bind(&id)
        .bind(action_config)
        .bind(next)
        .execute(db)
        .await?;
    } else if let Some(c) = action_config {
        sqlx::query(
            "UPDATE hooks SET action_config = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(&id)
        .bind(c)
        .execute(db)
        .await?;
    }
    Ok(id)
}

/// `POST /api/hooks/briefing`: body `t.Optional(t.Object({ timezone?,
/// cronExpression? }))`, each at most 64 characters.
async fn briefing_on(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = if bytes.iter().all(u8::is_ascii_whitespace) {
        Map::new()
    } else {
        body_object(&bytes)?
    };
    let short = |v: &Value| v.as_str().is_some_and(|s| js::utf16_len(s) <= 64);
    member(&b, "timezone", false, short)?;
    member(&b, "cronExpression", false, short)?;
    let Some(user) = p.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let db = state.db()?;
    let id = ensure_daily_briefing(
        db,
        &user.id,
        b.get("timezone").and_then(Value::as_str),
        b.get("cronExpression").and_then(Value::as_str),
    )
    .await?;
    // `scopedRepos(principal)`: the personal door, after the write (as Node).
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    Ok(Reply::ok(
        find(db, user, ws, &id)
            .await?
            .unwrap_or_else(|| json!({ "id": id })),
    ))
}

/// `DELETE /api/hooks/briefing`.
async fn briefing_off(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(not_authenticated());
    };
    sqlx::query(
        "UPDATE hooks SET is_enabled = false, updated_at = now()
          WHERE user_id = $1::uuid AND trigger = 'schedule' AND name = $2",
    )
    .bind(&user.id)
    .bind(BRIEFING_NAME)
    .execute(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "disabled": true })))
}

// ── suggestions ──────────────────────────────────────────────────────────

/// `GET /api/hooks/suggestions`: the templates whose name no hook of the
/// user has.
async fn suggestions_list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let all = suggestions::get_hook_suggestions(native, &user.id).await;
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM hooks WHERE user_id = $1::uuid")
        .bind(&user.id)
        .fetch_all(&native.db)
        .await?;
    let filtered: Vec<Value> = all
        .into_iter()
        .filter(|s| !names.iter().any(|n| s["name"].as_str() == Some(n.as_str())))
        .collect();
    Ok(Reply::ok(json!({ "suggestions": filtered })))
}

/// `POST /api/hooks/suggestions/{suggestionId}/apply`: the template as a
/// disabled hook.
async fn suggestion_apply(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(suggestion_id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let Some(s) = suggestions::get_hook_suggestions(native, &user.id)
        .await
        .into_iter()
        .find(|s| s["id"].as_str() == Some(suggestion_id.as_str()))
    else {
        return Ok(Reply::ok(json!({ "error": "Suggestion not found" })));
    };
    let trigger = s["trigger"].as_str().unwrap_or_default();
    let action = s["action"].as_str().unwrap_or_default();
    let trigger_config = rules::sanitize_trigger_config(s.get("triggerConfig"));
    if let Some(e) =
        rules::role_heartbeat_error(&native.db, &user.id, trigger, &trigger_config, None).await?
    {
        return Ok(Reply::ok(json!({ "error": e })));
    }
    if let Some(e) = rules::notify_targets_error(native, &user.id, &s["actionConfig"], None).await?
    {
        return Ok(bad_request(e));
    }
    let hook = create_hook(
        &native.db,
        NewHook {
            user: &user.id,
            name: &s["name"],
            description: s.get("description"),
            trigger,
            trigger_config,
            action,
            action_config: &s["actionConfig"],
            conditions: None,
            is_enabled: false,
            priority: None,
            max_executions: None,
            cooldown_ms: None,
        },
    )
    .await?;
    Ok(Reply::ok(hook))
}

// ── test fire ────────────────────────────────────────────────────────────

fn js_iso(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `stringRecord(v)`: string members, keys lower-cased.
fn string_record(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.is_string())
                .map(|(k, v)| (k.to_lowercase(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The first entry of a config list (`config.x?.[0]`).
fn first<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    config
        .get(key)
        .and_then(Value::as_array)
        .and_then(|a| a.first())
}

/// The `message` of a test context, when it has one.
fn test_message(
    id: &str,
    owner: &Value,
    trigger: &str,
    input: &Map<String, Value>,
    s_message: Option<&Value>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, String> {
    let text = match input.get("message") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => s_message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    if text.is_some() || s_message.is_some() || trigger == "message_received" {
        // `channelType ?? channel`: a JSON null falls through.
        let requested = s_message.and_then(|m| match m.get("channelType") {
            Some(Value::Null) | None => m.get("channel"),
            some => some,
        });
        if let Some(r) = requested
            && !r.as_str().is_some_and(|r| TEST_CHANNEL_TYPES.contains(&r))
        {
            return Err(format!(
                "Invalid channel type. Allowed: {}",
                TEST_CHANNEL_TYPES.join(", ")
            ));
        }
        let mut message = json!({
            "id": format!("hook-test-{id}-{}", now.timestamp_millis()),
            "channelType": requested.cloned().unwrap_or_else(|| json!("api")),
            "channelId": owner, "userId": owner,
            "content": text.unwrap_or_default(),
            "timestamp": js_iso(now),
        });
        if let Some(Value::Object(meta)) = s_message.and_then(|m| m.get("metadata")) {
            let meta: Map<String, Value> = meta
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "sessionId" | "userId"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            message["metadata"] = Value::Object(meta);
        }
        return Ok(Some(message));
    }
    Ok(None)
}

/// `buildTestContext(hook, input, now)`: the trigger context of a manual
/// fire, identity server-built, or the 400 text for a bad channel type.
fn build_test_context(
    hook: &Value,
    input: &Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    let id = hook["id"].as_str().unwrap_or_default();
    let owner = &hook["userId"];
    let trigger = hook["trigger"].as_str().unwrap_or_default();
    let config = match &hook["triggerConfig"] {
        Value::Null => json!({}),
        c => c.clone(),
    };
    let supplied = input.get("context").filter(|v| v.is_object());
    let s_message = supplied
        .and_then(|c| c.get("message"))
        .filter(|v| v.is_object());
    let s_webhook = supplied
        .and_then(|c| c.get("webhook"))
        .filter(|v| v.is_object());
    let mut ctx = Map::new();
    if let Some(message) = test_message(id, owner, trigger, input, s_message, now)? {
        ctx.insert("message".into(), message);
    }
    match trigger {
        "agent_started" | "agent_completed" | "agent_failed" => {
            let status = match trigger {
                "agent_started" => "running",
                "agent_failed" => "failed",
                _ => "completed",
            };
            let topic = config
                .get("sessionFilter")
                .and_then(|s| first(s, "topics"))
                .cloned()
                .unwrap_or_else(|| json!("hook"));
            ctx.insert(
                "agent".into(),
                json!({
                    "id": format!("hook-test-{id}"), "sessionId": "", "userId": owner,
                    "workspaceId": null, "space": null, "trigger": "schedule", "funding": "own",
                    "sponsor": null, "audienceFederated": false, "topic": topic, "model": "default",
                    "role": "general", "root": false, "status": status,
                    "createdAt": js_iso(now), "updatedAt": js_iso(now), "metadata": {},
                }),
            );
        }
        "tool_executed" => {
            ctx.insert(
                "tool".into(),
                json!({
                    "name": first(&config, "toolNames").cloned().unwrap_or_else(|| json!("test")),
                    "toolId": first(&config, "toolIds").cloned().unwrap_or_else(|| json!("test")),
                    "args": {},
                }),
            );
        }
        "webhook" => {
            let data = input.get("data");
            let fallback = match data {
                Some(Value::Object(d)) if d.contains_key("body") => d["body"].clone(),
                Some(Value::Null) | None => json!({}),
                Some(d) => d.clone(),
            };
            let path = match s_webhook.and_then(|w| w.get("path")) {
                Some(Value::String(p)) => json!(p),
                _ => config
                    .get("webhookPath")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!(id)),
            };
            let method = s_webhook
                .and_then(|w| w.get("method"))
                .and_then(Value::as_str)
                .map_or_else(|| "POST".to_owned(), str::to_uppercase);
            let body = match s_webhook.and_then(|w| w.get("body")) {
                Some(b) => b.clone(),
                None => fallback,
            };
            ctx.insert(
                "webhook".into(),
                json!({
                    "path": path, "method": method,
                    "headers": string_record(s_webhook.and_then(|w| w.get("headers"))),
                    "body": body,
                }),
            );
        }
        "schedule" => {
            ctx.insert(
                "schedule".into(),
                json!({
                    "cronExpression": config.get("cronExpression").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("")),
                    "scheduledTime": js_iso(now),
                    "hookName": hook["name"],
                }),
            );
        }
        _ => {}
    }
    Ok(Value::Object(ctx))
}

/// `POST /api/hooks/{id}/test`: fire only this hook, as a manual test (no
/// cooldown, max executions or reservation).
async fn test_fire(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    member(&b, "message", false, Value::is_string)?;
    let (user, ws) = match caller(&p)? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    let Some(hook) = find(db, user, ws, &id).await? else {
        return Ok(not_found());
    };
    if hook["trigger"] == "heartbeat" {
        return Ok(bad_request(
            "heartbeat hooks run on their schedule; they can't be test-fired",
        ));
    }
    let now = Utc::now();
    let ctx = match build_test_context(&hook, &b, now) {
        Ok(c) => c,
        Err(e) => return Ok(bad_request(e)),
    };
    let trigger = hook["trigger"].as_str().unwrap_or_default();
    let started = Utc::now().timestamp_millis();
    let fired = schedule_fire::trigger_by_id(
        db,
        state.env(),
        &id,
        Fire {
            trigger_type: trigger,
            manual_test: true,
        },
        Some(&id),
        &ctx,
        now,
    )
    .await?;
    let results: Vec<Value> = fired
        .into_iter()
        .map(|(h, r)| {
            json!({
                "hookId": h.id, "hookName": h.name, "triggered": true,
                "result": action_result(&r),
                "executionTime": Utc::now().timestamp_millis() - started,
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "results": results })))
}

/// An `ActionResult` as JSON (absent members omitted).
fn action_result(r: &schedule_fire::ActionResult) -> Value {
    let mut out = json!({ "success": r.success });
    if let Some(d) = &r.data {
        out["data"] = d.clone();
    }
    if let Some(e) = &r.error {
        out["error"] = json!(e);
    }
    out
}

/// The `hooks` group (the two history reads are `hook_history::mount`).
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("hooks"),
    };
    vec![
        (route("GET", "/api/hooks"), get(list)),
        (route("POST", "/api/hooks"), post(create)),
        (route("POST", "/api/hooks/briefing"), post(briefing_on)),
        (route("DELETE", "/api/hooks/briefing"), delete(briefing_off)),
        (
            route("GET", "/api/hooks/suggestions"),
            get(suggestions_list),
        ),
        (
            route("POST", "/api/hooks/suggestions/{suggestionId}/apply"),
            post(suggestion_apply),
        ),
        (route("GET", "/api/hooks/{id}"), get(get_one)),
        (route("PATCH", "/api/hooks/{id}"), patch(update)),
        (route("DELETE", "/api/hooks/{id}"), delete(remove)),
        (route("POST", "/api/hooks/{id}/test"), post(test_fire)),
        (route("POST", "/api/hooks/{id}/toggle"), post(toggle)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::needless_pass_by_value)] // test helper over json! literals
    fn hook(trigger: &str, tc: Value) -> Value {
        json!({ "id": "h1", "userId": "u1", "name": "n", "trigger": trigger, "triggerConfig": tc })
    }

    #[test]
    fn test_context_is_server_built() {
        let now = DateTime::parse_from_rfc3339("2026-12-17T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let body = |v: Value| v.as_object().cloned().unwrap();
        // The caller's identity fields never reach the context.
        let ctx = build_test_context(
            &hook("message_received", json!({})),
            &body(json!({ "context": { "message": { "content": "hi", "channel": "slack", "userId": "evil",
                "metadata": { "sessionId": "s", "userId": "x", "k": 1 } } } })),
            now,
        )
        .unwrap();
        assert_eq!(ctx["message"]["userId"], "u1");
        assert_eq!(ctx["message"]["channelType"], "slack");
        assert_eq!(ctx["message"]["content"], "hi");
        assert_eq!(ctx["message"]["metadata"], json!({ "k": 1 }));
        assert!(
            build_test_context(
                &hook("webhook", json!({})),
                &body(
                    json!({ "context": { "message": { "channelType": null, "channel": null } } })
                ),
                now
            )
            .unwrap_err()
            .starts_with("Invalid channel type")
        );
        let w = build_test_context(
            &hook("webhook", json!({ "webhookPath": "gh" })),
            &body(json!({ "data": { "body": { "a": 1 } }, "context": { "webhook": { "method": "put", "headers": { "X-A": "1", "n": 2 } } } })),
            now,
        )
        .unwrap();
        assert_eq!(
            w,
            json!({ "webhook": { "path": "gh", "method": "PUT", "headers": { "x-a": "1" }, "body": { "a": 1 } } })
        );
        let t = build_test_context(
            &hook("tool_executed", json!({ "toolIds": ["git"] })),
            &Map::new(),
            now,
        )
        .unwrap();
        assert_eq!(
            t["tool"],
            json!({ "name": "test", "toolId": "git", "args": {} })
        );
    }

    #[test]
    fn legacy_prompts_keep_their_shape() {
        let [a, b, c] = legacy_prompts();
        for p in [&a, &b, &c] {
            assert_eq!(
                p.lines().count(),
                9 + usize::from(p.contains("While I was away"))
            );
            assert!(p.ends_with("bullets, not paragraphs."));
        }
        assert_ne!(c, crate::routes::auth_login::daily_briefing_prompt());
    }

    #[test]
    fn bodies_follow_the_typebox_schemas() {
        let ok = Bytes::from_static(br#"{"name":"n","trigger":"schedule","triggerConfig":null,"action":"notify","actionConfig":{},"x":1}"#);
        let b = create_body(&ok).unwrap();
        assert!(!b.contains_key("x"));
        for bad in [
            r#"{"name":"n","trigger":"schedule","action":"notify","actionConfig":{}}"#,
            r#"{"name":1,"trigger":"schedule","triggerConfig":{},"action":"notify","actionConfig":{}}"#,
            r#"{"name":"n","trigger":"schedule","triggerConfig":{},"action":"notify","actionConfig":{},"priority":"1"}"#,
        ] {
            assert!(create_body(&Bytes::from(bad)).is_err(), "{bad}");
        }
        assert!(
            patch_body(&Bytes::from_static(
                br#"{"maxExecutions":null,"triggerConfig":5}"#
            ))
            .is_ok()
        );
        assert!(patch_body(&Bytes::from_static(br#"{"description":null}"#)).is_err());
    }
}
