//! Dark admin console, the rest of src/api/routes/admin.ts: quotas, spend
//! budgets, a user's workspaces, group channels, notification destinations
//! and impersonation. Served only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name
//! `admin` (plan item ac4f80c9, 3j-3b-8h; the joint cutover c9764a53 flips
//! it).
//!
//! None of these writes publishes to the gateway. Node's in-process caches
//! of the same rows (quota caps 10 s, spend budgets 30 s, group channel
//! lookups 30 s) are not told about a write made here; the handoff
//! (docs/handoffs/ac4f80c9.md) records that window. The front's own quota
//! cache is dropped on every quota write.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{body_object, rows, utf16_len};
use super::notifications::{js_parse_int, query_map};
use super::spaces::iso;
use crate::AppState;
use crate::pipeline::auth::{Credential, presented_token};
use crate::pipeline::guards::admin_denied;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{ClientAddr, Failure, Principal, Reply, js_trim};

/// `EXTERNAL_CHANNEL_TYPES` (src/shared/chat-gateway.ts).
const EXTERNAL_CHANNEL_TYPES: [&str; 4] = ["telegram", "slack", "teams", "whatsapp"];

/// `GROUP_CHANNEL_MODES`.
const GROUP_CHANNEL_MODES: [&str; 3] = ["mention", "listen", "proactive"];

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn denied(principal: &Principal) -> Option<Reply> {
    admin_denied(principal).map(|(status, body)| Reply::status(status, body))
}

fn admin_id(principal: &Principal) -> &str {
    principal.user.as_ref().map_or("", |u| u.id.as_str())
}

fn invalid(location: &str) -> Failure {
    Failure::Validation(location.into())
}

/// A path parameter with `UUID_PATTERN` (admin.ts), checked before the handler.
fn uuid_param(id: &str) -> Result<(), Failure> {
    if is_uuid(id) {
        Ok(())
    } else {
        Err(invalid("params"))
    }
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(match text {
        Some(t) => rows(&[t])?.pop(),
        None => None,
    })
}

/// `auditRepository.log` with the admin as actor.
async fn audit(
    db: &PgPool,
    actor: &str,
    action: &str,
    resource: (&str, &str),
    details: &Value,
    ip: Option<&str>,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details, ip_address)
         VALUES ($1, $2::audit_action, $3, $4, $5::jsonb, $6::inet)",
    )
    .bind(actor)
    .bind(action)
    .bind(resource.0)
    .bind(resource.1)
    .bind(details.to_string())
    .bind(ip)
    .execute(db)
    .await?;
    Ok(())
}

// ── Quotas ───────────────────────────────────────────────────────────────

/// The global defaults `readEffectiveQuota` falls back to.
struct Defaults {
    agents: f64,
    tokens: f64,
    api_calls: f64,
}

async fn quota_defaults(state: &AppState) -> Result<Defaults, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let num = |key: &str| {
        settings
            .service
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN)
    };
    let budget = num("agent.maxTokenBudget");
    Ok(Defaults {
        agents: num("agent.maxConcurrentAgents"),
        // 0 means unlimited: `Number.MAX_SAFE_INTEGER`.
        tokens: if budget > 0.0 {
            budget
        } else {
            9_007_199_254_740_991.0
        },
        api_calls: settings.rate_limit_max,
    })
}

/// `getEffectiveQuota` + `getUsage` for one `users` row aliased `u`, as
/// `{userId, username, isAdmin, isActive, quota, usage}`.
async fn quota_rows(db: &PgPool, d: &Defaults, user: Option<&str>) -> Result<Vec<Value>, Failure> {
    type Row = (
        String,
        String,
        bool,
        bool,
        Option<i32>,
        Option<i32>,
        Option<i32>,
        i32,
        i32,
        i32,
    );
    // `listLocal()` has no `ORDER BY`, as here; one user is `findById`.
    let filter = if user.is_some() {
        "u.id = $1::uuid"
    } else {
        "u.kind = 'local'"
    };
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT u.id::text, u.username, u.is_admin, u.is_active,
           q.max_concurrent_agents, q.max_tokens_per_day, q.max_api_calls_per_minute,
           (SELECT count(*)::int FROM agents a WHERE a.user_id = u.id::text AND a.status = 'running'),
           (SELECT COALESCE(SUM(COALESCE(a.billable_tokens, a.total_tokens)), 0)::int FROM agents a
              WHERE a.user_id = u.id::text AND a.funding = 'own'
                AND a.created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'),
           (SELECT count(*)::int FROM audit_log l WHERE l.user_id = u.id::text AND l.action = 'api_request'
              AND l.created_at >= now() - interval '60 seconds')
         FROM users u LEFT JOIN user_quotas q ON q.user_id = u.id
         WHERE {filter}"
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, username, admin, active, agents, tokens, calls, running, today, last_minute)| {
                let pick =
                    |v: Option<i32>, def: f64| v.map_or_else(|| js::number(def), |n| json!(n));
                json!({
                    "userId": id,
                    "username": username,
                    "isAdmin": admin,
                    "isActive": active,
                    "quota": {
                        "maxConcurrentAgents": pick(agents, d.agents),
                        "maxTokensPerDay": pick(tokens, d.tokens),
                        "maxApiCallsPerMinute": pick(calls, d.api_calls),
                        "overrides": {
                            "maxConcurrentAgents": agents.is_some(),
                            "maxTokensPerDay": tokens.is_some(),
                            "maxApiCallsPerMinute": calls.is_some(),
                        },
                    },
                    "usage": {
                        "concurrentAgents": running,
                        "tokensToday": today,
                        "apiCallsLastMinute": last_minute,
                    },
                })
            },
        )
        .collect())
}

/// `GET /api/admin/quotas`.
pub(crate) async fn quotas(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let d = quota_defaults(&state).await?;
    let list = quota_rows(state.db()?, &d, None).await?;
    Ok(Reply::ok(json!({ "quotas": list })))
}

