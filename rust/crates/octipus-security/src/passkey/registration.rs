//! Passkey registration: `verifyRegistrationResponse` of
//! `@simplewebauthn/server` 14.1 for the attestation formats `none` and
//! `packed` (self attestation and `x5c`), the credential record
//! `PasskeyAuth.verifyRegistration` stores, and the option JSON of
//! `generateRegistrationOptions` / `generateAuthenticationOptions` as
//! `src/security/auth/passkey.ts` calls them.
//!
//! Node passes no metadata service and no root certificates for `packed`, so
//! an `x5c` chain is never path-validated there; neither is it here. The
//! formats `fido-u2f`, `android-key`, `android-safetynet`, `tpm` and `apple`
//! are refused (Node verifies them). Browsers send `none` for the
//! `attestation: "none"` Node asks for, so these do not reach the server in
//! practice.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as Cbor;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    CoseKey, Expected, PResult, PasskeyCredential, PasskeyError, backup_flags, decode_base64url,
    der_next, der_take, fail, is_base64url, is_cose_alg, js_string, parse_authenticator_data,
    truthy,
};
use crate::crypto::node_base64_decode;

/// `getDefaultSupportedAlgorithmIDs()` on a runtime whose `WebCrypto`
/// supports ML-DSA-44 (Node 26 does): ML-DSA-44, `EdDSA`, ES256, RS256.
/// Registration accepts an ML-DSA key with attestation `none`; signing in
/// with one is refused here (ring has no ML-DSA).
pub const SUPPORTED_ALGORITHM_IDS: [i64; 4] = [-48, -8, -7, -257];

/// `registrationInfo` of a verified registration, the part Octipus reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationInfo {
    pub fmt: String,
    /// `convertAAGUIDToString`: `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
    pub aaguid: String,
    /// Base64url without padding.
    pub credential_id: String,
    /// The `COSE_Key` as the library re-encodes it.
    pub public_key: Vec<u8>,
    pub counter: u32,
    pub user_verified: bool,
    /// `singleDevice` or `multiDevice`.
    pub credential_device_type: &'static str,
    pub credential_backed_up: bool,
    pub origin: String,
    pub rp_id: String,
}

/// `{ verified: false }` carries no info, as in the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationVerification {
    pub verified: bool,
    pub info: Option<RegistrationInfo>,
}

impl PasskeyCredential {
    /// The record `PasskeyAuth.verifyRegistration` appends to
    /// `users.passkey_credentials`: transports come from the browser's
    /// response as posted.
    #[must_use]
    pub fn registered(
        info: &RegistrationInfo,
        response: &Value,
        device_name: Option<String>,
        created_at: String,
    ) -> Self {
        Self {
            id: info.credential_id.clone(),
            public_key: base64::engine::general_purpose::STANDARD.encode(&info.public_key),
            counter: u64::from(info.counter),
            // ponytail: Node stores whatever array the browser sent; a
            // transports value that is not a list of strings is dropped here.
            transports: serde_json::from_value(response["response"]["transports"].clone()).ok(),
            device_name,
            created_at,
        }
    }
}

