//! Golden tests of `signing` against fixtures made by the Node CLI
//! (`tests/fixtures/signing/README.md`): same content hash, same permissions
//! JSON, Node signatures verify, Rust signatures are byte-identical to Node's
//! (Ed25519 is deterministic), Node reads a Rust-encrypted key, tampering fails.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use octipus_plugins::signing::{self, SignatureFile};
use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/signing")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixtures().join(name)).unwrap()
}

fn public(name: &str) -> [u8; 32] {
    signing::parse_public_key(&read(name)).unwrap()
}

fn passphrase() -> String {
    read("passphrase.txt").trim_end().to_owned()
}

fn sig_of(name: &str) -> SignatureFile {
    signing::parse_signature_file(&read(name), name).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for item in std::fs::read_dir(from).unwrap() {
        let item = item.unwrap();
        let dst = to.join(item.file_name());
        if item.file_type().unwrap().is_dir() {
            copy_tree(&item.path(), &dst);
        } else {
            std::fs::copy(item.path(), dst).unwrap();
        }
    }
}

#[test]
fn hash_and_permissions_match_node() {
    let pkg = fixtures().join("pkg");
    let (name, version, hash) = signing::source_hash(&pkg).unwrap();
    let got = serde_json::json!({ "name": name, "version": version, "contentHash": hash });
    assert_eq!(format!("{got}\n"), read("expected-hash.json"));
    let manifest = signing::read_source_manifest(&pkg).unwrap();
    let perms = signing::package_permissions(&manifest, &pkg);
    // Byte for byte: key order and list order are part of the shape.
    assert_eq!(format!("{perms}\n"), read("expected-permissions.json"));
}

#[test]
fn node_signatures_verify() {
    let pkg = fixtures().join("pkg");
    let (_, _, hash) = signing::source_hash(&pkg).unwrap();
    let sig = signing::read_signature_file(&pkg).unwrap().unwrap();
    assert_eq!(sig.key_id, signing::key_id(&public("plain.pub")));
    assert!(signing::verify_content_hash(
        &hash,
        &sig,
        &public("plain.pub")
    ));
    assert!(!signing::verify_content_hash(
        &hash,
        &sig,
        &public("enc.pub")
    ));
    let index = std::fs::read(fixtures().join("index.json")).unwrap();
    assert!(signing::verify_registry_index(
        &index,
        &sig_of("index.json.sig"),
        &public("enc.pub")
    ));
    // A package signature never passes for an index one.
    assert!(!signing::verify_registry_index(
        &index,
        &sig,
        &public("plain.pub")
    ));
}

#[test]
fn rust_signatures_are_byte_identical_to_node() {
    let plain = signing::read_private_key(&read("plain.key"), None).unwrap();
    let pkg = fixtures().join("pkg");
    let (_, _, hash) = signing::source_hash(&pkg).unwrap();
    assert_eq!(
        signing::serialize_signature(&signing::sign_content_hash(&hash, &plain)),
        read("pkg/octipus-plugin.sig")
    );
    let enc = signing::read_private_key(&read("enc.key"), Some(&passphrase())).unwrap();
    assert_eq!(enc.key_id(), signing::key_id(&public("enc.pub")));
    let index = std::fs::read(fixtures().join("index.json")).unwrap();
    assert_eq!(
        signing::serialize_signature(&signing::sign_registry_index(&index, &enc)),
        read("index.json.sig")
    );
}

#[test]
fn node_reads_a_rust_encrypted_key() {
    // rust-key-index.json.sig was made by Node with rust-enc.key (README).
    let key = signing::read_private_key(&read("rust-enc.key"), Some(&passphrase())).unwrap();
    assert_eq!(key.key_id(), signing::key_id(&public("rust-enc.pub")));
    let index = std::fs::read(fixtures().join("rust-key-index.json")).unwrap();
    let sig = sig_of("rust-key-index.json.sig");
    assert!(signing::verify_registry_index(
        &index,
        &sig,
        &public("rust-enc.pub")
    ));
}

#[test]
fn wrong_or_missing_passphrase_is_refused() {
    assert!(signing::read_private_key(&read("enc.key"), Some("wrong")).is_err());
    assert!(signing::read_private_key(&read("enc.key"), None).is_err());
}

#[test]
fn tampering_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    copy_tree(&fixtures().join("pkg"), &pkg);
    let sig = signing::read_signature_file(&pkg).unwrap().unwrap();
    // The listing file is not content: editing it keeps the signature valid.
    std::fs::write(pkg.join("marketplace.json"), "{}").unwrap();
    let (_, _, hash) = signing::source_hash(&pkg).unwrap();
    assert!(signing::verify_content_hash(
        &hash,
        &sig,
        &public("plain.pub")
    ));
    std::fs::write(pkg.join("prompt.md"), "changed\n").unwrap();
    let (_, _, hash) = signing::source_hash(&pkg).unwrap();
    assert!(!signing::verify_content_hash(
        &hash,
        &sig,
        &public("plain.pub")
    ));
    let mut index = std::fs::read(fixtures().join("index.json")).unwrap();
    index.push(b' ');
    assert!(!signing::verify_registry_index(
        &index,
        &sig_of("index.json.sig"),
        &public("enc.pub")
    ));
    // A non-canonical signature file is refused outright.
    let loose = read("index.json.sig").replace("\n  ", "\n    ");
    assert!(signing::parse_signature_file(&loose, "x").is_err());
}

#[test]
fn sign_package_writes_the_node_signature_file() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    copy_tree(&fixtures().join("pkg"), &pkg);
    std::fs::remove_file(pkg.join("octipus-plugin.sig")).unwrap();
    let key = signing::read_private_key(&read("plain.key"), None).unwrap();
    let (hash, _, file) = signing::sign_package(&pkg, &key).unwrap();
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        read("pkg/octipus-plugin.sig")
    );
    let expected: Value = serde_json::from_str(&read("expected-hash.json")).unwrap();
    assert_eq!(expected["contentHash"], Value::from(hash));
    // No temporary file left beside the package.
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert_eq!(left.len(), 1);
}

#[test]
fn keys_file_signature_is_byte_identical_to_node() {
    use octipus_plugins::marketplace::keys::{sign_marketplace_keys, verify_marketplace_keys};
    use octipus_plugins::trust::{SignatureCheck, TrustedPublisher};
    // keys.json.sig: Node `sign-keys keys.json --key enc.key --passphrase-file -`.
    let enc = signing::read_private_key(&read("enc.key"), Some(&passphrase())).unwrap();
    let bytes = std::fs::read(fixtures().join("keys.json")).unwrap();
    let node = read("keys.json.sig");
    assert_eq!(
        signing::serialize_signature(&sign_marketplace_keys(&bytes, &enc)),
        node
    );
    let root = [TrustedPublisher {
        name: "root".into(),
        public_key: read("enc.pub"),
        not_after: None,
        revoked: false,
    }];
    assert!(matches!(
        verify_marketplace_keys(&bytes, Some(&node), &root, &[]),
        SignatureCheck::Valid { .. }
    ));
    // Its own prefix: never an index signature.
    assert!(!signing::verify_registry_index(
        &bytes,
        &sig_of("keys.json.sig"),
        &public("enc.pub")
    ));
}
