//! The Zod 4 schemas of the host-bound settings routes, as far as they parse
//! owner input: `executionEnvironmentSchema`, `executionEnvironmentsSchema`
//! (src/shared/execution-environment.ts) and `companionMaintenanceSchema`
//! (src/shared/companion-maintenance.ts).
//!
//! A parse gives Zod's output (defaults filled, shape key order) or its
//! issues, in Zod's order and with its key order, so `error.message`
//! (`JSON.stringify(issues, null, 2)`) is the same text. Zod 4.6 rules
//! followed here:
//!
//! - a check without `when` (refinements, string formats, number bounds) is
//!   skipped once an issue that does not continue exists; length checks have
//!   `when` and still run, unless an issue explicitly stopped the value;
//! - `invalid_type`, `invalid_value` and `unrecognized_keys` do not continue;
//!   length, bound and string-format (`invalid_format`) issues and
//!   refinements do, so a refine still runs after a failed regex;
//! - an array longer than its `max` fails that check alone, before any
//!   element is parsed, and stops;
//! - an object's (super)refinement runs only when nothing above aborted.
//!
//! Replayed against Node in `contract/fixtures/host-settings-validation.json`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
const UUID_PATTERN: &str = "/^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/";

static UUID: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new("^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$").ok()
});

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flow {
    Continue,
    Abort,
    /// `continue: false`: even checks with `when` skip.
    Stop,
}

/// One Zod issue: the keys before `path`, the path, the keys after it.
#[derive(Clone, Debug)]
pub(crate) struct Issue {
    head: Vec<(&'static str, Value)>,
    path: Vec<Value>,
    tail: Vec<(&'static str, Value)>,
    flow: Flow,
}

impl Issue {
    fn new(head: Vec<(&'static str, Value)>, message: String, flow: Flow) -> Self {
        Self {
            head,
            path: vec![],
            tail: vec![("message", Value::from(message))],
            flow,
        }
    }

    /// `issue.path`.
    pub(crate) fn path(&self) -> &[Value] {
        &self.path
    }

    /// The issue object as `JSON.stringify` writes it.
    fn json(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in &self.head {
            m.insert((*k).to_owned(), v.clone());
        }
        m.insert("path".into(), Value::Array(self.path.clone()));
        for (k, v) in &self.tail {
            m.insert((*k).to_owned(), v.clone());
        }
        Value::Object(m)
    }
}

/// Zod's `error.message`: the issues, pretty-printed.
pub(crate) fn message(issues: &[Issue]) -> String {
    let all = Value::Array(issues.iter().map(Issue::json).collect());
    serde_json::to_string_pretty(&all).unwrap_or_default()
}

/// The issues as the Companion routes answer them:
/// `{ path: issue.path.join('.'), message }` each.
pub(crate) fn details(issues: &[Issue]) -> Value {
    Value::Array(
        issues
            .iter()
            .map(|i| {
                let path: Vec<String> = i
                    .path
                    .iter()
                    .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned))
                    .collect();
                let message = i
                    .head
                    .iter()
                    .chain(&i.tail)
                    .find(|(k, _)| *k == "message")
                    .map_or(Value::Null, |(_, m)| m.clone());
                json!({ "path": path.join("."), "message": message })
            })
            .collect(),
    )
}

/// Each issue's `message`, in order (`issues.map((i) => i.message)`).
pub(crate) fn messages(issues: &[Issue]) -> Vec<String> {
    issues
        .iter()
        .filter_map(|i| {
            i.head
                .iter()
                .chain(&i.tail)
                .find(|(k, _)| *k == "message")
                .and_then(|(_, m)| m.as_str().map(str::to_owned))
        })
        .collect()
}

/// The issues as JSON values (tests).
#[cfg(test)]
pub(crate) fn issues_json(issues: &[Issue]) -> Value {
    Value::Array(issues.iter().map(Issue::json).collect())
}

/// Zod's payload: the value (partial when issues exist, `None` for
/// `undefined`) and the issues.
pub(crate) struct Parsed {
    value: Option<Value>,
    issues: Vec<Issue>,
}

impl Parsed {
    pub(crate) fn ok(value: Value) -> Self {
        Self {
            value: Some(value),
            issues: vec![],
        }
    }

    fn fail(input: Option<&Value>, issue: Issue) -> Self {
        Self {
            value: input.cloned(),
            issues: vec![issue],
        }
    }

    fn of(value: Value, issues: Vec<Issue>) -> Self {
        Self {
            value: Some(value),
            issues,
        }
    }

