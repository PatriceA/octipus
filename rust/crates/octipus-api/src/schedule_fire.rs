//! Running a claimed schedule hook: `fireClaimedScheduleHook`
//! (src/core/cron-runner.ts) with the parts of `HookManager.triggerHook` /
//! `runHook` (src/hooks/manager.ts) and `executeAction` (src/hooks/actions.ts)
//! that a schedule run goes through.
//!
//! Ported: the trigger match, `conditions`, the run gates (cooldown, max
//! executions, deactivated owner) with their `skipped` rows, the run
//! reservation, the `hook_executions` row, `lastError` and the once-per-streak
//! `schedule_failed` notification.
//!
//! Actions: only the outcomes Rust can decide without a subsystem that is
//! still Node's run natively ([`native_action`]): a `webhook` without a URL
//! and a `notify` without any channel. Every other action (delivery to
//! channels, outbound webhooks, n8n, agent turns, tools) is not run: the run
//! is logged as an error naming the action, and the owner is told. The cron
//! owner switch refuses to start while an enabled schedule hook needs such an
//! action ([`crate::cron::non_native_hooks`]). A schedule `watch` (only valid
//! on an orchestrated `spawn_agent`), `notStarted` with
//! `retryNotStartedHook`, and `droppedByStop` only arise in a `spawn_agent`
//! run, so they come with that action (plan item 3k).

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::cron::{Claimed, DueHook, truthy};

/// `NOT_STARTED_PREFIX` (src/core/cron-runner.ts).
pub const NOT_STARTED_PREFIX: &str = "Not started: ";

/// What a schedule run came to (`ScheduleFireOutcome` without `skipped`,
/// which only a watched schedule produces).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed,
    /// A gate declined it (cooldown, max executions, conditions, owner).
    NotRun,
}

/// `ActionResult` (src/hooks/actions.ts), the parts a native action sets.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionResult {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
}

fn failed(error: &str) -> ActionResult {
    ActionResult {
        success: false,
        data: None,
        error: Some(error.to_owned()),
    }
}

/// The result of `executeAction` when Rust can produce it without a
/// subsystem that is still Node's; `None` when the action does not run here.
#[must_use]
pub fn native_action(action: &str, config: &Value) -> Option<ActionResult> {
    let Value::Object(c) = config else {
        return None;
    };
    // A module automation first asks the module registry (not ported).
    if c.get("module").is_some_and(Value::is_string) {
        return None;
    }
    match action {
        "webhook" if !truthy(c.get("webhookUrl")) => Some(failed("Webhook URL not configured")),
        "notify"
            if !(truthy(c.get("notifyOwner"))
                || c.get("notifyChannels")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                || truthy(c.get("channelType")) && truthy(c.get("channelId"))) =>
        {
            Some(failed(
                "No notification channels configured. Enable \"Notify me\" or add explicit channels.",
            ))
        }
        _ => None,
    }
}

fn execute_action(action: &str, config: &Value) -> ActionResult {
    native_action(action, config).unwrap_or_else(|| {
        failed(&format!(
            "The {action} action does not run in the Rust backend yet (docs/plans/rust-port-plan.md, item 3d-2)"
        ))
    })
}

/// The trigger context of a schedule run as `hook_executions` stores it
/// (`sanitizeContext` keeps `schedule` whole; `JSON.stringify` drops an
/// undefined `cronExpression` and writes the `Date` as ISO text).
#[must_use]
pub fn schedule_context(hook: &DueHook, now: DateTime<Utc>) -> Value {
    let mut s = Map::new();
    if let Some(c) = hook.trigger_config.get("cronExpression") {
        s.insert("cronExpression".into(), c.clone());
    }
    s.insert(
        "scheduledTime".into(),
        now.to_rfc3339_opts(SecondsFormat::Millis, true).into(),
    );
    s.insert("hookName".into(), hook.name.clone().into());
    json!({ "schedule": s })
}

