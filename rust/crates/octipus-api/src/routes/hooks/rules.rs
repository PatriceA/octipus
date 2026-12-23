//! The checks a hook write goes through before it is stored:
//! `sanitizeTriggerConfig` / `roleHeartbeatHookError` (src/core/heartbeat.ts),
//! `checkScheduleWatch` / `watchEditError` (src/hooks/schedule-watch.ts) and
//! `hookConfigTargets` / `invalidHookTargets` / `notifyTargetsError`
//! (src/hooks/actions.ts over src/channels/ownership.ts).

use std::collections::HashSet;
use std::sync::LazyLock;

use octipus_models::js;
use regex::Regex;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::pipeline::{Failure, Native};
use crate::routes::channels::delivery;
use crate::routes::{modules, roles, tool_registry};

/// `String(v)` for a JSON value.
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                x => js_string(x),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `sanitizeTriggerConfig(input)`: a copy without the server-held keys.
pub(crate) fn sanitize_trigger_config(input: Option<&Value>) -> Map<String, Value> {
    let mut clean = match input {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    for key in super::super::SERVER_KEYS {
        clean.remove(key);
    }
    clean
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

/// `roleHeartbeatHookError(userId, trigger, triggerConfig, selfId)`.
pub(crate) async fn role_heartbeat_error(
    db: &PgPool,
    user: &str,
    trigger: &str,
    config: &Map<String, Value>,
    self_id: Option<&str>,
) -> Result<Option<String>, Failure> {
    if trigger != "heartbeat" {
        return Ok(None);
    }
    let role = match config.get("role") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(r)) if role_name(r) => r,
        Some(other) => return Ok(Some(format!("Invalid role \"{}\"", js_string(other)))),
    };
    let known = roles::registry(db)
        .await?
        .iter()
        .any(|e| e.loaded() && e.role == *role);
    if !known {
        return Ok(Some(format!("Unknown role \"{role}\"")));
    }
    let clash: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE trigger = 'heartbeat' AND user_id = $1::uuid
             AND trigger_config->>'role' = $2 AND ($3::uuid IS NULL OR id <> $3::uuid))",
    )
    .bind(user)
    .bind(role)
    .bind(self_id)
    .fetch_one(db)
    .await?;
    Ok(clash.then(|| format!("A heartbeat hook for the {role} role already exists")))
}

// ── watch ────────────────────────────────────────────────────────────────

/// `WATCH_MAX_SOURCES` (src/shared/schedule-watch.ts).
const WATCH_MAX_SOURCES: usize = 5;
const KINDS: &str = "'url' | 'file' | 'command' | 'tasks' | 'inbox' | 'github_prs'";

