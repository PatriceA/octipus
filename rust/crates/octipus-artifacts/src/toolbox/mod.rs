//! The live-artifacts toolbox (src/core/artifacts/toolbox): the named
//! collectors, transforms, widgets and exporters an artifact's pipeline runs
//! at refresh, render and export time. They are not agent tools.
//!
//! Node's registry is filled by a discovery scan of the 24 modules; here it
//! is the fixed table [`TOOLS`]. Each family runs through one dispatcher:
//! [`collectors::dispatch`], [`run_transform`], [`run_widget`] and
//! [`run_export`]. [`search`], [`describe`] and [`validate_pipeline`] are the
//! registry's read side and the pipeline dry run. Where Node's code throws (a bad parameter, `String()` of
//! an object with an own `toString`), these return the error message; the
//! callers isolate it as Node does (an error block, a `null` bus entry, a
//! 500 export).
//!
//! JavaScript's `undefined` is `None` throughout: a bound path that misses,
//! a transform that yields nothing. A JSON `null` is `Some(Value::Null)`.

pub mod collectors;
mod css;
mod exports;
mod registry;
mod transforms;
mod validator;
mod widgets;

use std::cmp::Ordering;
use std::sync::LazyLock;

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{CollatorBorrowed, CollatorPreferences};
use octipus_models::js;
use serde_json::{Map, Value};

pub(crate) use css::DEFAULT_LAYOUT_CSS;
pub use exports::ExportOut;
pub use registry::{describe, list, search};
pub use validator::validate_pipeline;

/// A tool's parameters (`params_json`, with bound values spread over).
pub type Params = Map<String, Value>;

/// `ToolboxFamily`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Collect,
    Transform,
    Widget,
    Export,
}

impl Family {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Collect => "collect",
            Self::Transform => "transform",
            Self::Widget => "widget",
            Self::Export => "export",
        }
    }
}

/// Every registered tool id and its family (the discovery table).
pub const TOOLS: [(&str, Family); 24] = [
    ("art_collect_html_scrape", Family::Collect),
    ("art_collect_http_json", Family::Collect),
    ("art_collect_http_text", Family::Collect),
    ("art_collect_mcp", Family::Collect),
    ("art_collect_octipus_tool", Family::Collect),
    ("art_collect_rss", Family::Collect),
    ("art_transform_diff", Family::Transform),
    ("art_transform_filter", Family::Transform),
    ("art_transform_group_count", Family::Transform),
    ("art_transform_jsonpath", Family::Transform),
    ("art_transform_sort", Family::Transform),
    ("art_transform_top_n", Family::Transform),
    ("art_widget_bar_chart", Family::Widget),
    ("art_widget_heatmap", Family::Widget),
    ("art_widget_json_tree", Family::Widget),
    ("art_widget_kpi_card", Family::Widget),
    ("art_widget_list", Family::Widget),
    ("art_widget_markdown", Family::Widget),
    ("art_widget_mermaid", Family::Widget),
    ("art_widget_pie_chart", Family::Widget),
    ("art_widget_table", Family::Widget),
    ("art_export_csv", Family::Export),
    ("art_export_json", Family::Export),
    ("art_export_markdown", Family::Export),
];

/// `getToolboxRegistry().get(id)?.family`.
#[must_use]
pub fn family(id: &str) -> Option<Family> {
    TOOLS.iter().find(|(t, _)| *t == id).map(|(_, f)| *f)
}

/// A transform's run: `execute(params, { input, previousInput })`.
///
/// # Errors
/// The message Node's transform throws.
pub fn run_transform(
    id: &str,
    params: &Params,
    input: Option<&Value>,
    previous: Option<&Value>,
) -> Result<Option<Value>, String> {
    transforms::run(id, params, input, previous)
}

/// A widget's render: its HTML and stylesheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetOut {
    pub html: String,
    pub css: Option<&'static str>,
}

/// A widget's `execute(params)`.
///
/// # Errors
/// The message Node's widget throws (shown in the slot's error block).
pub fn run_widget(id: &str, params: &Params) -> Result<WidgetOut, String> {
    widgets::run(id, params)
}

/// An exporter's `execute(params)`; `Ok(None)` where Node's returns no
/// `body` string (`JSON.stringify(undefined)`).
///
/// # Errors
/// The message Node's exporter throws.
pub fn run_export(id: &str, params: &Params) -> Result<Option<ExportOut>, String> {
    exports::run(id, params)
}

// ── JavaScript semantics shared by the tools ────────────────────────────