    /// `safeParse`: the output, or the issues.
    pub(crate) fn result(self) -> Result<Value, Vec<Issue>> {
        if self.issues.is_empty() {
            Ok(self.value.unwrap_or(Value::Null))
        } else {
            Err(self.issues)
        }
    }
}

fn aborted(issues: &[Issue]) -> bool {
    issues.iter().any(|i| i.flow != Flow::Continue)
}

fn stopped(issues: &[Issue]) -> bool {
    issues.iter().any(|i| i.flow == Flow::Stop)
}

fn prefix(issues: Vec<Issue>, key: Value) -> impl Iterator<Item = Issue> {
    issues.into_iter().map(move |mut i| {
        i.path.insert(0, key.clone());
        i
    })
}

fn received(v: Option<&Value>) -> &'static str {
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

fn invalid_type(expected: &str, v: Option<&Value>) -> Issue {
    Issue::new(
        vec![
            ("expected", expected.into()),
            ("code", "invalid_type".into()),
        ],
        format!(
            "Invalid input: expected {expected}, received {}",
            received(v)
        ),
        Flow::Abort,
    )
}

fn size_issue(origin: &str, small: bool, bound: usize, unit: &str) -> Issue {
    let (code, key, op, word) = if small {
        ("too_small", "minimum", ">=", "Too small")
    } else {
        ("too_big", "maximum", "<=", "Too big")
    };
    let text = if origin == "number" {
        format!("{word}: expected number to be {op}{bound}")
    } else {
        format!("{word}: expected {origin} to have {op}{bound} {unit}")
    };
    Issue::new(
        vec![
            ("origin", origin.into()),
            ("code", code.into()),
            (key, bound.into()),
            ("inclusive", true.into()),
        ],
        text,
        Flow::Continue,
    )
}

pub(crate) fn custom(message: &str) -> Issue {
    Issue::new(
        vec![("code", "custom".into())],
        message.into(),
        Flow::Continue,
    )
}

/// `ctx.addIssue({ code, message, path })` of a `superRefine`.
fn added(message: &str, path: &[&str]) -> Issue {
    Issue {
        head: vec![("code", "custom".into()), ("message", message.into())],
        path: path.iter().map(|p| Value::from(*p)).collect(),
        tail: vec![],
        flow: Flow::Continue,
    }
}

fn format_issue(format: &str, extra: (&'static str, Value), message: String) -> Issue {
    Issue::new(
        vec![
            ("origin", "string".into()),
            ("code", "invalid_format".into()),
            ("format", format.into()),
            extra,
        ],
        message,
        Flow::Continue,
    )
}

/// JavaScript `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// A string check, in schema order.
pub(crate) enum S {
    Trim,
    Min(usize),
    Max(usize),
    Regex(&'static LazyLock<Option<Regex>>, &'static str),
    /// `.regex(re, message)`: a regex check with its own message.
    RegexMessage(&'static LazyLock<Option<Regex>>, &'static str, &'static str),
    StartsWith(&'static str),
    Uuid,
    /// `.url()`: `URL.canParse` of the trimmed value, which becomes the
    /// value (tabs and line breaks removed) when it parses.
    Url,
    Refine(fn(&str) -> bool, &'static str),
}

pub(crate) fn string(v: Option<&Value>, checks: &[S]) -> Parsed {
    let Some(Value::String(raw)) = v else {
        return Parsed::fail(v, invalid_type("string", v));
    };
    let mut s = raw.clone();
    let mut issues: Vec<Issue> = vec![];
    for check in checks {
        match check {
            S::Trim => js_trim(&s.clone()).clone_into(&mut s),
            S::Min(n) if !stopped(&issues) && js_len(&s) < *n => {
                issues.push(size_issue("string", true, *n, "characters"));
            }
            S::Max(n) if !stopped(&issues) && js_len(&s) > *n => {
                issues.push(size_issue("string", false, *n, "characters"));
            }
            S::Min(_) | S::Max(_) => {}
            _ if aborted(&issues) => {}
            S::Regex(re, pattern) => {
                if !re.as_ref().is_some_and(|r| r.is_match(&s)) {
                    issues.push(format_issue(
                        "regex",
                        ("pattern", (*pattern).into()),
                        format!("Invalid string: must match pattern {pattern}"),
                    ));
                }
            }
            S::RegexMessage(re, pattern, message) => {
                if !re.as_ref().is_some_and(|r| r.is_match(&s)) {
                    issues.push(format_issue(
                        "regex",
                        ("pattern", (*pattern).into()),
                        (*message).to_owned(),
                    ));
                }
            }
            S::StartsWith(p) => {
                if !s.starts_with(p) {
                    issues.push(format_issue(
                        "starts_with",
                        ("prefix", (*p).into()),
                        format!("Invalid string: must start with \"{p}\""),
                    ));
                }
            }
            S::Uuid => {
                if !UUID.as_ref().is_some_and(|r| r.is_match(&s)) {
                    issues.push(format_issue(
                        "uuid",
                        ("pattern", UUID_PATTERN.into()),
                        "Invalid UUID".into(),
                    ));
                }
            }
            S::Url => {
                let trimmed = js_trim(&s);
                if url::Url::parse(trimmed).is_ok() {
                    s = trimmed.replace(['\t', '\n', '\r'], "");
                } else {
                    issues.push(Issue::new(
                        vec![
                            ("origin", "string".into()),
                            ("code", "invalid_format".into()),
                            ("format", "url".into()),
                        ],
                        "Invalid URL".into(),
                        Flow::Continue,
                    ));
                }
            }
            S::Refine(ok, msg) => {
                if !ok(&s) {
                    issues.push(custom(msg));
                }
            }
        }
    }
    Parsed::of(Value::String(s), issues)
}

/// `z.number().int()` with optional `.min()` / `.max()`.
pub(crate) fn int(v: Option<&Value>, min: Option<f64>, max: Option<f64>) -> Parsed {
    let Some(n) = v.and_then(Value::as_f64) else {
        return Parsed::fail(v, invalid_type("number", v));
    };
    let mut issues: Vec<Issue> = vec![];
    let safe = |small: bool| {
        let (code, key, op, word, bound) = if small {
            ("too_small", "minimum", ">=", "Too small", -MAX_SAFE)
        } else {
            ("too_big", "maximum", "<=", "Too big", MAX_SAFE)
        };
        #[allow(clippy::cast_possible_truncation)]
        let bound = bound as i64;
        Issue::new(
            vec![
                ("code", code.into()),
                (key, bound.into()),
                (
                    "note",
                    "Integers must be within the safe integer range.".into(),
                ),
                ("origin", "int".into()),
                ("inclusive", true.into()),
            ],
            format!("{word}: expected int to be {op}{bound}"),
            Flow::Continue,
        )
    };
    if n.fract() != 0.0 {
        issues.push(Issue::new(
            vec![
                ("expected", "int".into()),
                ("format", "safeint".into()),
                ("code", "invalid_type".into()),
            ],
            "Invalid input: expected int, received number".into(),
            Flow::Abort,
        ));
    } else if n > MAX_SAFE {
        issues.push(safe(false));
    } else if n < -MAX_SAFE {
        issues.push(safe(true));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    if let Some(m) = min.filter(|m| !aborted(&issues) && n < *m) {
        issues.push(size_issue("number", true, m as usize, ""));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    if let Some(m) = max.filter(|m| !aborted(&issues) && n > *m) {
        issues.push(size_issue("number", false, m as usize, ""));
    }
    Parsed::of(v.cloned().unwrap_or(Value::Null), issues)
}

/// `z.number().min(min).max(max)` with integral bounds.
pub(crate) fn number(v: Option<&Value>, min: usize, max: usize) -> Parsed {
    let Some(n) = v.and_then(Value::as_f64) else {
        return Parsed::fail(v, invalid_type("number", v));
    };
    let mut issues = vec![];
    #[allow(clippy::cast_precision_loss)]
    if n < min as f64 {
        issues.push(size_issue("number", true, min, ""));
    }
    #[allow(clippy::cast_precision_loss)]
    if n > max as f64 {
        issues.push(size_issue("number", false, max, ""));
    }
    Parsed::of(v.cloned().unwrap_or(Value::Null), issues)
}

pub(crate) fn boolean(v: Option<&Value>) -> Parsed {
    match v {
        Some(Value::Bool(b)) => Parsed::ok(Value::Bool(*b)),
        _ => Parsed::fail(v, invalid_type("boolean", v)),
    }
}

pub(crate) fn enumeration(v: Option<&Value>, values: &[&str]) -> Parsed {
    match v {
        Some(Value::String(s)) if values.contains(&s.as_str()) => {
            Parsed::ok(Value::String(s.clone()))
        }
        _ => {
            let shown: Vec<String> = values.iter().map(|x| format!("\"{x}\"")).collect();
            Parsed::fail(
                v,
                Issue::new(
                    vec![("code", "invalid_value".into()), ("values", json!(values))],
                    format!("Invalid option: expected one of {}", shown.join("|")),
                    Flow::Abort,
                ),
            )
        }
    }
}

/// `z.array(element).min(min).max(max)` (bounds optional), then the array's
/// refinement (run only when nothing aborted).
pub(crate) fn array(
    v: Option<&Value>,
    min: Option<usize>,
    max: Option<usize>,
    element: impl Fn(Option<&Value>) -> Parsed,
    refine: impl Fn(&[Value]) -> Vec<Issue>,
) -> Parsed {
    let Some(Value::Array(items)) = v else {
        return Parsed::fail(v, invalid_type("array", v));
    };
    if let Some(m) = max.filter(|m| items.len() > *m) {
        let mut issue = size_issue("array", false, m, "items");
        issue.flow = Flow::Stop;
        return Parsed::fail(v, issue);
    }
    let mut out = vec![];
    let mut issues = vec![];
    for (i, item) in items.iter().enumerate() {
        let r = element(Some(item));
        issues.extend(prefix(r.issues, i.into()));
        out.push(r.value.unwrap_or(Value::Null));
    }
    if let Some(m) = min.filter(|m| items.len() < *m) {
        issues.push(size_issue("array", true, m, "items"));
    }
    if !aborted(&issues) {
        issues.extend(refine(&out));
    }
    Parsed::of(Value::Array(out), issues)
}

pub(crate) fn no_refine(_: &[Value]) -> Vec<Issue> {
    vec![]
}

/// A field of a strict object: required, or defaulted when absent.
pub(crate) enum Field {
    Required(fn(Option<&Value>) -> Parsed),
    Default(fn(Option<&Value>) -> Parsed, fn() -> Value),
    Optional(fn(Option<&Value>) -> Parsed),
}

/// `z.object(shape).strict()`, then `refine` on the output when nothing aborted.
pub(crate) fn object(
    v: Option<&Value>,
    shape: &[(&'static str, Field)],
    refine: impl Fn(&Map<String, Value>) -> Vec<Issue>,
) -> Parsed {
    let Some(Value::Object(input)) = v else {
        return Parsed::fail(v, invalid_type("object", v));
    };
    let mut out = Map::new();
    let mut issues = vec![];
    for (key, field) in shape {
        let given = input.get(*key);
        let parsed = match (field, given) {
            (Field::Default(_, default), None) => Parsed::ok(default()),
            (Field::Optional(_), None) => continue,
            (Field::Required(f) | Field::Default(f, _) | Field::Optional(f), _) => f(given),
        };
        issues.extend(prefix(parsed.issues, (*key).into()));
        if let Some(x) = parsed.value {
            out.insert((*key).to_owned(), x);
        }
    }
    let unknown: Vec<&String> = input
        .keys()
        .filter(|k| !shape.iter().any(|(s, _)| s == k))
        .collect();
    if !unknown.is_empty() {
        let listed: Vec<String> = unknown.iter().map(|k| format!("\"{k}\"")).collect();
        let text = if unknown.len() == 1 {
            format!("Unrecognized key: {}", listed.join(", "))
        } else {
            format!("Unrecognized keys: {}", listed.join(", "))
        };
        issues.push(Issue::new(
            vec![
                ("code", "unrecognized_keys".into()),
                ("keys", json!(unknown)),
            ],
            text,
            // Zod 4.6: it describes the input's shape and never aborts.
            Flow::Continue,
        ));
    }
    if !aborted(&issues) {
        issues.extend(refine(&out));
    }
    Parsed::of(Value::Object(out), issues)
}

/// `z.object(shape)` (not strict): unknown keys are dropped.
pub(crate) fn loose_object(
    v: Option<&Value>,
    shape: &[(&'static str, Field)],
    refine: impl Fn(&Map<String, Value>) -> Vec<Issue>,
) -> Parsed {
    match v {
        Some(Value::Object(m)) => {
            let known: Map<String, Value> = m
                .iter()
                .filter(|(k, _)| shape.iter().any(|(s, _)| s == k))
                .map(|(k, x)| (k.clone(), x.clone()))
                .collect();
            object(Some(&Value::Object(known)), shape, refine)
        }
        _ => object(v, shape, refine),
    }
}

/// `z.record(z.string().regex(..), value)`, then `refine` on the output when
/// nothing aborted. A key that fails is `invalid_key` and its value unread.
pub(crate) fn record(
    v: Option<&Value>,
    key_ok: fn(&str) -> bool,
    value: fn(Option<&Value>) -> Parsed,
    refine: impl Fn(&Map<String, Value>) -> Vec<Issue>,
) -> Parsed {
    let Some(Value::Object(input)) = v else {
        return Parsed::fail(v, invalid_type("record", v));
    };
    let mut out = Map::new();
    let mut issues = vec![];
    for (key, x) in input {
        if !key_ok(key) {
            let mut issue = Issue::new(
                vec![("code", "invalid_key".into()), ("origin", "record".into())],
                "Invalid key in record".into(),
                Flow::Abort,
            );
            issue.path = vec![key.as_str().into()];
            issues.push(issue);
            continue;
        }
        let parsed = value(Some(x));
        issues.extend(prefix(parsed.issues, key.as_str().into()));
        out.insert(key.clone(), parsed.value.unwrap_or(Value::Null));
    }
    if !aborted(&issues) {
        issues.extend(refine(&out));
    }
    Parsed::of(Value::Object(out), issues)
}

/// `z.union(options)`: the first option without issues; else the only option
/// whose issues all continue; else `invalid_union`.
pub(crate) fn union(v: Option<&Value>, options: &[fn(Option<&Value>) -> Parsed]) -> Parsed {
    let mut results = vec![];
    for option in options {
        let r = option(v);
        if r.issues.is_empty() {
            return r;
        }
        results.push(r);
    }
    let mut open: Vec<Parsed> = results
        .into_iter()
        .filter(|r| !aborted(&r.issues))
        .collect();
    if open.len() == 1 {
        return open.remove(0);
    }
    Parsed::fail(
        v,
        Issue::new(
            vec![("code", "invalid_union".into())],
            "Invalid input".into(),
            Flow::Abort,
        ),
    )
}

fn s<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn b(m: &Map<String, Value>, k: &str) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or_default()
}

// ── execution environments ───────────────────────────────────────────────

static ID: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-zA-Z0-9][a-zA-Z0-9_-]{0,79}$").ok());
static VARIABLE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new("^[A-Z][A-Z0-9_]*$").ok());
static CONTROL_VARIABLE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new("^(?:HOME|USERPROFILE|PATH|SHELL|ENV|BASH_ENV|NODE_OPTIONS|PYTHONPATH|LD_.*|DYLD_.*|GIT_CONFIG.*|SSH_AUTH_SOCK|OCTIPUS_.*|CODEX_HOME|CLAUDE_CONFIG_DIR|MASTER_KEY|JWT_SECRET|SESSION_SECRET|DATABASE_URL)$").ok()
});
static SSH_HOST: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-zA-Z0-9][a-zA-Z0-9.:-]*$").ok());
static SSH_USER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$").ok());

/// `/^(\/|[A-Za-z]:[\\/])/.test(value) && !/[\x00-\x1f]/.test(value)`.
fn absolute_directory(v: &str) -> bool {
    let b = v.as_bytes();
    let rooted = b.first() == Some(&b'/')
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'));
    rooted && !v.chars().any(|c| c < '\u{20}')
}

fn directory(v: Option<&Value>) -> Parsed {
    string(
        v,
        &[
            S::Min(1),
            S::Refine(absolute_directory, "Choose an absolute directory"),
        ],
    )
}

fn credential(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            (
                "variable",
                Field::Required(|v| {
                    string(
                        v,
                        &[
                            S::Regex(&VARIABLE, "/^[A-Z][A-Z0-9_]*$/"),
                            S::Refine(
                                |n| !CONTROL_VARIABLE.as_ref().is_some_and(|r| r.is_match(n)),
                                "Choose a credential variable, not a runtime control variable",
                            ),
                        ],
                    )
                }),
            ),
            (
                "secret",
                Field::Required(|v| string(v, &[S::Min(1), S::Max(200)])),
            ),
        ],
        |_| vec![],
    )
}

fn ssh(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            (
                "host",
                Field::Required(|v| {
                    string(v, &[S::Regex(&SSH_HOST, "/^[a-zA-Z0-9][a-zA-Z0-9.:-]*$/")])
                }),
            ),
            (
                "user",
                Field::Required(|v| {
                    string(v, &[S::Regex(&SSH_USER, "/^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$/")])
                }),
            ),
            (
                "port",
                Field::Default(|v| int(v, Some(1.0), Some(65535.0)), || 22.into()),
            ),
        ],
        |_| vec![],
    )
}

fn environment_rules(m: &Map<String, Value>) -> Vec<Issue> {
    let mut out = vec![];
    let creds = m
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let names: Vec<&str> = creds
        .iter()
        .map(|c| {
            c.get("variable")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect();
    if names
        .iter()
        .enumerate()
        .any(|(i, n)| names[..i].contains(n))
    {
        out.push(added(
            "Credential variable names must be unique",
            &["credentials"],
        ));
    }
    let backend = s(m, "backend");
    let roots = m
        .get("roots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if backend == "ssh"
        && roots
            .iter()
            .any(|r| !r.as_str().unwrap_or_default().starts_with('/'))
    {
        out.push(added(
            "SSH execution requires absolute POSIX paths on a Linux/macOS host",
            &["roots"],
        ));
    }
    if backend == "ssh" && !m.contains_key("ssh") {
        out.push(added(
            "Remote execution needs an SSH host and account",
            &["ssh"],
        ));
    }
    let authority = s(m, "authority");
    if authority == "account"
        && (backend == "sandbox" || (backend == "host" && !b(m, "hostIdentity")))
    {
        out.push(added(
            "Account authority requires trusted host identity or a remote account",
            &["authority"],
        ));
    }
    if b(m, "pipelineAutonomy") && (authority != "account" || s(m, "background") != "automatic") {
        out.push(added(
            "Pipeline autonomy requires account authority and automatic background work",
            &["pipelineAutonomy"],
        ));
    }
    if backend != "host" && b(m, "hostIdentity") {
        out.push(added(
            "Only a trusted host environment can use the host account identity",
            &["hostIdentity"],
        ));
    }
    if backend == "ssh" && b(m, "hostServices") {
        out.push(added(
            "Remote services belong to the remote account, not hostServices",
            &["hostServices"],
        ));
    }
    out
}

/// `executionEnvironmentSchema.parse`.
pub(crate) fn environment(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    environment_parse(v).result()
}

fn environment_parse(v: Option<&Value>) -> Parsed {
    let f = || Value::Bool(false);
    object(
        v,
        &[
            (
                "id",
                Field::Required(|v| {
                    string(v, &[S::Regex(&ID, "/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,79}$/")])
                }),
            ),
            (
                "revision",
                Field::Default(|v| int(v, Some(0.0), None), || 0.into()),
            ),
            (
                "name",
                Field::Required(|v| string(v, &[S::Trim, S::Min(1), S::Max(120)])),
            ),
            ("userId", Field::Required(|v| string(v, &[S::Uuid]))),
            (
                "workspaceId",
                Field::Default(
                    |v| match v {
                        Some(Value::Null) => Parsed::ok(Value::Null),
                        _ => string(v, &[S::Uuid]),
                    },
                    || Value::Null,
                ),
            ),
            ("enabled", Field::Default(boolean, || Value::Bool(true))),
            ("isDefault", Field::Default(boolean, f)),
            (
                "backend",
                Field::Required(|v| enumeration(v, &["host", "sandbox", "ssh"])),
            ),
            (
                "installedPrograms",
                Field::Default(
                    |v| enumeration(v, &["approved", "all"]),
                    || "approved".into(),
                ),
            ),
            (
                "pathDirectories",
                Field::Default(
                    |v| array(v, None, Some(50), directory, no_refine),
                    || json!([]),
                ),
            ),
            (
                "authority",
                Field::Default(|v| enumeration(v, &["tools", "account"]), || "tools".into()),
            ),
            ("pipelineAutonomy", Field::Default(boolean, f)),
            (
                "roots",
                Field::Required(|v| array(v, Some(1), Some(50), directory, no_refine)),
            ),
            (
                "credentials",
                Field::Default(
                    |v| array(v, None, Some(50), credential, no_refine),
                    || json!([]),
                ),
            ),
            ("network", Field::Default(boolean, f)),
            ("hostIdentity", Field::Default(boolean, f)),
            ("hostServices", Field::Default(boolean, f)),
            (
                "approval",
                Field::Default(|v| enumeration(v, &["ask", "automatic"]), || "ask".into()),
            ),
            (
                "background",
                Field::Default(
                    |v| enumeration(v, &["ask", "automatic", "deny"]),
                    || "ask".into(),
                ),
            ),
            ("allowDataTransfer", Field::Default(boolean, f)),
            ("ssh", Field::Optional(ssh)),
        ],
        environment_rules,
    )
}

/// `executionEnvironmentsSchema.parse`.
pub(crate) fn environments(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    array(v, None, Some(200), environment_parse, |entries| {
        let mut out = vec![];
        let ids: Vec<&str> = entries
            .iter()
            .map(|e| e.get("id").and_then(Value::as_str).unwrap_or_default())
            .collect();
        if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
            out.push(added("Environment IDs must be unique", &[]));
        }
        let defaults: Vec<String> = entries
            .iter()
            .filter_map(Value::as_object)
            .filter(|e| b(e, "enabled") && b(e, "isDefault"))
            .map(|e| {
                format!(
                    "{}:{}",
                    s(e, "userId"),
                    e.get("workspaceId").and_then(Value::as_str).unwrap_or("*")
                )
            })
            .collect();
        if defaults
            .iter()
            .enumerate()
            .any(|(i, d)| defaults[..i].contains(d))
        {
            out.push(added(
                "Choose one default environment per account/workspace",
                &[],
            ));
        }
        out
    })
    .result()
}

// ── companion maintenance ────────────────────────────────────────────────

/// `companionMaintenanceSchema.parse`.
pub(crate) fn companion(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    let f = || Value::Bool(false);
    object(
        v,
        &[
            ("enabled", Field::Default(boolean, f)),
            (
                "userId",
                Field::Default(
                    |v| match v {
                        Some(Value::Null) => Parsed::ok(Value::Null),
                        _ => string(v, &[S::Uuid]),
                    },
                    || Value::Null,
                ),
            ),
            (
                "roots",
                Field::Default(
                    |v| {
                        array(
                            v,
                            None,
                            Some(30),
                            |e| string(e, &[S::StartsWith("/"), S::Max(2000)]),
                            no_refine,
                        )
                    },
                    || json!([]),
                ),
            ),
            ("hostServices", Field::Default(boolean, f)),
            ("sshAgent", Field::Default(boolean, f)),
            ("allowActivation", Field::Default(boolean, f)),
            (
                "interruptionPolicy",
                Field::Default(|v| enumeration(v, &["wait", "interrupt"]), || "wait".into()),
            ),
        ],
        |m| {
            let owned = m
                .get("userId")
                .is_some_and(|u| u.as_str().is_some_and(|u| !u.is_empty()));
            let roots = m
                .get("roots")
                .and_then(Value::as_array)
                .is_some_and(|r| !r.is_empty());
            if b(m, "enabled") && !(owned && roots) {
                vec![custom(
                    "Choose an owner and at least one maintenance directory",
                )]
            } else {
                vec![]
            }
        },
    )
    .result()
}

// ── CLI runtimes ─────────────────────────────────────────────────────────

static CLI_NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-zA-Z0-9][a-zA-Z0-9._+-]*$").ok());
static NO_CONTROL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[^\x00-\x1f]+$").ok());

fn cli_path(v: Option<&Value>) -> Parsed {
    string(
        v,
        &[
            S::StartsWith("/"),
            S::Regex(&NO_CONTROL, r"/^[^\x00-\x1f]+$/"),
        ],
    )
}

/// The boot schema of `security.cliRuntimes`.
pub(crate) fn cli_runtimes(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    array(
        v,
        None,
        Some(200),
        |e| {
            object(
                e,
                &[
                    (
                        "name",
                        Field::Required(|v| {
                            string(v, &[S::Regex(&CLI_NAME, "/^[a-zA-Z0-9][a-zA-Z0-9._+-]*$/")])
                        }),
                    ),
                    ("path", Field::Required(cli_path)),
                    ("resolvedPath", Field::Required(cli_path)),
                ],
                |_| vec![],
            )
        },
        |entries| {
            let names: Vec<&str> = entries
                .iter()
                .map(|e| e.get("name").and_then(Value::as_str).unwrap_or_default())
                .collect();
            if names
                .iter()
                .enumerate()
                .any(|(i, n)| names[..i].contains(n))
            {
                vec![custom("CLI names must be unique")]
            } else {
                vec![]
            }
        },
    )
    .result()
}

// ── boot schemas of other settings (src/config/schema.ts) ────────────────

/// The boot schema (src/config/schema.ts) of a JSON or URL setting Rust
/// reproduces, as `validateSettingValue` runs it; `None` for other keys.
/// Replayed against Node in `contract/fixtures/settings-validation.json`.
pub(crate) fn boot_schema(key: &str, v: &Value) -> Option<Result<Value, Vec<Issue>>> {
    let v = Some(v);
    let parsed = match key {
        "litellm.proxyUrl" => union(
            v,
            &[
                |v| string(v, &[S::Url]),
                |v| match v {
                    Some(Value::String(s)) if s.is_empty() => Parsed::ok("".into()),
                    _ => Parsed::fail(
                        v,
                        Issue::new(
                            vec![("code", "invalid_value".into())],
                            "Invalid input: expected \"\"".into(),
                            Flow::Abort,
                        ),
                    ),
                },
            ],
        ),
        "ollama.url" | "n8n.url" => string(v, &[S::Url]),
        "agent.evidenceHooks" => evidence_hooks(v),
        "skills.registries" => skill_registries(v),
        "security.companionMaintenance" => return Some(companion(v)),
        "security.cliRuntimes" => return Some(cli_runtimes(v)),
        "security.cliKubeconfigs" => kubeconfigs(v),
        "security.egressPolicy" => egress_policy(v),
        "plugins.trustedPublishers" => trusted_publishers(v),
        "plugins.registries" => plugin_registries(v),
        "plugins.marketplace" => union(v, &[boolean, marketplace]),
        _ => return None,
    };
    Some(parsed.result())
}

static HOOK_NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,39}$").ok());

fn one_line(v: &str) -> bool {
    !v.chars().any(|c| c < '\u{20}')
}

/// `evidenceHooksSchema` (src/shared/evidence-hooks.ts).
fn evidence_hooks(v: Option<&Value>) -> Parsed {
    const MAX_TOTAL_MS: f64 = 1_800_000.0;
    array(
        v,
        None,
        Some(50),
        |e| {
            object(
                e,
                &[
                    (
                        "name",
                        Field::Required(|v| {
                            string(
                                v,
                                &[S::RegexMessage(
                                    &HOOK_NAME,
                                    "/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,39}$/",
                                    "Use a short name such as \"test\" or \"build\"",
                                )],
                            )
                        }),
                    ),
                    (
                        "command",
                        Field::Required(|v| {
                            string(
                                v,
                                &[
                                    S::Trim,
                                    S::Min(1),
                                    S::Max(500),
                                    S::Refine(one_line, "A hook command is one line"),
                                ],
                            )
                        }),
                    ),
                    (
                        "root",
                        Field::Required(|v| {
                            string(
                                v,
                                &[
                                    S::Min(1),
                                    S::Refine(
                                        absolute_directory,
                                        "Choose an absolute project directory",
                                    ),
                                ],
                            )
                        }),
                    ),
                    (
                        "timeoutMs",
                        Field::Default(
                            |v| int(v, Some(1000.0), Some(600_000.0)),
                            || 120_000.into(),
                        ),
                    ),
                ],
                |_| vec![],
            )
        },
        |hooks| {
            let keys: Vec<(&str, &str)> = hooks
                .iter()
                .map(|h| (s_of(h, "root"), s_of(h, "name")))
                .collect();
            let mut issues = vec![];
            if keys.iter().enumerate().any(|(i, k)| keys[..i].contains(k)) {
                issues.push(custom("Hook names must be unique within a project folder"));
            }
            let total: f64 = hooks
                .iter()
                .filter_map(|h| h.get("timeoutMs").and_then(Value::as_f64))
                .sum();
            if total > MAX_TOTAL_MS {
                issues.push(custom(&format!(
                    "The hooks' timeouts add up to {}ms; all hooks together may take at most 1800000ms (30 minutes)",
                    octipus_models::js::number_to_string(total)
                )));
            }
            issues
        },
    )
}

fn s_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn https(v: &str) -> bool {
    v.starts_with("https://")
}

fn registry_url(v: Option<&Value>) -> Parsed {
    string(
        v,
        &[
            S::Url,
            S::Max(2000),
            S::Refine(https, "a registry is reached over https"),
        ],
    )
}

fn name_100(v: Option<&Value>) -> Parsed {
    string(v, &[S::Min(1), S::Max(100)])
}

/// The first entry whose name repeats one before it (`same` compares).
fn repeated_name(list: &[Value], same: fn(&str, &str) -> bool) -> Vec<Issue> {
    let names: Vec<&str> = list.iter().map(|r| s_of(r, "name")).collect();
    names
        .iter()
        .enumerate()
        .filter(|(i, n)| names[..*i].iter().any(|m| same(m, n)))
        .map(|(_, n)| {
            custom(&format!(
                "the registry name \"{n}\" is used twice; registry names are unique"
            ))
        })
        .collect()
}

/// `skills.registries`.
fn skill_registries(v: Option<&Value>) -> Parsed {
    array(
        v,
        None,
        Some(20),
        |e| {
            object(
                e,
                &[
                    (
                        "name",
                        Field::Required(|v| {
                            string(
                                v,
                                &[
                                    S::Min(1),
                                    S::Max(100),
                                    S::Refine(
                                        |n| {
                                            !n.chars().any(|c| c < '\u{20}' || c == '\u{7f}')
                                                && js_trim(n) == n
                                        },
                                        "one line, no surrounding spaces",
                                    ),
                                ],
                            )
                        }),
                    ),
                    ("url", Field::Required(registry_url)),
                    (
                        "publishers",
                        Field::Default(
                            |v| array(v, None, Some(20), name_100, no_refine),
                            || json!([]),
                        ),
                    ),
                ],
                |_| vec![],
            )
        },
        // JavaScript `toLowerCase`: full Unicode lowering, as Rust's.
        |list| repeated_name(list, |a, b| a.to_lowercase() == b.to_lowercase()),
    )
}

/// `plugins.registries`.
fn plugin_registries(v: Option<&Value>) -> Parsed {
    array(
        v,
        None,
        None,
        |e| {
            loose_object(
                e,
                &[
                    (
                        "name",
                        Field::Required(|v| {
                            string(
                                v,
                                &[
                                    S::Min(1),
                                    S::Max(100),
                                    S::Refine(
                                        |n| js_trim(n).to_lowercase() != "marketplace",
                                        "\"marketplace\" is reserved for the built-in Octipus marketplace; name the registry otherwise",
                                    ),
                                ],
                            )
                        }),
                    ),
                    ("url", Field::Required(registry_url)),
                    ("publisher", Field::Optional(name_100)),
                ],
                |_| vec![],
            )
        },
        |list| repeated_name(list, |a, b| a == b),
    )
}

/// `security.cliKubeconfigs`.
fn kubeconfigs(v: Option<&Value>) -> Parsed {
    array(
        v,
        None,
        Some(200),
        |e| {
            object(
                e,
                &[
                    ("userId", Field::Required(|v| string(v, &[S::Min(1)]))),
                    (
                        "path",
                        Field::Required(|v| string(v, &[S::StartsWith("/")])),
                    ),
                    (
                        "resolvedPath",
                        Field::Required(|v| string(v, &[S::StartsWith("/")])),
                    ),
                    ("context", Field::Required(|v| string(v, &[S::Min(1)]))),
                ],
                |_| vec![],
            )
        },
        no_refine,
    )
}

fn egress_action(v: Option<&Value>) -> Parsed {
    enumeration(v, &["allow", "deny"])
}

/// `egressRuleSchema` (src/shared/egress-policy.ts).
fn egress_rule(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            ("action", Field::Required(egress_action)),
            (
                "host",
                Field::Optional(|v| {
                    let mut p = string(v, &[S::Min(1), S::Max(260)]);
                    if !aborted(&p.issues)
                        && let Some(problem) = p
                            .value
                            .as_ref()
                            .and_then(Value::as_str)
                            .and_then(octipus_tools::egress_policy::host_pattern_problem)
                    {
                        p.issues.push(custom(&problem));
                    }
                    p
                }),
            ),
            (
                "cidr",
                Field::Optional(|v| {
                    string(
                        v,
                        &[S::Refine(
                            octipus_tools::egress_policy::is_cidr,
                            "Use an address range such as 203.0.113.0/24 (an IPv6 range over IPv4-mapped or 6to4 space must lie wholly inside it; prefer the IPv4 range)",
                        )],
                    )
                }),
            ),
            (
                "ports",
                Field::Optional(|v| {
                    array(
                        v,
                        Some(1),
                        Some(64),
                        |p| int(p, Some(1.0), Some(65535.0)),
                        no_refine,
                    )
                }),
            ),
            (
                "schemes",
                Field::Optional(|v| {
                    array(
                        v,
                        Some(1),
                        None,
                        |e| enumeration(e, &["http", "https", "ssh"]),
                        no_refine,
                    )
                }),
            ),
            ("note", Field::Optional(|v| string(v, &[S::Max(200)]))),
        ],
        |m| {
            if m.contains_key("host") == m.contains_key("cidr") {
                vec![custom("A rule names exactly one of host or cidr")]
            } else {
                vec![]
            }
        },
    )
}

