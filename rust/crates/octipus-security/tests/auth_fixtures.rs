//! Node-era TOTP, passkey and SAML records verify here, and replay,
//! clock-skew and bad-signature inputs are refused the way Node refuses them:
//! `contract/fixtures/{totp,passkey,saml}.json`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ciborium::Value as Cbor;
use octipus_security::passkey::{self, Expected, PasskeyCredential};
use octipus_security::saml::{self, Field, Idp, JsValue, LoginResponse, OrgSamlConfig, Sp};
use octipus_security::totp::{self, TotpCheck, TotpRecord};
use octipus_security::{SecurityError, crypto};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

fn contract(path: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../../../contract/{path}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("contract file")
}

fn fixture(name: &str) -> Value {
    serde_json::from_str(&contract(&format!("fixtures/{name}.json"))).expect("fixture json")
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

// ── TOTP ────────────────────────────────────────────────────────────────────

fn totp_fixture() -> (Value, TotpRecord, crypto::Key) {
    let f = fixture("totp");
    let key = totp::record_key(s(&f, &["inputs", "masterKey"]).as_bytes());
    let record = TotpRecord::decrypt(s(&f, &["outputs", "totpSecretColumn"]), &key).unwrap();
    (f, record, key)
}

#[test]
fn totp_record_decrypts_and_codes_match_otplib() {
    let (f, record, key) = totp_fixture();
    assert_eq!(hex(key.as_bytes()), s(&f, &["derived", "keyHex"]));
    assert_eq!(record.secret, s(&f, &["checks", "decrypted", "secret"]));
    assert_eq!(
        json!(record.backup_codes),
        f["checks"]["decrypted"]["backupCodes"]
    );
    for (epoch, code) in f["outputs"]["codesAtEpoch"].as_object().unwrap() {
        let epoch: u64 = epoch.parse().unwrap();
        assert_eq!(
            totp::generate_code(&record.secret, epoch).as_deref(),
            code.as_str(),
            "epoch {epoch}"
        );
        assert!(totp::verify_code(
            &record.secret,
            code.as_str().unwrap(),
            epoch
        ));
    }
    let url = totp::otpauth_url(
        s(&f, &["inputs", "issuer"]),
        s(&f, &["inputs", "username"]),
        &record.secret,
    );
    assert_eq!(url, s(&f, &["outputs", "qrCodeUrl"]));
}

#[test]
fn totp_clock_skew_window_is_thirty_seconds_each_way() {
    let (f, record, _) = totp_fixture();
    // Code of step 37037036 (epochs 1111111080–1111111109).
    let code = s(&f, &["outputs", "codesAtEpoch", "1111111109"]);
    for (now, ok) in [
        (1_111_111_049, false),
        (1_111_111_050, true),
        (1_111_111_080, true),
        (1_111_111_139, true),
        (1_111_111_140, false),
    ] {
        assert_eq!(
            totp::verify_code(&record.secret, code, now),
            ok,
            "now {now}"
        );
    }
    // At epoch 0 the window does not reach below step 0.
    assert!(totp::verify_code(
        &record.secret,
        s(&f, &["outputs", "codesAtEpoch", "0"]),
        0
    ));
    assert!(totp::verify_code(
        &record.secret,
        s(&f, &["outputs", "codesAtEpoch", "59"]),
        0
    ));
}

#[test]
fn totp_replay_semantics_match_node() {
    let (f, mut record, key) = totp_fixture();
    let code = s(&f, &["outputs", "codesAtEpoch", "1767225600"]);
    // Node keeps no used-code list: a TOTP code verifies again in its window.
    assert_eq!(record.verify(code, 1_767_225_600), TotpCheck::Code);
    assert_eq!(record.verify(code, 1_767_225_600), TotpCheck::Code);
    // Backup codes are single-use and case-insensitive.
    let backup = record.backup_codes[3].clone();
    assert_eq!(
        record.verify(&backup.to_lowercase(), 1_767_225_600),
        TotpCheck::BackupCode
    );
    assert_eq!(record.verify(&backup, 1_767_225_600), TotpCheck::Invalid);
    assert_eq!(record.backup_codes.len(), 9);
    // The re-encrypted record keeps Node's JSON shape.
    let column = record.encrypt(&key).unwrap();
    let mut parts = column.split(':');
    let enc = crypto::EncryptedData {
        iv: parts.next().unwrap().into(),
        auth_tag: parts.next().unwrap().into(),
        ciphertext: parts.next().unwrap().into(),
        salt: None,
    };
    let plain = crypto::decrypt(&enc, &key).unwrap();
    assert!(plain.starts_with(&format!(
        "{{\"secret\":\"{}\",\"backupCodes\":[\"",
        record.secret
    )));
    assert_eq!(TotpRecord::decrypt(&column, &key).unwrap(), record);
}

#[test]
fn totp_refuses_malformed_tokens_and_records() {
    let (f, mut record, key) = totp_fixture();
    let code = s(&f, &["outputs", "codesAtEpoch", "1767225600"]);
    for bad in ["", "12345", "1234567", "12345a", " 91685", "０９１６８５"] {
        assert!(
            !totp::verify_code(&record.secret, bad, 1_767_225_600),
            "{bad:?}"
        );
    }
    assert!(!totp::verify_code("TOO-SHORT", code, 1_767_225_600));
    assert!(
        !totp::verify_code("AAAAAAAAAAAAAAAAAAAAAAAAA", code, 1_767_225_600),
        "15.6 bytes"
    );
    assert_eq!(record.verify("ZZZZZZZZ", 1_767_225_600), TotpCheck::Invalid);
    let column = s(&f, &["outputs", "totpSecretColumn"]);
    let other = totp::record_key(b"another-master-key");
    assert!(matches!(
        TotpRecord::decrypt(column, &other),
        Err(SecurityError::Decrypt)
    ));
    assert!(TotpRecord::decrypt(&column.replacen(':', "", 1), &key).is_err());
    let (iv, rest) = column.split_once(':').unwrap();
    let tampered = format!("{iv}:{}", rest.replacen('A', "B", 1));
    assert!(TotpRecord::decrypt(&tampered, &key).is_err());
}

// ── Passkey ─────────────────────────────────────────────────────────────────

fn passkey_fixture() -> (Value, PasskeyCredential) {
    let f = fixture("passkey");
    let cred: PasskeyCredential =
        serde_json::from_value(f["outputs"]["credentialRecord"].clone()).unwrap();
    (f, cred)
}

fn expected(f: &Value) -> Expected<'_> {
    Expected {
        challenge: s(f, &["inputs", "challenge"]),
        origin: s(f, &["inputs", "origin"]),
        rp_id: s(f, &["inputs", "rpId"]),
        require_user_verification: true,
    }
}

