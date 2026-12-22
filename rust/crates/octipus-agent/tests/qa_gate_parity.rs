//! QA verdict gate, handoff and attempt-ledger parity: the reply shapes of
//! src/core/agent/pipeline-loop.test.ts (and the verdict shapes the gate's
//! own tests pin) run through Node (tests/qa-gate-peer.ts, the real
//! `parseQAResult`, `gateQaVerdict`, prompts, `createHandoffContext`,
//! `formatHandoffChain`, ledger) and through `octipus_agent::{qa_gate,
//! handoff}`; every answer must be equal, prompts byte for byte.
//! `fixtures/qa-gate.json` is Node's answer, recorded with
//! `RECORD_QA_GATE_FIXTURE=1`; it keeps the check alive once src/ is gone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::PathBuf;

use common::{node_command, repo_root};
use octipus_agent::handoff::{
    HandoffEnd, create_handoff_context, format_handoff_chain, parse_structured_handoff,
    strip_handoff_block, strip_pipeline_control_blocks,
};
use octipus_agent::qa_gate::{
    AuditScopeStage, GateScope, QaAttempt, QaResult, alias_verdict, attempt_from_verdict,
    audit_scope_before, describe_best_attempt, gate_qa_verdict, incomplete_attempt_note,
    parse_prose_verdict, parse_qa_result, qa_criteria_instruction, qa_verdict_correction_input,
    verdict_fence_bodies, with_qa_verdict_contract,
};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa-gate.json")
}

const QA_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implement: ran the item end to end.\",\n \"whatIDidNotCheck\": [\"performance under load\"], \"confidence\": \"high\"}\n```";
const THIN_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implement: ran it.\", \"confidence\": \"high\"}\n```";
const PROSE_ONLY: &str =
    "Implement: I ran the item end to end and it holds up. Overall I am satisfied.";

fn qa_fail(issue: &str) -> String {
    format!(
        "```json\n{{\"passed\": false, \"issues\": [\"{issue}\"], \"feedback\": \"Implement: {issue}\",\n \"whatIDidNotCheck\": [], \"confidence\": \"high\"}}\n```"
    )
}

fn handoff_block(v: &Value) -> String {
    format!("```handoff\n{v}\n```")
}

