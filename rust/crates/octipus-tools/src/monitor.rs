//! The `monitor` tool group (`src/tools/monitor/index.ts` over
//! `MonitorService.create`/`control` in `src/core/monitors/service.ts` and
//! `MonitorRepository` in `src/db/repositories/monitor-repository.ts`): the
//! agent arms, lists, pauses, resumes and cancels session continuation
//! monitors.
//!
//! `create` parses its input as `createMonitorSchema` (`src/core/monitors/types.ts`)
//! does, with zod 4's issues as the thrown `ZodError` message, then checks
//! the session (`canActInSession(…, 'personal_tool')`), the 20-active cap,
//! the probe (`readProbe`) against the role's tool scope, and a time source's
//! wake time.
//!
//! What stays Node-owned (consistency audit, plan item 20a34fbe): checking,
//! delivering and event matching (`tickMonitors`, `startMonitors`). Node's
//! in-process `eventTypes` set, which `create` extends for an event source,
//! is refilled from `eventSources()` only on Node's next tick with work, and
//! Node's `hasWork` idle verdict is trusted for up to 30 s. Until then Node's
//! gateway subscriber drops events of a type it has not learnt: an event
//! monitor created here misses, for good, every matching event published in
//! that window (up to about 35 s; none if Node already knows the type), and
//! a one-shot event lost there leaves the monitor waiting for its fallback
//! or deadline. A monitor written here is first checked within the same
//! window. Test: `rust_created_event_monitor_misses_events_until_nodes_refill`.
//!
//! Role tool scope is read from the `roles` table (the rows Node's
//! `loadRolesFromDb` overlays onto its built-in roles at boot). A plugin's
//! role has no row and is refused here as unregistered.
//!
//! Deliberate fixes over Node (docs/plans/octipus-known-issues.md, #10): a
//! session or monitor id that is not a uuid answers `Session not found` /
//! `Monitor not found`, `list` without a session answers `[]`, and a
//! database failure answers `Monitor query failed.`; Node throws Drizzle's
//! `Failed query: …` with the SQL and its parameters.

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, TimeDelta, Utc};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::permissions::{Level, Permission};
use crate::profiles::is_uuid;
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};

const ID: &str = "monitor";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List session monitors",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Manage session continuation monitors",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// `MonitorTool.description`, which `create`'s description starts with.
macro_rules! summary {
    () => {
        "Persist a condition that wakes this session to continue later. Use for background jobs, browser pipelines, events, state changes, and deadlines. End the turn after arming; do not sleep or poll in the agent loop."
    };
}

const CREATE: &str = concat!(
    summary!(),
    " source.kind=browser requires tabId, exact url, selector, condition {path:\"text\",operator:\"in\",value:[\"Succeeded\",\"Failed\",\"Cancelled\"]}. Tool probes require a declared read-only action and a field condition. Event types are gateway event names (e.g. agent.completed); filter by payload identity, optionally add a tool fallback. changed establishes a baseline on the first successful check. Always save a precise continuation and timeout."
);

const OPERATORS: [&str; 4] = ["equals", "in", "contains", "changed"];
const KINDS: [&str; 4] = ["tool", "browser", "time", "event"];
const ACTIVE: &str = "('armed', 'paused', 'ready', 'delivering')";
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// zod 4's ISO datetime pattern (`z.string().datetime()`: `Z` only).
const DATETIME: &str = r"^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))T(?:(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z))$";

/// Compiled with JS semantics: `\d` is ASCII-only there, Unicode in Rust.
static DATETIME_RE: LazyLock<Option<fancy_regex::Regex>> =
    LazyLock::new(|| fancy_regex::Regex::new(&DATETIME.replace(r"\d", "[0-9]")).ok());