fn egress_rules(v: Option<&Value>) -> Parsed {
    array(v, None, Some(500), egress_rule, no_refine)
}

/// `egressScopeSchema`.
fn egress_scope(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            ("default", Field::Optional(egress_action)),
            ("rules", Field::Default(egress_rules, || json!([]))),
        ],
        |_| vec![],
    )
}

static TOOL_KEY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("(?i)^[a-z0-9][a-z0-9:_.-]{0,99}$").ok());
static ROLE_KEY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("(?i)^[a-z0-9][a-z0-9_-]{0,63}$").ok());

fn scopes(v: Option<&Value>, key_ok: fn(&str) -> bool, what: &'static str) -> Parsed {
    record(v, key_ok, egress_scope, |m| {
        if m.len() > 200 {
            vec![custom(&format!("At most 200 {what} entries"))]
        } else {
            vec![]
        }
    })
}

/// `egressPolicySchema`.
fn egress_policy(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            ("default", Field::Default(egress_action, || "allow".into())),
            ("rules", Field::Default(egress_rules, || json!([]))),
            (
                "tools",
                Field::Default(
                    |v| {
                        scopes(
                            v,
                            |k| TOOL_KEY.as_ref().is_some_and(|r| r.is_match(k)),
                            "tool",
                        )
                    },
                    || json!({}),
                ),
            ),
            (
                "roles",
                Field::Default(
                    |v| {
                        scopes(
                            v,
                            |k| ROLE_KEY.as_ref().is_some_and(|r| r.is_match(k)),
                            "role",
                        )
                    },
                    || json!({}),
                ),
            ),
            (
                "requireEnforcement",
                Field::Default(boolean, || false.into()),
            ),
        ],
        |_| vec![],
    )
}