#[test]
fn passkey_fixture_assertion_verifies() {
    let (f, cred) = passkey_fixture();
    assert_eq!(
        serde_json::to_value(&cred).unwrap(),
        f["outputs"]["credentialRecord"]
    );
    let v = passkey::verify_authentication(
        &f["outputs"]["authenticationResponse"],
        &expected(&f),
        &cred,
    )
    .unwrap();
    assert_eq!(v.verified, f["checks"]["verified"].as_bool().unwrap());
    assert_eq!(
        u64::from(v.info.new_counter),
        f["checks"]["newCounter"].as_u64().unwrap()
    );
    assert_eq!(v.info.credential_id, s(&f, &["checks", "credentialId"]));
    assert!(v.info.user_verified);
    assert_eq!(
        (v.info.credential_device_type, v.info.credential_backed_up),
        ("singleDevice", false)
    );

    // The stored COSE key is the fixture's Ed25519 key, and ring signs the
    // same bytes Node signed (Ed25519 is deterministic).
    let seed: Vec<u8> = (0..32)
        .map(|i| {
            u8::from_str_radix(
                &s(&f, &["inputs", "privateKeySeedHex"])[2 * i..2 * i + 2],
                16,
            )
            .unwrap()
        })
        .collect();
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    assert_eq!(
        hex(pair.public_key().as_ref()),
        s(&f, &["outputs", "publicKeyRawHex"])
    );
    let r = &f["outputs"]["authenticationResponse"]["response"];
    let mut signed = URL_SAFE_NO_PAD
        .decode(s(r, &["authenticatorData"]))
        .unwrap();
    signed.extend(Sha256::digest(
        URL_SAFE_NO_PAD.decode(s(r, &["clientDataJSON"])).unwrap(),
    ));
    assert_eq!(
        URL_SAFE_NO_PAD.encode(pair.sign(&signed)),
        s(r, &["signature"])
    );
}

