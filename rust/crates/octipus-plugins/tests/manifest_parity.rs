//! `manifest::parse_manifest` answers every case exactly as Node's
//! `parseManifest` does: the same accepted data, the same problem texts in the
//! same order. The cases and Node's answers are in
//! `tests/fixtures/manifest_cases.json`, recorded by `tests/manifest-peer.ts`;
//! re-record with `RECORD_MANIFEST_FIXTURE=1` when the Node side changes.

#![allow(clippy::expect_used)] // test helpers outside #[test] fns

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use octipus_plugins::manifest::parse_manifest;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest_cases.json")
}

fn record() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = node_reference();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .current_dir(&root)
        .arg("--import")
        .arg("./scripts/md-loader.mjs")
        .arg(in_node_reference(&crate_dir.join("tests/manifest-peer.ts")))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("run the Node peer");
    assert!(
        out.status.success(),
        "peer failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cases: Value = serde_json::from_slice(&out.stdout).expect("peer JSON");
    std::fs::write(
        fixture(),
        format!("{}\n", serde_json::to_string_pretty(&cases).expect("json")),
    )
    .expect("write fixture");
}

#[test]
fn parse_manifest_matches_node() {
    if std::env::var_os("RECORD_MANIFEST_FIXTURE").is_some() {
        record();
    }
    let cases: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(fixture()).expect("fixture"))
            .expect("fixture JSON");
    assert!(cases.len() > 300, "the fixture lost its cases");
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["case"].as_str().unwrap_or_default();
        assert!(case.get("thrown").is_none(), "{name}: Node threw");
        let got = match parse_manifest(&case["input"]) {
            Ok(data) => serde_json::json!({ "data": data }),
            Err(e) => serde_json::json!({ "problems": e.problems }),
        };
        let mut want = case.get("data").map_or_else(
            || serde_json::json!({ "problems": case["problems"] }),
            |d| serde_json::json!({ "data": d }),
        );
        // The one recorded deviation: an in-process `.wasm` entry is the
        // hooks component this host runs (plan §5a); Node refuses it.
        if name == "in-process wasm entry" {
            assert_eq!(
                want["problems"],
                serde_json::json!([
                    "entry: for runtime \"in-process\" the bundled ES module (.mjs or .js)"
                ]),
                "Node's answer changed: drop this deviation"
            );
            want = serde_json::json!({ "data": case["input"] });
        }
        if got != want {
            failures.push(format!("{name}\n  node: {want}\n  rust: {got}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
