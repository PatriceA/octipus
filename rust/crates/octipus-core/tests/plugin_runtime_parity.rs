//! Node/Rust parity of the runtime part of the plugin manifest: every
//! manifest below is accepted or refused by `runtime_problems` exactly as
//! Node's `parseManifest` (upstream #626) does, with the same messages
//! (tests/plugin-runtime-peer.ts). The manifests vary only the runtime
//! fields of Node's echo-plugin fixture, so every Node problem is a runtime
//! problem. Needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_core::plugin_runtime::runtime_problems;
use serde_json::{Value, json};

/// The Node reference: its plugin fixtures and `tsx`.
fn root() -> PathBuf {
    node_reference()
}

/// Node's test fixture: a valid `package` manifest.
fn fixture() -> Value {
    let path = root().join("src/plugins/packages/fixtures/echo-plugin/octipus-plugin.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `m` with `set` applied; a `null` value removes the field.
fn with(mut m: Value, set: &[(&str, Value)]) -> Value {
    let o = m.as_object_mut().unwrap();
    for (k, v) in set {
        if v.is_null() {
            o.remove(*k);
        } else {
            o.insert((*k).to_owned(), v.clone());
        }
    }
    m
}

/// `m` with `field` present and `null` (zod refuses it, unlike an absent field).
fn explicit_null(mut m: Value, field: &str) -> Value {
    m[field] = Value::Null;
    m
}

fn wasm(set: &[(&str, Value)]) -> Value {
    let base = with(
        fixture(),
        &[
            ("server", Value::Null),
            ("name", json!("echo-wasm")),
            ("runtime", json!("wasm")),
            ("entry", json!("echo.wasm")),
        ],
    );
    with(base, set)
}

fn in_process(set: &[(&str, Value)]) -> Value {
    let base = with(
        fixture(),
        &[
            ("name", json!("auditlog")),
            ("runtime", json!("in-process")),
            ("entry", json!("index.mjs")),
            ("server", Value::Null),
            ("tools", Value::Null),
            ("network", Value::Null),
            ("maxProtection", Value::Null),
            ("settings", Value::Null),
            ("secrets", Value::Null),
        ],
    );
    with(base, set)
}

fn vectors() -> Vec<Value> {
    let server = fixture()["server"].clone();
    vec![
        // accepted: wasm keeps the package fields (network, maxProtection, settings, secrets)
        wasm(&[]),
        wasm(&[("entry", json!("dist/component/echo.wasm"))]),
        wasm(&[
            ("network", Value::Null),
            ("maxProtection", Value::Null),
            ("settings", Value::Null),
            ("secrets", Value::Null),
        ]),
        fixture(),
        with(fixture(), &[("runtime", json!("package"))]),
        in_process(&[]),
        // wasm: server refused, entry required and .wasm, tools required
        wasm(&[("server", server)]),
        wasm(&[("entry", Value::Null)]),
        wasm(&[("entry", json!("dist/plugin.mjs"))]),
        wasm(&[("entry", json!("plugin.js"))]),
        wasm(&[("tools", Value::Null)]),
        wasm(&[("entry", Value::Null), ("tools", Value::Null)]),
        wasm(&[
            ("server", json!({ "command": "wasmtime" })),
            ("entry", json!("x.mjs")),
            ("tools", Value::Null),
        ]),
        // entry field rules, shared by every runtime
        wasm(&[("entry", json!("../echo.wasm"))]),
        wasm(&[("entry", json!("a/../../echo.wasm"))]),
        wasm(&[("entry", json!("./echo.wasm"))]),
        wasm(&[("entry", json!("/abs/echo.wasm"))]),
        wasm(&[("entry", json!("echo.WASM"))]),
        wasm(&[("entry", json!("echo.wat"))]),
        wasm(&[("entry", json!(format!("{}.wasm", "a".repeat(295))))]),
        wasm(&[("entry", json!(format!("{}.wasm", "a".repeat(296))))]),
        wasm(&[
            ("entry", json!(format!("{}.wasm", "a".repeat(296)))),
            ("server", json!({ "command": "wasmtime" })),
        ]),
        wasm(&[("entry", json!(""))]),
        // a type failure of entry or runtime skips the cross-field checks
        explicit_null(wasm(&[("tools", Value::Null)]), "entry"),
        wasm(&[("entry", json!(5)), ("server", json!({ "command": "x" }))]),
        wasm(&[("entry", json!(["echo.wasm"]))]),
        explicit_null(wasm(&[]), "runtime"),
        // the other runtimes and .wasm
        in_process(&[("entry", json!("plugin.wasm"))]),
        with(fixture(), &[("entry", json!("echo.wasm"))]),
        with(fixture(), &[("runtime", json!("deno"))]),
    ]
}

#[test]
fn rust_and_node_accept_and_refuse_the_same_runtime_manifests() {
    let vectors = vectors();
    assert_node_parity(&vectors);
    // The original set exercises both outcomes.
    assert!(vectors.iter().any(|m| runtime_problems(m).is_empty()));
    assert!(vectors.iter().any(|m| !runtime_problems(m).is_empty()));
}

#[test]
fn path_boundaries_match_node_for_every_runtime() {
    let entries = [
        ".wasm".to_owned(),
        "dir/.wasm".to_owned(),
        "echo.wasm\n".to_owned(),
        "echo.wasm\r".to_owned(),
        "echo.wasm\r\n".to_owned(),
        "echo.wasm\u{2028}".to_owned(),
        "echo.wasm\u{2029}".to_owned(),
        "echo.wasm\0".to_owned(),
        "dir//echo.wasm".to_owned(),
        "_echo.wasm".to_owned(),
        "0.wasm".to_owned(),
        "echo..wasm".to_owned(),
        "dir/./echo.wasm".to_owned(),
        format!("{}echo.wasm", "d/".repeat(10)),
        format!("{}echo.wasm", "d/".repeat(11)),
        // Pinned zod counts code points, even across the UTF-16 300-unit limit.
        format!("{}a.wasm", "😀".repeat(147)),
        format!("{}aa.wasm", "😀".repeat(147)),
        format!("{}.wasm", "😀".repeat(295)),
        format!("{}.wasm", "😀".repeat(296)),
    ];
    let mut cases = Vec::new();
    for base in [fixture(), in_process(&[]), wasm(&[])] {
        for entry in &entries {
            cases.push(with(base.clone(), &[("entry", json!(entry))]));
        }
    }
    assert_node_parity(&cases);
}

#[test]
fn multiple_invalid_runtime_fields_keep_all_node_errors_in_order() {
    let mut cases = Vec::new();
    for runtime in [
        Value::Null,
        json!(false),
        json!(5),
        json!({}),
        json!([]),
        json!("deno"),
    ] {
        for entry in [
            Value::Null,
            json!(false),
            json!("../echo.wasm"),
            json!(format!("{}.wasm", "a".repeat(296))),
        ] {
            let mut m = wasm(&[("tools", Value::Null)]);
            m["runtime"] = runtime.clone();
            m["entry"] = entry;
            cases.push(m);
        }
    }
    assert_node_parity(&cases);
}

fn assert_node_parity(vectors: &[Value]) {
    let out = Command::new(root().join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/plugin-runtime-peer.ts"),
        ))
        .arg(serde_json::to_string(vectors).unwrap())
        .env("TSX_TSCONFIG_PATH", root().join("tsconfig.json"))
        .output()
        .expect("the repository's node_modules (tsx) is required");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node: Vec<Vec<String>> =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(node.len(), vectors.len());
    let mut diffs = Vec::new();
    for (i, (m, node)) in vectors.iter().zip(&node).enumerate() {
        let rust = runtime_problems(m);
        if &rust != node {
            diffs.push(format!(
                "vector {i} runtime={} entry={}:\n  node: {node:?}\n  rust: {rust:?}",
                m["runtime"], m["entry"]
            ));
        }
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    eprintln!(
        "{} manifest vectors: zero Node/Rust differences",
        vectors.len()
    );
}
