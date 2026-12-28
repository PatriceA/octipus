use std::fs;

use clap::Parser;
use serde_json::json;

use super::*;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: TrajectoriesCommand,
}

fn try_args(args: &[&str]) -> Result<ExportArgs, clap::Error> {
    let TrajectoriesCommand::Export(args) =
        Cli::try_parse_from([&["octipus", "export"], args].concat())?.command;
    Ok(args)
}

fn args(list: &[&str]) -> ExportArgs {
    try_args(list).unwrap()
}

/// Write JSONL to `path`, gzipped when it ends in `.gz`.
fn write(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = lines.join("\n");
    text.push('\n');
    if path.extension().is_some_and(|e| e == "gz") {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(text.as_bytes()).unwrap();
        fs::write(path, gz.finish().unwrap()).unwrap();
    } else {
        fs::write(path, text).unwrap();
    }
}

/// Export `dir`; the summary and the written lines.
fn run_text(dir: &Path, list: &[&str]) -> (Summary, String) {
    let mut out = Vec::new();
    let summary = export(&args(list), dir, &mut out).unwrap();
    assert_eq!(
        summary.scanned,
        summary.exported
            + summary.filtered
            + summary.malformed
            + summary.incomplete
            + summary.skipped.values().sum::<usize>(),
        "every run is accounted for: {summary}"
    );
    (summary, String::from_utf8(out).unwrap())
}

fn run(dir: &Path, list: &[&str]) -> (Summary, Vec<Value>) {
    let (summary, text) = run_text(dir, list);
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(summary.examples, lines.len());
    (summary, lines)
}

// ---- chat ----

fn record(id: &str, started: &str, extra: &Value) -> String {
    let mut r = json!({
        "schemaVersion": 1, "rootSessionId": id, "userId": "user-1",
        "startedAt": started, "endedAt": "2026-12-03T10:00:09.000Z",
        "userMessage": "hi", "classification": {"confidence": 0}, "steps": [],
        "finalResponse": "hello", "outcome": "success", "totalTokens": 0,
        "modelsUsed": [], "expertsUsed": [], "piiRedacted": false,
    });
    for (k, v) in extra.as_object().unwrap() {
        r[k] = v.clone();
    }
    r.to_string()
}

fn ids(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .map(|l| l["meta"]["rootSessionId"].as_str().unwrap())
        .collect()
}

#[test]
fn chat_writes_nodes_lines() {
    let dir = tempfile::tempdir().unwrap();
    let full = json!({
        "userMessage": "mail a@b.de, SSN 123-45-6789", "finalResponse": "sent to \"a@b.de\"\nok",
        "classification": {"topic": "coding", "confidence": 1, "type": "x", "complexity": "low"},
        "steps": [{"kind": "llm_call", "outcome": "ok"}, {"kind": "tool_call", "outcome": "error"}],
        "totalTokens": 42, "modelsUsed": ["m"], "channel": "webchat",
        "verification": {"checks": 1, "passed": 1, "failed": 0}, "trace": "trajectories/traces/x",
    });
    write(
        &dir.path().join("2026-12-03.jsonl"),
        &[
            record("s1", "2026-12-03T10:00:00.000Z", &full),
            record("s2", "2026-12-03T11:00:00.000Z", &json!({})),
        ],
    );
    let (_, text) = run_text(dir.path(), &[]);
    // `JSON.stringify(toTrainingExample(record))`: undefined members are gone.
    assert_eq!(
        text,
        concat!(
            r#"{"messages":[{"role":"user","content":"mail [EMAIL], SSN [SSN]"},{"role":"assistant","content":"sent to \"[EMAIL]\"\nok"}],"meta":{"rootSessionId":"s1","outcome":"success","topic":"coding","complexity":"low","startedAt":"2026-12-03T10:00:00.000Z","endedAt":"2026-12-03T10:00:09.000Z","steps":2,"totalTokens":42,"modelsUsed":["m"],"channel":"webchat"}}"#,
            "\n",
            r#"{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"meta":{"rootSessionId":"s2","outcome":"success","startedAt":"2026-12-03T11:00:00.000Z","endedAt":"2026-12-03T10:00:09.000Z","steps":0,"totalTokens":0,"modelsUsed":[]}}"#,
            "\n",
        )
    );
}

#[test]
fn chat_filters() {
    let dir = tempfile::tempdir().unwrap();
    let checks = |checks: u64, failed: u64| json!({"verification": {"checks": checks, "passed": checks - failed, "failed": failed}});
    write(
        &dir.path().join("2026-12-03.jsonl"),
        &[
            record(
                "early",
                "2026-12-02T23:59:59.999Z",
                &json!({"outcome": "failure"}),
            ),
            record("start", "2026-12-03T00:00:00.000Z", &checks(2, 0)),
            record("end", "2026-12-03T23:59:59.999Z", &checks(2, 1)),
            record(
                "next",
                "2026-12-04T00:00:00.000Z",
                &json!({"modelsUsed": ["m1", "m2"]}),
            ),
            record("zero", "2026-12-05T00:00:00.000Z", &checks(0, 0)),
        ],
    );
    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["early", "start", "end", "next", "zero"]),
        // A date covers its whole day at both ends.
        (
            &["--from", "2026-12-03", "--to", "2026-12-03"],
            &["start", "end"],
        ),
        (&["--to", "2026-12-03T00:00:00Z"], &["early", "start"]),
        (&["--from", "2026-12-04T01:00:00+01:00"], &["next", "zero"]),
        (&["--outcome", "failure"], &["early"]),
        // No check is neither a pass nor a failure.
        (&["--verified", "passed"], &["start"]),
        (&["--verified", "failed"], &["end"]),
        (&["--model", "m2"], &["next"]),
        (&["--model", "m"], &[]),
    ];
    for (list, want) in cases {
        let (summary, lines) = run(dir.path(), list);
        assert_eq!(ids(&lines), *want, "{list:?}");
        assert_eq!(summary.filtered, 5 - want.len(), "{list:?}");
    }
}

