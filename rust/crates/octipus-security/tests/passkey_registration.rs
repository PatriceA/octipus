//! Passkey registration against `contract/fixtures/passkey-registration.json`:
//! the option JSON equals what `PasskeyAuth` returned for the same challenge
//! and user, a Node-made `fmt: "none"` response yields the record Node
//! stored, and every attestation and refusal case ends as it did in
//! `verifyRegistrationResponse`, message for message.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ciborium::Value as Cbor;
use octipus_security::passkey::{self, Expected, PasskeyCredential};
use ring::signature::Ed25519KeyPair;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn fixture() -> Value {
    let path = format!(
        "{}/../../../contract/fixtures/passkey-registration.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("fixture json")
}

fn s<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .fold(v, |v, k| &v[*k])
        .as_str()
        .unwrap_or_else(|| panic!("string at {path:?}"))
}

fn unhex(h: &str) -> Vec<u8> {
    (0..h.len() / 2)
        .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn existing(f: &Value) -> Vec<PasskeyCredential> {
    serde_json::from_value(f["inputs"]["existingCredentials"].clone()).unwrap()
}

fn expected<'a>(f: &'a Value, rp_id: &'a str) -> Expected<'a> {
    Expected {
        challenge: s(f, &["outputs", "registrationOptions", "challenge"]),
        origin: s(f, &["inputs", "origin"]),
        rp_id,
        require_user_verification: true,
    }
}

fn now_ms(f: &Value) -> i64 {
    f["inputs"]["registrationAtMs"].as_i64().unwrap()
}

#[test]
fn option_json_equals_node() {
    let f = fixture();
    let rp_id = s(&f, &["inputs", "rpId"]);
    let reg = passkey::registration_options(
        s(&f, &["inputs", "rpName"]),
        rp_id,
        s(&f, &["inputs", "userId"]),
        s(&f, &["inputs", "userName"]),
        &existing(&f),
        &unhex(s(&f, &["outputs", "registrationChallengeHex"])),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&reg).unwrap(),
        f["outputs"]["registrationOptions"]
    );

    let auth = &f["outputs"]["authenticationOptions"];
    let user = passkey::authentication_options(
        rp_id,
        Some(&existing(&f)),
        &unhex(s(auth, &["user", "challengeHex"])),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&user).unwrap(),
        auth["user"]["options"]
    );
    let anonymous = passkey::authentication_options(
        rp_id,
        None,
        &unhex(s(auth, &["anonymous", "challengeHex"])),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&anonymous).unwrap(),
        auth["anonymous"]["options"]
    );

    // A stored id that is not base64url is refused as the library refuses it.
    let mut bad = existing(&f);
    bad[0].id = "not base64url!".into();
    assert_eq!(
        passkey::authentication_options(rp_id, Some(&bad), &[0; 32])
            .unwrap_err()
            .0,
        "allowCredential id \"not base64url!\" is not a valid base64url string"
    );
    assert_eq!(
        passkey::registration_options("n", rp_id, "u", "u", &bad, &[0; 32])
            .unwrap_err()
            .0,
        "excludeCredential id \"not base64url!\" is not a valid base64url string"
    );
}

#[test]
fn node_registration_yields_nodes_credential_record() {
    let f = fixture();
    let response = &f["outputs"]["registrationResponse"];
    let v = passkey::verify_registration(
        response,
        &expected(&f, s(&f, &["inputs", "rpId"])),
        now_ms(&f),
    )
    .unwrap();
    assert_eq!(v.verified, f["checks"]["verified"].as_bool().unwrap());
    let record = PasskeyCredential::registered(
        v.info.as_ref().unwrap(),
        response,
        Some(s(&f, &["inputs", "deviceName"]).to_owned()),
        s(&f, &["inputs", "registrationAt"]).to_owned(),
    );
    assert_eq!(
        serde_json::to_value(&record).unwrap(),
        f["outputs"]["credentialRecord"]
    );

    // JSON storage preserves the record; authentication is exercised below.
    let stored: PasskeyCredential =
        serde_json::from_value(f["outputs"]["credentialRecord"].clone()).unwrap();
    assert_eq!(stored, record);
}

fn attestation(response: &Value) -> Vec<(Cbor, Cbor)> {
    let bytes = URL_SAFE_NO_PAD
        .decode(response["response"]["attestationObject"].as_str().unwrap())
        .unwrap();
    let Cbor::Map(map) = ciborium::from_reader(bytes.as_slice()).unwrap() else {
        panic!("attestation map");
    };
    map
}

