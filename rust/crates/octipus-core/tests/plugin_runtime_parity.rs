//! Node/Rust parity of the runtime part of the plugin manifest: every
//! manifest below is accepted or refused by `runtime_problems` exactly as
//! Node's `parseManifest` (upstream #626) does, with the same messages
//! (tests/plugin-runtime-peer.ts). The manifests vary only the runtime
//! fields of Node's echo-plugin fixture, so every Node problem is a runtime
//! problem. Needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;

use octipus_core::plugin_runtime::runtime_problems;
use serde_json::{Value, json};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap()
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
    let out = Command::new(root().join("node_modules/.bin/tsx"))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/plugin-runtime-peer.ts"))
        .arg(Value::Array(vectors.clone()).to_string())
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
    // The set exercises both outcomes.
    assert!(node.iter().any(Vec::is_empty) && node.iter().any(|p| !p.is_empty()));
}
