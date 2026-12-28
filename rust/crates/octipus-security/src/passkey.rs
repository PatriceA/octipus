//! Passkey credential records and `WebAuthn` assertion checks, compatible with
//! `src/security/auth/passkey.ts` and `verifyAuthenticationResponse` of
//! `@simplewebauthn/server` 14.1.
//!
//! `users.passkey_credentials` is a JSON array of [`PasskeyCredential`]:
//! the credential id (base64url), the COSE public key (standard base64), the
//! signature counter, transports, device name and creation time.
//!
//! Checks run in the library's order, with its messages. Malformed input
//! throws there and is an `Err` here; a well-formed assertion whose signature
//! does not verify is `Ok` with `verified: false`, which the route turns into
//! `{ error: 'Authentication failed' }`.
//!
//! Replay: the challenge is single-use (the caller deletes it before
//! verifying, as Node does), and a counter that does not increase is refused
//! once either side is non-zero.
//!
//! Registration (`verifyRegistrationResponse`) and the option builders live
//! in [`registration`] and are re-exported here.

mod registration;

pub use registration::{
    AuthenticationOptions, AuthenticatorSelection, CredentialDescriptor, CredentialParameter,
    Extensions, RegistrationInfo, RegistrationOptions, RegistrationVerification, RelyingParty,
    SUPPORTED_ALGORITHM_IDS, User, authentication_options, registration_options,
    verify_registration,
};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as Cbor;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::crypto::node_base64_decode;

/// One entry of `users.passkey_credentials`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyCredential {
    /// Credential id, base64url without padding.
    pub id: String,
    /// `COSE_Key`, standard base64.
    pub public_key: String,
    pub counter: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transports: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub created_at: String,
}

/// What the relying party expects; Node passes its configured
/// `passkeyRpId` / `passkeyOrigin` and the stored challenge.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'a> {
    pub challenge: &'a str,
    pub origin: &'a str,
    pub rp_id: &'a str,
    /// The library default, `true`; Node never overrides it.
    pub require_user_verification: bool,
}

/// `authenticationInfo` of a checked assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticationInfo {
    pub new_counter: u32,
    pub credential_id: String,
    pub user_verified: bool,
    /// `singleDevice` or `multiDevice`.
    pub credential_device_type: &'static str,
    pub credential_backed_up: bool,
    pub origin: String,
    pub rp_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticationVerification {
    pub verified: bool,
    pub info: AuthenticationInfo,
}

/// A refusal the Node library throws, with its message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PasskeyError(pub String);

type PResult<T> = std::result::Result<T, PasskeyError>;

fn fail<T>(msg: impl Into<String>) -> PResult<T> {
    Err(PasskeyError(msg.into()))
}

