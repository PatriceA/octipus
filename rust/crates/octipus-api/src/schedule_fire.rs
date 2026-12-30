//! Running a claimed schedule hook: `fireClaimedScheduleHook`
//! (src/core/cron-runner.ts) with the parts of `HookManager.triggerHook` /
//! `runHook` (src/hooks/manager.ts) and `executeAction` (src/hooks/actions.ts)
//! that a schedule run goes through.
//!
//! Ported: the trigger match, `conditions`, the run gates (cooldown, max
//! executions, deactivated owner) with their `skipped` rows, the run
//! reservation and its hand-back for a run that never started, the
//! `hook_executions` row, `lastError`, the once-per-streak `schedule_failed`
//! notification and `retryNotStartedHook`.
//!
//! Every action `executeAction` knows runs natively ([`is_native`]):
//! `webhook` (`executeWebhook` through the SSRF guard of [`crate::ssrf`]),
//! `n8n_workflow` (`executeN8NWorkflow`), and through
//! [`crate::schedule_actions`] the module gate, `notify`, `spawn_agent` and
//! `execute_tool`. Only an action name Node does not know is refused
//! ([`crate::cron::non_native_hooks`]). A schedule with a `watch` is probed
//! first and skipped while nothing changed ([`crate::schedule_watch`]).

use std::cmp::Ordering;

use chrono::{DateTime, SecondsFormat, Utc};
use octipus_core::config::Env;
use octipus_models::js;
use octipus_security::vault::VaultKeys;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::cron::{Claimed, DueHook, truthy};
use crate::schedule_actions::{self, Halt};
use crate::schedule_guard;
use crate::schedule_watch::{self, Check, Ended};
use crate::ssrf;

/// `NOT_STARTED_PREFIX` (src/core/cron-runner.ts).
pub const NOT_STARTED_PREFIX: &str = "Not started: ";

/// What a schedule run came to (`ScheduleFireOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed,
    /// A gate declined it (cooldown, max executions, conditions, owner).
    NotRun,
    /// Nothing to do yet: unchanged sources, a check that said no, a pause
    /// after failures or the owner's daily limit.
    Skipped,
}

/// `ActionResult` (src/hooks/actions.ts), the parts a native action sets.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionResult {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
}

fn failed(error: &str) -> ActionResult {
    schedule_actions::failed(error)
}

/// The actions `executeAction` knows.
pub const ACTIONS: [&str; 5] = [
    "notify",
    "spawn_agent",
    "webhook",
    "n8n_workflow",
    "execute_tool",
];

/// Whether Rust runs this action: every action Node's `executeAction`
/// knows, whatever its configuration (a bad one fails the run with Node's
/// error); an unknown name is Node's `Unknown action type` too, but nothing
/// would ever run it, so the cron switch refuses it.
#[must_use]
pub fn is_native(action: &str, _config: &Value) -> bool {
    ACTIONS.contains(&action)
}

/// Whether the heartbeat tick runs this `heartbeat` hook's action:
/// `spawn_agent` (the gated role turn or task dispatch, [`crate::cron::heartbeat`])
/// and every action [`is_native`] runs.
#[must_use]
pub fn is_native_heartbeat(action: &str, config: &Value) -> bool {
    is_native(action, config)
}

/// `executeAction(hook, context)` for the hook [`run_hook_with`] runs.
pub(crate) async fn execute_action(
    db: &PgPool,
    env: &Env,
    action: &str,
    config: &Value,
    ctx: &Value,
    now: DateTime<Utc>,
) -> ActionResult {
    if let Some(r) = schedule_actions::module_off(db, env, config).await {
        return r;
    }
    let hook = schedule_actions::current().map(|(h, _)| h);
    // Boxed: the agent and tool runtimes make large futures, and every
    // caller up to the cron and webhook tasks would carry them inline.
    match action {
        "notify" => {
            Box::pin(schedule_actions::notify(
                db,
                hook.as_ref(),
                config,
                ctx,
                now,
            ))
            .await
        }
        "spawn_agent" => Box::pin(schedule_actions::spawn_agent(db, config, ctx, now)).await,
        "webhook" if !truthy(config.get("webhookUrl")) => failed("Webhook URL not configured"),
        "webhook" => Box::pin(webhook(config, ctx, now)).await,
        "n8n_workflow" => Box::pin(n8n_workflow(db, env, config, ctx)).await,
        "execute_tool" => Box::pin(schedule_actions::execute_tool(db, config, ctx, now)).await,
        _ => failed(&format!("Unknown action type: {action}")),
    }
}