/// `String(value)`; fails where JavaScript throws.
pub(crate) fn js_str(v: &Value) -> Result<String, String> {
    crate::render::js_string(v).map_err(|e| e.to_string())
}

/// `asString`: `null`/`undefined` are empty, else `String(value)`.
pub(crate) fn as_string(v: Option<&Value>) -> Result<String, String> {
    match v {
        None | Some(Value::Null) => Ok(String::new()),
        Some(v) => js_str(v),
    }
}

/// `asNumber`: a finite number, or a non-blank string `Number()` reads.
pub(crate) fn as_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) if !js::trim(s).is_empty() => {
            js::string_to_number(s).filter(|f| !f.is_nan())
        }
        _ => None,
    }
}

/// `asArray`.
pub(crate) fn as_array(v: Option<&Value>) -> &[Value] {
    match v {
        Some(Value::Array(a)) => a,
        _ => &[],
    }
}

/// `escapeHtml` of a string.
pub(crate) fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `escapeHtml(value)`: `null`/`undefined` empty, else `String(value)`.
pub(crate) fn esc_value(v: Option<&Value>) -> Result<String, String> {
    as_string(v).map(|s| esc(&s))
}

/// A string parameter that defaults when absent or `null`. Any other type
/// fails as the string method Node calls on it would.
pub(crate) fn str_param(p: &Params, key: &str, default: &str) -> Result<String, String> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(default.to_owned()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("{key}.split is not a function")),
    }
}

/// `path` (widgets) / `resolvePath` (render): the dotted path on `root`.
pub(crate) fn path<'a>(root: Option<&'a Value>, expr: &str) -> Option<&'a Value> {
    crate::render::resolve_path(root?, expr)
}

/// `applyJsonPath` on a possibly `undefined` value.
pub(crate) fn json_path<'a>(data: Option<&'a Value>, expr: &str) -> Option<&'a Value> {
    crate::source::apply_json_path(data?, expr)
}

/// Object keys in JavaScript property order: array indices ascending first.
pub(crate) fn js_keys(o: &Map<String, Value>) -> Vec<&String> {
    let mut keys: Vec<&String> = o.keys().collect();
    keys.sort_by_key(|k| index_key(k).map_or((1, 0), |i| (0, i)));
    keys
}

/// `k` as an ECMAScript array index.
fn index_key(k: &str) -> Option<u32> {
    if k != "0" && (k.starts_with('0') || !k.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    k.parse::<u32>().ok().filter(|&i| i != u32::MAX)
}

/// `Object.keys(v)`.
pub(crate) fn object_keys(v: Option<&Value>) -> Result<Vec<String>, String> {
    Ok(match v {
        None | Some(Value::Null) => {
            return Err("Cannot convert undefined or null to object".into());
        }
        Some(Value::Object(o)) => js_keys(o).into_iter().cloned().collect(),
        Some(Value::Array(a)) => (0..a.len()).map(|i| i.to_string()).collect(),
        Some(Value::String(s)) => (0..s.encode_utf16().count())
            .map(|i| i.to_string())
            .collect(),
        Some(_) => vec![],
    })
}

/// `row[key]` of an object or array row.
pub(crate) fn js_get<'a>(row: &'a Value, key: &str) -> Option<&'a Value> {
    match row {
        Value::Object(o) => o.get(key),
        Value::Array(a) => index_key(key).and_then(|i| a.get(i as usize)),
        _ => None,
    }
}

/// A string list parameter (`columns`): `None` when absent, `null` or
/// empty, as `params.columns && params.columns.length > 0` reads it.
pub(crate) fn columns_param(p: &Params) -> Result<Option<Vec<String>>, String> {
    match p.get("columns") {
        None | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_)) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(_)) => Err("cols.map is not a function".into()),
        Some(Value::Array(a)) if a.is_empty() => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|c| match c {
                Value::String(s) => Ok(s.clone()),
                _ => Err("expr.split is not a function".to_owned()),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
    }
}

static COLLATOR: LazyLock<Option<CollatorBorrowed<'static>>> =
    LazyLock::new(|| collator(CollatorPreferences::default()));
static NUMERIC_COLLATOR: LazyLock<Option<CollatorBorrowed<'static>>> = LazyLock::new(|| {
    let mut prefs = CollatorPreferences::default();
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    collator(prefs)
});

fn collator(prefs: CollatorPreferences) -> Option<CollatorBorrowed<'static>> {
    CollatorBorrowed::try_new(prefs, CollatorOptions::default())
        .inspect_err(|err| tracing::error!(%err, "toolbox: ICU collator unavailable; byte order"))
        .ok()
}

