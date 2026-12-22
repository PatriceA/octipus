//! Differential boundary checks for the delivered overnight summary, without
//! starting a backend or a database. Full walker coverage remains in `pipeline_lanes`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

use octipus_agent::pipeline_walk::new_denial_summary;
use serde_json::{Value, json};

fn node_summaries(cases: &Value) -> Value {
    let root = node_reference();
    let mut child = Command::new(root.join("node_modules/.bin/tsx"))
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .args([
            "--eval",
            r"
            import { readFileSync } from 'node:fs';
            import { pipelineNewDenialSummary } from './src/core/agent/pipeline-status.ts';
            const cases = JSON.parse(readFileSync(0, 'utf8'));
            console.log(JSON.stringify(cases.map(c => pipelineNewDenialSummary(
              {metadata: c.metadata, status: c.status}, c.previous) ?? null)));
        ",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(cases.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn overnight_summary_boundaries_match_live_node() {
    let rows: Vec<Value> = (0..53).map(|i| json!({
        "toolId": "shell", "action": "execute", "at": format!("t{i}"), "command": format!("deploy {i}")
    })).collect();
    let cases = json!([
        {"metadata": {}, "status": "completed", "previous": 0},
        {"metadata": {"deniedRequests": null}, "status": "failed", "previous": 0},
        {"metadata": {"deniedRequests": {}}, "status": "failed", "previous": 0},
        {"metadata": {"deniedRequests": rows}, "status": "failed", "previous": 0},
        {"metadata": {"deniedRequests": rows}, "status": "completed", "previous": 3},
        {"metadata": {"deniedRequests": rows}, "status": "completed", "previous": 52},
        {"metadata": {"deniedRequests": rows}, "status": "completed", "previous": 53},
        {"metadata": {"deniedRequests": rows}, "status": "completed", "previous": 54},
        {"metadata": {"deniedRequests": [
            {"toolId": "shell", "action": "execute", "command": "x".repeat(301)},
            {"toolId": "shell", "action": "execute", "command": "😀".repeat(151)},
            {"toolId": "git", "action": "push", "command": "", "reason": "unused"},
            {"toolId": "git", "action": "push", "command": null, "reason": "blocked", "at": null},
            {}
        ]}, "status": "cancelled", "previous": 0}
    ]);
    let node = node_summaries(&cases);
    for (case, expected) in cases
        .as_array()
        .unwrap()
        .iter()
        .zip(node.as_array().unwrap())
    {
        let actual = new_denial_summary(
            &case["metadata"],
            case["status"].as_str().unwrap(),
            case["previous"].as_u64().unwrap().try_into().unwrap(),
        );
        let actual = actual.map_or(Value::Null, |(body, new_count, total_count)|
            json!({"body": body, "newCount": new_count, "totalCount": total_count}));
        assert_eq!(&actual, expected, "case: {case}");
    }
    assert_eq!(
        node.as_array().unwrap().len(),
        cases.as_array().unwrap().len()
    );
    assert_eq!(node[3]["newCount"], 53);
    // Keep only the latest fifty detail lines, while preserving all counts.
    assert!(!node[3]["body"].as_str().unwrap().contains("deploy 2\n"));
    assert!(node[3]["body"].as_str().unwrap().contains("deploy 3\n"));
}

#[test]
fn benchmark_summary_of_large_denial_history() {
    let records: Vec<Value> = (0..10_000)
        .map(|i| {
            json!({
                "toolId": "shell", "action": "execute", "command": format!("check {i}")
            })
        })
        .collect();
    let metadata = json!({"deniedRequests": records});
    let start = Instant::now();
    for _ in 0..1_000 {
        let (body, added, total) =
            new_denial_summary(std::hint::black_box(&metadata), "failed", 5_000).unwrap();
        assert_eq!((added, total), (5_000, 10_000));
        assert!(body.contains("check 9999"));
    }
    eprintln!("1000 summaries of 10000 rows: {:?}", start.elapsed());
    // Observational benchmark: no machine-speed-dependent pass threshold.
}
