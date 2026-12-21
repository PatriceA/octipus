//! `@earendil-works/pi-codemode`'s `source.ts` and `identifier.ts`: the
//! optional first-line `// @options: {...}` and the identifier a script uses
//! for a tool.

use serde_json::Value;

pub const OPTIONS_PREFIX: &str = "// @options:";
const SUPPORTED_FIELDS_TEXT: &str = "`max_output_tokens` and `timeout_ms`";
/// Largest delay `setTimeout` supports, which bounds `timeout_ms`.
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `CodemodeSourceError`: the message only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError(pub String);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub max_output_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub code: String,
    pub options: Options,
}

/// JavaScript's `String.prototype.trimStart` (Unicode white space + line
/// terminators + BOM).
fn trim_start_js(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `isSafeInteger` of the source: a non-negative safe integer.
fn safe_integer(value: &Value) -> Option<u64> {
    let n = value.as_f64()?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // checked integral and in range
    (n >= 0.0 && n.fract() == 0.0 && n <= MAX_SAFE_INTEGER).then_some(n as u64)
}

fn parse_options(directive: &str) -> Result<Options, SourceError> {
    let shape = || {
        SourceError(format!(
            "@options must be a JSON object with supported fields {SUPPORTED_FIELDS_TEXT}"
        ))
    };
    if directive.is_empty() {
        return Err(shape());
    }
    let value: Value = serde_json::from_str(directive).map_err(|e| {
        SourceError(format!(
            "@options must be valid JSON with supported fields {SUPPORTED_FIELDS_TEXT}: {e}"
        ))
    })?;
    let Value::Object(fields) = value else {
        return Err(shape());
    };
    if let Some(key) = fields
        .keys()
        .find(|k| !matches!(k.as_str(), "max_output_tokens" | "timeout_ms"))
    {
        return Err(SourceError(format!(
            "@options only supports {SUPPORTED_FIELDS_TEXT}; got `{key}`"
        )));
    }
    let mut options = Options::default();
    if let Some(v) = fields.get("max_output_tokens") {
        options.max_output_tokens = Some(safe_integer(v).ok_or_else(|| {
            SourceError(
                "@options field `max_output_tokens` must be a non-negative safe integer".into(),
            )
        })?);
    }
    if let Some(v) = fields.get("timeout_ms") {
        match safe_integer(v) {
            Some(ms) if ms > 0 && ms <= MAX_TIMEOUT_MS => options.timeout_ms = Some(ms),
            _ => {
                return Err(SourceError(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                )));
            }
        }
    }
    Ok(options)
}

/// `parseCodemodeSource`.
///
/// # Errors
/// Empty input, invalid options, or an options line that is not the first.
pub fn parse(input: &str) -> Result<Source, SourceError> {
    if crate::codemode::js_trim(input).is_empty() {
        return Err(SourceError(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.".into(),
        ));
    }
    if let Some(misplaced) = input
        .split('\n')
        .enumerate()
        .skip(1)
        .find(|(_, line)| trim_start_js(line).starts_with(OPTIONS_PREFIX))
        .map(|(i, _)| i)
    {
        return Err(SourceError(format!(
            "The {OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
            misplaced + 1
        )));
    }
    let newline = input.find('\n');
    let first = &input[..newline.unwrap_or(input.len())];
    let first = first.strip_suffix('\r').unwrap_or(first);
    let trimmed = trim_start_js(first);
    let Some(directive) = trimmed.strip_prefix(OPTIONS_PREFIX) else {
        return Ok(Source {
            code: input.to_owned(),
            options: Options::default(),
        });
    };
    let code = newline.map_or("", |n| &input[n..]);
    if crate::codemode::js_trim(code).is_empty() {
        return Err(SourceError(
            "The @options line must be followed by JavaScript source on subsequent lines".into(),
        ));
    }
    Ok(Source {
        code: code.to_owned(),
        options: parse_options(crate::codemode::js_trim(directive))?,
    })
}

/// `toCodemodeIdentifier`: characters not valid in a JavaScript identifier
/// become `_`.
#[must_use]
pub fn to_identifier(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let valid = c.is_ascii_alphabetic()
            || c == '_'
            || c == '$'
            || (!out.is_empty() && c.is_ascii_digit());
        out.push(if valid { c } else { '_' });
    }
    if out.is_empty() { "_".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_identifiers() {
        let s = parse("// @options: {\"timeout_ms\": 10}\nreturn 1;").unwrap();
        assert_eq!(s.code, "\nreturn 1;");
        assert_eq!(s.options.timeout_ms, Some(10));
        assert_eq!(parse("return 1;").unwrap().options, Options::default());
        assert!(parse("  ").is_err());
        assert!(parse("// @options: {}").is_err());
        assert!(
            parse("\n// @options: {}\nx")
                .unwrap_err()
                .0
                .contains("line 2")
        );
        assert!(
            parse("// @options: {\"unknown\":1}\nx")
                .unwrap_err()
                .0
                .contains("`unknown`")
        );
        assert!(parse("// @options: {\"timeout_ms\":0}\nx").is_err());
        assert!(parse("// @options: {\"max_output_tokens\":1.5}\nx").is_err());
        assert_eq!(to_identifier("my-tool"), "my_tool");
        assert_eq!(to_identifier("9a"), "_a");
        assert_eq!(to_identifier(""), "_");
        assert_eq!(to_identifier("mcp__docs__search"), "mcp__docs__search");
        // `for…of` walks code points: an astral character is one `_`.
        assert_eq!(to_identifier("a\u{1f600}"), "a_");
        assert_eq!(to_identifier("é"), "_");
    }
}
