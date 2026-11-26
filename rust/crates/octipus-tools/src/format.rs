//! The tool executor's handling of names and results
//! (src/core/tool-executor.ts, src/utils/sanitize.ts): near-miss name
//! recovery, the text a result becomes for the model, and the adapter that
//! hands a tool group to the agent loop (`octipus_agent::Tool`).
//!
//! Not here yet: spilling oversized output to the workspace (the plain
//! truncation below is Node's fallback when a spill fails), the untrusted
//! envelope (no wave-1 filesystem call is `suspicious`), tool media, and the
//! transcript row.

use std::fmt::Write as _;
use std::sync::Arc;

use octipus_agent::Tool;
use octipus_models::ToolSpec;
use octipus_models::js::stringify;
use serde_json::{Map, Value};

use crate::{ToolContext, ToolError, ToolGroup, call};

/// `DEFAULT_MAX_LENGTH`: result text past this many UTF-16 units is cut.
pub const DEFAULT_MAX_LENGTH: usize = 50_000;
/// `WORK_STREAM_META_KEY`: UI-only metadata a result may carry.
pub const WORK_STREAM_META_KEY: &str = "__workStream";
/// `BINARY_BLOB_MIN_CHARS`.
const BINARY_BLOB_MIN_CHARS: usize = 1024;

/// The file-mutating handlers (`FILE_CHANGE_TOOLS`).
pub const FILE_CHANGE_TOOLS: [&str; 7] = [
    "filesystem__write_file",
    "filesystem__edit_file",
    "filesystem__append_file",
    "filesystem__delete_file",
    "filesystem__copy_file",
    "filesystem__move_file",
    "filesystem__create_directory",
];

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `stripWorkStreamMeta`.
#[must_use]
pub fn strip_work_stream_meta(result: Value) -> Value {
    match result {
        Value::Object(mut o) if o.contains_key(WORK_STREAM_META_KEY) => {
            o.shift_remove(WORK_STREAM_META_KEY);
            Value::Object(o)
        }
        v => v,
    }
}

/// `sanitizeToolOutput(output, { maxLength: Infinity })`: a string as is,
/// null as empty, anything else as `JSON.stringify` writes it.
#[must_use]
pub fn sanitize_tool_output(output: &Value) -> String {
    match output {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => stringify(v),
    }
}

/// `stripBinaryBlobs`: unbroken base64-alphabet runs of 1024+ characters
/// become a short note.
#[must_use]
pub fn strip_binary_blobs(text: &str) -> String {
    if utf16_len(text) < BINARY_BLOB_MIN_CHARS {
        return text.to_owned();
    }
    let is_b64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=');
    let mut out = String::with_capacity(text.len());
    let mut run_start: Option<usize> = None;
    let flush = |out: &mut String, run: &str| {
        if run.len() >= BINARY_BLOB_MIN_CHARS {
            let _ = write!(
                out,
                "[binary blob omitted: {} chars — an image reaches a model only as an image, never as text]",
                run.len()
            );
        } else {
            out.push_str(run);
        }
    };
    for (i, c) in text.char_indices() {
        if is_b64(c) {
            run_start.get_or_insert(i);
        } else {
            if let Some(s) = run_start.take() {
                flush(&mut out, &text[s..i]);
            }
            out.push(c);
        }
    }
    if let Some(s) = run_start {
        flush(&mut out, &text[s..]);
    }
    out
}

/// `boundedLevenshtein` over UTF-16 units: `max + 1` once the distance
/// certainly exceeds `max`.
#[must_use]
pub fn bounded_levenshtein(a: &str, b: &str, max: usize) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    if a == b {
        return 0;
    }
    if a.len().abs_diff(b.len()) > max {
        return max + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        curr[0] = i;
        let mut row_min = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(curr[j]);
        }
        if row_min > max {
            return max + 1;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// What `resolveToolName` makes of a name the model sent that is not registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameResolution {
    /// Safe to route the call here.
    Canonical(String),
    /// A tie: hinted in the error, not routed.
    DidYouMean(String),
}

/// Edit distance within which a misspelt tool name is recovered.
const MAX_DISTANCE: usize = 2;