/// `verifyRegistrationResponse` with the library defaults Node keeps:
/// user presence and verification required, [`SUPPORTED_ALGORITHM_IDS`].
/// `now_ms` is the clock an `x5c` certificate's validity is checked against.
///
/// # Errors
/// [`PasskeyError`] with the library's message wherever it throws: wrong
/// type, challenge, origin or RP id, missing user presence/verification or
/// credential data, an unexpected key algorithm, a bad attestation
/// statement, or a refused attestation format.
#[allow(clippy::too_many_lines)] // one check after another, in the library's order
pub fn verify_registration(
    response: &Value,
    expected: &Expected<'_>,
    now_ms: i64,
) -> PResult<RegistrationVerification> {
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
    let attestation = &response["response"];
    let Some(client_data_b64) = attestation["clientDataJSON"].as_str() else {
        return fail("Credential response clientDataJSON was not a string");
    };
    let client_data_bytes = node_base64_decode(client_data_b64);
    let client_data: Value = serde_json::from_str(&String::from_utf8_lossy(&client_data_bytes))
        .or_else(|e| fail(format!("clientDataJSON: {e}")))?;
    if client_data["type"].as_str() != Some("webauthn.create") {
        return fail(format!(
            "Unexpected registration response type: {}",
            js_string(&client_data["type"])
        ));
    }
    if client_data["challenge"].as_str() != Some(expected.challenge) {
        return fail(format!(
            "Unexpected registration response challenge \"{}\", expected \"{}\"",
            js_string(&client_data["challenge"]),
            expected.challenge
        ));
    }
    let origin = client_data["origin"].as_str();
    if origin != Some(expected.origin) {
        return fail(format!(
            "Unexpected response origin \"{}\", expected one of: {}",
            js_string(&client_data["origin"]),
            expected.origin
        ));
    }
    let token_binding = &client_data["tokenBinding"];
    if truthy(token_binding) {
        if !token_binding.is_object() && !token_binding.is_array() {
            return fail(format!(
                "Unexpected value for TokenBinding \"{}\"",
                js_string(token_binding)
            ));
        }
        if !matches!(
            token_binding["status"].as_str(),
            Some("present" | "supported" | "not-supported")
        ) {
            return fail(format!(
                "Unexpected tokenBinding.status value of \"{}\"",
                js_string(&token_binding["status"])
            ));
        }
    }

    let Some(attestation_b64) = attestation["attestationObject"].as_str() else {
        return fail("Credential response attestationObject was not a string");
    };
    let Ok(Cbor::Map(object)) =
        ciborium::from_reader::<Cbor, _>(decode_base64url(attestation_b64).as_slice())
    else {
        return fail("Attestation object was not a CBOR map");
    };
    let fmt = map_get(&object, "fmt");
    let Some(auth_data) = map_get(&object, "authData").and_then(Cbor::as_bytes) else {
        return fail("Attestation object authData was not a byte string");
    };
    let att_stmt = map_get(&object, "attStmt");

    let parsed = parse_authenticator_data(auth_data)?;
    if parsed.rp_id_hash != Sha256::digest(expected.rp_id.as_bytes()).as_slice() {
        return fail("Unexpected RP ID hash");
    }
    if !parsed.flags.up {
        return fail("User presence was required, but user was not present");
    }
    if expected.require_user_verification && !parsed.flags.uv {
        return fail("User verification was required, but user could not be verified");
    }
    let (Some(credential_id), Some(public_key), Some(aaguid)) = (
        &parsed.credential_id,
        &parsed.credential_public_key,
        &parsed.aaguid,
    ) else {
        // All three come with the AT flag; without it the first check fails.
        return fail("No credential ID was provided by authenticator");
    };
    let key = CoseKey::decode(public_key)?;
    let Some(alg) = key.int(3) else {
        return fail("Credential public key was missing numeric alg");
    };
    if !SUPPORTED_ALGORITHM_IDS.contains(&alg) {
        let supported: Vec<String> = SUPPORTED_ALGORITHM_IDS
            .iter()
            .map(ToString::to_string)
            .collect();
        return fail(format!(
            "Unexpected public key alg \"{alg}\", expected one of \"{}\"",
            supported.join(", ")
        ));
    }

    let mut signed = auth_data.clone();
    signed.extend_from_slice(&Sha256::digest(&client_data_bytes));
    let fmt_name = fmt.map_or_else(|| "undefined".to_owned(), cbor_string);
    let verified = match fmt_name.as_str() {
        "none" => match att_stmt {
            None => return fail("Cannot read properties of undefined (reading 'size')"),
            Some(Cbor::Null) => return fail("Cannot read properties of null (reading 'size')"),
            Some(Cbor::Map(entries)) if !entries.is_empty() => {
                return fail("None attestation had unexpected attestation statement");
            }
            // Only a CBOR map has a `size`; anything else passes, as in Node.
            Some(_) => true,
        },
        "packed" => verify_packed(att_stmt, &signed, &key, aaguid, now_ms)?,
        "fido-u2f" | "android-safetynet" | "android-key" | "tpm" | "apple" => {
            return fail(format!(
                "Attestation format {fmt_name} is not supported by this server"
            ));
        }
        _ => return fail(format!("Unsupported Attestation Format: {fmt_name}")),
    };
    if !verified {
        return Ok(RegistrationVerification {
            verified: false,
            info: None,
        });
    }
    let (credential_device_type, credential_backed_up) = backup_flags(parsed.flags)?;
    Ok(RegistrationVerification {
        verified: true,
        info: Some(RegistrationInfo {
            fmt: fmt_name,
            aaguid: aaguid_string(aaguid),
            credential_id: URL_SAFE_NO_PAD.encode(credential_id),
            public_key: public_key.clone(),
            counter: parsed.counter,
            user_verified: parsed.flags.uv,
            credential_device_type,
            credential_backed_up,
            origin: origin.unwrap_or_default().to_owned(),
            rp_id: expected.rp_id.to_owned(),
        }),
    })
}

