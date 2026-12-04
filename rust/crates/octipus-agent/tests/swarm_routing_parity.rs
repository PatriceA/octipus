//! Swarm routing parity: the attempt ladder (crash retry, lane backup,
//! contract retries with feedback, cumulative discarded spend), the scorer
//! gate, its verdict and helpers, and receipts run through Node
//! (tests/swarm-routing-peer.ts, the real `src/` modules) and through this
//! crate must give the same answers. `fixtures/swarm-routing.json` is Node's
//! answer, recorded with `RECORD_SWARM_FIXTURE=1`; it keeps the check alive
//! once src/ is gone.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::{node_command, repo_root};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    Attempt, AttemptPlan, BackupResolver, ChildKind, ChildResult, ChildStatus, Fork, LevelDefaults,
    ModelChoice, Route, Scorable, Scorer, ScorerContext, ScorerFailure, ScorerOutcome,
    SideEffectCounters, SpawnReason, SwarmNode, SwarmReceipt, apply_scorer_verdict,
    derive_code_diff_scorer, derive_schema_scorer, format_command_output, looks_catastrophic,
    prefer_earlier_attempt, render_contract_feedback, run_attempts, run_scorers,
};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm-routing.json")
}

fn status(s: &str) -> ChildStatus {
    use ChildStatus as S;
    [
        S::Ok,
        S::Budget,
        S::Timeout,
        S::ToolError,
        S::ProviderError,
        S::Cancelled,
        S::Denied,
        S::ConcurrencyLimit,
        S::CacheHit,
        S::ContractFailed,
    ]
    .into_iter()
    .find(|x| x.as_str() == s)
    .unwrap_or_else(|| panic!("status {s}"))
}

fn failure(scorer: &str, reason: &str) -> Value {
    json!({"scorer": scorer, "reason": reason})
}

fn fixed(scorer: &str, reason: &str) -> Value {
    json!({"scorer": scorer, "reason": reason, "retryable": false})
}

fn rc(files: u64, commands: u64, errors: u64) -> Value {
    json!({"filesChanged": files, "commandsRun": commands, "toolErrors": errors})
}