#[test]
fn passkey_replay_is_refused_by_the_counter() {
    let (f, mut cred) = passkey_fixture();
    let response = &f["outputs"]["authenticationResponse"];
    let first = passkey::verify_authentication(response, &expected(&f), &cred).unwrap();
    cred.counter = u64::from(first.info.new_counter);
    let err = passkey::verify_authentication(response, &expected(&f), &cred).unwrap_err();
    assert_eq!(err.0, "Response counter value 1 was lower than expected 1");
    // A consumed challenge is gone; the stored one now differs.
    let mut exp = expected(&f);
    exp.challenge = "a-new-challenge";
    cred.counter = 0;
    assert!(
        passkey::verify_authentication(response, &exp, &cred)
            .unwrap_err()
            .0
            .starts_with("Unexpected authentication response challenge")
    );
}

#[test]
#[allow(clippy::too_many_lines)] // one tampering case after another
fn passkey_bad_signature_and_tampering() {
    let (f, cred) = passkey_fixture();
    let base = f["outputs"]["authenticationResponse"].clone();
    let with = |path: &[&str], value: Value| {
        let mut r = base.clone();
        let (last, parents) = path.split_last().unwrap();
        parents.iter().fold(&mut r, |v, k| &mut v[*k])[*last] = value;
        r
    };
    let check = |r: &Value| passkey::verify_authentication(r, &expected(&f), &cred);

    // Signature bytes changed: verified false, as WebCrypto answers.
    let mut sig = URL_SAFE_NO_PAD
        .decode(s(&base, &["response", "signature"]))
        .unwrap();
    sig[10] ^= 1;
    assert!(
        !check(&with(
            &["response", "signature"],
            json!(URL_SAFE_NO_PAD.encode(&sig))
        ))
        .unwrap()
        .verified
    );
    // Counter in authenticator data raised: the signature no longer covers it.
    let mut auth = URL_SAFE_NO_PAD
        .decode(s(&base, &["response", "authenticatorData"]))
        .unwrap();
    auth[36] = 2;
    assert!(
        !check(&with(
            &["response", "authenticatorData"],
            json!(URL_SAFE_NO_PAD.encode(&auth))
        ))
        .unwrap()
        .verified
    );
    // User verification flag cleared: refused before the signature.
    auth[36] = 1;
    auth[32] = 0x01;
    assert_eq!(
        check(&with(
            &["response", "authenticatorData"],
            json!(URL_SAFE_NO_PAD.encode(&auth))
        ))
        .unwrap_err()
        .0,
        "User verification required, but user could not be verified"
    );
    // Wrong RP id hash.
    let mut auth = URL_SAFE_NO_PAD
        .decode(s(&base, &["response", "authenticatorData"]))
        .unwrap();
    auth[0] ^= 1;
    assert_eq!(
        check(&with(
            &["response", "authenticatorData"],
            json!(URL_SAFE_NO_PAD.encode(&auth))
        ))
        .unwrap_err()
        .0,
        "Unexpected RP ID hash"
    );

    let client = |patch: &dyn Fn(&mut Value)| {
        let mut cd: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(s(&base, &["response", "clientDataJSON"]))
                .unwrap(),
        )
        .unwrap();
        patch(&mut cd);
        with(
            &["response", "clientDataJSON"],
            json!(URL_SAFE_NO_PAD.encode(cd.to_string())),
        )
    };
    assert!(
        check(&client(&|cd| cd["origin"] = json!("https://evil.example")))
            .unwrap_err()
            .0
            .starts_with("Unexpected response origin")
    );
    assert!(
        check(&client(&|cd| cd["type"] = json!("webauthn.create")))
            .unwrap_err()
            .0
            .starts_with("Unexpected authentication response type")
    );
    assert!(
        check(&client(&|cd| cd["topOrigin"] = json!("https://top.example")))
            .unwrap_err()
            .0
            .starts_with("Unexpected top origin")
    );
    assert!(
        check(&client(
            &|cd| cd["tokenBinding"] = json!({ "status": "bogus" })
        ))
        .unwrap_err()
        .0
        .starts_with("Unexpected tokenBinding status")
    );

    assert_eq!(
        check(&with(&["rawId"], json!("other"))).unwrap_err().0,
        "Credential ID was not base64url-encoded"
    );
    assert_eq!(
        check(&with(&["id"], json!(""))).unwrap_err().0,
        "Missing credential ID"
    );
    assert!(
        check(&with(&["type"], json!("password")))
            .unwrap_err()
            .0
            .starts_with("Unexpected credential type")
    );
    assert_eq!(
        check(&with(&["response", "signature"], json!("not+base64url")))
            .unwrap_err()
            .0,
        "Credential response signature was not a base64url string"
    );
    // Another credential's key: verified false.
    let mut other = cred.clone();
    let mut cose = STANDARD.decode(&cred.public_key).unwrap();
    let last = cose.len() - 1;
    cose[last] ^= 1;
    other.public_key = STANDARD.encode(cose);
    assert!(
        !passkey::verify_authentication(&base, &expected(&f), &other).is_ok_and(|v| v.verified)
    );
}