/// A monitor row as Drizzle hands it back (timestamps as `Date` JSON).
pub const ROW: &str = r#"json_build_object(
    'id', id, 'userId', user_id, 'sessionId', session_id, 'generation', generation,
    'role', role, 'name', name, 'continuation', continuation, 'source', source,
    'status', status, 'intervalSeconds', interval_seconds,
    'deadline', to_char(deadline AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'nextCheckAt', to_char(next_check_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'lastCheckedAt', to_char(last_checked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'previous', previous, 'observation', observation, 'lastError', last_error,
    'leaseToken', lease_token,
    'leaseUntil', to_char(lease_until AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'createdAt', to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// The `monitor` group on a database pool. `probes` are the tool groups a
/// tool or browser source may name (Node's tool registry). Handlers run on
/// the blocking pool and block on the runtime there.
pub struct Monitor {
    db: PgPool,
    probes: Vec<Arc<dyn ToolGroup>>,
    handlers: Vec<Handler>,
}

impl Monitor {
    #[must_use]
    pub fn new(db: PgPool, probes: Vec<Arc<dyn ToolGroup>>) -> Self {
        Self {
            db,
            probes,
            handlers: handlers(),
        }
    }
}

fn handlers() -> Vec<Handler> {
    let control = |name, description| Handler {
        name,
        description,
        parameters: parameter_schema(&[("id", "string", "Monitor ID", true, None)]),
        permission_action: "write",
    };
    vec![
        Handler {
            name: "create",
            description: CREATE,
            parameters: create_schema(),
            permission_action: "write",
        },
        Handler {
            name: "list",
            description: "List this session’s monitors, status, last check, next check, deadline and errors.",
            parameters: parameter_schema(&[]),
            permission_action: "read",
        },
        control(
            "pause",
            "pause a monitor in this session. Cancellation cannot undo a continuation that already started. Pausing does not extend its deadline.",
        ),
        control(
            "resume",
            "resume a monitor in this session. Cancellation cannot undo a continuation that already started. Pausing does not extend its deadline.",
        ),
        control(
            "cancel",
            "cancel a monitor in this session. Cancellation cannot undo a continuation that already started. Pausing does not extend its deadline.",
        ),
    ]
}

/// `z.toJSONSchema(createMonitorSchema, { io: 'input' })`.
fn create_schema() -> Value {
    let condition = json!({
        "type": "object",
        "properties": {
            "path": { "default": "", "type": "string", "maxLength": 200 },
            "operator": { "type": "string", "enum": OPERATORS },
            "value": {},
        },
        "required": ["operator"],
        "additionalProperties": false,
    });
    let tool = json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "const": "tool" },
            "name": { "type": "string", "minLength": 1 },
            "args": { "default": {}, "type": "object", "propertyNames": { "type": "string" }, "additionalProperties": {} },
            "condition": condition,
        },
        "required": ["kind", "name", "condition"],
        "additionalProperties": false,
    });
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "name": { "type": "string", "minLength": 1, "maxLength": 200 },
            "continuation": { "type": "string", "minLength": 1, "maxLength": 8000 },
            "source": { "oneOf": [
                tool,
                {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "const": "browser" },
                        "tabId": { "type": "integer", "minimum": 0, "maximum": 9_007_199_254_740_991_u64 },
                        "url": { "type": "string", "format": "uri" },
                        "selector": { "type": "string", "minLength": 1, "maxLength": 500 },
                        "condition": condition,
                    },
                    "required": ["kind", "tabId", "url", "selector", "condition"],
                    "additionalProperties": false,
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "const": "time" },
                        "at": { "type": "string", "format": "date-time", "pattern": DATETIME },
                    },
                    "required": ["kind", "at"],
                    "additionalProperties": false,
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "const": "event" },
                        "type": { "type": "string", "minLength": 1, "maxLength": 100 },
                        "condition": condition,
                        "fallback": tool,
                    },
                    "required": ["kind", "type", "condition"],
                    "additionalProperties": false,
                },
            ] },
            "intervalSeconds": { "default": 30, "type": "integer", "minimum": 10, "maximum": 3600 },
            "timeoutSeconds": { "default": 1800, "type": "integer", "minimum": 30, "maximum": 604_800 },
        },
        "required": ["name", "continuation", "source"],
        "additionalProperties": false,
    })
}

// ------------------------------------------------------------ zod port

/// zod's name for a value's type in `received …`.
fn js_type(v: Option<&Value>) -> &'static str {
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

type Path = Vec<&'static str>;

