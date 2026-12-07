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
//! - `invalid_type`, `invalid_value`, `invalid_format` and `unrecognized_keys`
//!   do not continue; length and bound issues and refinements do;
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
        Flow::Abort,
    )
}

/// JavaScript `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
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
            Flow::Abort,
        ));
    }
    if !aborted(&issues) {
        issues.extend(refine(&out));
    }
    Parsed::of(Value::Object(out), issues)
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
