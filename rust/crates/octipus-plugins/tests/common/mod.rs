//! Builds a plugin crate of this workspace for wasm32-wasip2 and loads it.
#![allow(dead_code)]
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use std::path::{Path, PathBuf};

use octipus_plugins::build::{build, default_target_dir};
use octipus_plugins::wasm::{WasmPlugin, WasmRuntime};

/// `rust/` (the workspace root).
pub fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Build `crate_dir` (relative to `rust/`), binary `bin`; its directory and `.wasm`.
pub fn built(crate_dir: &str, bin: &str) -> (PathBuf, PathBuf) {
    let dir = workspace().join(crate_dir);
    let wasm = build(&dir, bin, &default_target_dir()).unwrap_or_else(|e| panic!("{e}"));
    (dir, wasm)
}

pub fn load(crate_dir: &str, bin: &str) -> WasmPlugin {
    let (dir, wasm) = built(crate_dir, bin);
    WasmRuntime::new()
        .unwrap()
        .load_bytes(&dir, &std::fs::read(wasm).unwrap())
        .unwrap()
}

/// The text of a tool result and whether it is an error.
pub fn text(result: &serde_json::Value) -> (bool, String) {
    (
        result.get("isError") == Some(&serde_json::Value::Bool(true)),
        result
            .pointer("/content/0/text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned(),
    )
}
