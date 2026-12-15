//! `octipus plugin verify|verify-index|sign|keygen` exit codes and `--json`
//! shapes, as the store reads them (Node `scripts/plugin.ts`): 0 valid, 1 a
//! problem (with `{"valid":false,…,"error"}`), 2 a usage error.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/octipus-plugins/tests/fixtures/signing")
}

fn run(args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_octipus"))
        .arg("plugin")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        input.write_all(text.as_bytes()).unwrap();
    }
    drop(input);
    child.wait_with_output().unwrap()
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn verify_sign_and_keygen_exit_codes() {
    let f = fixtures();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let pkg = t.join("pkg");
    let copied = Command::new("cp")
        .args(["-r", p(&f.join("pkg")), p(&pkg)])
        .status()
        .unwrap();
    assert!(copied.success());
    let plain_pub = f.join("plain.pub");

    let ok = run(&["verify", p(&pkg), "--pub", p(&plain_pub), "--json"], None);
    assert_eq!(ok.status.code(), Some(0));
    assert_eq!(json(&ok)["valid"], Value::Bool(true));

    let idx = run(
        &[
            "verify-index",
            p(&f.join("index.json")),
            "--pub",
            p(&plain_pub),
            "--pub",
            p(&f.join("enc.pub")),
            "--json",
        ],
        None,
    );
    assert_eq!(idx.status.code(), Some(0));
    assert_eq!(json(&idx)["pub"], Value::from(p(&f.join("enc.pub"))));

    // A Rust key, encrypted, signs; the signature verifies; a tampered file fails with 1.
    let made = run(
        &[
            "keygen",
            p(&t.join("k")),
            "--passphrase-file",
            "-",
            "--json",
        ],
        Some("pw\n"),
    );
    assert_eq!(made.status.code(), Some(0));
    assert_eq!(json(&made)["encrypted"], Value::Bool(true));
    let signed = run(
        &[
            "sign",
            p(&pkg),
            "--key",
            p(&t.join("k.key")),
            "--passphrase-file",
            "-",
            "--json",
        ],
        Some("pw\n"),
    );
    assert_eq!(
        signed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let k_pub = t.join("k.pub");
    assert_eq!(
        run(&["verify", p(&pkg), "--pub", p(&k_pub)], None)
            .status
            .code(),
        Some(0)
    );
    std::fs::write(pkg.join("server.mjs"), "tampered").unwrap();
    let bad = run(&["verify", p(&pkg), "--pub", p(&k_pub), "--json"], None);
    assert_eq!(bad.status.code(), Some(1));
    let body = json(&bad);
    assert_eq!(body["valid"], Value::Bool(false));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("does not match the package content")
    );

    // Wrong passphrase, existing key file: 1. Missing --pub: 2.
    let wrong = run(
        &[
            "sign",
            p(&pkg),
            "--key",
            p(&t.join("k.key")),
            "--passphrase-file",
            "-",
        ],
        Some("nope\n"),
    );
    assert_eq!(wrong.status.code(), Some(1));
    assert_eq!(
        run(&["keygen", p(&t.join("k"))], None).status.code(),
        Some(1)
    );
    // A taken .pub leaves no new .key behind (known issue 47).
    std::fs::write(t.join("only.pub"), "x").unwrap();
    assert_eq!(
        run(&["keygen", p(&t.join("only"))], None).status.code(),
        Some(1)
    );
    assert!(!t.join("only.key").exists());
    assert_eq!(run(&["verify", p(&pkg)], None).status.code(), Some(2));
}
