//! Node's `safeRegExp` (`src/utils/sanitize.ts`) over a flagless JavaScript
//! `RegExp`, shared by the permission conditions and `search_files`.

use std::sync::OnceLock;

/// A flagless JavaScript `RegExp`: ECMAScript syntax, pattern and subject
/// read as UTF-16 code units (`.`, `\w`, `\d`, `\s`, `\b` and quantifiers
/// over astral characters behave as in Node, not as in Rust's Unicode
/// classes; Rust-only syntax such as `(?i)` is refused). A pattern this
/// engine refuses fails closed.
pub(crate) struct JsRegex(regress::Regex);

impl JsRegex {
    pub(crate) fn new(pattern: &str) -> Option<Self> {
        // regress combines adjacent escaped surrogates even without the `u`
        // flag. Feed surrogate escapes as literal code units so its parser
        // preserves flagless JS semantics, including classes and quantifiers.
        let units: Vec<u16> = pattern.encode_utf16().collect();
        let mut input = Vec::with_capacity(units.len());
        let mut i = 0;
        while i < units.len() {
            if units[i] == u16::from(b'\\') && i + 1 < units.len() {
                if units[i + 1] == u16::from(b'u') && i + 5 < units.len() {
                    let value = units[i + 2..i + 6].iter().try_fold(0_u32, |n, &c| {
                        char::from_u32(u32::from(c))?
                            .to_digit(16)
                            .map(|d| n * 16 + d)
                    });
                    if let Some(value @ 0xD800..=0xDFFF) = value {
                        input.push(value);
                        i += 6;
                        continue;
                    }
                }
                // Consume an escape together; an escaped backslash must not
                // make the following literal `uD800` look like an escape.
                input.extend(units[i..i + 2].iter().copied().map(u32::from));
                i += 2;
            } else {
                input.push(u32::from(units[i]));
                i += 1;
            }
        }
        regress::Regex::from_unicode(input.into_iter(), regress::Flags::default())
            .ok()
            .map(Self)
    }

    /// `RegExp.prototype.test`.
    pub(crate) fn test(&self, subject: &str) -> bool {
        let units: Vec<u16> = subject.encode_utf16().collect();
        self.0.find_from_ucs2(&units, 0).next().is_some()
    }
}

/// `safeRegExp`: `None` for a pattern over 200 UTF-16 units, with `.*`
/// three times in a row, with a repeated group that itself holds a `+`, or
/// invalid as a JavaScript `RegExp`.
pub(crate) fn safe_regexp(pattern: &str) -> Option<JsRegex> {
    static GUARDS: OnceLock<Option<(JsRegex, JsRegex)>> = OnceLock::new();
    let (dots, nested) = GUARDS
        .get_or_init(|| {
            Some((
                JsRegex::new(r"(\.\*){3,}")?,
                JsRegex::new(r"(\([^)]*\+[^)]*\))\1*\+")?,
            ))
        })
        .as_ref()?;
    if pattern.encode_utf16().count() > 200 || dots.test(pattern) || nested.test(pattern) {
        return None;
    }
    JsRegex::new(pattern)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_semantics() {
        let t = |p: &str, s: &str| safe_regexp(p).is_some_and(|r| r.test(s));
        assert!(!t(r"^\w+$", "é"));
        assert!(!t(r"^\d$", "٣"));
        assert!(!t("^.$", "😀"));
        assert!(t("^..$", "😀"));
        assert!(safe_regexp("(?i)a").is_none());
        assert!(safe_regexp(".*.*.*").is_none());
        assert!(safe_regexp("(a+)+").is_none());
        assert!(safe_regexp(&"a".repeat(201)).is_none());
        assert!(safe_regexp(&"a".repeat(200)).is_some());
        assert!(safe_regexp("(").is_none());
    }

    #[test]
    fn length_guard_counts_utf16_units() {
        for pattern in ["😀".repeat(100), format!("{}a", "😀".repeat(99))] {
            assert!(safe_regexp(&pattern).is_some(), "{pattern:?}");
        }
        for pattern in [format!("{}a", "😀".repeat(100)), "😀".repeat(101)] {
            assert!(safe_regexp(&pattern).is_none(), "{pattern:?}");
        }
    }

    #[test]
    fn tests_are_stateless_and_preserve_js_whitespace() {
        let regex = safe_regexp(r"^\s$").unwrap();
        for _ in 0..3 {
            assert!(regex.test("\u{feff}"));
            assert!(regex.test("\u{a0}"));
            assert!(!regex.test("\u{85}"));
            assert!(!regex.test(""));
        }
        let empty = safe_regexp("").unwrap();
        assert!(empty.test(""));
        assert!(empty.test("😀"));
    }

    #[test]
    fn escaped_surrogates_remain_separate_atoms() {
        for pattern in [r"^\uD83D\uDE00$", r"^\uD83D\uDE00{1}$"] {
            assert!(safe_regexp(pattern).unwrap().test("😀"));
        }
        assert!(!safe_regexp(r"^[\uD83D\uDE00]$").unwrap().test("😀"));
        assert!(
            safe_regexp(r"^\\uD83D\\uDE00$")
                .unwrap()
                .test(r"\uD83D\uDE00")
        );
        assert!(!safe_regexp(r"^\\uD83D\\uDE00$").unwrap().test("😀"));
        assert!(safe_regexp(r"^\u002a$").unwrap().test("*"));
    }

    /// Opt-in measurement, with correctness checks but no flaky timing limit.
    #[test]
    #[ignore = "manual regex search microbenchmark"]
    fn benchmark_filename_matching() {
        let started = std::time::Instant::now();
        let mut matches = 0;
        for _ in 0..1_000 {
            let regex = safe_regexp(std::hint::black_box(r"^\uD83D\uDE00\.txt$")).unwrap();
            for name in ["A.txt", "é.txt", "٣.txt", "😀.txt"] {
                matches += usize::from(regex.test(std::hint::black_box(name)));
            }
        }
        assert_eq!(matches, 1_000);
        eprintln!(
            "1000 compilations, 4000 filename tests: {:?}",
            started.elapsed()
        );
    }
}