/// `verifyAuthenticationResponse` for one stored credential. `response` is
/// the `AuthenticationResponseJSON` the browser posted.
///
/// # Errors
/// [`PasskeyError`] with the library's message wherever it throws: wrong
/// type, challenge, origin or RP id, missing user presence/verification,
/// a counter that did not increase, malformed data or an unusable key.
#[allow(clippy::too_many_lines)] // one check after another, in the library's order
pub fn verify_authentication(
    response: &Value,
    expected: &Expected<'_>,
    credential: &PasskeyCredential,
) -> PResult<AuthenticationVerification> {
    let id = &response["id"];
    if !truthy(id) {
        return fail("Missing credential ID");
    }
    if id != &response["rawId"] {
        return fail("Credential ID was not base64url-encoded");
    }
    if response["type"].as_str() != Some("public-key") {
        return fail(format!(
            "Unexpected credential type {}, expected \"public-key\"",
            js_string(&response["type"])
        ));
    }
    let assertion = &response["response"];
    let Some(client_data_b64) = assertion["clientDataJSON"].as_str() else {
        return fail("Credential response clientDataJSON was not a string");
    };
    let client_data_bytes = node_base64_decode(client_data_b64);
    let client_data: Value = serde_json::from_str(&String::from_utf8_lossy(&client_data_bytes))
        .or_else(|e| fail(format!("clientDataJSON: {e}")))?;
    if client_data["type"].as_str() != Some("webauthn.get") {
        return fail(format!(
            "Unexpected authentication response type: {}",
            js_string(&client_data["type"])
        ));
    }
    if client_data["challenge"].as_str() != Some(expected.challenge) {
        return fail(format!(
            "Unexpected authentication response challenge \"{}\", expected \"{}\"",
            js_string(&client_data["challenge"]),
            expected.challenge
        ));
    }
    let top_origin = &client_data["topOrigin"];
    if truthy(top_origin) {
        // Node never passes `expectedTopOrigin`, so any top origin fails.
        return fail(if truthy(&client_data["crossOrigin"]) {
            format!(
                "Detected cross-origin authentication response from top origin of \"{}\", but a value for `expectedTopOrigin` was not specified when calling `verifyAuthenticationResponse()`",
                js_string(top_origin)
            )
        } else {
            format!(
                "Unexpected top origin of \"{}\" within a non-cross-origin authentication response. This error should be reported to the browser vendor as a WebAuthn specification violation with a link to https://w3c.github.io/webauthn/#dom-collectedclientdata-toporigin",
                js_string(top_origin)
            )
        });
    }
    let origin = client_data["origin"].as_str();
    if origin != Some(expected.origin) {
        return fail(format!(
            "Unexpected response origin \"{}\", expected one of: {}",
            js_string(&client_data["origin"]),
            expected.origin
        ));
    }
    let Some(auth_data_b64) = assertion["authenticatorData"]
        .as_str()
        .filter(|s| is_base64url(s))
    else {
        return fail("Credential response authenticatorData was not a base64url string");
    };
    let Some(signature_b64) = assertion["signature"].as_str().filter(|s| is_base64url(s)) else {
        return fail("Credential response signature was not a base64url string");
    };
    if truthy(&assertion["userHandle"]) && !assertion["userHandle"].is_string() {
        return fail("Credential response userHandle was not a string");
    }
    let token_binding = &client_data["tokenBinding"];
    if truthy(token_binding) {
        if !token_binding.is_object() && !token_binding.is_array() {
            return fail("ClientDataJSON tokenBinding was not an object");
        }
        if !matches!(
            token_binding["status"].as_str(),
            Some("present" | "supported" | "notSupported")
        ) {
            return fail(format!(
                "Unexpected tokenBinding status {}",
                js_string(&token_binding["status"])
            ));
        }
    }

    let auth_data = decode_base64url(auth_data_b64);
    let parsed = parse_authenticator_data(&auth_data)?;
    if parsed.rp_id_hash != Sha256::digest(expected.rp_id.as_bytes()).as_slice() {
        return fail("Unexpected RP ID hash");
    }
    if !parsed.flags.up {
        return fail("User not present during authentication");
    }
    if expected.require_user_verification && !parsed.flags.uv {
        return fail("User verification required, but user could not be verified");
    }
    let mut signed = auth_data.clone();
    signed.extend_from_slice(&Sha256::digest(&client_data_bytes));
    let signature = decode_base64url(signature_b64);
    if (parsed.counter > 0 || credential.counter > 0)
        && u64::from(parsed.counter) <= credential.counter
    {
        return fail(format!(
            "Response counter value {} was lower than expected {}",
            parsed.counter, credential.counter
        ));
    }
    let key = CoseKey::decode(&node_base64_decode(&credential.public_key))?;
    if key.int(3).is_none() {
        return fail("Credential public key was missing numeric alg");
    }
    let (credential_device_type, credential_backed_up) = backup_flags(parsed.flags)?;
    let verified = key.verify(&signature, &signed, None)?;
    Ok(AuthenticationVerification {
        verified,
        info: AuthenticationInfo {
            new_counter: parsed.counter,
            credential_id: credential.id.clone(),
            user_verified: parsed.flags.uv,
            credential_device_type,
            credential_backed_up,
            origin: origin.unwrap_or_default().to_owned(),
            rp_id: expected.rp_id.to_owned(),
        },
    })
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // the authenticator flag bits
struct Flags {
    up: bool,
    uv: bool,
    be: bool,
    bs: bool,
}

pub(crate) struct AuthenticatorData {
    rp_id_hash: Vec<u8>,
    flags: Flags,
    counter: u32,
    /// Attested credential data, present when the AT flag is set.
    aaguid: Option<Vec<u8>>,
    credential_id: Option<Vec<u8>>,
    /// The `COSE_Key` decoded and encoded again, as the library keeps it.
    credential_public_key: Option<Vec<u8>>,
}

/// `{1: "OKP", 3: -8, -1: "Ed25519"}` with a map header of three entries
/// although a fourth (`-2`, the key) follows; some early authenticators wrote
/// this, and the library reads it as a four-entry map.
const BAD_EDDSA_CBOR: [u8; 17] = [
    0xa3, 0x01, 0x63, 0x4f, 0x4b, 0x50, 0x03, 0x27, 0x20, 0x67, 0x45, 0x64, 0x32, 0x35, 0x35, 0x31,
    0x39,
];

/// `parseAuthenticatorData`: 37 fixed bytes, optional attested credential
/// data and extensions (one CBOR item each), no leftover bytes.
pub(crate) fn parse_authenticator_data(data: &[u8]) -> PResult<AuthenticatorData> {
    if data.len() < 37 {
        return fail(format!(
            "Authenticator data was {} bytes, expected at least 37 bytes",
            data.len()
        ));
    }
    let f = data[32];
    let flags = Flags {
        up: f & 1 != 0,
        uv: f & (1 << 2) != 0,
        be: f & (1 << 3) != 0,
        bs: f & (1 << 4) != 0,
    };
    let counter = u32::from_be_bytes([data[33], data[34], data[35], data[36]]);
    let mut rest = &data[37..];
    let (mut aaguid, mut credential_id, mut credential_public_key) = (None, None, None);
    if f & (1 << 6) != 0 {
        // aaguid (16) + credential id length (2) + id + COSE key.
        if rest.len() < 18 {
            return fail("Authenticator data attested credential data is truncated");
        }
        let id_len = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
        aaguid = Some(rest[..16].to_vec());
        let id_end = 18 + id_len;
        credential_id = Some(
            rest.get(18..id_end)
                .ok_or_else(|| {
                    PasskeyError("Authenticator data credential ID is truncated".into())
                })?
                .to_vec(),
        );
        rest = &rest[id_end..];
        let key = if rest.starts_with(&BAD_EDDSA_CBOR) {
            let mut patched = rest.to_vec();
            patched[0] = 0xa4;
            reencode_first_cbor(&patched)?
        } else {
            reencode_first_cbor(rest)?
        };
        rest = advance(rest, key.len());
        credential_public_key = Some(key);
    }
    if f & (1 << 7) != 0 {
        let extensions = reencode_first_cbor(rest)?;
        rest = advance(rest, extensions.len());
    }
    if !rest.is_empty() {
        return fail("Leftover bytes detected while parsing authenticator data");
    }
    Ok(AuthenticatorData {
        rp_id_hash: data[..32].to_vec(),
        flags,
        counter,
        aaguid,
        credential_id,
        credential_public_key,
    })
}

/// `isoCBOR.encode(isoCBOR.decodeFirst(bytes))`. The library moves its
/// pointer by the length of this re-encoding, not by the bytes it read, so
/// the callers do too.
fn reencode_first_cbor(mut bytes: &[u8]) -> PResult<Vec<u8>> {
    let item: Cbor = ciborium::from_reader(&mut bytes).or_else(|e| fail(format!("CBOR: {e}")))?;
    let mut out = Vec::new();
    ciborium::into_writer(&item, &mut out).or_else(|e| fail(format!("CBOR: {e}")))?;
    Ok(out)
}

/// `rest[n..]`, or nothing when `n` runs past the end (a pointer beyond the
/// end leaves no leftover bytes in the library either).
fn advance(rest: &[u8], n: usize) -> &[u8] {
    rest.get(n..).unwrap_or_default()
}

/// `parseBackupFlags`.
fn backup_flags(flags: Flags) -> PResult<(&'static str, bool)> {
    if !flags.be && flags.bs {
        return fail(
            "Single-device credential indicated that it was backed up, which should be impossible.",
        );
    }
    Ok((
        if flags.be {
            "multiDevice"
        } else {
            "singleDevice"
        },
        flags.bs,
    ))
}

/// A decoded `COSE_Key` (`isoCBOR.decodeFirst`: trailing bytes are ignored).
struct CoseKey(Vec<(Cbor, Cbor)>);

impl CoseKey {
    fn decode(mut bytes: &[u8]) -> PResult<Self> {
        match ciborium::from_reader::<Cbor, _>(&mut bytes) {
            Ok(Cbor::Map(entries)) => Ok(Self(entries)),
            Ok(_) => fail("Credential public key was not a CBOR map"),
            Err(e) => fail(format!("CBOR: {e}")),
        }
    }

    fn get(&self, label: i64) -> Option<&Cbor> {
        self.0
            .iter()
            .find(|(k, _)| k.as_integer().and_then(|i| i64::try_from(i).ok()) == Some(label))
            .map(|(_, v)| v)
    }

    fn int(&self, label: i64) -> Option<i64> {
        self.get(label)?
            .as_integer()
            .and_then(|i| i64::try_from(i).ok())
    }

    fn bytes(&self, label: i64) -> Option<&[u8]> {
        self.get(label)?
            .as_bytes()
            .map(Vec::as_slice)
            .filter(|b| !b.is_empty())
    }

    /// `isoCrypto.verify`: OKP (Ed25519), EC2 (P-256/P-384) and RSA keys.
    /// `hash_override` is the `shaHashOverride` a packed attestation passes:
    /// its COSE alg picks the hash in place of the key's own alg.
    fn verify(&self, signature: &[u8], data: &[u8], hash_override: Option<i64>) -> PResult<bool> {
        let alg = self.int(3).unwrap_or_default();
        match self.int(1) {
            // OKP
            Some(1) => {
                if !is_cose_alg(alg) {
                    return fail(format!("Public key had invalid alg {alg} (OKP)"));
                }
                let crv = self
                    .int(-1)
                    .ok_or_else(|| PasskeyError("Public key was missing crv (OKP)".into()))?;
                let x = self
                    .bytes(-2)
                    .ok_or_else(|| PasskeyError("Public key was missing x (OKP)".into()))?;
                if crv != 6 {
                    return fail(format!("Unexpected COSE crv value of {crv} (OKP)"));
                }
                Ok(UnparsedPublicKey::new(&signature::ED25519, x)
                    .verify(data, signature)
                    .is_ok())
            }
            // EC2
            Some(2) => {
                let crv = self.int(-1).unwrap_or_default();
                let len = match crv {
                    1 => 32,
                    2 => 48,
                    3 => 66,
                    _ => return fail(format!("unknown COSE curve {crv}")),
                };
                let raw = unwrap_ec2_signature(signature, len)?;
                let (Some(x), Some(y)) = (self.bytes(-2), self.bytes(-3)) else {
                    return fail("Public key was missing x or y (EC2)");
                };
                let mut hash = hash_bits(alg)?;
                if let Some(over) = hash_override {
                    hash = hash_bits(over)?;
                }
                let algorithm: &dyn signature::VerificationAlgorithm = match (crv, hash) {
                    (1, 256) => &signature::ECDSA_P256_SHA256_FIXED,
                    (2, 384) => &signature::ECDSA_P384_SHA384_FIXED,
                    // ponytail: ring has no P-521 and no fixed-width verifier for
                    // mixed curve/hash pairs, which WebCrypto accepts. Add a p521 verifier if
                    // such a key shows up in stored credentials.
                    _ => return fail(format!("Unsupported EC2 key (crv {crv}, alg {alg})")),
                };
                let mut point = Vec::with_capacity(1 + x.len() + y.len());
                point.push(4);
                point.extend_from_slice(x);
                point.extend_from_slice(y);
                Ok(UnparsedPublicKey::new(algorithm, point)
                    .verify(data, &raw)
                    .is_ok())
            }
            // RSA
            Some(3) => {
                if !is_cose_alg(alg) {
                    return fail(format!("Public key had invalid alg {alg} (RSA)"));
                }
                let n = self
                    .bytes(-1)
                    .ok_or_else(|| PasskeyError("Public key was missing n (RSA)".into()))?;
                let e = self
                    .bytes(-2)
                    .ok_or_else(|| PasskeyError("Public key was missing e (RSA)".into()))?;
                let pss = match alg {
                    -257 | -258 | -259 | -65535 => false,
                    -39..=-37 => true,
                    _ => return fail(format!("Unexpected RSA key algorithm {alg}")),
                };
                let hash = hash_bits(hash_override.unwrap_or(alg))?;
                let params: &signature::RsaParameters = match (pss, hash) {
                    (false, 1) => &signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
                    (false, 256) => &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
                    (false, 384) => &signature::RSA_PKCS1_2048_8192_SHA384,
                    (false, 512) => &signature::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY,
                    (true, 256) => &signature::RSA_PSS_2048_8192_SHA256,
                    (true, 384) => &signature::RSA_PSS_2048_8192_SHA384,
                    (true, 512) => &signature::RSA_PSS_2048_8192_SHA512,
                    _ => return fail(format!("Unexpected RSA key algorithm {alg}")),
                };
                Ok(RsaPublicKeyComponents { n, e }
                    .verify(params, data, signature)
                    .is_ok())
            }
            kty => fail(format!(
                "Signature verification with public key of kty {} is not supported by this method",
                kty.map_or_else(|| "undefined".to_owned(), |k| k.to_string())
            )),
        }
    }
}

/// `mapCoseAlgToWebCryptoHashAlgName`, as the digest size in bits (1 for
/// SHA-1).
fn hash_bits(alg: i64) -> PResult<u16> {
    match alg {
        -65535 => Ok(1),
        -7 | -37 | -257 => Ok(256),
        -35 | -38 | -258 => Ok(384),
        -36 | -39 | -259 | -8 => Ok(512),
        _ => fail(format!(
            "Could not map COSE alg value of {alg} to a WebCrypto hash alg name"
        )),
    }
}

fn is_cose_alg(alg: i64) -> bool {
    matches!(
        alg,
        -7 | -8 | -35 | -36 | -37 | -38 | -39 | -47 | -48 | -49 | -50 | -257 | -258 | -259 | -65535
    )
}

/// `unwrapEC2Signature`: DER `SEQUENCE { r INTEGER, s INTEGER }` to the
/// fixed-width `r || s` that `WebCrypto` verifies.
pub(crate) fn unwrap_ec2_signature(der: &[u8], len: usize) -> PResult<Vec<u8>> {
    let bad = || PasskeyError("Invalid EC2 signature encoding".into());
    let body = der_take(der, 0x30).ok_or_else(bad)?.0;
    let (r, rest) = der_take(body, 0x02).ok_or_else(bad)?;
    let (s, _) = der_take(rest, 0x02).ok_or_else(bad)?;
    let mut out = Vec::with_capacity(len * 2);
    for part in [r, s] {
        let part = if part.len() == len + 1 && part[0] == 0 && part[1] & 0x80 != 0 {
            &part[1..]
        } else if part.len() <= len {
            part
        } else {
            return fail(format!(
                "Invalid signature component length {}, expected {len}",
                part.len()
            ));
        };
        out.resize(out.len() + len - part.len(), 0);
        out.extend_from_slice(part);
    }
    Ok(out)
}

/// One DER TLV with the given tag: `(contents, rest)`.
pub(crate) fn der_take(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (t, contents, rest) = der_next(input)?;
    (t == tag).then_some((contents, rest))
}

/// The next DER TLV, whatever its tag: `(tag, contents, rest)`.
pub(crate) fn der_next(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n]
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        (len, &rest[n..])
    };
    (rest.len() >= len).then(|| {
        let (contents, rest) = rest.split_at(len);
        (tag, contents, rest)
    })
}