/// `GET /api/admin/quotas/{userId}`. A non-uuid id is the cast's 500, as
/// Node's `findById`.
pub(crate) async fn quota(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(user_id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let d = quota_defaults(&state).await?;
    match quota_rows(state.db()?, &d, Some(&user_id)).await?.pop() {
        Some(row) => Ok(Reply::ok(row)),
        None => Ok(error(StatusCode::NOT_FOUND, "User not found")),
    }
}

const QUOTA_KEYS: [(&str, &str); 3] = [
    ("maxConcurrentAgents", "max_concurrent_agents"),
    ("maxTokensPerDay", "max_tokens_per_day"),
    ("maxApiCallsPerMinute", "max_api_calls_per_minute"),
];

fn quota_json() -> String {
    format!(
        "json_build_object('userId', q.user_id, 'maxConcurrentAgents', q.max_concurrent_agents,
           'maxTokensPerDay', q.max_tokens_per_day, 'maxApiCallsPerMinute', q.max_api_calls_per_minute,
           'createdAt', {}, 'updatedAt', {})::text",
        iso("q.created_at"),
        iso("q.updated_at"),
    )
}

/// The front's per-user rate-limit cap cache (`QuotaManager`'s `quotaCache`).
async fn forget_quota(state: &AppState, path: &str) {
    if let Some(native) = state.native.as_ref() {
        // `after_node_write` drops the cached caps on any quota path.
        native.after_node_write(path, StatusCode::OK).await;
    }
}

/// `PATCH /api/admin/quotas/{userId}`: `setOverride`.
pub(crate) async fn set_quota(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(user_id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    // `t.Optional(t.Union([t.Number(), t.Null()]))` per key.
    for (key, _) in QUOTA_KEYS {
        if body
            .get(key)
            .is_some_and(|v| !v.is_number() && !v.is_null())
        {
            return Err(invalid("body"));
        }
    }
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let target: Option<String> =
        sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(&user_id)
            .fetch_optional(db)
            .await?;
    let Some(target) = target else {
        return Ok(error(StatusCode::NOT_FOUND, "User not found"));
    };
    // 0 would lock the user out; "no override" is an explicit null.
    for (key, _) in QUOTA_KEYS {
        if let Some(v) = body.get(key).and_then(Value::as_f64)
            && (v < 1.0 || v.fract() != 0.0)
        {
            return Ok(error(
                StatusCode::BAD_REQUEST,
                &format!("{key} must be a positive integer or null"),
            ));
        }
    }
    // Present keys are set (null clears); absent keys keep the stored value,
    // or null on a new row. An out-of-range integer is Postgres' 500, as in Node.
    let mut sets = vec![];
    let mut binds: Vec<Option<f64>> = vec![];
    for (key, col) in QUOTA_KEYS {
        binds.push(body.get(key).and_then(Value::as_f64));
        if body.contains_key(key) {
            sets.push(format!("{col} = EXCLUDED.{col}"));
        }
    }
    sets.push("updated_at = now()".into());
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO user_quotas AS q (user_id, max_concurrent_agents, max_tokens_per_day, max_api_calls_per_minute)
         VALUES ($1::uuid, $2::float8::int, $3::float8::int, $4::float8::int)
         ON CONFLICT (user_id) DO UPDATE SET {}
         RETURNING {}",
        sets.join(", "),
        quota_json()
    )))
    .bind(&user_id)
    .bind(binds[0])
    .bind(binds[1])
    .bind(binds[2])
    .fetch_one(db)
    .await?;
    forget_quota(&state, &format!("/api/admin/quotas/{user_id}")).await;
    let admin = admin_id(&principal);
    let changes: Vec<&String> = body.keys().collect();
    audit(
        db,
        admin,
        "settings_changed",
        ("user_quota", &user_id),
        &json!({ "changes": changes, "targetUser": target, "byAdmin": admin }),
        None,
    )
    .await?;
    Ok(Reply::ok(one(Some(row))?.unwrap_or(Value::Null)))
}

/// `DELETE /api/admin/quotas/{userId}`: `clearOverride`.
pub(crate) async fn clear_quota(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(user_id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let gone = sqlx::query("DELETE FROM user_quotas WHERE user_id = $1::uuid")
        .bind(&user_id)
        .execute(db)
        .await?
        .rows_affected();
    forget_quota(&state, &format!("/api/admin/quotas/{user_id}")).await;
    if gone == 0 {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "No quota override for this user",
        ));
    }
    let admin = admin_id(&principal);
    audit(
        db,
        admin,
        "settings_changed",
        ("user_quota", &user_id),
        &json!({ "cleared": true, "byAdmin": admin }),
        None,
    )
    .await?;
    Ok(Reply::ok(json!({ "cleared": true })))
}

// ── Spend budgets ────────────────────────────────────────────────────────

/// A `spend_budgets` row aliased `b`, as drizzle returns it.
fn budget_json() -> String {
    format!(
        "json_build_object('id', b.id, 'userId', b.user_id, 'scopeKind', b.scope_kind,
           'scopeRef', b.scope_ref, 'period', b.period, 'limitUsd', b.limit_usd::text,
           'warnRatio', b.warn_ratio, 'warnedAt', {}, 'pausedAt', {}, 'createdAt', {},
           'updatedAt', {})::text",
        iso("b.warned_at"),
        iso("b.paused_at"),
        iso("b.created_at"),
        iso("b.updated_at"),
    )
}

/// Personal scopes only: space budgets are the space's.
const NOT_SPACE: &str = "b.scope_kind NOT IN ('space', 'space_member')";

