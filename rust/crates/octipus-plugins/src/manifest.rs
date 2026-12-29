//! The plugin package manifest (`octipus-plugin.json`,
//! `docs/PLUGIN-PACKAGES.md`), checked as Node's `parseManifest`
//! (`src/plugins/packages/manifest*.ts`) checks it: the same fields, the same
//! cross-field rules, every problem at once, with the same texts
//! (`tests/manifest_parity.rs` replays Node's answers).
//!
//! Also here, because the manifest needs them: record fields and their
//! values (`src/core/records/fields.ts`), plugin cron expressions
//! (`contributions/cron.ts`) and the role id rules (`core/agent/role-rules.ts`).

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::{Map, Value};

use octipus_models::js;

use crate::pack::{MANIFEST_FILE, SIGNATURE_FILE};
use crate::zod::{ArrCheck, Refine, S, StrCheck, re, refine, super_refine};

/// The plugin API version this host reads (`PLUGIN_PACKAGE_API_VERSION`).
pub const PLUGIN_PACKAGE_API_VERSION: &str = "1.3.0";
/// `PLUGIN_TOOL_EFFECTS`.
pub const PLUGIN_TOOL_EFFECTS: [&str; 3] = ["read", "write", "external"];
/// `PLUGIN_HOST_SCOPES`.
pub const PLUGIN_HOST_SCOPES: [&str; 19] = [
    "notes:read",
    "notes:write",
    "tasks:read",
    "tasks:write",
    "documents:read",
    "documents:write",
    "notify",
    "web:read",
    "model:complete",
    "agent:run",
    "store:read",
    "store:write",
    "mail:read",
    "mail:draft",
    "mail:send",
    "calendar:read",
    "calendar:write",
    "connections:read",
    "repos:collect",
];
/// `PLUGIN_EVENT_TYPES`.
pub const PLUGIN_EVENT_TYPES: [&str; 3] =
    ["chat.response", "document.completed", "document.failed"];
/// `PLUGIN_WIDGET_TYPES`.
pub const PLUGIN_WIDGET_TYPES: [&str; 5] = ["stat", "list", "table", "chart", "text"];
/// `PLUGIN_RESOURCE_KINDS`.
pub const PLUGIN_RESOURCE_KINDS: [&str; 5] = [
    "environment",
    "folder",
    "connection",
    "http-grants",
    "protection",
];
/// `FIELD_TYPES` of record fields.
pub const FIELD_TYPES: [&str; 10] = [
    "text", "textarea", "number", "money", "date", "boolean", "select", "email", "phone", "url",
];
/// The approval of `model.trustedInput`.
pub const PLUGIN_MODEL_CLI_TOOLS_APPROVAL: &str = "model:cli-tools";
/// `PLUGIN_STORE_DEFAULT_QUOTA_BYTES`.
pub const PLUGIN_STORE_DEFAULT_QUOTA_BYTES: u64 = 5 * 1024 * 1024;
const STORE_MAX_QUOTA: u64 = 20 * 1024 * 1024;
const STORE_MIN_QUOTA: u64 = 1024;
const MAX_MODEL_TRUST_REASON_CHARS: usize = 300;
const MAX_CONTRIBUTION_INPUT_CHARS: usize = 4_000;
const MAX_FIELDS: usize = 50;

/// `BUILTIN_ROLES` (src/core/agent/types.ts).
const BUILTIN_ROLES: [&str; 17] = [
    "research",
    "coding",
    "review",
    "qa",
    "communication",
    "general",
    "companion",
    "design",
    "devops",
    "security",
    "data",
    "ai",
    "finance",
    "automation",
    "pm",
    "writing",
    "architecture",
];
/// `RESERVED_ROLE_IDS`.
const RESERVED_ROLE_IDS: [&str; 19] = [
    "root",
    "orchestrator",
    "system",
    "admin",
    "administrator",
    "operator",
    "user",
    "assistant",
    "tool",
    "agent",
    "subagent",
    "supervisor",
    "plugin",
    "mcp",
    "octipus",
    "default",
    "none",
    "all",
    "any",
];

/// A manifest install refuses, with every problem.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{}", .problems.join("; "))]
pub struct ManifestError {
    pub problems: Vec<String>,
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn strs<'a>(v: &'a Value, key: &str) -> Vec<&'a str> {
    arr(v, key).iter().filter_map(Value::as_str).collect()
}

/// The MINOR of a `MAJOR.MINOR.PATCH` version (`Number(v.split('.')[1])`).
fn minor(version: &str) -> Option<u64> {
    version.split('.').nth(1).and_then(|m| m.parse().ok())
}

/// The environment variable a setting is handed to the package as.
#[must_use]
pub fn setting_env_name(key: &str) -> String {
    format!("OCTIPUS_SETTING_{}", key.to_uppercase())
}

/// Whether a package written against `api_version` runs on this host: the
/// same MAJOR, and a MINOR no newer than the host's.
#[must_use]
pub fn api_version_problem(api_version: &str) -> Option<String> {
    let num = |v: &str, i: usize| v.split('.').nth(i).and_then(|x| x.parse::<u64>().ok());
    let (host_major, host_minor) = (
        num(PLUGIN_PACKAGE_API_VERSION, 0),
        num(PLUGIN_PACKAGE_API_VERSION, 1),
    );
    let (major, minor) = (num(api_version, 0), num(api_version, 1));
    if major != host_major {
        return Some(format!(
            "apiVersion {api_version} is not supported (this host reads {}.x)",
            host_major.unwrap_or_default()
        ));
    }
    (minor > host_minor).then(|| format!("apiVersion {api_version} is newer than this host ({PLUGIN_PACKAGE_API_VERSION}); update Octipus"))
}

/// Parse a manifest, or every problem (`parseManifest`).
///
/// # Errors
/// The problems, in Node's order and words.
pub fn parse_manifest(value: &Value) -> Result<Value, ManifestError> {
    let parsed = MANIFEST.parse(value).map_err(|issues| ManifestError {
        problems: issues.iter().map(crate::zod::Issue::text).collect(),
    })?;
    if let Some(problem) = s(&parsed, "apiVersion").and_then(api_version_problem) {
        return Err(ManifestError {
            problems: vec![problem],
        });
    }
    Ok(parsed)
}

/// `pluginRuntime`: the declared runtime, `package` by default.
#[must_use]
pub fn runtime_of(m: &Value) -> &str {
    s(m, "runtime").unwrap_or("package")
}

// ── Record fields (src/core/records/fields.ts) ───────────────────────────────

const EMAIL_CHARS: &str =
    r"\t\n\v\f\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";
static EMAIL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    re(&format!(
        "^[^{EMAIL_CHARS}@]+@[^{EMAIL_CHARS}@]+\\.[^{EMAIL_CHARS}@]+$"
    ))
});
static PHONE_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"^[+0-9 ()/.-]{3,40}$"));
static DATE_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"^(\d{4})-(\d{2})-(\d{2})$"));

