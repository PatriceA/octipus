//! Tool-call argument parsing shared by every dialect, ported from
//! `src/models/tool-call-args.ts` and `src/utils/json-repair.ts`.

use octipus_core::{ClassifiedError, FailoverReason, RecoveryAction};
use serde_json::{Map, Value};

/// Parse a tool call's `arguments` string: empty is `{}`, a stream cut off
/// mid-argument is repaired, anything else unparsable is `TOOL_CALL_INVALID`
/// (retry now).
///
/// # Errors
/// The arguments are not JSON and not a repairable truncation of JSON.
pub fn parse_tool_call_arguments(
    raw: &str,
    tool: &str,
    provider: &str,
) -> Result<Value, ClassifiedError> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_str(raw).or_else(|err| {
        repair_truncated_json(raw)
            .and_then(|fixed| serde_json::from_str(&fixed).ok())
            .ok_or_else(|| {
                ClassifiedError::new(
                    FailoverReason::ToolCallInvalid,
                    RecoveryAction::RetryNow,
                    format!("Malformed tool call JSON from {provider} for tool \"{tool}\": {err}"),
                )
                .with_provider(provider)
            })
    })
}

/// Close what a truncated JSON document left open: an unterminated string, a
/// trailing comma or colon, unclosed `{`/`[`. `None` when that does not give
/// valid JSON (mismatched brackets, damage mid-document).
#[must_use]
pub fn repair_truncated_json(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let (mut in_string, mut escape) = (false, false);
    let mut stack = Vec::new();
    let mut last_non_ws: Option<(usize, char)> = None;
    for (i, ch) in input.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_string {
            match ch {
                '\\' => escape = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                continue;
            }
            '{' | '[' => stack.push(ch),
            '}' | ']' => {
                let open = stack.pop()?;
                if (ch == '}') != (open == '{') {
                    return None;
                }
            }
            _ => {}
        }
        if !ch.is_whitespace() {
            last_non_ws = Some((i, ch));
        }
    }
    let mut repaired = input.to_owned();
    if in_string {
        if escape {
            repaired.pop();
        }
        repaired.push('"');
    } else if let Some((i, last)) = last_non_ws {
        match last {
            ',' => {
                repaired.remove(i);
            }
            ':' => repaired.push_str("null"),
            _ => {}
        }
    }
    while let Some(open) = stack.pop() {
        repaired.push(if open == '{' { '}' } else { ']' });
    }
    serde_json::from_str::<Value>(&repaired)
        .is_ok()
        .then_some(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_repairs_and_rejects() {
        let p = |s: &str| parse_tool_call_arguments(s, "t", "p");
        assert_eq!(p("  ").unwrap(), json!({}));
        assert_eq!(p(r#"{"a":1}"#).unwrap(), json!({"a": 1}));
        assert_eq!(
            p(r#"{"path":"a.md","content":"line one\nli"#).unwrap()["content"],
            "line one\nli"
        );
        assert_eq!(p(r#"{"a":[1,2,"#).unwrap(), json!({"a": [1, 2]}));
        assert_eq!(p(r#"{"a":"#).unwrap(), json!({"a": null}));
        assert_eq!(p(r#"{"a":"x\"#).unwrap(), json!({"a": "x"}));
        let err = p(r#"{"a":1}}"#).unwrap_err();
        assert_eq!(err.reason, FailoverReason::ToolCallInvalid);
        assert_eq!(err.recovery, RecoveryAction::RetryNow);
        assert!(
            err.message
                .starts_with("Malformed tool call JSON from p for tool \"t\": ")
        );
        assert_eq!(repair_truncated_json(r#"{"a":[1}"#), None);
    }
}