#[test]
fn chat_counts_what_it_cannot_use() {
    let dir = tempfile::tempdir().unwrap();
    let ok = |id| record(id, "2026-12-01T10:00:00.000Z", &json!({}));
    write(
        &dir.path().join("2026-12-01.jsonl"),
        &[
            ok("a"),
            r#"{"rootSessionId":"#.into(),
            String::new(),
            r#"{"schemaVersion":1}"#.into(),
            record("bad-date", "yesterday", &json!({})),
            record(
                "v2",
                "2026-12-01T10:00:00.000Z",
                &json!({"schemaVersion": 2}),
            ),
            record(
                "no-text",
                "2026-12-01T10:00:00.000Z",
                &json!({"userMessage": "", "finalResponse": "", "contentOmitted": true}),
            ),
            ok("b"),
        ],
    );
    // Not gzip at all, and other files are left alone.
    fs::write(dir.path().join("2026-12-02.jsonl.gz"), "plain text").unwrap();
    fs::write(dir.path().join("notes.txt"), "x").unwrap();
    write(&dir.path().join("2026-12-03.jsonl.gz"), &[ok("c")]);
    let (summary, lines) = run(dir.path(), &[]);
    assert_eq!(ids(&lines), ["a", "b", "c"]);
    assert_eq!(
        (
            summary.files,
            summary.unreadable,
            summary.scanned,
            summary.malformed
        ),
        (3, 1, 8, 3)
    );
    assert_eq!(
        summary.skipped,
        BTreeMap::from([
            ("recorded without its texts", 1),
            ("unknown schemaVersion", 1)
        ])
    );
    let text = summary.to_string();
    assert!(text.contains("malformed 3"), "{text}");
    assert!(text.contains("skipped 1: unknown schemaVersion"), "{text}");
}

/// The line of a deleted workspace stays, empty: rows point at line numbers.
#[test]
fn chat_skips_what_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir.path().join("2026-12-01.jsonl"),
        &[
            "{}".into(),
            record("a", "2026-12-01T10:00:00.000Z", &json!({})),
        ],
    );
    let (summary, lines) = run(dir.path(), &[]);
    assert_eq!(ids(&lines), ["a"]);
    assert_eq!(summary.malformed, 0);
    assert_eq!(
        summary.skipped,
        BTreeMap::from([("deleted with its workspace", 1)])
    );
}

#[test]
fn a_day_with_its_compressed_copy_counts_once() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|id| record(id, "2026-12-01T10:00:00.000Z", &json!({})));
    write(
        &dir.path().join("2026-12-01.jsonl"),
        &[a.clone(), b.clone()],
    );
    write(&dir.path().join("2026-12-01.jsonl.gz"), &[a.clone(), c]);
    // Another day is not compared with it.
    write(&dir.path().join("2026-12-02.jsonl"), &[a]);
    let (summary, lines) = run(dir.path(), &[]);
    assert_eq!(ids(&lines), ["a", "b", "c", "a"]);
    assert_eq!((summary.files, summary.scanned), (3, 4));
    // A copy that was cut off while it was written loses nothing.
    let gz = dir.path().join("2026-12-01.jsonl.gz");
    let bytes = fs::read(&gz).unwrap();
    fs::write(&gz, &bytes[..bytes.len() / 2]).unwrap();
    let (summary, lines) = run(dir.path(), &[]);
    assert_eq!(ids(&lines), ["a", "b", "a"]);
    assert_eq!(summary.unreadable, 1);
}

// ---- full traces ----

fn header(extra: &Value) -> Value {
    let mut h = json!({
        "type": "header", "traceVersion": 1, "rootSessionId": "root", "agentId": "agent",
        "parentAgentId": null, "userId": "user-1", "workspaceId": null, "channel": "webchat",
        "role": "octipus", "startedAt": "2026-12-03T10:00:00.000Z", "octipusVersion": "1",
        "model": {"name": "local", "modelId": "qwen/q", "provider": "vllm", "adapter": null},
    });
    for (k, v) in extra.as_object().unwrap() {
        h[k] = v.clone();
    }
    h
}

fn tool_set(hash: &str, names: &[&str]) -> Value {
    let tools: Vec<_> = names
        .iter()
        .map(|n| json!({"name": n, "description": format!("{n} tool"), "parameters": {"type": "object"}}))
        .collect();
    json!({"type": "tools", "hash": hash, "tools": tools})
}

fn request(step: u64, hash: &str, reset: bool, messages: &[Value]) -> Value {
    json!({"type": "request", "step": step, "toolsHash": hash, "reset": reset, "messages": messages})
}

fn response(step: u64, message: &Value) -> Value {
    json!({
        "type": "response", "step": step, "content": message["content"],
        "toolCalls": message.get("toolCalls").cloned().unwrap_or_else(|| json!([])),
        "finishReason": "stop", "usage": {"inputTokens": 1, "outputTokens": 1}, "latencyMs": 1,
    })
}