/// `a.localeCompare(b)` (`{ numeric: true }` when `numeric`): ICU's root
/// collation, as V8 compares with ICU.
pub(crate) fn locale_compare(a: &str, b: &str, numeric: bool) -> Ordering {
    let c = if numeric {
        &*NUMERIC_COLLATOR
    } else {
        &*COLLATOR
    };
    c.as_ref().map_or_else(|| a.cmp(b), |c| c.compare(a, b))
}

/// `ToIntegerOrInfinity`.
fn to_integer(f: f64) -> f64 {
    if f.is_nan() { 0.0 } else { f.trunc() }
}

/// `Number.prototype.toFixed(digits)`: the exact value rounded half up at
/// `digits` places (`n / 10^f - x` closest to zero, the larger `n` on a tie).
pub(crate) fn to_fixed(x: f64, digits: f64) -> Result<String, String> {
    let f = to_integer(digits);
    if !(0.0..=100.0).contains(&f) {
        return Err("toFixed() digits argument must be between 0 and 100".into());
    }
    if x.is_nan() {
        return Ok("NaN".into());
    }
    if x.abs() >= 1e21 {
        return Ok(js::number_to_string(x));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0..=100
    let f = f as usize;
    // Every finite double has at most 1074 fraction digits: this is exact.
    let exact = format!("{:.1100}", x.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits: Vec<u8> = int.bytes().chain(frac.bytes().take(f)).collect();
    if frac.as_bytes().get(f).is_some_and(|d| *d >= b'5') {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, b'1');
                break;
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let split = digits.len() - f;
    let mut out = String::from(if x < 0.0 { "-" } else { "" });
    out.push_str(&String::from_utf8_lossy(&digits[..split]));
    if f > 0 {
        out.push('.');
        out.push_str(&String::from_utf8_lossy(&digits[split..]));
    }
    Ok(out)
}

/// `String(number)`.
pub(crate) fn num(n: f64) -> String {
    js::number_to_string(n)
}

/// For `crate::hostile`.
#[cfg(test)]
pub(crate) fn hostile_input(text: &str) {
    collectors::hostile_input(text);
    widgets::hostile_input(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn to_fixed_rounds_the_exact_value_half_up() {
        let cases = [
            (2.5, 0.0, "3"),
            (0.5, 0.0, "1"),
            (-2.5, 0.0, "-3"),
            (1.005, 2.0, "1.00"), // 1.00499999999999989...
            (1.25, 1.0, "1.3"),
            (99.95, 1.0, "100.0"), // 99.9500000000000028...
            (9.995, 2.0, "9.99"),  // 9.99499999999999966...
            (1234.0, 0.0, "1234"),
            (0.1, 3.0, "0.100"),
            (-0.0001, 2.0, "-0.00"),
            (1e21, 2.0, "1e+21"),
            (12.0, 1.9, "12.0"),
        ];
        for (x, d, want) in cases {
            assert_eq!(to_fixed(x, d).unwrap(), want, "{x}.toFixed({d})");
        }
        assert!(to_fixed(1.0, 101.0).is_err());
        assert_eq!(to_fixed(f64::NAN, 2.0).unwrap(), "NaN");
    }

    #[test]
    fn locale_compare_is_icu_root() {
        assert_eq!(locale_compare("a", "B", false), Ordering::Less);
        assert_eq!(locale_compare("a", "A", false), Ordering::Less);
        assert_eq!(locale_compare("_x", "-x", false), Ordering::Less);
        assert_eq!(locale_compare("item10", "item9", false), Ordering::Less);
        assert_eq!(locale_compare("item10", "item9", true), Ordering::Greater);
        assert_eq!(locale_compare("é", "f", false), Ordering::Less);
    }

    #[test]
    fn number_reads_and_keys_follow_javascript() {
        assert_eq!(as_number(Some(&json!(" 42 "))), Some(42.0));
        assert_eq!(as_number(Some(&json!(""))), None);
        assert_eq!(as_number(Some(&json!("x1"))), None);
        assert_eq!(as_number(Some(&json!(true))), None);
        let o = json!({"b": 1, "2": 2, "a": 3, "1": 4});
        assert_eq!(object_keys(Some(&o)).unwrap(), ["1", "2", "b", "a"]);
        assert!(object_keys(Some(&Value::Null)).is_err());
        assert_eq!(family("art_widget_table"), Some(Family::Widget));
        assert_eq!(family("art_widget_nope"), None);
    }
}