#[test]
fn passkey_es256_assertion_verifies() {
    // ES256 is what most authenticators use; build one with ring.
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref();
    let cose = Cbor::Map(vec![
        (Cbor::Integer(1.into()), Cbor::Integer(2.into())),
        (Cbor::Integer(3.into()), Cbor::Integer((-7).into())),
        (Cbor::Integer((-1).into()), Cbor::Integer(1.into())),
        (
            Cbor::Integer((-2).into()),
            Cbor::Bytes(point[1..33].to_vec()),
        ),
        (
            Cbor::Integer((-3).into()),
            Cbor::Bytes(point[33..].to_vec()),
        ),
    ]);
    let mut cose_bytes = Vec::new();
    ciborium::into_writer(&cose, &mut cose_bytes).unwrap();
    let cred = PasskeyCredential {
        id: "es256".into(),
        public_key: STANDARD.encode(&cose_bytes),
        counter: 41,
        transports: None,
        device_name: None,
        created_at: "2026-01-01T00:00:00.000Z".into(),
    };
    let exp = Expected {
        challenge: "c",
        origin: "https://octi.example",
        rp_id: "octi.example",
        require_user_verification: true,
    };
    let mut auth = Sha256::digest(b"octi.example").to_vec();
    auth.push(0x1d); // UP | UV | BE | BS
    auth.extend(42u32.to_be_bytes());
    let client = br#"{"type":"webauthn.get","challenge":"c","origin":"https://octi.example"}"#;
    let mut signed = auth.clone();
    signed.extend(Sha256::digest(client));
    let sig = pair.sign(&rng, &signed).unwrap();
    let response = json!({
        "id": "es256", "rawId": "es256", "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(client),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&auth),
            "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
        }
    });
    let v = passkey::verify_authentication(&response, &exp, &cred).unwrap();
    assert!(v.verified);
    assert_eq!(v.info.new_counter, 42);
    assert_eq!(
        (v.info.credential_device_type, v.info.credential_backed_up),
        ("multiDevice", true)
    );
}