/// `String(value)` for a JSON value.
pub(crate) fn js_str(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(_) => js::stringify(v),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_str(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `String(date)` of the schedule's `scheduledTime`.
// ponytail: always UTC in English; Node prints the process time zone and an
// ICU zone name in the process locale (equal under TZ=UTC, LANG=C).
fn js_date_string(t: DateTime<Utc>) -> String {
    t.format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
        .to_string()
}

/// `getNestedValue(context, path)` rendered with `String()`, `None` when it
/// is undefined.
fn template_value(path: &str, ctx: &Value, now: DateTime<Utc>) -> Option<String> {
    enum At<'a> {
        Json(&'a Value),
        Date,
        Len(usize),
        Proto(&'static str),
    }
    let mut cur = At::Json(ctx);
    let mut first: Option<&str> = None;
    for (i, part) in path.split('.').enumerate() {
        cur = match cur {
            At::Json(Value::Object(m)) => {
                if i == 1 && first == Some("schedule") && part == "scheduledTime" {
                    At::Date
                } else if let Some(v) = m.get(part) {
                    At::Json(v)
                } else {
                    At::Proto(OBJECT_PROTO.iter().find(|p| **p == part)?)
                }
            }
            At::Json(Value::Array(a)) if part == "length" => At::Len(a.len()),
            At::Json(Value::Array(a)) => {
                At::Json(part.parse::<usize>().ok().and_then(|n| a.get(n))?)
            }
            // ponytail: members of the Date and of Object.prototype read as
            // undefined; in Node they are functions rendered as source text.
            _ => return None,
        };
        if i == 0 {
            first = Some(part);
        }
    }
    Some(match cur {
        At::Json(v) => js_str(v),
        At::Date => js_date_string(now),
        At::Len(n) => n.to_string(),
        At::Proto("__proto__") => "[object Object]".into(),
        At::Proto("constructor") => "function Object() { [native code] }".into(),
        At::Proto(name) => format!("function {name}() {{ [native code] }}"),
    })
}

/// `interpolateTemplate(template, context)` without webhook fencing (a
/// schedule context has no webhook payload).
pub(crate) fn interpolate(template: &str, ctx: &Value, now: DateTime<Utc>) -> String {
    let Ok(re) = regex::Regex::new(r"\{\{([^}]+)\}\}") else {
        return template.to_owned();
    };
    re.replace_all(template, |c: &regex::Captures<'_>| {
        template_value(c[1].trim(), ctx, now).unwrap_or_else(|| c[0].to_owned())
    })
    .into_owned()
}

/// `executeWebhook`: past the URL check, through `fetchGuarded`, in a
/// `webhook.deliver` span that records the host only. With
/// `OCTIPUS_TRACE_PROPAGATE_OUTBOUND=true` the request carries that span's
/// `traceparent`, unless the hook sets one itself.
async fn webhook(config: &Value, ctx: &Value, now: DateTime<Utc>) -> ActionResult {
    let url = js_str(config.get("webhookUrl").unwrap_or(&Value::Null));
    let method = config
        .get("webhookMethod")
        .filter(|m| truthy(Some(m)))
        .map_or_else(|| "POST".to_owned(), js_str);
    let body = match config.get("webhookBody") {
        Some(Value::String(t)) if !t.is_empty() => interpolate(t, ctx, now),
        Some(b) if truthy(Some(b)) => return failed("template.replace is not a function"),
        _ => ctx.to_string(),
    };
    let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if let Some(Value::Object(h)) = config.get("webhookHeaders") {
        // `{'Content-Type': ..., ...headers}`: a same-name key replaces the
        // value in place; only a different-case name reaches `Headers` twice.
        for (k, v) in h {
            let v = js_str(v);
            match headers.iter_mut().find(|(n, _)| n == k) {
                Some(slot) => slot.1 = v,
                None => headers.push((k.clone(), v)),
            }
        }
    }
    let target = url::Url::parse(&url).ok();
    let span = octipus_core::telemetry::webhook_deliver(
        &method,
        target
            .as_ref()
            .and_then(url::Url::host_str)
            .unwrap_or_default(),
        target.as_ref().map_or("", url::Url::scheme),
    );
    if !headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("traceparent"))
        && let Some(traceparent) = crate::telemetry::outbound_traceparent(&span)
    {
        headers.push(("traceparent".to_owned(), traceparent));
    }
    let req = ssrf::Request {
        body: (method != "GET").then(|| body.into_bytes()),
        method,
        headers,
    };
    let sent = tracing::Instrument::instrument(
        ssrf::fetch_guarded(&url, &req, 5, &ssrf::system_resolve),
        span.clone(),
    )
    .await;
    match &sent {
        Ok(res) => octipus_core::telemetry::record_client_status(&span, res.status),
        Err(_) => octipus_core::telemetry::fail(&span, "Blocked"),
    }
    match sent {
        Ok(res) => ActionResult {
            success: res.ok(),
            data: Some(json!({ "status": res.status, "body": res.body })),
            error: None,
        },
        Err(e) => failed(&format!("Webhook URL blocked: {e}")),
    }
}

/// `getConfig().n8n` as `loadRuntimeConfig` builds it: the `n8n.url` row,
/// else `N8N_URL`; the `n8n_api_key` system secret, else `N8N_API_KEY`.
/// `None` without a URL.
// ponytail: read per run; Node reads it at boot and on settings changes, so
// the vault access of the API key is counted per run here, per load there.
async fn n8n_config(
    db: &PgPool,
    env: &Env,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    let var = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT value, value_type FROM settings WHERE key = 'n8n.url'")
            .fetch_optional(db)
            .await?;
    let url = match row.map(|(v, t)| crate::pipeline::settings::deserialize(&v, &t)) {
        None | Some(Value::Null) => var("N8N_URL"),
        Some(Value::String(s)) if s.is_empty() => var("N8N_URL"),
        Some(v) => Some(js_str(&v)),
    };
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    let key = match system_secret(db, env, "n8n_api_key").await {
        Some(k) => Some(k),
        None => var("N8N_API_KEY"),
    };
    Ok(Some((url, key)))
}

/// `vault.getSystemSecret(name)`: the value, or `None` when absent, empty or
/// unreadable (logged, as Node does).
async fn system_secret(db: &PgPool, env: &Env, name: &str) -> Option<String> {
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM vault WHERE user_id = 'system' AND scope = 'system' AND is_active AND name = $1)",
    )
    .bind(name)
    .fetch_one(db)
    .await;
    match exists {
        Ok(true) => {}
        Ok(false) => return None,
        Err(err) => {
            tracing::warn!(%err, name, "Failed to retrieve system secret");
            return None;
        }
    }
    let master = env.get("MASTER_KEY").cloned().unwrap_or_default();
    let keys = match tokio::task::spawn_blocking(move || VaultKeys::new(&master)).await {
        Ok(Ok(k)) => k,
        Ok(Err(err)) => {
            tracing::warn!(%err, name, "Failed to retrieve system secret");
            return None;
        }
        Err(err) => {
            tracing::warn!(%err, name, "Failed to retrieve system secret");
            return None;
        }
    };
    match crate::routes::vault::get_by_name(db, &keys, "system", name).await {
        Ok(v) => v.filter(|s| !s.is_empty()),
        Err(err) => {
            tracing::warn!(%err, name, "Failed to retrieve system secret");
            None
        }
    }
}