/// Every reply shape a QA stage's output can take.
fn replies() -> Vec<String> {
    let long_report = format!(
        "{}\n\nOverall status: PASS\n",
        "Checked 😀 the Implementation. ".repeat(90)
    );
    vec![
        QA_PASS.into(),
        qa_fail("the tests do not pass"),
        qa_fail("still broken"),
        THIN_PASS.into(),
        PROSE_ONLY.into(),
        "Nothing to report yet.".into(),
        "Unparseable audit".into(),
        " \n\t".into(),
        handoff_block(&json!({ "stopped": true, "environmentBlocked": "Required gate: go test ./...; go: command not found" })),
        "Stopped\n```handoff\n{\"stopped\":true}\n```".into(),
        format!("Report.\n{}\n{QA_PASS}", handoff_block(&json!({ "completedWork": "audited", "confidence": "low" }))),
        // Tier 1 scans every fence: a code block above the verdict.
        format!("```ts\nconst passed = false;\n```\n\n{QA_PASS}"),
        // Fence tag variants.
        "```JSON\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implementation checked\", \"whatIDidNotCheck\": \"nothing, the change is trivial\", \"confidence\": \" High \"}\n```".into(),
        "```jsonc\n{\"passed\": false, \"issues\": [\"x\", \"y\"], \"feedback\": \"no\"}\n```".into(),
        "```\n{\"passed\": true, \"issues\": [], \"feedback\": \"untagged\"}\n```".into(),
        "```python\n{\"passed\": true}\n```\nno verdict here".into(),
        // Bare JSON, nothing else.
        "{\"passed\": false, \"issues\": [\"bare\"], \"feedback\": \"bare\", \"retryCount\": 2}".into(),
        // Alias tier: a review's own vocabulary, last block wins.
        "```json\n{\"verdict\": \"approve\", \"blockers\": [], \"summary\": \"Implementation reviewed\", \"recommendations\": []}\n```".into(),
        "```json\n{\"status\": \"ok\", \"notes\": \"service up\"}\n```\n\n```json\n{\"verdict\": \"reject\", \"blockers\": [\"breaks login\"], \"rationale\": \"no\"}\n```".into(),
        // A pasted tool payload is not a verdict.
        "Overall status: FAIL\n\n```json\n{\"result\": \"success\", \"issues\": [], \"summary\": \"171/171 passed\"}\n```".into(),
        "```json\n{\"result\": \"failed\", \"issues\": [\"a test failed\"]}\n```".into(),
        // Null fields skipped, not winning.
        "```json\n{\"passed\": null, \"verdict\": \"fail\", \"issues\": null, \"blockers\": [\"real blocker\"], \"certainty\": \"MEDIUM\"}\n```".into(),
        "```json\n{\"verdict\": \"maybe\", \"blockers\": []}\n```".into(),
        "```json\n{\"verdict\": \"needs-work\", \"criticalIssues\": \"one\", \"not_checked\": [\"perf\", 3, \" \"]}\n```".into(),
        // Inline tier.
        "My verdict: \"passed\": false, \"issues\": [\"first\", \"second\"], \"feedback\": \"see above\" confidence: Low".into(),
        "I think \"passed\": true is right.".into(),
        // Prose tier.
        "## Summary\nGood work.\n\nOverall status: PASS".into(),
        "Overall status: PASS WITH NOTES\n\n## Issues\n- tighten the timeout\n* rename foo\n\n## Next\nmore".into(),
        "Rate overall quality: Needs Work\n**Issues found:**\n- one\n- two\n**Other**".into(),
        "**Verdict:** pass — confidence: high".into(),
        "**Verdict:** not ready".into(),
        "FAIL\nIssues\n- a".into(),
        "### PASS\nAll good, Implementation verified.".into(),
        "Overall quality: Excellent, but Overall status: FAIL".into(),
        long_report,
        // Criteria shapes.
        "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implementation checked\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\", \"criteria\": [{\"criterion\": \"1\", \"met\": true, \"evidence\": \"npm test exit 0\"}, {\"criterion\": \"coverage stays at or above 80 percent\", \"met\": false, \"evidence\": \"79%\"}]}\n```".into(),
        "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implementation checked\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\", \"criteria\": [{\"criterion\": \"#2\", \"met\": true, \"evidence\": \"\"}, {\"criterion\": \"whatever\", \"met\": true, \"evidence\": \"read it\"}, {\"criterion\": \"\", \"met\": true}, {\"criterion\": \"bad\", \"met\": \"yes\"}]}\n```".into(),
        "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implementation checked\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\", \"criteria\": [{\"criterion\": \"Tests pass\", \"met\": true, \"evidence\": \"cargo test exit 0\"}]}\n```".into(),
        "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implementation checked\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\", \"criteria\": [{\"criterion\": \"c1\", \"met\": true, \"evidence\": \"a\"}, {\"criterion\": \"criterion 2\", \"met\": true, \"evidence\": \"b\"}]}\n```".into(),
    ]
}

fn scopes() -> Vec<Value> {
    vec![
        json!([]),
        json!([{ "name": "Implementation", "producesArtifacts": true }]),
        json!([
            { "name": "Requirements & Architecture", "confidence": "low", "producesArtifacts": false },
            { "name": "Implementation", "confidence": "high", "producesArtifacts": true },
        ]),
    ]
}

fn acceptances() -> Vec<Value> {
    vec![
        json!([]),
        json!(["npm test passes", "coverage stays at or above 80 percent"]),
        json!(["Tests pass"]),
    ]
}

fn end(role: &str, name: &str, index: i64) -> Value {
    json!({ "role": role, "stageName": name, "stageIndex": index })
}

