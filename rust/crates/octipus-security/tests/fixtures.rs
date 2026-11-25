//! Byte compatibility with the Node backend: every case in
//! `contract/fixtures/{vault,password-encryption,password-hash,
//! jwt-artifact-token,session-cookie,api-token,totp}.json` decrypts, verifies
//! or reproduces here, and tampered, wrong-key, wrong-owner and expired
//! inputs are refused.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use octipus_security::artifact_token::{self, ArtifactClaims, ArtifactTokenKey};
use octipus_security::crypto::{self, EncryptedData};
use octipus_security::vault::{CURRENT_KEY_VERSION, VaultCiphertext, VaultKeyRow, VaultKeys};
use octipus_security::{SecurityError, password, tokens};
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../../contract/fixtures/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).expect("fixture file"))
        .expect("fixture json")
}

fn s<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .fold(v, |v, k| &v[*k])
        .as_str()
        .unwrap_or_else(|| panic!("string at {path:?}"))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Flip one bit of a base64 field.
fn flip(b64: &str) -> String {
    let mut bytes = STANDARD.decode(b64).expect("base64");
    bytes[0] ^= 1;
    STANDARD.encode(bytes)
}

struct Case {
    name: String,
    scope: String,
    user_id: String,
    workspace_id: Option<String>,
    ct: VaultCiphertext,
    plaintext: String,
    needs_reencrypt: bool,
}

impl Case {
    fn row(&self) -> VaultKeyRow<'_> {
        VaultKeyRow {
            scope: &self.scope,
            user_id: &self.user_id,
            workspace_id: self.workspace_id.as_deref(),
        }
    }
}

fn vault_cases() -> (String, Vec<Case>) {
    let f = fixture("vault");
    let master = s(&f, &["inputs", "masterKey"]).to_owned();
    let cases = f["cases"]
        .as_object()
        .expect("cases")
        .iter()
        .map(|(name, c)| {
            let row = &c["inputs"]["row"];
            let out = &c["outputs"];
            Case {
                name: name.clone(),
                scope: s(row, &["scope"]).to_owned(),
                user_id: s(row, &["userId"]).to_owned(),
                workspace_id: row["workspaceId"].as_str().map(str::to_owned),
                ct: VaultCiphertext {
                    encrypted_value: s(out, &["encryptedValue"]).to_owned(),
                    encryption_iv: s(out, &["encryptionIv"]).to_owned(),
                    encryption_auth_tag: s(out, &["encryptionAuthTag"]).to_owned(),
                    key_version: i32::try_from(out["keyVersion"].as_i64().expect("keyVersion"))
                        .expect("i32"),
                },
                plaintext: s(c, &["checks", "decryptRow", "plaintext"]).to_owned(),
                needs_reencrypt: c["checks"]["decryptRow"]["needsReencrypt"]
                    .as_bool()
                    .expect("bool"),
            }
        })
        .collect();
    (master, cases)
}

#[test]
fn every_vault_fixture_decrypts_with_node_result() {
    let (master, cases) = vault_cases();
    assert_eq!(cases.len(), 7);
    let keys = VaultKeys::new(&master).expect("keys");
    let f = fixture("vault");
    for c in &cases {
        let d = keys
            .decrypt_row(c.row(), &c.ct)
            .unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(d.plaintext, c.plaintext, "{}", c.name);
        assert_eq!(d.needs_reencrypt, c.needs_reencrypt, "{}", c.name);
        if let Some(dek) = f["cases"][&c.name]["derived"]["dekHex"].as_str() {
            assert_eq!(
                hex(keys.dek_for_row(c.row()).expect("dek").as_bytes()),
                dek,
                "{}",
                c.name
            );
        }
    }
}