/// `verifyAttestationPacked`. Without `x5c` the credential key itself signs
/// (self attestation); with it the leaf certificate's key does.
fn verify_packed(
    att_stmt: Option<&Cbor>,
    signed: &[u8],
    credential_key: &CoseKey,
    aaguid: &[u8],
    now_ms: i64,
) -> PResult<bool> {
    let stmt = match att_stmt {
        Some(Cbor::Map(stmt)) => stmt,
        None => return fail("Cannot read properties of undefined (reading 'get')"),
        Some(Cbor::Null) => return fail("Cannot read properties of null (reading 'get')"),
        Some(_) => return fail("attStmt.get is not a function"),
    };
    let Some(sig) = map_get(stmt, "sig").and_then(Cbor::as_bytes) else {
        return fail("No attestation signature provided in attestation statement (Packed)");
    };
    let alg = map_get(stmt, "alg").map(cbor_int);
    let Some(alg) = alg.filter(|a| *a != Some(0)) else {
        return fail("Attestation statement did not contain alg (Packed)");
    };
    let Some(alg) = alg.filter(|a| is_cose_alg(*a)) else {
        let shown = map_get(stmt, "alg").map_or_else(String::new, cbor_string);
        return fail(format!(
            "Attestation statement contained invalid alg {shown} (Packed)"
        ));
    };
    let Some(x5c) = map_get(stmt, "x5c") else {
        return credential_key.verify(sig, signed, Some(alg));
    };
    let Some(leaf) = x5c
        .as_array()
        .and_then(|a| a.first())
        .and_then(Cbor::as_bytes)
    else {
        return fail("Attestation certificate could not be parsed (Packed|Full)");
    };
    let cert = Certificate::parse(leaf).ok_or_else(|| {
        PasskeyError("Attestation certificate could not be parsed (Packed|Full)".into())
    })?;
    if cert.subject("OU") != Some("Authenticator Attestation") {
        return fail("Certificate OU was not \"Authenticator Attestation\" (Packed|Full)");
    }
    if cert.subject("CN").is_none_or(str::is_empty) {
        return fail("Certificate CN was empty (Packed|Full)");
    }
    if cert.subject("O").is_none_or(str::is_empty) {
        return fail("Certificate O was empty (Packed|Full)");
    }
    if cert
        .subject("C")
        .is_none_or(|c| c.encode_utf16().count() != 2)
    {
        return fail("Certificate C was not two-character ISO 3166 code (Packed|Full)");
    }
    if cert.ca {
        return fail("Certificate basic constraints CA was not `false` (Packed|Full)");
    }
    if cert.version != 2 {
        return fail("Certificate version was not `3` (ASN.1 value of 2) (Packed|Full)");
    }
    if cert.not_before > now_ms {
        return fail(format!(
            "Certificate not good before \"{}\" (Packed|Full)",
            js_date_string(cert.not_before)
        ));
    }
    if cert.not_after < now_ms {
        return fail(format!(
            "Certificate not good after \"{}\" (Packed|Full)",
            js_date_string(cert.not_after)
        ));
    }
    if let Some(ext) = cert.aaguid_extension
        && ext != aaguid
    {
        return fail(format!(
            "Certificate extension id-fido-gen-ce-aaguid (1.3.6.1.4.1.45724.1.1.4) value of \"{}\" was present but not equal to attestation statement AAGUID value of \"{}\" (Packed|Full)",
            hex(ext),
            hex(aaguid)
        ));
    }
    cert.cose_key()?.verify(sig, signed, Some(alg))
}

