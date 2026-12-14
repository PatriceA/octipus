//! `octipus plugin build --check` as a store runs it (item cad426ae review):
//! a relative `--target-dir` resolves against the caller's directory, and the
//! submission's build script sees none of the caller's environment.
#![cfg(unix)]
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use std::process::Command;

const SENTINEL: &str = "OCTIPUS_TEST_LEAK_SENTINEL";

fn octipus(cwd: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
    cmd.current_dir(cwd);
    cmd
}

#[test]
fn check_with_relative_target_hides_the_caller_environment() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let ok = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    ok(octipus(r)
        .args(["plugin", "new", "hello-wasm", "--dir", "hello-wasm"])
        .output()
        .unwrap());
    // Probes only in the store's build (offline), not in the author's.
    std::fs::write(
        r.join("hello-wasm/build.rs"),
        format!(
            r#"fn main() {{
    if std::env::var("CARGO_NET_OFFLINE").as_deref() != Ok("true") {{ return; }}
    if std::env::var_os("{SENTINEL}").is_some() {{ panic!("leaked: caller environment reached the build"); }}
}}
"#
        ),
    )
    .unwrap();
    ok(octipus(r)
        .args([
            "plugin",
            "build",
            "hello-wasm",
            "--target-dir",
            "author-target",
        ])
        .output()
        .unwrap());
    let out = ok(octipus(r)
        .args(["plugin", "build", "hello-wasm", "--check"])
        .args(["--target-dir", "store-target"])
        .env(SENTINEL, "harmless")
        .output()
        .unwrap());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["identical"], true, "{json}");
    assert!(
        r.join("store-target/wasm32-wasip2/release/hello-wasm.wasm")
            .is_file()
    );
}