/// `budgetStatusesFor(userId, now, rows)` over the personal budget rows
/// matching `filter` (`$1` bound): sorted by kind, scope (`localeCompare`)
/// and period, each with this period's spend.
// ponytail: PostgreSQL's ICU root collation stands in for `localeCompare`
// (as notes tags); spend is read fresh where Node reuses a 30 s sum.
async fn budget_statuses(db: &PgPool, filter: &str, bind: &str) -> Result<Vec<Value>, Failure> {
    // `(view without the computed fields, limit, warn ratio, spent,
    // estimated, unmeasured calls, paused this period, warned this period)`.
    type Row = (String, String, String, f64, f64, i64, bool, bool);
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "WITH b AS (SELECT b.*,
             CASE WHEN b.period = 'day' THEN date_trunc('day', now() AT TIME ZONE 'UTC')
                  ELSE date_trunc('month', now() AT TIME ZONE 'UTC') END AS start_utc
           FROM spend_budgets b WHERE {NOT_SPACE} AND {filter})
         SELECT json_build_object('id', b.id, 'userId', b.user_id, 'scopeKind', b.scope_kind,
             'scopeRef', b.scope_ref, 'period', b.period,
             'scopeName', CASE b.scope_kind
               WHEN 'role' THEN b.scope_ref
               WHEN 'workspace' THEN (SELECT w.name FROM workspaces w
                 WHERE w.user_id = b.user_id AND lower(w.id::text) = b.scope_ref LIMIT 1)
               WHEN 'group_channel' THEN (SELECT COALESCE(g.label, g.channel_id) FROM group_channels g
                 WHERE g.id::text = b.scope_ref) END,
             'pausedAt', CASE WHEN b.paused_at >= b.start_utc AT TIME ZONE 'UTC' THEN {} END,
             'warnedAt', CASE WHEN b.warned_at >= b.start_utc AT TIME ZONE 'UTC' THEN {} END,
             'periodStart', to_char(b.start_utc, 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
             'resetsAt', to_char(b.start_utc + CASE WHEN b.period = 'day' THEN interval '1 day' ELSE interval '1 month' END,
               'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
             'updatedAt', {})::text,
           b.limit_usd::text, b.warn_ratio::text, sp.total, sp.est, sp.unk,
           COALESCE(b.paused_at >= b.start_utc AT TIME ZONE 'UTC', false),
           COALESCE(b.warned_at >= b.start_utc AT TIME ZONE 'UTC', false)
         FROM b, LATERAL (
           SELECT COALESCE(SUM(c.total_cost), 0)::float8 AS total,
             COALESCE(SUM(CASE WHEN COALESCE(c.metadata->>'costSource', 'estimated') = 'estimated'
               THEN c.total_cost ELSE 0 END), 0)::float8 AS est,
             COUNT(*) FILTER (WHERE c.metadata->>'costSource' = 'unknown') AS unk
           FROM cost_log c
           LEFT JOIN agents a ON b.scope_kind IN ('role', 'workspace') AND a.id = c.agent_id
           LEFT JOIN sessions s ON b.scope_kind IN ('workspace', 'group_channel') AND s.id = c.session_id
           WHERE c.created_at >= b.start_utc AT TIME ZONE 'UTC'
             AND CASE b.scope_kind
               WHEN 'group_channel' THEN s.group_channel_id::text = b.scope_ref
                 AND b.scope_ref ~* '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$'
               ELSE c.user_id = b.user_id AND c.funding <> 'sponsor' AND CASE b.scope_kind
                 WHEN 'role' THEN a.role = COALESCE(b.scope_ref, '')
                 WHEN 'workspace' THEN COALESCE(a.workspace_id, s.workspace_id)::text = COALESCE(b.scope_ref, '')
                 ELSE true END
             END
         ) sp
         ORDER BY CASE b.scope_kind WHEN 'user' THEN 0 WHEN 'role' THEN 1 WHEN 'workspace' THEN 2 ELSE 3 END,
           COALESCE(b.scope_ref, '') COLLATE \"und-x-icu\", b.period",
        iso("b.paused_at"),
        iso("b.warned_at"),
        iso("b.updated_at"),
    )))
    .bind(bind)
    .fetch_all(db)
    .await?;
    let mut out = vec![];
    for (view, limit, warn, total, est, unk, paused, warned) in rows {
        let mut view = rows_one(view)?;
        let limit = limit.parse::<f64>().unwrap_or(f64::NAN);
        let warn = warn.parse::<f64>().unwrap_or(f64::NAN);
        let state = if paused || total >= limit {
            "paused"
        } else if warned || total >= limit * warn {
            "warned"
        } else {
            "ok"
        };
        // `Math.round(spent / limit * 1000) / 10`.
        let percent = if limit > 0.0 {
            js::number(((total / limit) * 1000.0 + 0.5).floor() / 10.0)
        } else {
            json!(0)
        };
        if let Value::Object(m) = &mut view {
            m.extend([
                ("limitUsd".to_owned(), js::number(limit)),
                ("warnRatio".to_owned(), js::number(warn)),
                ("spentUsd".to_owned(), js::number(total)),
                ("estimatedUsd".to_owned(), js::number(est)),
                ("unmeasuredCalls".to_owned(), json!(unk)),
                ("unmeasured".to_owned(), json!(unk > 0)),
                ("percent".to_owned(), percent),
                ("state".to_owned(), json!(state)),
            ]);
        }
        out.push(view);
    }
    Ok(out)
}

fn rows_one(text: String) -> Result<Value, Failure> {
    Ok(rows(&[text])?.pop().unwrap_or(Value::Null))
}

/// `GET /api/admin/spend-budgets[?userId=]`.
pub(crate) async fn budgets(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let user = q.get("userId");
    if user.is_some_and(|u| !is_uuid(u)) {
        return Err(invalid("query"));
    }
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let Some(user) = user else {
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {} FROM spend_budgets b WHERE {NOT_SPACE}",
            budget_json()
        )))
        .fetch_all(db)
        .await?;
        return Ok(Reply::ok(json!({ "budgets": rows(&texts)? })));
    };
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM spend_budgets b WHERE {NOT_SPACE} AND b.user_id = $1::uuid",
        budget_json()
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    let statuses = if texts.is_empty() {
        vec![]
    } else {
        budget_statuses(db, "b.user_id = $1::uuid", user).await?
    };
    Ok(Reply::ok(
        json!({ "budgets": rows(&texts)?, "statuses": statuses }),
    ))
}

/// `GET /api/spend-budgets/me` (src/api/routes/spend-budgets.ts): the
/// caller's own budgets with this period's spend, read-only.
pub(crate) async fn my_budgets(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let budgets = if is_uuid(&user.id) {
        budget_statuses(state.db()?, "b.user_id = $1::uuid", &user.id).await?
    } else {
        vec![]
    };
    Ok(Reply::ok(json!({ "budgets": budgets })))
}

/// `GET /api/admin/users/{id}/workspaces`: `listOwn` (no `ORDER BY`).
pub(crate) async fn user_workspaces(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('id', w.id, 'name', w.name, 'slug', w.slug, 'isDefault', w.is_default)::text
         FROM workspaces w WHERE w.user_id = $1::uuid",
    )
    .bind(&id)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "workspaces": rows(&texts)? })))
}

/// The `PUT /api/admin/spend-budgets` body (`t.Object`).
struct BudgetBody {
    user_id: String,
    kind: String,
    scope_ref: Option<String>,
    period: String,
    limit: f64,
    warn: Option<f64>,
}