/// V8's `JSON.parse` message for what `response.json()` rejects.
// ponytail: exact for an empty body and a body whose first token is not
// JSON (an HTML or text error page); otherwise serde_json's wording.
pub(crate) fn json_parse_error(text: &str, err: &serde_json::Error) -> String {
    let rest = text.trim_start_matches([' ', '\t', '\n', '\r']);
    let Some(c) = rest.chars().next() else {
        return "Unexpected end of JSON input".into();
    };
    if matches!(c, '{' | '[' | '"' | '-' | '0'..='9' | 't' | 'f' | 'n') {
        return err.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (len, pos) = (chars.len(), chars.len() - rest.chars().count());
    let s = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    let context = if len <= 20 {
        format!("\"{text}\"")
    } else if pos < 10 {
        format!("\"{}\"...", s(0, pos + 10))
    } else if pos >= len - 10 {
        format!("...\"{}\"", s(pos - 10, len))
    } else {
        format!("...\"{}\"...", s(pos - 10, pos + 10))
    };
    format!("Unexpected token '{c}', {context} is not valid JSON")
}

/// `executeN8NWorkflow`: POST `{...workflowData, triggerContext}` to
/// `<n8n.url>/api/v1/workflows/<workflowId>/execute` with plain `fetch` (no
/// SSRF guard, redirects followed, as in Node).
async fn n8n_workflow(db: &PgPool, env: &Env, config: &Value, ctx: &Value) -> ActionResult {
    let (base, key) = match n8n_config(db, env).await {
        Ok(Some(c)) => c,
        Ok(None) => return failed("N8N not configured"),
        Err(err) => return failed(&err.to_string()),
    };
    let Some(id) = config.get("workflowId").filter(|w| truthy(Some(w))) else {
        return failed("Workflow ID not specified");
    };
    let url = format!("{base}/api/v1/workflows/{}/execute", js_str(id));
    let mut body = Map::new();
    match config.get("workflowData") {
        Some(Value::Object(m)) => body.extend(m.clone()),
        Some(Value::Array(a)) => {
            body.extend(
                a.iter()
                    .enumerate()
                    .map(|(i, v)| (i.to_string(), v.clone())),
            );
        }
        // ponytail: spreads chars, JS spreads UTF-16 units (differs only
        // outside the BMP).
        Some(Value::String(s)) => body.extend(
            s.chars()
                .enumerate()
                .map(|(i, c)| (i.to_string(), Value::from(c.to_string()))),
        ),
        _ => {}
    }
    body.insert("triggerContext".into(), ctx.clone());
    let Ok(parsed) = reqwest::Url::parse(&url) else {
        return failed(&format!("Failed to parse URL from {url}"));
    };
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
    {
        Ok(c) => c,
        Err(err) => return failed(&err.to_string()),
    };
    let mut rb = client
        .post(parsed)
        .header("content-type", "application/json")
        .body(Value::Object(body).to_string());
    if let Some(k) = key {
        rb = rb.header("x-n8n-api-key", k);
    }
    let read = async {
        let res = rb.send().await?;
        let ok = res.status().is_success();
        Ok::<_, reqwest::Error>((ok, res.bytes().await?))
    };
    let (ok, bytes) = match read.await {
        Ok(r) => r,
        Err(err) => {
            tracing::debug!(%err, "n8n request failed");
            return failed("fetch failed");
        }
    };
    let text = ssrf::body_text(&bytes);
    match serde_json::from_str::<Value>(&text) {
        Ok(data) => ActionResult {
            success: ok,
            data: Some(data).filter(|d| !d.is_null()),
            error: None,
        },
        Err(err) => failed(&json_parse_error(&text, &err)),
    }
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

/// Two numbers in order. Whole ones are compared as such: as doubles, two
/// neighbouring ids beyond 2^53 are the same.
fn order(a: &serde_json::Number, b: &serde_json::Number) -> Option<Ordering> {
    let whole = |n: &serde_json::Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (whole(a), whole(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// JavaScript `===` between a reached value and one from the condition JSON,
/// with whole numbers compared exactly ([`order`]).
fn strict_eq(a: Js<'_>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Js::Undefined, None) | (Js::Json(Value::Null), Some(Value::Null)) => true,
        (Js::Json(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Js::Json(Value::String(x)), Some(Value::String(y))) => x == y,
        (Js::Json(Value::Number(x)), Some(Value::Number(y))) => {
            order(x, y) == Some(Ordering::Equal)
        }
        // Objects and arrays are compared by identity: never the same.
        _ => false,
    }
}

/// `safeRegExp` (src/utils/sanitize.ts) compiled with the `regex` crate.
// ponytail: Rust regex syntax, not ECMAScript; a pattern only JS accepts
// (lookaround, backreferences) never matches. Exact once rquickjs lands (3h).
fn safe_regexp(pattern: &str, ignore_case: bool) -> Option<regex::Regex> {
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
    regex::RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .ok()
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
            (Value::String(s), Value::String(p)) => {
                safe_regexp(p, false).is_some_and(|r| r.is_match(s))
            }
            _ => false,
        },
        "gt" | "lt" => match (v, e) {
            (Value::Number(a), Value::Number(b)) if operator == "gt" => {
                order(a, b) == Some(Ordering::Greater)
            }
            (Value::Number(a), Value::Number(b)) => order(a, b) == Some(Ordering::Less),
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

/// How a run is logged and gated: `TriggerEvent.type` and `manualTest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fire<'a> {
    pub trigger_type: &'a str,
    /// A test fire: no cooldown, max executions or reservation, logged as
    /// `manual_test`.
    pub manual_test: bool,
}

const SCHEDULE: Fire<'static> = Fire {
    trigger_type: "schedule",
    manual_test: false,
};

/// One `hook_executions` row (`logExecution`: failures are logged, never
/// raised; `user_id` stays null, as Node writes it).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn log_execution(
    db: &PgPool,
    hook: &DueHook,
    fire: Fire<'_>,
    status: &str,
    result: Option<&Value>,
    error: Option<&str>,
    duration_ms: i64,
    ctx: &Value,
) {
    let written = sqlx::query(
        "INSERT INTO hook_executions (hook_id, source, status, trigger_type, action_type, result, error, duration_ms, trigger_context)
         VALUES ($1::uuid, $8::execution_source, $2::execution_status, $9, $3, $4::jsonb, $5, $6, $7::jsonb)",
    )
    .bind(&hook.id)
    .bind(status)
    .bind(&hook.action)
    .bind(result.map(Value::to_string))
    .bind(error)
    .bind(i32::try_from(duration_ms).unwrap_or(i32::MAX))
    .bind(ctx.to_string())
    .bind(if fire.manual_test { "manual_test" } else { "hook" })
    .bind(fire.trigger_type)
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::error!(%err, hook_id = %hook.id, "Failed to log hook execution");
    }
}

/// `recordSkip`: logged unless the latest row is the same skip (a webhook
/// skip is always logged).
async fn record_skip(
    db: &PgPool,
    hook: &DueHook,
    fire: Fire<'_>,
    reason: &str,
    detail: Value,
    started: i64,
    ctx: &Value,
) {
    if fire.trigger_type != "webhook" {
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
        fire,
        "skipped",
        Some(&result),
        Some(reason),
        now_ms() - started,
        ctx,
    )
    .await;
}

/// `reserveRun`: count one run only while cooldown and max executions still
/// allow it, decided by the database. The stamped `last_executed_at` (epoch
/// ms), `None` when not reserved.
async fn reserve_run(db: &PgPool, hook_id: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE hooks SET execution_count = execution_count + 1, last_executed_at = now()
          WHERE id = $1::uuid
            AND (max_executions IS NULL OR max_executions <= 0 OR execution_count < max_executions)
            AND (cooldown_ms IS NULL OR cooldown_ms <= 0 OR last_executed_at IS NULL
                 OR last_executed_at <= now() - cooldown_ms * interval '1 millisecond')
         RETURNING floor(extract(epoch FROM last_executed_at) * 1000)::bigint",
    )
    .bind(hook_id)
    .fetch_optional(db)
    .await
}

/// `unreserveRun`: hand the reservation of a run that never started back;
/// `last_executed_at` is restored only while it is still this run's stamp.
async fn unreserve_run(db: &PgPool, hook: &DueHook, reserved_ms: i64) {
    let undone = sqlx::query(
        "UPDATE hooks SET execution_count = GREATEST(execution_count - 1, 0),
                last_executed_at = CASE WHEN floor(extract(epoch FROM last_executed_at) * 1000)::bigint = $2
                    THEN timestamptz 'epoch' + $3::bigint * interval '1 millisecond' ELSE last_executed_at END
          WHERE id = $1::uuid",
    )
    .bind(&hook.id)
    .bind(reserved_ms)
    .bind(hook.last_executed_at_ms)
    .execute(db)
    .await;
    if let Err(err) = undone {
        tracing::warn!(%err, hook_id = %hook.id, "Could not hand back the run reservation of a hook run that never started");
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `runHook(hook, event, context, { logSkips: true, manualTest })` after the
/// trigger match: conditions, the run gates, the reservation, the action and
/// its `hook_executions` row. The action's result, or `None` when a gate
/// declined the run. `ctx` is the full trigger context; the row stores
/// [`sanitize_context`] of it.
///
/// # Errors
/// A database error before the action ran (Node's rejected `triggerHook`).
pub async fn run_hook(
    db: &PgPool,
    env: &Env,
    hook: &DueHook,
    fire: Fire<'_>,
    ctx: &Value,
    now: DateTime<Utc>,
) -> Result<Option<ActionResult>, sqlx::Error> {
    Ok(run_hook_halt(db, env, hook, fire, ctx, now)
        .await?
        .map(|(r, _)| r))
}

/// [`run_hook`] with whether the action never started or was dropped.
async fn run_hook_halt(
    db: &PgPool,
    env: &Env,
    hook: &DueHook,
    fire: Fire<'_>,
    ctx: &Value,
    now: DateTime<Utc>,
) -> Result<Option<(ActionResult, Halt)>, sqlx::Error> {
    run_hook_inner(db, hook, fire, ctx, || {
        execute_action(db, env, &hook.action, &hook.action_config, ctx, now)
    })
    .await
}

/// [`run_hook`] with the action supplied by the caller: the heartbeat's
/// gated `spawn_agent` ([`crate::cron::heartbeat`]) goes through the same
/// conditions, gates, reservation and `hook_executions` row.
///
/// # Errors
/// A database error before the action ran.
pub async fn run_hook_with<F>(
    db: &PgPool,
    hook: &DueHook,
    fire: Fire<'_>,
    ctx: &Value,
    action: impl FnOnce() -> F,
) -> Result<Option<ActionResult>, sqlx::Error>
where
    F: Future<Output = ActionResult>,
{
    Ok(run_hook_inner(db, hook, fire, ctx, action)
        .await?
        .map(|(r, _)| r))
}

/// Conditions, cooldown, max executions and the owner: whether the hook may
/// run now, without reserving a run. A cooldown or max-executions skip is
/// logged.
async fn passes_gates(
    db: &PgPool,
    hook: &DueHook,
    fire: Fire<'_>,
    ctx: &Value,
) -> Result<bool, sqlx::Error> {
    let started = now_ms();
    if !conditions_pass(&hook.conditions, ctx) {
        return Ok(false);
    }
    let logged = sanitize_context(ctx);
    // runDeclined: cooldown and max executions (not for a test) before the
    // owner is read.
    if !fire.manual_test
        && let Some((reason, detail)) = declined(hook, now_ms())
    {
        tracing::debug!(hook_id = %hook.id, reason, "Hook not run");
        record_skip(db, hook, fire, reason, detail, started, &logged).await;
        return Ok(false);
    }
    if !owner_active(db, &hook.user_id).await? {
        tracing::info!(hook_id = %hook.id, user_id = %hook.user_id, "Hook skipped: owner is deactivated");
        return Ok(false);
    }
    Ok(true)
}

async fn run_hook_inner<F>(
    db: &PgPool,
    hook: &DueHook,
    fire: Fire<'_>,
    ctx: &Value,
    action: impl FnOnce() -> F,
) -> Result<Option<(ActionResult, Halt)>, sqlx::Error>
where
    F: Future<Output = ActionResult>,
{
    let started = now_ms();
    if !passes_gates(db, hook, fire, ctx).await? {
        return Ok(None);
    }
    let logged = sanitize_context(ctx);
    let reserved = if fire.manual_test {
        None
    } else if let Some(at) = reserve_run(db, &hook.id).await? {
        Some(at)
    } else {
        tracing::debug!(hook_id = %hook.id, "Hook run not reserved (cooldown or max executions)");
        record_skip(db, hook, fire, "not_reserved", json!({}), started, &logged).await;
        return Ok(None);
    };
    let (result, halt) =
        schedule_actions::scoped(db, hook, fire.trigger_type, Box::pin(action())).await;
    // Refused before any work started, or dropped by `/stop`: the
    // reservation is handed back, so a retry is not skipped by a cooldown or
    // max executions this run never used.
    if halt != Halt::Ran
        && let Some(at) = reserved
    {
        unreserve_run(db, hook, at).await;
    }
    let status = match (result.success, halt) {
        (true, _) => "success",
        (false, Halt::DroppedByStop) => "skipped",
        (false, _) => "error",
    };
    log_execution(
        db,
        hook,
        fire,
        status,
        result.data.as_ref(),
        result.error.as_deref().filter(|e| !e.is_empty()),
        now_ms() - started,
        &logged,
    )
    .await;
    tracing::info!(hook_id = %hook.id, hook_name = %hook.name, success = result.success, "Hook executed");
    Ok(Some((result, halt)))
}

/// `sanitizeContext`: what a `hook_executions` row keeps of the context.
#[must_use]
pub fn sanitize_context(ctx: &Value) -> Value {
    let mut out = Map::new();
    let pick = |v: &Value, keys: &[&str]| {
        Value::Object(
            keys.iter()
                .filter_map(|k| v.get(*k).map(|x| ((*k).to_owned(), x.clone())))
                .collect(),
        )
    };
    if let Some(m) = ctx.get("message").filter(|v| v.is_object()) {
        let mut s = pick(m, &["channelType", "channelId", "userId"]);
        let content = m.get("content").and_then(Value::as_str).unwrap_or_default();
        s["content"] = js_slice(content, 500).into();
        out.insert("message".into(), s);
    }
    if let Some(a) = ctx.get("agent").filter(|v| v.is_object()) {
        out.insert(
            "agent".into(),
            pick(a, &["id", "sessionId", "topic", "status"]),
        );
    }
    if let Some(t) = ctx.get("tool").filter(|v| v.is_object()) {
        out.insert("tool".into(), pick(t, &["name", "toolId"]));
    }
    if let Some(s) = ctx.get("schedule").filter(|v| v.is_object()) {
        out.insert("schedule".into(), s.clone());
    }
    if let Some(w) = ctx.get("webhook").filter(|v| v.is_object()) {
        out.insert("webhook".into(), pick(w, &["path", "method"]));
    }
    Value::Object(out)
}

/// `includes` over a JSON string array.
fn listed(list: Option<&Value>, value: Option<&Value>) -> bool {
    match list.and_then(Value::as_array) {
        Some(a) if !a.is_empty() => value.is_some_and(|v| a.contains(v)),
        _ => true,
    }
}

/// `matchesTrigger(hook, event, context)`: `event.type` is the hook's own
/// trigger (every caller here fires one hook by id); `target` is
/// `event.data.hookId`.
#[must_use]
pub fn matches_trigger(
    trigger: &str,
    hook_id: &str,
    config: &Value,
    ctx: &Value,
    target: Option<&str>,
) -> bool {
    let session = config.get("sessionFilter");
    let users = session.and_then(|s| s.get("userIds"));
    match trigger {
        "message_received" => {
            let Some(m) = ctx.get("message") else {
                return false;
            };
            let content = m.get("content").and_then(Value::as_str).unwrap_or_default();
            let patterns = config.get("messagePatterns").and_then(Value::as_array);
            listed(config.get("channelTypes"), m.get("channelType"))
                && patterns.is_none_or(|p| {
                    p.is_empty()
                        || p.iter().any(|x| {
                            x.as_str()
                                .and_then(|x| safe_regexp(x, true))
                                .is_some_and(|r| r.is_match(content))
                        })
                })
                && listed(users, m.get("userId"))
        }
        "agent_started" | "agent_completed" | "agent_failed" => ctx.get("agent").is_some_and(|a| {
            listed(session.and_then(|s| s.get("topics")), a.get("topic"))
                && listed(users, a.get("userId"))
        }),
        "tool_executed" => ctx.get("tool").is_some_and(|t| {
            listed(config.get("toolIds"), t.get("toolId"))
                && listed(config.get("toolNames"), t.get("name"))
        }),
        "webhook" => match target.filter(|t| !t.is_empty()) {
            Some(t) => t == hook_id,
            None => ctx.get("webhook").is_some_and(|w| {
                !truthy(config.get("webhookPath")) || w.get("path") == config.get("webhookPath")
            }),
        },
        "schedule" | "heartbeat" => target.is_some_and(|t| !t.is_empty() && t == hook_id),
        "permission_requested" => true,
        _ => false,
    }
}

/// `triggerHook(hookId, event, context, { manualTest })`: fire exactly one
/// hook, read fresh from the database; `None` when it is unknown, disabled,
/// another user's context, does not match or a gate declined it. `target` is
/// `event.data.hookId`.
///
/// # Errors
/// A database error before the action ran.
pub async fn trigger_by_id(
    db: &PgPool,
    env: &Env,
    id: &str,
    fire: Fire<'_>,
    target: Option<&str>,
    ctx: &Value,
    now: DateTime<Utc>,
) -> Result<Option<(DueHook, ActionResult)>, sqlx::Error> {
    let Some((hook, trigger)) = enabled_hook(db, id).await? else {
        return Ok(None);
    };
    // Tenancy guard: a context that names a user only runs that user's hooks.
    let foreign = ["message", "agent"].iter().any(|k| {
        ctx.get(*k)
            .and_then(|v| v.get("userId"))
            .is_some_and(|u| truthy(Some(u)) && u.as_str() != Some(hook.user_id.as_str()))
    });
    if foreign
        || trigger != fire.trigger_type
        || !matches_trigger(&trigger, &hook.id, &hook.trigger_config, ctx, target)
    {
        return Ok(None);
    }
    Ok(run_hook(db, env, &hook, fire, ctx, now)
        .await?
        .map(|r| (hook, r)))
}

/// Enabled hook rows matching `filter` (bound to `$1`), with their trigger
/// type, highest priority first (`loadHooks`' order).
async fn enabled_hooks(
    db: &PgPool,
    filter: &str,
    bind: &str,
) -> Result<Vec<(DueHook, String)>, sqlx::Error> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<i32>,
        Option<i32>,
        i32,
        Option<i64>,
        i64,
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT trigger::text, id::text, user_id::text, name, action::text, trigger_config::text,
                action_config::text, coalesce(conditions, '[]')::text, cooldown_ms,
                max_executions, execution_count,
                floor(extract(epoch FROM last_executed_at) * 1000)::bigint,
                coalesce(floor(extract(epoch FROM next_run_at) * 1000)::bigint, 0)
           FROM hooks WHERE is_enabled AND {filter} ORDER BY priority DESC"
    )))
    .bind(bind)
    .fetch_all(db)
    .await?;
    let json =
        |s: &str| serde_json::from_str::<Value>(s).map_err(|e| sqlx::Error::Decode(e.into()));
    rows.into_iter()
        .map(|r| {
            Ok((
                DueHook {
                    trigger_config: json(&r.5)?,
                    action_config: json(&r.6)?,
                    conditions: json(&r.7)?,
                    id: r.1,
                    user_id: r.2,
                    name: r.3,
                    action: r.4,
                    cooldown_ms: r.8,
                    max_executions: r.9,
                    execution_count: r.10,
                    last_executed_at_ms: r.11,
                    next_run_at_ms: r.12,
                },
                r.0,
            ))
        })
        .collect()
}