/// One value checked against its field (`checkValue`): the stored form or a problem.
fn check_value(field: &Value, raw: &Value) -> Result<Value, String> {
    let label = s(field, "label").unwrap_or_default();
    let bad = |what: &str| Err(format!("{label}: {what}"));
    let kind = s(field, "type").unwrap_or_default();
    match kind {
        "text" | "textarea" => {
            let Some(text) = raw.as_str() else {
                return bad("must be text");
            };
            let max = if kind == "text" { 2_000 } else { 20_000 };
            if js::utf16_len(text) > max {
                return bad(&format!("at most {max} characters"));
            }
            Ok(Value::from(js::trim(text)))
        }
        "email" => match raw.as_str() {
            Some(t) if EMAIL_RE.is_match(js::trim(t)) && js::utf16_len(t) <= 320 => {
                Ok(Value::from(js::trim(t)))
            }
            _ => bad("must be an email address"),
        },
        "phone" => match raw.as_str() {
            Some(t) if PHONE_RE.is_match(js::trim(t)) => Ok(Value::from(js::trim(t))),
            _ => bad("must be a phone number"),
        },
        "url" => {
            let Some(t) = raw.as_str().filter(|t| js::utf16_len(t) <= 2_000) else {
                return bad("must be a web address");
            };
            match url::Url::parse(js::trim(t)) {
                Ok(u) if matches!(u.scheme(), "http" | "https") => Ok(Value::from(js::trim(t))),
                Ok(_) => bad("must start with http:// or https://"),
                Err(_) => bad("must be a web address"),
            }
        }
        "number" | "money" => {
            let n = match raw {
                Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                Value::String(t) if !js::trim(t).is_empty() => {
                    js::string_to_number(&js::trim(t).replacen(',', ".", 1)).unwrap_or(f64::NAN)
                }
                _ => f64::NAN,
            };
            if !n.is_finite() {
                return bad("must be a number");
            }
            Ok(js::number(if kind == "money" {
                (n * 100.0).round() / 100.0
            } else {
                n
            }))
        }
        "date" => match raw.as_str().map(js::trim) {
            Some(t) if DATE_RE.is_match(t) => {
                if real_date(t) {
                    Ok(Value::from(t))
                } else {
                    bad("is not a real date")
                }
            }
            _ => bad("must be a date (YYYY-MM-DD)"),
        },
        "boolean" => match raw {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::String(t) if t == "true" || t == "false" => Ok(Value::Bool(t == "true")),
            _ => bad("must be yes or no"),
        },
        _ => {
            let options = field.get("options").and_then(Value::as_array);
            match raw.as_str() {
                Some(t) if options.is_some_and(|o| o.iter().any(|x| x == t)) => Ok(Value::from(t)),
                _ => {
                    let listed = options.map_or_else(
                        || "undefined".to_owned(),
                        |o| {
                            o.iter()
                                .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
                                .collect::<Vec<_>>()
                                .join(", ")
                        },
                    );
                    bad(&format!("must be one of: {listed}"))
                }
            }
        }
    }
}

/// `Date.UTC(y, m - 1, d)` round-trips (JavaScript maps years 0–99 to 1900–1999).
fn real_date(t: &str) -> bool {
    let Some(c) = DATE_RE.captures(t) else {
        return false;
    };
    let n = |i: usize| c[i].parse::<u32>().unwrap_or(0);
    let year = i32::try_from(n(1)).unwrap_or(0);
    year >= 100 && chrono::NaiveDate::from_ymd_opt(year, n(2), n(3)).is_some()
}

fn is_blank(raw: &Value) -> bool {
    raw.is_null() || raw.as_str().is_some_and(|t| js::trim(t).is_empty())
}

/// Check `input` against `fields` and return the data to store
/// (`validateRecordData`): unknown keys refused, blank values left out,
/// required fields demanded.
///
/// # Errors
/// Every problem, in Node's order.
pub fn validate_record_data(
    fields: &[Value],
    input: &Value,
) -> Result<Map<String, Value>, Vec<String>> {
    let Some(given) = input.as_object() else {
        return Err(vec!["Record data must be an object".to_owned()]);
    };
    let key = |f: &Value| s(f, "key").unwrap_or_default().to_owned();
    let mut problems: Vec<String> = crate::zod::js_keys(given)
        .into_iter()
        .filter(|k| !fields.iter().any(|f| key(f) == **k))
        .map(|k| format!("Unknown field \"{k}\""))
        .collect();
    let mut out = Map::new();
    for field in fields {
        let k = key(field);
        let Some(raw) = given.get(&k) else { continue };
        if is_blank(raw) {
            out.remove(&k);
            continue;
        }
        match check_value(field, raw) {
            Ok(v) => {
                out.insert(k, v);
            }
            Err(p) => problems.push(p),
        }
    }
    for field in fields {
        if field.get("required") == Some(&Value::Bool(true)) && !out.contains_key(&key(field)) {
            problems.push(format!(
                "{}: required",
                s(field, "label").unwrap_or_default()
            ));
        }
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(problems)
    }
}

// ── Plugin cron (contributions/cron.ts) ──────────────────────────────────────

/// The reason `expr` is not a valid five-field cron expression, or `None`.
#[must_use]
pub fn cron_problem(expr: &str) -> Option<String> {
    parse_cron(expr).err()
}

/// `CronSpec`: the values of each field (bit `v` set: `v` matches; a day
/// of week 7 is 0), and whether the day fields were `*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CronSpec {
    sets: [u64; 5],
    dom_any: bool,
    dow_any: bool,
}

/// `parseCron`: the spec, or the reason it is not one.
///
/// # Errors
/// The reason, worded as Node's.
pub fn parse_cron(expr: &str) -> Result<CronSpec, String> {
    const FIELDS: [(u32, u32, &str); 5] = [
        (0, 59, "minute"),
        (0, 23, "hour"),
        (1, 31, "day of month"),
        (1, 12, "month"),
        (0, 7, "day of week"),
    ];
    static PART: LazyLock<regex::Regex> =
        LazyLock::new(|| re(r"^(\*|(\d{1,2})(?:-(\d{1,2}))?)(?:/(\d{1,2}))?$"));
    let parts: Vec<&str> = js::trim(expr)
        .split(js::js_space)
        .filter(|p| !p.is_empty())
        .collect();
    // `split(/\s+/)` of a trimmed text: an empty text is one empty part.
    if parts.len() != 5 {
        return Err("five fields: minute hour day-of-month month day-of-week".to_owned());
    }
    let mut sets = [0_u64; 5];
    for (i, (text, (min, max, name))) in parts.iter().zip(FIELDS).enumerate() {
        for part in text.split(',') {
            let Some(c) = PART.captures(part) else {
                return Err(format!(
                    "{name}: \"{part}\" is not a number, range, step or *"
                ));
            };
            let num = |i: usize| c.get(i).map(|m| m.as_str().parse::<u32>().unwrap_or(0));
            let (mut lo, mut hi) = (min, max);
            if &c[1] != "*" {
                lo = num(2).unwrap_or(0);
                hi = num(3).unwrap_or(if num(4).is_some() { max } else { lo });
            }
            if lo < min || hi > max || lo > hi {
                return Err(format!("{name}: \"{part}\" is outside {min}-{max}"));
            }
            let step = num(4).unwrap_or(1);
            if step < 1 {
                return Err(format!("{name}: a step is at least 1"));
            }
            for v in (lo..=hi).step_by(step as usize) {
                let v = if name == "day of week" && v == 7 {
                    0
                } else {
                    v
                };
                sets[i] |= 1 << v;
            }
        }
    }
    Ok(CronSpec {
        sets,
        dom_any: parts[2] == "*",
        dow_any: parts[4] == "*",
    })
}

/// `cronMatches`: whether the minute starting at `at` (UTC) is one the spec
/// fires on. As in cron, when both day fields are restricted either matches.
#[must_use]
pub fn cron_matches(spec: &CronSpec, at: chrono::DateTime<chrono::Utc>) -> bool {
    use chrono::{Datelike, Timelike};
    let has = |i: usize, v: u32| spec.sets[i] & (1 << v) != 0;
    if !has(0, at.minute()) || !has(1, at.hour()) || !has(3, at.month()) {
        return false;
    }
    let dom = has(2, at.day());
    let dow = has(4, at.weekday().num_days_from_sunday());
    if spec.dom_any || spec.dow_any {
        dom && dow
    } else {
        dom || dow
    }
}

// ── Role ids (core/agent/role-rules.ts) ──────────────────────────────────────

static ROLE_ID_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9_-]{1,31}$"));

/// `roleIdProblem`: why `id` cannot name a new runtime role.
#[must_use]
pub fn role_id_problem(id: &str) -> Option<String> {
    use octipus_models::resolve::{TOPICS, canonical_topic};
    if !ROLE_ID_RE.is_match(id) {
        return Some(format!(
            "role id '{id}' must be 2-32 chars: lowercase letters, digits, - or _, starting with a letter"
        ));
    }
    if BUILTIN_ROLES.contains(&id) {
        return Some(format!(
            "role id '{id}' is a built-in role and cannot be redefined"
        ));
    }
    if RESERVED_ROLE_IDS.contains(&id) {
        return Some(format!("role id '{id}' is reserved"));
    }
    let canonical = canonical_topic(id);
    TOPICS
        .iter()
        .any(|(v, _)| *v == canonical)
        .then(|| format!("role id '{id}' is the name of a model lane"))
}

// ── Paths and texts ──────────────────────────────────────────────────────────

static SEGMENT_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$"));