fn budget_body(b: &Map<String, Value>) -> Result<BudgetBody, Failure> {
    let string = |key: &str| b.get(key).and_then(Value::as_str).map(str::to_owned);
    let user_id = string("userId")
        .filter(|u| is_uuid(u))
        .ok_or_else(|| invalid("body"))?;
    let kind = string("scopeKind")
        .filter(|k| ["user", "role", "workspace", "group_channel"].contains(&k.as_str()))
        .ok_or_else(|| invalid("body"))?;
    let scope_ref = match b.get("scopeRef") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if utf16_len(s) >= 1 => Some(s.clone()),
        Some(_) => return Err(invalid("body")),
    };
    let period = string("period")
        .filter(|p| p == "day" || p == "month")
        .ok_or_else(|| invalid("body"))?;
    let limit = b
        .get("limitUsd")
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid("body"))?;
    let warn = match b.get("warnRatio") {
        None => None,
        Some(v) => Some(v.as_f64().ok_or_else(|| invalid("body"))?),
    };
    Ok(BudgetBody {
        user_id,
        kind,
        scope_ref,
        period,
        limit,
        warn,
    })
}

/// `PUT /api/admin/spend-budgets`: `upsertBudget`, which clears the warning
/// and the pause.
#[allow(clippy::too_many_lines)] // one step per Node check
pub(crate) async fn set_budget(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut raw = body_object(&bytes)?;
    let mut body = budget_body(&raw)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    // A group channel's budget is filed under the channel's current owner.
    if body.kind == "group_channel" {
        let id = body.scope_ref.as_deref().map(js_trim).unwrap_or_default();
        let group: Option<(String, String)> = if is_uuid(id) {
            sqlx::query_as(
                "SELECT id::text, owner_user_id::text FROM group_channels WHERE id = $1::uuid LIMIT 1",
            )
            .bind(id)
            .fetch_optional(db)
            .await?
        } else {
            None
        };
        let Some((id, owner)) = group else {
            return Ok(error(StatusCode::NOT_FOUND, "Group channel not found"));
        };
        raw.insert("userId".into(), json!(owner));
        raw.insert("scopeRef".into(), json!(id));
        body.user_id = owner;
        body.scope_ref = Some(id);
    }
    let target: Option<String> =
        sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(&body.user_id)
            .fetch_optional(db)
            .await?;
    let Some(target) = target else {
        return Ok(error(StatusCode::NOT_FOUND, "User not found"));
    };
    // JSON has no NaN: `!(limit > 0)` is `limit <= 0`.
    if body.limit <= 0.0 {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "limitUsd must be a positive number",
        ));
    }
    if body.warn.is_some_and(|w| !(w > 0.0 && w <= 1.0)) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "warnRatio must be in (0, 1]",
        ));
    }
    let trimmed = body.scope_ref.as_deref().map(js_trim).unwrap_or_default();
    if body.kind != "user" && trimmed.is_empty() {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            &format!("scopeRef is required for a {} budget", body.kind),
        ));
    }
    if body.kind == "workspace" && !is_uuid(trimmed) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "scopeRef must be a workspace id (UUID) for a workspace budget",
        ));
    }
    // Role names trimmed, workspace ids lowercased: what enforcement compares.
    let scope_ref = match body.kind.as_str() {
        "user" => None,
        "workspace" => Some(trimmed.to_lowercase()),
        _ => (!trimmed.is_empty()).then(|| trimmed.to_owned()),
    };
    // One budget per period for a group channel whoever it is filed under
    // (migration 0123's partial index); otherwise the NULLS NOT DISTINCT
    // unique index on (user, scope, period).
    let conflict = if body.kind == "group_channel" {
        "(scope_ref, period) WHERE scope_kind = 'group_channel' DO UPDATE SET
           limit_usd = EXCLUDED.limit_usd, warn_ratio = COALESCE($6::real, b.warn_ratio),
           warned_at = NULL, paused_at = NULL, updated_at = now(), user_id = EXCLUDED.user_id"
    } else {
        "(user_id, scope_kind, scope_ref, period) DO UPDATE SET
           limit_usd = EXCLUDED.limit_usd, warn_ratio = COALESCE($6::real, b.warn_ratio),
           warned_at = NULL, paused_at = NULL, updated_at = now()"
    };
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO spend_budgets AS b (user_id, scope_kind, scope_ref, period, limit_usd, warn_ratio, warned_at, paused_at, updated_at)
         VALUES ($1::uuid, $2, $3, $4, $5::numeric, COALESCE($6::real, 0.8), NULL, NULL, now())
         ON CONFLICT {conflict}
         RETURNING {}",
        budget_json()
    )))
    .bind(&body.user_id)
    .bind(&body.kind)
    .bind(&scope_ref)
    .bind(&body.period)
    .bind(js::number_to_string(body.limit))
    .bind(body.warn)
    .fetch_one(db)
    .await?;
    let budget = one(Some(row))?.unwrap_or(Value::Null);
    let admin = admin_id(&principal);
    let mut details = raw;
    details.insert("targetUser".into(), json!(target));
    details.insert("byAdmin".into(), json!(admin));
    audit(
        db,
        admin,
        "settings_changed",
        ("spend_budget", budget["id"].as_str().unwrap_or_default()),
        &Value::Object(details),
        None,
    )
    .await?;
    Ok(Reply::ok(budget))
}

/// `DELETE /api/admin/spend-budgets/{id}`: `deleteBudget`.
pub(crate) async fn delete_budget(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let gone = sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM spend_budgets b WHERE b.id = $1::uuid AND {NOT_SPACE}"
    )))
    .bind(&id)
    .execute(db)
    .await?
    .rows_affected();
    if gone == 0 {
        return Ok(error(StatusCode::NOT_FOUND, "Spend budget not found"));
    }
    let admin = admin_id(&principal);
    audit(
        db,
        admin,
        "settings_changed",
        ("spend_budget", &id),
        &json!({ "deleted": true, "byAdmin": admin }),
        None,
    )
    .await?;
    Ok(Reply::ok(json!({ "deleted": true })))
}