/// `getHook(id)` when enabled (`triggerHook` fires nothing else), with its
/// trigger type. `id` must be a uuid.
///
/// # Errors
/// The database error, or stored JSON that does not parse.
pub async fn enabled_hook(db: &PgPool, id: &str) -> Result<Option<(DueHook, String)>, sqlx::Error> {
    Ok(enabled_hooks(db, "id = $1::uuid", id).await?.pop())
}

/// `getWebhookHooksByPath(path)`: enabled webhook hooks whose
/// `triggerConfig.webhookPath` is exactly `path`.
///
/// # Errors
/// The database error, or stored JSON that does not parse.
pub async fn webhook_hooks_by_path(db: &PgPool, path: &str) -> Result<Vec<DueHook>, sqlx::Error> {
    Ok(enabled_hooks(
        db,
        "trigger = 'webhook' AND jsonb_typeof(trigger_config->'webhookPath') = 'string'
            AND trigger_config->>'webhookPath' = $1",
        path,
    )
    .await?
    .into_iter()
    .map(|(h, _)| h)
    .collect())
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
async fn notification(
    db: &PgPool,
    hook: &DueHook,
    title: &str,
    body: &str,
    metadata: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, NULL, 'schedule_failed', $2, $3, $4::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(&hook.user_id)
    .bind(title)
    .bind(body)
    .bind(metadata.to_string())
    .execute(db)
    .await?;
    Ok(())
}

async fn notify_failed(db: &PgPool, hook: &DueHook, failure: &str) -> Result<(), sqlx::Error> {
    notification(
        db,
        hook,
        &format!("Scheduled task \"{}\" failed", hook.name),
        js_slice(failure, 280),
        &json!({ "hookId": hook.id }),
    )
    .await
}

/// `ONE_SHOT_RETRY_WINDOW_MS`: 24 hours.
const ONE_SHOT_RETRY_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// `retryNotStartedHook`: a scheduled run refused before it started. A
/// one-shot (already disabled by its claim) is re-enabled with a backed-off
/// retry time for up to a day after it was due; otherwise the refusal is
/// recorded as a not-started marker, and the owner is told once per streak
/// (a recurring hook) or when a one-shot gives up.
async fn retry_not_started(
    db: &PgPool,
    hook: &DueHook,
    error: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let tc = &hook.trigger_config;
    let scheduled_at = tc.get("scheduledAt").and_then(Value::as_str);
    let one_shot = scheduled_at.is_some_and(|s| !s.is_empty()) && !truthy(tc.get("cronExpression"));
    let now_ms = now.timestamp_millis();
    let due = scheduled_at
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(now_ms, |d| d.timestamp_millis());
    let late = (now_ms - due).max(0);
    let retry_at = (one_shot && late < ONE_SHOT_RETRY_WINDOW_MS)
        .then(|| now_ms + late.clamp(60_000, 3_600_000));
    let iso = |ms: i64| {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .unwrap_or_default()
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    let last_error = match retry_at {
        Some(at) => format!("{NOT_STARTED_PREFIX}{error}. Retrying at {}.", iso(at)),
        None => format!("{NOT_STARTED_PREFIX}{error}"),
    };
    let at = "timestamptz 'epoch' + $3::bigint * interval '1 millisecond'";
    if let Some(retry) = retry_at {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE hooks SET is_enabled = true, next_run_at = timestamptz 'epoch' + $4::bigint * interval '1 millisecond',
                    last_error = $2, updated_at = {at}
              WHERE id = $1::uuid AND is_enabled = false AND next_run_at IS NULL"
        )))
        .bind(&hook.id)
        .bind(&last_error)
        .bind(now_ms)
        .bind(retry)
        .execute(db)
        .await?;
    } else {
        let first: Option<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "UPDATE hooks SET last_error = $2, updated_at = {at} WHERE id = $1::uuid AND last_error IS NULL RETURNING 1"
        )))
        .bind(&hook.id)
        .bind(&last_error)
        .bind(now_ms)
        .fetch_optional(db)
        .await?;
        if first.is_none() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE hooks SET last_error = $2, updated_at = {at} WHERE id = $1::uuid"
            )))
            .bind(&hook.id)
            .bind(&last_error)
            .bind(now_ms)
            .execute(db)
            .await?;
        }
        if one_shot || first.is_some() {
            let what = if one_shot {
                "It was retried for 24 hours after its time and will not run."
            } else {
                "This run was skipped; the schedule runs again at its next time."
            };
            notification(
                db,
                hook,
                &format!("Scheduled task \"{}\" did not start", hook.name),
                &format!("{} {what}", js_slice(error, 200)),
                &json!({ "hookId": hook.id, "notStarted": true }),
            )
            .await?;
        }
    }
    tracing::warn!(hook_id = %hook.id, name = %hook.name, error, retry_at = ?retry_at.map(iso), "Scheduled hook refused before it started");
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
/// at `now`. `env` is the process environment (the n8n fallbacks and
/// `MASTER_KEY`).
pub async fn fire_claimed(
    db: &PgPool,
    env: &Env,
    claimed: &Claimed,
    now: DateTime<Utc>,
) -> Outcome {
    let hook = &claimed.hook;
    let ctx = schedule_context(hook, now);
    let started = now_ms();
    // An error here is left to the run, which meets and reports it.
    if let Ok(Some((reason, detail))) = schedule_guard::held(db, hook, now).await {
        let logged = sanitize_context(&ctx);
        record_skip(db, hook, SCHEDULE, reason, detail, started, &logged).await;
        tracing::info!(hook_id = %hook.id, name = %hook.name, reason, "Scheduled hook held back");
        return Outcome::Skipped;
    }
    let sources = schedule_watch::sources(hook);
    if sources.is_empty() {
        let result = run_hook_halt(db, env, hook, SCHEDULE, &ctx, now).await;
        return settle(db, claimed, result, now).await;
    }
    // A hook its gates decline is not probed.
    if matches!(passes_gates(db, hook, SCHEDULE, &ctx).await, Ok(false)) {
        return settle(db, claimed, Ok(None), now).await;
    }
    let state = schedule_actions::state();
    let mut problems = Vec::new();
    let check = schedule_watch::check_commands(db, hook, &sources, &ctx, now, &mut problems).await;
    if let Check::NotNeeded(command, code) = check {
        let detail = json!({ "command": command, "exitCode": code });
        let logged = sanitize_context(&ctx);
        record_skip(db, hook, SCHEDULE, "precheck", detail, started, &logged).await;
        return Outcome::Skipped;
    }
    let before = schedule_watch::probe(db, state.as_ref(), hook, &sources, &mut problems).await;
    if schedule_guard::problems(db, hook, &problems, now).await
        && let Err(err) = notification(
            db,
            hook,
            &format!(
                "Scheduled task \"{}\" cannot check what it watches",
                hook.name
            ),
            &format!(
                "{} Until this works, it runs every time.",
                js_slice(&problems.join("; "), 280)
            ),
            &json!({ "hookId": hook.id, "watchProblem": true }),
        )
        .await
    {
        tracing::error!(%err, hook_id = %hook.id, "Could not report an unreadable watched source");
    }
    if schedule_watch::unchanged(&hook.trigger_config, before.as_deref()) {
        let result = json!({ "reason": "unchanged", "fingerprint": before });
        let (ms, logged) = (now_ms() - started, sanitize_context(&ctx));
        log_execution(
            db,
            hook,
            SCHEDULE,
            "skipped",
            Some(&result),
            None,
            ms,
            &logged,
        )
        .await;
        tracing::info!(hook_id = %hook.id, name = %hook.name, next_run = ?claimed.next_run_at, "Scheduled hook skipped: watched sources unchanged");
        return Outcome::Skipped;
    }
    let run = schedule_watch::start(db, hook).await;
    let result = run_hook_halt(db, env, hook, SCHEDULE, &ctx, now).await;
    let ended = match &result {
        Ok(Some((r, Halt::Ran))) if !r.success => Ended::Failed,
        // A turn that ended without `outcome: "success"` (a refusal, a
        // command's answer) is not a confirmed success.
        Ok(Some((r, Halt::Ran))) if r.data.as_ref().is_some_and(|d| d["outcome"] == "success") => {
            Ended::Success
        }
        Ok(_) => Ended::Unconfirmed,
        Err(_) => Ended::Failed,
    };
    // What the run left behind is the baseline.
    let after = if ended == Ended::Success {
        schedule_watch::probe(db, state.as_ref(), hook, &sources, &mut Vec::new()).await
    } else {
        None
    };
    schedule_watch::finish(db, hook, &run, ended, after.as_deref()).await;
    settle(db, claimed, result, now).await
}