/// Whether `p` is a plain relative path (`isPlainRelativePath`).
#[must_use]
pub fn is_plain_relative_path(p: &str) -> bool {
    let len = js::utf16_len(p);
    if len == 0 || len > 300 || p.contains('\\') || p.starts_with('/') {
        return false;
    }
    p.split('/')
        .all(|seg| SEGMENT_RE.is_match(seg) && seg != "." && seg != "..")
}

/// `CONTROL_RE` (listing-text.ts).
fn has_control(t: &str) -> bool {
    t.chars().any(|c| matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
}

/// `INVISIBLE_RE` (listing-text.ts).
fn has_invisible(t: &str) -> bool {
    t.chars().any(|c| {
        matches!(c, '\u{ad}' | '\u{61c}' | '\u{115f}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{3164}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
    })
}

/// `inputTextClean` (manifest-dashboards.ts).
fn input_text_clean(v: &Value, depth: usize) -> bool {
    if depth > 20 {
        return false;
    }
    match v {
        Value::String(t) => !has_control(t) && !has_invisible(t),
        Value::Array(a) => a.iter().all(|x| input_text_clean(x, depth + 1)),
        Value::Object(o) => o.iter().all(|(k, x)| {
            input_text_clean(&Value::from(k.as_str()), depth + 1) && input_text_clean(x, depth + 1)
        }),
        _ => true,
    }
}

/// `JSON.stringify(v).length`.
fn json_len(v: &Value) -> usize {
    js::utf16_len(&js::stringify(v))
}

// ── The schema ───────────────────────────────────────────────────────────────

#[allow(clippy::unnecessary_wraps)] // the custom-message slot of a check
fn msg(m: &str) -> Option<String> {
    Some(m.to_owned())
}

fn text(min: usize, max: usize) -> S {
    S::Str(vec![
        StrCheck::Trim,
        StrCheck::Min(min, None),
        StrCheck::Max(max, None),
    ])
}

fn max_str(max: usize) -> S {
    S::Str(vec![StrCheck::Max(max, None)])
}

fn regex(pattern: &str, js_src: &'static str, message: Option<String>) -> StrCheck {
    StrCheck::Regex(re(pattern), js_src, message)
}

fn opt(key: &'static str, schema: S) -> (&'static str, S, bool) {
    (key, schema, true)
}

fn req(key: &'static str, schema: S) -> (&'static str, S, bool) {
    (key, schema, false)
}

fn int(min: Option<(f64, Option<String>)>, max: Option<(f64, Option<String>)>) -> S {
    S::Num {
        int: Some(None),
        min,
        max,
    }
}

fn array(item: S, checks: Vec<ArrCheck>) -> S {
    S::Arr(Box::new(item), checks)
}

fn record(key: S, value: S, refines: Vec<Refine>) -> S {
    S::Rec(Box::new(key), Box::new(value), refines)
}

const TOOL_REF: &str = r"^[A-Za-z0-9_-]{1,64}$";
const TOOL_REF_JS: &str = "/^[A-Za-z0-9_-]{1,64}$/";
const SLUG: &str = r"^[a-z][a-z0-9-]{0,31}$";
const PROMPT_FILE: &str = r"^(?:[A-Za-z0-9_][A-Za-z0-9_.-]*/){0,8}[A-Za-z0-9_][A-Za-z0-9_.-]*\.md$";

fn tool_ref() -> S {
    S::Str(vec![regex(TOOL_REF, TOOL_REF_JS, None)])
}

fn contribution_input() -> S {
    record(
        S::Str(vec![]),
        S::Unknown,
        vec![refine(
            |v| json_len(v) <= MAX_CONTRIBUTION_INPUT_CHARS,
            format!("input: at most {MAX_CONTRIBUTION_INPUT_CHARS} characters as JSON"),
        )],
    )
}

fn roles_list() -> S {
    array(
        S::Str(vec![regex(
            r"^[a-z][a-z0-9_-]{0,49}$",
            "",
            msg("roles: an agent role such as general or researcher"),
        )]),
        vec![
            ArrCheck::Min(
                1,
                msg("roles: name at least one role, or leave roles out for every role"),
            ),
            ArrCheck::Max(20, msg("roles: at most 20")),
        ],
    )
}

fn role_ref() -> S {
    S::Str(vec![regex(
        r"^[a-z][a-z0-9_-]{1,31}$",
        "/^[a-z][a-z0-9_-]{1,31}$/",
        None,
    )])
}

fn field_def() -> S {
    S::Obj(
        vec![
            req(
                "key",
                S::Str(vec![regex(
                    r"^[a-z][a-z0-9_]{0,49}$",
                    "",
                    msg(
                        "A field key is lower-case letters, digits and _, starting with a letter (at most 50)",
                    ),
                )]),
            ),
            req("label", text(1, 100)),
            req("type", S::Enum(&FIELD_TYPES, None)),
            opt("required", S::Bool),
            opt(
                "options",
                array(
                    text(1, 100),
                    vec![ArrCheck::Min(1, None), ArrCheck::Max(100, None)],
                ),
            ),
            opt("help", max_str(500)),
        ],
        vec![super_refine(|f| {
            let key = s(f, "key").unwrap_or_default();
            let mut out = Vec::new();
            let select = s(f, "type") == Some("select");
            let options = f.get("options").and_then(Value::as_array);
            if select && options.is_none() {
                out.push(format!("Field \"{key}\" is a select and needs options"));
            }
            if !select && options.is_some() {
                out.push(format!("Field \"{key}\" has options but is not a select"));
            }
            if let Some(o) = options
                && o.iter().collect::<HashSet<_>>().len() != o.len()
            {
                out.push(format!("Field \"{key}\" lists an option twice"));
            }
            out
        })],
    )
}

fn field_list() -> S {
    array(
        field_def(),
        vec![
            ArrCheck::Max(MAX_FIELDS, None),
            ArrCheck::Refine(super_refine(|fields| {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for f in fields.as_array().map_or(&[][..], Vec::as_slice) {
                    let k = s(f, "key").unwrap_or_default();
                    if !seen.insert(k) {
                        out.push(format!("Field key \"{k}\" is used twice"));
                    }
                }
                out
            })),
        ],
    )
}

fn presets_path_ok(p: &str) -> bool {
    p.starts_with('/')
        && !p.starts_with("//")
        && !p
            .chars()
            .any(|c| matches!(c, '\\' | '\r' | '\n' | '\0' | '#'))
}

fn setup_schema() -> S {
    S::Obj(
        vec![
            opt(
                "defaults",
                record(
                    S::Str(vec![]),
                    S::Union(vec![
                        max_str(20_000),
                        S::Num {
                            int: None,
                            min: None,
                            max: None,
                        },
                        S::Bool,
                    ]),
                    vec![],
                ),
            ),
            opt(
                "resources",
                array(
                    S::Obj(
                        vec![
                            req(
                                "setting",
                                S::Str(vec![regex(
                                    r"^[a-z][a-z0-9_]{0,49}$",
                                    "/^[a-z][a-z0-9_]{0,49}$/",
                                    None,
                                )]),
                            ),
                            req("kind", S::Enum(&PLUGIN_RESOURCE_KINDS, None)),
                            opt("multiple", S::Bool),
                            opt("connectionKind", S::Enum(&["http", "git"], None)),
                            opt(
                                "presets",
                                array(
                                    S::Obj(
                                        vec![
                                            req(
                                                "label",
                                                S::Str(vec![
                                                    StrCheck::Min(1, None),
                                                    StrCheck::Max(100, None),
                                                ]),
                                            ),
                                            req(
                                                "paths",
                                                array(
                                                    S::Str(vec![
                                                        StrCheck::Min(1, None),
                                                        StrCheck::Max(2000, None),
                                                        StrCheck::Pattern(
                                                            presets_path_ok,
                                                            r"/^\/(?!\/)[^\\\r\n\0#]*$/",
                                                            None,
                                                        ),
                                                    ]),
                                                    vec![
                                                        ArrCheck::Min(1, None),
                                                        ArrCheck::Max(100, None),
                                                    ],
                                                ),
                                            ),
                                        ],
                                        vec![],
                                    ),
                                    vec![ArrCheck::Min(1, None), ArrCheck::Max(10, None)],
                                ),
                            ),
                        ],
                        vec![],
                    ),
                    vec![ArrCheck::Max(50, None)],
                ),
            ),
            opt(
                "check",
                S::Obj(
                    vec![
                        req("tool", S::Str(vec![regex(TOOL_REF, TOOL_REF_JS, None)])),
                        opt(
                            "input",
                            record(
                                S::Str(vec![]),
                                S::Unknown,
                                vec![refine(
                                    |v| json_len(v) <= 4000,
                                    "setup.check.input is too large",
                                )],
                            ),
                        ),
                    ],
                    vec![],
                ),
            ),
        ],
        vec![],
    )
}

fn companion_text(max: usize) -> S {
    S::Str(vec![
        StrCheck::Trim,
        StrCheck::Min(1, None),
        StrCheck::Max(max, None),
        regex(
            r"^[^\x00-\x1f\x7f-\x{9f}\x{202a}-\x{202e}\x{2066}-\x{2069}]*$",
            "",
            msg("companion text must be plain single-line text"),
        ),
    ])
}

fn companion_path(suffix: &'static str) -> S {
    S::Str(vec![
        StrCheck::Max(300, None),
        StrCheck::Refine(refine(
            |v| v.as_str().is_some_and(is_plain_relative_path),
            "companion file must be a plain package-relative path",
        )),
        StrCheck::Refine(refine(
            move |v| v.as_str().is_some_and(|p| p.ends_with(suffix)),
            format!("companion file must end in {suffix}"),
        )),
    ])
}

/// Model providers (`docs/PLUGIN-PACKAGES.md#model-providers`): each names
/// the tool that serves a completion and the models it serves.
fn providers_schema() -> S {
    let limit = |max: f64| {
        int(
            Some((1.0, msg("providers: a limit is at least 1"))),
            Some((max, msg("providers: the limit is too large"))),
        )
    };
    let model = S::Obj(
        vec![
            req(
                "id",
                S::Str(vec![regex(
                    r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,99}$",
                    "",
                    msg("providers: a model id is letters, digits, . _ : / and - (at most 100)"),
                )]),
            ),
            opt("contextWindow", limit(10_000_000.0)),
            opt("maxTokens", limit(1_000_000.0)),
            opt("tools", S::Bool),
        ],
        vec![],
    );
    array(
        S::Obj(
            vec![
                req(
                    "id",
                    S::Str(vec![regex(
                        SLUG,
                        "",
                        msg(
                            "providers: an id is lower-case letters, digits and -, starting with a letter (at most 32)",
                        ),
                    )]),
                ),
                req("tool", tool_ref()),
                req(
                    "models",
                    array(
                        model,
                        vec![
                            ArrCheck::Min(1, msg("providers: declare at least one model")),
                            ArrCheck::Max(50, None),
                        ],
                    ),
                ),
            ],
            vec![],
        ),
        vec![
            ArrCheck::Min(1, msg("providers: declare at least one provider")),
            ArrCheck::Max(5, None),
        ],
    )
}

/// A provider's tool is the host's to call: it is not one of `tools`, so no
/// agent, command, schedule or page reaches it. Ids are unique.
fn provider_problems(m: &Value, out: &mut Vec<String>) {
    let (mut providers, mut models) = (HashSet::new(), HashSet::new());
    for p in arr(m, "providers") {
        let id = s(p, "id").unwrap_or_default();
        if !providers.insert(id) {
            out.push(format!("providers: \"{id}\" is declared twice"));
        }
        let tool = s(p, "tool").unwrap_or_default();
        if has_tool(m, tool) {
            out.push(format!(
                "providers: the tool \"{tool}\" serves completions for the host only; remove it from tools"
            ));
        }
        for model in arr(p, "models") {
            let model = s(model, "id").unwrap_or_default();
            if !models.insert(model) {
                out.push(format!(
                    "providers: the model \"{model}\" is declared twice"
                ));
            }
        }
    }
}

fn companions_schema() -> S {
    array(
        S::Obj(
            vec![
                req(
                    "id",
                    S::Str(vec![regex(
                        r"^[a-z][a-z0-9-]{0,39}$",
                        "/^[a-z][a-z0-9-]{0,39}$/",
                        None,
                    )]),
                ),
                req("title", companion_text(80)),
                req("description", companion_text(1000)),
                req("optional", S::Bool),
                req("runsOn", companion_text(300)),
                req(
                    "platforms",
                    array(
                        S::Enum(&["linux", "macos", "windows"], None),
                        vec![ArrCheck::Min(1, None), ArrCheck::Max(3, None)],
                    ),
                ),
                req(
                    "requirements",
                    array(
                        companion_text(300),
                        vec![ArrCheck::Min(1, None), ArrCheck::Max(12, None)],
                    ),
                ),
                req(
                    "dataAccess",
                    array(
                        companion_text(300),
                        vec![ArrCheck::Min(1, None), ArrCheck::Max(12, None)],
                    ),
                ),
                req("privileges", companion_text(500)),
                req("installation", S::Lit("manual")),
                req("bundle", companion_path(".tar.gz")),
                req("guide", companion_path(".md")),
            ],
            vec![],
        ),
        vec![
            ArrCheck::Min(1, None),
            ArrCheck::Max(10, None),
            ArrCheck::Refine(refine(
                |items| {
                    let ids: Vec<_> = items
                        .as_array()
                        .map_or(&[][..], Vec::as_slice)
                        .iter()
                        .map(|x| x.get("id"))
                        .collect();
                    ids.iter().collect::<HashSet<_>>().len() == ids.len()
                },
                "companion ids must be unique",
            )),
        ],
    )
}

fn ui_path(field: &str) -> S {
    S::Str(vec![StrCheck::Refine(refine(
        |v| v.as_str().is_some_and(is_plain_relative_path),
        format!(
            "{field}: a relative path such as ui/index.html (no \"..\", no hidden or absolute path)"
        ),
    ))])
}

fn ui_schema() -> S {
    let mut entry = ui_path("ui.pages.entry");
    if let S::Str(checks) = &mut entry {
        checks.push(StrCheck::Refine(refine(
            |v| {
                v.as_str().is_some_and(|e| {
                    e.to_ascii_lowercase().ends_with(".html")
                        || e.to_ascii_lowercase().ends_with(".htm")
                })
            },
            "ui.pages: an entry is an .html file",
        )));
    }
    S::Obj(
        vec![
            opt("dir", ui_path("ui.dir")),
            req(
                "pages",
                array(
                    S::Obj(
                        vec![
                            req(
                                "path",
                                S::Str(vec![regex(
                                    r"^[a-z0-9][a-z0-9-]{0,39}(/[a-z0-9][a-z0-9-]{0,39}){0,3}$",
                                    "",
                                    msg(
                                        "ui.pages: a path is lower-case letters, digits and - in up to four /-separated segments",
                                    ),
                                )]),
                            ),
                            req("title", text(1, 60)),
                            opt(
                                "icon",
                                S::Str(vec![regex(
                                    r"^[a-z][a-z0-9-]{0,39}$",
                                    "",
                                    msg(
                                        "ui.pages: an icon is a lucide icon name such as chart-bar",
                                    ),
                                )]),
                            ),
                            req("entry", entry),
                        ],
                        vec![],
                    ),
                    vec![
                        ArrCheck::Min(1, msg("ui.pages: declare at least one page")),
                        ArrCheck::Max(20, msg("ui.pages: at most 20")),
                    ],
                ),
            ),
        ],
        vec![super_refine(|ui| {
            let mut seen = HashSet::new();
            arr(ui, "pages")
                .iter()
                .filter_map(|p| s(p, "path"))
                .filter(|p| !seen.insert(*p))
                .map(|p| format!("ui.pages: \"{p}\" is declared twice"))
                .collect()
        })],
    )
}

fn host_schema() -> S {
    array(
        S::Enum(
            &PLUGIN_HOST_SCOPES,
            Some(format!(
                "host: a scope is one of {}",
                PLUGIN_HOST_SCOPES.join(", ")
            )),
        ),
        vec![
            ArrCheck::Max(PLUGIN_HOST_SCOPES.len(), None),
            ArrCheck::Refine(refine(
                |v| {
                    let a = v.as_array().map_or(&[][..], Vec::as_slice);
                    a.iter().collect::<HashSet<_>>().len() == a.len()
                },
                "host: a scope is declared twice",
            )),
        ],
    )
}

fn dashboards_schema() -> S {
    let id = |what: &str| {
        S::Str(vec![regex(
            r"^[a-z0-9][a-z0-9-]{0,39}$",
            "",
            msg(&format!(
                "dashboards: {what} is lower-case letters, digits and -"
            )),
        )])
    };
    let widget = S::Obj(
        vec![
            req("id", id("a widget id")),
            req(
                "type",
                S::Enum(
                    &PLUGIN_WIDGET_TYPES,
                    Some(format!(
                        "dashboards: a widget type is one of {}",
                        PLUGIN_WIDGET_TYPES.join(", ")
                    )),
                ),
            ),
            req("title", text(1, 80)),
            req(
                "tool",
                S::Str(vec![StrCheck::Min(1, None), StrCheck::Max(64, None)]),
            ),
            opt(
                "input",
                record(
                    max_str(100),
                    S::Unknown,
                    vec![
                        refine(
                            |v| json_len(v) <= 4000,
                            "dashboards: a widget's input is at most 4000 characters of JSON",
                        ),
                        refine(
                            |v| input_text_clean(v, 0),
                            "dashboards: a widget's input has no control or invisible characters",
                        ),
                    ],
                ),
            ),
            opt(
                "refreshSeconds",
                int(
                    Some((60.0, msg("dashboards: refreshSeconds is at least 60"))),
                    Some((86_400.0, msg("dashboards: refreshSeconds is at most 86400"))),
                ),
            ),
            opt(
                "width",
                S::Union(vec![S::NumLit(1.0), S::NumLit(2.0), S::NumLit(3.0)]),
            ),
        ],
        vec![],
    );
    let dashboard = S::Obj(
        vec![
            req("id", id("an id")),
            req("title", text(1, 60)),
            opt(
                "icon",
                S::Str(vec![regex(
                    r"^[a-z][a-z0-9-]{0,39}$",
                    "",
                    msg("dashboards: an icon is a lucide icon name such as chart-bar"),
                )]),
            ),
            req(
                "widgets",
                array(
                    widget,
                    vec![
                        ArrCheck::Min(1, msg("dashboards: a dashboard has at least one widget")),
                        ArrCheck::Max(24, msg("dashboards: at most 24 widgets")),
                    ],
                ),
            ),
        ],
        vec![],
    );
    array(
        dashboard,
        vec![
            ArrCheck::Min(
                1,
                msg("dashboards: declare at least one, or leave the field out"),
            ),
            ArrCheck::Max(10, msg("dashboards: at most 10")),
        ],
    )
}

fn roles_schema() -> S {
    S::Arr(
        Box::new(S::Obj(
            vec![
                req(
                    "id",
                    S::Str(vec![regex(
                        r"^[a-z][a-z0-9_-]{1,31}$",
                        "",
                        msg(
                            "roles: an id is lower-case letters, digits, _ and -, starting with a letter (2-32)",
                        ),
                    )]),
                ),
                req("displayName", text(1, 60)),
                req(
                    "description",
                    S::Str(vec![
                        StrCheck::Trim,
                        StrCheck::Min(1, None),
                        StrCheck::Max(300, None),
                        StrCheck::Refine(refine(
                            |v| !v.as_str().is_some_and(|d| d.contains(['\r', '\n'])),
                            "roles: a description is one line",
                        )),
                    ]),
                ),
                req(
                    "prompt",
                    S::Str(vec![
                        StrCheck::Max(300, None),
                        regex(
                            PROMPT_FILE,
                            "",
                            msg(
                                "roles: prompt is a relative path to a .md file inside the package",
                            ),
                        ),
                    ]),
                ),
                req(
                    "tools",
                    array(
                        tool_ref(),
                        vec![
                            ArrCheck::Min(1, msg("roles: name at least one tool")),
                            ArrCheck::Max(64, None),
                        ],
                    ),
                ),
                opt(
                    "coreTools",
                    array(tool_ref(), vec![ArrCheck::Max(64, None)]),
                ),
                req("lane", text(1, 64)),
                opt("spawns", array(role_ref(), vec![ArrCheck::Max(32, None)])),
                opt(
                    "spawnedBy",
                    array(role_ref(), vec![ArrCheck::Max(32, None)]),
                ),
                opt(
                    "criticalRules",
                    array(text(1, 500), vec![ArrCheck::Max(20, None)]),
                ),
                opt("readOnly", S::Bool),
                opt(
                    "limits",
                    S::Obj(
                        vec![
                            opt(
                                "maxTokens",
                                int(Some((1_000.0, None)), Some((10_000_000.0, None))),
                            ),
                            opt(
                                "maxWallClockMs",
                                int(Some((10_000.0, None)), Some((86_400_000.0, None))),
                            ),
                        ],
                        vec![],
                    ),
                ),
            ],
            vec![],
        )),
        vec![ArrCheck::Min(1, None), ArrCheck::Max(10, None)],
    )
}

static HOST_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)^(\*\.)?([a-z0-9-]+\.)+[a-z]{2,63}(:([1-9]\d{0,4}))?$"));