fn zod_type(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// One `watchSourceSchema` entry: the normalized source, or the first zod
/// issue as `(path below the entry, message)`. Messages recorded once from
/// zod 4 with the real schema.
fn watch_source(v: &Value) -> Result<Value, (Option<&'static str>, String)> {
    let Value::Object(m) = v else {
        return Err((
            None,
            format!(
                "Invalid input: expected object, received {}",
                zod_type(Some(v))
            ),
        ));
    };
    let kind = m.get("kind").and_then(Value::as_str);
    let (allowed, field): (&[&str], Option<&'static str>) = match kind {
        Some("url") => (&["kind", "url"], Some("url")),
        Some("file") => (&["kind", "path"], Some("path")),
        Some("command") => (&["kind", "command"], Some("command")),
        Some("tasks" | "inbox" | "github_prs") => (&["kind"], None),
        _ => {
            return Err((
                Some("kind"),
                format!("Invalid discriminator value. Expected {KINDS}"),
            ));
        }
    };
    let mut out = Map::new();
    out.insert("kind".into(), m["kind"].clone());
    if let Some(f) = field {
        let s = match m.get(f) {
            Some(Value::String(s)) => js::trim(s),
            other => {
                return Err((
                    Some(f),
                    format!(
                        "Invalid input: expected string, received {}",
                        zod_type(other)
                    ),
                ));
            }
        };
        let len = js::utf16_len(s);
        let issue = if f == "url" {
            if len > 2000 {
                Some("Too big: expected string to have <=2000 characters")
            } else if url::Url::parse(s).is_err() {
                Some("Invalid URL")
            } else if !HTTP.is_match(s) {
                Some("A watched URL must be http(s)")
            } else {
                None
            }
        } else if len < 1 {
            Some("Too small: expected string to have >=1 characters")
        } else if len > 500 {
            Some("Too big: expected string to have <=500 characters")
        } else if s.contains('\0') {
            Some(if f == "path" {
                "The path contains a null byte"
            } else {
                "The command contains a null byte"
            })
        } else {
            None
        };
        if let Some(message) = issue {
            return Err((Some(f), message.into()));
        }
        out.insert(f.into(), s.into());
    }
    let extra: Vec<String> = m
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .map(|k| format!("\"{k}\""))
        .collect();
    match extra.len() {
        0 => Ok(Value::Object(out)),
        1 => Err((None, format!("Unrecognized key: {}", extra[0]))),
        _ => Err((None, format!("Unrecognized keys: {}", extra.join(", ")))),
    }
}

/// `watchListSchema.safeParse(raw)`: the list, or the first issue's text.
fn watch_list(raw: &Value) -> Result<Vec<Value>, String> {
    let Value::Array(items) = raw else {
        return Err(format!(
            "Invalid input: expected array, received {}",
            zod_type(Some(raw))
        ));
    };
    if items.len() > WATCH_MAX_SOURCES {
        return Err(format!(
            "A schedule watches at most {WATCH_MAX_SOURCES} sources"
        ));
    }
    items
        .iter()
        .enumerate()
        .map(|(i, v)| {
            watch_source(v).map_err(|(field, message)| match field {
                Some(f) => format!("{i}.{f}: {message}"),
                None => format!("{i}: {message}"),
            })
        })
        .collect()
}

/// The hook a `watch` check reads.
pub(crate) struct WatchHook<'a> {
    pub trigger: &'a str,
    pub trigger_config: &'a Value,
    pub action: &'a str,
    pub action_config: &'a Value,
}

/// `checkScheduleWatch(hook)`: the normalized list (`None` when there is
/// none), or why it is refused.
pub(crate) fn check_schedule_watch(h: &WatchHook<'_>) -> Result<Option<Vec<Value>>, String> {
    let raw = match h.trigger_config.get("watch") {
        None | Some(Value::Null) => return Ok(None),
        Some(raw) => raw,
    };
    let list = watch_list(raw).map_err(|issue| {
        // `issue.path.join('.')`, with no prefix at the top level.
        format!("Invalid watch: {issue}")
    })?;
    if list.is_empty() {
        return Ok(None);
    }
    let tc = h.trigger_config;
    let cron_ok = tc
        .get("cronExpression")
        .and_then(Value::as_str)
        .is_some_and(|c| !js::trim(c).is_empty());
    if h.trigger != "schedule"
        || !cron_ok
        || js::truthy(tc.get("scheduledAt").unwrap_or(&Value::Null))
    {
        return Err(
            "watch is only for recurring (cron) schedules: remove `watch` from triggerConfig"
                .into(),
        );
    }
    if h.action != "spawn_agent" || h.action_config.get("orchestrated") != Some(&Value::Bool(true))
    {
        return Err("watch is only for scheduled agent runs routed through the root agent (spawn_agent with orchestrated: true): remove `watch` from triggerConfig, or keep orchestrated on".into());
    }
    if number(h.action_config.get("awayDigestHours")) > 0.0 {
        return Err("A digest (awayDigestHours) runs every time and cannot watch sources: remove `watch` from triggerConfig".into());
    }
    Ok(Some(list))
}

/// `triggerConfig.maxRunsPerDay`: a whole number from 1, or absent.
pub(crate) fn run_limit_error(trigger_config: &Value) -> Option<String> {
    match &trigger_config["maxRunsPerDay"] {
        Value::Null => None,
        v if v.as_i64().is_some_and(|n| n > 0) => None,
        _ => Some("maxRunsPerDay must be a whole number of at least 1, or left out".into()),
    }
}