#[test]
fn vault_rejects_tamper_wrong_owner_and_wrong_master() {
    let (master, cases) = vault_cases();
    let keys = VaultKeys::new(&master).expect("keys");
    let other = VaultKeys::new("another-master-key-0123456789abcdef").expect("keys");
    for c in &cases {
        for field in 0..3 {
            let mut ct = c.ct.clone();
            match field {
                0 => ct.encrypted_value = flip(&ct.encrypted_value),
                1 => ct.encryption_iv = flip(&ct.encryption_iv),
                _ => ct.encryption_auth_tag = flip(&ct.encryption_auth_tag),
            }
            assert!(
                matches!(
                    keys.decrypt_row(c.row(), &ct),
                    Err(SecurityError::VaultDecrypt)
                ),
                "{} field {field}",
                c.name
            );
        }
        assert!(
            other.decrypt_row(c.row(), &c.ct).is_err(),
            "{} under another master key",
            c.name
        );
        if c.ct.key_version == 2 {
            // Another owner (or, for a space row, another space) has another key.
            let row = if c.scope == "space" {
                VaultKeyRow {
                    workspace_id: Some("00000000-0000-4000-8000-0000000000ff"),
                    ..c.row()
                }
            } else {
                VaultKeyRow {
                    user_id: "00000000-0000-4000-8000-0000000000ff",
                    ..c.row()
                }
            };
            assert!(
                keys.decrypt_row(row, &c.ct).is_err(),
                "{} as wrong owner",
                c.name
            );
            // Same owner id in another scope is another key too.
            let scope = if c.scope == "user" {
                "workspace"
            } else {
                "user"
            };
            if c.scope != "space" {
                assert!(
                    keys.decrypt_row(VaultKeyRow { scope, ..c.row() }, &c.ct)
                        .is_err(),
                    "{} in scope {scope}",
                    c.name
                );
            }
        }
    }
}

#[test]
fn vault_writes_current_version_and_trims_like_node() {
    let (master, cases) = vault_cases();
    let keys = VaultKeys::new(&master).expect("keys");
    for c in &cases {
        let ct = keys
            .encrypt_for_row(c.row(), &format!("\u{FEFF} {}\n", c.plaintext))
            .expect("encrypt");
        assert_eq!(ct.key_version, CURRENT_KEY_VERSION);
        let d = keys.decrypt_row(c.row(), &ct).expect("decrypt");
        assert_eq!(d.plaintext, c.plaintext.trim());
        assert!(!d.needs_reencrypt);
    }
    // A v2 row whose column says v1 still decrypts, flagged for rewrite.
    let c = cases.iter().find(|c| c.name == "v2-user").expect("v2-user");
    let ct = VaultCiphertext {
        key_version: 1,
        ..c.ct.clone()
    };
    let d = keys.decrypt_row(c.row(), &ct).expect("decrypt");
    assert_eq!(
        (d.plaintext.as_str(), d.needs_reencrypt),
        (c.plaintext.as_str(), true)
    );
}

#[test]
fn vault_fallback_matrix_handles_every_mislabelled_version() {
    let (master, cases) = vault_cases();
    let keys = VaultKeys::new(&master).expect("keys");
    for c in &cases {
        for version in [-1, 0, 1, 2, 3, i32::MAX] {
            let ct = VaultCiphertext {
                key_version: version,
                ..c.ct.clone()
            };
            let d = keys.decrypt_row(c.row(), &ct).expect("fallback decrypt");
            assert_eq!(d.plaintext, c.plaintext, "{} labelled {version}", c.name);
            assert_eq!(
                d.needs_reencrypt,
                c.ct.key_version != 2 || version != 2,
                "{} labelled {version}",
                c.name
            );
        }
    }
}

#[test]
fn space_key_follows_workspace_not_owner_and_rejects_missing_workspace() {
    let (master, cases) = vault_cases();
    let keys = VaultKeys::new(&master).expect("keys");
    let c = cases
        .iter()
        .find(|c| c.scope == "space")
        .expect("space fixture");
    let changed_owner = VaultKeyRow {
        user_id: "another-owner",
        ..c.row()
    };
    assert_eq!(
        keys.decrypt_row(changed_owner, &c.ct)
            .expect("space identity")
            .plaintext,
        c.plaintext
    );
    for workspace_id in [None, Some("")] {
        let row = VaultKeyRow {
            workspace_id,
            ..c.row()
        };
        assert!(matches!(
            keys.decrypt_row(row, &c.ct),
            Err(SecurityError::Invalid(_))
        ));
        assert!(matches!(
            keys.encrypt_for_row(row, "x"),
            Err(SecurityError::Invalid(_))
        ));
    }
}