static MANIFEST: LazyLock<S> = LazyLock::new(|| {
    S::Obj(
        vec![
            req(
                "name",
                S::Str(vec![
                    regex(
                        r"^[a-z][a-z0-9-]{1,49}$",
                        "",
                        msg(
                            "name: lower-case letters, digits and -, starting with a letter (2-50)",
                        ),
                    ),
                    StrCheck::Refine(refine(
                        |v| {
                            !v.as_str().is_some_and(|n| {
                                ["octipus", "mcp", "system", "plugin"].contains(&n)
                            })
                        },
                        "name: this name is reserved",
                    )),
                ]),
            ),
            req(
                "version",
                S::Str(vec![regex(
                    r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$",
                    "",
                    msg("version: a semantic version such as 1.2.0"),
                )]),
            ),
            req(
                "apiVersion",
                S::Str(vec![regex(
                    r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$",
                    "",
                    msg("apiVersion: a semantic version such as 1.0.0"),
                )]),
            ),
            req("title", text(1, 100)),
            req("description", text(1, 1000)),
            opt(
                "publisher",
                S::Str(vec![StrCheck::Trim, StrCheck::Max(200, None)]),
            ),
            opt(
                "homepage",
                S::Str(vec![StrCheck::Url, StrCheck::Max(500, None)]),
            ),
            opt("runtime", S::Enum(&["package", "in-process", "wasm"], None)),
            opt(
                "entry",
                S::Str(vec![
                    StrCheck::Max(300, None),
                    regex(
                        r"^(?:[A-Za-z0-9_][A-Za-z0-9._-]*/){0,10}[A-Za-z0-9_][A-Za-z0-9._-]*\.(?:js|mjs|wasm)$",
                        "",
                        msg(
                            "entry: a relative path inside the package to the bundled ES module (.mjs or .js), such as dist/plugin.mjs, or for runtime \"wasm\" to the component (.wasm)",
                        ),
                    ),
                    StrCheck::Refine(refine(
                        |v| {
                            !v.as_str()
                                .is_some_and(|e| e.split('/').any(|seg| seg == "." || seg == ".."))
                        },
                        "entry: no . or .. segments",
                    )),
                ]),
            ),
            opt(
                "server",
                S::Obj(
                    vec![
                        req("command", text(1, 500)),
                        opt("args", array(max_str(1000), vec![ArrCheck::Max(50, None)])),
                        opt(
                            "requestTimeoutMs",
                            int(Some((1000.0, None)), Some((600_000.0, None))),
                        ),
                    ],
                    vec![],
                ),
            ),
            opt(
                "tools",
                record(
                    S::Str(vec![regex(
                        TOOL_REF,
                        "",
                        msg("tools: a tool name is letters, digits, _ and - (at most 64)"),
                    )]),
                    S::Obj(
                        vec![
                            req("effect", S::Enum(&PLUGIN_TOOL_EFFECTS, None)),
                            opt("description", max_str(500)),
                        ],
                        vec![],
                    ),
                    vec![
                        refine(
                            |v| v.as_object().is_some_and(|o| !o.is_empty()),
                            "tools: declare at least one tool",
                        ),
                        refine(
                            |v| v.as_object().is_some_and(|o| o.len() <= 200),
                            "tools: at most 200",
                        ),
                    ],
                ),
            ),
            opt(
                "network",
                array(
                    S::Str(vec![
                        StrCheck::Regex(
                            HOST_RE.clone(),
                            "",
                            msg(
                                "network: host names such as api.example.com, *.example.com or api.example.com:8443",
                            ),
                        ),
                        StrCheck::Refine(refine(
                            |v| {
                                let h = v.as_str().unwrap_or_default();
                                let port = h.rsplit_once(':').map(|(_, p)| p).filter(|p| {
                                    !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
                                });
                                port.is_none_or(|p| p.parse::<u64>().is_ok_and(|n| n <= 65_535))
                            },
                            "network: a port is 1-65535",
                        )),
                    ]),
                    vec![ArrCheck::Max(50, None)],
                ),
            ),
            opt(
                "maxProtection",
                S::Union(vec![
                    S::NumLit(1.0),
                    S::NumLit(2.0),
                    S::NumLit(3.0),
                    S::NumLit(4.0),
                ]),
            ),
            opt("settings", field_list()),
            opt("setup", setup_schema()),
            opt(
                "secrets",
                array(
                    S::Obj(
                        vec![
                            req(
                                "key",
                                S::Str(vec![regex(
                                    r"^[A-Z][A-Z0-9_]{0,63}$",
                                    "",
                                    msg(
                                        "secrets: a key is an environment variable name such as API_TOKEN",
                                    ),
                                )]),
                            ),
                            req("label", text(1, 100)),
                            opt("help", max_str(500)),
                            opt("required", S::Bool),
                        ],
                        vec![],
                    ),
                    vec![ArrCheck::Max(20, None)],
                ),
            ),
            opt(
                "commands",
                array(
                    S::Obj(
                        vec![
                            req(
                                "name",
                                S::Str(vec![regex(
                                    SLUG,
                                    "",
                                    msg(
                                        "commands: a name is lower-case letters, digits and -, starting with a letter (at most 32)",
                                    ),
                                )]),
                            ),
                            req("tool", tool_ref()),
                            req("description", text(1, 200)),
                            opt("input", contribution_input()),
                        ],
                        vec![],
                    ),
                    vec![ArrCheck::Max(20, None)],
                ),
            ),
            opt(
                "schedules",
                array(
                    S::Obj(
                        vec![
                            req(
                                "id",
                                S::Str(vec![regex(
                                    SLUG,
                                    "",
                                    msg(
                                        "schedules: an id is lower-case letters, digits and -, starting with a letter (at most 32)",
                                    ),
                                )]),
                            ),
                            req("cron", text(9, 100)),
                            req("tool", tool_ref()),
                            opt("input", contribution_input()),
                        ],
                        vec![],
                    ),
                    vec![ArrCheck::Max(20, None)],
                ),
            ),
            opt(
                "events",
                array(
                    S::Obj(
                        vec![
                            req(
                                "on",
                                S::Enum(
                                    &PLUGIN_EVENT_TYPES,
                                    Some(format!(
                                        "events: \"on\" is one of {}",
                                        PLUGIN_EVENT_TYPES.join(", ")
                                    )),
                                ),
                            ),
                            req("tool", tool_ref()),
                        ],
                        vec![],
                    ),
                    vec![ArrCheck::Max(20, None)],
                ),
            ),
            opt(
                "prompt",
                S::Obj(
                    vec![
                        req(
                            "file",
                            S::Str(vec![
                                StrCheck::Max(300, None),
                                regex(
                                    PROMPT_FILE,
                                    "",
                                    msg(
                                        "prompt: file is a relative path to a .md file inside the package",
                                    ),
                                ),
                            ]),
                        ),
                        opt("roles", roles_list()),
                    ],
                    vec![],
                ),
            ),
            opt(
                "context",
                S::Obj(
                    vec![req("tool", tool_ref()), opt("roles", roles_list())],
                    vec![],
                ),
            ),
            opt("roles", roles_schema()),
            opt("ui", ui_schema()),
            opt("host", host_schema()),
            opt(
                "model",
                S::Obj(
                    vec![
                        opt("trustedInput", S::Bool),
                        opt(
                            "reason",
                            S::Str(vec![
                                StrCheck::Trim,
                                StrCheck::Min(
                                    1,
                                    msg("model.reason: say why the prompts carry no outside data"),
                                ),
                                StrCheck::Max(
                                    MAX_MODEL_TRUST_REASON_CHARS,
                                    msg(&format!(
                                        "model.reason: at most {MAX_MODEL_TRUST_REASON_CHARS} characters"
                                    )),
                                ),
                            ]),
                        ),
                    ],
                    vec![],
                ),
            ),
            opt(
                "store",
                S::Obj(
                    vec![opt(
                        "quotaBytes",
                        S::Num {
                            int: Some(msg("store.quotaBytes: a whole number of bytes")),
                            #[allow(clippy::cast_precision_loss)] // small constants
                            min: Some((STORE_MIN_QUOTA as f64, msg(&format!("store.quotaBytes: at least {STORE_MIN_QUOTA} bytes")))),
                            #[allow(clippy::cast_precision_loss)]
                            max: Some((STORE_MAX_QUOTA as f64, msg(&format!("store.quotaBytes: at most {STORE_MAX_QUOTA} bytes ({}) per user", format_store_bytes(STORE_MAX_QUOTA))))),
                        },
                    )],
                    vec![],
                ),
            ),
            opt("dashboards", dashboards_schema()),
            opt("companions", companions_schema()),
            opt("providers", providers_schema()),
        ],
        vec![super_refine(manifest_problems)],
    )
});

