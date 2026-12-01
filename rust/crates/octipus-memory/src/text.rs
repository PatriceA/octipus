//! JavaScript string semantics the memory code relies on.

/// ECMAScript `WhiteSpace` + `LineTerminator` (`\s`, `trim`): Unicode
/// `White_Space` without U+0085, plus U+FEFF.
#[must_use]
pub fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// `String.prototype.trim`.
#[must_use]
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// `.length`: UTF-16 code units.
#[must_use]
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `.slice(0, n)` in UTF-16 units; a cut through a surrogate pair keeps the
/// whole character out (JavaScript would keep a lone surrogate).
#[must_use]
pub fn js_slice(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// `Number.prototype.toFixed(2)`: an exact tie rounds away from zero, where
/// Rust's formatter rounds it to even. Exact ties at the third decimal are
/// multiples of 1/8 (`0.125`, `0.625`, …).
#[must_use]
pub fn js_to_fixed2(x: f64) -> String {
    let thousandths = x.abs() * 1000.0;
    #[allow(clippy::float_cmp)]
    let tie = (x * 8.0).fract() == 0.0 && thousandths.fract() == 0.0 && thousandths % 10.0 == 5.0;
    if tie {
        format!("{:.2}", x + 0.001_f64.copysign(x))
    } else {
        format!("{x:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_rounds_ties_like_javascript() {
        assert_eq!(js_to_fixed2(0.625), "0.63");
        assert_eq!(js_to_fixed2(0.125), "0.13");
        assert_eq!(js_to_fixed2(0.875), "0.88");
        assert_eq!(js_to_fixed2(0.85), "0.85");
        assert_eq!(js_to_fixed2(0.5), "0.50");
        assert_eq!(js_to_fixed2(-0.125), "-0.13");
    }

    #[test]
    fn js_whitespace_and_lengths() {
        assert_eq!(js_trim("\u{feff} a \u{85}"), "a \u{85}");
        assert_eq!(js_len("a😀"), 3);
        assert_eq!(js_slice("a😀b", 2), "a");
        assert_eq!(js_slice("abc", 5), "abc");
    }
}
