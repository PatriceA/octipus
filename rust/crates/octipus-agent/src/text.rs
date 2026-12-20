//! JavaScript string semantics the ported code depends on: lengths and slices
//! count UTF-16 code units, not bytes.

/// `s.length` in JavaScript.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Byte offset of UTF-16 unit `units` in `s`, floored to a char boundary
/// (JavaScript would split a surrogate pair there; Rust cannot).
fn byte_at(s: &str, units: usize) -> usize {
    let mut seen = 0;
    for (i, c) in s.char_indices() {
        let next = seen + c.len_utf16();
        if next > units {
            return i;
        }
        seen = next;
    }
    s.len()
}

/// `s.slice(start, end)` in JavaScript, for `start <= end`.
#[must_use]
pub fn js_slice(s: &str, start: usize, end: usize) -> &str {
    let a = byte_at(s, start);
    let b = byte_at(s, end).max(a);
    &s[a..b]
}

/// `n.toFixed(2)` for `n` in `[0, 1e21)`. Rust's `{:.2}` rounds an exact tie
/// to even; JavaScript picks the larger candidate. At two decimals the only
/// exact binary ties are odd multiples of 1/8.
#[allow(clippy::float_cmp)] // exact ties are the point
pub(crate) fn js_to_fixed2(n: f64) -> String {
    let eighths = n * 8.0;
    if eighths.fract() == 0.0 && eighths.rem_euclid(2.0) == 1.0 {
        return format!("{:.2}", n + 0.001);
    }
    format!("{n:.2}")
}

/// `s.slice(-n)` in JavaScript: the last `n` UTF-16 units.
pub(crate) fn js_tail(s: &str, n: usize) -> &str {
    let len = js_len(s);
    js_slice(s, len.saturating_sub(n), len)
}

/// UTF-16 unit index of byte offset `byte` (a char boundary) in `s`.
pub(crate) fn js_units(s: &str, byte: usize) -> usize {
    js_len(&s[..byte])
}

/// JavaScript's whitespace (`String.prototype.trim`): Rust's set plus U+FEFF.
fn js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `s.trim()` in JavaScript.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// `s.trimEnd()` in JavaScript.
pub(crate) fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(js_space)
}

/// `String(v)` for a JSON value, as `Array.prototype.join` and template
/// literals render it.
pub(crate) fn js_string(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        // ponytail: integral floats print without ".0"; exponent forms (|n| >= 1e21) differ from V8.
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e21 => format!("{f:.0}"),
            _ => n.to_string(),
        },
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// A JavaScript `RegExp` literal (ECMAScript syntax, run by `regress`). A
/// pattern that fails to compile never matches; `tests` compile every one.
pub(crate) struct JsRegex(Option<regress::Regex>);

impl JsRegex {
    pub(crate) fn new(pattern: &str, flags: &str) -> Self {
        Self(regress::Regex::with_flags(pattern, flags).ok())
    }

    #[cfg(test)]
    pub(crate) fn compiled(&self) -> bool {
        self.0.is_some()
    }

    /// `text.match(re)` without `g`: the first match.
    pub(crate) fn find(&self, text: &str) -> Option<regress::Match> {
        self.0.as_ref()?.find(text)
    }

    /// `re.test(text)` on a fresh `lastIndex`.
    pub(crate) fn test(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// Capture group `i` of the first match, as `text.match(re)?.[i]`.
    pub(crate) fn group<'t>(&self, text: &'t str, i: usize) -> Option<&'t str> {
        self.find(text)?.group(i).map(|r| &text[r])
    }

    /// `text.matchAll(re)` (or a `g` literal's matches).
    pub(crate) fn find_all(&self, text: &str) -> Vec<regress::Match> {
        self.0
            .as_ref()
            .map(|re| re.find_iter(text).collect())
            .unwrap_or_default()
    }

    /// `text.replace(/…/g, f)`: every match replaced by `f(match)`.
    pub(crate) fn replace_all(
        &self,
        text: &str,
        mut f: impl FnMut(&regress::Match) -> String,
    ) -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for m in self.find_all(text) {
            out.push_str(&text[at..m.start()]);
            out.push_str(&f(&m));
            at = m.end();
        }
        out.push_str(&text[at..]);
        out
    }
}

/// Known issue #18: text from outside the process made storable in a
/// Postgres `text` column, which rejects NUL: every NUL becomes U+FFFD.
#[must_use]
pub fn storable(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('\0') {
        std::borrow::Cow::Owned(s.replace('\0', "\u{FFFD}"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// [`storable`] for a `json`/`jsonb` column (which rejects `\u0000`):
/// every string and key of `v`, serialised.
#[must_use]
pub fn storable_json(v: &serde_json::Value) -> String {
    fn clean(v: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match v {
            Value::String(s) => Value::String(storable(s).into_owned()),
            Value::Array(a) => Value::Array(a.iter().map(clean).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, v)| (storable(k).into_owned(), clean(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let text = v.to_string();
    if text.contains("\\u0000") {
        clean(v).to_string()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_string_helpers() {
        use serde_json::json;
        assert_eq!(js_trim("\u{feff} a \n"), "a");
        assert_eq!(js_trim_end(" a \n"), " a");
        assert_eq!(js_tail("a😀b", 3), "😀b");
        assert_eq!(js_string(&json!(1.0)), "1");
        assert_eq!(js_string(&json!([1, null, "x"])), "1,,x");
        assert_eq!(js_string(&json!({"a": 1})), "[object Object]");
        let re = JsRegex::new("a(b)?", "g");
        assert_eq!(
            re.replace_all("xabya", |m| format!("[{}]", m.group(1).is_some())),
            "x[true]y[false]"
        );
    }

    #[test]
    fn slices_by_utf16_units() {
        assert_eq!(js_len("a😀b"), 4);
        assert_eq!(js_slice("a😀b", 0, 3), "a😀");
        assert_eq!(js_slice("a😀b", 0, 2), "a");
        assert_eq!(js_slice("abc", 1, 99), "bc");
    }

    #[test]
    fn to_fixed_rounds_ties_up() {
        assert_eq!(js_to_fixed2(0.125), "0.13");
        assert_eq!(js_to_fixed2(0.375), "0.38");
        assert_eq!(js_to_fixed2(0.25), "0.25");
        assert_eq!(js_to_fixed2(0.856), "0.86");
        assert_eq!(js_to_fixed2(1.0), "1.00");
    }
}
