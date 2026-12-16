//! The part of zod 4 (the version in the repository's `node_modules`) that
//! the plugin manifest schema uses, with zod's English messages and its
//! issue order, so [`crate::manifest`] refuses what Node's `parseManifest`
//! refuses with the same problem texts (`tests/manifest_parity.rs`).
//!
//! What it reproduces:
//!
//! - an object runs its fields in shape order, then reports unknown keys
//!   (continuable), then its refinements, unless an issue inside it aborted;
//! - a type error, an invalid enum value or union, a bad record key and a
//!   non-integer abort; every other check is continuable;
//! - length checks (`min`/`max` of strings and arrays) run on anything with a
//!   `length` (a string or an array), even after the type check failed;
//! - an issue's path is kept for the `<path>: <message>` form `parseManifest`
//!   uses for messages without a `:`.

use std::sync::Arc;

use regex::Regex;
use serde_json::{Map, Value};

use octipus_models::js;

/// A path segment: an object key or an array index.
#[derive(Debug, Clone)]
pub enum Seg {
    Key(String),
    Index(usize),
}

/// One problem found.
#[derive(Debug, Clone)]
pub struct Issue {
    pub path: Vec<Seg>,
    pub message: String,
    /// A type error and friends: the schema's refinements no longer run.
    pub abort: bool,
}

impl Issue {
    /// `parseManifest`'s form: the path joined by `.` before a message
    /// without a `:`.
    #[must_use]
    pub fn text(&self) -> String {
        if self.path.is_empty() || self.message.contains(':') {
            return self.message.clone();
        }
        let path: Vec<String> = self
            .path
            .iter()
            .map(|s| match s {
                Seg::Key(k) => k.clone(),
                Seg::Index(i) => i.to_string(),
            })
            .collect();
        format!("{}: {}", path.join("."), self.message)
    }
}

/// A refinement: the parsed value and the problems it finds (zod's
/// `refine` gives one message, `superRefine` any number).
pub type Refine = Arc<dyn Fn(&Value) -> Vec<String> + Send + Sync>;

/// `refine(pred, message)`.
pub fn refine(
    pred: impl Fn(&Value) -> bool + Send + Sync + 'static,
    message: impl Into<String>,
) -> Refine {
    let message = message.into();
    Arc::new(move |v| {
        if pred(v) {
            Vec::new()
        } else {
            vec![message.clone()]
        }
    })
}

/// `superRefine`.
pub fn super_refine(f: impl Fn(&Value) -> Vec<String> + Send + Sync + 'static) -> Refine {
    Arc::new(f)
}