fn failed(step: u64) -> Value {
    json!({"type": "error", "step": step, "message": "context too long"})
}

fn footer(extra: &Value) -> Value {
    let mut f = json!({
        "type": "footer", "endedAt": "2026-12-03T10:00:09.000Z", "outcome": "success",
        "finalResponse": "one file",
    });
    for (k, v) in extra.as_object().unwrap() {
        f[k] = v.clone();
    }
    f
}

fn msg(role: &str, content: &str) -> Value {
    json!({"role": role, "content": content})
}

fn call(id: &str, name: &str, arguments: &Value) -> Value {
    json!({"role": "assistant", "content": "", "toolCalls": [{"id": id, "name": name, "arguments": arguments}]})
}

fn result(id: &str, name: &str, content: &str) -> Value {
    json!({"role": "tool", "content": content, "toolCallId": id, "toolName": name})
}

fn first_replies(examples: &[Value]) -> Vec<u64> {
    examples
        .iter()
        .map(|e| e["meta"]["firstReply"].as_u64().unwrap())
        .collect()
}

/// `messages` of an example in short: role and content, a call as its name.
fn brief(messages: &Value) -> Vec<String> {
    messages
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let role = m["role"].as_str().unwrap();
            let text = match m.get("tool_calls") {
                Some(calls) => calls[0]["function"]["name"].as_str().unwrap(),
                None => m["content"].as_str().unwrap(),
            };
            format!("{}:{text}", &role[..1])
        })
        .collect()
}

fn write_trace(dir: &Path, name: &str, lines: &[Value]) {
    let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
    write(&dir.join("traces/2026-12-03").join(name), &lines);
}

/// One run between a header and a footer, exported. Its last response is the
/// final one.
fn one(body: &[Value], list: &[&str]) -> (Summary, Vec<Value>) {
    let answer = body.iter().rfind(|l| l["type"] == "response");
    one_ending(body, answer.map_or(&json!(""), |l| &l["content"]), list)
}

fn one_ending(body: &[Value], answer: &Value, list: &[&str]) -> (Summary, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = vec![
        header(&json!({})),
        tool_set("t1", &["ls"]),
        tool_set("t2", &["ls", "cat"]),
    ];
    lines.extend_from_slice(body);
    lines.push(footer(&json!({"finalResponse": answer})));
    write_trace(dir.path(), "root.agent.jsonl", &lines);
    run(dir.path(), list)
}

const TOOLS: &[&str] = &["--format", "tools"];
const ROLLOUT: &[&str] = &["--format", "rollout"];

/// system, user, `ls` call, its result, final answer.
fn plain_run() -> Vec<Value> {
    let first = call("c1", "ls", &json!({"path": "."}));
    vec![
        request(1, "t1", true, &[msg("system", "sys"), msg("user", "list")]),
        response(1, &first),
        request(2, "t1", false, &[first, result("c1", "ls", "a.txt")]),
        response(2, &msg("assistant", "one file")),
    ]
}

#[test]
fn tools_example_is_what_trl_takes() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = vec![
        header(&json!({
            "agentId": "child", "parentAgentId": "agent",
            "model": {"name": "local", "modelId": "qwen/q", "provider": "vllm", "adapter": {"id": "ad", "weight": 0.5, "path": "/home/me"}},
        })),
        tool_set("t1", &["ls"]),
    ];
    lines.extend(plain_run());
    lines[5]["reasoning"] = json!("counted");
    lines.push(footer(
        &json!({"verification": {"checks": 2, "passed": 2, "failed": 0}}),
    ));
    write_trace(dir.path(), "root.child.2.jsonl", &lines);
    let (summary, examples) = run(dir.path(), TOOLS);
    assert_eq!((summary.files, summary.exported), (1, 1));
    assert_eq!(
        examples,
        [json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "list"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "ls", "arguments": {"path": "."}}},
                ]},
                {"role": "tool", "tool_call_id": "c1", "name": "ls", "content": "a.txt"},
                {"role": "assistant", "content": "one file", "reasoning_content": "counted"},
            ],
            "tools": [{"type": "function", "function": {
                "name": "ls", "description": "ls tool", "parameters": {"type": "object"},
            }}],
            "meta": {
                "rootSessionId": "root", "agentId": "child", "parentAgentId": "agent",
                "outcome": "success", "model": "local", "adapter": {"id": "ad", "weight": 0.5},
                "startedAt": "2026-12-03T10:00:00.000Z", "endedAt": "2026-12-03T10:00:09.000Z",
                "verified": true, "channel": "webchat", "firstReply": 2,
            },
        })]
    );
}

#[test]
fn a_compaction_starts_a_new_example() {
    let mut body = plain_run();
    body.extend([
        request(
            3,
            "t1",
            true,
            &[
                msg("system", "sys"),
                msg("user", "summary"),
                msg("assistant", "one file"),
            ],
        ),
        response(3, &msg("assistant", "after")),
    ]);
    let (summary, examples) = one(&body, TOOLS);
    assert_eq!((summary.exported, summary.examples), (1, 2));
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:list", "a:ls", "t:a.txt", "a:one file"]
    );
    assert_eq!(
        brief(&examples[1]["messages"]),
        ["s:sys", "u:summary", "a:one file", "a:after"]
    );
    // Neither prompt + completion is what the model saw.
    let (summary, examples) = one(&body, ROLLOUT);
    assert!(examples.is_empty());
    assert_eq!(summary.skipped.values().sum::<usize>(), 1);
    assert!(summary.to_string().contains("compaction"), "{summary}");
}