fn nested(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

fn score(scorers: Value, result: Value) -> Value {
    json!({"fn": "score", "scorers": scorers, "result": result})
}

fn ladder(results: Value, over: &Value) -> Value {
    let mut op = json!({
        "fn": "ladder", "results": results, "backup": null, "allowBackup": true, "retries": 1,
        "tokenCap": 80_000, "wallCapMs": 600_000, "elapsedMs": 0, "aborted": false,
        "model": {"id": "m1", "name": "m1-row"},
    });
    for (k, v) in over.as_object().unwrap() {
        op[k] = v.clone();
    }
    op
}

fn ops() -> Vec<Value> {
    let mut ops = Vec::new();
    for (failures, attempt, max) in [
        (
            json!([
                failure("file_exists", "file \"notes.md\" does not exist"),
                failure("json", "missing required keys: body")
            ]),
            1,
            2,
        ),
        (json!([]), 1, 1),
        (
            json!([failure("regex(/Ü😀/)", "output does not match /Ü😀/")]),
            2,
            3,
        ),
    ] {
        ops.push(json!({"fn": "feedback", "failures": failures, "attempt": attempt, "max": max}));
    }

    let out = |o: &str| json!({"output": o});
    let long = "x".repeat(70);
    let text_scorers = [
        (json!([{"kind": "non_empty"}]), out("")),
        (json!([{"kind": "non_empty"}]), out(" \u{feff}\u{a0}\n")),
        (json!([{"kind": "non_empty"}]), out("x")),
        (json!([{"kind": "non_empty"}]), json!({"output": null})),
        (
            json!([{"kind": "contains", "value": "PASS"}]),
            out("all PASS"),
        ),
        (json!([{"kind": "contains", "value": "PASS"}]), out("fail")),
        (
            json!([{"kind": "contains", "value": "ok", "on": "notes"}]),
            json!({"output": "ok", "notes": "nope"}),
        ),
        (
            json!([{"kind": "contains", "value": "ok", "on": "notes"}]),
            json!({"output": "x", "notes": "is ok"}),
        ),
        (
            json!([{"kind": "contains", "value": format!("{long}😀")}]),
            out("y"),
        ),
        (
            json!([{"kind": "regex", "pattern": "^PASS\\b"}]),
            out("PASS 3/3"),
        ),
        (
            json!([{"kind": "regex", "pattern": "^pass", "flags": "i"}]),
            out("PASS"),
        ),
        (json!([{"kind": "regex", "pattern": "^pass"}]), out("PASS")),
        (
            json!([{"kind": "regex", "pattern": "a", "flags": "gg"}]),
            out("a"),
        ),
        (
            json!([{"kind": "regex", "pattern": "a", "flags": "uv"}]),
            out("a"),
        ),
        (
            json!([{"kind": "regex", "pattern": "a", "flags": "x"}]),
            out("a"),
        ),
        (
            json!([{"kind": "regex", "pattern": "b", "flags": "y"}]),
            out("ab"),
        ),
        (
            json!([{"kind": "regex", "pattern": "a", "flags": "gy"}]),
            out("ab"),
        ),
        (json!([{"kind": "regex", "pattern": "^.$"}]), out("😀")),
        (
            json!([{"kind": "regex", "pattern": "^.$", "flags": "u"}]),
            out("😀"),
        ),
        (
            json!([{"kind": "regex", "pattern": "\\s", "flags": ""}]),
            out("a\u{feff}b"),
        ),
        (
            json!([{"kind": "regex", "pattern": "^a.b$", "flags": "s"}]),
            out("a\nb"),
        ),
        (
            json!([{"kind": "regex", "pattern": "^b", "flags": "m"}]),
            out("a\nb"),
        ),
        (
            json!([{"kind": "regex", "pattern": format!("{long}q")}]),
            out("z"),
        ),
        (
            json!([{"kind": "regex", "pattern": "fine", "on": "notes"}]),
            json!({"output": "fine", "notes": "bad"}),
        ),
        (
            json!([{"kind": "regex", "pattern": "(", "flags": "i"}]),
            out("a"),
        ),
        (json!([{"kind": "json"}]), out("```json\n{\"a\":1}\n```")),
        (json!([{"kind": "json"}]), out("not json")),
        (json!([{"kind": "json", "object": true}]), out("[1,2]")),
        (
            json!([{"kind": "json", "object": true}]),
            json!({"output": null}),
        ),
        (json!([{"kind": "json"}]), json!({"output": null})),
        (
            json!([{"kind": "json", "requiredKeys": ["a", "b", "c"]}]),
            out("{\"a\":1}"),
        ),
        (json!([{"kind": "json", "requiredKeys": ["a"]}]), out("42")),
        // Nesting at and past serde_json's 128 limit (Node has none), plus
        // the grammar edges the non-recursive parser decides itself.
        (json!([{"kind": "json"}]), out(&nested(127))),
        (json!([{"kind": "json"}]), out(&nested(128))),
        (json!([{"kind": "json"}]), out(&nested(200))),
        (json!([{"kind": "json"}]), out(&format!("{}]", nested(200)))),
        (
            json!([{"kind": "json", "requiredKeys": ["a", "b", "\u{e9}"]}]),
            out(&format!(
                "{{\"a\":{},\"b\\u0000\":1,\"\\u00e9\":2}}",
                nested(200)
            )),
        ),
        (
            json!([{"kind": "json", "requiredKeys": ["a"]}]),
            out("{\"b\":{\"a\":1},\"\\ud800\":[]}"),
        ),
        (json!([{"kind": "json"}]), out("[1,]")),
        (json!([{"kind": "json"}]), out("{\"a\":1,}")),
        (json!([{"kind": "json"}]), out("01")),
        (json!([{"kind": "json"}]), out("[-0.5e+3, 1E2, -0]")),
        (json!([{"kind": "json"}]), out("1.")),
        (json!([{"kind": "json"}]), out("\"\t\"")),
        (json!([{"kind": "json"}]), out("\"\\x\"")),
        (json!([{"kind": "json"}]), out("[tru]")),
        (json!([{"kind": "json"}]), out("{} {}")),
        (json!([{"kind": "json"}]), out("[{\"a\" 1}]")),
        (
            json!([{"kind": "json", "requiredKeys": ["a"]}]),
            out("  {\"a\":null}  "),
        ),
        (
            json!([{"kind": "json", "requiredKeys": []}]),
            out("\"str\""),
        ),
        (
            json!([{"kind": "file_exists", "path": "notes.md"}]),
            out("x"),
        ),
        (
            json!([{"kind": "command_exit_zero", "command": "npm test --workspace=a-very-long-package-name-here"}]),
            out("x"),
        ),
    ];
    for (scorers, result) in text_scorers {
        ops.push(score(scorers, result));
    }

    // side_effect: on the receipt; `filesTouched` can rescue a file miss.
    let with = |receipt: Value| json!({"output": "done", "receipt": receipt});
    let se = |v: Value| json!([v]);
    for (scorers, result, touched) in [
        (
            se(json!({"kind": "side_effect", "minFilesChanged": 1})),
            json!({"output": "x"}),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "minFilesChanged": 1})),
            with(
                json!({"filesChanged": 0, "commandsRun": 0, "toolErrors": 0, "unavailable": true}),
            ),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "minFilesChanged": 2})),
            with(rc(0, 0, 0)),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "minFilesChanged": 2})),
            with(rc(0, 0, 0)),
            json!(1),
        ),
        (
            se(json!({"kind": "side_effect", "minFilesChanged": 2})),
            with(rc(0, 0, 0)),
            json!(3),
        ),
        (
            se(json!({"kind": "side_effect", "minCommandsRun": 1, "maxToolErrors": 0})),
            with(rc(5, 0, 2)),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "requireWorkingTools": true})),
            with(
                json!({"filesChanged": 0, "commandsRun": 0, "toolErrors": 2, "byName": {"spawn_child": 1}}),
            ),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "requireWorkingTools": true})),
            with(
                json!({"filesChanged": 0, "commandsRun": 0, "toolErrors": 2, "byName": {"websearch__search": 1}}),
            ),
            Value::Null,
        ),
        (
            se(json!({"kind": "side_effect", "requireWorkingTools": true})),
            with(rc(0, 0, 0)),
            Value::Null,
        ),
    ] {
        let mut op = score(scorers, result);
        op["filesTouched"] = touched;
        ops.push(op);
    }

    // any_of, and several scorers at once.
    ops.push(score(
        json!([{"kind": "any_of", "scorers": [{"kind": "contains", "value": "A"}, {"kind": "file_exists", "path": "x"}]}]),
        out("B"),
    ));
    ops.push(score(
        json!([{"kind": "any_of", "scorers": [{"kind": "file_exists", "path": "x"}, {"kind": "command_exit_zero", "command": "pytest -q"}]}]),
        out("B"),
    ));
    ops.push(score(
        json!([{"kind": "any_of", "scorers": [{"kind": "file_exists", "path": "x"}, {"kind": "non_empty"}]}]),
        out("B"),
    ));
    ops.push(score(
        json!([{"kind": "non_empty"}, {"kind": "json"}, {"kind": "contains", "value": "z"}, {"kind": "regex", "pattern": "B"}]),
        out("B"),
    ));

    let counters = json!({"toolCalls": 3, "filesChanged": 1, "commandsRun": 2, "approvalsRequired": 0, "approvalsDenied": 0, "autoApproved": 1, "permissionDenials": 1, "toolErrors": 1, "byName": {"shell__run": 2, "filesystem__write": 1}});
    for c in [counters.clone(), Value::Null] {
        ops.push(json!({"fn": "receipt", "args": {"nodeId": "n1", "kind": "subagent", "status": "contract_failed", "counters": c, "usedTokens": 1234, "tokenCap": 40_000, "durationMs": 77}}));
    }
    let mut other = counters.clone();
    other["byName"] = json!({"shell__run": 1, "web": 4});
    other["policyRefusals"] = json!(["rm", "dd"]);
    let mut first = counters;
    first["policyRefusals"] = json!(["dd", "sudo"]);
    ops.push(json!({"fn": "merge", "a": first, "b": other}));

    for (outcome, notes) in [
        (
            json!({"passed": true, "ran": 1, "failures": [], "notEvaluated": "run cancelled"}),
            json!("prior"),
        ),
        (
            json!({"passed": false, "ran": 2, "failures": [failure("json", "bad"), failure("non_empty", "output is empty")]}),
            json!("prior"),
        ),
        (
            json!({"passed": false, "ran": 1, "failures": [failure("json", "bad")], "notEvaluated": "cancelled"}),
            Value::Null,
        ),
        (
            json!({"passed": true, "ran": 1, "failures": []}),
            Value::Null,
        ),
        (json!({"passed": true, "ran": 1, "failures": []}), json!("")),
    ] {
        ops.push(json!({"fn": "verdict", "outcome": outcome, "notes": notes}));
    }

    let cf = |n: usize, receipt: Value| {
        let mut v = json!({"status": "contract_failed", "used": 1, "failures": (0..n).map(|i| failure("s", &i.to_string())).collect::<Vec<_>>()});
        if !receipt.is_null() {
            v["receipt"] = receipt;
        }
        v
    };
    for (current, retried) in [
        (cf(1, Value::Null), cf(2, rc(0, 0, 0))),
        (cf(1, Value::Null), cf(2, rc(1, 0, 0))),
        (cf(1, Value::Null), cf(2, rc(0, 1, 0))),
        (cf(1, Value::Null), cf(2, Value::Null)),
        (
            cf(1, Value::Null),
            cf(
                2,
                json!({"filesChanged": 0, "commandsRun": 0, "toolErrors": 0, "unavailable": true}),
            ),
        ),
        (cf(2, Value::Null), cf(2, rc(0, 0, 0))),
        (json!({"status": "ok", "used": 1}), cf(2, rc(0, 0, 0))),
    ] {
        ops.push(json!({"fn": "prefer", "current": current, "retried": retried}));
    }

    for (stdout, stderr) in [
        (String::new(), " \n".to_owned()),
        ("out".to_owned(), "err".to_owned()),
        ("o".repeat(1500), "e".repeat(1500)),
        ("o".repeat(2500), String::new()),
        ("o".repeat(1500), "e".repeat(200)),
        (format!("{}😀tail", "ü".repeat(2100)), String::new()),
    ] {
        ops.push(json!({"fn": "formatOutput", "stdout": stdout, "stderr": stderr}));
    }
    for pattern in [
        "(a+)+$",
        "(a|b)*",
        "(\\w+\\s?)*",
        "abc",
        "(a*) {2}",
        "(a{2,})\u{feff}+",
        "(x)+",
    ] {
        ops.push(json!({"fn": "catastrophic", "pattern": pattern}));
    }
    for (schema, shape) in [
        (
            json!({"type": "object", "required": ["a", 1, "b"]}),
            json!("json"),
        ),
        (json!({"properties": {"a": {}}}), json!("code-diff")),
        (json!([1]), Value::Null),
        (Value::Null, json!("markdown")),
    ] {
        let mut op = json!({"fn": "derive", "schema": schema});
        if !shape.is_null() {
            op["shape"] = shape;
        }
        ops.push(op);
    }

    // The attempt ladder.
    let r = |s: &str, used: u64| json!({"status": s, "used": used});
    let gate = |reason: &str, used: u64| json!({"status": "contract_failed", "used": used, "failures": [failure("file_exists", reason)], "notes": format!("Scorer gate failed: file_exists: {reason}")});
    let b = json!({"backup": {"id": "b1", "name": "b1-row"}});
    let long_note = format!("{}😀{}", "é".repeat(195), "z".repeat(20));
    let scenarios = vec![
        (json!([r("ok", 100)]), json!({})),
        (json!([r("provider_error", 10), r("ok", 20)]), b.clone()),
        (json!([r("provider_error", 10), r("ok", 20)]), json!({})),
        (
            json!([r("provider_error", 10), r("ok", 20)]),
            json!({"backup": {"id": "m1", "name": "m1-row"}}),
        ),
        (
            json!([r("provider_error", 10), r("ok", 20)]),
            json!({"backup": {"id": "m1", "name": "other-row"}}),
        ),
        (
            json!([r("provider_error", 10), r("ok", 20)]),
            json!({"backup": {"id": "m1", "name": ""}}),
        ),
        (
            json!([r("tool_error", 5), r("tool_error", 6), r("ok", 7)]),
            b.clone(),
        ),
        (json!([r("tool_error", 5), r("ok", 6)]), b.clone()),
        (
            json!([r("tool_error", 5), r("tool_error", 6), r("ok", 7)]),
            json!({}),
        ),
        (
            json!([r("provider_error", 10), r("ok", 20)]),
            json!({"backup": {"id": "b1", "name": "b1-row"}, "allowBackup": false}),
        ),
        (
            json!([r("provider_error", 10), r("ok", 20)]),
            json!({"backup": "throw"}),
        ),
        (json!([r("budget", 10), r("ok", 20)]), b.clone()),
        (json!([r("timeout", 10), r("ok", 20)]), b.clone()),
        (json!([gate("missing", 100), r("ok", 50)]), json!({})),
        (
            json!([
                gate("missing", 100),
                gate("still missing", 60),
                gate("again", 70)
            ]),
            json!({"retries": 2}),
        ),
        (
            json!([gate("missing", 100), r("ok", 50)]),
            json!({"retries": 0}),
        ),
        (
            json!([{"status": "contract_failed", "used": 9, "notes": "Task drift detected"}, r("ok", 1)]),
            json!({}),
        ),
        (json!([gate("missing", 78_000), r("ok", 1)]), json!({})),
        (
            json!([gate("missing", 100), r("ok", 1)]),
            json!({"elapsedMs": 590_000}),
        ),
        (
            json!([gate("missing", 100), r("ok", 1)]),
            json!({"elapsedMs": 100_000}),
        ),
        (
            json!([{"status": "contract_failed", "used": 3, "failures": [fixed("command_exit_zero(npm test)", "no shell"), failure("json", "bad")]}, r("ok", 1)]),
            json!({}),
        ),
        (
            json!([gate("missing", 100), r("ok", 1)]),
            json!({"aborted": true}),
        ),
        (
            json!([gate("missing", 100), r("provider_error", 40)]),
            json!({}),
        ),
        (
            json!([gate("missing", 100), {"status": "contract_failed", "used": 30, "failures": [failure("a", "1"), failure("b", "2")], "receipt": rc(0, 0, 0)}]),
            json!({"retries": 2}),
        ),
        (
            json!([gate("missing", 100), {"status": "contract_failed", "used": 30, "failures": [failure("a", "1"), failure("b", "2")], "receipt": rc(2, 0, 0)}, r("ok", 5)]),
            json!({"retries": 2}),
        ),
        (
            json!([r("provider_error", 10), gate("missing", 20), r("ok", 5)]),
            json!({"backup": {"id": "b1", "name": "b1-row"}, "elapsedMs": 100_000}),
        ),
        (
            json!([{"status": "tool_error", "used": 5, "notes": long_note, "receipt": rc(0, 0, 3)}, r("ok", 6)]),
            json!({}),
        ),
        (
            json!([gate("missing", 5_000), gate("missing", 2_000), r("ok", 1)]),
            json!({"tokenCap": 10_000, "retries": 3}),
        ),
        (
            json!([gate("missing", 1), gate("x", 1)]),
            json!({"retries": 1, "wallCapMs": 30_200}),
        ),
        // A fork on another model than its seed runs the ordinary child, the
        // contract feedback leading its message (contract-retry.test.ts).
        (
            json!([gate("missing", 10), r("ok", 5)]),
            json!({"fork": "parent-model"}),
        ),
        // A fork on its seed's model stays the fork until the backup retry.
        (
            json!([r("provider_error", 10), gate("missing", 20), r("ok", 5)]),
            json!({"fork": "m1", "backup": {"id": "b1", "name": "b1-row"}}),
        ),
        (
            json!([gate("missing", 10), r("ok", 5)]),
            json!({"fork": "m1"}),
        ),
    ];
    for (results, over) in scenarios {
        ops.push(ladder(results, &over));
    }
    ops
}