/// `Number(v)` (`NaN` compares false).
fn number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Object(_)) => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        Some(Value::Array(a)) => match a.as_slice() {
            [] => 0.0,
            [one] if !one.is_array() && !one.is_object() => {
                number(Some(&Value::String(js_string(one))))
            }
            _ => f64::NAN,
        },
    }
}

/// `watchEditError(before, after, triggerConfigChanged)`.
pub(crate) fn watch_edit_error(
    before: &WatchHook<'_>,
    after: &WatchHook<'_>,
    trigger_config_changed: bool,
) -> Option<String> {
    let err = check_schedule_watch(after).err()?;
    (trigger_config_changed || check_schedule_watch(before).is_ok()).then_some(err)
}

// ── notify targets ───────────────────────────────────────────────────────

const IN_APP: [&str; 2] = ["webchat", "api"];
const NOT_ALLOWED: &str = "not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations";

/// A `channelType:channelId` pair.
type Target = (String, String);

fn target_key(t: &Target) -> String {
    format!("{}:{}", t.0, t.1)
}

/// `parseChannelTarget(spec)`.
fn parse_channel_target(spec: &str) -> Option<Target> {
    let idx = spec.find(':').filter(|i| *i > 0)?;
    let kind = js::trim(&spec[..idx]);
    let id = js::trim(&spec[idx + 1..]);
    (!kind.is_empty() && !id.is_empty()).then(|| (kind.to_owned(), id.to_owned()))
}

/// `explicitNotifyTargets(config)`.
fn explicit_notify_targets(c: &Value) -> Vec<Target> {
    let mut out: Vec<Target> = c
        .get("notifyChannels")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| parse_channel_target(&js_string(s)))
                .collect()
        })
        .unwrap_or_default();
    let (kind, id) = (c.get("channelType"), c.get("channelId"));
    if kind.is_some_and(js::truthy) && id.is_some_and(js::truthy) {
        out.push((js_string(&c["channelType"]), js_string(&c["channelId"])));
    }
    out
}

/// `TEMPLATE_RE`: `/\{\{[^}]+\}\}/`.
static TEMPLATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{[^}]+\}\}").unwrap_or_else(|e| panic!("{e}")));
/// `/^https?:\/\//i`.
static HTTP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap_or_else(|e| panic!("{e}")));

fn templated(s: &str) -> bool {
    TEMPLATE.is_match(s)
}

/// `messagingToolTargets(config)`: literal targets and the `send_to_user` id.
fn messaging_tool_targets(c: &Value) -> (Vec<Target>, Option<String>) {
    if c.get("toolId").and_then(Value::as_str) != Some("messaging") {
        return (vec![], None);
    }
    let params = c.get("toolParams").filter(|p| p.is_object());
    let param = |k: &str| params.and_then(|p| p.get(k)).and_then(Value::as_str);
    match c.get("toolAction").and_then(Value::as_str) {
        Some("send_message") => match (param("channel"), param("target")) {
            (Some(ch), Some(t)) if !templated(ch) && !templated(t) => {
                (vec![(ch.to_owned(), t.to_owned())], None)
            }
            _ => (vec![], None),
        },
        Some("send_to_user") => (
            vec![],
            param("user_id")
                .filter(|u| !templated(u))
                .map(str::to_owned),
        ),
        _ => (vec![], None),
    }
}

/// `hookConfigTargets(config)`.
pub(crate) fn hook_config_targets(c: &Value) -> Vec<Target> {
    let mut out = explicit_notify_targets(c);
    out.extend(messaging_tool_targets(c).0);
    out
}

/// `resolveTarget(loadNotifyScope(user), type, id)`: the error when the
/// chat is not the user's to send to.
async fn target_error(db: &PgPool, user: &str, t: &Target) -> Result<Option<String>, Failure> {
    let key = target_key(t);
    if IN_APP.contains(&t.0.as_str()) {
        return Ok((t.1 != user).then(|| format!("{key} is {NOT_ALLOWED}")));
    }
    Ok(delivery::allowed(db, user, &t.0, &t.1)
        .await?
        .err()
        .map(|(_, m)| m))
}

