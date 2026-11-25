//! The few JavaScript semantics the Node providers rely on and Rust does not
//! share: `String.prototype.trim`, UTF-16 offsets and `JSON.stringify`.

use serde_json::Value;

/// `c` is whitespace or a line terminator for JavaScript's `trim()`
/// (`WhiteSpace` + `LineTerminator`): unlike `char::is_whitespace` it
/// includes U+FEFF and excludes U+0085.
const fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// JavaScript's `s.trim()`.
pub(crate) fn trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// JavaScript's `s.length` (UTF-16 code units).
pub(crate) fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The byte offset of UTF-16 offset `n` in `s` (clamped to `s.len()`), for
/// porting `s.slice(0, n)`. Offsets inside a surrogate pair round up.
pub(crate) fn utf16_to_byte(s: &str, n: usize) -> usize {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= n {
            return i;
        }
        units += c.len_utf16();
    }
    s.len()
}

/// A JavaScript number as JSON: integral values are the integers JavaScript
/// prints (`JSON.stringify(1)` is `1`, never `1.0`; above 2^53 the shortest
/// digits, `12345678901234567000`), so serde and JavaScript print alike.
pub(crate) fn number(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 {
        let digits = number_to_string(n);
        if let Ok(i) = digits.parse::<i64>() {
            return i.into();
        }
        if let Ok(u) = digits.parse::<u64>() {
            return u.into();
        }
    }
    serde_json::Number::from_f64(n).map_or(serde_json::Value::Null, serde_json::Value::Number)
}

/// JavaScript's `JSON.stringify(v)`, for JSON the Node providers embed as a
/// string (tool-call arguments): numbers print as JavaScript numbers (`1`, not
/// `1.0`; `1e+21`) and object keys that are array indices come first in
/// ascending order, the rest in insertion order.
pub(crate) fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, v);
    out
}

fn write_json(out: &mut String, v: &Value) {
    match v {
        Value::Number(n) => {
            out.push_str(&n.as_f64().map_or_else(|| "null".into(), number_to_string));
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(out, x);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, k) in js_keys(o).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(k.as_str()).to_string());
                out.push(':');
                write_json(out, &o[k]);
            }
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `v` as `JSON.parse` would give it to JavaScript: every number a double
/// (integral ones as integers), object keys in JavaScript property order.
pub(crate) fn normalize(v: Value) -> Value {
    match v {
        Value::Number(n) => n.as_f64().map_or(Value::Null, number),
        Value::Array(a) => Value::Array(a.into_iter().map(normalize).collect()),
        Value::Object(mut o) => {
            let keys: Vec<String> = js_keys(&o).into_iter().cloned().collect();
            Value::Object(
                keys.into_iter()
                    .filter_map(|k| o.remove(&k).map(|x| (k, normalize(x))))
                    .collect(),
            )
        }
        other => other,
    }
}

/// JavaScript's own-property order: array-index keys ascending, then the
/// rest in insertion order.
fn js_keys(o: &serde_json::Map<String, Value>) -> Vec<&String> {
    let mut keys: Vec<&String> = o.keys().collect();
    keys.sort_by_key(|k| array_index(k).map_or((1, 0), |i| (0, i)));
    keys
}

/// `k` as an ECMAScript array index (canonical decimal below 2^32 - 1).
fn array_index(k: &str) -> Option<u32> {
    if k != "0" && (k.starts_with('0') || !k.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    k.parse::<u32>().ok().filter(|&i| i != u32::MAX)
}

/// JavaScript's `Number.prototype.toString()` (`Number::toString(x)` in the
/// spec) over the shortest round-trip digits Rust's `{:e}` gives.
fn number_to_string(f: f64) -> String {
    if !f.is_finite() {
        return "null".into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len();
    // The decimal point sits after `n` digits: value = 0.digits * 10^n.
    let n = exp.parse::<i64>().unwrap_or(0) + 1;
    let zeros = |c: i64| "0".repeat(usize::try_from(c).unwrap_or(0));
    let body = match usize::try_from(n) {
        Ok(p) if k <= p && p <= 21 => digits + &zeros(n - i64::try_from(k).unwrap_or(0)),
        Ok(p) if p > 0 && p <= 21 => format!("{}.{}", &digits[..p], &digits[p..]),
        _ if n > -6 && n <= 0 => format!("0.{}{digits}", zeros(-n)),
        _ => {
            let e = n - 1;
            let sign = if e < 0 { '-' } else { '+' };
            let (head, tail) = digits.split_at(1);
            let dot = if tail.is_empty() { "" } else { "." };
            format!("{head}{dot}{tail}e{sign}{}", e.abs())
        }
    };
    if f < 0.0 { format!("-{body}") } else { body }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_matches_javascript() {
        assert_eq!(trim("\u{feff} a \u{2028}"), "a");
        assert_eq!(trim("\u{85}a"), "\u{85}a");
    }

    #[test]
    fn integral_numbers_have_no_fraction() {
        assert_eq!(number(1.0).to_string(), "1");
        assert_eq!(number(0.4).to_string(), "0.4");
    }

    #[test]
    fn numbers_print_like_javascript() {
        let cases = [
            (1.0, "1"),
            (-2.5, "-2.5"),
            (-0.0, "0"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123_456_789_012_345_680_000.0, "123456789012345680000"),
            (1e-7, "1e-7"),
            (0.000_001, "0.000001"),
            (1.5e300, "1.5e+300"),
            (-1.25e-10, "-1.25e-10"),
            (0.1 + 0.2, "0.30000000000000004"),
            (18_446_744_073_709_551_615.0, "18446744073709552000"),
        ];
        for (f, js) in cases {
            assert_eq!(number_to_string(f), js, "{f:e}");
        }
    }

    #[test]
    fn stringify_orders_index_keys_first() {
        let v: Value = serde_json::from_str(
            r#"{"z":1.0,"10":"t","01":"x","2":{"b":2.50,"1":[1.0,1e21]},"4294967295":"m","4294967294":"i"}"#,
        )
        .unwrap();
        assert_eq!(
            stringify(&v),
            r#"{"2":{"1":[1,1e+21],"b":2.5},"10":"t","4294967294":"i","z":1,"01":"x","4294967295":"m"}"#
        );
    }

    #[test]
    fn normalize_gives_javascript_values() {
        let v: Value =
            serde_json::from_str(r#"{"b":1.0,"1":[2.5,12345678901234567890],"a":null}"#).unwrap();
        let n = normalize(v);
        assert_eq!(n["b"].as_i64(), Some(1));
        assert_eq!(n["1"][1].as_f64(), Some(12_345_678_901_234_567_000.0));
        assert_eq!(
            n.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["1", "b", "a"]
        );
    }

    #[test]
    fn utf16_offsets() {
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(utf16_to_byte("a😀b", 3), 5);
        assert_eq!(utf16_to_byte("ab", 9), 2);
    }
}