fn counters_from(v: &Value) -> Option<SideEffectCounters> {
    (!v.is_null()).then(|| serde_json::from_value(v.clone()).unwrap())
}

fn script_receipt(v: &Value, node: &str, status: ChildStatus, used: u64, cap: u64) -> SwarmReceipt {
    let counters = if v["unavailable"] == json!(true) {
        None
    } else {
        Some(SideEffectCounters {
            files_changed: v["filesChanged"].as_u64().unwrap(),
            commands_run: v["commandsRun"].as_u64().unwrap(),
            tool_errors: v["toolErrors"].as_u64().unwrap(),
            by_name: serde_json::from_value(v.get("byName").cloned().unwrap_or(json!({}))).unwrap(),
            ..SideEffectCounters::default()
        })
    };
    SwarmReceipt::build(node, ChildKind::Agent, status, counters, (used, cap), 0)
}

fn scripted(s: &Value, node: &str, cap: u64) -> ChildResult {
    let st = status(s["status"].as_str().unwrap());
    let used = s["used"].as_u64().unwrap();
    let mut r = ChildResult::new(
        node.to_owned(),
        ChildKind::Agent,
        st,
        (st == ChildStatus::Ok).then(|| "done".to_owned()),
        used,
        s.get("notes").and_then(Value::as_str).map(str::to_owned),
    );
    if let Some(f) = s.get("failures") {
        let failures: Vec<ScorerFailure> = serde_json::from_value(f.clone()).unwrap();
        r.scorer_outcome = Some(ScorerOutcome {
            passed: false,
            ran: u32::try_from(failures.len()).unwrap(),
            failures,
            not_evaluated: None,
        });
    }
    if let Some(v) = s.get("receipt") {
        r.receipt = Some(script_receipt(v, node, st, used, cap));
    }
    r
}

