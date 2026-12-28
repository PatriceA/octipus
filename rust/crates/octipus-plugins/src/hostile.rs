//! Plugin archives, manifests, signatures and the store's index.

use std::collections::HashSet;
use std::io::Write as _;

use octipus_hostile::{bytes, changed_json, check, json, text};
use serde_json::{Value, json};

use crate::marketplace::{index, keys};
use crate::{in_process, manifest, mcp, remote, signing, trust};

fn tar(name: &str, data: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000644\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut out = [&header[..], data].concat();
    out.resize(out.len().next_multiple_of(512) + 1024, 0);
    out
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(data).unwrap();
    out.finish().unwrap()
}

#[test]
fn archives() {
    let whole = tar("package/octipus-plugin.json", b"{}");
    let unpack = |packed: &[u8]| {
        let folder = tempfile::tempdir().unwrap();
        let into = folder.path().join("in");
        std::fs::create_dir(&into).unwrap();
        let _ = remote::extract_tar_gz(packed, &into);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    };
    check(bytes(vec![gz(&whole)]), |b| unpack(&b));
    check(bytes(vec![whole]), |b| unpack(&gz(&b)));
    let paths = ["../", "/", "a", "\\", "..", ".", "C:", "a/../../b"];
    check(text(&paths, &["package/a"]), |name| {
        let name: String = name.chars().filter(|c| *c != '\0').take(20).collect();
        unpack(&gz(&tar(&name, b"x")));
    });
}

fn known() -> &'static [&'static str] {
    &[
        "name",
        "version",
        "runtime",
        "entry",
        "contributes",
        "permissions",
        "tools",
        "wasm",
        "settings",
        "type",
        "schema",
        "packages",
    ]
}

#[test]
fn manifests() {
    let sample = include_str!("../../../plugins/reader/octipus-plugin.json");
    let sample: Value = serde_json::from_str(sample).unwrap();
    assert!(manifest::parse_manifest(&sample).is_ok());
    check(changed_json(vec![sample]), |v| {
        let _ = manifest::parse_manifest(&v);
    });
    check(json(known()), |v| {
        let _ = manifest::parse_manifest(&v);
    });
    check(
        text(
            &["*", "/", "-", ",", "5", "60", "99999999999"],
            &["*/5 1-3 1,2 * MON"],
        ),
        |t| {
            let _ = manifest::parse_cron(&t);
        },
    );
}

#[test]
fn signatures_and_keys() {
    let hash = "a".repeat(64);
    let file = signing::SignatureFile {
        key_id: format!("ed25519:{hash}"),
        signature: format!("{}==", "A".repeat(86)),
    };
    let sample = signing::serialize_signature(&file);
    assert!(signing::parse_signature_file(&sample, "s").is_ok());
    check(text(&["\"", "{", "}", "ed25519:", "=="], &[&sample]), |t| {
        let _ = signing::parse_signature_file(&t, "s");
        let _ = signing::parse_public_key(&t);
        let _ = signing::read_private_key(&t, None);
        let _ = signing::verify_content_hash(&t, &file, &[1; 32]);
        let _ = trust::parse_not_after(&t);
        let _ = keys::parse_keys_file(t.as_bytes(), &HashSet::new());
    });
    let pem = "-----BEGIN ENCRYPTED PRIVATE KEY-----\nMIGjMF8GCSqGSIb3DQEFDTBSMDEGCSqGSIb3DQEFDDAk\n-----END ENCRYPTED PRIVATE KEY-----\n";
    check(
        text(
            &[
                "-----BEGIN PUBLIC KEY-----",
                "-----END PUBLIC KEY-----",
                "MCowBQYDK2VwAyEA",
            ],
            &[pem],
        ),
        |t| {
            let _ = signing::parse_public_key(&t);
            let _ = signing::read_private_key(&t, Some("p"));
        },
    );
    let file = json!({"schema": 1, "sequence": 1, "expires": "2027-01-01T00:00:00Z", "keys": [
        {"keyId": format!("ed25519:{hash}"), "publicKey": "x", "notBefore": "2026-01-01T00:00:00Z"}], "revoked": []});
    check(changed_json(vec![file]), |v| {
        let _ = keys::parse_keys_file(v.to_string().as_bytes(), &HashSet::new());
    });
}

#[test]
fn store_index() {
    let entry = json!({"name": "a", "version": "1.0.0", "description": "x", "tarball": "https://x.example/a.tgz",
        "contentHash": "a".repeat(64), "permissions": {"network": ["x.example"]}});
    let samples = vec![
        json!({"schema": 1, "packages": [entry]}),
        json!({"schema": 2, "sequence": 3, "issued": "2026-01-01T00:00:00Z", "expires": "2027-01-01T00:00:00Z",
            "packages": [entry], "revoked": {"packages": [], "hashes": []}}),
    ];
    check(changed_json(samples), |v| {
        let _ =
            index::parse_index_document(&v, ("store", "https://x.example/index.json"), true, true);
        let _ = index::parse_index_document(
            &v,
            ("store", "https://x.example/index.json"),
            false,
            false,
        );
    });
    check(json(known()), |v| {
        let _ = index::parse_registry_index(&v, "store");
    });
}

#[test]
fn a_plugins_program_and_answers() {
    let host = in_process::HookRuntime::new().unwrap();
    check(bytes(vec![b"\0asm\x0d\0\x01\0\0\x05a.wit".to_vec()]), |b| {
        let _ = host.load(&b);
        let _ = mcp::parse_answers(&b);
    });
}