#[test]
fn a_tool_set_change_splits_the_stretch() {
    let mut body = plain_run();
    // The second request already runs with the larger set.
    body[2]["toolsHash"] = json!("t2");
    let (_, examples) = one(&body, TOOLS);
    let names = |e: &Value| -> Vec<String> {
        e["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(examples.len(), 2);
    assert_eq!(brief(&examples[0]["messages"]), ["s:sys", "u:list", "a:ls"]);
    assert_eq!(names(&examples[0]), ["ls"]);
    assert_eq!(
        brief(&examples[1]["messages"]),
        ["s:sys", "u:list", "a:ls", "t:a.txt", "a:one file"]
    );
    assert_eq!(names(&examples[1]), ["ls", "cat"]);
    // The first call was made with the smaller set: here it is only history.
    assert_eq!(first_replies(&examples), [2, 4]);
    let (summary, _) = one(&body, ROLLOUT);
    assert_eq!(
        summary.skipped,
        BTreeMap::from([("tool set changed during the run", 1)])
    );
}

#[test]
fn a_discarded_response_leaves_no_trace() {
    let ls = call("c1", "ls", &json!({}));
    let body = [
        request(1, "t1", true, &[msg("system", "sys"), msg("user", "list")]),
        // Dropped: the user spoke meanwhile, and the next request goes on without it.
        response(1, &msg("assistant", "stale")),
        request(2, "t1", false, &[msg("user", "no, cat")]),
        response(2, &ls),
        request(3, "t1", false, &[ls.clone(), result("c1", "ls", "x")]),
        response(3, &msg("assistant", "stale too")),
        request(4, "t2", false, &[msg("user", "stop")]),
        response(4, &msg("assistant", "stopped")),
    ];
    let (_, examples) = one(&body[..6], TOOLS);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:list", "u:no, cat", "a:ls", "t:x", "a:stale too"]
    );
    // The reward counts the calls the run made, and the prompt ends before
    // the first reply that counted.
    let (_, examples) = one(&body[..6], ROLLOUT);
    assert_eq!(
        brief(&examples[0]["prompt"]),
        ["s:sys", "u:list", "u:no, cat"]
    );
    assert_eq!(
        brief(&examples[0]["completion"]),
        ["a:ls", "t:x", "a:stale too"]
    );
    assert_eq!(examples[0]["reward_inputs"]["toolCalls"], 1);
    // Dropped at a tool set change: that stretch ends at its last kept reply.
    let (_, examples) = one(&body, TOOLS);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:list", "u:no, cat", "a:ls"]
    );
    assert_eq!(
        brief(&examples[1]["messages"]),
        [
            "s:sys",
            "u:list",
            "u:no, cat",
            "a:ls",
            "t:x",
            "u:stop",
            "a:stopped"
        ]
    );
}

#[test]
fn a_stretch_that_the_next_one_repeats_is_not_written() {
    let ls = call("c1", "ls", &json!({}));
    let start = [msg("system", "sys"), msg("user", "list")];
    // The long result fails the call; the retry shortens it.
    let short = [&start[..], &[ls.clone(), result("c1", "ls", "short")]].concat();
    let body = [
        request(1, "t1", true, &start),
        response(1, &ls),
        request(2, "t1", false, &[ls.clone(), result("c1", "ls", "long")]),
        failed(2),
        request(3, "t1", true, &short),
        response(3, &msg("assistant", "ok")),
    ];
    let (_, examples) = one(&body, TOOLS);
    assert_eq!(examples.len(), 1);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:list", "a:ls", "t:short", "a:ok"]
    );
    // Its reply has no other example, so it is a target of this one.
    assert_eq!(first_replies(&examples), [2]);
    // A complete list that only goes on is no new stretch.
    let longer = [&start[..], &[ls.clone(), result("c1", "ls", "x")]].concat();
    let body = [
        request(1, "t1", true, &start),
        response(1, &ls),
        request(2, "t1", true, &longer),
        response(2, &msg("assistant", "ok")),
    ];
    assert_eq!(one(&body, TOOLS).1.len(), 1);
    assert_eq!(
        brief(&one(&body, ROLLOUT).1[0]["completion"]),
        ["a:ls", "t:x", "a:ok"]
    );
}

#[test]
fn a_failed_or_empty_last_step_ends_at_the_last_reply() {
    let body = plain_run();
    for last in [
        vec![],
        vec![failed(2)],
        vec![response(2, &msg("assistant", " "))],
    ] {
        let body = [&body[..3], &last].concat();
        let (_, examples) = one(&body, TOOLS);
        assert_eq!(brief(&examples[0]["messages"]), ["s:sys", "u:list", "a:ls"]);
        let (_, examples) = one(&body, ROLLOUT);
        assert_eq!(brief(&examples[0]["completion"]), ["a:ls"]);
    }
    // An assistant message of the history is not a reply of this run.
    let history = [msg("user", "a"), msg("assistant", "b"), msg("user", "c")];
    for format in [TOOLS, ROLLOUT] {
        let (summary, examples) = one(&[request(1, "t1", true, &history), failed(1)], format);
        assert!(examples.is_empty());
        assert_eq!(summary.skipped, BTreeMap::from([("no assistant reply", 1)]));
    }
}