struct Backup(Value, Mutex<Vec<String>>);

impl BackupResolver for Backup {
    fn backup_for<'a>(
        &'a self,
        lane: &'a str,
    ) -> BoxFuture<'a, Result<Option<ModelChoice>, String>> {
        self.1.lock().unwrap().push(lane.to_owned());
        async move {
            match &self.0 {
                Value::Null => Ok(None),
                Value::String(s) if s == "throw" => Err("registry down".to_owned()),
                b => Ok(Some(ModelChoice {
                    model_id: b["id"].as_str().unwrap().to_owned(),
                    name: b["name"].as_str().unwrap().to_owned(),
                })),
            }
        }
        .boxed()
    }
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn rust_ladder(op: &Value) -> Value {
    block_on(async {
        let parent = SwarmNode::root("parent-1", "general", &LevelDefaults::default());
        if op["aborted"] == json!(true) {
            parent.cancel("stopped");
        }
        let backup = Backup(op["backup"].clone(), Mutex::new(Vec::new()));
        let wall = Duration::from_millis(op["wallCapMs"].as_u64().unwrap());
        let plan = AttemptPlan {
            model: ModelChoice {
                model_id: op["model"]["id"].as_str().unwrap().to_owned(),
                name: op["model"]["name"].as_str().unwrap().to_owned(),
            },
            route: Route::Primary,
            reason: SpawnReason::Normal,
            requested_model: op["model"]["id"].as_str().unwrap().to_owned(),
            lane: "agents".to_owned(),
            allow_backup: op["allowBackup"].as_bool().unwrap(),
            backup: Some(&backup),
            message: "ORIGINAL TASK BODY".to_owned(),
            tokens_cap: op["tokenCap"].as_u64().unwrap(),
            wall_cap: wall,
            started: Instant::now()
                .checked_sub(Duration::from_millis(op["elapsedMs"].as_u64().unwrap()))
                .unwrap(),
            contract_retries: u32::try_from(op["retries"].as_u64().unwrap()).unwrap(),
            fork: op["fork"].as_str().map(|m| Fork {
                model_id: m.to_owned(),
                ordinary_message: "ORDINARY TASK BODY".to_owned(),
            }),
        };
        let results = op["results"].as_array().unwrap();
        let calls = Mutex::new(Vec::new());
        let mut runner = |a: Attempt| {
            let mut c = calls.lock().unwrap();
            c.push(json!({
                "model": a.model.model_id, "name": a.model.name, "route": a.route.as_str(),
                "reason": a.reason.as_str(), "newNode": a.new_node, "message": a.message,
                "tokensCap": a.tokens_cap, "wallS": (a.wall_cap.as_millis() + 500) / 1000,
            }));
            if op["fork"].is_string() {
                c.last_mut().unwrap()["fork"] = json!(a.fork);
            }
            let s = &results[(c.len() - 1).min(results.len() - 1)];
            let r = scripted(s, &format!("n{}", c.len()), a.tokens_cap);
            async move { r }
        };
        let fin = run_attempts(&parent, &plan, &mut runner).await;
        let policy = fin.applied_route_policy.as_ref().unwrap();
        json!({
            "calls": calls.into_inner().unwrap(),
            "lanes": backup.1.into_inner().unwrap(),
            "final": {
                "nodeId": fin.node_id, "status": fin.status.as_str(), "usedTokens": fin.used_tokens,
                "discardedTokens": fin.discarded_tokens, "notes": fin.notes,
                "failures": fin.scorer_outcome.as_ref().map(|o| o.failures.len()),
                "policy": {
                    "primaryModel": policy.primary_model,
                    "backup": if policy.backup_allowed { "configured_topic_backup" } else { "disabled" },
                    "proseConstraintsControlRouting": false,
                },
            },
        })
    })
}