/// Record on the hook what its run came to.
async fn settle(
    db: &PgPool,
    claimed: &Claimed,
    result: Result<Option<(ActionResult, Halt)>, sqlx::Error>,
    now: DateTime<Utc>,
) -> Outcome {
    let hook = &claimed.hook;
    let failure = match result {
        Ok(None) => {
            tracing::info!(hook_id = %hook.id, name = %hook.name, "Scheduled hook not run (cooldown, max executions, conditions or owner)");
            clear_last_error(db, &hook.id).await;
            return Outcome::NotRun;
        }
        Ok(Some((r, Halt::NotStarted))) => {
            // Refused before any work (agent cap): recorded and retried, not
            // a failure of the schedule itself.
            let error = r
                .error
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "Refused before it started".into());
            if let Err(err) = retry_not_started(db, hook, &error, Utc::now()).await {
                tracing::error!(%err, hook_id = %hook.id, "Could not record the refused scheduled hook");
            }
            return Outcome::NotRun;
        }
        Ok(Some((_, Halt::DroppedByStop))) => {
            // A user's /stop dropped it from the session queue: nothing ran.
            clear_last_error(db, &hook.id).await;
            return Outcome::NotRun;
        }
        Ok(Some((r, _))) if r.success => None,
        Ok(Some((r, _))) => Some(
            r.error
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "The action did not succeed".into()),
        ),
        Err(err) => Some(err.to_string()),
    };
    let Some(failure) = failure else {
        clear_last_error(db, &hook.id).await;
        schedule_guard::ended(db, hook, false, now).await;
        tracing::info!(hook_id = %hook.id, name = %hook.name, next_run = ?claimed.next_run_at, "Scheduled hook completed");
        return Outcome::Success;
    };
    tracing::error!(error = %failure, hook_id = %hook.id, "Scheduled hook execution failed");
    if let Err(err) = record_failure(db, hook, &failure).await {
        tracing::error!(%err, hook_id = %hook.id, "Could not record or report the failed scheduled hook");
    }
    schedule_guard::ended(db, hook, true, now).await;
    Outcome::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Value {
        json!({"schedule": {"cronExpression": "* * * * *", "scheduledTime": "2026-11-26T10:00:00.000Z", "hookName": "h", "n": 5}})
    }

    #[test]
    fn neighbouring_ids_are_not_the_same() {
        const ID: i64 = 9_007_199_254_740_993;
        let ctx = json!({"schedule": {"id": ID, "u": u64::MAX}});
        for (operator, value, passes) in [
            ("equals", json!(ID), true),
            ("equals", json!(ID - 1), false),
            ("equals", json!(ID + 1), false),
            ("in", json!([ID - 1, ID + 1]), false),
            ("in", json!([ID - 1, ID]), true),
            ("gt", json!(ID - 1), true),
            ("lt", json!(ID + 1), true),
            ("gt", json!(ID), false),
            ("gt", json!(1.5), true),
        ] {
            let c = cond("schedule.id", operator, Some(value.clone()));
            assert_eq!(conditions_pass(&c, &ctx), passes, "{operator} {value}");
        }
        assert!(conditions_pass(
            &cond("schedule.u", "gt", Some(json!(u64::MAX - 1))),
            &ctx
        ));
        assert_eq!(
            interpolate("{{schedule.id}} {{schedule.u}}", &ctx, Utc::now()),
            "9007199254740993 18446744073709551615"
        );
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
        assert!(safe_regexp(&"a".repeat(201), false).is_none());
        assert!(safe_regexp(&"a".repeat(200), false).is_some());
        assert!(safe_regexp("x.*.*.*y", false).is_none());
        assert!(safe_regexp("(a+)+", false).is_none());
        assert!(safe_regexp("(a+)(a+)+", false).is_none());
        assert!(safe_regexp("(a+)b+", false).is_some());
        assert!(safe_regexp("(ab)+", false).is_some());
        assert!(safe_regexp("(", false).is_none());
    }

    #[test]
    fn every_action_node_knows_runs_natively() {
        for a in ACTIONS {
            assert!(is_native(a, &json!({})), "{a}");
            assert!(is_native(a, &json!({"module": "mail"})), "{a}");
            assert!(is_native(a, &Value::Null), "{a}");
            assert!(is_native_heartbeat(a, &json!({})), "{a}");
        }
        for a in ["execute_skill", "", "Notify"] {
            assert!(!is_native(a, &json!({})), "{a}");
        }
    }

    #[tokio::test]
    async fn config_errors_carry_node_messages() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/x")
            .unwrap();
        let env = Env::new();
        let now = Utc::now();
        let run = |action: &'static str, config: Value| {
            let (db, env) = (db.clone(), env.clone());
            async move {
                execute_action(&db, &env, action, &config, &json!({}), now)
                    .await
                    .error
            }
        };
        assert_eq!(
            run("webhook", json!({"webhookUrl": ""})).await.as_deref(),
            Some("Webhook URL not configured")
        );
        assert_eq!(
            run("execute_tool", json!({"toolId": "notes"}))
                .await
                .as_deref(),
            Some("Tool ID and action required")
        );
        assert_eq!(
            run("notify", json!({"notifyMessage": 5})).await.as_deref(),
            Some("template.replace is not a function")
        );
        assert_eq!(
            run("notify", json!({})).await.as_deref(),
            Some("Notify hook has no owner")
        );
        assert_eq!(
            run("execute_skill", json!({})).await.as_deref(),
            Some("Unknown action type: execute_skill")
        );
    }

    #[test]
    fn templates_render_like_string_of_the_value() {
        let now = DateTime::parse_from_rfc3339("2026-11-26T09:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let c = json!({"schedule": {"cronExpression": "30 9 * * *", "scheduledTime": "x", "hookName": "h", "n": 1.5, "a": [1, null, "b"], "z": null}});
        for (t, want) in [
            ("{{schedule.hookName}}", "h"),
            ("{{ schedule.n }}!", "1.5!"),
            (
                "{{schedule.a}} {{schedule.a.length}} {{schedule.a.2}}",
                "1,,b 3 b",
            ),
            ("{{schedule.z}} {{schedule.z.x}}", "null {{schedule.z.x}}"),
            (
                "{{schedule}} {{schedule.__proto__}}",
                "[object Object] [object Object]",
            ),
            (
                "{{schedule.toString}}",
                "function toString() { [native code] }",
            ),
            (
                "{{schedule.scheduledTime}}",
                "Thu Nov 26 2026 09:30:00 GMT+0000 (Coordinated Universal Time)",
            ),
            (
                "{{schedule.scheduledTime.x}} {{}} {{a}b}}",
                "{{schedule.scheduledTime.x}} {{}} {{a}b}}",
            ),
            ("{{{schedule.hookName}}}", "{{{schedule.hookName}}}"),
        ] {
            assert_eq!(interpolate(t, &c, now), want, "{t}");
        }
    }

    #[test]
    fn json_errors_use_v8_wording() {
        let msg = |t: &str| {
            let err = serde_json::from_str::<Value>(t).unwrap_err();
            json_parse_error(t, &err)
        };
        // Expected strings printed by `JSON.parse` in Node 24.
        assert_eq!(msg(""), "Unexpected end of JSON input");
        assert_eq!(msg(" \n"), "Unexpected end of JSON input");
        assert_eq!(
            msg("Not Found"),
            "Unexpected token 'N', \"Not Found\" is not valid JSON"
        );
        assert_eq!(
            msg("<html><body>Internal Server Error</body></html>"),
            "Unexpected token '<', \"<html><bod\"... is not valid JSON"
        );
        assert_eq!(
            msg("                         Xabc"),
            "Unexpected token 'X', ...\"          Xabc\" is not valid JSON"
        );
        assert_eq!(
            msg("              X0123456789abcdef"),
            "Unexpected token 'X', ...\"          X012345678\"... is not valid JSON"
        );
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
