//! Boundary checks independent of the golden fixtures. All keys are local test data.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hmac::{Hmac, Mac};
use octipus_security::artifact_token::{self, ArtifactClaims, ArtifactTokenKey};
use octipus_security::crypto::{self, Key};
use octipus_security::{password, tokens};
use serde_json::{Value, json};
use sha2::Sha256;

const SECRET: &str = "security-boundary-test-key-only";
const NOW: i64 = 1_767_225_600;

fn signed(header: &str, body: &str) -> String {
    let data = format!(
        "{}.{}",
        crypto::base64url(header.as_bytes()),
        crypto::base64url(body.as_bytes())
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).expect("test key");
    mac.update(data.as_bytes());
    format!("{data}.{}", crypto::base64url(&mac.finalize().into_bytes()))
}

fn payload() -> Value {
    json!({"aid":"a", "aud":"artifact:a", "scope":"view", "iat":NOW, "exp":NOW})
}

fn verifies(value: &Value, now: i64) -> bool {
    let key = ArtifactTokenKey::resolve(Some(SECRET), None).expect("key");
    artifact_token::verify(
        &signed(r#"{"alg":"HS256","typ":"AT"}"#, &value.to_string()),
        &key,
        "a",
        now,
    )
    .is_some()
}

#[test]
fn signed_claims_reject_missing_wrong_types_and_wrong_authority() {
    assert!(verifies(&payload(), NOW));
    for field in ["aid", "aud", "scope", "iat", "exp"] {
        let mut missing = payload();
        missing.as_object_mut().expect("object").remove(field);
        assert!(!verifies(&missing, NOW), "missing {field}");
        for invalid in [Value::Null, json!(true), json!([]), json!({})] {
            let mut value = payload();
            value[field] = invalid;
            assert!(!verifies(&value, NOW), "invalid {field}");
        }
    }
    for (field, invalid) in [
        ("aid", json!("b")),
        ("aud", json!("artifact:b")),
        ("scope", json!("edit")),
        ("iat", json!("1")),
        ("exp", json!("4102444800")),
    ] {
        let mut value = payload();
        value[field] = invalid;
        assert!(!verifies(&value, NOW), "wrong {field}");
    }
    assert!(!verifies(&payload(), NOW + 1));
    assert!(verifies(&payload(), NOW - 1));
    let mut fractional = payload();
    fractional["exp"] = json!(1_767_225_600.5);
    assert!(verifies(&fractional, NOW));
    assert!(!verifies(&fractional, NOW + 1));
}

#[test]
fn token_parser_preserves_nodes_unchecked_fields_and_header_semantics() {
    let key = ArtifactTokenKey::resolve(Some(SECRET), None).expect("key");
    let mut value = payload();
    value["iat"] = json!(NOW + 1000); // Node imposes no not-before constraint.
    value["wid"] = json!({"unknown":true});
    value["extension"] = json!([1, "two"]);
    // Node authenticates header bytes but does not parse alg/typ. Even an
    // alg=none header STILL requires a valid HS256 MAC. Preserve that contract.
    for header in [r#"{"alg":"none"}"#, "not JSON", ""] {
        let token = signed(header, &value.to_string());
        assert_eq!(
            artifact_token::verify(&token, &key, "a", NOW),
            value.as_object().cloned()
        );
        let (unsigned, _) = token.rsplit_once('.').expect("signature");
        assert!(artifact_token::verify(&format!("{unsigned}."), &key, "a", NOW).is_none());
    }
    for body in ["not JSON", "[]", "1", "true", "null"] {
        assert!(artifact_token::verify(&signed("header", body), &key, "a", NOW).is_none());
    }
}

#[test]
fn settings_key_threshold_counts_utf16_and_takes_precedence() {
    let claims = ArtifactClaims {
        aid: "a".into(),
        wid: "w".into(),
        iat: NOW,
        exp: NOW,
        slid: None,
    };
    let fallback = ArtifactTokenKey::resolve(None, Some("test-jwt")).expect("fallback");
    let fallback_token = artifact_token::sign(&claims, &fallback).expect("sign");
    for short in ["", "123456789012345", "🔐🔐🔐🔐🔐🔐🔐a"] {
        let key = ArtifactTokenKey::resolve(Some(short), Some("test-jwt")).expect("fallback");
        assert_eq!(
            artifact_token::sign(&claims, &key).expect("sign"),
            fallback_token
        );
        assert!(ArtifactTokenKey::resolve(Some(short), None).is_err());
    }
    for accepted in ["1234567890123456", "🔐🔐🔐🔐🔐🔐🔐🔐"] {
        let key = ArtifactTokenKey::resolve(Some(accepted), None).expect("settings key");
        let priority =
            ArtifactTokenKey::resolve(Some(accepted), Some("ignored")).expect("priority");
        assert_eq!(
            artifact_token::sign(&claims, &key).expect("sign"),
            artifact_token::sign(&claims, &priority).expect("sign")
        );
    }
}

#[test]
fn aes_empty_unicode_and_nul_plaintext_round_trip_without_trimming() {
    let key = Key::from_bytes([42; 32]);
    for plain in ["", "\0", " \u{feff}päss🔐\0\n", "\u{0085}"] {
        let data = crypto::encrypt(plain, &key).expect("encrypt");
        assert_eq!(crypto::decrypt(&data, &key).expect("decrypt"), plain);
        assert_eq!(crypto::node_base64_decode(&data.iv).len(), 12);
        assert_eq!(crypto::node_base64_decode(&data.auth_tag).len(), 16);
        assert!(crypto::decrypt(&data, &Key::from_bytes([43; 32])).is_err());
    }
    assert!(crypto::secure_compare("", ""));
    assert!(!crypto::secure_compare("", "\0"));
    assert!(!crypto::secure_compare("é", "e\u{301}"));
}

fn small_hash(plain: &str, tag_len: usize) -> String {
    let salt = b"fixed-test-salt!";
    let mut tag = vec![0; tag_len];
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(32, 1, 1, Some(tag_len)).expect("params"),
    )
    .hash_password_into(plain.as_bytes(), salt, &mut tag)
    .expect("hash");
    format!(
        "$argon2id$v=19$m=32,t=1,p=1${}${}",
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(tag)
    )
}