/// Node's receipt JSON for a scripted `score` op (node id `n`, `ok`).
fn score_receipt(v: &Value) -> SwarmReceipt {
    script_receipt(v, "n", ChildStatus::Ok, 0, 0)
}

fn rust(op: &Value) -> Value {
    match op["fn"].as_str().unwrap() {
        "feedback" => {
            let failures: Vec<ScorerFailure> =
                serde_json::from_value(op["failures"].clone()).unwrap();
            let attempt = u32::try_from(op["attempt"].as_u64().unwrap()).unwrap();
            let max = u32::try_from(op["max"].as_u64().unwrap()).unwrap();
            json!(render_contract_feedback(&failures, attempt, max))
        }
        "score" => {
            let scorers: Vec<Scorer> = serde_json::from_value(op["scorers"].clone()).unwrap();
            let result = &op["result"];
            let receipt = result.get("receipt").map(score_receipt);
            let outcome = block_on(run_scorers(
                &scorers,
                Scorable {
                    output: result["output"].as_str(),
                    notes: result.get("notes").and_then(Value::as_str),
                    receipt: receipt.as_ref(),
                },
                ScorerContext {
                    files_touched: op.get("filesTouched").and_then(Value::as_u64),
                    ..ScorerContext::default()
                },
            ));
            serde_json::to_value(outcome).unwrap()
        }
        "receipt" => {
            let a = &op["args"];
            let kind = if a["kind"] == "agent" {
                ChildKind::Agent
            } else {
                ChildKind::Subagent
            };
            let r = SwarmReceipt::build(
                a["nodeId"].as_str().unwrap(),
                kind,
                status(a["status"].as_str().unwrap()),
                counters_from(&a["counters"]),
                (
                    a["usedTokens"].as_u64().unwrap(),
                    a["tokenCap"].as_u64().unwrap(),
                ),
                a["durationMs"].as_u64().unwrap(),
            );
            json!({"receipt": r.to_json(), "block": r.block()})
        }
        "merge" => {
            let a = counters_from(&op["a"]).unwrap();
            let b = counters_from(&op["b"]).unwrap();
            serde_json::to_value(a.merge(&b)).unwrap()
        }
        "verdict" => {
            let outcome: ScorerOutcome = serde_json::from_value(op["outcome"].clone()).unwrap();
            let (failed, notes) = apply_scorer_verdict(&outcome, op["notes"].as_str());
            let mut v = json!({"contractFailed": failed});
            if let Some(n) = notes {
                v["notes"] = json!(n);
            }
            v
        }
        "prefer" => json!(prefer_earlier_attempt(
            &scripted(&op["current"], "n0", 0),
            &scripted(&op["retried"], "n1", 0)
        )),
        "formatOutput" => json!(format_command_output(
            op["stdout"].as_str().unwrap(),
            op["stderr"].as_str().unwrap()
        )),
        "catastrophic" => json!(looks_catastrophic(op["pattern"].as_str().unwrap())),
        "derive" => json!({
            "schema": derive_schema_scorer(&op["schema"]),
            "codeDiff": derive_code_diff_scorer(op.get("shape").and_then(Value::as_str)),
        }),
        "ladder" => rust_ladder(op),
        other => panic!("unknown op {other}"),
    }
}