fn mutate_attestation(response: &Value, change: impl FnOnce(&mut Vec<(Cbor, Cbor)>)) -> Value {
    let mut map = attestation(response);
    change(&mut map);
    let mut bytes = Vec::new();
    ciborium::into_writer(&Cbor::Map(map), &mut bytes).unwrap();
    let mut response = response.clone();
    response["response"]["attestationObject"] = json!(URL_SAFE_NO_PAD.encode(bytes));
    response
}

fn auth_data(map: &mut [(Cbor, Cbor)]) -> &mut Vec<u8> {
    map.iter_mut()
        .find(|(k, _)| k.as_text() == Some("authData"))
        .unwrap()
        .1
        .as_bytes_mut()
        .unwrap()
}

#[test]
fn registered_credential_authenticates_after_json_storage_and_rejects_replay() {
    let f = fixture();
    let rp_id = s(&f, &["inputs", "rpId"]);
    let expected = expected(&f, rp_id);
    let response = &f["outputs"]["registrationResponse"];
    let info = passkey::verify_registration(response, &expected, now_ms(&f))
        .unwrap()
        .info
        .unwrap();
    let record = PasskeyCredential::registered(&info, response, None, "fixed-time".into());
    let mut stored: PasskeyCredential =
        serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
    let options =
        passkey::authentication_options(rp_id, Some(&[stored.clone()]), &[42; 32]).unwrap();
    assert_eq!(options.allow_credentials.unwrap()[0].id, stored.id);
    let client = serde_json::to_vec(
        &json!({"type":"webauthn.get", "challenge":options.challenge, "origin":expected.origin}),
    )
    .unwrap();
    let mut data = Sha256::digest(rp_id.as_bytes()).to_vec();
    data.push(0x05); // user presence and verification
    data.extend_from_slice(&1u32.to_be_bytes());
    let mut signed = data.clone();
    signed.extend_from_slice(&Sha256::digest(&client));
    let key = Ed25519KeyPair::from_seed_unchecked(&unhex(s(&f, &["inputs", "privateKeySeedHex"])))
        .unwrap();
    let assertion = json!({"id":stored.id,"rawId":stored.id,"type":"public-key","response":{
        "clientDataJSON":URL_SAFE_NO_PAD.encode(client),"authenticatorData":URL_SAFE_NO_PAD.encode(data),
        "signature":URL_SAFE_NO_PAD.encode(key.sign(&signed).as_ref())}});
    let expected = Expected {
        challenge: &options.challenge,
        ..expected
    };
    let verified = passkey::verify_authentication(&assertion, &expected, &stored).unwrap();
    assert!(verified.verified);
    assert_eq!(verified.info.new_counter, 1);
    let mut tampered = assertion.clone();
    tampered["response"]["signature"] = json!(URL_SAFE_NO_PAD.encode([0; 64]));
    assert!(
        !passkey::verify_authentication(&tampered, &expected, &stored)
            .unwrap()
            .verified
    );
    stored.counter = u64::from(verified.info.new_counter);
    assert_eq!(
        passkey::verify_authentication(&assertion, &expected, &stored)
            .unwrap_err()
            .0,
        "Response counter value 1 was lower than expected 1"
    );
}

#[test]
fn truncated_authenticator_data_is_refused_at_each_byte_boundary() {
    let f = fixture();
    let response = &f["outputs"]["registrationResponse"];
    let mut map = attestation(response);
    let bytes = auth_data(&mut map).clone();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    for len in 0..bytes.len() {
        let short = mutate_attestation(response, |map| *auth_data(map) = bytes[..len].to_vec());
        assert!(
            passkey::verify_registration(&short, &expected, now_ms(&f)).is_err(),
            "length {len}"
        );
    }
    let extra = mutate_attestation(response, |map| auth_data(map).push(0));
    assert_eq!(
        passkey::verify_registration(&extra, &expected, now_ms(&f))
            .unwrap_err()
            .0,
        "Leftover bytes detected while parsing authenticator data"
    );
}

#[test]
fn backup_flags_counters_and_optional_user_verification_keep_their_meaning() {
    let f = fixture();
    let response = &f["outputs"]["registrationResponse"];
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    for (flags, kind, backed_up) in [
        (0x45, "singleDevice", false),
        (0x4d, "multiDevice", false),
        (0x5d, "multiDevice", true),
    ] {
        for counter in [0u32, 1, u32::MAX] {
            let response = mutate_attestation(response, |map| {
                let data = auth_data(map);
                data[32] = flags;
                data[33..37].copy_from_slice(&counter.to_be_bytes());
            });
            let info = passkey::verify_registration(&response, &expected, now_ms(&f))
                .unwrap()
                .info
                .unwrap();
            assert_eq!(info.counter, counter);
            assert_eq!(info.credential_device_type, kind);
            assert_eq!(info.credential_backed_up, backed_up);
        }
    }
    let no_uv = mutate_attestation(response, |map| auth_data(map)[32] &= !4);
    assert!(passkey::verify_registration(&no_uv, &expected, now_ms(&f)).is_err());
    let optional = Expected {
        require_user_verification: false,
        ..expected
    };
    let info = passkey::verify_registration(&no_uv, &optional, now_ms(&f))
        .unwrap()
        .info
        .unwrap();
    assert!(!info.user_verified);
    let no_presence = mutate_attestation(response, |map| auth_data(map)[32] &= !1);
    assert!(passkey::verify_registration(&no_presence, &optional, now_ms(&f)).is_err());
}