#[test]
fn password_verification_uses_stored_cost_and_tag_length_without_normalising() {
    for plain in ["", "nul\0password", "päss🔐", "e\u{301}"] {
        for tag_len in [4, 16, 32, 64] {
            let hash = small_hash(plain, tag_len);
            assert!(password::verify_password(plain, &hash));
            assert!(!password::verify_password(&format!("{plain}x"), &hash));
            // These oddities are accepted by Node's parser too.
            assert!(password::verify_password(
                plain,
                &hash.replace("v=19", "v=1")
            ));
            assert!(password::verify_password(
                plain,
                &hash.replace("m=32,t=1,p=1", "p=1,unknown=7,t=1,m=32")
            ));
        }
    }
    assert!(!password::verify_password("é", &small_hash("e\u{301}", 32)));
}

#[test]
fn malformed_password_costs_and_encodings_fail_closed() {
    let hash = small_hash("pw", 32);
    for params in [
        "m=0,t=1,p=1",
        "m=32,t=0,p=1",
        "m=32,t=1,p=0",
        "m=-1,t=1,p=1",
        "m=4294967296,t=1,p=1",
        "m=32,t=1",
        "m=nope,t=1,p=1",
        "m=1,t=1,p=1",
    ] {
        assert!(
            !password::verify_password("pw", &hash.replace("m=32,t=1,p=1", params)),
            "{params}"
        );
    }
    for malformed in [
        "",
        "$argon2id",
        "$argon2id$v=19$m=32,t=1,p=1$$YWJjZA",
        "$argon2id$v=19$m=32,t=1,p=1$YWJjZGVmZ2g$!",
        "$argon2id$v=19$m=32,t=1,p=1$YWJjZGVmZ2g$YQ",
    ] {
        assert!(!password::verify_password("pw", malformed));
    }
}

#[test]
fn token_shape_and_forwarded_protocol_boundaries() {
    for (tail, valid) in [
        ("a".repeat(31), false),
        ("a".repeat(32), true),
        ("_-".repeat(16), true),
        (format!("{}=", "a".repeat(32)), false),
        (format!("{}\n", "a".repeat(32)), false),
        ("ä".repeat(32), false),
    ] {
        assert_eq!(tokens::looks_like_api_token(&format!("octi_{tail}")), valid);
    }
    for (forwarded, direct, expected) in [
        (None, true, true),
        (Some(""), true, true),
        (Some(" "), true, false),
        (Some(",https"), true, false),
        (Some("HTTP, HTTPS"), true, false),
        (Some("https,http"), false, true),
        (Some("\u{0085}https\u{0085}"), false, false),
        (Some("\u{feff}https\u{feff}"), false, true),
    ] {
        assert_eq!(tokens::request_is_https(forwarded, direct), expected);
        let cookie = tokens::session_cookie("test", expected, Some(0));
        assert_eq!(cookie.contains("; Secure"), expected);
        assert!(cookie.ends_with("; Max-Age=0"));
    }
}

/// Manual CPU benchmark; no timing threshold that could make CI flaky.
#[test]
#[ignore = "manual security CPU benchmark"]
fn benchmark_password_login_and_vault_hot_path() {
    let start = std::time::Instant::now();
    let hash = password::hash_password("benchmark-test-password").expect("hash");
    let hash_time = start.elapsed();
    let start = std::time::Instant::now();
    for _ in 0..3 {
        assert!(password::verify_password("benchmark-test-password", &hash));
    }
    let verify_time = start.elapsed();
    let key = Key::from_bytes([7; 32]);
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        let data = crypto::encrypt("benchmark payload", &key).expect("encrypt");
        assert_eq!(
            crypto::decrypt(&data, &key).expect("decrypt"),
            "benchmark payload"
        );
    }
    eprintln!(
        "profile=debug hash={hash_time:?} verify_3={verify_time:?} aes_roundtrip_1000={:?}",
        start.elapsed()
    );
}
