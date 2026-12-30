//! Content-channel leaks the agent loop must not see, ported from
//! `stripJsonThinkingLeak` (`src/models/litellm-client.ts`) and
//! `src/models/deepseek-template-recovery.ts`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::args::repair_truncated_json;
use crate::{ToolCall, ToolChoice, js};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

const THINKING_KEYS: [&str; 3] = ["thought", "thinking", "reasoning"];

fn pure_thinking(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|o| !o.is_empty() && o.keys().all(|k| THINKING_KEYS.contains(&k.as_str())))
}

/// The first balanced `{...}` in `s` (strings and escapes respected).
fn leading_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let (mut depth, mut in_str, mut esc) = (0_i32, false, false);
    for (i, b) in s.bytes().enumerate().skip(start) {
        if esc {
            esc = false;
            continue;
        }
        match b {
            b'\\' if in_str => esc = true,
            b'"' => in_str = !in_str,
            _ if in_str => {}
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

static THINKING_PREAMBLE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"^\s*\{\s*"(?:thought|thinking|reasoning)"\s*:"#));

/// Node's `stripJsonThinkingLeak`: content that is nothing but a JSON
/// thinking object becomes empty, a leading one is peeled off, and a
/// truncated leading one blanks the content. Other JSON is left alone.
#[must_use]
pub fn strip_json_thinking_leak(content: &str) -> String {
    let trimmed = js::trim(content);
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        return if pure_thinking(&parsed) {
            String::new()
        } else {
            content.to_owned()
        };
    }
    if !THINKING_PREAMBLE.is_match(trimmed) {
        return content.to_owned();
    }
    match leading_json_object(trimmed) {
        Some(lead)
            if serde_json::from_str::<Value>(lead)
                .as_ref()
                .is_ok_and(pure_thinking) =>
        {
            js::trim(&trimmed[lead.len()..]).to_owned()
        }
        _ => String::new(),
    }
}

// `\b` stays ASCII as in JavaScript.
static TEMPLATE_LEAK: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)</?｜+(?:DSML｜+(?:tool_calls?|tool_call|invoke|parameter|function|tool_outputs?)|tool[▁_]calls?[▁_]begin|tool[▁_]call[▁_]begin|tool[▁_]calls?[▁_]end|tool[▁_]sep|tool[▁_]outputs?[▁_]begin)(?-u:\b)",
    )
});
static DSML_INVOKE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)<｜+(?:DSML｜+)?invoke\s+name="([^"]+)"[^>]*>([\s\S]*?)</｜+(?:DSML｜+)?invoke>"#)
});
static DSML_PARAM: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)<｜+(?:DSML｜+)?parameter\s+name="([^"]+)"(?:\s+string="(true|false)")?[^>]*>([\s\S]*?)</｜+(?:DSML｜+)?parameter>"#,
    )
});
static V3_CALL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)<｜tool[▁_]call[▁_]begin｜>\s*function\s*<｜tool[▁_]sep｜>([^\s<`]+)\s*```(?:json)?\s*([\s\S]*?)\s*```\s*<｜tool[▁_]call[▁_]end｜>",
    )
});
static NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"^-?\d+(?:\.\d+)?$"));

/// Node's `DEEPSEEK_TEMPLATE_LEAK`: `DeepSeek`'s native tool-call markup
/// (DSML or the V3 `<｜tool▁call▁begin｜>` tokens) in the content channel.
#[must_use]
pub fn is_deepseek_template_leak(content: &str) -> bool {
    TEMPLATE_LEAK.is_match(content)
}

/// Node's `isDeepSeekReasoningModel`.
#[must_use]
pub fn is_deepseek_reasoning_model(model: &str) -> bool {
    let lower = model.to_lowercase();
    ["reasoner", "r1", "thinking", "flash", "v4"]
        .iter()
        .any(|k| lower.contains(k))
}

/// Node's `coerceDeepseekToolChoice`: thinking mode rejects a forced call.
#[must_use]
pub fn coerce_deepseek_tool_choice(model: &str, choice: Option<ToolChoice>) -> Option<ToolChoice> {
    match choice {
        Some(ToolChoice::Required) if is_deepseek_reasoning_model(model) => Some(ToolChoice::Auto),
        other => other,
    }
}

/// A `string="false"` parameter: number, boolean, null or JSON, else the raw text.
fn coerce_param(raw: &str) -> Value {
    let t = js::trim(raw);
    match t {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ if NUMBER.is_match(t) => t
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| t.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| js::normalize(t.parse::<f64>().unwrap_or(0.0).into())),
        _ => serde_json::from_str(t).unwrap_or_else(|_| Value::String(raw.to_owned())),
    }
}

/// Node's `parseDsmlToolCalls`: `DeepSeek` markup back into tool calls
/// (`dsml_<n>` / `v3_<n>` ids, one counter across both formats).
#[must_use]
pub fn parse_dsml_tool_calls(content: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for m in DSML_INVOKE.captures_iter(content) {
        let mut args = Map::new();
        for p in DSML_PARAM.captures_iter(&m[2]) {
            let raw = &p[3];
            let value = if p.get(2).is_some_and(|s| s.as_str() == "false") {
                coerce_param(raw)
            } else {
                Value::String(raw.to_owned())
            };
            args.insert(p[1].to_owned(), value);
        }
        calls.push(ToolCall {
            id: format!("dsml_{}", calls.len()),
            name: m[1].to_owned(),
            arguments: Value::Object(args),
        });
    }
    for m in V3_CALL.captures_iter(content) {
        let raw = &m[2];
        let arguments = serde_json::from_str(raw)
            .ok()
            .or_else(|| repair_truncated_json(raw).and_then(|r| serde_json::from_str(&r).ok()))
            .unwrap_or_else(|| Value::Object(Map::new()));
        calls.push(ToolCall {
            id: format!("v3_{}", calls.len()),
            name: m[1].to_owned(),
            arguments,
        });
    }
    calls
}

#[cfg(test)]
mod tests {
    //! Node's own vectors: `thinking-filters.test.ts` and
    //! `deepseek-template-recovery.test.ts`.
    use super::*;
    use serde_json::json;

    #[test]
    fn number_parameters_keep_their_digits() {
        for (raw, value) in [
            ("9007199254740993", json!(9_007_199_254_740_993_i64)),
            (" 18446744073709551615 ", json!(u64::MAX)),
            ("007", json!(7)),
            ("-0", json!(0)),
            ("1.0", json!(1)),
            ("-2.5", json!(-2.5)),
        ] {
            assert_eq!(coerce_param(raw), value, "{raw}");
        }
        assert!(coerce_param("9007199254740993.0").is_f64());
    }

    #[test]
    fn strip_json_thinking_leak_vectors() {
        assert_eq!(strip_json_thinking_leak(r#"{"thought":"x"}"#), "");
        assert_eq!(strip_json_thinking_leak(r#"  {"thinking":"plan"}  "#), "");
        let react = r#"{"thought":"reason","action":"search"}"#;
        assert_eq!(strip_json_thinking_leak(react), react);
        let data = r#"{"data":1,"thought":"x"}"#;
        assert_eq!(strip_json_thinking_leak(data), data);
        assert_eq!(
            strip_json_thinking_leak(r#"{"thought":"hmm"}actual"#),
            "actual"
        );
        assert_eq!(strip_json_thinking_leak(r#"{"thought": "<channel|>{"#), "");
        assert_eq!(
            strip_json_thinking_leak("the answer is 42"),
            "the answer is 42"
        );
    }

    #[test]
    fn leak_detector_vectors() {
        assert!(is_deepseek_template_leak(
            "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"filesystem__read_file\">\n<｜｜DSML｜｜parameter name=\"path\" string=\"true\">/x</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>"
        ));
        assert!(is_deepseek_template_leak(
            "<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>x\n```json\n{}\n```\n<｜tool▁call▁end｜>"
        ));
        assert!(is_deepseek_template_leak("<｜tool_calls_begin｜>..."));
        assert!(!is_deepseek_template_leak(
            "I will invoke the parameter tool to read the file."
        ));
        assert!(!is_deepseek_template_leak(
            "The tool_calls field is required."
        ));
        assert!(!is_deepseek_template_leak(
            "```json\n{\"tool_calls\": []}\n```"
        ));
    }

    fn calls(content: &str) -> Value {
        Value::Array(
            parse_dsml_tool_calls(content)
                .into_iter()
                .map(|c| json!({ "id": c.id, "name": c.name, "arguments": c.arguments }))
                .collect(),
        )
    }

    #[test]
    fn parse_vectors() {
        assert_eq!(
            calls(
                "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"filesystem__read_file\">\n<｜｜DSML｜｜parameter name=\"path\" string=\"true\">/home/patrice/x.js</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>"
            ),
            json!([{ "id": "dsml_0", "name": "filesystem__read_file", "arguments": { "path": "/home/patrice/x.js" } }])
        );
        assert_eq!(
            calls(
                "<｜｜DSML｜｜invoke name=\"t\">\n<｜｜DSML｜｜parameter name=\"n\" string=\"false\">3</｜｜DSML｜｜parameter>\n<｜｜DSML｜｜parameter name=\"b\" string=\"false\">true</｜｜DSML｜｜parameter>\n<｜｜DSML｜｜parameter name=\"x\" string=\"false\">null</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>"
            ),
            json!([{ "id": "dsml_0", "name": "t", "arguments": { "n": 3, "b": true, "x": null } }])
        );
        let two = calls(
            "<｜｜DSML｜｜invoke name=\"a\"><｜｜DSML｜｜parameter name=\"p\" string=\"true\">1</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke><｜｜DSML｜｜invoke name=\"b\"><｜｜DSML｜｜parameter name=\"q\" string=\"true\">2</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke>",
        );
        assert_eq!(two[0]["name"], "a");
        assert_eq!(two[1]["name"], "b");
        assert_eq!(
            calls(
                "<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>filesystem__read_file\n```json\n{\"path\": \"/tmp/x\"}\n```\n<｜tool▁call▁end｜><｜tool▁calls▁end｜>"
            ),
            json!([{ "id": "v3_0", "name": "filesystem__read_file", "arguments": { "path": "/tmp/x" } }])
        );
        assert_eq!(
            calls(
                "<｜tool▁call▁begin｜>function<｜tool▁sep｜>x\n```json\n{\"path\": \"/tmp/y\n```\n<｜tool▁call▁end｜>"
            ),
            json!([{ "id": "v3_0", "name": "x", "arguments": { "path": "/tmp/y" } }])
        );
        assert_eq!(
            calls("I would normally invoke the tool, but cannot."),
            json!([])
        );
    }

    #[test]
    fn tool_choice_guard_vectors() {
        use ToolChoice::{Auto, None as Never, Required};
        assert_eq!(
            coerce_deepseek_tool_choice("deepseek-reasoner", Some(Required)),
            Some(Auto)
        );
        assert_eq!(
            coerce_deepseek_tool_choice("deepseek-v4-flash", Some(Required)),
            Some(Auto)
        );
        assert_eq!(
            coerce_deepseek_tool_choice("deepseek-chat", Some(Required)),
            Some(Required)
        );
        assert_eq!(
            coerce_deepseek_tool_choice("gpt-4o", Some(Required)),
            Some(Required)
        );
        for c in [Some(Auto), Some(Never), None] {
            assert_eq!(coerce_deepseek_tool_choice("deepseek-reasoner", c), c);
        }
        for m in [
            "deepseek-v4-flash",
            "deepseek-v4-pro",
            "deepseek-reasoner",
            "deepseek-r1",
            "x-thinking",
        ] {
            assert!(is_deepseek_reasoning_model(m), "{m}");
        }
        assert!(!is_deepseek_reasoning_model("deepseek-chat"));
    }
}