fn handoff_outputs() -> Vec<(Value, Value, String)> {
    let long = format!(
        "{}\n\nmiddle para\n\n{}",
        "First part 😀 of a long report.\n".repeat(30),
        "Last part of the report, ending here.\n".repeat(30)
    );
    vec![
        (end("research", "Research", 0), end("coding", "Implement", 1), "Findings:\n- decided to use the existing parser for speed\n- TODO wire the cache later\nShould we keep the legacy endpoint around for now?\nTouched src/core/agent/handoff.ts and ./docs/x.md, see https://example.test/a?b=1).\n1/2 done".into()),
        (end("coding", "Implement", 1), end("qa", "QA", 2), format!("Implemented it.\n{}", handoff_block(&json!({
            "completedWork": "Ported the gate", "decisions": ["keep D1", "", 3], "artifacts": ["rust/x.rs"],
            "openQuestions": [], "nextStageInstructions": "Run the parity test", "confidence": "Medium",
            "stopped": true, "deferredUntil": "2099-11-10T11:40:18+02:00",
            "blockedOnDecision": { "itemId": "12345678-aaaa", "question": "Which DB?", "options": ["a", "b"] },
            "blockedOnPolicy": "  ", "environmentBlocked": "go: command not found",
        })))),
        (end("coding", "Implement", 1), end("review", "", 2), format!("Build failed with an error.\n{}", handoff_block(&json!({ "completedWork": "", "instructions": "fix it", "decisions": [] })))),
        (end("design", "Design", 0), end("coding", "Build", 1), "```handoff\nnot json\n```\nDesign done.\n- approach: hexagonal ports and adapters everywhere".into()),
        (end("review", "Review", 2), end("qa", "QA", 3), long),
        (end("qa", "QA", 3), end("general", "Ship", 4), QA_PASS.into()),
    ]
}

fn ops() -> Vec<Value> {
    let mut ops = vec![];
    for r in replies() {
        ops.push(json!({ "fn": "parse", "output": r }));
        ops.push(json!({ "fn": "prose", "output": r }));
        ops.push(json!({ "fn": "fences", "output": r }));
        ops.push(json!({ "fn": "strip", "output": r }));
        ops.push(json!({ "fn": "structured", "output": r }));
        ops.push(json!({ "fn": "incomplete", "text": r }));
        for scope in scopes() {
            for acceptance in acceptances() {
                ops.push(
                    json!({ "fn": "gate", "output": r, "scope": scope, "acceptance": acceptance,
                                 "checkScope": "item:i1:node:n3" }),
                );
            }
        }
    }
    ops.push(json!({ "fn": "gate", "output": THIN_PASS, "scope": [], "acceptance": [], "repairAttempt": 1 }));
    ops.push(json!({ "fn": "gate", "output": "Unparseable audit", "scope": scopes()[2], "acceptance": [], "repairAttempt": 2 }));
    ops.push(json!({ "fn": "gate", "output": QA_PASS, "scope": [], "acceptance": [], "repairAttempt": 0 }));
    for raw in [
        json!({ "verdict": "PASSED", "confidence": "low" }),
        json!({ "status": "ok", "issues": [] }),
        json!({ "outcome": true, "whatIDidNotCheck": [] }),
        json!({ "result": false, "problems": [], "retryCount": 1.0 }),
        json!(["passed"]),
        json!("pass"),
        json!(null),
        json!({ "verdict": "denied", "blockers": "it", "acceptance": [{ "criterion": "a", "met": false }] }),
    ] {
        ops.push(json!({ "fn": "alias", "raw": raw }));
    }
    for acceptance in acceptances() {
        ops.push(json!({ "fn": "criteria", "acceptance": acceptance }));
        ops.push(json!({ "fn": "contract", "input": "qa: audit {{x}} 😀", "rejection": null, "acceptance": acceptance }));
        ops.push(json!({ "fn": "contract", "input": "qa: audit", "rejection": "the verdict passed without stating", "acceptance": acceptance }));
        ops.push(
            json!({ "fn": "contract", "input": "qa", "rejection": "", "acceptance": acceptance }),
        );
        for hands_off in [false, true] {
            ops.push(json!({ "fn": "correction", "report": PROSE_ONLY, "reason": "no block", "handsOff": hands_off, "acceptance": acceptance }));
        }
    }
    ops.push(json!({ "fn": "incomplete", "text": format!("{}\n```handoff\n{{}}\n```", "x😀".repeat(5000)) }));
    ops.push(json!({ "fn": "scope", "qaIndex": 3, "names": ["Plan", "Research", "Implement", "QA", "Ship"],
                     "produces": [false, false, true, false, true], "confidence": { "1": "low", "2": "high", "4": "low" } }));
    ops.push(json!({ "fn": "scope", "qaIndex": 9, "names": ["A", "B"], "produces": [true], "confidence": {} }));
    for (from, to, out) in handoff_outputs() {
        ops.push(json!({ "fn": "handoff", "from": from, "to": to, "originalRequest": "Port the gate", "stageOutput": out }));
    }
    ops.push(json!({ "fn": "chain", "originalRequest": "Port the gate", "outputs": handoff_outputs().into_iter()
        .map(|(from, to, out)| json!({ "from": from, "to": to, "stageOutput": out })).collect::<Vec<_>>() }));
    ops.push(json!({ "fn": "chain", "originalRequest": "Nothing", "outputs": [] }));
    let acceptance = json!(["npm test passes", "coverage stays at or above 80 percent"]);
    for (verdict, head) in [
        (
            json!({ "passed": false, "issues": ["a", "Acceptance criterion not met: coverage stays at or above 80 percent"], "feedback": "",
                 "retryCount": 0, "criteria": [{ "criterion": "1", "met": true, "evidence": "x" }, { "criterion": "2", "met": false, "evidence": "y" }] }),
            json!("abc1234"),
        ),
        (
            json!({ "passed": true, "issues": [], "feedback": "", "retryCount": 0 }),
            json!(null),
        ),
        (
            json!({ "passed": false, "issues": ["one"], "feedback": "", "retryCount": 0 }),
            json!(""),
        ),
    ] {
        ops.push(json!({ "fn": "attempt", "verdict": verdict, "acceptance": acceptance, "attempt": 2, "head": head }));
    }
    let a = |attempt: u32, passed: bool, met: u32, total: u32, issues: u32, head: Option<&str>| {
        let mut v = json!({ "attempt": attempt, "passed": passed, "criteriaMet": met, "criteriaTotal": total, "issues": issues });
        if let Some(h) = head {
            v["head"] = json!(h);
        }
        v
    };
    for attempts in [
        json!([]),
        json!([
            a(1, false, 4, 5, 1, Some("aaa")),
            a(2, false, 3, 5, 1, Some("bbb plus uncommitted changes"))
        ]),
        json!([a(1, false, 0, 0, 1, None), a(2, false, 0, 0, 1, None)]),
        json!([
            a(1, false, 0, 0, 2, None),
            a(2, true, 0, 0, 5, None),
            a(3, false, 0, 0, 0, None)
        ]),
        json!([a(1, false, 1, 2, 0, None), a(2, false, 1, 2, 3, None)]),
        json!([a(7, false, 0, 0, 1, None)]),
    ] {
        ops.push(json!({ "fn": "best", "attempts": attempts }));
    }
    ops
}

