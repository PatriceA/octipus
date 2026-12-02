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
        regress::Regex::from_unicode(
            pattern.encode_utf16().map(u32::from),
            regress::Flags::default(),
        )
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
}