/// `POST /api/admin/spend-budgets/{id}/resume`: `resetPause`.
pub(crate) async fn resume_budget(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE spend_budgets b SET paused_at = NULL, updated_at = now()
         WHERE b.id = $1::uuid AND {NOT_SPACE} RETURNING {}",
        budget_json()
    )))
    .bind(&id)
    .fetch_optional(db)
    .await?;
    let Some(budget) = one(row)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Spend budget not found"));
    };
    let admin = admin_id(&principal);
    audit(
        db,
        admin,
        "settings_changed",
        ("spend_budget", &id),
        &json!({ "resumed": true, "byAdmin": admin }),
        None,
    )
    .await?;
    Ok(Reply::ok(budget))
}

// ── Group channels ───────────────────────────────────────────────────────

/// A `group_channels` row aliased `g`, as drizzle returns it.
fn group_json() -> String {
    format!(
        "json_build_object('id', g.id, 'channelType', g.channel_type, 'channelId', g.channel_id,
           'label', g.label, 'ownerUserId', g.owner_user_id, 'mode', g.mode,
           'quietHoursStart', g.quiet_hours_start, 'quietHoursEnd', g.quiet_hours_end,
           'timezone', g.timezone, 'maxUnpromptedPerDay', g.max_unprompted_per_day,
           'minMinutesBetween', g.min_minutes_between, 'lastUnpromptedAt', {},
           'unpromptedDay', g.unprompted_day, 'unpromptedCount', g.unprompted_count,
           'workspaceId', g.workspace_id, 'createdAt', {}, 'updatedAt', {})",
        iso("g.last_unprompted_at"),
        iso("g.created_at"),
        iso("g.updated_at"),
    )
}

/// `GET /api/admin/group-channels`: `listAllGroupChannels` with each
/// channel's budgets (`groupChannelBudgetStatuses`).
pub(crate) async fn group_channels(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let list: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT g.id::text, (({}::jsonb) || jsonb_build_object('ownerName', u.username,
           'ownerActive', u.is_active,
           'spaceName', (SELECT w.name FROM workspaces w WHERE w.id = g.workspace_id),
           'feedback', jsonb_build_object(
             'up', (SELECT count(*)::int FROM group_channel_feedback f WHERE f.group_channel_id = g.id AND f.value = 1),
             'down', (SELECT count(*)::int FROM group_channel_feedback f WHERE f.group_channel_id = g.id AND f.value = -1))))::text
         FROM group_channels g JOIN users u ON u.id = g.owner_user_id
         ORDER BY g.created_at",
        group_json()
    )))
    .fetch_all(db)
    .await?;
    let mut out = vec![];
    for (id, text) in list {
        let mut view = rows(&[text])?.pop().unwrap_or(Value::Null);
        // A channel's budgets, as `budgetStatusesFor(<filed user>, rows)`.
        let filed: Option<Option<String>> = sqlx::query_scalar(
            "SELECT user_id::text FROM spend_budgets
             WHERE scope_kind = 'group_channel' AND scope_ref = $1 LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(db)
        .await?;
        let budgets = match filed.flatten() {
            Some(_) => {
                budget_statuses(
                    db,
                    "b.scope_kind = 'group_channel' AND b.scope_ref = $1",
                    &id,
                )
                .await?
            }
            None => vec![],
        };
        if let Value::Object(m) = &mut view {
            m.insert("budgets".into(), Value::Array(budgets));
        }
        out.push(view);
    }
    Ok(Reply::ok(json!({ "groupChannels": out })))
}

/// The admin's group channel settings patch (`t.Object`, no extra keys).
fn group_patch(b: &Map<String, Value>) -> Result<Map<String, Value>, Failure> {
    let int_in = |v: &Value, lo: f64, hi: f64| {
        v.as_f64()
            .is_some_and(|n| n.fract() == 0.0 && n >= lo && n <= hi)
    };
    for (k, v) in b {
        let ok = match k.as_str() {
            "mode" => v.as_str().is_some_and(|m| GROUP_CHANNEL_MODES.contains(&m)),
            "quietHoursStart" | "quietHoursEnd" => v.is_null() || int_in(v, 0.0, 23.0),
            "timezone" => v.as_str().is_some_and(|t| (1..=64).contains(&utf16_len(t))),
            "maxUnpromptedPerDay" => int_in(v, 1.0, 48.0),
            "minMinutesBetween" => int_in(v, 10.0, 1440.0),
            _ => false,
        };
        if !ok {
            return Err(invalid("body"));
        }
    }
    Ok(b.clone())
}

/// `isTimeZone` (`Intl.DateTimeFormat`).
// ponytail: Postgres' zone list stands in for ICU's; aliases only one of
// them knows differ. Add a tz database when Node is gone.
async fn known_zone(db: &PgPool, tz: &str) -> Result<bool, sqlx::Error> {
    if tz.starts_with("posix/") || tz.starts_with("right/") {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)")
        .bind(tz)
        .fetch_one(db)
        .await
}

/// `audit()` of src/channels/group-channels.ts.
async fn group_audit(db: &PgPool, actor: &str, group: &Value, extra: Value) {
    let mut details = json!({
        "channelType": group["channelType"],
        "channelId": group["channelId"],
        "ownerUserId": group["ownerUserId"],
    });
    if let (Value::Object(d), Value::Object(e)) = (&mut details, extra) {
        d.extend(e);
    }
    let id = group["id"].as_str().unwrap_or_default();
    // The change is committed; a missing audit row is logged, not fatal.
    if let Err(err) = audit(
        db,
        actor,
        "settings_changed",
        ("group_channel", id),
        &details,
        None,
    )
    .await
    {
        tracing::error!(
            ?err,
            group_channel_id = id,
            "group channel audit log failed"
        );
    }
}

