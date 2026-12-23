//! The store's rebuild of a submitted wasm package (plan 5a, item 143df253):
//! `check_build` rebuilds the entry from the source in the OS sandbox and
//! compares it with the shipped one. A tampered component is caught, and
//! the submission's build script can reach neither the network nor the
//! host's files.
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use std::path::Path;

use octipus_plugins::authoring::{check_build, new_plugin, write_entry};
use octipus_plugins::build::sdk_dir;

/// A new plugin from the template, its entry built and written as an author does.
fn authored(root: &Path) -> std::path::PathBuf {
    let dir = root.join("author dir/hello-wasm");
    new_plugin("hello-wasm", &dir, &sdk_dir()).unwrap();
    write_entry(&dir, &root.join("author-target")).unwrap();
    dir
}

#[test]
fn a_rebuild_matches_the_shipped_entry_and_catches_a_tampered_one() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    let check = check_build(&dir, &root.path().join("store-target"), None).unwrap();
    assert!(check.identical(), "{check:?}");
    assert_eq!(check.entry, "hello-wasm.wasm");

    let entry = dir.join("hello-wasm.wasm");
    let mut bytes = std::fs::read(&entry).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&entry, &bytes).unwrap();
    let check = check_build(&dir, &root.path().join("store-target"), None).unwrap();
    assert!(!check.identical());
    assert_ne!(check.shipped, check.built);
}

/// The SDK with its workspace manifest, copied to `root/rust`: an Octipus
/// checkout elsewhere.
fn sdk_checkout(root: &Path) -> std::path::PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for item in std::fs::read_dir(from).unwrap() {
            let item = item.unwrap();
            let dst = to.join(item.file_name());
            if item.file_type().unwrap().is_dir() {
                copy(&item.path(), &dst);
            } else {
                std::fs::copy(item.path(), dst).unwrap();
            }
        }
    }
    let sdk = root.join("rust/crates/octipus-plugin-sdk");
    copy(&sdk_dir(), &sdk);
    let mut workspace: toml::Table = std::fs::read_to_string(sdk_dir().join("../../Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    workspace["workspace"]["members"] = vec!["crates/octipus-plugin-sdk"].into();
    std::fs::write(root.join("rust/Cargo.toml"), workspace.to_string()).unwrap();
    sdk
}

#[test]
fn a_rebuild_does_not_depend_on_where_the_sdk_is() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    let checks: Vec<_> = std::thread::scope(|s| {
        let runs: Vec<_> = ["a", "ci/work/store", "home/someone/octipus"]
            .map(|place| {
                let (dir, at) = (&dir, root.path().join(place));
                s.spawn(move || {
                    let sdk = sdk_checkout(&at);
                    check_build(dir, &at.join("target"), Some(&sdk)).unwrap()
                })
            })
            .into_iter()
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    for check in &checks {
        assert!(check.identical(), "{checks:?}");
    }
}

#[test]
fn a_package_cannot_bring_its_own_sdk() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    std::fs::create_dir(dir.join(".octipus-plugin-sdk")).unwrap();
    let err = check_build(&dir, &root.path().join("store-target"), None).unwrap_err();
    assert!(err.to_string().contains("is reserved"), "{err}");
}

#[test]
fn a_build_script_cannot_reach_the_network_or_host_files() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("author/hello-wasm");
    new_plugin("hello-wasm", &dir, &sdk_dir()).unwrap();
    // On the host, but not mounted in the sandbox (a write lands in the
    // sandbox's scratch, if anywhere).
    let outside = root.path().join("escaped");
    // Probes only in the store's build (offline), not in the author's.
    std::fs::write(
        dir.join("build.rs"),
        format!(
            r#"fn main() {{
    if std::env::var("CARGO_NET_OFFLINE").as_deref() != Ok("true") {{ return; }}
    let net = std::net::TcpStream::connect_timeout(&"1.1.1.1:443".parse().unwrap(), std::time::Duration::from_secs(3)).is_ok();
    let _ = std::fs::write({outside:?}, "x");
    if net {{ panic!("escaped: the network is reachable"); }}
}}
"#
        ),
    )
    .unwrap();
    write_entry(&dir, &root.path().join("author-target")).unwrap();
    let check = check_build(&dir, &root.path().join("store-target"), None).unwrap();
    assert!(check.identical(), "{check:?}");
    assert!(!outside.exists());
}