/// `isoBase64URL.isBase64URL`: padding removed, only the URL alphabet left.
fn is_base64url(s: &str) -> bool {
    s.bytes()
        .filter(|&b| b != b'=')
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn decode_base64url(s: &str) -> Vec<u8> {
    let trimmed: String = s.chars().filter(|&c| c != '=').collect();
    URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .unwrap_or_else(|_| node_base64_decode(s))
}

/// JS truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Template-literal rendering of a JSON value, for messages.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "undefined".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ec2_signature_unwrap_pads_and_strips() {
        // r = 0x00ff.. (33 bytes, sign byte), s = 0x01 (1 byte).
        let mut der = vec![0x30, 38, 0x02, 33, 0x00];
        der.extend([0xff; 32]);
        der.extend([0x02, 1, 0x01]);
        let raw = unwrap_ec2_signature(&der, 32).unwrap();
        assert_eq!(raw.len(), 64);
        assert!(raw[..32].iter().all(|&b| b == 0xff));
        assert_eq!(raw[63], 1);
        assert!(raw[32..63].iter().all(|&b| b == 0));
        assert!(unwrap_ec2_signature(&[0x30, 0], 32).is_err());
    }

    #[test]
    fn backup_flags_follow_the_library() {
        let f = |be, bs| Flags {
            up: true,
            uv: true,
            be,
            bs,
        };
        assert_eq!(
            backup_flags(f(false, false)).unwrap(),
            ("singleDevice", false)
        );
        assert_eq!(backup_flags(f(true, true)).unwrap(), ("multiDevice", true));
        assert!(backup_flags(f(false, true)).is_err());
    }

    #[test]
    fn authenticator_data_length_and_leftovers() {
        assert!(parse_authenticator_data(&[0; 36]).is_err());
        assert!(parse_authenticator_data(&[0; 37]).is_ok());
        assert_eq!(
            parse_authenticator_data(&[0; 38]).err().unwrap().0,
            "Leftover bytes detected while parsing authenticator data"
        );
        let mut with_ext = vec![0; 32];
        with_ext.extend([0x80, 0, 0, 0, 7, 0xa0]); // ED flag + empty CBOR map
        assert_eq!(parse_authenticator_data(&with_ext).unwrap().counter, 7);
    }
}