/// `PATCH /api/admin/group-channels/{id}`: `updateGroupChannelSettings` as
/// an admin (any channel).
pub(crate) async fn set_group_channel(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let patch = group_patch(&body_object(&bytes)?)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let bad = |m: &str| Ok(error(StatusCode::BAD_REQUEST, m));
    // `checkSettings`; the schema already bounds every value.
    let (start, end) = (patch.get("quietHoursStart"), patch.get("quietHoursEnd"));
    if start.map(Value::is_null) != end.map(Value::is_null) || start.is_some() != end.is_some() {
        return bad("Set both quiet-hour bounds, or clear both");
    }
    if let Some(tz) = patch.get("timezone").and_then(Value::as_str)
        && !known_zone(db, tz).await?
    {
        return bad("Unknown time zone");
    }
    if patch.is_empty() {
        return bad("Nothing to change");
    }
    let cols = [
        ("mode", "mode", "text"),
        ("quietHoursStart", "quiet_hours_start", "smallint"),
        ("quietHoursEnd", "quiet_hours_end", "smallint"),
        ("timezone", "timezone", "text"),
        ("maxUnpromptedPerDay", "max_unprompted_per_day", "smallint"),
        ("minMinutesBetween", "min_minutes_between", "smallint"),
    ];
    // `SETTINGS_KEYS` order: the audit's `settings` object.
    let mut settings = Map::new();
    let mut sets = vec![];
    for (key, col, ty) in cols {
        if let Some(v) = patch.get(key) {
            settings.insert(key.into(), v.clone());
            sets.push(format!("{col} = (($2::jsonb)->>'{key}')::{ty}"));
        }
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE group_channels g SET {}, updated_at = now() WHERE g.id = $1::uuid RETURNING {}::text",
        sets.join(", "),
        group_json()
    )))
    .bind(&id)
    .bind(Value::Object(settings.clone()).to_string())
    .fetch_optional(db)
    .await?;
    let Some(group) = one(row)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Group channel not found"));
    };
    let admin = admin_id(&principal);
    let by_admin = group["ownerUserId"].as_str() != Some(admin);
    group_audit(
        db,
        admin,
        &group,
        json!({ "settings": settings, "byAdmin": by_admin }),
    )
    .await;
    Ok(Reply::ok(json!({ "groupChannel": group })))
}

/// `DELETE /api/admin/group-channels/{id}`: `removeGroupChannel` as an
/// admin. A bound channel's space records that its binding ended; the
/// channel's spend budgets go with it.
pub(crate) async fn delete_group_channel(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let admin = admin_id(&principal);
    let mut tx = db.begin().await?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {}::text FROM group_channels g WHERE g.id = $1::uuid FOR UPDATE LIMIT 1",
        group_json()
    )))
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(group) = one(row)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Group channel not found"));
    };
    if let Some(ws) = group["workspaceId"].as_str() {
        // `endBindingInTx(.., 'channel_removed')`.
        sqlx::query("DELETE FROM group_channel_rooms WHERE group_channel_id = $1::uuid")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE group_channels SET workspace_id = NULL, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, workspace_id, resource_type, resource_id, details)
             VALUES ($1, 'space_updated', $2::uuid, 'group_channel', $3, $4::jsonb)",
        )
        .bind(admin)
        .bind(ws)
        .bind(&id)
        .bind(
            json!({
                "bound": false,
                "reason": "channel_removed",
                "channelType": group["channelType"],
                "channelId": group["channelId"],
                "label": group["label"],
            })
            .to_string(),
        )
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM group_channels WHERE id = $1::uuid")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // The budget names the enrolment, not a foreign key.
    if let Err(err) = sqlx::query(
        "DELETE FROM spend_budgets WHERE scope_kind = 'group_channel' AND scope_ref = $1",
    )
    .bind(&id)
    .execute(db)
    .await
    {
        tracing::error!(%err, group_channel_id = id, "Could not delete the removed channel's spend budget");
    }
    let by_admin = group["ownerUserId"].as_str() != Some(admin);
    group_audit(
        db,
        admin,
        &group,
        json!({ "deleted": true, "byAdmin": by_admin }),
    )
    .await;
    Ok(Reply::ok(json!({ "deleted": true })))
}

// ── Notification destinations ────────────────────────────────────────────

fn destination_json() -> String {
    format!(
        "json_build_object('id', d.id, 'orgId', d.org_id, 'channelType', d.channel_type,
           'channelId', d.channel_id, 'label', d.label, 'createdBy', d.created_by,
           'createdAt', {})::text",
        iso("d.created_at")
    )
}

/// `GET /api/admin/notification-destinations`.
pub(crate) async fn destinations(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM notification_destinations d ORDER BY d.created_at DESC",
        destination_json()
    )))
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({
        "destinations": rows(&texts)?,
        "channelTypes": EXTERNAL_CHANNEL_TYPES,
    })))
}

/// `POST /api/admin/notification-destinations`: `addDestination`.
pub(crate) async fn add_destination(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let sized = |key: &str, max: usize| match b.get(key) {
        Some(Value::String(s)) if (1..=max).contains(&utf16_len(s)) => Ok(s.as_str()),
        _ => Err(invalid("body")),
    };
    let channel_type = sized("channelType", 32)?;
    let channel_id = sized("channelId", 512)?;
    let label = match b.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if utf16_len(s) <= 200 => Some(s.as_str()),
        Some(_) => return Err(invalid("body")),
    };
    let org = match b.get("orgId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_uuid(s) => Some(s.as_str()),
        Some(_) => return Err(invalid("body")),
    };
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let channel_type = js_trim(channel_type).to_lowercase();
    let channel_id = js_trim(channel_id);
    if !EXTERNAL_CHANNEL_TYPES.contains(&channel_type.as_str()) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            &format!(
                "channelType must be one of {}",
                EXTERNAL_CHANNEL_TYPES.join(", ")
            ),
        ));
    }
    if channel_id.is_empty() {
        return Ok(error(StatusCode::BAD_REQUEST, "channelId is required"));
    }
    let db = state.db()?;
    if let Some(org) = org {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM organizations WHERE id = $1::uuid)")
                .bind(org)
                .fetch_one(db)
                .await?;
        if !known {
            return Ok(error(StatusCode::NOT_FOUND, "Organization not found"));
        }
    }
    let admin = admin_id(&principal);
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO notification_destinations AS d (channel_type, channel_id, label, org_id, created_by)
         VALUES ($1, $2, $3, $4::uuid, $5::uuid) ON CONFLICT DO NOTHING RETURNING {}",
        destination_json()
    )))
    .bind(&channel_type)
    .bind(channel_id)
    .bind(label.map(js_trim).filter(|l| !l.is_empty()))
    .bind(org)
    .bind(admin)
    .fetch_optional(db)
    .await?;
    let Some(destination) = one(row)? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "This destination is already approved",
        ));
    };
    audit(
        db,
        admin,
        "settings_changed",
        (
            "notification_destination",
            destination["id"].as_str().unwrap_or_default(),
        ),
        &json!({
            "channelType": channel_type,
            "channelId": channel_id,
            "orgId": org,
            "label": label,
            "byAdmin": admin,
        }),
        None,
    )
    .await?;
    Ok(Reply::status(StatusCode::CREATED, destination))
}