/// A check of a string, in definition order.
pub enum StrCheck {
    Trim,
    Min(usize, Option<String>),
    Max(usize, Option<String>),
    /// The regex, JavaScript's `regex.toString()` for the default message, and a custom message.
    Regex(Regex, &'static str, Option<String>),
    /// A predicate the regex crate cannot say (a lookahead), with the JavaScript source.
    Pattern(fn(&str) -> bool, &'static str, Option<String>),
    Url,
    Refine(Refine),
}

/// A check of an array, in definition order.
pub enum ArrCheck {
    Min(usize, Option<String>),
    Max(usize, Option<String>),
    Refine(Refine),
}

/// A schema.
pub enum S {
    Str(Vec<StrCheck>),
    /// `int` (with an optional custom message), `min`, `max`.
    Num {
        int: Option<Option<String>>,
        min: Option<(f64, Option<String>)>,
        max: Option<(f64, Option<String>)>,
    },
    Bool,
    Unknown,
    /// `z.literal` (a string).
    Lit(&'static str),
    /// `z.enum`, with an optional custom message.
    Enum(&'static [&'static str], Option<String>),
    /// `z.union` (here only of literals or scalars).
    Union(Vec<S>),
    /// A number literal (`z.literal(1)`).
    NumLit(f64),
    Arr(Box<S>, Vec<ArrCheck>),
    /// A strict object: fields `(key, schema, optional)`, then refinements.
    Obj(Vec<(&'static str, S, bool)>, Vec<Refine>),
    /// A record of string keys: the key schema, the value schema, refinements.
    Rec(Box<S>, Box<S>, Vec<Refine>),
}

fn type_name(v: Option<&Value>) -> &'static str {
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

fn number_text(n: f64) -> String {
    js::number_to_string(n)
}

/// JavaScript's property order: array-index keys ascending, then the rest in
/// insertion order.
#[must_use]
pub fn js_keys(o: &Map<String, Value>) -> Vec<&String> {
    let index = |k: &str| {
        (k == "0" || (!k.starts_with('0') && k.bytes().all(|b| b.is_ascii_digit())))
            .then(|| k.parse::<u32>().ok().filter(|n| *n < u32::MAX))
            .flatten()
    };
    let mut ints: Vec<(u32, &String)> = o.keys().filter_map(|k| index(k).map(|n| (n, k))).collect();
    ints.sort_unstable_by_key(|(n, _)| *n);
    let mut out: Vec<&String> = ints.into_iter().map(|(_, k)| k).collect();
    out.extend(o.keys().filter(|k| index(k).is_none()));
    out
}

struct Run<'a> {
    issues: &'a mut Vec<Issue>,
    path: Vec<Seg>,
}

impl Run<'_> {
    fn push(&mut self, message: impl Into<String>, abort: bool) {
        self.issues.push(Issue {
            path: self.path.clone(),
            message: message.into(),
            abort,
        });
    }

    fn at<T>(&mut self, seg: Seg, f: impl FnOnce(&mut Run<'_>) -> T) -> T {
        self.path.push(seg);
        let out = f(self);
        self.path.pop();
        out
    }
}

fn invalid_type(expected: &str, v: Option<&Value>) -> String {
    format!(
        "Invalid input: expected {expected}, received {}",
        type_name(v)
    )
}

/// The `length` zod's length checks see: a string's UTF-16 length, an array's size.
fn length_of(v: Option<&Value>) -> Option<(usize, &'static str, &'static str)> {
    match v? {
        Value::String(s) => Some((js::utf16_len(s), "string", "characters")),
        Value::Array(a) => Some((a.len(), "array", "items")),
        _ => None,
    }
}

fn too_small(n: usize, v: Option<&Value>, custom: Option<&String>) -> Option<String> {
    let (len, origin, unit) = length_of(v)?;
    (len < n).then(|| {
        custom
            .cloned()
            .unwrap_or_else(|| format!("Too small: expected {origin} to have >={n} {unit}"))
    })
}

fn too_big(n: usize, v: Option<&Value>, custom: Option<&String>) -> Option<String> {
    let (len, origin, unit) = length_of(v)?;
    (len > n).then(|| {
        custom
            .cloned()
            .unwrap_or_else(|| format!("Too big: expected {origin} to have <={n} {unit}"))
    })
}

/// Whether `s` parses as zod's `.url()` wants: a URL `new URL` accepts.
fn url_ok(s: &str) -> bool {
    url::Url::parse(js::trim(s)).is_ok()
}

/// `stripTabAndNewline`, as zod stores an accepted URL.
fn strip_tab_newline(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect()
}

fn aborted(issues: &[Issue], from: usize) -> bool {
    issues[from..].iter().any(|i| i.abort)
}

impl S {
    /// Parse `v` (`None`: absent): the parsed value, issues pushed.
    #[allow(clippy::too_many_lines)] // one arm per schema kind, as zod's parsers
    fn run(&self, v: Option<&Value>, r: &mut Run<'_>) -> Value {
        match self {
            Self::Str(checks) => run_str(checks, v, r),
            Self::Num { int, min, max } => {
                let Some(n) = v.and_then(Value::as_f64) else {
                    r.push(invalid_type("number", v), true);
                    return Value::Null;
                };
                if let Some(msg) = int {
                    if n.fract() != 0.0 {
                        r.push(msg.clone().unwrap_or_else(|| invalid_type("int", v)), true);
                        return v.cloned().unwrap_or_default();
                    }
                    if n.abs() > 9_007_199_254_740_991.0 {
                        let s = if n > 0.0 {
                            "Too big: expected int to be <=9007199254740991"
                        } else {
                            "Too small: expected int to be >=-9007199254740991"
                        };
                        r.push(s, false);
                    }
                }
                if let Some((m, msg)) = min
                    && n < *m
                {
                    r.push(
                        msg.clone().unwrap_or_else(|| {
                            format!("Too small: expected number to be >={}", number_text(*m))
                        }),
                        false,
                    );
                }
                if let Some((m, msg)) = max
                    && n > *m
                {
                    r.push(
                        msg.clone().unwrap_or_else(|| {
                            format!("Too big: expected number to be <={}", number_text(*m))
                        }),
                        false,
                    );
                }
                v.cloned().unwrap_or_default()
            }
            Self::Bool => {
                if !matches!(v, Some(Value::Bool(_))) {
                    r.push(invalid_type("boolean", v), true);
                }
                v.cloned().unwrap_or_default()
            }
            Self::Unknown => v.cloned().unwrap_or_default(),
            Self::Lit(want) => {
                if v.and_then(Value::as_str) != Some(*want) {
                    r.push(format!("Invalid input: expected \"{want}\""), true);
                }
                v.cloned().unwrap_or_default()
            }
            Self::NumLit(want) => {
                if v.and_then(Value::as_f64) != Some(*want) {
                    r.push(
                        format!("Invalid input: expected {}", number_text(*want)),
                        true,
                    );
                }
                v.cloned().unwrap_or_default()
            }
            Self::Enum(values, msg) => {
                if !v
                    .and_then(Value::as_str)
                    .is_some_and(|s| values.contains(&s))
                {
                    let text = msg.clone().unwrap_or_else(|| {
                        let joined: Vec<String> =
                            values.iter().map(|x| format!("\"{x}\"")).collect();
                        format!("Invalid option: expected one of {}", joined.join("|"))
                    });
                    r.push(text, true);
                }
                v.cloned().unwrap_or_default()
            }
            Self::Union(options) => {
                let mut results = Vec::new();
                for option in options {
                    let mut issues = Vec::new();
                    let mut sub = Run {
                        issues: &mut issues,
                        path: r.path.clone(),
                    };
                    let value = option.run(v, &mut sub);
                    if issues.is_empty() {
                        return value;
                    }
                    results.push((value, issues));
                }
                let mut live: Vec<_> = results
                    .into_iter()
                    .filter(|(_, i)| !aborted(i, 0))
                    .collect();
                if live.len() == 1 {
                    let (value, issues) = live.remove(0);
                    r.issues.extend(issues);
                    return value;
                }
                r.push("Invalid input", true);
                v.cloned().unwrap_or_default()
            }
            Self::Arr(item, checks) => {
                let start = r.issues.len();
                let mut out = Vec::new();
                match v {
                    Some(Value::Array(a)) => {
                        for (i, x) in a.iter().enumerate() {
                            out.push(r.at(Seg::Index(i), |r| item.run(Some(x), r)));
                        }
                    }
                    _ => r.push(invalid_type("array", v), true),
                }
                let parsed = Value::Array(out);
                for check in checks {
                    match check {
                        ArrCheck::Min(n, msg) => {
                            if let Some(m) = too_small(*n, v, msg.as_ref()) {
                                r.push(m, false);
                            }
                        }
                        ArrCheck::Max(n, msg) => {
                            if let Some(m) = too_big(*n, v, msg.as_ref()) {
                                r.push(m, false);
                            }
                        }
                        ArrCheck::Refine(f) => {
                            if !aborted(r.issues, start) {
                                for m in f(&parsed) {
                                    r.push(m, false);
                                }
                            }
                        }
                    }
                }
                parsed
            }
            Self::Obj(fields, refines) => {
                let Some(Value::Object(o)) = v else {
                    r.push(invalid_type("object", v), true);
                    return Value::Null;
                };
                let start = r.issues.len();
                let mut out = Map::new();
                for (key, schema, optional) in fields {
                    let given = o.get(*key);
                    if given.is_none() && *optional {
                        continue;
                    }
                    let value = r.at(Seg::Key((*key).to_owned()), |r| schema.run(given, r));
                    if given.is_some() {
                        out.insert((*key).to_owned(), value);
                    }
                }
                let unknown: Vec<&String> = js_keys(o)
                    .into_iter()
                    .filter(|k| !fields.iter().any(|(f, ..)| f == k))
                    .collect();
                if !unknown.is_empty() {
                    let keys: Vec<String> = unknown.iter().map(|k| format!("\"{k}\"")).collect();
                    let s = if keys.len() > 1 { "s" } else { "" };
                    r.push(format!("Unrecognized key{s}: {}", keys.join(", ")), false);
                }
                let parsed = Value::Object(out);
                if !aborted(r.issues, start) {
                    for f in refines {
                        for m in f(&parsed) {
                            r.push(m, false);
                        }
                    }
                }
                parsed
            }
            Self::Rec(key, value, refines) => {
                let Some(Value::Object(o)) = v else {
                    r.push(invalid_type("record", v), true);
                    return Value::Null;
                };
                let start = r.issues.len();
                let mut out = Map::new();
                for k in js_keys(o) {
                    let mut key_issues = Vec::new();
                    let mut sub = Run {
                        issues: &mut key_issues,
                        path: Vec::new(),
                    };
                    key.run(Some(&Value::from(k.as_str())), &mut sub);
                    if !key_issues.is_empty() {
                        r.at(Seg::Key(k.clone()), |r| {
                            r.push("Invalid key in record", true);
                        });
                        continue;
                    }
                    let parsed = r.at(Seg::Key(k.clone()), |r| value.run(o.get(k), r));
                    out.insert(k.clone(), parsed);
                }
                let parsed = Value::Object(out);
                if !aborted(r.issues, start) {
                    for f in refines {
                        for m in f(&parsed) {
                            r.push(m, false);
                        }
                    }
                }
                parsed
            }
        }
    }

    /// Parse `v`: the parsed value, or every issue.
    ///
    /// # Errors
    /// Every issue found, in zod's order.
    pub fn parse(&self, v: &Value) -> Result<Value, Vec<Issue>> {
        let mut issues = Vec::new();
        let value = self.run(
            Some(v),
            &mut Run {
                issues: &mut issues,
                path: Vec::new(),
            },
        );
        if issues.is_empty() {
            Ok(value)
        } else {
            Err(issues)
        }
    }
}

fn run_str(checks: &[StrCheck], v: Option<&Value>, r: &mut Run<'_>) -> Value {
    let Some(Value::String(s)) = v else {
        r.push(invalid_type("string", v), true);
        // Length checks still look at anything with a length.
        for check in checks {
            match check {
                StrCheck::Min(n, msg) => {
                    if let Some(m) = too_small(*n, v, msg.as_ref()) {
                        r.push(m, false);
                    }
                }
                StrCheck::Max(n, msg) => {
                    if let Some(m) = too_big(*n, v, msg.as_ref()) {
                        r.push(m, false);
                    }
                }
                _ => {}
            }
        }
        return v.cloned().unwrap_or_default();
    };
    let mut s = s.clone();
    let regex_message = |src: &str, msg: &Option<String>| {
        msg.clone()
            .unwrap_or_else(|| format!("Invalid string: must match pattern {src}"))
    };
    for check in checks {
        let value = Value::String(s.clone());
        match check {
            StrCheck::Trim => s = js::trim(&s).to_owned(),
            StrCheck::Min(n, msg) => {
                if let Some(m) = too_small(*n, Some(&value), msg.as_ref()) {
                    r.push(m, false);
                }
            }
            StrCheck::Max(n, msg) => {
                if let Some(m) = too_big(*n, Some(&value), msg.as_ref()) {
                    r.push(m, false);
                }
            }
            StrCheck::Regex(re, src, msg) => {
                if !re.is_match(&s) {
                    r.push(regex_message(src, msg), false);
                }
            }
            StrCheck::Pattern(f, src, msg) => {
                if !f(&s) {
                    r.push(regex_message(src, msg), false);
                }
            }
            StrCheck::Url => {
                if url_ok(&s) {
                    s = strip_tab_newline(js::trim(&s));
                } else {
                    r.push("Invalid URL", false);
                }
            }
            StrCheck::Refine(f) => {
                for m in f(&value) {
                    r.push(m, false);
                }
            }
        }
    }
    Value::String(s)
}

/// A compiled regex of a constant pattern.
///
/// # Panics
/// Never for the constant patterns of this crate (the tests compile each).
#[must_use]
#[allow(clippy::expect_used)] // startup: constant patterns, compiled once
pub fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}