/// `formatStoreBytes`: "5 MB", "12.5 KB", "1 byte".
#[must_use]
pub fn format_store_bytes(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    #[allow(clippy::cast_precision_loss)] // store quotas are far below 2^53
    let b = bytes as f64;
    if bytes >= MB {
        return format!(
            "{} MB",
            js::number_to_string((b / 1_048_576.0 * 100.0).round() / 100.0)
        );
    }
    if bytes >= 1024 {
        return format!(
            "{} KB",
            js::number_to_string((b / 1024.0 * 10.0).round() / 10.0)
        );
    }
    format!("{bytes} {}", if bytes == 1 { "byte" } else { "bytes" })
}

// ── Cross-field rules (the manifest's superRefine) ───────────────────────────

fn tool_effect<'a>(m: &'a Value, tool: &str) -> Option<&'a str> {
    m.get("tools")?.get(tool)?.get("effect")?.as_str()
}

fn has_tool(m: &Value, tool: &str) -> bool {
    m.get("tools")
        .and_then(Value::as_object)
        .is_some_and(|t| t.contains_key(tool))
}

fn non_empty(m: &Value, key: &str) -> bool {
    m.get(key)
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

/// `refineRuntime`.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // Node's endsWith is case-sensitive
fn runtime_problems(m: &Value, out: &mut Vec<String>) {
    let has = |k: &str| m.get(k).is_some();
    let mut issue = |t: &str| out.push(t.to_owned());
    match runtime_of(m) {
        "package" => {
            if !has("server") {
                issue("server: required (how the host starts the package's MCP server)");
            }
            if !has("tools") && !has("providers") {
                issue("tools: required (declare at least one tool)");
            }
            if has("entry") {
                issue("entry: only for runtime \"in-process\" or \"wasm\"");
            }
        }
        "wasm" => {
            match s(m, "entry") {
                None => issue("entry: required for runtime \"wasm\" (the .wasm component)"),
                Some(e) if !e.ends_with(".wasm") => {
                    issue("entry: for runtime \"wasm\" a .wasm component");
                }
                Some(_) => {}
            }
            if has("server") {
                issue(
                    "server: a wasm plugin is started by the runtime, not a command; remove server",
                );
            }
            if !has("tools") && !has("providers") {
                issue("tools: required (declare at least one tool)");
            }
        }
        _ => {
            // Deviation from Node: a `.wasm` entry is the hooks component this
            // host runs (plan §5a, `crate::in_process`); Node refuses it.
            let entry = s(m, "entry");
            if entry.is_none() {
                issue(
                    "entry: required for runtime \"in-process\" (the module exporting the extension factory)",
                );
            }
            if s(m, "name").is_some_and(|n| n.contains('-')) {
                issue(
                    "name: an in-process plugin's name is lower-case letters and digits (its tools are named ext_<name>__<id>)",
                );
            }
            if has("server") {
                issue("server: an in-process plugin starts no server; remove server");
            }
            if has("tools") {
                issue(
                    "tools: an in-process plugin registers its tools with octi.registerTool (each with its effect); remove tools",
                );
            }
            if has("network") {
                issue(
                    "network: an in-process plugin has the server's network, so declared hosts would limit nothing; remove network",
                );
            }
            if has("providers") {
                issue("providers: only for runtime \"package\" or \"wasm\"");
            }
            if has("maxProtection") {
                issue(
                    "maxProtection: an in-process plugin can read whatever the server can; remove maxProtection",
                );
            }
            if has("settings") {
                issue("settings: not supported for runtime \"in-process\"");
            }
            if has("secrets") {
                issue(
                    "secrets: not supported for runtime \"in-process\" (a provider takes the name of a system vault secret instead)",
                );
            }
        }
    }
}

/// `contributionProblems`.
#[allow(clippy::too_many_lines)] // Node's rules, in Node's order
fn contribution_problems(m: &Value, out: &mut Vec<String>) {
    let in_process = runtime_of(m) == "in-process";
    if in_process
        && (non_empty(m, "commands")
            || non_empty(m, "schedules")
            || non_empty(m, "events")
            || m.get("prompt").is_some()
            || m.get("context").is_some()
            || non_empty(m, "roles"))
    {
        out.push("commands, schedules, events, prompt, context and roles apply to the package runtime only; an in-process plugin registers through octi.*".to_owned());
    }
    let declared = |out: &mut Vec<String>, where_: &str, tool: &str| {
        if !has_tool(m, tool) {
            out.push(format!(
                "{where_}: \"{tool}\" is not one of the package's declared tools"
            ));
        }
    };
    let mut names = HashSet::new();
    for c in arr(m, "commands") {
        let (name, tool) = (
            s(c, "name").unwrap_or_default(),
            s(c, "tool").unwrap_or_default(),
        );
        declared(out, &format!("commands.{name}"), tool);
        if !names.insert(name) {
            out.push(format!("commands: \"{name}\" is declared twice"));
        }
    }
    let mut ids = HashSet::new();
    for x in arr(m, "schedules") {
        let (id, tool) = (
            s(x, "id").unwrap_or_default(),
            s(x, "tool").unwrap_or_default(),
        );
        declared(out, &format!("schedules.{id}"), tool);
        if !ids.insert(id) {
            out.push(format!("schedules: \"{id}\" is declared twice"));
        }
        if let Some(problem) = cron_problem(s(x, "cron").unwrap_or_default()) {
            out.push(format!("schedules.{id}: cron {problem}"));
        }
    }
    let mut pairs = HashSet::new();
    for e in arr(m, "events") {
        let (on, tool) = (
            s(e, "on").unwrap_or_default(),
            s(e, "tool").unwrap_or_default(),
        );
        declared(out, &format!("events.{on}"), tool);
        if !pairs.insert((on, tool)) {
            out.push(format!("events: \"{on}\" → \"{tool}\" is declared twice"));
        }
    }
    let special = |f: &str| {
        let lower = f.to_lowercase();
        lower == SIGNATURE_FILE || lower == MANIFEST_FILE
    };
    if let Some(p) = m.get("prompt")
        && special(s(p, "file").unwrap_or_default())
    {
        out.push("prompt: file may not be the manifest or the signature file".to_owned());
    }
    let roles = arr(m, "roles");
    if !roles.is_empty() {
        if s(m, "apiVersion").and_then(minor).is_some_and(|n| n < 3) {
            out.push("roles requires apiVersion 1.3.0 or newer".to_owned());
        }
        let mut seen = HashSet::new();
        for r in roles {
            let id = s(r, "id").unwrap_or_default();
            if let Some(p) = role_id_problem(id) {
                out.push(format!("roles: {p}"));
            }
            if !seen.insert(id) {
                out.push(format!("roles: \"{id}\" is declared twice"));
            }
            if special(s(r, "prompt").unwrap_or_default()) {
                out.push(format!(
                    "roles.{id}: prompt may not be the manifest or the signature file"
                ));
            }
            let tools = strs(r, "tools");
            let not_held: Vec<&str> = strs(r, "coreTools")
                .into_iter()
                .filter(|t| !tools.contains(t))
                .collect();
            if !not_held.is_empty() {
                out.push(format!(
                    "roles.{id}: coreTools must be a subset of tools ({})",
                    not_held.join(", ")
                ));
            }
        }
    }
    if let Some(c) = m.get("context") {
        let tool = s(c, "tool").unwrap_or_default();
        declared(out, "context", tool);
        if let Some(effect) = tool_effect(m, tool).filter(|e| *e != "read") {
            let _ = effect;
            out.push(format!("context: \"{tool}\" must declare effect \"read\" (it runs before every turn, with nobody to approve it)"));
        }
    }
}

/// `modelProblems`.
fn model_problems(m: &Value, out: &mut Vec<String>) {
    let Some(model) = m.get("model") else { return };
    if model.get("trustedInput") != Some(&Value::Bool(true)) {
        return;
    }
    let host = strs(m, "host");
    if s(model, "reason").is_none_or(str::is_empty) {
        out.push(format!(
            "model.reason: required with model.trustedInput (at most {MAX_MODEL_TRUST_REASON_CHARS} characters, shown to the admin): why the prompts carry no outside data"
        ));
    }
    if !host.contains(&"model:complete") {
        out.push("model.trustedInput: needs the host scope model:complete (it is about the prompts of model:complete calls)".to_owned());
    }
    if host.contains(&"web:read") {
        out.push(format!(
            "model.trustedInput: not with the host scope web:read; a fetched page is outside data, so its model calls stay off CLI lanes ({PLUGIN_MODEL_CLI_TOOLS_APPROVAL} cannot be approved)"
        ));
    }
    if runtime_of(m) == "in-process" {
        out.push("model.trustedInput: applies to the package runtime only; an in-process plugin has no host API calls".to_owned());
    }
}

/// `storeProblems`.
fn store_problems(m: &Value, out: &mut Vec<String>) {
    let scopes: Vec<&str> = strs(m, "host")
        .into_iter()
        .filter(|x| *x == "store:read" || *x == "store:write")
        .collect();
    let store = m.get("store").is_some();
    if store && scopes.is_empty() {
        out.push("store: declare the host scope store:read and/or store:write with it (nothing else reaches the store)".to_owned());
    }
    if !store && !scopes.is_empty() {
        out.push(format!(
            "host: {} need a \"store\" declaration (its quota per user, e.g. {{ \"quotaBytes\": 5242880 }}, or {{}} for the default 5 MB)",
            scopes.join(" and ")
        ));
    }
}

/// `dashboardProblems`.
fn dashboard_problems(m: &Value, out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    for d in arr(m, "dashboards") {
        let id = s(d, "id").unwrap_or_default();
        if !seen.insert(id) {
            out.push(format!("dashboards: \"{id}\" is declared twice"));
        }
        let mut widgets = HashSet::new();
        for w in arr(d, "widgets") {
            let (wid, tool) = (
                s(w, "id").unwrap_or_default(),
                s(w, "tool").unwrap_or_default(),
            );
            if !widgets.insert(wid) {
                out.push(format!("dashboards: {id} has the widget \"{wid}\" twice"));
            }
            match tool_effect(m, tool) {
                None if !has_tool(m, tool) => out.push(format!("dashboards: {id}/{wid} names the tool {tool}, which is not declared")),
                Some(effect) if effect != "read" => out.push(format!(
                    "dashboards: {id}/{wid} names {tool}, a {effect} tool; a widget's tool is a read tool (a dashboard reads whenever it is shown)"
                )),
                _ => {}
            }
        }
    }
}

/// The manifest's `superRefine`.
#[allow(clippy::too_many_lines)] // Node's rules, in Node's order
fn manifest_problems(m: &Value) -> Vec<String> {
    let mut out = Vec::new();
    runtime_problems(m, &mut out);
    let api_minor = s(m, "apiVersion").and_then(minor);
    let settings = arr(m, "settings");
    if let Some(setup) = m.get("setup") {
        if api_minor.is_some_and(|n| n < 2) {
            out.push("setup requires apiVersion 1.2.0 or newer".to_owned());
        }
        let defaults = setup.get("defaults").and_then(Value::as_object);
        let mut seen = HashSet::new();
        for r in arr(setup, "resources") {
            let setting = s(r, "setting").unwrap_or_default();
            let field = settings.iter().find(|f| s(f, "key") == Some(setting));
            if !field
                .and_then(|f| s(f, "type"))
                .is_some_and(|t| ["text", "textarea", "select"].contains(&t))
            {
                out.push(format!(
                    "setup.resources: {setting} must name a text, textarea or select setting"
                ));
            }
            if !seen.insert(setting) {
                out.push(format!("setup.resources: duplicate setting {setting}"));
            }
            if r.get("presets").is_some() && s(r, "kind") != Some("http-grants") {
                out.push("setup.resources presets apply to http-grants only".to_owned());
            }
            if s(r, "kind") == Some("protection")
                && defaults.is_some_and(|d| d.contains_key(setting))
            {
                out.push("Protection classification must be chosen by the owner, not defaulted by the plugin".to_owned());
            }
        }
        for key in defaults.map(crate::zod::js_keys).unwrap_or_default() {
            if !settings.iter().any(|f| s(f, "key") == Some(key.as_str())) {
                out.push(format!("setup.defaults: unknown setting {key}"));
            }
        }
        let optional: Vec<Value> = settings
            .iter()
            .map(|f| {
                let mut f = f.clone();
                if let Some(o) = f.as_object_mut() {
                    o.insert("required".into(), Value::Bool(false));
                }
                f
            })
            .collect();
        let empty = Value::Object(Map::new());
        if validate_record_data(&optional, setup.get("defaults").unwrap_or(&empty)).is_err() {
            out.push("setup.defaults must match the declared setting types and options".to_owned());
        }
        if let Some(check) = setup.get("check")
            && tool_effect(m, s(check, "tool").unwrap_or_default()) != Some("read")
        {
            out.push("setup.check must name one of this package’s read-only tools".to_owned());
        }
    }
    if m.get("companions").is_some() && api_minor.is_some_and(|n| n < 1) {
        out.push("companions requires apiVersion 1.1.0 or newer".to_owned());
    }
    if runtime_of(m) == "in-process"
        && (m.get("ui").is_some() || non_empty(m, "host") || non_empty(m, "dashboards"))
    {
        out.push("ui, host and dashboards apply to the package runtime only; an in-process plugin has no sandboxed tools to serve them".to_owned());
    }
    contribution_problems(m, &mut out);
    model_problems(m, &mut out);
    store_problems(m, &mut out);
    dashboard_problems(m, &mut out);
    provider_problems(m, &mut out);
    let effects_external = m
        .get("tools")
        .and_then(Value::as_object)
        .is_some_and(|t| t.values().any(|d| s(d, "effect") == Some("external")));
    if strs(m, "host").contains(&"mail:send") && !effects_external {
        out.push("host: mail:send is handed only to external tools; declare the tool that sends with \"effect\": \"external\"".to_owned());
    }
    if let Some(server) = m.get("server") {
        let parts =
            std::iter::once(s(server, "command").unwrap_or_default()).chain(strs(server, "args"));
        if parts
            .into_iter()
            .any(|p| p.to_lowercase().contains(SIGNATURE_FILE))
        {
            out.push(format!("server: the command and its args may not name {SIGNATURE_FILE} (it is not covered by the content hash)"));
        }
    }
    let mut keys = HashSet::new();
    for x in arr(m, "secrets") {
        let key = s(x, "key").unwrap_or_default();
        if !keys.insert(key.to_owned()) {
            out.push(format!("secrets: \"{key}\" is declared twice"));
        }
    }
    for f in settings {
        let env = setting_env_name(s(f, "key").unwrap_or_default());
        if keys.contains(&env) {
            out.push(format!(
                "settings: \"{}\" would collide with the secret {env}",
                s(f, "key").unwrap_or_default()
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_are_checked_and_shown_at_consent() {
        let example = include_str!("../../../plugins/example-provider/octipus-plugin.json");
        parse_manifest(&serde_json::from_str(example).unwrap()).unwrap();
        let manifest = |tools: Value, providers: Value| {
            let mut m = serde_json::json!({
                "name": "acme", "version": "1.0.0", "apiVersion": "1.3.0", "title": "Acme",
                "description": "d", "runtime": "wasm", "entry": "acme.wasm",
                "providers": providers, "network": ["api.example.com"],
            });
            if !tools.is_null() {
                m["tools"] = tools;
            }
            m
        };
        let good = serde_json::json!([{ "id": "acme", "tool": "complete", "models": [{ "id": "large" }] }]);
        // A package of providers alone needs no tools.
        let parsed = parse_manifest(&manifest(Value::Null, good.clone())).unwrap();
        let shown = crate::signing::package_permissions(&parsed, std::path::Path::new("."));
        assert_eq!(
            shown["providers"],
            serde_json::json!([{ "id": "acme", "tool": "complete", "models": ["large"] }])
        );
        assert!(
            crate::marketplace::permissions::ask_summary(&shown)
                .iter()
                .any(|l| l.starts_with("Provides AI models: plugin/acme/large"))
        );
        let mut more = shown.clone();
        more["providers"][0]["models"] = serde_json::json!(["large", "small"]);
        let diff = crate::marketplace::permissions::diff_permissions(&shown, &more);
        assert_eq!(diff["widened"], true, "{diff}");

        let refused = |tools: Value, providers: Value| {
            parse_manifest(&manifest(tools, providers))
                .unwrap_err()
                .problems
                .join("; ")
        };
        // The provider tool is the host's to call, never a tool of an agent.
        assert!(
            refused(
                serde_json::json!({ "complete": { "effect": "read" } }),
                good.clone()
            )
            .contains("remove it from tools")
        );
        let twice = serde_json::json!([
            { "id": "a", "tool": "t", "models": [{ "id": "m" }] },
            { "id": "a", "tool": "t", "models": [{ "id": "m" }] },
        ]);
        let problems = refused(Value::Null, twice);
        assert!(problems.contains("\"a\" is declared twice"), "{problems}");
        assert!(problems.contains("\"m\" is declared twice"), "{problems}");
        assert!(refused(Value::Null, serde_json::json!([])).contains("at least one provider"));
        let spaced = serde_json::json!([{ "id": "a", "tool": "t", "models": [{ "id": "a b" }] }]);
        assert!(refused(Value::Null, spaced).contains("a model id is"));
        let mut hooks = manifest(Value::Null, good);
        hooks["runtime"] = "in-process".into();
        assert!(
            parse_manifest(&hooks)
                .unwrap_err()
                .problems
                .join("; ")
                .contains("providers: only for runtime")
        );
    }

    #[test]
    fn schema_builds_and_cron_reads_like_node() {
        LazyLock::force(&MANIFEST);
        assert_eq!(cron_problem("1-5/2 0 * * 7"), None);
        let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc();
        let spec = parse_cron("*/15 9 * * 1-5").unwrap();
        assert!(cron_matches(&spec, at("2026-12-18T09:30:00Z"))); // a Friday
        assert!(!cron_matches(&spec, at("2026-12-19T09:30:00Z"))); // Saturday
        assert!(!cron_matches(&spec, at("2026-12-18T09:31:00Z")));
        let either = parse_cron("0 0 1 * 7").unwrap();
        assert!(cron_matches(&either, at("2026-12-20T00:00:00Z"))); // a Sunday, not the 1st
        assert!(cron_matches(&either, at("2027-01-01T00:00:00Z"))); // the 1st, a Friday
        assert_eq!(
            cron_problem("*/0 * * * *").as_deref(),
            Some("minute: a step is at least 1")
        );
        assert_eq!(format_store_bytes(20 * 1024 * 1024), "20 MB");
        assert_eq!(
            api_version_problem("1.4.0").as_deref(),
            Some("apiVersion 1.4.0 is newer than this host (1.3.0); update Octipus")
        );
    }
}