fn at(path: &[&'static str], key: &'static str) -> Path {
    let mut p = path.to_vec();
    p.push(key);
    p
}

/// `createMonitorSchema.parse`: issues in zod's order and shape. An issue
/// that ends a value's checks (a wrong type, union or option) also skips the
/// `superRefine`; sizes, formats and unknown keys do not.
#[derive(Default)]
struct Zod {
    issues: Vec<Value>,
    aborted: bool,
}

impl Zod {
    fn invalid_type(&mut self, expected: &str, path: &[&str], got: Option<&Value>) {
        self.aborted = true;
        self.issues.push(json!({
            "expected": expected, "code": "invalid_type", "path": path,
            "message": format!("Invalid input: expected {expected}, received {}", js_type(got)),
        }));
    }

    fn string(
        &mut self,
        v: Option<&Value>,
        path: &[&str],
        trim: bool,
        min: Option<usize>,
        max: Option<usize>,
    ) -> Option<String> {
        let Some(Value::String(s)) = v else {
            self.invalid_type("string", path, v);
            return None;
        };
        let s = if trim { js::trim(s) } else { s.as_str() };
        // zod counts code points.
        let n = s.chars().count();
        if let Some(min) = min.filter(|m| n < *m) {
            self.issues.push(json!({
                "origin": "string", "code": "too_small", "minimum": min, "inclusive": true, "path": path,
                "message": format!("Too small: expected string to have >={min} characters"),
            }));
        }
        if let Some(max) = max.filter(|m| n > *m) {
            self.issues.push(json!({
                "origin": "string", "code": "too_big", "maximum": max, "inclusive": true, "path": path,
                "message": format!("Too big: expected string to have <={max} characters"),
            }));
        }
        Some(s.to_owned())
    }

    /// `z.number().int().min(min).max(max)`, with `default` when absent.
    fn int(
        &mut self,
        v: Option<&Value>,
        path: &[&str],
        min: i64,
        max: Option<i64>,
        default: Option<i64>,
    ) -> Option<Value> {
        let Some(v) = v else {
            if default.is_none() {
                self.invalid_type("number", path, None);
            }
            return default.map(Value::from);
        };
        let Some(f) = v.as_f64() else {
            self.invalid_type("number", path, Some(v));
            return None;
        };
        if f.fract() != 0.0 {
            self.aborted = true;
            self.issues.push(json!({
                "expected": "int", "format": "safeint", "code": "invalid_type", "path": path,
                "message": "Invalid input: expected int, received number",
            }));
            return None;
        }
        let note = "Integers must be within the safe integer range.";
        if f > MAX_SAFE {
            self.issues.push(json!({
                "code": "too_big", "maximum": 9_007_199_254_740_991_i64, "note": note, "origin": "int",
                "inclusive": true, "path": path,
                "message": "Too big: expected int to be <=9007199254740991",
            }));
        } else if f < -MAX_SAFE {
            self.issues.push(json!({
                "code": "too_small", "minimum": -9_007_199_254_740_991_i64, "note": note, "origin": "int",
                "inclusive": true, "path": path,
                "message": "Too small: expected int to be >=-9007199254740991",
            }));
        }
        #[allow(clippy::cast_precision_loss)] // small bounds
        if f < min as f64 {
            self.issues.push(json!({
                "origin": "number", "code": "too_small", "minimum": min, "inclusive": true, "path": path,
                "message": format!("Too small: expected number to be >={min}"),
            }));
        }
        #[allow(clippy::cast_precision_loss)]
        if let Some(max) = max.filter(|m| f > *m as f64) {
            self.issues.push(json!({
                "origin": "number", "code": "too_big", "maximum": max, "inclusive": true, "path": path,
                "message": format!("Too big: expected number to be <={max}"),
            }));
        }
        Some(v.clone())
    }

    fn object<'a>(
        &mut self,
        v: Option<&'a Value>,
        path: &[&str],
    ) -> Option<&'a Map<String, Value>> {
        if let Some(Value::Object(m)) = v {
            return Some(m);
        }
        self.invalid_type("object", path, v);
        None
    }

    /// `.strict()`: keys outside `known`, in input order.
    fn strict(&mut self, m: &Map<String, Value>, known: &[&str], path: &[&str]) {
        let keys: Vec<&String> = m.keys().filter(|k| !known.contains(&k.as_str())).collect();
        if keys.is_empty() {
            return;
        }
        let quoted: Vec<String> = keys
            .iter()
            .map(|k| Value::from(k.as_str()).to_string())
            .collect();
        let s = if keys.len() > 1 { "s" } else { "" };
        self.issues.push(json!({
            "code": "unrecognized_keys", "keys": keys, "path": path,
            "message": format!("Unrecognized key{s}: {}", quoted.join(", ")),
        }));
    }

    fn one_of(&mut self, v: Option<&Value>, values: &[&str], path: &[&str], message: &str) -> bool {
        if v.and_then(Value::as_str)
            .is_some_and(|s| values.contains(&s))
        {
            return true;
        }
        self.aborted = true;
        self.issues.push(
            json!({ "code": "invalid_value", "values": values, "path": path, "message": message }),
        );
        false
    }

    fn condition(&mut self, v: Option<&Value>, path: &[&'static str]) -> Option<Value> {
        let m = self.object(v, path)?;
        let p = match m.get("path") {
            None => Some(String::new()),
            v => self.string(v, &at(path, "path"), false, None, Some(200)),
        };
        let operators = OPERATORS.map(|o| format!("\"{o}\"")).join("|");
        let operator = self.one_of(
            m.get("operator"),
            &OPERATORS,
            &at(path, "operator"),
            &format!("Invalid option: expected one of {operators}"),
        );
        self.strict(m, &["path", "operator", "value"], path);
        let (p, true) = (p?, operator) else {
            return None;
        };
        let mut out = Map::new();
        out.insert("path".into(), p.into());
        out.insert("operator".into(), m["operator"].clone());
        if let Some(value) = m.get("value") {
            out.insert("value".into(), value.clone());
        }
        Some(Value::Object(out))
    }

    /// The tool source; `literal` checks `kind` (the event fallback, which
    /// is not a union member).
    fn tool(&mut self, v: Option<&Value>, path: &[&'static str], literal: bool) -> Option<Value> {
        let m = self.object(v, path)?;
        let kind = !literal
            || self.one_of(
                m.get("kind"),
                &["tool"],
                &at(path, "kind"),
                "Invalid input: expected \"tool\"",
            );
        let name = self.string(m.get("name"), &at(path, "name"), false, Some(1), None);
        let args = match m.get("args") {
            None => Some(json!({})),
            Some(Value::Object(a)) => Some(Value::Object(a.clone())),
            other => {
                self.invalid_type("record", &at(path, "args"), other);
                None
            }
        };
        let condition = self.condition(m.get("condition"), &at(path, "condition"));
        self.strict(m, &["kind", "name", "args", "condition"], path);
        let (true, Some(name), Some(args), Some(condition)) = (kind, name, args, condition) else {
            return None;
        };
        Some(json!({ "kind": "tool", "name": name, "args": args, "condition": condition }))
    }

    /// `z.string().url().refine(url => /^https?:/.test(url))`.
    fn url(&mut self, v: Option<&Value>, path: &[&str]) -> Option<String> {
        let s = self.string(v, path, false, None, None)?;
        let trimmed = js::trim(&s);
        // ponytail: the url crate is WHATWG's parser, as Node's `URL.canParse`.
        let value = if url::Url::parse(trimmed).is_ok() {
            trimmed.replace(['\t', '\n', '\r'], "")
        } else {
            self.issues.push(json!({ "code": "invalid_format", "format": "url", "path": path, "message": "Invalid URL" }));
            s
        };
        if !(value.starts_with("http:") || value.starts_with("https:")) {
            self.issues.push(json!({ "code": "custom", "path": path, "message": "Browser monitors require an HTTP(S) URL" }));
        }
        Some(value)
    }

    fn browser(&mut self, m: &Map<String, Value>, path: &[&'static str]) -> Option<Value> {
        let tab = self.int(m.get("tabId"), &at(path, "tabId"), 0, None, None);
        let url = self.url(m.get("url"), &at(path, "url"));
        let selector = self.string(
            m.get("selector"),
            &at(path, "selector"),
            false,
            Some(1),
            Some(500),
        );
        let condition = self.condition(m.get("condition"), &at(path, "condition"));
        self.strict(m, &["kind", "tabId", "url", "selector", "condition"], path);
        Some(json!({
            "kind": "browser", "tabId": tab?, "url": url?, "selector": selector?, "condition": condition?,
        }))
    }

    fn time(&mut self, m: &Map<String, Value>, path: &[&'static str]) -> Option<Value> {
        let p = at(path, "at");
        let at_value = self.string(m.get("at"), &p, false, None, None);
        if let Some(s) = &at_value
            && !DATETIME_RE
                .as_ref()
                .is_some_and(|re| re.is_match(s).unwrap_or(false))
        {
            self.issues.push(json!({
                "origin": "string", "code": "invalid_format", "format": "datetime",
                "pattern": format!("/{DATETIME}/"), "path": p, "message": "Invalid ISO datetime",
            }));
        }
        self.strict(m, &["kind", "at"], path);
        Some(json!({ "kind": "time", "at": at_value? }))
    }

    fn event(&mut self, m: &Map<String, Value>, path: &[&'static str]) -> Option<Value> {
        let ty = self.string(m.get("type"), &at(path, "type"), false, Some(1), Some(100));
        let condition = self.condition(m.get("condition"), &at(path, "condition"));
        let fallback = match m.get("fallback") {
            None => Some(None),
            v => self.tool(v, &at(path, "fallback"), true).map(Some),
        };
        self.strict(m, &["kind", "type", "condition", "fallback"], path);
        let mut out = json!({ "kind": "event", "type": ty?, "condition": condition? });
        if let Some(f) = fallback? {
            out["fallback"] = f;
        }
        Some(out)
    }

    /// `z.discriminatedUnion('kind', [tool, browser, time, event])`.
    fn source(&mut self, v: Option<&Value>) -> Option<Value> {
        let path = vec!["source"];
        let Some(Value::Object(m)) = v else {
            self.aborted = true;
            self.issues.push(json!({
                "code": "invalid_type", "expected": "object", "path": path,
                "message": format!("Invalid input: expected object, received {}", js_type(v)),
            }));
            return None;
        };
        match m.get("kind").and_then(Value::as_str) {
            Some("tool") => self.tool(v, &path, false),
            Some("browser") => self.browser(m, &path),
            Some("time") => self.time(m, &path),
            Some("event") => self.event(m, &path),
            _ => {
                self.aborted = true;
                self.issues.push(json!({
                    "code": "invalid_union", "errors": [], "note": "No matching discriminator",
                    "discriminator": "kind", "options": KINDS, "path": ["source", "kind"],
                    "message": "Invalid discriminator value. Expected 'tool' | 'browser' | 'time' | 'event'",
                }));
                None
            }
        }
    }

    /// The schema's `superRefine`, over the parsed source.
    fn refine(&mut self, source: &Value) {
        let mut sources = vec![source];
        if let Some(f) = source.get("fallback") {
            sources.push(f);
        }
        for s in sources {
            if s["kind"] == "time" {
                continue;
            }
            let c = &s["condition"];
            let value = c.get("value");
            if c["operator"] != "changed" && value.is_none() {
                self.issues.push(json!({ "code": "custom", "message": "condition.value is required", "path": ["source"] }));
            }
            if c["operator"] == "in" && !value.is_some_and(Value::is_array) {
                self.issues.push(json!({ "code": "custom", "message": "in requires an array", "path": ["source"] }));
            }
        }
    }
}

/// A parsed `createMonitorSchema` input.
struct Config {
    /// The whole output, for the size check.
    value: Value,
    name: String,
    continuation: String,
    source: Value,
    interval: i64,
    timeout: i64,
}

/// `createMonitorSchema.parse(input)`; the error is `ZodError.message`.
#[allow(clippy::cast_possible_truncation)] // integral, range-checked
fn parse_config(input: &Map<String, Value>) -> Result<Config, String> {
    let mut z = Zod::default();
    let name = z.string(input.get("name"), &["name"], true, Some(1), Some(200));
    let continuation = z.string(
        input.get("continuation"),
        &["continuation"],
        true,
        Some(1),
        Some(8000),
    );
    let source = z.source(input.get("source"));
    let interval = z.int(
        input.get("intervalSeconds"),
        &["intervalSeconds"],
        10,
        Some(3600),
        Some(30),
    );
    let timeout = z.int(
        input.get("timeoutSeconds"),
        &["timeoutSeconds"],
        30,
        Some(604_800),
        Some(1800),
    );
    z.strict(
        input,
        &[
            "name",
            "continuation",
            "source",
            "intervalSeconds",
            "timeoutSeconds",
        ],
        &[],
    );
    if !z.aborted
        && let Some(s) = &source
    {
        z.refine(s);
    }
    if !z.issues.is_empty() {
        return Err(serde_json::to_string_pretty(&z.issues).unwrap_or_default());
    }
    let (Some(name), Some(continuation), Some(source), Some(interval), Some(timeout)) =
        (name, continuation, source, interval, timeout)
    else {
        return Err("Invalid input".into());
    };
    let value = json!({
        "name": name, "continuation": continuation, "source": source,
        "intervalSeconds": interval, "timeoutSeconds": timeout,
    });
    Ok(Config {
        value,
        name,
        continuation,
        source,
        interval: interval.as_f64().unwrap_or_default() as i64,
        timeout: timeout.as_f64().unwrap_or_default() as i64,
    })
}

// ------------------------------------------------------------ handlers

fn failed(message: &str) -> ToolError {
    ToolError::Failed(message.into())
}

fn db_failure(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "monitor: query failed");
    failed("Monitor query failed.")
}

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

/// `new Date()`: JavaScript dates hold milliseconds.
fn now_ms() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp_millis(now.timestamp_millis()).unwrap_or(now)
}

fn iso(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `isReadOnlyAction` (`src/core/action-recovery.ts`).
fn is_read_only_action(action: &str) -> bool {
    ["read", "list", "search", "inspect"].contains(&action)
}

impl Monitor {
    /// `readProbe(name, args)`: the probe's tool id, if it is a declared
    /// read-only action of a registered tool.
    fn read_probe(&self, name: &str, args: &Map<String, Value>) -> Result<&'static str, ToolError> {
        // The pipeline status handler is exposed as the monitor's own read.
        if name == "get_pipeline_status" {
            return Ok(ID);
        }
        // `fullName.split('__')`: the first two parts.
        let mut parts = name.split("__");
        let (tool_id, tool_name) = (parts.next().unwrap_or_default(), parts.next());
        let found = self
            .probes
            .iter()
            .find(|g| g.id() == tool_id)
            .and_then(|g| {
                let h = g.handlers().iter().find(|h| Some(h.name) == tool_name)?;
                Some((g, h))
            });
        let Some((group, handler)) = found else {
            return Err(ToolError::Failed(format!("Unknown monitor probe: {name}")));
        };
        let action = group.permission_action(handler, args);
        // ponytail: `replaySafety: 'read_only'` (a handler registered with
        // `readOnly: true`) widens only `browser-ext__observe` beyond the
        // read actions; list it here until handlers carry the flag.
        let read_only = group.id() == "browser-ext" && handler.name == "observe";
        if !is_read_only_action(action) && !read_only {
            return Err(ToolError::Failed(format!(
                "Monitor probe must be a declared read-only action: {name}"
            )));
        }
        Ok(group.id())
    }

    /// `getRoleConfig(role).toolIds`, from the `roles` row.
    async fn role_tools(&self, role: &str) -> Result<Vec<String>, ToolError> {
        let row =
            sqlx::query_scalar::<_, String>("SELECT tool_ids::text FROM roles WHERE role = $1")
                .bind(role)
                .fetch_optional(&self.db)
                .await
                .map_err(|e| db_failure(&e))?;
        let Some(row) = row else {
            return Err(ToolError::Failed(format!(
                "Role '{role}' is not registered. It may have been removed, or the plugin package that contributed it disabled or uninstalled; nothing was run as another role in its place."
            )));
        };
        let ids: Vec<Value> = serde_json::from_str(&row).unwrap_or_default();
        Ok(ids
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect())
    }

    async fn create(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let config = parse_config(args).map_err(ToolError::Failed)?;
        if js::utf16_len(&js::stringify(&config.value)) > 32_000 {
            return Err(failed("Monitor configuration is too large"));
        }

        // `canActInSession(session, userId, 'personal_tool')`: a personal
        // chat's owner; never a room.
        let session = if is_uuid(&ctx.session_id) {
            sqlx::query_as::<_, (String, String, String, String)>(
                "SELECT user_id::text, kind, status::text,
                        coalesce(context->>'conversationGeneration', context->>'clearedAt', '')
                   FROM sessions WHERE id = $1::uuid",
            )
            .bind(&ctx.session_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| db_failure(&e))?
        } else {
            None
        };
        let Some((_, _, _, generation)) = session.filter(|(owner, kind, status, _)| {
            kind != "room" && *owner == ctx.user_id && status == "active"
        }) else {
            return Err(failed("Session not found"));
        };

        let active: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM monitors WHERE user_id = $1::uuid AND session_id = $2::uuid AND status IN {ACTIVE}"
        )))
        .bind(&ctx.user_id)
        .bind(&ctx.session_id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        if active >= 20 {
            return Err(failed("This session already has 20 active monitors"));
        }

        let source = &config.source;
        let probe = if source["kind"] == "event" {
            source.get("fallback")
        } else {
            Some(source)
        };
        if let Some(probe) = probe.filter(|p| p["kind"] == "tool" || p["kind"] == "browser") {
            let tool_id = if probe["kind"] == "tool" {
                let args = probe["args"].as_object().cloned().unwrap_or_default();
                self.read_probe(probe["name"].as_str().unwrap_or_default(), &args)?
            } else {
                self.read_probe("browser-ext__observe", &Map::new())?
            };
            if !self
                .role_tools(&ctx.role)
                .await?
                .iter()
                .any(|t| t == tool_id)
            {
                return Err(failed("Probe is outside this agent’s tool scope"));
            }
        }

        let now = now_ms();
        let deadline = now + TimeDelta::seconds(config.timeout);
        if source["kind"] == "time" {
            let wake = DateTime::parse_from_rfc3339(source["at"].as_str().unwrap_or_default())
                .map_or(i64::MIN, |t| t.timestamp_millis());
            if wake < now.timestamp_millis() || wake > deadline.timestamp_millis() {
                return Err(failed(
                    "Wake time must be in the future and before the deadline",
                ));
            }
        }
        // Node also adds an event source's type to its in-process `eventTypes`
        // set here; Node's next tick with work reads it from the row instead,
        // and drops this type's events until then (see the module docs).

        let row = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO monitors (user_id, session_id, generation, role, name, continuation, source,
                interval_seconds, deadline)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8, $9::timestamptz)
             RETURNING {ROW}"
        )))
        .bind(&ctx.user_id)
        .bind(&ctx.session_id)
        .bind(generation)
        .bind(&ctx.role)
        .bind(&config.name)
        .bind(&config.continuation)
        .bind(js::stringify(source))
        .bind(i32::try_from(config.interval).unwrap_or_default())
        .bind(iso(deadline))
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        parse(&row)
    }

    async fn list(&self, ctx: &ToolContext) -> Result<Value, ToolError> {
        if !is_uuid(&ctx.user_id) || !is_uuid(&ctx.session_id) {
            return Ok(json!([]));
        }
        let rows = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT {ROW} FROM monitors WHERE user_id = $1::uuid AND session_id = $2::uuid ORDER BY created_at"
        )))
        .bind(&ctx.user_id)
        .bind(&ctx.session_id)
        .fetch_all(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        rows.iter()
            .map(|r| parse(r))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array)
    }

    /// `MonitorService.control`.
    async fn control(
        &self,
        action: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let not_found = || failed("Monitor not found");
        let Some(id) = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_uuid(id))
        else {
            return Err(not_found());
        };
        let owner = sqlx::query_as::<_, (String, String)>(
            "SELECT user_id::text, session_id::text FROM monitors WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        if owner.is_none_or(|(user, session)| user != ctx.user_id || session != ctx.session_id) {
            return Err(not_found());
        }
        let (from, to): (&[&str], &str) = match action {
            "resume" => (&["paused"], "armed"),
            "pause" => (&["armed"], "paused"),
            _ => (&["armed", "paused", "ready", "blocked"], "cancelled"),
        };
        let row = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "UPDATE monitors SET status = $2, next_check_at = $3::timestamptz, lease_token = NULL, lease_until = NULL,
                updated_at = $3::timestamptz
             WHERE id = $1::uuid AND status = ANY($4) RETURNING {ROW}"
        )))
        .bind(id)
        .bind(to)
        .bind(iso(now_ms()))
        .bind(from)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        let Some(row) = row else {
            return Err(failed(
                "Monitor state changed or continuation has already started",
            ));
        };
        parse(&row)
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "create" => self.create(args, ctx).await,
            "list" => self.list(ctx).await,
            "pause" | "resume" | "cancel" => self.control(name, args, ctx).await,
            other => Err(ToolError::Failed(format!("Unknown tool: {other}"))),
        }
    }
}

