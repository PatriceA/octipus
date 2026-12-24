//! `manifest::parse_manifest` answers every case exactly as Node's
//! `parseManifest` did: the same accepted data, the same problem texts in the
//! same order. The cases and Node's answers are in
//! `tests/fixtures/manifest_cases.json`. They are now Octipus' own expected
//! answers: where Rust changes on purpose, edit the case.

use std::path::Path;

use serde_json::Value;

use octipus_plugins::manifest::parse_manifest;

#[test]
fn parse_manifest_matches_node() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest_cases.json");
    let cases: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(fixture).expect("fixture"))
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
        // hooks component this host runs (plan §5a); Node refused it.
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