/// Node's and Rust's answer agree; an invalid pattern's reason after the
/// pattern is the engine's own wording (V8 vs regress), so only the shared
/// prefix is compared there.
fn same(rust: &Value, node: &Value) -> bool {
    if rust == node {
        return true;
    }
    let reason = |v: &Value| v["failures"][0]["reason"].as_str().map(str::to_owned);
    match (reason(rust), reason(node)) {
        (Some(r), Some(n)) if n.starts_with("invalid regex: Invalid regular expression: ") => {
            let head = |s: &str| s.rsplit_once(": ").map(|(h, _)| h.to_owned());
            let mut a = rust.clone();
            let mut b = node.clone();
            a["failures"][0]["reason"] = json!(head(&r));
            b["failures"][0]["reason"] = json!(head(&n));
            a == b
        }
        _ => false,
    }
}

fn node(ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/swarm-routing-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm routing peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/swarm-routing.json (record with RECORD_SWARM_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let from_node = node(&ops);
    assert_eq!(from_node.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        let r = rust(op);
        assert!(
            same(&r, &from_node[i]),
            "op {i} differs from Node: {op}\nrust: {r}\nnode: {}",
            from_node[i]
        );
    }
    if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node's answer drifted from the recorded fixture"
    );
}

#[test]
fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    let recorded = recorded();
    assert_eq!(recorded.len(), ops.len(), "fixture and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        let r = rust(op);
        assert!(
            same(&r, &recorded[i]),
            "op {i} differs from the fixture: {op}\nrust: {r}\nnode: {}",
            recorded[i]
        );
    }
}

#[test]
fn fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        "PREVIOUS ATTEMPT REJECTED",
        "Recovered after",
        "Still failing after",
        "\"route\":\"backup\"",
        "every tool call failed",
        "none of the 2 alternatives passed",
        "earlier chars omitted",
        "\"disabled\"",
        "ORDINARY TASK BODY",
        "\"fork\":true",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

#[test]
fn json_scorer_survives_nesting_far_past_any_stack() {
    // Too long for the Node peer's argv; the iterative parser has no depth
    // bound, so a million levels must neither overflow nor be rejected.
    let deep = format!("{{\"a\":{}}}", nested(1_000_000));
    let op = score(
        json!([{"kind": "json", "object": true, "requiredKeys": ["a"]}]),
        json!({ "output": deep }),
    );
    assert_eq!(
        rust(&op)["passed"],
        json!(true),
        "{}",
        rust(&op)["failures"]
    );
    let broken = score(
        json!([{"kind": "json"}]),
        json!({ "output": nested(1_000_000) + "]" }),
    );
    assert_eq!(rust(&broken)["passed"], json!(false));
}
