//! The work-stream payloads Node's `ToolExecutor` emits per tool batch: the
//! `action` snapshot of the calls, one `tool_call_complete` per executed
//! call and the bounded `observation` (`src/core/tool-executor.ts`,
//! `src/core/work-stream/renderers.ts`).
//!
//! ponytail: only Node's generic renderer (`Used <name>`, JSON input, text
//! result); the filesystem/shell/search/fetch renderers are not ported yet.

use octipus_models::ToolCall;
use serde_json::{Map, Value, json};

/// `WORK_STREAM_PREVIEW_CAP`.
const PREVIEW_CAP: usize = 2000;
/// `OBSERVATION_RESULT_CHARS`.
const OBSERVATION_CHARS: usize = 2400;

/// `cap`: at most `max` chars, the last one an ellipsis when cut.
fn cap(s: &str, max: usize) -> (String, bool) {
    if s.chars().count() <= max {
        return (s.to_owned(), false);
    }
    let mut t: String = s.chars().take(max - 1).collect();
    t.push('…');
    (t, true)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `actionName`: the name without its `<toolId>__` namespace.
fn action_name(name: &str) -> &str {
    name.split_once("__").map_or(name, |(_, a)| a)
}

/// `genericRender`'s title and input (none for empty arguments).
fn render(call: &ToolCall, into: &mut Map<String, Value>) {
    into.insert(
        "title".into(),
        json!(format!("Used {}", action_name(&call.name))),
    );
    if call.arguments.as_object().is_some_and(|m| !m.is_empty()) {
        let text = one_line(&call.arguments.to_string());
        into.insert(
            "input".into(),
            json!({"kind": "json", "value": cap(&text, 200).0}),
        );
    }
}

/// One entry of the `action` event's `toolCalls`.
#[must_use]
pub fn call_snapshot(call: &ToolCall) -> Value {
    let summary = call
        .arguments
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                    let s = if s.chars().count() > 60 {
                        format!("{}...", s.chars().take(57).collect::<String>())
                    } else {
                        s
                    };
                    format!("{k}: {s}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let mut m = Map::new();
    m.insert("id".into(), json!(call.id));
    m.insert("name".into(), json!(call.name));
    m.insert(
        "argsSummary".into(),
        json!(summary.chars().take(120).collect::<String>()),
    );
    render(call, &mut m);
    Value::Object(m)
}

/// The `tool_call_complete` action of an executed call: `ok` with its
/// duration and result previews, or `error` with the message.
#[must_use]
pub fn completion(call: &ToolCall, role: &str, out: &Result<String, String>, ms: u64) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("tool_call_complete"));
    m.insert("toolCallId".into(), json!(call.id));
    m.insert("name".into(), json!(call.name));
    m.insert("role".into(), json!(role));
    match out {
        Ok(text) => {
            m.insert("status".into(), json!("ok"));
            m.insert("durationMs".into(), json!(ms));
            let line = one_line(text);
            let preview = if line.chars().count() > 200 {
                format!("{}...", line.chars().take(197).collect::<String>())
            } else {
                line
            };
            m.insert("resultPreview".into(), json!(preview));
            render(call, &mut m);
            let result = if text.is_empty() {
                json!({"kind": "empty"})
            } else {
                let (text, truncated) = cap(text, PREVIEW_CAP);
                json!({"kind": "text", "text": text, "truncated": truncated})
            };
            m.insert("result".into(), result);
        }
        Err(e) => {
            m.insert("status".into(), json!("error"));
            m.insert("error".into(), json!(e));
            render(call, &mut m);
        }
    }
    Value::Object(m)
}

fn clip(text: &str) -> String {
    let n = text.chars().count();
    if n <= OBSERVATION_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(OBSERVATION_CHARS).collect();
    format!("{head}… [{} more chars]", n - OBSERVATION_CHARS)
}

/// One `observation` result (`boundObservationResults`).
#[must_use]
pub fn observed(call: &ToolCall, out: &Result<String, String>) -> Value {
    match out {
        Ok(text) => json!({"toolCallId": call.id, "result": clip(text)}),
        Err(e) => json!({"toolCallId": call.id, "result": null, "error": clip(e)}),
    }
}

/// `executeParallelSwarmGroups`: the indexes of the `spawn_child` calls
/// that run side by side, at most 4 of each `parallelGroup` with two or
/// more members, in call order.
#[must_use]
pub fn parallel_spawns(calls: &[ToolCall]) -> Vec<usize> {
    fn group(c: &ToolCall) -> Option<&str> {
        (c.name == "spawn_child")
            .then(|| c.arguments.get("parallelGroup")?.as_str().map(str::trim))
            .flatten()
            .filter(|g| !g.is_empty())
    }
    let mut out = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for c in calls {
        let Some(g) = group(c) else { continue };
        if seen.contains(&g) {
            continue;
        }
        seen.push(g);
        let members: Vec<usize> = (0..calls.len())
            .filter(|&i| group(&calls[i]) == Some(g))
            .collect();
        if members.len() >= 2 {
            out.extend(members.into_iter().take(4));
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: args,
        }
    }

    #[test]
    fn snapshot_matches_node_generic_render() {
        let long = "x".repeat(70);
        let c = call(
            "spawn_child",
            json!({"role": "data", "taskBrief": long, "parallelGroup": "q1"}),
        );
        let s = call_snapshot(&c);
        assert_eq!(
            s["argsSummary"],
            json!(format!(
                "role: data, taskBrief: {}..., parallelGroup: q1",
                "x".repeat(57)
            ))
        );
        assert_eq!(s["title"], json!("Used spawn_child"));
        assert_eq!(s["input"]["kind"], json!("json"));
        let empty = call_snapshot(&call("collect_children", json!({})));
        assert_eq!(empty["argsSummary"], json!(""));
        assert!(empty.get("input").is_none());
        assert_eq!(
            call_snapshot(&call("filesystem__x", json!({})))["title"],
            json!("Used x")
        );
    }

    #[test]
    fn completion_and_observation_bound_their_text() {
        let c = call("t", json!({}));
        let long = "a ".repeat(1500);
        let ok = completion(&c, "general", &Ok(long.clone()), 5);
        assert_eq!(ok["status"], json!("ok"));
        assert_eq!(ok["resultPreview"].as_str().map(str::len), Some(200));
        assert_eq!(ok["result"]["truncated"], json!(true));
        assert_eq!(
            ok["result"]["text"].as_str().map(|t| t.chars().count()),
            Some(2000)
        );
        let err = completion(&c, "general", &Err("boom".into()), 5);
        assert_eq!(err["status"], json!("error"));
        assert!(err.get("durationMs").is_none());
        let o = observed(&c, &Ok(long));
        assert!(
            o["result"]
                .as_str()
                .unwrap()
                .ends_with("… [600 more chars]")
        );
        assert_eq!(observed(&c, &Err("e".into()))["result"], Value::Null);
    }

    #[test]
    fn parallel_spawns_need_two_of_a_group_and_cap_at_four() {
        let s = |g: &str| call("spawn_child", json!({"parallelGroup": g}));
        let calls = vec![
            s("a"),
            s("b"),
            s(" a "),
            call("collect_children", json!({})),
            s("a"),
            s("a"),
            s("a"),
        ];
        assert_eq!(parallel_spawns(&calls), vec![0, 2, 4, 5]);
        assert!(parallel_spawns(&[s("a")]).is_empty());
    }
}