static NOT_AFTER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    // JS `\d` is ASCII only; Rust's is Unicode.
    Regex::new(
        r"^[0-9]{4}-[0-9]{2}-[0-9]{2}(T[0-9]{2}:[0-9]{2}(:[0-9]{2}(\.[0-9]+)?)?(Z|[+-][0-9]{2}:[0-9]{2}))?$",
    )
    .ok()
});

/// The `notAfter` refinement: `new Date(v)` is a time and the date part is
/// a real day of `Date.UTC` (which reads years 0–99 as 1900–1999).
fn real_date(text: &str) -> bool {
    let num = |a: usize, b: usize| {
        text.get(a..b)
            .and_then(|x| x.parse::<u32>().ok())
            .unwrap_or(99)
    };
    let (year, month, day) = (num(0, 4), num(5, 7), num(8, 10));
    // V8's ISO parser: month 1–12, day 1–31, hour up to 24:00, minute and
    // second up to 59, offsets up to 23:59.
    let mut valid = (1..=12).contains(&month) && (1..=31).contains(&day);
    if text.len() > 10 {
        let (hours, minutes) = (num(11, 13), num(14, 16));
        let (seconds, rest) = if text.as_bytes().get(16) == Some(&b':') {
            (num(17, 19), text.get(19..).unwrap_or(""))
        } else {
            (0, text.get(16..).unwrap_or(""))
        };
        let (fraction, zone) = match rest.strip_prefix('.') {
            Some(digits) => digits.split_at(
                digits
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(digits.len()),
            ),
            None => ("", rest),
        };
        let midnight = minutes == 0 && seconds == 0 && fraction.bytes().all(|b| b == b'0');
        valid &= minutes <= 59 && seconds <= 59 && (hours < 24 || (hours == 24 && midnight));
        // No zone: local time, still a valid `Date`.
        if !zone.is_empty() && zone != "Z" {
            let part = |a: usize, b: usize| zone.get(a..b).and_then(|x| x.parse::<u32>().ok());
            valid &= part(1, 3).is_some_and(|h| h <= 23) && part(4, 6).is_some_and(|m| m <= 59);
        }
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    valid && year >= 100 && day <= days
}

/// `plugins.trustedPublishers`.
fn trusted_publishers(v: Option<&Value>) -> Parsed {
    array(
        v,
        None,
        None,
        |e| {
            loose_object(
                e,
                &[
                    ("name", Field::Required(name_100)),
                    (
                        "publicKey",
                        Field::Required(|v| string(v, &[S::Min(1), S::Max(2000)])),
                    ),
                    (
                        "notAfter",
                        Field::Optional(|v| {
                            string(
                                v,
                                &[
                                    S::RegexMessage(
                                        &NOT_AFTER,
                                        r"/^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:\d{2}))?$/",
                                        "an ISO date (YYYY-MM-DD) or date-time with a zone",
                                    ),
                                    S::Refine(real_date, "not a real date"),
                                ],
                            )
                        }),
                    ),
                    ("revoked", Field::Optional(boolean)),
                ],
                |_| vec![],
            )
        },
        no_refine,
    )
}

/// `createPublicKey(pem.trim()).asymmetricKeyType === 'ed25519'` for an
/// armoured SPKI key.
// ponytail: the PEM body is read as base64 of the 44-byte Ed25519 SPKI
// only; OpenSSL also takes encapsulated headers. Parse those if a key
// file ever carries them.
fn ed25519_pem(pem: &str) -> bool {
    use base64::Engine as _;
    const SPKI: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let Some(body) = js_trim(pem)
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|b| b.strip_suffix("-----END PUBLIC KEY-----"))
    else {
        return false;
    };
    if !(body.starts_with('\n') || body.starts_with("\r\n")) {
        return false;
    }
    let compact: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact)
        .is_ok_and(|der| der.len() == 44 && der.starts_with(&SPKI))
}