/// `resolveToolName`: an unambiguous bare sub-name (`read_file` →
/// `filesystem__read_file`), else the closest registered name within edit
/// distance 2 (a tie is only a hint).
#[must_use]
pub fn resolve_tool_name(name: &str, registered: &[&str]) -> Option<NameResolution> {
    if !name.contains("__") {
        let suffix = format!("__{name}");
        let owners: Vec<&&str> = registered.iter().filter(|r| r.ends_with(&suffix)).collect();
        if let [only] = owners.as_slice() {
            return Some(NameResolution::Canonical((**only).to_owned()));
        }
    }
    let mut best: Option<&str> = None;
    let mut best_dist = MAX_DISTANCE + 1;
    let mut tied = false;
    for r in registered {
        let d = bounded_levenshtein(name, r, MAX_DISTANCE);
        if d < best_dist {
            best_dist = d;
            best = Some(r);
            tied = false;
        } else if d == best_dist {
            tied = true;
        }
    }
    let best = best.filter(|_| best_dist <= MAX_DISTANCE)?.to_owned();
    Some(if tied {
        NameResolution::DidYouMean(best)
    } else {
        NameResolution::Canonical(best)
    })
}

/// The tool message text the model receives for a call (`buildToolMessages`
/// without spill and envelope): the error message, or the result without its
/// work-stream metadata, cut at 50 000 UTF-16 units, binary blobs replaced.
#[must_use]
pub fn model_text(outcome: &Result<Value, ToolError>) -> String {
    let text = match outcome {
        Err(e) => e.message().to_owned(),
        Ok(v) => {
            let raw = sanitize_tool_output(&strip_work_stream_meta(v.clone()));
            if utf16_len(&raw) > DEFAULT_MAX_LENGTH {
                let cut: Vec<u16> = raw.encode_utf16().take(DEFAULT_MAX_LENGTH).collect();
                format!("{} [truncated]", String::from_utf16_lossy(&cut))
            } else {
                raw
            }
        }
    };
    strip_binary_blobs(&text)
}

/// The group's handlers as agent-loop tools (`<group>__<name>`), each call
/// run on the blocking pool (the handlers do synchronous file I/O). A thrown
/// error reaches the model as the tool result's error text.
#[must_use]
pub fn agent_tools(group: &Arc<dyn ToolGroup>, ctx: &ToolContext) -> Vec<Tool> {
    group
        .handlers()
        .iter()
        .map(|h| {
            let spec = ToolSpec {
                name: format!("{}__{}", group.id(), h.name),
                description: h.description.to_owned(),
                parameters: h.parameters.clone(),
                strict: false,
            };
            let (group, ctx, name) = (Arc::clone(group), ctx.clone(), h.name);
            Tool::new(spec, move |args: Value| {
                let (group, ctx) = (Arc::clone(&group), ctx.clone());
                async move {
                    let args = match args {
                        Value::Object(o) => o,
                        _ => Map::new(),
                    };
                    let outcome = tokio::task::spawn_blocking(move || {
                        call(group.as_ref(), name, &args, &ctx)
                    })
                    .await
                    .unwrap_or_else(|e| Err(ToolError::Failed(e.to_string())));
                    let text = model_text(&outcome);
                    if outcome.is_ok() { Ok(text) } else { Err(text) }
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_results_and_blobs() {
        let reg = [
            "filesystem__read_file",
            "filesystem__write_file",
            "notes__read_file2",
        ];
        assert_eq!(
            resolve_tool_name("write_file", &reg),
            Some(NameResolution::Canonical(reg[1].into()))
        );
        assert_eq!(
            resolve_tool_name("filesystem__reed_file", &reg),
            Some(NameResolution::Canonical(reg[0].into()))
        );
        assert_eq!(resolve_tool_name("filesystem__xxxxxxx", &reg), None);
        assert_eq!(
            resolve_tool_name("ab", &["ac", "ad"]),
            Some(NameResolution::DidYouMean("ac".into()))
        );
        assert_eq!(bounded_levenshtein("kitten", "sitting", 5), 3);
        assert_eq!(bounded_levenshtein("a", "abcd", 2), 3);

        let r = json!({"success": true, "path": "/x", "__workStream": {"diff": {}}});
        assert_eq!(model_text(&Ok(r)), r#"{"success":true,"path":"/x"}"#);
        assert_eq!(model_text(&Err(ToolError::NotExecuted("no".into()))), "no");
        let long = "é".repeat(DEFAULT_MAX_LENGTH + 1);
        let t = model_text(&Ok(Value::String(long)));
        assert!(t.ends_with("é [truncated]") && utf16_len(&t) == DEFAULT_MAX_LENGTH + 12);

        let blob = "A".repeat(1500);
        assert_eq!(
            strip_binary_blobs(&format!("{{\"b\":\"{blob}\"}}")),
            "{\"b\":\"[binary blob omitted: 1500 chars — an image reaches a model only as an image, never as text]\"}"
        );
        let pem = format!(
            "{}
",
            "A".repeat(64)
        )
        .repeat(30);
        assert_eq!(strip_binary_blobs(&pem), pem);
    }
}