/// `DELETE /api/admin/notification-destinations/{id}`: `removeDestination`.
pub(crate) async fn remove_destination(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "DELETE FROM notification_destinations d WHERE d.id = $1::uuid RETURNING {}",
        destination_json()
    )))
    .bind(&id)
    .fetch_optional(db)
    .await?;
    let Some(removed) = one(row)? else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "Notification destination not found",
        ));
    };
    let admin = admin_id(&principal);
    audit(
        db,
        admin,
        "settings_changed",
        ("notification_destination", &id),
        &json!({
            "deleted": true,
            "channelType": removed["channelType"],
            "channelId": removed["channelId"],
            "orgId": removed["orgId"],
            "byAdmin": admin,
        }),
        None,
    )
    .await?;
    Ok(Reply::ok(json!({ "deleted": true })))
}

// ── Impersonation ────────────────────────────────────────────────────────

/// `session.token`: the login session's token; an API token has no session.
fn session_token(principal: &Principal, headers: &HeaderMap) -> Option<String> {
    principal
        .user
        .as_ref()
        .filter(|u| matches!(u.credential, Credential::Session { .. }))
        .and_then(|_| presented_token(headers))
}

/// `hashSessionToken`.
fn token_hash(token: &str) -> String {
    octipus_security::crypto::sha256_hex(token.as_bytes())
}

/// The optional `{ reason? }` body; absent body is fine.
fn reason(bytes: &Bytes) -> Result<Option<String>, Failure> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let b = body_object(bytes)?;
    match b.get("reason") {
        None => Ok(None),
        Some(Value::String(s)) if utf16_len(s) <= 500 => Ok(Some(s.clone())),
        Some(_) => Err(invalid("body")),
    }
}

/// `POST /api/admin/impersonate/{userId}`: `ImpersonationManager.start`.
/// The admin's next requests carry the same token; the pipeline then hands
/// them to Node, which owns the identity swap.
#[allow(clippy::too_many_lines)] // one step per Node check
pub(crate) async fn impersonate(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Extension(addr): Extension<ClientAddr>,
    Path(target_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let reason = reason(&bytes)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let Some(token) = session_token(&principal, &headers) else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "Impersonation requires a real session token (no MASTER_KEY fallback)",
        ));
    };
    let (admin, admin_name) = principal
        .user
        .as_ref()
        .map_or(("", ""), |u| (u.id.as_str(), u.username.as_str()));
    if target_id == admin {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "Cannot impersonate yourself",
        ));
    }
    let db = state.db()?;
    // A non-uuid id is the cast's 500, as Node's `findById`.
    let target: Option<(String, String, bool, String)> = sqlx::query_as(
        "SELECT id::text, username, is_active, kind::text FROM users WHERE id = $1::uuid LIMIT 1",
    )
    .bind(&target_id)
    .fetch_optional(db)
    .await?;
    let Some((target_id, target_name, active, kind)) = target else {
        return Ok(error(StatusCode::NOT_FOUND, "Target user not found"));
    };
    if !active {
        return Ok(error(StatusCode::BAD_REQUEST, "Target user is disabled"));
    }
    if kind == "remote" {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "Members from other installs cannot be impersonated",
        ));
    }
    // One at a time: the admin's earlier session is replaced.
    sqlx::query(
        "UPDATE impersonation_sessions SET ended_at = now(), ended_reason = 'replaced'
         WHERE actor_user_id = $1::uuid AND ended_at IS NULL",
    )
    .bind(admin)
    .execute(db)
    .await?;
    let ip = addr.0.as_deref();
    let (session_id, expires): (String, String) = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO impersonation_sessions AS s (actor_user_id, target_user_id, actor_session_hash, expires_at, reason, ip_address)
         VALUES ($1::uuid, $2::uuid, $3, now() + interval '1 hour', $4, $5::inet)
         RETURNING s.id::text, {}",
        iso("s.expires_at")
    )))
    .bind(admin)
    .bind(&target_id)
    .bind(token_hash(&token))
    .bind(&reason)
    .bind(ip)
    .fetch_one(db)
    .await?;
    // Both sides tagged, so a search by either user finds it. An absent
    // reason is dropped, as `JSON.stringify` drops `undefined`.
    let with_reason = |mut d: Value| {
        if let (Value::Object(m), Some(r)) = (&mut d, &reason) {
            m.insert("reason".into(), json!(r));
        }
        d
    };
    let mut actor_details = with_reason(json!({
        "impersonate": true,
        "targetUserId": target_id,
        "targetUsername": target_name,
    }));
    if let Value::Object(m) = &mut actor_details {
        m.insert("expiresAt".into(), json!(expires));
    }
    audit(
        db,
        admin,
        "login",
        ("impersonation_session", &session_id),
        &actor_details,
        ip,
    )
    .await?;
    audit(
        db,
        &target_id,
        "login",
        ("impersonation_session", &session_id),
        &with_reason(
            json!({ "impersonate": true, "actorUserId": admin, "actorUsername": admin_name }),
        ),
        ip,
    )
    .await?;
    tracing::warn!(actor_user_id = admin, target_user_id = %target_id, session_id, "Admin impersonation started");
    Ok(Reply::ok(json!({
        "sessionId": session_id,
        "targetUserId": target_id,
        "targetUsername": target_name,
        "expiresAt": expires,
    })))
}

/// `POST /api/admin/impersonate/stop`: `ImpersonationManager.stop`. Inside
/// an active window the pipeline hands the request to Node; here the token
/// has no active window, so only an expired row can still be closed.
pub(crate) async fn stop_impersonation(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    if !principal.is_authenticated() {
        return Ok(error(StatusCode::UNAUTHORIZED, "Authentication required"));
    }
    let Some(token) = session_token(&principal, &headers) else {
        return Ok(error(StatusCode::BAD_REQUEST, "No active session token"));
    };
    let db = state.db()?;
    let stopped: Option<(String, String, String)> = sqlx::query_as(
        "UPDATE impersonation_sessions SET ended_at = now(), ended_reason = 'explicit'
         WHERE actor_session_hash = $1 AND ended_at IS NULL
         RETURNING id::text, actor_user_id::text, target_user_id::text",
    )
    .bind(token_hash(&token))
    .fetch_optional(db)
    .await?;
    let Some((id, actor, target)) = stopped else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "No active impersonation session",
        ));
    };
    let resource = ("impersonation_session", id.as_str());
    audit(
        db,
        &actor,
        "logout",
        resource,
        &json!({ "impersonate": true, "targetUserId": target, "endedReason": "explicit" }),
        None,
    )
    .await?;
    audit(
        db,
        &target,
        "logout",
        resource,
        &json!({ "impersonate": true, "actorUserId": actor, "endedReason": "explicit" }),
        None,
    )
    .await?;
    tracing::info!(
        actor_user_id = actor,
        target_user_id = target,
        "Admin impersonation stopped"
    );
    Ok(Reply::ok(json!({ "stopped": true, "sessionId": id })))
}