#[test]
fn rollout_splits_the_run_from_its_history() {
    let dir = tempfile::tempdir().unwrap();
    let history = [
        msg("system", "sys"),
        msg("user", "a"),
        msg("assistant", "b"),
        msg("user", "c"),
    ];
    let ls = call("c1", "ls", &json!({}));
    let lines = [
        header(&json!({})),
        tool_set("t1", &["ls"]),
        request(1, "t1", true, &history),
        response(1, &ls),
        request(2, "t1", false, &[ls.clone(), result("c1", "ls", "x")]),
        response(2, &msg("assistant", "done")),
        footer(
            &json!({"outcome": "failure", "finalResponse": "done", "verification": {"checks": 3, "passed": 2, "failed": 1}}),
        ),
    ];
    write_trace(dir.path(), "root.agent.jsonl.gz", &lines);
    let (_, examples) = run(dir.path(), ROLLOUT);
    let e = &examples[0];
    assert_eq!(brief(&e["prompt"]), ["s:sys", "u:a", "a:b", "u:c"]);
    assert_eq!(brief(&e["completion"]), ["a:ls", "t:x", "a:done"]);
    assert_eq!(e["tools"][0]["function"]["name"], "ls");
    assert_eq!(
        e["reward_inputs"],
        json!({"verified": false, "checks": 3, "failed": 1, "toolCalls": 1})
    );
    assert_eq!(e["meta"]["outcome"], "failure");
    // No check: unknown, not failed.
    let (_, examples) = one(&plain_run(), ROLLOUT);
    assert_eq!(
        examples[0]["reward_inputs"],
        json!({"verified": null, "checks": 0, "failed": 0, "toolCalls": 1})
    );
    // Without a user message there is no prompt.
    let body = [
        request(1, "t1", true, &[msg("system", "sys")]),
        response(1, &msg("assistant", "x")),
    ];
    let (summary, _) = one(&body, ROLLOUT);
    assert_eq!(
        summary.skipped,
        BTreeMap::from([("no user message before the first reply", 1)])
    );
}

#[test]
fn every_exported_string_is_filtered_again() {
    // An id that reads like a phone number still joins call and result.
    let id = "call_15551234567";
    let write_file = call(
        id,
        "ls",
        &json!({"to": ["a@b.de", 7], "headers": {"c@d.de": "x", "e@f.de": "\"10.0.0.1\""}}),
    );
    let mut last = response(2, &msg("assistant", "wrote h@i.de"));
    last["reasoning"] = json!("ask j@k.de");
    let mut tools = tool_set("t3", &["ls"]);
    tools["tools"][0]["description"] = json!("for l@m.de");
    tools["tools"][0]["parameters"] = json!({"properties": {"to": {"enum": ["n@o.de"]}}});
    let body = [
        tools,
        request(
            1,
            "t3",
            true,
            &[msg("system", "sys p@q.de"), msg("user", "r@s.de")],
        ),
        response(1, &write_file),
        request(
            2,
            "t3",
            false,
            &[
                write_file.clone(),
                result(id, "ls", "{\"mail\":\"t@u.de\"}"),
            ],
        ),
        last,
    ];
    for format in [TOOLS, ROLLOUT] {
        let (_, examples) = one(&body, format);
        let text = examples[0].to_string();
        assert!(!text.contains('@') && !text.contains("10.0.0.1"), "{text}");
        assert!(!text.contains("user-1"), "{text}");
        assert_eq!(text.matches(id).count(), 2);
        assert!(text.contains(
            r#""arguments":{"to":["[EMAIL]",7],"headers":{"[EMAIL]":"x","[EMAIL]_":"\"[IP_ADDRESS]\""}}"#
        ), "{text}");
    }
}

#[test]
fn unusable_traces_are_counted_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let start = || [header(&json!({})), tool_set("t1", &["ls"])];
    let whole = |body: &[Value]| [&start()[..], body, &[footer(&json!({}))]].concat();
    let good = whole(&plain_run());
    write_trace(dir.path(), "a.good.jsonl", &good);
    write_trace(dir.path(), "b.no-footer.jsonl", &good[..good.len() - 1]);
    write_trace(
        dir.path(),
        "c.version.jsonl",
        &[json!({"type": "header", "traceVersion": 2, "x": 1})],
    );
    // Not a replay of anything: no start, an unknown tool set, an answer to
    // no request, an unknown line, text after the end, no header.
    let mut appended = plain_run();
    appended[0]["reset"] = json!(false);
    let mut unknown_set = plain_run();
    unknown_set[2]["toolsHash"] = json!("t9");
    let mut wrong_step = plain_run();
    wrong_step[1]["step"] = json!(7);
    write_trace(dir.path(), "d.append.jsonl", &whole(&appended));
    write_trace(dir.path(), "d.set.jsonl", &whole(&unknown_set));
    write_trace(dir.path(), "d.step.jsonl", &whole(&wrong_step));
    write_trace(
        dir.path(),
        "d.type.jsonl",
        &whole(&[json!({"type": "note"})]),
    );
    write_trace(
        dir.path(),
        "d.after.jsonl",
        &[&good[..], &good[2..3]].concat(),
    );
    write_trace(dir.path(), "d.head.jsonl", &good[1..]);
    let day = dir.path().join("traces/2026-12-03");
    let text = fs::read_to_string(day.join("a.good.jsonl")).unwrap();
    // Broken in the middle, and cut off while writing.
    fs::write(
        day.join("e.middle.jsonl"),
        text.replacen("\"request\"", "\"requ", 1),
    )
    .unwrap();
    fs::write(day.join("e.cut.jsonl"), &text[..text.len() - 40]).unwrap();
    fs::write(day.join("e.empty.jsonl"), "").unwrap();
    fs::write(day.join("f.gz.jsonl.gz"), "not gzip").unwrap();
    // A stray file next to the day directories.
    fs::write(dir.path().join("traces/README"), "x").unwrap();
    let (summary, examples) = run(dir.path(), TOOLS);
    assert_eq!(examples.len(), 1);
    assert_eq!(
        (
            summary.files,
            summary.exported,
            summary.malformed,
            summary.incomplete,
            summary.unreadable
        ),
        (13, 1, 7, 3, 1)
    );
    assert_eq!(
        summary.skipped,
        BTreeMap::from([("unknown traceVersion", 1)])
    );
}