fn strs(v: &Value) -> Vec<String> {
    serde_json::from_value(v.clone()).unwrap()
}

fn qa_json(q: Option<QaResult>) -> Value {
    q.map_or(Value::Null, |q| serde_json::to_value(q).unwrap())
}

fn verdict_from(v: &Value) -> QaResult {
    // The ledger reads a settled verdict; build it through the JSON tier.
    let mut q = parse_qa_result(&v.to_string()).unwrap();
    q.issues = strs(&v["issues"]);
    q
}

fn end_of(v: &Value) -> HandoffEnd {
    HandoffEnd {
        role: v["role"].as_str().unwrap().into(),
        stage_name: v["stageName"].as_str().map(str::to_owned),
        stage_index: v["stageIndex"].as_i64(),
    }
}

fn handoff(original: &str, o: &Value) -> Value {
    create_handoff_context(
        end_of(&o["from"]),
        end_of(&o["to"]),
        original,
        o["stageOutput"].as_str().unwrap(),
        "handoff-1".into(),
        "2026-12-04T06:00:00.000Z".into(),
    )
    .to_json()
}

async fn run_rust(ops: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for op in ops {
        let s = |k: &str| op[k].as_str().unwrap_or_default();
        out.push(match s("fn") {
            "parse" => qa_json(parse_qa_result(s("output"))),
            "prose" => qa_json(parse_prose_verdict(s("output"))),
            "alias" => qa_json(alias_verdict(&op["raw"])),
            "fences" => json!(verdict_fence_bodies(s("output"))),
            "gate" => {
                let scope: Vec<AuditScopeStage> = serde_json::from_value(op["scope"].clone()).unwrap();
                let at = GateScope {
                    check_scope: op["checkScope"].as_str().map(str::to_owned),
                    repair_attempt: op["repairAttempt"].as_u64().map(|n| u32::try_from(n).unwrap()),
                };
                let g = gate_qa_verdict(s("output"), &scope, &strs(&op["acceptance"]), &at, |_| async { None }).await;
                json!({ "verdict": g.verdict, "evidence": g.evidence })
            }
            "contract" => json!(with_qa_verdict_contract(s("input"), op["rejection"].as_str(), &strs(&op["acceptance"]))),
            "correction" => json!(qa_verdict_correction_input(s("report"), s("reason"), op["handsOff"].as_bool().unwrap(), &strs(&op["acceptance"]))),
            "criteria" => json!(qa_criteria_instruction(&strs(&op["acceptance"]))),
            "incomplete" => json!(incomplete_attempt_note(s("text"))),
            "scope" => {
                let confidence: HashMap<i64, String> = op["confidence"].as_object().unwrap().iter()
                    .map(|(k, v)| (k.parse().unwrap(), v.as_str().unwrap().to_owned())).collect();
                let produces: Vec<bool> = serde_json::from_value(op["produces"].clone()).unwrap();
                json!(audit_scope_before(usize::try_from(op["qaIndex"].as_u64().unwrap()).unwrap(), &strs(&op["names"]), &produces, &confidence))
            }
            "handoff" => {
                let h = handoff(s("originalRequest"), op);
                json!({ "formatted": format_handoff_chain(std::slice::from_ref(&h)), "handoff": h })
            }
            "chain" => {
                let chain: Vec<Value> = op["outputs"].as_array().unwrap().iter().map(|o| handoff(s("originalRequest"), o)).collect();
                json!(format_handoff_chain(&chain))
            }
            "structured" => json!(parse_structured_handoff(s("output"))),
            "strip" => json!({ "handoff": strip_handoff_block(s("output")), "control": strip_pipeline_control_blocks(s("output")) }),
            "attempt" => json!(attempt_from_verdict(&verdict_from(&op["verdict"]), &strs(&op["acceptance"]), u32::try_from(op["attempt"].as_u64().unwrap()).unwrap(), op["head"].as_str().map(str::to_owned))),
            "best" => {
                let attempts: Vec<QaAttempt> = serde_json::from_value(op["attempts"].clone()).unwrap();
                json!(describe_best_attempt(&attempts))
            }
            other => panic!("unknown op {other}"),
        });
    }
    out
}