/// The fields of an X.509 certificate the packed checks read
/// (`getCertificateInfo`, `validateExtFIDOGenCEAAGUID`,
/// `convertX509PublicKeyToCOSE`).
struct Certificate<'a> {
    /// `tbsCertificate.version`: 2 for v3, 0 when absent.
    version: i64,
    /// First attribute of each RDN, in order (later ones win, as in Node).
    subject: Vec<(&'a [u8], String)>,
    ca: bool,
    not_before: i64,
    not_after: i64,
    aaguid_extension: Option<&'a [u8]>,
    key_algorithm: &'a [u8],
    key_parameters: Option<&'a [u8]>,
    key: &'a [u8],
}

const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_C: &[u8] = &[0x55, 0x04, 0x06];
const OID_O: &[u8] = &[0x55, 0x04, 0x0a];
const OID_OU: &[u8] = &[0x55, 0x04, 0x0b];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_FIDO_AAGUID: &[u8] = &[
    0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0xe5, 0x1c, 0x01, 0x01, 0x04,
];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

impl<'a> Certificate<'a> {
    fn parse(der: &'a [u8]) -> Option<Self> {
        // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm,
        // signatureValue }: AsnParser.parse refuses it without all three,
        // and an AlgorithmIdentifier without its algorithm OID.
        let algorithm_id = |seq: &'a [u8]| der_take(der_take(seq, 0x30)?.0, 0x06).map(|_| ());
        let (cert, _) = der_take(der, 0x30)?;
        let (mut tbs, rest) = der_take(cert, 0x30)?;
        algorithm_id(rest)?;
        let rest = der_take(rest, 0x30)?.1;
        der_take(rest, 0x03)?;
        let mut version = 0;
        if let Some((v, rest)) = der_take(tbs, 0xa0) {
            version = der_int(der_take(v, 0x02)?.0)?;
            tbs = rest;
        }
        let rest = der_take(tbs, 0x02)?.1; // serial
        algorithm_id(rest)?;
        let rest = der_take(rest, 0x30)?.1; // signature algorithm
        let rest = der_take(rest, 0x30)?.1; // issuer
        let (validity, rest) = der_take(rest, 0x30)?;
        let (start_tag, start, after) = der_next(validity)?;
        let (end_tag, end, _) = der_next(after)?;
        let (subject_der, rest) = der_take(rest, 0x30)?;
        let (spki, mut rest) = der_take(rest, 0x30)?;

        let mut subject = Vec::new();
        let mut rdns = subject_der;
        while !rdns.is_empty() {
            let (set, next) = der_take(rdns, 0x31)?;
            rdns = next;
            let (attr, _) = der_take(set, 0x30)?;
            let (oid, value) = der_take(attr, 0x06)?;
            let (tag, text, _) = der_next(value)?;
            subject.push((oid, directory_string(tag, text)));
        }

        let (ca, aaguid_extension) = loop {
            let Some((tag, contents, next)) = der_next(rest) else {
                break (false, None);
            };
            rest = next;
            if tag == 0xa3 {
                break extensions(der_take(contents, 0x30)?.0)?;
            }
        };

        let (algorithm, bits) = der_take(spki, 0x30)?;
        let (key_algorithm, params) = der_take(algorithm, 0x06)?;
        let (bits, _) = der_take(bits, 0x03)?;
        Some(Self {
            version,
            subject,
            ca,
            not_before: der_time(start_tag, start)?,
            not_after: der_time(end_tag, end)?,
            aaguid_extension,
            key_algorithm,
            key_parameters: der_take(params, 0x06).map(|(oid, _)| oid),
            key: bits.get(1..)?, // after the unused-bits byte
        })
    }

    fn subject(&self, name: &str) -> Option<&str> {
        let oid = match name {
            "CN" => OID_CN,
            "C" => OID_C,
            "O" => OID_O,
            _ => OID_OU,
        };
        self.subject
            .iter()
            .rev()
            .find(|(o, _)| *o == oid)
            .map(|(_, v)| v.as_str())
    }