/// `invalidHookTargets(userId, config, { only })` as `(target, error)`;
/// `skip` holds the keys of targets not to check.
pub(crate) async fn invalid_hook_targets(
    db: &PgPool,
    user: &str,
    c: &Value,
    skip: Option<&HashSet<String>>,
) -> Result<Vec<(String, String)>, Failure> {
    let mut out = Vec::new();
    if let Some(to) = messaging_tool_targets(c).1.filter(|u| u != user) {
        out.push((
            format!("user:{to}"),
            "A send_to_user hook can only message you; set user_id to your own id or use a notify hook".into(),
        ));
    }
    for t in hook_config_targets(c) {
        if skip.is_some_and(|s| s.contains(&target_key(&t))) {
            continue;
        }
        if let Some(e) = target_error(db, user, &t).await? {
            out.push((target_key(&t), e));
        }
    }
    Ok(out)
}

/// `toolOffMessage(toolId)`.
async fn tool_off_message(native: &Native, tool: &str) -> Option<String> {
    let owner = modules::modules()
        .iter()
        .find(|m| m.tools.iter().any(|t| t == tool))?;
    if tool_registry::enabled_modules(native)
        .await
        .contains(owner.id.as_str())
    {
        return None;
    }
    Some(format!(
        "The {} module is switched off on this install, so its tools are not available. Do not retry; an admin turns it on in Settings → Modules.",
        owner.title
    ))
}