fn public_key_pem(v: Option<&Value>) -> Parsed {
    string(
        v,
        &[
            S::Min(1),
            S::Max(2000),
            S::Refine(
                ed25519_pem,
                "an Ed25519 public key in PEM (the contents of the .pub file octi plugin keygen writes)",
            ),
        ],
    )
}

/// The object option of `marketplaceConfigSchema`.
fn marketplace(v: Option<&Value>) -> Parsed {
    object(
        v,
        &[
            ("enabled", Field::Default(boolean, || true.into())),
            (
                "url",
                Field::Optional(|v| {
                    string(
                        v,
                        &[
                            S::Url,
                            S::Max(2000),
                            S::Refine(https, "the marketplace is reached over https"),
                            S::Refine(
                                |u| {
                                    !u.contains('#')
                                        && !u.strip_prefix("https://").is_some_and(|r| {
                                            r.split('/').next().is_some_and(|a| a.contains('@'))
                                        })
                                },
                                "no fragment and no credentials in the marketplace URL",
                            ),
                        ],
                    )
                }),
            ),
            (
                "rootKeys",
                Field::Optional(|v| {
                    object(
                        v,
                        &[
                            ("root", Field::Required(public_key_pem)),
                            ("rootBackup", Field::Optional(public_key_pem)),
                        ],
                        |k| match (k.get("root"), k.get("rootBackup")) {
                            (Some(Value::String(r)), Some(Value::String(b)))
                                if js_trim(r) == js_trim(b) =>
                            {
                                vec![custom("the backup root key must differ from the root key")]
                            }
                            _ => vec![],
                        },
                    )
                }),
            ),
        ],
        |_| vec![],
    )
}