/// A JavaScript value reached by `getFieldValue` (src/hooks/triggers.ts).
#[derive(Debug, Clone, Copy)]
enum Js<'a> {
    Undefined,
    Json(&'a Value),
    /// An object or function JSON cannot hold: the `Date` of `scheduledTime`
    /// or an `Object.prototype` member. Equal to nothing.
    Opaque,
}

const OBJECT_PROTO: &[&str] = &[
    "constructor",
    "__proto__",
    "toString",
    "toLocaleString",
    "valueOf",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

/// `getFieldValue(field, context)`: `part in value` down the dotted path.
// ponytail: the members of a Date/function are not modelled (Undefined); a
// condition on them never matches in Node either, except `equals` undefined.
fn field_value<'a>(field: &str, ctx: &'a Value) -> Js<'a> {
    let mut cur = Js::Json(ctx);
    let mut path: Vec<&str> = Vec::new();
    for part in field.split('.') {
        cur = match cur {
            Js::Json(Value::Object(m)) => {
                if path == ["schedule"] && part == "scheduledTime" {
                    Js::Opaque
                } else if let Some(v) = m.get(part) {
                    Js::Json(v)
                } else if OBJECT_PROTO.contains(&part) {
                    Js::Opaque
                } else {
                    return Js::Undefined;
                }
            }
            Js::Json(Value::Array(a)) => match part.parse::<usize>().ok().and_then(|i| a.get(i)) {
                Some(v) => Js::Json(v),
                None => return Js::Undefined,
            },
            _ => return Js::Undefined,
        };
        path.push(part);
    }
    cur
}