fn node(ops: &[Value]) -> Vec<Value> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = node_command(
        "postgres://unused",
        &repo_root().join("rust/crates/octipus-agent/tests/qa-gate-peer.ts"),
    )
    .env("LOG_LEVEL", "silent")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(Value::from(ops.to_vec()).to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "qa gate peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/qa-gate.json (record with RECORD_QA_GATE_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_ops_equal(got: &[Value], want: &[Value], ops: &[Value], what: &str) {
    assert_eq!(got.len(), ops.len(), "{what} and ops out of step");
    assert_eq!(want.len(), ops.len(), "{what} and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(got[i], want[i], "op {i} differs from {what}: {op}");
    }
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[tokio::test]
async fn rust_matches_node() {
    let ops = ops();
    let from_node = node(&ops);
    assert_ops_equal(&run_rust(&ops).await, &from_node, &ops, "Node");
    if std::env::var_os("RECORD_QA_GATE_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[tokio::test]
async fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    assert_ops_equal(&run_rust(&ops).await, &recorded(), &ops, "the fixture");
}

/// Fresh adversarial boundaries, compared to the real Node functions without
/// replacing the implementation stage's recorded regression fixture.
#[tokio::test]
async fn node_parity_for_criteria_and_handoff_boundaries() {
    let mut ops = vec![];
    let acceptance = json!(["Tests pass", "Coverage is 80 percent"]);
    for criteria in [
        json!([]),
        json!([{"criterion": "#0", "met": true, "evidence": "checked"}]),
        json!([{"criterion": "#3", "met": true, "evidence": "checked"}]),
        json!([
            {"criterion": "#1", "met": true, "evidence": "checked"},
            {"criterion": "#1", "met": false, "evidence": "duplicate"}
        ]),
        json!([
            {"criterion": "#2", "met": false, "evidence": "79 percent"},
            {"criterion": "#1", "met": true, "evidence": "cargo test exit 0"}
        ]),
        json!([
            {"criterion": "Tests pass", "met": true, "evidence": "\u{feff}\t "},
            {"criterion": "Coverage is 80 percent", "met": true, "evidence": "80 percent"}
        ]),
    ] {
        let report = json!({
            "passed": true, "issues": [], "feedback": "Implementation checked",
            "confidence": "high", "whatIDidNotCheck": ["load"], "criteria": criteria
        });
        ops.push(
            json!({"fn": "gate", "output": report.to_string(), "scope": [],
            "acceptance": acceptance, "repairAttempt": 2, "checkScope": "item:edge:node:qa"}),
        );
        ops.push(
            json!({"fn": "attempt", "verdict": report, "acceptance": acceptance,
            "attempt": 2, "head": "abc1234 plus uncommitted changes"}),
        );
    }
    for length in [1999, 2000, 2001, 3999, 4000, 4001] {
        let output = handoff_block(&json!({
            "completedWork": "w".repeat(length), "stopped": "true",
            "blockedOnPolicy": "p".repeat(length), "environmentBlocked": "e".repeat(length),
            "blockedOnDecision": {"itemId": "12345678", "question": "q".repeat(length),
                "options": ["a", "", 42, "b", "c", "d", "e", "f", "g", "h", "i"]}
        }));
        ops.push(json!({"fn": "structured", "output": output}));
        ops.push(json!({"fn": "handoff", "from": end("coding", "Implementation", 1),
            "to": end("qa", "QA", 2), "originalRequest": "Check boundaries", "stageOutput": output}));
    }
    for decision in [
        json!({"itemId": "1234567", "question": "which?"}),
        json!({"itemId": "12345678", "question": " \t "}),
        json!({"itemId": "12345678", "question": "which?"}),
        json!(null),
    ] {
        ops.push(json!({"fn": "structured", "output": handoff_block(&json!({
            "blockedOnDecision": decision, "deferredUntil": "invalid-date", "stopped": true
        }))}));
    }
    for report in [
        "Report\n```handoff\nnot json\n```\nTail".to_owned(),
        format!("Before\n{QA_PASS}\n```json\n{{\"value\": 42}}\n```\nAfter"),
        format!(
            "Report\n{}\n{QA_PASS}",
            handoff_block(&json!({"stopped": true}))
        ),
    ] {
        ops.push(json!({"fn": "strip", "output": report}));
        ops.push(json!({"fn": "incomplete", "text": report}));
    }
    let rust = run_rust(&ops).await;
    let peer = node(&ops);
    assert_ops_equal(&rust, &peer, &ops, "Node boundary cases");
    assert_eq!(ops.len(), 34);
}

/// The fixture exercises every tier and gate outcome it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let ops = ops();
    let answers = recorded();
    let mut seen = std::collections::BTreeSet::new();
    for (op, a) in ops.iter().zip(&answers) {
        match op["fn"].as_str().unwrap() {
            "parse" => {
                seen.insert(format!("source:{}", a["source"].as_str().unwrap_or("none")));
            }
            "gate" => {
                let v = &a["verdict"];
                seen.insert(format!(
                    "gate:{}:{}",
                    v["passed"],
                    v["auditGateReason"].as_str().unwrap_or("-")
                ));
                if v["issues"].as_array().unwrap().iter().any(|i| {
                    i.as_str()
                        .unwrap()
                        .starts_with("Acceptance criterion not met: ")
                }) {
                    seen.insert("gate:unmet".into());
                }
            }
            "best" if a.as_str().unwrap().starts_with("Best attempt") => {
                seen.insert("best".into());
            }
            "structured" if a.get("blockedOnDecision").is_some() => {
                seen.insert("structured:decision".into());
            }
            _ => {}
        }
    }
    for want in [
        "source:json",
        "source:inline",
        "source:prose",
        "source:none",
        "gate:true:-",
        "gate:false:-",
        "gate:false:unparseable",
        "gate:false:report",
        "gate:false:coverage",
        "gate:unmet",
        "best",
    ] {
        assert!(seen.contains(want), "fixture never shows {want}: {seen:?}");
    }
}