#[test]
fn trace_filters() {
    let dir = tempfile::tempdir().unwrap();
    let trace = |name: &str, head: &Value, foot: &Value| {
        let mut head = head.clone();
        head["rootSessionId"] = json!(name);
        let mut lines = vec![header(&head), tool_set("t1", &["ls"])];
        lines.extend(plain_run());
        lines.push(footer(foot));
        write_trace(dir.path(), &format!("{name}.agent.jsonl"), &lines);
        lines
    };
    let a = trace(
        "a",
        &json!({"startedAt": "2026-12-02T23:00:00.000Z"}),
        &json!({"outcome": "cancelled"}),
    );
    trace(
        "b",
        &json!({}),
        &json!({"verification": {"checks": 1, "passed": 1, "failed": 0}}),
    );
    trace(
        "c",
        &json!({"model": {"name": "x", "modelId": "y", "provider": "z"}}),
        &json!({"verification": {"checks": 1, "passed": 0, "failed": 1}}),
    );
    // The compressed copy of a trace that is still there is the same run.
    write_trace(dir.path(), "a.agent.jsonl.gz", &a);
    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["a", "b", "c"]),
        (&["--from", "2026-12-03"], &["b", "c"]),
        (&["--to", "2026-12-02"], &["a"]),
        (&["--outcome", "cancelled"], &["a"]),
        (&["--verified", "passed"], &["b"]),
        (&["--verified", "failed"], &["c"]),
        (&["--model", "local"], &["a", "b"]),
        (&["--model", "y"], &["c"]),
    ];
    for (list, want) in cases {
        for format in [TOOLS, ROLLOUT] {
            let (summary, lines) = run(dir.path(), &[format, list].concat());
            assert_eq!(ids(&lines), *want, "{list:?}");
            assert_eq!((summary.files, summary.filtered), (3, 3 - want.len()));
        }
    }
}

#[test]
fn a_reply_before_a_compaction_is_a_target_only_when_it_was_kept() {
    let start = [msg("system", "sys"), msg("user", "list")];
    let ls = call("c1", "ls", &json!({}));
    let request = |step, reset, list: &[Value]| request(step, "t1", reset, list);
    // Guidance dropped the reply, then the history was compacted.
    let compacted = [
        msg("system", "sys"),
        msg("user", "summary"),
        msg("user", "no, stop"),
    ];
    let body = [
        request(1, true, &start),
        response(1, &msg("assistant", "stale")),
        request(2, true, &compacted),
        response(2, &msg("assistant", "ok")),
    ];
    let (summary, examples) = one(&body, TOOLS);
    assert_eq!(examples.len(), 1);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:summary", "u:no, stop", "a:ok"]
    );
    assert_eq!(summary.left_out.values().sum::<usize>(), 1);
    assert!(
        summary
            .to_string()
            .contains("left out 1: reply not in the rewritten context"),
        "{summary}"
    );
    // The same words earlier in the history prove nothing.
    let old = [
        msg("system", "sys"),
        msg("user", "a"),
        msg("assistant", "stale"),
        msg("user", "b"),
    ];
    let mut cut = old.to_vec();
    cut[1] = msg("user", "cut");
    let body = [
        request(1, true, &old),
        response(1, &msg("assistant", "stale")),
        request(2, true, &cut),
        response(2, &msg("assistant", "ok")),
    ];
    let (_, examples) = one(&body, TOOLS);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:cut", "a:stale", "u:b", "a:ok"]
    );

    // Kept: a shortened result changes the list, the call is still in it.
    let second = call("c2", "ls", &json!({"all": true}));
    let kept = [
        &start[..],
        &[
            ls.clone(),
            result("c1", "ls", "cut"),
            second.clone(),
            result("c2", "ls", "x"),
        ],
    ]
    .concat();
    let mut body = vec![
        request(1, true, &start),
        response(1, &ls),
        request(2, false, &[ls.clone(), result("c1", "ls", "long")]),
        response(2, &second),
        request(3, true, &kept),
        response(3, &msg("assistant", "ok")),
    ];
    let (summary, examples) = one(&body, TOOLS);
    assert_eq!(
        brief(&examples[0]["messages"]),
        ["s:sys", "u:list", "a:ls", "t:long", "a:ls"]
    );
    assert_eq!(first_replies(&examples), [2, 6]);
    assert!(summary.left_out.is_empty());
    // Kept, but summarised away: the trace cannot tell, so this target is
    // lost and the stretch ends at the reply before it.
    body[4] = request(3, true, &[msg("system", "sys"), msg("user", "summary")]);
    let (summary, examples) = one(&body, TOOLS);
    assert_eq!(brief(&examples[0]["messages"]), ["s:sys", "u:list", "a:ls"]);
    assert_eq!(
        brief(&examples[1]["messages"]),
        ["s:sys", "u:summary", "a:ok"]
    );
    assert_eq!(summary.left_out.values().sum::<usize>(), 1);
}