#[test]
fn option_builders_preserve_unicode_empty_lists_and_challenge_bytes() {
    let f = fixture();
    for challenge in [vec![], vec![0], vec![255; 32], (0..=255).collect()] {
        let reg =
            passkey::registration_options("Octipus", "localhost", "用户🦀", "Zoë", &[], &challenge)
                .unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(&reg.challenge).unwrap(), challenge);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(&reg.user.id).unwrap(),
            "用户🦀".as_bytes()
        );
        assert_eq!(reg.user.name, "Zoë");
        assert_eq!(reg.user.display_name, "Zoë");
        assert!(reg.exclude_credentials.is_empty());
        let anonymous = serde_json::to_value(
            passkey::authentication_options("localhost", None, &challenge).unwrap(),
        )
        .unwrap();
        let known_empty = serde_json::to_value(
            passkey::authentication_options("localhost", Some(&[]), &challenge).unwrap(),
        )
        .unwrap();
        assert!(anonymous.get("allowCredentials").is_none());
        assert_eq!(known_empty["allowCredentials"], json!([]));
    }
    let mut credentials = existing(&f);
    credentials[0].id.push_str("==");
    let reg =
        passkey::registration_options("n", "localhost", "u", "u", &credentials, &[0; 32]).unwrap();
    assert_eq!(reg.exclude_credentials[0].id, existing(&f)[0].id);
    assert_eq!(
        reg.exclude_credentials[0].transports,
        credentials[0].transports
    );
    assert!(reg.exclude_credentials[1].transports.is_none());
}

#[test]
fn unsupported_formats_are_explicit_refusals() {
    let f = fixture();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    for fmt in [
        "fido-u2f",
        "android-key",
        "android-safetynet",
        "tpm",
        "apple",
    ] {
        let response = mutate_attestation(&f["outputs"]["registrationResponse"], |map| {
            map.iter_mut()
                .find(|(k, _)| k.as_text() == Some("fmt"))
                .unwrap()
                .1 = Cbor::Text(fmt.into());
        });
        assert_eq!(
            passkey::verify_registration(&response, &expected, now_ms(&f))
                .unwrap_err()
                .0,
            format!("Attestation format {fmt} is not supported by this server")
        );
    }
}