#[test]
fn vault_empty_and_ecmascript_whitespace_round_trip() {
    let (master, cases) = vault_cases();
    let keys = VaultKeys::new(&master).expect("keys");
    for c in &cases {
        for (plain, expected) in [
            ("", ""),
            (" \u{feff}\t\n", ""),
            ("\u{0085}x\u{0085}", "\u{0085}x\u{0085}"),
            ("\0päss🔐\0", "\0päss🔐\0"),
        ] {
            let ct = keys.encrypt_for_row(c.row(), plain).expect("encrypt");
            let d = keys.decrypt_row(c.row(), &ct).expect("decrypt");
            assert_eq!(d.plaintext, expected);
            assert!(!d.needs_reencrypt);
        }
    }
}

#[test]
fn password_encryption_fixture() {
    let f = fixture("password-encryption");
    let data: EncryptedData = serde_json::from_value(f["outputs"].clone()).expect("data");
    let pw = s(&f, &["inputs", "password"]);
    assert_eq!(
        crypto::decrypt_with_password(&data, pw).expect("decrypt"),
        s(&f, &["checks", "decryptWithPassword"])
    );
    assert!(crypto::decrypt_with_password(&data, "wrong").is_err());
    let tampered = EncryptedData {
        ciphertext: flip(&data.ciphertext),
        ..data.clone()
    };
    assert!(crypto::decrypt_with_password(&tampered, pw).is_err());
    let no_salt = EncryptedData { salt: None, ..data };
    assert!(matches!(
        crypto::decrypt_with_password(&no_salt, pw),
        Err(SecurityError::Invalid(_))
    ));
    let mine = crypto::encrypt_with_password("round trip", pw).expect("encrypt");
    assert_eq!(
        crypto::decrypt_with_password(&mine, pw).expect("decrypt"),
        "round trip"
    );
}

#[test]
fn password_hash_fixtures_verify() {
    let f = fixture("password-hash");
    let cases = f["cases"].as_object().expect("cases");
    assert_eq!(cases.len(), 2);
    for (pw, c) in cases {
        let hash = s(c, &["outputs", "hash"]);
        assert!(password::verify_password(pw, hash), "{pw}");
        assert!(
            !password::verify_password(&format!("{pw}x"), hash),
            "{pw} wrong"
        );
        // A changed tag byte fails.
        let (head, tag) = hash.rsplit_once('$').expect("tag");
        let mut t = tag.as_bytes().to_vec();
        t[0] = if t[0] == b'A' { b'B' } else { b'A' };
        assert!(!password::verify_password(
            pw,
            &format!("{head}${}", String::from_utf8(t).expect("ascii"))
        ));
    }
}

fn jwt_parts() -> (Value, ArtifactTokenKey, ArtifactClaims) {
    let f = fixture("jwt-artifact-token");
    let key = ArtifactTokenKey::resolve(None, Some(s(&f, &["inputs", "jwtSecret"]))).expect("key");
    let c = &f["inputs"]["claims"];
    let claims = ArtifactClaims {
        aid: s(c, &["aid"]).to_owned(),
        wid: s(c, &["wid"]).to_owned(),
        iat: c["iat"].as_i64().expect("iat"),
        exp: c["exp"].as_i64().expect("exp"),
        slid: c["slid"].as_str().map(str::to_owned),
    };
    (f, key, claims)
}

#[test]
fn artifact_token_is_identical_and_verifies() {
    let (f, key, claims) = jwt_parts();
    let token = s(&f, &["outputs", "token"]);
    assert_eq!(artifact_token::sign(&claims, &key).expect("sign"), token);
    let now = 1_767_225_600;
    let payload = artifact_token::verify(token, &key, &claims.aid, now).expect("verifies");
    assert_eq!(Value::Object(payload), f["checks"]["verify"]);
    assert!(artifact_token::verify(token, &key, "other", now).is_none());
    assert_eq!(f["checks"]["verifyWrongAid"], Value::Null);
}