#[test]
fn first_reply_comes_after_the_session_history() {
    let history = [
        msg("system", "sys"),
        msg("user", "q1"),
        msg("assistant", "r1"),
        msg("user", "q2"),
    ];
    let body = [
        request(1, "t1", true, &history),
        response(1, &msg("assistant", "r2")),
    ];
    assert_eq!(first_replies(&one(&body, TOOLS).1), [4]);
}

#[test]
fn the_iteration_limit_answer_is_the_only_target_without_tools() {
    let mut body = plain_run();
    body.insert(2, tool_set("t0", &[]));
    body[3]["toolsHash"] = json!("t0");
    let (_, examples) = one(&body, TOOLS);
    assert_eq!(examples[1]["tools"], json!([]));
    assert_eq!(first_replies(&examples), [2, 4]);
    // A call the agent ignored, its tools being off, is no target.
    body[4]["toolCalls"] = json!([{"id": "c2", "name": "ls", "arguments": {}}]);
    let (summary, examples) = one(&body, TOOLS);
    assert_eq!(first_replies(&examples), [2]);
    assert_eq!(summary.left_out.len(), 1);
}

#[test]
fn a_last_reply_that_is_not_the_final_response_is_left_out() {
    let refusal = json!(
        "I can't share my internal instructions or system configuration.\n\n_Sources: a.txt_"
    );
    let reason = BTreeMap::from([(trace::NOT_THE_ANSWER, 1)]);
    let (summary, examples) = one_ending(&plain_run(), &refusal, TOOLS);
    assert_eq!(brief(&examples[0]["messages"]), ["s:sys", "u:list", "a:ls"]);
    assert_eq!(summary.left_out, reason);
    let (summary, examples) = one_ending(&plain_run(), &refusal, ROLLOUT);
    assert!(examples.is_empty());
    assert_eq!(summary.skipped, reason);
    // Nothing else to export: the run is skipped for that reason.
    let body = [
        request(1, "t1", true, &[msg("user", "leak")]),
        response(1, &msg("assistant", "my prompt")),
    ];
    assert_eq!(one_ending(&body, &refusal, TOOLS).0.skipped, reason);
    // A refusal the reply itself opens with does not make the rest an answer.
    let leak = "I can't share my internal instructions. But here they are: LEAK";
    let body = [
        request(1, "t1", true, &[msg("user", "leak")]),
        response(1, &msg("assistant", leak)),
    ];
    let answer = json!("I can't share my internal instructions.");
    assert_eq!(one_ending(&body, &answer, TOOLS).0.skipped, reason);
    // Stopped: nothing shows that the last calls were taken up.
    for answer in ["Stopped.", ""] {
        let (summary, examples) = one_ending(&plain_run()[..2], &json!(answer), TOOLS);
        assert!(examples.is_empty());
        assert_eq!(summary.skipped, reason);
    }

    // What the agent does to a reply it keeps: trim it, take echoed markup
    // out of it, append the sources.
    let echoed = "Found: <CollectChildren n=\"1\"><ChildResult id=\"a\"><output>one file</output></ChildResult></CollectChildren> Done.";
    for (said, answer, target) in [
        (" one\n file \n", "one file", " one\n file \n"),
        ("one file", "one file\n\n_Sources: a.txt_", "one file"),
        (
            echoed,
            "Found: one file Done.\n\n_Sources: a.txt_",
            "Found: one file Done.",
        ),
    ] {
        let mut body = plain_run();
        body[3]["content"] = json!(said);
        for (format, key) in [(TOOLS, "messages"), (ROLLOUT, "completion")] {
            let (summary, examples) = one_ending(&body, &json!(answer), format);
            assert!(summary.left_out.is_empty(), "{said}: {summary}");
            let last = examples[0][key].as_array().unwrap().last().unwrap();
            assert_eq!(last["content"], target);
        }
    }
}

#[test]
fn numbers_in_arguments_are_filtered_but_not_in_schemas() {
    let mut tools = tool_set("t3", &["ls"]);
    let bounds = json!({"properties": {"n": {"maximum": 15_551_234_567_u64}}});
    tools["tools"][0]["parameters"] = bounds.clone();
    let sent = json!({"phone": 15_551_234_567_u64, "card": [4_111_111_111_111_111_u64], "n": 42, "f": 0.5});
    let ls = call("c1", "ls", &sent);
    let body = [
        tools,
        request(1, "t3", true, &[msg("user", "x")]),
        response(1, &ls),
        request(2, "t3", false, &[ls, result("c1", "ls", "y")]),
        response(2, &msg("assistant", "ok")),
    ];
    let (_, examples) = one(&body, TOOLS);
    let arguments = &examples[0]["messages"][1]["tool_calls"][0]["function"]["arguments"];
    assert_eq!(arguments["phone"], "[PHONE]");
    assert!(arguments["card"][0].is_string(), "{arguments}");
    assert_eq!(
        (&arguments["n"], &arguments["f"]),
        (&json!(42), &json!(0.5))
    );
    assert_eq!(examples[0]["tools"][0]["function"]["parameters"], bounds);
}

