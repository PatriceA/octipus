//! `octipus plugin verify|verify-index|sign|sign-keys|keygen` exit codes and `--json`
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

/// A keys file as a host reads it, expiring in `expires_days`, made a day before that or now.
fn keys_json(signing_keys: &Value, expires_days: i64) -> String {
    use octipus_plugins::marketplace::iso;
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let now = i64::try_from(d.as_millis()).unwrap();
    let expires = now + expires_days * 86_400_000;
    serde_json::json!({
        "schema": 1, "version": 1, "generatedAt": iso(now.min(expires) - 86_400_000),
        "expires": iso(expires),
        "signingKeys": signing_keys, "revokedKeys": [],
    })
    .to_string()
}

#[test]
fn sign_keys_checks_the_file_then_signs_with_the_keys_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let mut ids = Vec::new();
    for name in ["root", "backup", "signer"] {
        let out = run(&["keygen", p(&t.join(name)), "--json"], None);
        assert_eq!(out.status.code(), Some(0));
        ids.push(json(&out)["keyId"].as_str().unwrap().to_owned());
    }
    let entry = |i: usize, name: &str| serde_json::json!([{ "keyId": ids[i], "publicKey": std::fs::read_to_string(t.join(format!("{name}.pub"))).unwrap() }]);
    let file = t.join("keys.json");
    let sig = t.join("keys.json.sig");
    let root_key = t.join("root.key");
    let backup_pub = t.join("backup.pub");
    let refused = |content: String, extra: &[&str]| {
        std::fs::write(&file, content).unwrap();
        let mut args = vec!["sign-keys", p(&file), "--key", p(&root_key)];
        args.extend_from_slice(extra);
        let out = run(&args, None);
        assert_eq!(out.status.code(), Some(1));
        assert!(!sig.exists());
        String::from_utf8(out.stderr).unwrap()
    };
    let mut extra: Value = serde_json::from_str(&keys_json(&entry(2, "signer"), 30)).unwrap();
    extra["extra"] = Value::Bool(true);
    assert!(refused(extra.to_string(), &[]).contains("schema"));
    assert!(refused(keys_json(&entry(0, "root"), 30), &[]).contains("root key"));
    let backup = refused(
        keys_json(&entry(1, "backup"), 30),
        &["--root-pub", p(&backup_pub)],
    );
    assert!(backup.contains("root key"));
    assert!(refused(keys_json(&entry(2, "signer"), -1), &[]).contains("expired"));

    std::fs::write(&file, keys_json(&entry(2, "signer"), 30)).unwrap();
    let args = [
        "sign-keys",
        p(&file),
        "--key",
        p(&root_key),
        "--root-pub",
        p(&backup_pub),
        "--json",
    ];
    let ok = run(&args, None);
    assert_eq!(ok.status.code(), Some(0));
    let body = json(&ok);
    assert_eq!(body["sigFile"], Value::from(p(&sig)));
    assert_eq!(body["keyId"], Value::from(ids[0].as_str()));
    assert!(body["sha256"].as_str().unwrap().starts_with("sha256:"));
    let roots = [octipus_plugins::trust::TrustedPublisher {
        name: "root".into(),
        public_key: std::fs::read_to_string(t.join("root.pub")).unwrap(),
        not_after: None,
        revoked: false,
    }];
    let check = octipus_plugins::marketplace::keys::verify_marketplace_keys(
        &std::fs::read(&file).unwrap(),
        Some(&std::fs::read_to_string(&sig).unwrap()),
        &roots,
        &[],
    );
    assert!(matches!(
        check,
        octipus_plugins::trust::SignatureCheck::Valid { .. }
    ));
    // Never an index signature.
    let idx = run(
        &["verify-index", p(&file), "--pub", p(&t.join("root.pub"))],
        None,
    );
    assert_eq!(idx.status.code(), Some(1));
    // No --key: a usage error.
    assert_eq!(run(&["sign-keys", p(&file)], None).status.code(), Some(2));
}
