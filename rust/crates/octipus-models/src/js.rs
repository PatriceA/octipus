//! The few JavaScript semantics the Node providers rely on and Rust does not
//! share: `String.prototype.trim`, UTF-16 offsets and `JSON.stringify`.

use serde_json::Value;

pub mod date;

/// `c` is whitespace or a line terminator for JavaScript's `trim()`
/// (`WhiteSpace` + `LineTerminator`): unlike `char::is_whitespace` it
/// includes U+FEFF and excludes U+0085.
#[must_use]
pub const fn js_space(c: char) -> bool {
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
#[must_use]
pub fn trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// JavaScript's `s.length` (UTF-16 code units).
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The byte offset of UTF-16 offset `n` in `s` (clamped to `s.len()`), for
/// porting `s.slice(0, n)`. Offsets inside a surrogate pair round up.
#[must_use]
pub fn utf16_to_byte(s: &str, n: usize) -> usize {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= n {
            return i;
        }
        units += c.len_utf16();
    }
    s.len()
}

/// JavaScript's `parseInt(text, 10)`; `None` is `NaN`.
#[must_use]
pub fn parse_int(text: &str) -> Option<f64> {
    let t = text.trim_start_matches(js_space);
    let (sign, digits) = match t.as_bytes().first() {
        Some(b'-') => (-1.0, &t[1..]),
        Some(b'+') => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    (end > 0).then(|| sign * digits[..end].parse::<f64>().unwrap_or(f64::INFINITY))
}

/// JS `Number(text)` (`StringToNumber`): trimmed, empty is 0, `Infinity`
/// with an optional sign, unsigned `0x`/`0o`/`0b` literals, else a decimal
/// literal (too large is ±Infinity). `None` is `NaN`.
#[must_use]
pub fn string_to_number(text: &str) -> Option<f64> {
    let t = trim(text);
    match t {
        "" => return Some(0.0),
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let radix = match t.get(..2) {
        Some("0x" | "0X") => 16,
        Some("0o" | "0O") => 8,
        Some("0b" | "0B") => 2,
        _ => 10,
    };
    if radix != 10 {
        let digits = &t[2..];
        if digits.is_empty() {
            return None;
        }
        // ponytail: folding rounds at every digit past 2^53 where JS rounds
        // once; exact for every value a setting holds. Big-int parse if not.
        return digits.chars().try_fold(0.0_f64, |acc, c| {
            c.to_digit(radix)
                .map(|d| acc * f64::from(radix) + f64::from(d))
        });
    }
    // Rust's float grammar adds only `inf`/`nan` spellings, excluded here.
    if !t
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    t.parse::<f64>().ok()
}

/// A JavaScript number as JSON: integral values are the integers JavaScript
/// prints (`JSON.stringify(1)` is `1`, never `1.0`; above 2^53 the shortest
/// digits, `12345678901234567000`), so serde and JavaScript print alike.
#[must_use]
pub fn number(n: f64) -> serde_json::Value {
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

/// JavaScript truthiness of a JSON value.
#[must_use]
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JavaScript's `JSON.stringify(v)`, for JSON the Node providers embed as a
/// string (tool-call arguments): numbers print as JavaScript numbers (`1`, not
/// `1.0`; `1e+21`) and object keys that are array indices come first in
/// ascending order, the rest in insertion order.
///
/// Not as JavaScript, a whole number of up to 64 bits keeps its digits: it is
/// an id more often than not, and beyond 2^53 a rounded one names another thing.
#[must_use]
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, v);
    out
}

fn write_json(out: &mut String, v: &Value) {
    match v {
        Value::Number(n) if !n.is_f64() => out.push_str(&n.to_string()),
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

/// The arguments of a tool call as text that is parsed again: the values of
/// [`normalize`], with a large double still written as one.
#[must_use]
pub fn arguments_text(v: &Value) -> String {
    normalize(v.clone()).to_string()
}

/// `v` for a browser that shows it to a person who decides: a whole number that
/// JavaScript would round (beyond ±(2^53 - 1)) as text with all its digits, so
/// that what is shown is what is sent. A double reaches both alike.
#[must_use]
pub fn shown(v: &Value) -> Value {
    const SAFE: u64 = (1 << 53) - 1;
    match v {
        Value::Number(n)
            if n.as_i64().map(i64::unsigned_abs).or_else(|| n.as_u64()) > Some(SAFE) =>
        {
            Value::String(n.to_string())
        }
        Value::Array(a) => a.iter().map(shown).collect(),
        Value::Object(o) => o.iter().map(|(k, x)| (k.clone(), shown(x))).collect(),
        other => other.clone(),
    }
}

/// `v` as `JSON.parse` would give it to JavaScript: every number a double
/// (integral ones as integers), object keys in JavaScript property order. A
/// whole number of up to 64 bits stays as it is, as in [`stringify`]. A double
/// from 2^53 up stays a double: it may be rounded already, and as an integer
/// it would look exact.
#[must_use]
pub fn normalize(v: Value) -> Value {
    match v {
        Value::Number(n) if n.is_f64() => match n.as_f64() {
            Some(f) if f.abs() >= 9_007_199_254_740_992.0 => Value::Number(n),
            f => f.map_or(Value::Null, number),
        },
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
/// spec) over ryu's shortest round-trip digits. Rust's `{:e}` is not usable:
/// on an exact tie between two shortest candidates it rounds half up, the
/// spec (and ryu) pick the even digit (0.16704177856445312, not ...313).
#[must_use]
pub fn number_to_string(f: f64) -> String {
    if !f.is_finite() {
        return "null".into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let mut buf = ryu::Buffer::new();
    let (digits, n) = ryu_digits(buf.format_finite(f.abs()));
    let k = digits.len();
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

/// Split ryu output (`123.0`, `0.001`, `1.5e-7`, `1e21`) into its significant
/// digits and `n`, where value = 0.digits * 10^n.
fn ryu_digits(s: &str) -> (String, i64) {
    let (mant, exp) = s.split_once('e').unwrap_or((s, "0"));
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    let all = format!("{int}{frac}");
    let lead = all.len() - all.trim_start_matches('0').len();
    let digits = all.trim_matches('0').to_string();
    let int_len = i64::try_from(int.len()).unwrap_or(0);
    let lead = i64::try_from(lead).unwrap_or(0);
    (digits, exp.parse::<i64>().unwrap_or(0) + int_len - lead)
}

/// `encodeURIComponent`.
#[must_use]
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `Buffer.from(text, 'base64')`: lenient (whitespace and invalid
/// characters skipped, URL-safe letters accepted, stops at `=`).
#[must_use]
pub fn buffer_from_base64(text: &str) -> Vec<u8> {
    use base64::Engine as _;
    let mut clean: Vec<u8> = text
        .bytes()
        .take_while(|&b| b != b'=')
        .filter_map(|b| match b {
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            b if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' => Some(b),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    engine.decode(&clean).unwrap_or_default()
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
            // Exact ties between two shortest candidates: even digit wins.
            (
                f64::from_bits(4_595_186_334_624_120_832),
                "0.16704177856445312",
            ),
            (
                f64::from_bits(4_623_167_093_074_821_120),
                "12.394485473632812",
            ),
            (
                f64::from_bits(4_605_007_378_641_846_272),
                "0.7585220336914062",
            ),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (123.0, "123"),
            (0.001, "0.001"),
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
    fn a_large_double_stays_a_double() {
        let v: Value = serde_json::from_str(
            "[9007199254740991.0,9007199254740992.0,-9007199254740992.0,1e16,9007199254740993]",
        )
        .unwrap();
        let n = normalize(v);
        let doubles: Vec<bool> = n.as_array().unwrap().iter().map(Value::is_f64).collect();
        assert_eq!(doubles, [false, true, true, true, false]);
        // The digits a text argument carries are the same as before.
        assert_eq!(
            stringify(&n),
            "[9007199254740991,9007199254740992,-9007199254740992,10000000000000000,9007199254740993]"
        );
    }

    #[test]
    fn shown_numbers_keep_their_digits_in_a_browser() {
        let v: Value = serde_json::from_str(
            r#"{"b":9007199254740991,"a":[9007199254740993,{"x":-9007199254740992}],"u":18446744073709551615,
                "min":-9223372036854775808,"h":2.5,"s":"t","n":null,"t":true}"#,
        )
        .unwrap();
        assert_eq!(
            shown(&v).to_string(),
            r#"{"b":9007199254740991,"a":["9007199254740993",{"x":"-9007199254740992"}],"u":"18446744073709551615","min":"-9223372036854775808","h":2.5,"s":"t","n":null,"t":true}"#
        );
    }

    #[test]
    fn normalize_gives_javascript_values() {
        let v: Value =
            serde_json::from_str(r#"{"b":1.0,"1":[2.5,12345678901234567890],"a":null}"#).unwrap();
        let n = normalize(v);
        assert_eq!(n["b"].as_i64(), Some(1));
        assert_eq!(n["1"][1].as_u64(), Some(12_345_678_901_234_567_890));
        assert_eq!(
            n.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["1", "b", "a"]
        );
    }

    #[test]
    fn whole_numbers_of_64_bits_keep_their_digits() {
        let given = r#"{"a":[9007199254740993,-9223372036854775808,18446744073709551615],"b":[1.0,-0.0,1e3,0.1,1e21]}"#;
        let sent = r#"{"a":[9007199254740993,-9223372036854775808,18446744073709551615],"b":[1,0,1000,0.1,1e+21]}"#;
        let v: Value = serde_json::from_str(given).unwrap();
        assert_eq!(stringify(&v), sent);
        assert_eq!(stringify(&normalize(v)), sent);
    }

    #[test]
    fn utf16_offsets() {
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(utf16_to_byte("a😀b", 3), 5);
        assert_eq!(utf16_to_byte("ab", 9), 2);
    }

    /// Fixed seed, exact IEEE bits, against what Node's `JSON.stringify` gave for
    /// them. Exercise both shortest-digit ties and notation boundaries without
    /// decimal parsing accidentally rounding the input before comparison. The
    /// boundaries are saved as text, the 200,000 seeded numbers as one SHA-1
    /// for every 1,000 lines.
    #[test]
    fn numeric_json_matches_node_for_seeded_bits_and_boundaries() {
        use sha1::Digest as _;

        let mut bits = vec![0, 1, u64::MAX, f64::INFINITY.to_bits(), f64::NAN.to_bits()];
        for value in [
            f64::MIN_POSITIVE,
            f64::MAX,
            1e-7,
            1e-6,
            1e20,
            1e21,
            9_007_199_254_740_992.0,
            0.167_041_778_564_453_12,
            12.394_485_473_632_812,
            0.758_522_033_691_406_2,
        ] {
            for offset in -8_i64..=8 {
                let raw = value.to_bits().checked_add_signed(offset).unwrap();
                bits.extend([raw, raw | (1 << 63)]);
            }
        }
        let boundaries = bits.len();
        let mut seed = 0x9376_fd12_3456_789a_u64;
        for i in 1..=100_000_u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            bits.push(seed);
            // Dyadic fractions densely cover shortest-digit halfway cases.
            bits.push((f64::from(i) / 524_288.0).to_bits());
        }
        let saved: Value =
            serde_json::from_str(include_str!("../tests/fixtures/node-answers/numbers.json"))
                .unwrap();
        let text = |raw: &u64| stringify(&number(f64::from_bits(*raw)));
        for raw in &bits[..boundaries] {
            let expected = saved["boundaries"][format!("{raw:016x}")].as_str();
            assert_eq!(Some(text(raw).as_str()), expected, "bits {raw:016x}");
        }
        let blocks = saved["seeded sha1 per 1000"].as_array().unwrap();
        let seeded = &bits[boundaries..];
        assert_eq!(seeded.len(), blocks.len() * 1000);
        for (i, (block, expected)) in seeded.chunks(1000).zip(blocks).enumerate() {
            let lines = block.iter().map(text).collect::<Vec<_>>().join("\n");
            let sha1 = format!("{:x}", sha1::Sha1::digest(lines.as_bytes()));
            assert_eq!(sha1, expected.as_str().unwrap(), "seeded block {i}");
        }
    }
}