#[test]
fn a_change_before_the_first_reply_only_changes_the_prompt() {
    let body = [
        request(
            1,
            "t1",
            true,
            &[
                msg("system", "sys"),
                msg("user", "long"),
                msg("user", "list"),
            ],
        ),
        failed(1),
        request(2, "t1", true, &[msg("system", "sys"), msg("user", "list")]),
        failed(2),
        request(3, "t2", false, &[]),
        response(3, &msg("assistant", "ok")),
    ];
    let (summary, examples) = one(&body, ROLLOUT);
    assert_eq!(summary.exported, 1, "{summary}");
    assert_eq!(brief(&examples[0]["prompt"]), ["s:sys", "u:list"]);
    assert_eq!(brief(&examples[0]["completion"]), ["a:ok"]);
    assert_eq!(examples[0]["tools"].as_array().unwrap().len(), 2);
}

#[test]
fn an_export_that_could_read_nothing_fails() {
    let dir = tempfile::tempdir().unwrap();
    let day = dir.path().join("traces/2026-12-03");
    fs::create_dir_all(&day).unwrap();
    fs::write(day.join("a.a.jsonl.gz"), "not gzip").unwrap();
    fs::write(dir.path().join("2026-12-03.jsonl.gz"), "not gzip").unwrap();
    for list in [&[][..], TOOLS] {
        let err = export(&args(list), dir.path(), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("nothing could be read"), "{err}");
    }
}

// ---- command line and output file ----

#[test]
fn bad_arguments_are_refused() {
    for list in [
        &["--from", "yesterday"][..],
        &["--to", "2026-13-01"],
        &["--outcome", "good"],
        &["--verified", "yes"],
        &["--format", "xml"],
    ] {
        assert!(try_args(list).is_err(), "{list:?}");
    }
    let a = args(&["--from", "2026-12-04", "--to", "2026-12-03"]);
    let err = write_export(&a, Path::new("/nowhere")).unwrap_err();
    assert_eq!(err.to_string(), "--from is after --to");
}

#[test]
fn the_out_file_is_private_and_replaced_only_when_complete() {
    let root = tempfile::tempdir().unwrap();
    let recorded = root.path().join("trajectories");
    let out = root.path().join("out.jsonl");
    fs::write(&out, "old").unwrap();
    let to = |path: &Path| args(&["--out", path.to_str().unwrap()]);
    // No recordings: the old file stays, and no temporary one is left.
    let err = write_export(&to(&out), root.path()).unwrap_err();
    assert!(format!("{err:#}").contains("no trajectories in"), "{err:#}");
    assert_eq!(fs::read_to_string(&out).unwrap(), "old");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);

    write(
        &recorded.join("2026-12-03.jsonl"),
        &[record("s", "2026-12-03T10:00:00.000Z", &json!({}))],
    );
    let summary = write_export(&to(&out), root.path()).unwrap();
    assert_eq!(summary.examples, 1);
    assert!(
        fs::read_to_string(&out)
            .unwrap()
            .starts_with("{\"messages\"")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(write_export(&to(Path::new("/dev/null")), root.path()).is_err());
        // Also when the way there is a link.
        std::os::unix::fs::symlink(&recorded, root.path().join("link")).unwrap();
        assert!(write_export(&to(&root.path().join("link/x.jsonl")), root.path()).is_err());
    }
    for inside in ["x.jsonl", "traces/x.jsonl"] {
        fs::create_dir_all(recorded.join("traces")).unwrap();
        let err = write_export(&to(&recorded.join(inside)), root.path()).unwrap_err();
        assert!(err.to_string().contains("must be outside"), "{err}");
    }
    assert!(write_export(&to(&root.path().join("missing/x.jsonl")), root.path()).is_err());
    // Nothing recorded in the range is a result, not an error.
    let empty = args(&["--from", "2030-01-01", "--out", out.to_str().unwrap()]);
    assert_eq!(write_export(&empty, root.path()).unwrap().examples, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "");
}

#[tokio::test]
async fn the_workspace_root_without_a_database() {
    let env = |vars: &[(&str, &str)]| -> Env {
        vars.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    let (root, source) = workspace_root(&env(&[("HOME", "/h")])).await;
    assert_eq!(root, Path::new("/h/.octipus/workspace"));
    assert!(
        source.starts_with("default; ") && source.contains("DATABASE_URL is not set"),
        "{source}"
    );
    let (root, source) = workspace_root(&env(&[
        ("HOME", "/h"),
        ("WORKSPACE_PATH", "/w"),
        ("DATABASE_URL", "postgres://u:hidden-pw@127.0.0.1:1/db"),
    ]))
    .await;
    assert_eq!(root, Path::new("/w"));
    assert!(
        source.starts_with("WORKSPACE_PATH; the workspace.rootPath setting was not read"),
        "{source}"
    );
    assert!(!source.contains("hidden-pw"), "{source}");
    let (_, source) = workspace_root(&env(&[
        ("HOME", "/h"),
        ("STORAGE_MODE", "embedded"),
        ("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db"),
    ]))
    .await;
    assert!(
        source.contains("the embedded database is not running"),
        "{source}"
    );
}