    /// `convertX509PublicKeyToCOSE`: P-256/P-384 or RSA.
    fn cose_key(&self) -> PResult<CoseKey> {
        let int = |i: i64| Cbor::Integer(i.into());
        if self.key_algorithm == OID_EC_PUBLIC_KEY {
            let Some(curve) = self.key_parameters else {
                return fail("Certificate public key was missing parameters (EC2)");
            };
            let (alg, crv) = if curve == OID_P256 {
                (-7, 1)
            } else if curve == OID_P384 {
                (-35, 2)
            } else {
                return fail(format!(
                    "Certificate public key contained unexpected namedCurve {} (EC2)",
                    oid_string(curve)
                ));
            };
            let Some((4, point)) = self.key.split_first() else {
                return fail("TODO: Figure out how to handle public keys in \"compressed form\"");
            };
            let (x, y) = point.split_at(point.len() / 2);
            return Ok(CoseKey(vec![
                (int(1), int(2)),
                (int(3), int(alg)),
                (int(-1), int(crv)),
                (int(-2), Cbor::Bytes(x.to_vec())),
                (int(-3), Cbor::Bytes(y.to_vec())),
            ]));
        }
        if self.key_algorithm == OID_RSA {
            let bad = || PasskeyError("Certificate RSA public key could not be parsed".into());
            let (seq, _) = der_take(self.key, 0x30).ok_or_else(bad)?;
            let (n, rest) = der_take(seq, 0x02).ok_or_else(bad)?;
            let (e, _) = der_take(rest, 0x02).ok_or_else(bad)?;
            // ring refuses the sign byte DER puts in front of a high bit.
            let strip = |b: &[u8]| b[b.iter().take_while(|&&x| x == 0).count()..].to_vec();
            return Ok(CoseKey(vec![
                (int(1), int(3)),
                (int(3), int(-257)),
                (int(-1), Cbor::Bytes(strip(n))),
                (int(-2), Cbor::Bytes(strip(e))),
            ]));
        }
        fail(format!(
            "Certificate public key contained unexpected algorithm ID {}",
            oid_string(self.key_algorithm)
        ))
    }
}

/// `(basicConstraints.cA, id-fido-gen-ce-aaguid)` from the extension list.
fn extensions(mut list: &[u8]) -> Option<(bool, Option<&[u8]>)> {
    let (mut ca, mut aaguid) = (false, None);
    while !list.is_empty() {
        let (ext, next) = der_take(list, 0x30)?;
        list = next;
        let (oid, mut rest) = der_take(ext, 0x06)?;
        if let Some((_, after)) = der_take(rest, 0x01) {
            rest = after; // critical
        }
        let (value, _) = der_take(rest, 0x04)?;
        if oid == OID_BASIC_CONSTRAINTS {
            let (seq, _) = der_take(value, 0x30)?;
            ca = der_take(seq, 0x01).is_some_and(|(b, _)| b.first().is_some_and(|&x| x != 0));
        } else if oid == OID_FIDO_AAGUID {
            aaguid = Some(der_take(value, 0x04)?.0);
        }
    }
    Some((ca, aaguid))
}

fn der_int(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || bytes.len() > 7 {
        return None;
    }
    Some(bytes.iter().fold(0i64, |acc, &b| (acc << 8) | i64::from(b)))
}

/// `UTCTime` (`YYMMDDHHMMSSZ`, years 1950–2049) or `GeneralizedTime`
/// (`YYYYMMDDHHMMSSZ`) as epoch milliseconds.
// ponytail: whole seconds in UTC only, which is what DER requires.
fn der_time(tag: u8, text: &[u8]) -> Option<i64> {
    // DER time uses ASCII digits. Reject invalid scalars before slicing
    // year fields at byte offsets supplied by an untrusted certificate.
    if !text.is_ascii() {
        return None;
    }
    let text = std::str::from_utf8(text).ok()?.strip_suffix('Z')?;
    let (year, rest) = match (tag, text.len()) {
        (0x17, 12) => {
            let yy: i64 = text[..2].parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &text[2..])
        }
        (0x18, 14) => (text[..4].parse().ok()?, &text[4..]),
        _ => return None,
    };
    let field = |i: usize| rest.get(i..i + 2)?.parse::<i64>().ok();
    let (month, day) = (field(0)?, field(2)?);
    let (hour, minute, second) = (field(4)?, field(6)?, field(8)?);
    // days_from_civil (Howard Hinnant).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000)
}