#[test]
fn a_package_without_its_lockfile_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    std::fs::remove_file(dir.join("Cargo.lock")).unwrap();
    let err = check_build(&dir, &root.path().join("store-target"), None).unwrap_err();
    assert!(err.to_string().contains("Cargo.lock is missing"), "{err}");
}

#[test]
fn preflight_refuses_invalid_runtime_and_entry_without_starting_a_build() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("must not be created");
    for (manifest, expected) in [
        (
            serde_json::json!({"runtime":"package","entry":"main.js"}),
            "nothing to rebuild",
        ),
        (
            serde_json::json!({"entry":"hello.wasm"}),
            "nothing to rebuild",
        ),
        (serde_json::json!({"runtime":"wasm"}), "ending in .wasm"),
        (
            serde_json::json!({"runtime":"wasm","entry":7}),
            "ending in .wasm",
        ),
        (
            serde_json::json!({"runtime":"wasm","entry":""}),
            "ending in .wasm",
        ),
        (
            serde_json::json!({"runtime":"wasm","entry":"hello.WASM"}),
            "ending in .wasm",
        ),
        (
            serde_json::json!({"runtime":"wasm","entry":"hello.wasm.txt"}),
            "ending in .wasm",
        ),
    ] {
        std::fs::write(
            root.path().join("octipus-plugin.json"),
            manifest.to_string(),
        )
        .unwrap();
        let err = check_build(root.path(), &target, None).unwrap_err();
        assert!(err.to_string().contains(expected), "{manifest}: {err}");
        assert!(!target.exists());
    }
}

#[test]
fn every_required_input_is_checked_before_a_build() {
    for missing in ["Cargo.toml", "Cargo.lock", "hello.wasm"] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("octipus-plugin.json"),
            r#"{"runtime":"wasm","entry":"hello.wasm"}"#,
        )
        .unwrap();
        for file in ["Cargo.toml", "Cargo.lock", "hello.wasm"] {
            if file != missing {
                std::fs::write(root.path().join(file), "placeholder").unwrap();
            }
        }
        let target = root.path().join("target");
        let err = check_build(root.path(), &target, None).unwrap_err();
        assert!(
            err.to_string().contains(&format!("{missing} is missing")),
            "{err}"
        );
        assert!(!target.exists());
    }
}

#[test]
fn rebuilding_nested_entry_keeps_source_lockfile_and_component_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    let manifest = dir.join("octipus-plugin.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    value["entry"] = "dist/hello-wasm.wasm".into();
    std::fs::create_dir(dir.join("dist")).unwrap();
    std::fs::rename(
        dir.join("hello-wasm.wasm"),
        dir.join("dist/hello-wasm.wasm"),
    )
    .unwrap();
    std::fs::write(&manifest, value.to_string()).unwrap();
    let before = octipus_plugins::pack::entries(&dir).unwrap();
    let check = check_build(&dir, &root.path().join("store target"), Some(&sdk_dir())).unwrap();
    assert!(check.identical(), "{check:?}");
    assert_eq!(check.entry, "dist/hello-wasm.wasm");
    assert_eq!(octipus_plugins::pack::entries(&dir).unwrap(), before);
}

#[test]
fn source_change_is_detected_without_replacing_the_submitted_component() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    let entry = dir.join("hello-wasm.wasm");
    let shipped = std::fs::read(&entry).unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        "fn main() { println!(\"changed source\"); }\n",
    )
    .unwrap();
    let start = std::time::Instant::now();
    let check = check_build(&dir, &root.path().join("store-target"), None).unwrap();
    eprintln!(
        "store rebuild benchmark: {:?}, submitted bytes={}",
        start.elapsed(),
        shipped.len()
    );
    assert!(!check.identical(), "stale source must fail byte comparison");
    assert_eq!(std::fs::read(entry).unwrap(), shipped);
    assert_eq!(check.shipped.len(), "sha256:".len() + 64);
    assert_eq!(check.built.len(), "sha256:".len() + 64);
}

#[test]
fn a_failed_build_preserves_the_submitted_files() {
    let root = tempfile::tempdir().unwrap();
    let dir = authored(root.path());
    std::fs::write(dir.join("src/main.rs"), "this is invalid Rust\n").unwrap();
    let before = octipus_plugins::pack::entries(&dir).unwrap();
    let err = check_build(&dir, &root.path().join("store-target"), None).unwrap_err();
    assert!(
        err.to_string()
            .contains("cargo build --target wasm32-wasip2 failed"),
        "{err}"
    );
    assert_eq!(octipus_plugins::pack::entries(&dir).unwrap(), before);
}