/// `SettingsService.update`'s refusal: the first issue's message.
pub(crate) fn setting_error(key: &str, issues: &[Issue]) -> String {
    let message = issues
        .first()
        .and_then(|i| i.head.iter().chain(&i.tail).find(|(k, _)| *k == "message"))
        .and_then(|(_, m)| m.as_str())
        .unwrap_or("invalid value");
    format!("Invalid value for {key}: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str =
        include_str!("../../../../contract/fixtures/host-settings-validation.json");

    /// Non-ASCII digits fail JS's ASCII `\d` and must not panic the refine,
    /// which zod runs after a failed regex too.
    #[test]
    fn not_after_rejects_unicode_digits_without_panicking() {
        let re = NOT_AFTER.as_ref().unwrap();
        for text in [
            "2026-01-01T00:0\u{660}Z",
            "2026-01-01T00:00:0\u{660}Z",
            "\u{662}026-01-01",
        ] {
            assert!(!re.is_match(text), "{text}");
            assert!(!real_date(text), "{text}");
        }
        assert!(re.is_match("2026-01-01T00:00:00Z") && real_date("2026-01-01T00:00:00Z"));
    }

    /// zod 4.6 runs a refine after a failed string format: Node gives both
    /// issues (probed with tsx against src/shared and src/config/schema.ts).
    #[test]
    fn refine_runs_after_failed_format() {
        let env = json!({"id": "e1", "name": "n", "userId": "11111111-1111-4111-8111-111111111111",
            "backend": "host", "roots": ["/a"], "credentials": [{"variable": "LD_x", "secret": "s"}]});
        assert_eq!(
            messages(&environment(Some(&env)).unwrap_err()),
            [
                "Invalid string: must match pattern /^[A-Z][A-Z0-9_]*$/",
                "Choose a credential variable, not a runtime control variable",
            ]
        );
        let key = |not_after: &str| {
            let v = json!([{"name": "n", "publicKey": "k", "notAfter": not_after}]);
            messages(
                &boot_schema("plugins.trustedPublishers", &v)
                    .unwrap()
                    .unwrap_err(),
            )
        };
        let format = "an ISO date (YYYY-MM-DD) or date-time with a zone";
        assert_eq!(key("abc"), [format, "not a real date"]);
        for ok in ["2026-01-01T00:00", "2026-01-01T00:00:05"] {
            assert_eq!(key(ok), [format], "{ok}");
        }
        for bad in ["2026-02-30T00:00", "2026-01-01T25:00", "2026-01-01T00:00+2"] {
            assert_eq!(key(bad), [format, "not a real date"], "{bad}");
        }
    }

    /// Every probe Node ran through the real schemas: the same output, or the
    /// same issues in the same order with the same key order.
    #[test]
    fn replays_node_probes() {
        let probes: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
        assert!(probes.len() > 50);
        for p in &probes {
            let value = p.get("value");
            let got = match p["schema"].as_str().unwrap() {
                "environment" => environment(value),
                "environments" => environments(value),
                "companion" => companion(value),
                other => panic!("unknown schema {other}"),
            };
            let got = match got {
                Ok(out) => json!({ "output": out }),
                Err(issues) => json!({ "issues": issues_json(&issues) }),
            };
            let want = match (p.get("output"), p.get("issues")) {
                (Some(o), _) => json!({ "output": o }),
                (_, Some(i)) => json!({ "issues": i }),
                _ => panic!("probe without result: {p}"),
            };
            assert_eq!(
                got.to_string(),
                want.to_string(),
                "{} {}",
                p["schema"],
                p.get("value").map_or("undefined".into(), Value::to_string)
            );
        }
    }

    #[test]
    fn message_is_pretty_json() {
        let Err(issues) = environment(Some(&json!(5))) else {
            panic!()
        };
        assert_eq!(
            message(&issues),
            "[\n  {\n    \"expected\": \"object\",\n    \"code\": \"invalid_type\",\n    \"path\": [],\n    \"message\": \"Invalid input: expected object, received number\"\n  }\n]"
        );
    }

    fn profile(id: &str) -> Value {
        json!({"id": id, "name": "QA", "userId": "11111111-1111-4111-8111-111111111111",
            "backend": "sandbox", "roots": ["/qa"]})
    }

    #[test]
    fn environment_limits_count_utf16_and_accept_exact_array_bounds() {
        let mut p = profile("a");
        p["id"] = "a".repeat(80).into();
        p["name"] = "😀".repeat(60).into();
        p["roots"] = json!(vec!["/qa"; 50]);
        assert!(environment(Some(&p)).is_ok());
        p["name"] = "😀".repeat(61).into();
        assert!(environment(Some(&p)).is_err());
        p["name"] = "QA".into();
        p["id"] = "a".repeat(81).into();
        assert!(environment(Some(&p)).is_err());
        p["id"] = "a".into();
        p["roots"] = json!(vec!["/qa"; 51]);
        assert!(environment(Some(&p)).is_err());
        p["roots"] = json!([]);
        assert!(environment(Some(&p)).is_err());
        let profiles: Vec<Value> = (0..200).map(|i| profile(&format!("env-{i}"))).collect();
        assert!(environments(Some(&json!(profiles))).is_ok());
        let mut too_many = profiles;
        too_many.push(profile("extra"));
        assert!(environments(Some(&json!(too_many))).is_err());
    }

    #[test]
    fn defaults_are_unique_per_owner_workspace_only_when_enabled() {
        let mut a = profile("a");
        let mut b = profile("b");
        a["isDefault"] = true.into();
        b["isDefault"] = true.into();
        assert!(environments(Some(&json!([a, b]))).is_err());
        b["enabled"] = false.into();
        assert!(environments(Some(&json!([a, b]))).is_ok());
        b["enabled"] = true.into();
        b["workspaceId"] = "22222222-2222-4222-8222-222222222222".into();
        assert!(environments(Some(&json!([a, b]))).is_ok());
        b["workspaceId"] = Value::Null;
        b["userId"] = "22222222-2222-4222-8222-222222222222".into();
        assert!(environments(Some(&json!([a, b]))).is_ok());
        b["id"] = a["id"].clone();
        assert!(environments(Some(&json!([a, b]))).is_err());
    }

    #[test]
    fn benchmark_environment_validation_without_wall_clock_threshold() {
        let p = profile("bench");
        let started = std::time::Instant::now();
        for _ in 0..1000 {
            assert!(environment(Some(std::hint::black_box(&p))).is_ok());
        }
        eprintln!(
            "environment validation: 1000 parses in {:?}",
            started.elapsed()
        );
    }

    fn cli_entry(name: &str) -> Value {
        json!({"name": name, "path": "/qa/bin/tool", "resolvedPath": "/qa/real/tool"})
    }

    #[test]
    fn cli_runtimes_accept_exact_limit_and_case_sensitive_names() {
        let empty = json!([]);
        assert_eq!(cli_runtimes(Some(&empty)).unwrap(), empty);
        let entries = json!(
            (0..200)
                .map(|i| cli_entry(&format!("tool-{i}")))
                .collect::<Vec<_>>()
        );
        assert_eq!(cli_runtimes(Some(&entries)).unwrap(), entries);
        let mut overflow = entries.as_array().unwrap().clone();
        overflow.push(cli_entry("extra"));
        assert!(cli_runtimes(Some(&json!(overflow))).is_err());

        let names = json!([cli_entry("Tool"), cli_entry("tool"), cli_entry("a._+-9")]);
        assert_eq!(cli_runtimes(Some(&names)).unwrap(), names);
        let duplicate = json!([cli_entry("tool"), cli_entry("tool")]);
        let issues = cli_runtimes(Some(&duplicate)).unwrap_err();
        assert_eq!(
            setting_error("security.cliRuntimes", &issues),
            "Invalid value for security.cliRuntimes: CLI names must be unique"
        );
    }

    #[test]
    fn cli_runtimes_refuse_missing_unknown_and_invalid_fields() {
        for value in [Value::Null, json!(false), json!({}), json!([null])] {
            assert!(cli_runtimes(Some(&value)).is_err(), "{value}");
        }
        assert!(cli_runtimes(None).is_err());
        for field in ["name", "path", "resolvedPath"] {
            let mut missing = cli_entry("tool");
            missing.as_object_mut().unwrap().remove(field);
            assert!(cli_runtimes(Some(&json!([missing]))).is_err(), "{field}");
            for invalid in [Value::Null, json!(7), json!("")] {
                let mut entry = cli_entry("tool");
                entry[field] = invalid;
                assert!(cli_runtimes(Some(&json!([entry]))).is_err(), "{field}");
            }
        }
        let mut unknown = cli_entry("tool");
        unknown["enabled"] = json!(true);
        assert!(cli_runtimes(Some(&json!([unknown]))).is_err());
        for name in ["-tool", ".tool", "tool name", "tool/name", "töol", "tool\n"] {
            assert!(
                cli_runtimes(Some(&json!([cli_entry(name)]))).is_err(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn cli_runtimes_check_both_paths_without_normalizing_saved_identity() {
        for field in ["path", "resolvedPath"] {
            for code in 0_u8..=31 {
                let mut entry = cli_entry("tool");
                entry[field] = format!("/qa/{}tool", char::from(code)).into();
                assert!(
                    cli_runtimes(Some(&json!([entry]))).is_err(),
                    "{field}: {code}"
                );
            }
            let mut relative = cli_entry("tool");
            relative[field] = json!("relative/tool");
            assert!(cli_runtimes(Some(&json!([relative]))).is_err());
        }
        // Node permits spaces, Unicode and DEL; validation preserves identity.
        let mut entry = cli_entry("tool");
        entry["path"] = json!("/qa/工具 dir/../tool");
        entry["resolvedPath"] = json!(format!("/qa/{}tool", char::from(127)));
        let entries = json!([entry]);
        assert_eq!(cli_runtimes(Some(&entries)).unwrap(), entries);
    }
}