/// JavaScript `===` between a reached value and one from the condition JSON.
fn strict_eq(a: Js<'_>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Js::Undefined, None) | (Js::Json(Value::Null), Some(Value::Null)) => true,
        (Js::Json(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Js::Json(Value::String(x)), Some(Value::String(y))) => x == y,
        (Js::Json(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        // Objects and arrays are compared by identity: never the same.
        _ => false,
    }
}

/// `safeRegExp` (src/utils/sanitize.ts) compiled with the `regex` crate.
// ponytail: Rust regex syntax, not ECMAScript; a pattern only JS accepts
// (lookaround, backreferences) never matches. Exact once rquickjs lands (3h).
fn safe_regexp(pattern: &str) -> Option<regex::Regex> {
    if pattern.encode_utf16().count() > 200 || pattern.contains(".*.*.*") {
        return None;
    }
    // /(\([^)]*\+[^)]*\))\1*\+/: a group holding `+`, repeated, then `+`.
    for (i, _) in pattern.match_indices('(') {
        let Some(len) = pattern[i..].find(')') else {
            break;
        };
        let group = &pattern[i..=i + len];
        if !group.contains('+') {
            continue;
        }
        let mut rest = &pattern[i + len + 1..];
        while let Some(r) = rest.strip_prefix(group) {
            rest = r;
        }
        if rest.starts_with('+') {
            return None;
        }
    }
    regex::Regex::new(pattern).ok()
}

fn evaluate(operator: &str, value: Js<'_>, expected: Option<&Value>) -> bool {
    let (Js::Json(v), Some(e)) = (value, expected) else {
        return operator == "equals" && strict_eq(value, expected);
    };
    match operator {
        "equals" => strict_eq(value, expected),
        "contains" => {
            matches!((v, e), (Value::String(s), Value::String(x)) if s.contains(x.as_str()))
        }
        "matches" => match (v, e) {
            (Value::String(s), Value::String(p)) => safe_regexp(p).is_some_and(|r| r.is_match(s)),
            _ => false,
        },
        "gt" | "lt" => match (v.as_f64(), e.as_f64(), v.is_number() && e.is_number()) {
            (Some(a), Some(b), true) if operator == "gt" => a > b,
            (Some(a), Some(b), true) => a < b,
            _ => false,
        },
        "in" => e
            .as_array()
            .is_some_and(|a| a.iter().any(|x| strict_eq(value, Some(x)))),
        _ => false,
    }
}

/// `checkConditions(hook.conditions, context)`.
// ponytail: a non-array `conditions` counts as none; Node throws in its loop.
#[must_use]
pub fn conditions_pass(conditions: &Value, ctx: &Value) -> bool {
    let Some(list) = conditions.as_array() else {
        return true;
    };
    list.iter().all(|c| {
        let field = c.get("field").and_then(Value::as_str).unwrap_or_default();
        let op = c
            .get("operator")
            .and_then(Value::as_str)
            .unwrap_or_default();
        evaluate(op, field_value(field, ctx), c.get("value"))
    })
}

/// `runDeclined` without the owner check: cooldown, then max executions.
fn declined(hook: &DueHook, now_ms: i64) -> Option<(&'static str, Value)> {
    if let (Some(cooldown), Some(last)) = (
        hook.cooldown_ms.filter(|c| *c != 0),
        hook.last_executed_at_ms,
    ) {
        let elapsed = now_ms - last;
        if elapsed < i64::from(cooldown) {
            return Some((
                "cooldown",
                json!({ "cooldownRemainingMs": i64::from(cooldown) - elapsed }),
            ));
        }
    }
    if let Some(max) = hook.max_executions.filter(|m| *m != 0)
        && hook.execution_count >= max
    {
        return Some((
            "max_executions",
            json!({ "executionCount": hook.execution_count, "maxExecutions": max }),
        ));
    }
    None
}

async fn owner_active(db: &PgPool, user_id: &str) -> Result<bool, sqlx::Error> {
    let active: Option<bool> =
        sqlx::query_scalar("SELECT is_active FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    Ok(active == Some(true))
}

/// One `hook_executions` row of a schedule run (`logExecution`: failures are
/// logged, never raised; `user_id` stays null, as Node writes it).
async fn log_execution(
    db: &PgPool,
    hook: &DueHook,
    status: &str,
    result: Option<&Value>,
    error: Option<&str>,
    duration_ms: i64,
    ctx: &Value,
) {
    let written = sqlx::query(
        "INSERT INTO hook_executions (hook_id, source, status, trigger_type, action_type, result, error, duration_ms, trigger_context)
         VALUES ($1::uuid, 'hook', $2::execution_status, 'schedule', $3, $4::jsonb, $5, $6, $7::jsonb)",
    )
    .bind(&hook.id)
    .bind(status)
    .bind(&hook.action)
    .bind(result.map(Value::to_string))
    .bind(error)
    .bind(i32::try_from(duration_ms).unwrap_or(i32::MAX))
    .bind(ctx.to_string())
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::error!(%err, hook_id = %hook.id, "Failed to log hook execution");
    }
}

/// `recordSkip` for a schedule: logged unless the latest row is the same skip.
async fn record_skip(
    db: &PgPool,
    hook: &DueHook,
    reason: &str,
    detail: Value,
    started: i64,
    ctx: &Value,
) {
    let last: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status::text, error FROM hook_executions WHERE hook_id = $1::uuid ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&hook.id)
    .fetch_optional(db)
    .await
    .unwrap_or(None);
    if matches!(&last, Some((s, Some(e))) if s == "skipped" && e == reason) {
        return;
    }
    let mut result = Map::new();
    result.insert("skipped".into(), reason.into());
    if let Value::Object(d) = detail {
        result.extend(d);
    }
    let result = Value::Object(result);
    log_execution(
        db,
        hook,
        "skipped",
        Some(&result),
        Some(reason),
        now_ms() - started,
        ctx,
    )
    .await;
}

/// `reserveRun`: count one run only while cooldown and max executions still
/// allow it, decided by the database.
async fn reserve_run(db: &PgPool, hook_id: &str) -> Result<bool, sqlx::Error> {
    let row: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET execution_count = execution_count + 1, last_executed_at = now()
          WHERE id = $1::uuid
            AND (max_executions IS NULL OR max_executions <= 0 OR execution_count < max_executions)
            AND (cooldown_ms IS NULL OR cooldown_ms <= 0 OR last_executed_at IS NULL
                 OR last_executed_at <= now() - cooldown_ms * interval '1 millisecond')
         RETURNING 1",
    )
    .bind(hook_id)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `triggerHook(hook.id, schedule event, context, { claimedRow })`: the
/// action's result, or `None` when a gate declined the run.
async fn trigger_hook(
    db: &PgPool,
    hook: &DueHook,
    ctx: &Value,
) -> Result<Option<ActionResult>, sqlx::Error> {
    let started = now_ms();
    if !conditions_pass(&hook.conditions, ctx) {
        return Ok(None);
    }
    // runDeclined: cooldown and max executions before the owner is read.
    if let Some((reason, detail)) = declined(hook, now_ms()) {
        tracing::debug!(hook_id = %hook.id, reason, "Hook not run");
        record_skip(db, hook, reason, detail, started, ctx).await;
        return Ok(None);
    }
    if !owner_active(db, &hook.user_id).await? {
        tracing::info!(hook_id = %hook.id, user_id = %hook.user_id, "Hook skipped: owner is deactivated");
        return Ok(None);
    }
    if !reserve_run(db, &hook.id).await? {
        tracing::debug!(hook_id = %hook.id, "Hook run not reserved (cooldown or max executions)");
        record_skip(db, hook, "not_reserved", json!({}), started, ctx).await;
        return Ok(None);
    }
    let result = execute_action(&hook.action, &hook.action_config);
    log_execution(
        db,
        hook,
        if result.success { "success" } else { "error" },
        result.data.as_ref(),
        result.error.as_deref(),
        now_ms() - started,
        ctx,
    )
    .await;
    tracing::info!(hook_id = %hook.id, hook_name = %hook.name, success = result.success, "Hook executed");
    Ok(Some(result))
}

async fn clear_last_error(db: &PgPool, hook_id: &str) {
    let cleared = sqlx::query(
        "UPDATE hooks SET last_error = NULL,
                updated_at = timestamptz 'epoch' + $2::bigint * interval '1 millisecond'
          WHERE id = $1::uuid",
    )
    .bind(hook_id)
    .bind(now_ms())
    .execute(db)
    .await;
    if let Err(err) = cleared {
        tracing::error!(%err, %hook_id, "Could not clear the scheduled hook's last error");
    }
}

/// The first `n` UTF-16 code units of `s`, as JavaScript's `slice(0, n)`.
// ponytail: a surrogate pair cut in half is dropped whole; JS keeps the lone
// half, which the driver stores as U+FFFD.
fn js_slice(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// `NotificationService.notify` as far as it writes: the stored row. The live
/// push to Node's WebSocket clients is the gateway's (plan item 3j).
async fn notify_failed(db: &PgPool, hook: &DueHook, failure: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, NULL, 'schedule_failed', $2, $3, $4::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(&hook.user_id)
    .bind(format!("Scheduled task \"{}\" failed", hook.name))
    .bind(js_slice(failure, 280))
    .bind(json!({ "hookId": hook.id }).to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// A failed run sets `lastError`; only the run that sets it from empty (or
/// over a not-started marker) tells the owner, atomically.
async fn record_failure(db: &PgPool, hook: &DueHook, failure: &str) -> Result<(), sqlx::Error> {
    let last_error = js_slice(failure, 2000);
    let first: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET last_error = $2, updated_at = timestamptz 'epoch' + $3::bigint * interval '1 millisecond'
          WHERE id = $1::uuid AND (last_error IS NULL OR last_error LIKE $4)
         RETURNING 1",
    )
    .bind(&hook.id)
    .bind(last_error)
    .bind(now_ms())
    .bind(format!("{NOT_STARTED_PREFIX}%"))
    .fetch_optional(db)
    .await?;
    if first.is_some() {
        notify_failed(db, hook, failure).await
    } else {
        sqlx::query(
            "UPDATE hooks SET last_error = $2, updated_at = timestamptz 'epoch' + $3::bigint * interval '1 millisecond'
              WHERE id = $1::uuid",
        )
        .bind(&hook.id)
        .bind(last_error)
        .bind(now_ms())
        .execute(db)
        .await?;
        Ok(())
    }
}

/// `fireClaimedScheduleHook`: run one hook this instance claimed in the tick
/// at `now`.
pub async fn fire_claimed(db: &PgPool, claimed: &Claimed, now: DateTime<Utc>) -> Outcome {
    let hook = &claimed.hook;
    let ctx = schedule_context(hook, now);
    let failure = match trigger_hook(db, hook, &ctx).await {
        Ok(None) => {
            tracing::info!(hook_id = %hook.id, name = %hook.name, "Scheduled hook not run (cooldown, max executions, conditions or owner)");
            clear_last_error(db, &hook.id).await;
            return Outcome::NotRun;
        }
        Ok(Some(r)) if r.success => None,
        Ok(Some(r)) => Some(
            r.error
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "The action did not succeed".into()),
        ),
        Err(err) => Some(err.to_string()),
    };
    let Some(failure) = failure else {
        clear_last_error(db, &hook.id).await;
        tracing::info!(hook_id = %hook.id, name = %hook.name, next_run = ?claimed.next_run_at, "Scheduled hook completed");
        return Outcome::Success;
    };
    tracing::error!(error = %failure, hook_id = %hook.id, "Scheduled hook execution failed");
    if let Err(err) = record_failure(db, hook, &failure).await {
        tracing::error!(%err, hook_id = %hook.id, "Could not record or report the failed scheduled hook");
    }
    Outcome::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Value {
        json!({"schedule": {"cronExpression": "* * * * *", "scheduledTime": "2026-11-26T10:00:00.000Z", "hookName": "h", "n": 5}})
    }

    fn cond(field: &str, operator: &str, value: Option<Value>) -> Value {
        let mut c = json!({"field": field, "operator": operator});
        if let Some(v) = value {
            c["value"] = v;
        }
        json!([c])
    }

    #[test]
    fn conditions_follow_node_semantics() {
        let c = ctx();
        for (cond, want) in [
            (cond("schedule.hookName", "equals", Some(json!("h"))), true),
            (cond("schedule.hookName", "equals", Some(json!("x"))), false),
            (cond("schedule.missing", "equals", None), true),
            (cond("schedule.missing", "equals", Some(Value::Null)), false),
            // The Date is no string: nothing matches it.
            (
                cond(
                    "schedule.scheduledTime",
                    "equals",
                    Some(json!("2026-11-26T10:00:00.000Z")),
                ),
                false,
            ),
            (cond("schedule.scheduledTime", "equals", None), false),
            (cond("schedule.constructor", "equals", None), false),
            (
                cond("schedule.cronExpression", "contains", Some(json!("* *"))),
                true,
            ),
            (
                cond("schedule.hookName", "matches", Some(json!("^h$"))),
                true,
            ),
            (
                cond("schedule.hookName", "matches", Some(json!("(?<=x)h"))),
                false,
            ),
            (cond("schedule.n", "gt", Some(json!(4))), true),
            (cond("schedule.n", "lt", Some(json!(4.5))), false),
            (cond("schedule.n", "equals", Some(json!(5.0))), true),
            (cond("schedule.n", "gt", Some(json!("4"))), false),
            (
                cond("schedule.hookName", "in", Some(json!(["a", "h"]))),
                true,
            ),
            (cond("schedule.hookName", "in", Some(json!("h"))), false),
            (cond("schedule", "equals", Some(json!({}))), false),
            (cond("schedule.hookName", "nope", Some(json!("h"))), false),
        ] {
            assert_eq!(conditions_pass(&cond, &c), want, "{cond}");
        }
        assert!(conditions_pass(&json!([]), &c));
        assert!(conditions_pass(&Value::Null, &c));
    }

    #[test]
    fn safe_regexp_rejects_what_node_rejects() {
        assert!(safe_regexp(&"a".repeat(201)).is_none());
        assert!(safe_regexp(&"a".repeat(200)).is_some());
        assert!(safe_regexp("x.*.*.*y").is_none());
        assert!(safe_regexp("(a+)+").is_none());
        assert!(safe_regexp("(a+)(a+)+").is_none());
        assert!(safe_regexp("(a+)b+").is_some());
        assert!(safe_regexp("(ab)+").is_some());
        assert!(safe_regexp("(").is_none());
    }

    #[test]
    fn native_actions_are_the_config_errors_only() {
        assert_eq!(
            native_action("webhook", &json!({"webhookUrl": ""}))
                .and_then(|r| r.error)
                .as_deref(),
            Some("Webhook URL not configured")
        );
        assert!(native_action("webhook", &json!({"webhookUrl": "https://x"})).is_none());
        assert!(native_action("notify", &json!({})).is_some());
        assert!(native_action("notify", &json!({"notifyChannels": "telegram:1"})).is_some());
        assert!(native_action("notify", &json!({"notifyOwner": true})).is_none());
        assert!(native_action("notify", &json!({"notifyChannels": ["x"]})).is_none());
        assert!(native_action("notify", &json!({"channelType": "t", "channelId": "1"})).is_none());
        assert!(native_action("notify", &json!({"channelType": "t"})).is_some());
        assert!(native_action("notify", &json!({"module": "mail"})).is_none());
        assert!(native_action("notify", &Value::Null).is_none());
        for a in ["spawn_agent", "execute_tool", "n8n_workflow"] {
            assert!(native_action(a, &json!({})).is_none(), "{a}");
        }
    }

    #[test]
    fn js_slice_counts_utf16_units() {
        assert_eq!(js_slice("abc", 2), "ab");
        assert_eq!(js_slice("äbc", 2), "äb");
        assert_eq!(js_slice("😀x", 2), "😀");
        assert_eq!(js_slice("x😀", 2), "x");
        assert_eq!(js_slice("ab", 5), "ab");
    }

    #[test]
    fn schedule_gates_observe_exact_cooldown_and_execution_boundaries() {
        let mut hook = DueHook {
            id: "boundary".into(),
            user_id: "owner".into(),
            name: "boundary".into(),
            action: "webhook".into(),
            trigger_config: json!({}),
            action_config: json!({}),
            conditions: json!([]),
            cooldown_ms: Some(1000),
            max_executions: Some(2),
            execution_count: 1,
            last_executed_at_ms: Some(10_000),
            next_run_at_ms: 10_000,
        };
        assert_eq!(
            declined(&hook, 10_999),
            Some(("cooldown", json!({"cooldownRemainingMs": 1})))
        );
        assert_eq!(declined(&hook, 11_000), None);
        assert_eq!(declined(&hook, 11_001), None);
        hook.execution_count = 2;
        assert_eq!(
            declined(&hook, 11_000),
            Some((
                "max_executions",
                json!({"executionCount": 2, "maxExecutions": 2})
            ))
        );
        // Cooldown wins when both gates reject; a future last-run timestamp
        // must not allow execution after a clock adjustment.
        assert_eq!(
            declined(&hook, 9_999),
            Some(("cooldown", json!({"cooldownRemainingMs": 1001})))
        );
        hook.cooldown_ms = Some(0);
        hook.max_executions = Some(0);
        assert_eq!(declined(&hook, 9_999), None, "zero means unlimited");
        hook.cooldown_ms = Some(1000);
        hook.last_executed_at_ms = None;
        assert_eq!(declined(&hook, 9_999), None, "first run has no cooldown");
    }
}