/// `Date.prototype.toString()` in UTC with an English zone name, as Node
/// renders it with `TZ=UTC` and no locale set.
// ponytail: a Node server in another zone or locale words this message
// differently; the instant is the same.
fn js_date_string(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = ms.div_euclid(86_400_000);
    let secs = ms.rem_euclid(86_400_000) / 1000;
    // civil_from_days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)] // both in range
    let (weekday, month_name) = (
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
    );
    format!(
        "{weekday} {month_name} {day:02} {year:04} {:02}:{:02}:{:02} GMT+0000 (Coordinated Universal Time)",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// `AttributeValue.toString()`: the string types as text, anything else as hex.
fn directory_string(tag: u8, bytes: &[u8]) -> String {
    match tag {
        0x0c | 0x13 | 0x16 | 0x14 | 0x1a => String::from_utf8_lossy(bytes).into_owned(),
        0x1e => {
            let units: Vec<u16> = bytes
                .chunks(2)
                .map(|c| u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => hex(bytes),
    }
}

fn oid_string(oid: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut acc = 0u64;
    for &b in oid {
        acc = (acc << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            if parts.is_empty() {
                let first = acc.min(80) / 40;
                parts.push(first.to_string());
                parts.push((acc - first * 40).to_string());
            } else {
                parts.push(acc.to_string());
            }
            acc = 0;
        }
    }
    parts.join(".")
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn aaguid_string(aaguid: &[u8]) -> String {
    let h = hex(aaguid);
    let part = |a: usize, b: usize| h.get(a..b.min(h.len())).unwrap_or_default();
    [
        part(0, 8),
        part(8, 12),
        part(12, 16),
        part(16, 20),
        part(20, 32),
    ]
    .join("-")
}

fn map_get<'m>(map: &'m [(Cbor, Cbor)], key: &str) -> Option<&'m Cbor> {
    map.iter()
        .find(|(k, _)| k.as_text() == Some(key))
        .map(|(_, v)| v)
}

/// A CBOR integer that fits a COSE alg, `None` for anything else.
fn cbor_int(v: &Cbor) -> Option<i64> {
    v.as_integer().and_then(|i| i64::try_from(i).ok())
}

/// Template-literal rendering of a CBOR value, for messages.
fn cbor_string(v: &Cbor) -> String {
    match v {
        Cbor::Text(s) => s.clone(),
        Cbor::Integer(i) => i128::from(*i).to_string(),
        Cbor::Bool(b) => b.to_string(),
        Cbor::Null => "null".to_owned(),
        other => format!("{other:?}"),
    }
}

// ── Option JSON ─────────────────────────────────────────────────────────────

/// `PublicKeyCredentialCreationOptionsJSON`, fields in the library's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationOptions {
    pub challenge: String,
    pub rp: RelyingParty,
    pub user: User,
    pub pub_key_cred_params: Vec<CredentialParameter>,
    pub timeout: u32,
    pub attestation: &'static str,
    pub exclude_credentials: Vec<CredentialDescriptor>,
    pub authenticator_selection: AuthenticatorSelection,
    pub extensions: Extensions,
    pub hints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelyingParty {
    pub name: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialParameter {
    pub alg: i64,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialDescriptor {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transports: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorSelection {
    pub resident_key: &'static str,
    pub user_verification: &'static str,
    pub require_resident_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Extensions {
    pub cred_props: bool,
}

/// `PublicKeyCredentialRequestOptionsJSON`; `extensions` is never set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationOptions {
    pub rp_id: String,
    pub challenge: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_credentials: Option<Vec<CredentialDescriptor>>,
    pub timeout: u32,
    pub user_verification: &'static str,
}

/// `excludeCredentials` / `allowCredentials` from stored credentials.
fn descriptors(
    credentials: &[PasskeyCredential],
    what: &str,
) -> PResult<Vec<CredentialDescriptor>> {
    credentials
        .iter()
        .map(|c| {
            if !is_base64url(&c.id) {
                return fail(format!(
                    "{what} id \"{}\" is not a valid base64url string",
                    c.id
                ));
            }
            Ok(CredentialDescriptor {
                id: c.id.trim_end_matches('=').to_owned(),
                kind: "public-key",
                transports: c.transports.clone(),
            })
        })
        .collect()
}

/// `generateRegistrationOptions` as `PasskeyAuth.generateRegistrationOptions`
/// calls it: user id = the UTF-8 bytes of the Octipus user id, display name =
/// user name, attestation `none`, the user's credentials excluded, resident
/// key and user verification `preferred`. `challenge` is the random bytes
/// (the library draws 32).
///
/// # Errors
/// A stored credential id that is not base64url, with the library's message.
pub fn registration_options(
    rp_name: &str,
    rp_id: &str,
    user_id: &str,
    user_name: &str,
    existing: &[PasskeyCredential],
    challenge: &[u8],
) -> PResult<RegistrationOptions> {
    Ok(RegistrationOptions {
        challenge: URL_SAFE_NO_PAD.encode(challenge),
        rp: RelyingParty {
            name: rp_name.to_owned(),
            id: rp_id.to_owned(),
        },
        user: User {
            id: URL_SAFE_NO_PAD.encode(user_id),
            name: user_name.to_owned(),
            display_name: user_name.to_owned(),
        },
        pub_key_cred_params: SUPPORTED_ALGORITHM_IDS
            .iter()
            .map(|&alg| CredentialParameter {
                alg,
                kind: "public-key",
            })
            .collect(),
        timeout: 60_000,
        attestation: "none",
        exclude_credentials: descriptors(existing, "excludeCredential")?,
        authenticator_selection: AuthenticatorSelection {
            resident_key: "preferred",
            user_verification: "preferred",
            require_resident_key: false,
        },
        extensions: Extensions { cred_props: true },
        hints: Vec::new(),
    })
}

/// `generateAuthenticationOptions` as `PasskeyAuth.generateAuthenticationOptions`
/// calls it. `allow` is the user's credentials, or `None` when no user was
/// named or found (the browser then offers every passkey for the RP).
///
/// # Errors
/// A stored credential id that is not base64url, with the library's message.
pub fn authentication_options(
    rp_id: &str,
    allow: Option<&[PasskeyCredential]>,
    challenge: &[u8],
) -> PResult<AuthenticationOptions> {
    Ok(AuthenticationOptions {
        rp_id: rp_id.to_owned(),
        challenge: URL_SAFE_NO_PAD.encode(challenge),
        allow_credentials: allow
            .map(|c| descriptors(c, "allowCredential"))
            .transpose()?,
        timeout: 60_000,
        user_verification: "preferred",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_time_matches_epoch() {
        assert_eq!(der_time(0x17, b"700101000000Z"), Some(0));
        assert_eq!(der_time(0x18, b"20260601000000Z"), Some(1_780_272_000_000));
        assert_eq!(der_time(0x17, b"491231235959Z"), Some(2_524_607_999_000));
        assert_eq!(der_time(0x17, b"2606010000Z"), None);
    }

    #[test]
    fn js_date_strings() {
        assert_eq!(
            js_date_string(0),
            "Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)"
        );
        assert_eq!(
            js_date_string(1_772_323_200_000),
            "Sun Mar 01 2026 00:00:00 GMT+0000 (Coordinated Universal Time)"
        );
        assert_eq!(
            js_date_string(951_825_599_000),
            "Tue Feb 29 2000 11:59:59 GMT+0000 (Coordinated Universal Time)"
        );
    }

    #[test]
    fn oid_and_aaguid_strings() {
        assert_eq!(oid_string(OID_FIDO_AAGUID), "1.3.6.1.4.1.45724.1.1.4");
        assert_eq!(oid_string(OID_P384), "1.3.132.0.34");
        assert_eq!(
            aaguid_string(&[
                0xad, 0xce, 0, 2, 0x35, 0xbc, 0xc6, 0x0a, 0x64, 0x8b, 0x0b, 0x25, 0xf1, 0xf0, 0x55,
                0x03
            ]),
            "adce0002-35bc-c60a-648b-0b25f1f05503"
        );
    }
}