impl ToolGroup for Monitor {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issues(input: &Value) -> Value {
        let err = parse_config(input.as_object().unwrap()).err().unwrap();
        serde_json::from_str(&err).unwrap()
    }

    #[test]
    fn datetime_pattern_is_ascii_like_js() {
        let re = DATETIME_RE.as_ref().unwrap();
        assert!(re.is_match("2099-01-01T00:00:00.12Z").unwrap());
        assert!(!re.is_match("２０９９-01-01T00:00:00Z").unwrap());
        assert!(!re.is_match("2099-01-01T00:00:00.１２Z").unwrap());
    }

    #[test]
    fn parse_trims_and_defaults() {
        let c = parse_config(
            json!({ "name": " a ", "continuation": "\u{feff}b\u{a0}",
                "source": { "kind": "tool", "name": "x", "condition": { "operator": "changed" } } })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            js::stringify(&c.value),
            r#"{"name":"a","continuation":"b","source":{"kind":"tool","name":"x","args":{},"condition":{"path":"","operator":"changed"}},"intervalSeconds":30,"timeoutSeconds":1800}"#
        );
    }

    #[test]
    fn type_issues_skip_the_refinement_and_sizes_do_not() {
        let tool = json!({ "kind": "tool", "name": "t", "condition": { "operator": "equals" } });
        let codes = |v: Value| -> Vec<String> {
            issues(&v)
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["code"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            codes(
                json!({ "name": "a", "continuation": "b", "source": tool, "intervalSeconds": 5 })
            ),
            ["too_small", "custom"]
        );
        assert_eq!(
            codes(
                json!({ "name": "a", "continuation": "b", "source": tool, "intervalSeconds": 5.5 })
            ),
            ["invalid_type"]
        );
        assert_eq!(
            codes(json!({ "x": 1, "name": "a", "continuation": "b", "source": tool })),
            ["unrecognized_keys", "custom"]
        );
    }

    #[test]
    fn schema_boundaries_use_code_points_and_inclusive_limits() {
        let valid = json!({
            "name": "😀".repeat(200), "continuation": "😀".repeat(8000),
            "source": { "kind": "event", "type": "agent.completed",
                "condition": { "operator": "changed" } },
            "intervalSeconds": 3600, "timeoutSeconds": 604_800,
        });
        assert!(parse_config(valid.as_object().unwrap()).is_ok());
        for (field, value) in [
            ("name", json!("😀".repeat(200) + "x")),
            ("continuation", json!("😀".repeat(8000) + "x")),
            ("intervalSeconds", json!(3601)),
            ("timeoutSeconds", json!(604_801)),
            ("intervalSeconds", json!(9)),
            ("timeoutSeconds", json!(29)),
            ("name", json!("\u{feff}\u{a0}\t")),
            ("continuation", json!("\n ")),
        ] {
            let mut input = valid.clone();
            input[field] = value;
            let errors = issues(&input);
            assert_eq!(errors.as_array().unwrap().len(), 1, "{field}: {errors}");
            assert_eq!(errors[0]["path"], json!([field]));
        }
        let mut minimum = valid;
        minimum["name"] = json!("a");
        minimum["continuation"] = json!("b");
        minimum["intervalSeconds"] = json!(10);
        minimum["timeoutSeconds"] = json!(30);
        assert!(parse_config(minimum.as_object().unwrap()).is_ok());
    }

    #[test]
    #[ignore = "manual schema throughput benchmark; no wall-clock pass threshold"]
    fn benchmark_monitor_schema() {
        let input = json!({
            "name": "Watch CI", "continuation": "Report build result.",
            "source": { "kind": "event", "type": "agent.completed",
                "condition": { "path": "payload.agentId", "operator": "equals", "value": "build-1" } },
        });
        let input = input.as_object().unwrap();
        let start = std::time::Instant::now();
        for _ in 0..10_000 {
            std::hint::black_box(parse_config(std::hint::black_box(input)).unwrap());
        }
        eprintln!(
            "monitor schema: 10000 valid parses in {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn error_text_is_zod_message() {
        let err = parse_config(
            json!({ "name": 1, "continuation": "b", "source": null })
                .as_object()
                .unwrap(),
        )
        .err()
        .unwrap();
        assert!(
            err.starts_with(
                "[\n  {\n    \"expected\": \"string\",\n    \"code\": \"invalid_type\""
            ),
            "{err}"
        );
    }
}
