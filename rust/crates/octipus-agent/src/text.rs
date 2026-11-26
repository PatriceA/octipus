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
pub(crate) fn js_slice(s: &str, start: usize, end: usize) -> &str {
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

#[cfg(test)]
mod tests {
    use super::*;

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
