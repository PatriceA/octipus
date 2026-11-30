//! Passkey registration against `contract/fixtures/passkey-registration.json`:
//! the option JSON equals what `PasskeyAuth` returned for the same challenge
//! and user, a Node-made `fmt: "none"` response yields the record Node
//! stored, and every attestation and refusal case ends as it did in
//! `verifyRegistrationResponse`, message for message.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_security::passkey::{self, Expected, PasskeyCredential};
use serde_json::{Value, json};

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

    // The stored record signs in: the assertion path reads the key back.
    let stored: PasskeyCredential =
        serde_json::from_value(f["outputs"]["credentialRecord"].clone()).unwrap();
    assert_eq!(stored, record);
}

#[test]
fn every_attestation_and_refusal_case_matches_node() {
    let f = fixture();
    let cases = f["checks"]["cases"].as_array().unwrap();
    assert!(cases.len() >= 25);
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
        assert_eq!(&got, want, "case {name}");
    }
}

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