#[test]
fn artifact_token_rejects_tamper_expiry_and_wrong_key() {
    let (f, key, claims) = jwt_parts();
    let token = s(&f, &["outputs", "token"]);
    let now = 1_767_225_600;
    let (signed, sig) = token.rsplit_once('.').expect("sig");
    let (header, body) = signed.split_once('.').expect("body");
    // Changed signature, changed payload, wrong secret, wrong shape.
    let bad_sig = format!(
        "{signed}.{}",
        if sig.starts_with('A') {
            sig.replacen('A', "B", 1)
        } else {
            format!("A{}", &sig[1..])
        }
    );
    assert!(artifact_token::verify(&bad_sig, &key, &claims.aid, now).is_none());
    let forged = crypto::base64url(serde_json::to_string(&json!({"aid": claims.aid, "aud": format!("artifact:{}", claims.aid), "scope": "view", "iat": 0, "exp": 9_999_999_999_i64, "wid": "x"})).expect("json").as_bytes());
    assert!(
        artifact_token::verify(&format!("{header}.{forged}.{sig}"), &key, &claims.aid, now)
            .is_none()
    );
    let wrong =
        ArtifactTokenKey::resolve(Some("a-settings-secret-of-enough-length"), None).expect("key");
    assert!(artifact_token::verify(token, &wrong, &claims.aid, now).is_none());
    assert!(artifact_token::verify(&format!("{token}.x"), &key, &claims.aid, now).is_none());
    assert!(artifact_token::verify(body, &key, &claims.aid, now).is_none());
    // Expiry: valid at exp, refused one second later.
    assert!(artifact_token::verify(token, &key, &claims.aid, claims.exp).is_some());
    assert!(artifact_token::verify(token, &key, &claims.aid, claims.exp + 1).is_none());
    let short = ArtifactClaims {
        exp: now - 1,
        ..claims.clone()
    };
    let expired = artifact_token::sign(&short, &key).expect("sign");
    assert!(artifact_token::verify(&expired, &key, &claims.aid, now).is_none());
    assert!(artifact_token::verify_now(&expired, &key, &claims.aid).is_none());
}

#[test]
fn session_cookie_fixture() {
    let f = fixture("session-cookie");
    let token = s(&f, &["inputs", "token"]);
    let age = f["inputs"]["maxAgeSeconds"].as_i64();
    let out = |k: &str| s(&f, &["outputs", k]).to_owned();
    assert_eq!(crypto::sha256_hex(token.as_bytes()), out("tokenSha256"));
    assert_eq!(tokens::session_cache_key(token), out("cacheKey"));
    assert_eq!(
        tokens::user_sessions_key("00000000-0000-4000-8000-000000000001"),
        out("userSessionsKey")
    );
    assert_eq!(
        tokens::session_cookie(token, false, age),
        out("setCookieHttp")
    );
    assert_eq!(
        tokens::session_cookie(token, true, age),
        out("setCookieHttps")
    );
    assert_eq!(
        tokens::session_cookie(token, false, None),
        out("setCookieNoMaxAge")
    );
    assert_eq!(tokens::clear_session_cookie(false), out("clearCookieHttp"));
    assert_eq!(tokens::clear_session_cookie(true), out("clearCookieHttps"));
    let fresh = tokens::generate_session_token().expect("token");
    assert_eq!(fresh.len(), token.len());
    assert!(
        fresh
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
}

#[test]
fn api_token_fixture() {
    let f = fixture("api-token");
    let plain = s(&f, &["outputs", "plaintext"]);
    assert_eq!(tokens::hash_api_token(plain), s(&f, &["outputs", "sha256"]));
    assert!(tokens::looks_like_api_token(plain));
    assert_eq!(f["checks"]["length"].as_u64(), Some(48));
}

#[test]
fn totp_record_decrypts_with_global_totp_dek() {
    let f = fixture("totp");
    let key = crypto::derive_dek(s(&f, &["inputs", "masterKey"]).as_bytes(), "totp", "global");
    assert_eq!(hex(key.as_bytes()), s(&f, &["derived", "keyHex"]));
    let column = s(&f, &["outputs", "totpSecretColumn"]);
    let mut it = column.splitn(3, ':');
    let (iv, tag, ct) = (
        it.next().expect("iv"),
        it.next().expect("tag"),
        it.next().expect("ct"),
    );
    let data = EncryptedData {
        ciphertext: ct.into(),
        iv: iv.into(),
        auth_tag: tag.into(),
        salt: None,
    };
    let plain: Value =
        serde_json::from_str(&crypto::decrypt(&data, &key).expect("decrypt")).expect("json");
    assert_eq!(plain, f["checks"]["decrypted"]);
}