// ── SAML ────────────────────────────────────────────────────────────────────

fn saml_setup() -> (Value, Sp, Idp, Map<String, Value>) {
    let f = fixture("saml");
    let inputs = &f["inputs"];
    let sp = Sp::for_org(
        inputs["publicUrl"].as_str(),
        inputs["host"].as_str(),
        s(inputs, &["orgSlug"]),
    );
    assert_eq!(sp.entity_id, s(&f, &["outputs", "spEntityId"]));
    assert_eq!(sp.acs_url, s(&f, &["outputs", "acsUrl"]));
    let cfg = &inputs["orgSsoConfig"];
    let map = cfg["samlAttributeMap"].as_object().unwrap().clone();
    let org = OrgSamlConfig {
        saml_enabled: true,
        saml_entity_id: cfg["samlEntityId"].as_str().map(str::to_owned),
        saml_sso_url: cfg["samlSsoUrl"].as_str().map(str::to_owned),
        saml_x509_cert: Some(contract(&format!("fixtures/{}", s(cfg, &["samlX509Cert"])))),
        saml_attribute_map: map.clone(),
    };
    (f, sp, Idp::from_config(&org).unwrap(), map)
}

#[allow(clippy::many_single_char_names)] // date fields
fn ms(iso: &str) -> i64 {
    // Only the forms used below.
    let (date, time) = iso.split_once('T').unwrap();
    let d: Vec<i64> = date.split('-').map(|p| p.parse().unwrap()).collect();
    let t: Vec<&str> = time.trim_end_matches('Z').split(':').collect();
    let (h, mi): (i64, i64) = (t[0].parse().unwrap(), t[1].parse().unwrap());
    let (sec, frac) = t[2].split_once('.').unwrap_or((t[2], "0"));
    let secs_ms: i64 =
        sec.parse::<i64>().unwrap() * 1000 + format!("{frac:0<3}")[..3].parse::<i64>().unwrap();
    let (y, m) = if d[1] <= 2 {
        (d[0] - 1, d[1] + 9)
    } else {
        (d[0], d[1] - 3)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d[2] - 1 - 719_468;
    days * 86_400_000 + (h * 60 + mi) * 60_000 + secs_ms
}

fn to_json(v: &JsValue) -> Value {
    match v {
        JsValue::Str(s) => json!(s),
        JsValue::List(l) => json!(l),
    }
}

fn summary(r: &LoginResponse, map: &Map<String, Value>) -> Value {
    let groups: Map<String, Value> = [("username".to_owned(), json!("groups"))]
        .into_iter()
        .collect();
    json!({
        "ok": true,
        "issuer": r.issuer,
        "nameID": r.name_id.as_ref().map(to_json),
        "attributes": r.attributes.iter().map(|(k, v)| (k.clone(), to_json(v))).collect::<Map<_, _>>(),
        "username": saml::map_attr(r, map, Field::Username),
        "email": saml::map_attr(r, map, Field::Email),
        "usernameFromGroups": saml::map_attr(r, &groups, Field::Username),
    })
}

#[test]
fn saml_every_case_gets_nodes_verdict() {
    let (f, sp, idp, map) = saml_setup();
    let now = ms(s(&f, &["inputs", "validAt"]));
    let cases = f["cases"].as_object().unwrap();
    assert!(cases.len() >= 20);
    for (name, case) in cases {
        let got = saml::parse_login_response(case["samlResponse"].as_str(), &sp, &idp, now)
            .map_or_else(
                |e| json!({ "ok": false, "error": e.0 }),
                |r| summary(&r, &map),
            );
        assert_eq!(got, case["node"], "case {name}");
    }
}

#[test]
fn saml_clock_skew_has_no_tolerance() {
    let (f, sp, idp, _) = saml_setup();
    let ok = s(&f, &["cases", "ok-assertion-signed", "samlResponse"]);
    let at = |iso: &str| {
        saml::parse_login_response(Some(ok), &sp, &idp, ms(iso))
            .map(|_| ())
            .map_err(|e| e.0)
    };
    let unconfirmed = Err("ERR_SUBJECT_UNCONFIRMED".to_owned());
    assert_eq!(
        at("2025-12-31T23:59:59.999Z"),
        unconfirmed,
        "1 ms before NotBefore"
    );
    assert_eq!(at("2026-01-01T00:00:00Z"), Ok(()), "at NotBefore");
    assert_eq!(
        at("2099-12-31T23:59:59.999Z"),
        Ok(()),
        "1 ms before SessionNotOnOrAfter"
    );
    assert_eq!(
        at("2100-01-01T00:00:00Z"),
        Err("ERR_EXPIRED_SESSION".to_owned())
    );
    assert_eq!(at("2126-01-01T00:00:00Z"), unconfirmed, "at NotOnOrAfter");
}

#[test]
fn saml_replay_and_config_refusals() {
    let (f, sp, idp, _) = saml_setup();
    let now = ms(s(&f, &["inputs", "validAt"]));
    let ok = s(&f, &["cases", "ok-assertion-signed", "samlResponse"]);
    // Node configures no replay cache: the same response is accepted again.
    assert!(saml::parse_login_response(Some(ok), &sp, &idp, now).is_ok());
    assert!(saml::parse_login_response(Some(ok), &sp, &idp, now).is_ok());
    // Another org's SP (other host): audience and destination do not match.
    let other_sp = Sp::for_org(None, Some("other.example"), "contract-org");
    assert_eq!(
        saml::parse_login_response(Some(ok), &other_sp, &idp, now)
            .unwrap_err()
            .0,
        "ERR_AUDIENCE_MISMATCH"
    );
    // No certificate stored, or one that is not base64.
    let no_cert = Idp::from_config(&OrgSamlConfig {
        saml_entity_id: Some(idp.entity_id.clone()),
        ..OrgSamlConfig::default()
    })
    .unwrap();
    assert_eq!(
        saml::parse_login_response(Some(ok), &sp, &no_cert, now)
            .unwrap_err()
            .0,
        "NO_SELECTED_CERTIFICATE"
    );
    let bad = OrgSamlConfig {
        saml_x509_cert: Some("not a cert!".into()),
        ..OrgSamlConfig::default()
    };
    assert_eq!(
        Idp::from_config(&bad).unwrap_err().0,
        "ERR_INVALID_CERTIFICATE"
    );
    assert_eq!(
        Idp::from_config(&OrgSamlConfig::default())
            .unwrap()
            .entity_id,
        "urn:idp"
    );
    // Missing or garbage body.
    assert!(saml::parse_login_response(None, &sp, &idp, now).is_err());
    assert!(saml::parse_login_response(Some("PG5vdA=="), &sp, &idp, now).is_err());
    // An attacker's certificate in place of the IdP's, signed by that key:
    // trusted only if the org stored it.
    let attacker = OrgSamlConfig {
        saml_entity_id: Some(idp.entity_id.clone()),
        saml_x509_cert: Some(contract("fixtures/saml-keys/attacker-cert.pem")),
        ..OrgSamlConfig::default()
    };
    let attacker_idp = Idp::from_config(&attacker).unwrap();
    let signed_by_attacker = s(
        &f,
        &["cases", "bad-attacker-key-with-keyinfo", "samlResponse"],
    );
    assert!(saml::parse_login_response(Some(signed_by_attacker), &sp, &attacker_idp, now).is_ok());
    assert_eq!(
        saml::parse_login_response(Some(ok), &sp, &attacker_idp, now)
            .unwrap_err()
            .0,
        "ERROR_UNMATCH_CERTIFICATE_DECLARATION_IN_METADATA"
    );
}