/// `notifyTargetsError(userId, config, previousConfig)`.
pub(crate) async fn notify_targets_error(
    native: &Native,
    user: &str,
    c: &Value,
    previous: Option<&Value>,
) -> Result<Option<String>, Failure> {
    let tool = |v: &Value| v.get("toolId").cloned();
    if let Some(Value::String(id)) = tool(c)
        && previous.and_then(tool) != Some(Value::String(id.clone()))
        && let Some(off) = tool_off_message(native, &id).await
    {
        return Ok(Some(off));
    }
    let before: Option<HashSet<String>> =
        previous.map(|p| hook_config_targets(p).iter().map(target_key).collect());
    let prev_to_user = previous.and_then(|p| messaging_tool_targets(p).1);
    let invalid: Vec<String> = invalid_hook_targets(&native.db, user, c, before.as_ref())
        .await?
        .into_iter()
        .filter(|(t, _)| {
            !(previous.is_some()
                && Some(t.as_str())
                    == prev_to_user
                        .as_ref()
                        .map(|u| format!("user:{u}"))
                        .as_deref())
        })
        .map(|(_, e)| e)
        .collect();
    Ok((!invalid.is_empty()).then(|| invalid.join("; ")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[allow(clippy::needless_pass_by_value)] // test helper over json! literals
    fn watch(tc: Value, action: &str, ac: Value) -> Result<Option<Vec<Value>>, String> {
        check_schedule_watch(&WatchHook {
            trigger: "schedule",
            trigger_config: &tc,
            action,
            action_config: &ac,
        })
    }

    #[test]
    fn a_command_source_and_a_run_limit_are_checked() {
        let commands = |list: Value| watch_list(&list);
        assert_eq!(
            commands(json!([{ "kind": "command", "command": " test -s a.csv " }])).unwrap(),
            vec![json!({ "kind": "command", "command": "test -s a.csv" })]
        );
        assert!(commands(json!([{ "kind": "command", "command": " " }])).is_err());
        assert!(run_limit_error(&json!({ "maxRunsPerDay": 3 })).is_none());
        for limit in [json!(0), json!(1.5), json!("3")] {
            assert!(run_limit_error(&json!({ "maxRunsPerDay": limit })).is_some());
        }
    }

    #[test]
    fn watch_issues_match_zod() {
        let ok_ac = json!({ "orchestrated": true });
        let w = |list: Value| {
            watch(
                json!({ "cronExpression": "0 9 * * *", "watch": list }),
                "spawn_agent",
                ok_ac.clone(),
            )
        };
        // Expected texts: zod 4 over the real `watchListSchema`.
        for (list, want) in [
            (
                json!("x"),
                "Invalid watch: Invalid input: expected array, received string",
            ),
            (
                json!([1, 1, 1, 1, 1, 1]),
                "Invalid watch: A schedule watches at most 5 sources",
            ),
            (
                json!([null]),
                "Invalid watch: 0: Invalid input: expected object, received null",
            ),
            (
                json!([{}]),
                "Invalid watch: 0.kind: Invalid discriminator value. Expected 'url' | 'file' | 'command' | 'tasks' | 'inbox' | 'github_prs'",
            ),
            (
                json!([{ "kind": "tasks", "a": 1, "b": 2 }]),
                "Invalid watch: 0: Unrecognized keys: \"a\", \"b\"",
            ),
            (
                json!([{ "kind": "url" }]),
                "Invalid watch: 0.url: Invalid input: expected string, received undefined",
            ),
            (
                json!([{ "kind": "url", "url": "nope" }]),
                "Invalid watch: 0.url: Invalid URL",
            ),
            (
                json!([{ "kind": "url", "url": "http://" }]),
                "Invalid watch: 0.url: Invalid URL",
            ),
            (
                json!([{ "kind": "url", "url": "ftp://x.y" }]),
                "Invalid watch: 0.url: A watched URL must be http(s)",
            ),
            (
                json!([{ "kind": "url", "url": "http:/x" }]),
                "Invalid watch: 0.url: A watched URL must be http(s)",
            ),
            (
                json!([{ "kind": "file", "path": "  " }]),
                "Invalid watch: 0.path: Too small: expected string to have >=1 characters",
            ),
            (
                json!([{ "kind": "file", "path": "a\u{0}b" }]),
                "Invalid watch: 0.path: The path contains a null byte",
            ),
        ] {
            assert_eq!(w(list.clone()).unwrap_err(), want, "{list}");
        }
        assert_eq!(
            w(json!([{ "kind": "url", "url": "  HTTP://A.B  " }, { "kind": "file", "path": " a " }])).unwrap(),
            Some(vec![json!({ "kind": "url", "url": "HTTP://A.B" }), json!({ "kind": "file", "path": "a" })])
        );
        assert_eq!(w(json!([])).unwrap(), None);
        assert!(
            watch(
                json!({ "cronExpression": " ", "watch": [{ "kind": "tasks" }] }),
                "spawn_agent",
                ok_ac.clone()
            )
            .unwrap_err()
            .starts_with("watch is only for recurring")
        );
        assert!(
            watch(
                json!({ "cronExpression": "* * * * *", "watch": [{ "kind": "tasks" }] }),
                "notify",
                ok_ac
            )
            .unwrap_err()
            .starts_with("watch is only for scheduled agent runs")
        );
        assert!(
            watch(
                json!({ "cronExpression": "* * * * *", "watch": [{ "kind": "tasks" }] }),
                "spawn_agent",
                json!({ "orchestrated": true, "awayDigestHours": "24" })
            )
            .unwrap_err()
            .starts_with("A digest")
        );
    }

    #[test]
    fn targets_follow_node() {
        let c = json!({ "notifyChannels": ["telegram:1", "bad", ":x", 5, "slack: C1 "], "channelType": "teams", "channelId": 7 });
        assert_eq!(
            hook_config_targets(&c),
            vec![
                ("telegram".into(), "1".into()),
                ("slack".into(), "C1".into()),
                ("teams".into(), "7".into())
            ]
        );
        let m = json!({ "toolId": "messaging", "toolAction": "send_message", "toolParams": { "channel": "slack", "target": "{{x}}" } });
        assert!(hook_config_targets(&m).is_empty());
        let u = json!({ "toolId": "messaging", "toolAction": "send_to_user", "toolParams": { "user_id": "u2" } });
        assert_eq!(messaging_tool_targets(&u).1.as_deref(), Some("u2"));
        assert_eq!(
            sanitize_trigger_config(Some(
                &json!({ "a": 1, "watchState": {}, "heartbeatSeen": 1 })
            )),
            json!({ "a": 1 }).as_object().cloned().unwrap()
        );
        assert!(sanitize_trigger_config(Some(&json!([1]))).is_empty());
    }
}