/// `GET /api/admin/impersonate[?limit=]`: `listRecent`, newest first.
pub(crate) async fn impersonations(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let limit = list_limit(query_map(raw.as_deref()).get("limit").map(String::as_str));
    // A negative limit is Postgres' 500, as Node's.
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', s.id, 'actorUserId', s.actor_user_id,
           'targetUserId', s.target_user_id, 'actorSessionHash', s.actor_session_hash,
           'startedAt', {}, 'expiresAt', {}, 'endedAt', {}, 'endedReason', s.ended_reason,
           'reason', s.reason, 'ipAddress', abbrev(s.ip_address))::text
         FROM impersonation_sessions s ORDER BY s.started_at DESC LIMIT $1",
        iso("s.started_at"),
        iso("s.expires_at"),
        iso("s.ended_at"),
    )))
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "sessions": rows(&texts)? })))
}

/// `Math.min(parseInt(limit ?? '50', 10) || 50, 200)`.
fn list_limit(raw: Option<&str>) -> i64 {
    let n = js_parse_int(raw.unwrap_or("50"))
        .filter(|n| *n != 0.0)
        .unwrap_or(50.0);
    #[allow(clippy::cast_possible_truncation)]
    let n = n.min(200.0) as i64;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_counts_utf16_and_distinguishes_absent_from_null() {
        assert_eq!(reason(&Bytes::new()).unwrap(), None);
        assert_eq!(reason(&Bytes::from_static(b"{}")).unwrap(), None);
        for value in [String::new(), "x".repeat(500), "😀".repeat(250)] {
            let body = Bytes::from(json!({ "reason": value }).to_string());
            assert_eq!(reason(&body).unwrap(), Some(value));
        }
        for value in [
            json!(null),
            json!(false),
            json!(1),
            json!([]),
            json!("x".repeat(501)),
            json!("😀".repeat(251)),
        ] {
            assert!(reason(&Bytes::from(json!({ "reason": value }).to_string())).is_err());
        }
        for bytes in ["null", "[]", "{", "\"text\""] {
            assert!(reason(&Bytes::from(bytes.to_owned())).is_err());
        }
    }

    #[test]
    fn group_patch_bounds_are_inclusive_and_use_utf16() {
        for (key, low, high) in [
            ("quietHoursStart", 0, 23),
            ("quietHoursEnd", 0, 23),
            ("maxUnpromptedPerDay", 1, 48),
            ("minMinutesBetween", 10, 1440),
        ] {
            for value in [low, high] {
                assert!(
                    group_patch(json!({ key: value }).as_object().unwrap()).is_ok(),
                    "{key}={value}"
                );
            }
            for value in [
                json!(low - 1),
                json!(high + 1),
                json!(f64::from(low) + 0.5),
                json!("1"),
                json!(true),
            ] {
                assert!(
                    group_patch(json!({ key: value }).as_object().unwrap()).is_err(),
                    "{key}={value}"
                );
            }
        }
        assert!(group_patch(json!({ "timezone": "😀".repeat(32) }).as_object().unwrap()).is_ok());
        assert!(group_patch(json!({ "timezone": "😀".repeat(33) }).as_object().unwrap()).is_err());
        assert!(group_patch(json!({ "unknown": true }).as_object().unwrap()).is_err());
    }

    #[test]
    fn list_limit_is_javascripts() {
        assert_eq!(list_limit(None), 50);
        assert_eq!(list_limit(Some("abc")), 50);
        assert_eq!(list_limit(Some("0")), 50);
        assert_eq!(list_limit(Some("12abc")), 12);
        assert_eq!(list_limit(Some("999")), 200);
        assert_eq!(list_limit(Some("-5")), -5);
    }

    #[test]
    fn group_patch_follows_the_schema() {
        let ok = |v: Value| group_patch(v.as_object().unwrap()).is_ok();
        assert!(ok(
            json!({ "mode": "listen", "quietHoursStart": null, "quietHoursEnd": 3 })
        ));
        assert!(ok(json!({})));
        assert!(!ok(json!({ "mode": "loud" })));
        assert!(!ok(json!({ "quietHoursStart": 24 })));
        assert!(!ok(json!({ "maxUnpromptedPerDay": 1.5 })));
        assert!(!ok(json!({ "minMinutesBetween": 9 })));
        assert!(!ok(json!({ "timezone": "" })));
        assert!(!ok(json!({ "ownerUserId": "x" })));
    }

    #[test]
    fn budget_body_follows_the_schema() {
        let id = "00000000-0000-4000-8000-000000000001";
        let parse = |v: Value| budget_body(v.as_object().unwrap()).map(|b| (b.kind, b.limit));
        assert!(
            parse(json!({ "userId": id, "scopeKind": "user", "period": "day", "limitUsd": 5 }))
                .is_ok()
        );
        assert!(
            parse(json!({ "userId": id, "scopeKind": "space", "period": "day", "limitUsd": 5 }))
                .is_err()
        );
        assert!(
            parse(json!({ "userId": id, "scopeKind": "user", "period": "week", "limitUsd": 5 }))
                .is_err()
        );
        assert!(
            parse(json!({ "userId": id, "scopeKind": "user", "period": "day", "limitUsd": "5" }))
                .is_err()
        );
        assert!(parse(json!({ "userId": id, "scopeKind": "role", "scopeRef": "", "period": "day", "limitUsd": 5 })).is_err());
        assert!(
            parse(json!({ "userId": "x", "scopeKind": "user", "period": "day", "limitUsd": 5 }))
                .is_err()
        );
    }
}