#[test]
fn packed_certificate_validity_includes_exact_endpoints() {
    let f = fixture();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    let case = f["checks"]["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "packed-x5c-expired")
        .unwrap();
    let response = &case["response"];
    // Fixture certificate: 2026-01-01 through 2026-03-01, UTC.
    let (start, end) = (1_767_225_600_000, 1_772_323_200_000);
    for now in [start, start + 1, end - 1, end] {
        assert!(
            passkey::verify_registration(response, &expected, now)
                .unwrap()
                .verified
        );
    }
    assert_eq!(
        passkey::verify_registration(response, &expected, start - 1)
            .unwrap_err()
            .0,
        "Certificate not good before \"Thu Jan 01 2026 00:00:00 GMT+0000 (Coordinated Universal Time)\" (Packed|Full)"
    );
    assert_eq!(
        passkey::verify_registration(response, &expected, end + 1)
            .unwrap_err()
            .0,
        "Certificate not good after \"Sun Mar 01 2026 00:00:00 GMT+0000 (Coordinated Universal Time)\" (Packed|Full)"
    );
}

#[test]
fn malformed_utf8_certificate_time_is_refused_without_panicking() {
    let f = fixture();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    let case = f["checks"]["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "packed-x5c")
        .unwrap();
    let response = mutate_attestation(&case["response"], |map| {
        let stmt = map
            .iter_mut()
            .find(|(k, _)| k.as_text() == Some("attStmt"))
            .unwrap()
            .1
            .as_map_mut()
            .unwrap();
        let chain = stmt
            .iter_mut()
            .find(|(k, _)| k.as_text() == Some("x5c"))
            .unwrap()
            .1
            .as_array_mut()
            .unwrap();
        let cert = chain[0].as_bytes_mut().unwrap();
        let start = cert
            .windows(13)
            .position(|w| w == b"260101000000Z")
            .unwrap();
        // Same DER length, valid UTF-8, invalid UTCTime. A byte-indexed
        // year slice must not panic in the middle of this three-byte scalar.
        cert[start..start + 3].copy_from_slice("€".as_bytes());
    });
    assert!(passkey::verify_registration(&response, &expected, now_ms(&f)).is_err());
}

#[test]
fn registration_verification_benchmark_reports_time_without_a_flaky_threshold() {
    let f = fixture();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    for name in ["none", "packed-self", "packed-x5c"] {
        let case = f["checks"]["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        let start = std::time::Instant::now();
        for _ in 0..100 {
            let verified = passkey::verify_registration(
                std::hint::black_box(&case["response"]),
                &expected,
                now_ms(&f),
            )
            .unwrap();
            assert!(verified.verified);
            assert!(verified.info.is_some());
        }
        eprintln!("{name}: 100 verifications in {:?}", start.elapsed());
    }
}

#[test]
fn every_attestation_and_refusal_case_matches_node() {
    let f = fixture();
    let cases = f["checks"]["cases"].as_array().unwrap();
    assert!(cases.len() >= 34);
    for case in cases {
        let name = s(case, &["name"]);
        let got = passkey::verify_registration(
            &case["response"],
            &expected(&f, s(case, &["expectedRpId"])),
            now_ms(&f),
        );
        let want = &case["outcome"];
        let got = match got {
            Err(e) => json!({ "error": e.0 }),
            Ok(v) => match v.info {
                None => json!({ "verified": v.verified }),
                Some(i) => json!({
                    "verified": v.verified,
                    "registrationInfo": {
                        "fmt": i.fmt,
                        "aaguid": i.aaguid,
                        "credentialId": i.credential_id,
                        "publicKey": base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            &i.public_key
                        ),
                        "counter": i.counter,
                        "userVerified": i.user_verified,
                        "credentialDeviceType": i.credential_device_type,
                        "credentialBackedUp": i.credential_backed_up,
                        "origin": i.origin,
                        "rpID": i.rp_id,
                    }
                }),
            },
        };
        if CERTIFICATE_PARSE_CASES.contains(&name) {
            // Recorded deviation: the ASN.1 parser's message is not ported,
            // only the refusal.
            assert!(want["error"].is_string(), "case {name}: Node refused");
            assert_eq!(
                got,
                json!({ "error": "Attestation certificate could not be parsed (Packed|Full)" }),
                "case {name}"
            );
            continue;
        }
        assert_eq!(&got, want, "case {name}");
    }
}

/// Leaf certificates Node's `AsnParser.parse` refuses before any field check.
const CERTIFICATE_PARSE_CASES: [&str; 4] = [
    "packed-x5c-certificate-tbs-only",
    "packed-x5c-certificate-without-signature",
    "packed-x5c-certificate-empty-signature-algorithm",
    "packed-x5c-certificate-empty-tbs-algorithm",
];

#[test]
fn malformed_attestation_objects_are_refused() {
    let f = fixture();
    let rp_id = s(&f, &["inputs", "rpId"]);
    let mut r = f["outputs"]["registrationResponse"].clone();
    r["response"]["attestationObject"] = json!("oA"); // empty CBOR map
    assert!(passkey::verify_registration(&r, &expected(&f, rp_id), now_ms(&f)).is_err());
    r["response"]["attestationObject"] = json!(null);
    assert!(passkey::verify_registration(&r, &expected(&f, rp_id), now_ms(&f)).is_err());
    let mut r = f["outputs"]["registrationResponse"].clone();
    r["id"] = json!("");
    assert_eq!(
        passkey::verify_registration(&r, &expected(&f, rp_id), now_ms(&f))
            .unwrap_err()
            .0,
        "Missing credential ID"
    );
}

#[test]
fn certificate_signature_algorithm_schema_edges_match_node() {
    let f = fixture();
    let expected = expected(&f, s(&f, &["inputs", "rpId"]));
    for (name, accepts) in [
        ("packed-x5c-certificate-empty-outer-oid", true),
        ("packed-x5c-certificate-empty-tbs-algorithm", false),
        ("packed-x5c-certificate-empty-tbs-oid", true),
        ("packed-x5c-certificate-unknown-outer-oid", true),
    ] {
        let case = f["checks"]["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        let got = passkey::verify_registration(&case["response"], &expected, now_ms(&f));
        if accepts {
            // No root trust is configured for packed: neither certificate
            // signature algorithm nor certificate signature is verified.
            assert_eq!(case["outcome"]["verified"], true, "Node: {name}");
            assert!(got.unwrap().verified, "Rust: {name}");
        } else {
            assert!(case["outcome"]["error"].is_string(), "Node: {name}");
            assert_eq!(
                got.unwrap_err().0,
                "Attestation certificate could not be parsed (Packed|Full)",
                "Rust: {name}"
            );
        }
    }
}
