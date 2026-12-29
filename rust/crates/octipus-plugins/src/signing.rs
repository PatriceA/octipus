//! Signed plugin packages and registry indexes, byte-compatible with Node's
//! `src/plugins/packages/signature.ts` (docs/PLUGIN-PACKAGES.md#signed-packages).
//!
//! - A package signature (`octipus-plugin.sig`) is Ed25519 over
//!   `octipus-plugin-signature/v1\n<content hash>`, the content hash of the
//!   package source (`marketplace.json` and the signature left out).
//! - A registry index signature (`<index>.sig`) is Ed25519 over
//!   `octipus-registry-index/v1\nsha256:<hex of the exact index bytes>`.
//! - Both files have one canonical form (three keys, two-space indent,
//!   trailing newline); anything else is refused.
//! - Private keys are PKCS#8 PEM, optionally passphrase-encrypted the way
//!   Node/OpenSSL 3 writes them: PBES2, PBKDF2-HMAC-SHA256 (16-byte salt,
//!   2048 iterations), AES-256-CBC. Reading also takes HMAC-SHA1/384/512 and
//!   AES-128/192-CBC, the other PBES2 forms OpenSSL writes.

use std::io::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::pack::{self, MANIFEST_FILE, SIGNATURE_FILE};

const MESSAGE_PREFIX: &str = "octipus-plugin-signature/v1\n";
const REGISTRY_INDEX_PREFIX: &str = "octipus-registry-index/v1\n";
/// Where a registry index's detached signature lives: `<index>.sig`.
pub const REGISTRY_INDEX_SIGNATURE_SUFFIX: &str = ".sig";
/// A signature file larger than this is not one.
pub const MAX_SIGNATURE_BYTES: u64 = 1024;
/// The DER prefix of an Ed25519 `SubjectPublicKeyInfo`; the 32 raw key bytes follow.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
/// The DER prefix of an Ed25519 PKCS#8 v1 key; `04 20` and the 32-byte seed follow.
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const OID_PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const OID_HMAC_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x07];
const OID_HMAC_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x09];
const OID_HMAC_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0a];
const OID_HMAC_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0b];
const OID_AES128_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x02];
const OID_AES192_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x16];
const OID_AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
/// What `keygen --passphrase-file` uses, as Node/OpenSSL 3 does.
const PBKDF2_ITERATIONS: u32 = 2048;
const ENCRYPTED_KEY_HEADER: &str = "-----BEGIN ENCRYPTED PRIVATE KEY-----";
const WRONG_PASSPHRASE: &str =
    "The passphrase does not decrypt the private key (wrong passphrase, or a damaged key file)";

/// A refusal of a key, signature or package, in words for the user.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SignatureError(pub String);

fn err<T>(msg: impl Into<String>) -> Result<T, SignatureError> {
    Err(SignatureError(msg.into()))
}

fn io_err(path: &Path, e: &std::io::Error) -> SignatureError {
    SignatureError(format!("{}: {e}", path.display()))
}

/// The hex sha256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The contents of a signature file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureFile {
    /// `ed25519:<sha256 hex of the raw public key>`.
    pub key_id: String,
    /// Base64 of the 64 signature bytes.
    pub signature: String,
}

/// The one form a signature file may have, byte for byte (Node's `serializeSignature`).
#[must_use]
pub fn serialize_signature(sig: &SignatureFile) -> String {
    format!(
        "{{\n  \"alg\": \"ed25519\",\n  \"keyId\": \"{}\",\n  \"signature\": \"{}\"\n}}\n",
        sig.key_id, sig.signature
    )
}

fn is_key_id(s: &str) -> bool {
    s.strip_prefix("ed25519:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn is_signature_b64(s: &str) -> bool {
    s.len() == 88
        && s.ends_with("==")
        && s[..86]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        && B64.decode(s).is_ok_and(|b| b.len() == 64)
}

/// Parse a signature file, refusing anything but the canonical form.
///
/// # Errors
/// Too large, not JSON, the wrong shape, or not canonical.
pub fn parse_signature_file(text: &str, file_name: &str) -> Result<SignatureFile, SignatureError> {
    if text.len() as u64 > MAX_SIGNATURE_BYTES {
        return err(format!(
            "{file_name} is larger than {MAX_SIGNATURE_BYTES} bytes"
        ));
    }
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return err(format!("{file_name} is not valid JSON"));
    };
    let shape = || {
        SignatureError(format!(
            "{file_name} must be exactly {{ \"alg\": \"ed25519\", \"keyId\": \"ed25519:<64 hex>\", \"signature\": \"<base64 of 64 bytes>\" }}"
        ))
    };
    let obj = parsed.as_object().ok_or_else(shape)?;
    let key_id = obj.get("keyId").and_then(Value::as_str).unwrap_or("");
    let signature = obj.get("signature").and_then(Value::as_str).unwrap_or("");
    if obj.len() != 3
        || obj.get("alg").and_then(Value::as_str) != Some("ed25519")
        || !is_key_id(key_id)
        || !is_signature_b64(signature)
    {
        return Err(shape());
    }
    let file = SignatureFile {
        key_id: key_id.to_owned(),
        signature: signature.to_owned(),
    };
    if serialize_signature(&file) != text {
        return err(format!(
            "{file_name} is not in the canonical form `octi plugin sign` writes; sign it again"
        ));
    }
    Ok(file)
}

// ── DER and PEM ──────────────────────────────────────────────────────────────

/// One DER element at the start of `buf`: its tag, its contents and the rest.
fn tlv(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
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
            .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
        (len, &rest[n..])
    };
    (rest.len() >= len).then(|| (tag, &rest[..len], &rest[len..]))
}

/// The contents of a DER element with tag `want`, and the rest.
fn expect(buf: &[u8], want: u8) -> Option<(&[u8], &[u8])> {
    let (tag, body, rest) = tlv(buf)?;
    (tag == want).then_some((body, rest))
}

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = body.len();
    if len < 0x80 {
        out.push(u8::try_from(len).unwrap_or(0));
    } else {
        let bytes: Vec<u8> = len
            .to_be_bytes()
            .into_iter()
            .skip_while(|b| *b == 0)
            .collect();
        out.push(0x80 | u8::try_from(bytes.len()).unwrap_or(0));
        out.extend(bytes);
    }
    out.extend_from_slice(body);
    out
}

/// The DER inside a PEM block labelled `label`.
fn pem_body(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = text.find(&begin)? + begin.len();
    let stop = start + text[start..].find(&end)?;
    let b64: String = text[start..stop]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    B64.decode(b64).ok()
}

fn pem(label: &str, der: &[u8]) -> String {
    let b64 = B64.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

// ── Keys ─────────────────────────────────────────────────────────────────────

/// The fingerprint a signature names its key by: `ed25519:<sha256 hex of the raw key>`.
#[must_use]
pub fn key_id(public_key: &[u8; 32]) -> String {
    format!("ed25519:{}", sha256_hex(public_key))
}

/// Read a public key given as PEM (SPKI), or as base64 of the raw 32 bytes or of the DER SPKI.
///
/// # Errors
/// Not an Ed25519 public key in one of those forms.
pub fn parse_public_key(text: &str) -> Result<[u8; 32], SignatureError> {
    let trimmed = text.trim();
    let der = if trimmed.starts_with("-----BEGIN") {
        if trimmed.contains("PRIVATE KEY") {
            return err("This is a private key; give the public key");
        }
        let Some(der) = pem_body(trimmed, "PUBLIC KEY") else {
            return err("Not a readable public key: not a PEM public key");
        };
        der
    } else {
        let b64_ok = !trimmed.is_empty()
            && trimmed.trim_end_matches('=').len() + 2 >= trimmed.len()
            && trimmed
                .trim_end_matches('=')
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
        if !b64_ok {
            return err("Not a PEM or base64 public key");
        }
        // Node's Buffer.from(…, 'base64') is lenient about padding.
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(trimmed.trim_end_matches('='))
            .map_err(|_| SignatureError("Not a PEM or base64 public key".into()))?;
        if bytes.len() == 32 {
            [ED25519_SPKI_PREFIX.as_slice(), &bytes].concat()
        } else if bytes.len() == 44 && bytes.starts_with(&ED25519_SPKI_PREFIX) {
            bytes
        } else {
            return err(format!(
                "A base64 public key is the raw 32-byte Ed25519 key or its 44-byte SPKI; this one has {} bytes",
                bytes.len()
            ));
        }
    };
    match der.strip_prefix(ED25519_SPKI_PREFIX.as_slice()) {
        Some(raw) if raw.len() == 32 => Ok(raw.try_into().unwrap_or([0; 32])),
        _ => err("The public key is not an Ed25519 key"),
    }
}

/// An Ed25519 private key (its 32-byte seed).
pub struct SigningKey {
    pair: Ed25519KeyPair,
}

impl SigningKey {
    fn from_seed(seed: &[u8]) -> Result<Self, SignatureError> {
        Ed25519KeyPair::from_seed_unchecked(seed)
            .map(|pair| Self { pair })
            .map_err(|_| SignatureError("The private key is not an Ed25519 key".into()))
    }

    /// The raw public key.
    #[must_use]
    pub fn public_key(&self) -> [u8; 32] {
        self.pair
            .public_key()
            .as_ref()
            .try_into()
            .unwrap_or([0; 32])
    }

    /// The key id of its public key.
    #[must_use]
    pub fn key_id(&self) -> String {
        key_id(&self.public_key())
    }

    pub(crate) fn sign(&self, msg: &[u8]) -> SignatureFile {
        SignatureFile {
            key_id: self.key_id(),
            signature: B64.encode(self.pair.sign(msg).as_ref()),
        }
    }
}

/// Whether a private key file is passphrase-encrypted PKCS#8 PEM.
#[must_use]
pub fn is_encrypted_private_key(pem: &str) -> bool {
    pem.trim_start().starts_with(ENCRYPTED_KEY_HEADER)
}

/// The seed of an unencrypted Ed25519 PKCS#8 (v1, or v2 with the public key).
fn pkcs8_seed(der: &[u8]) -> Option<Vec<u8>> {
    let (body, rest) = expect(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (version, body) = expect(body, 0x02)?;
    if version != [0] && version != [1] {
        return None;
    }
    let (alg, body) = expect(body, 0x30)?;
    let (oid, alg_rest) = expect(alg, 0x06)?;
    if oid != OID_ED25519 || !alg_rest.is_empty() {
        return None;
    }
    let (wrapped, _) = expect(body, 0x04)?;
    let (seed, tail) = expect(wrapped, 0x04)?;
    (seed.len() == 32 && tail.is_empty()).then(|| seed.to_vec())
}

fn cbc_decrypt<C: BlockDecrypt + KeyInit>(key: &[u8], iv: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() || !data.len().is_multiple_of(16) || iv.len() != 16 {
        return None;
    }
    let cipher = C::new_from_slice(key).ok()?;
    let mut prev: [u8; 16] = iv.try_into().ok()?;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        out.extend(block.iter().zip(prev).map(|(a, b)| a ^ b));
        prev.copy_from_slice(chunk);
    }
    let pad = usize::from(*out.last()?);
    if pad == 0
        || pad > 16
        || !out[out.len() - pad..]
            .iter()
            .all(|b| usize::from(*b) == pad)
    {
        return None;
    }
    out.truncate(out.len() - pad);
    Some(out)
}

fn cbc_encrypt(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = aes::Aes256::new(GenericArray::from_slice(key));
    let pad = 16 - data.len() % 16;
    let mut padded = data.to_vec();
    padded.extend(std::iter::repeat_n(u8::try_from(pad).unwrap_or(16), pad));
    let mut prev = *iv;
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        for (b, p) in block.iter_mut().zip(prev) {
            *b ^= p;
        }
        cipher.encrypt_block(&mut block);
        prev.copy_from_slice(&block);
        out.extend_from_slice(&block);
    }
    out
}

/// The PKCS#8 inside a PBES2 `EncryptedPrivateKeyInfo`; `None` when it does not decrypt.
fn decrypt_pkcs8(der: &[u8], passphrase: &str) -> Option<Vec<u8>> {
    let (body, _) = expect(der, 0x30)?;
    let (alg, body) = expect(body, 0x30)?;
    let (data, _) = expect(body, 0x04)?;
    let (oid, alg) = expect(alg, 0x06)?;
    if oid != OID_PBES2 {
        return None;
    }
    let (params, _) = expect(alg, 0x30)?;
    let (kdf, params) = expect(params, 0x30)?;
    let (enc, _) = expect(params, 0x30)?;
    let (kdf_oid, kdf) = expect(kdf, 0x06)?;
    if kdf_oid != OID_PBKDF2 {
        return None;
    }
    let (kdf, _) = expect(kdf, 0x30)?;
    let (salt, kdf) = expect(kdf, 0x04)?;
    let (iter, mut kdf) = expect(kdf, 0x02)?;
    if iter.len() > 4 {
        return None;
    }
    let iterations = NonZeroU32::new(iter.iter().fold(0u32, |a, b| (a << 8) | u32::from(*b)))?;
    let mut key_len = None;
    if let Some((len, rest)) = expect(kdf, 0x02) {
        key_len = Some(len.iter().fold(0usize, |a, b| (a << 8) | usize::from(*b)));
        kdf = rest;
    }
    let prf = match expect(kdf, 0x30) {
        Some((prf, _)) => {
            let (prf_oid, _) = expect(prf, 0x06)?;
            match prf_oid {
                OID_HMAC_SHA1 => ring::pbkdf2::PBKDF2_HMAC_SHA1,
                OID_HMAC_SHA256 => ring::pbkdf2::PBKDF2_HMAC_SHA256,
                OID_HMAC_SHA384 => ring::pbkdf2::PBKDF2_HMAC_SHA384,
                OID_HMAC_SHA512 => ring::pbkdf2::PBKDF2_HMAC_SHA512,
                _ => return None,
            }
        }
        None => ring::pbkdf2::PBKDF2_HMAC_SHA1,
    };
    let (enc_oid, enc) = expect(enc, 0x06)?;
    let (iv, _) = expect(enc, 0x04)?;
    let size = match enc_oid {
        OID_AES128_CBC => 16,
        OID_AES192_CBC => 24,
        OID_AES256_CBC => 32,
        _ => return None,
    };
    if key_len.is_some_and(|l| l != size) {
        return None;
    }
    let mut key = vec![0u8; size];
    ring::pbkdf2::derive(prf, iterations, salt, passphrase.as_bytes(), &mut key);
    match size {
        16 => cbc_decrypt::<aes::Aes128>(&key, iv, data),
        24 => cbc_decrypt::<aes::Aes192>(&key, iv, data),
        _ => cbc_decrypt::<aes::Aes256>(&key, iv, data),
    }
}

/// Read an Ed25519 private key (PKCS#8 PEM), decrypting it with `passphrase`
/// when it is encrypted. Messages never carry the key or the passphrase.
///
/// # Errors
/// An encrypted key without (or with the wrong) passphrase, or not an Ed25519 key.
pub fn read_private_key(pem: &str, passphrase: Option<&str>) -> Result<SigningKey, SignatureError> {
    if is_encrypted_private_key(pem) {
        let Some(pass) = passphrase.filter(|p| !p.is_empty()) else {
            return err("The private key is encrypted; give its passphrase");
        };
        let seed = pem_body(pem, "ENCRYPTED PRIVATE KEY")
            .and_then(|der| decrypt_pkcs8(&der, pass))
            .and_then(|der| pkcs8_seed(&der))
            .ok_or_else(|| SignatureError(WRONG_PASSPHRASE.into()))?;
        return SigningKey::from_seed(&seed);
    }
    let Some(der) = pem_body(pem, "PRIVATE KEY") else {
        return err("Not a readable private key: not a PKCS#8 PEM private key");
    };
    match pkcs8_seed(&der) {
        Some(seed) => SigningKey::from_seed(&seed),
        None => err("The private key is not an Ed25519 key"),
    }
}

/// A new key pair as PEM (private: PKCS#8, encrypted with `passphrase` when
/// given; public: SPKI), with its key id.
///
/// # Errors
/// An empty passphrase, or no system randomness.
pub fn generate_signing_key(
    passphrase: Option<&str>,
) -> Result<(String, String, String), SignatureError> {
    if passphrase == Some("") {
        return err("An empty passphrase encrypts nothing");
    }
    let rng = SystemRandom::new();
    let random = |buf: &mut [u8]| {
        rng.fill(buf)
            .map_err(|_| SignatureError("no system randomness".into()))
    };
    let mut seed = [0u8; 32];
    random(&mut seed)?;
    let key = SigningKey::from_seed(&seed)?;
    let pkcs8 = [ED25519_PKCS8_PREFIX.as_slice(), &seed].concat();
    let private_pem = match passphrase {
        None => pem("PRIVATE KEY", &pkcs8),
        Some(pass) => {
            let (mut salt, mut iv, mut aes_key) = ([0u8; 16], [0u8; 16], [0u8; 32]);
            random(&mut salt)?;
            random(&mut iv)?;
            let iterations = NonZeroU32::new(PBKDF2_ITERATIONS).unwrap_or(NonZeroU32::MIN);
            ring::pbkdf2::derive(
                ring::pbkdf2::PBKDF2_HMAC_SHA256,
                iterations,
                &salt,
                pass.as_bytes(),
                &mut aes_key,
            );
            let kdf = der(
                0x30,
                &[
                    der(0x06, OID_PBKDF2),
                    der(
                        0x30,
                        &[
                            der(0x04, &salt),
                            der(0x02, &PBKDF2_ITERATIONS.to_be_bytes()[2..]),
                            der(
                                0x30,
                                &[der(0x06, OID_HMAC_SHA256), vec![0x05, 0x00]].concat(),
                            ),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            );
            let enc = der(0x30, &[der(0x06, OID_AES256_CBC), der(0x04, &iv)].concat());
            let alg = der(
                0x30,
                &[der(0x06, OID_PBES2), der(0x30, &[kdf, enc].concat())].concat(),
            );
            let data = der(0x04, &cbc_encrypt(&aes_key, &iv, &pkcs8));
            pem("ENCRYPTED PRIVATE KEY", &der(0x30, &[alg, data].concat()))
        }
    };
    let spki = [ED25519_SPKI_PREFIX.as_slice(), &key.public_key()].concat();
    Ok((private_pem, pem("PUBLIC KEY", &spki), key.key_id()))
}

// ── Messages ─────────────────────────────────────────────────────────────────

fn package_message(content_hash: &str) -> Vec<u8> {
    format!("{MESSAGE_PREFIX}{content_hash}").into_bytes()
}

fn index_message(index_bytes: &[u8]) -> Vec<u8> {
    format!("{REGISTRY_INDEX_PREFIX}sha256:{}", sha256_hex(index_bytes)).into_bytes()
}

/// Sign a content hash: the package signature file's contents.
#[must_use]
pub fn sign_content_hash(content_hash: &str, key: &SigningKey) -> SignatureFile {
    key.sign(&package_message(content_hash))
}

/// Sign the exact bytes of a registry index.
#[must_use]
pub fn sign_registry_index(index_bytes: &[u8], key: &SigningKey) -> SignatureFile {
    key.sign(&index_message(index_bytes))
}

fn verify_raw(public_key: &[u8; 32], msg: &[u8], sig: &SignatureFile) -> bool {
    B64.decode(&sig.signature).is_ok_and(|bytes| {
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(msg, &bytes)
            .is_ok()
    })
}

/// Whether `sig` is a valid package signature over `content_hash` by `public_key`.
#[must_use]
pub fn verify_content_hash(content_hash: &str, sig: &SignatureFile, public_key: &[u8; 32]) -> bool {
    verify_raw(public_key, &package_message(content_hash), sig)
}

/// Verify an Ed25519 signature over a skill bundle's canonical content hash.
#[must_use]
pub fn verify_skill_bundle(content_hash: &str, sig: &SignatureFile, public_key: &[u8; 32]) -> bool {
    let message = format!("octipus-skill-bundle-signature/v1\n{content_hash}");
    verify_raw(public_key, message.as_bytes(), sig)
}

/// Whether `sig` is a valid registry index signature over `index_bytes` by `public_key`.
#[must_use]
pub fn verify_registry_index(
    index_bytes: &[u8],
    sig: &SignatureFile,
    public_key: &[u8; 32],
) -> bool {
    verify_raw(public_key, &index_message(index_bytes), sig)
}

// ── Package directories ──────────────────────────────────────────────────────

/// A package source's manifest: its JSON, refusing a missing or unreadable one
/// and one without a string `name` and `version` (what the content hash binds).
///
/// # Errors
/// No manifest, not JSON, or no name and version.
// ponytail: name and version only; the full manifest schema is `validate`'s
// (Node's zod parseManifest is not ported). Port it when hash/sign must refuse
// what install refuses on their own.
pub fn read_source_manifest(dir: &Path) -> Result<Value, SignatureError> {
    let path = dir.join(MANIFEST_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return err(format!("No {MANIFEST_FILE} in {}", dir.display()));
        }
        Err(e) => return Err(io_err(&path, &e)),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| SignatureError(format!("{MANIFEST_FILE} is not valid JSON: {e}")))?;
    for field in ["name", "version"] {
        if !value.get(field).is_some_and(Value::is_string) {
            return err(format!(
                "{MANIFEST_FILE}: {field}: Invalid input: expected string"
            ));
        }
    }
    Ok(value)
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The source content hash of a package directory (tree checked as install
/// does): `(name, version, sha256:<hex>)`.
///
/// # Errors
/// A tree install refuses, or a missing or unreadable manifest.
pub fn source_hash(dir: &Path) -> Result<(String, String, String), SignatureError> {
    let entries = pack::entries(dir).map_err(|e| SignatureError(e.to_string()))?;
    let manifest = read_source_manifest(dir)?;
    let (name, version) = (str_of(&manifest, "name"), str_of(&manifest, "version"));
    let hash = pack::content_hash(&entries, name, version, true);
    Ok((name.to_owned(), version.to_owned(), hash))
}

/// The signature file of a package directory, or `None` when there is none.
///
/// # Errors
/// A link, not a regular file, too large, or not canonical.
pub fn read_signature_file(dir: &Path) -> Result<Option<SignatureFile>, SignatureError> {
    let path = dir.join(SIGNATURE_FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(&path, &e)),
    };
    if meta.file_type().is_symlink() {
        return err(format!("{SIGNATURE_FILE} is a symbolic link"));
    }
    if !meta.is_file() {
        return err(format!("{SIGNATURE_FILE} is not a regular file"));
    }
    if meta.len() > MAX_SIGNATURE_BYTES {
        return err(format!(
            "{SIGNATURE_FILE} is larger than {MAX_SIGNATURE_BYTES} bytes"
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| io_err(&path, &e))?;
    let text = String::from_utf8_lossy(&bytes);
    parse_signature_file(&text, SIGNATURE_FILE).map(Some)
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)?.write_all(bytes)
}

/// Sign a package directory in place, as Node's `signPackage`: the tree is
/// checked and hashed, `octipus-plugin.sig` written through a temporary file
/// in the parent directory (inside the package when the parent is not
/// writable) and a rename. `(content hash, key id, signature file)`.
///
/// # Errors
/// A tree or manifest install refuses, or the signature could not be written.
pub fn sign_package(
    dir: &Path,
    key: &SigningKey,
) -> Result<(String, String, PathBuf), SignatureError> {
    let (_, _, content_hash) = source_hash(dir)?;
    let sig = sign_content_hash(&content_hash, key);
    let file = dir.join(SIGNATURE_FILE);
    match std::fs::symlink_metadata(&file) {
        Ok(m) if !m.is_file() => {
            return err(format!(
                "{} exists and is not a regular file",
                file.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err(&file, &e)),
    }
    let abs = std::path::absolute(dir).map_err(|e| io_err(dir, &e))?;
    let (Some(parent), Some(base)) = (abs.parent(), abs.file_name()) else {
        return err("a filesystem root cannot be signed as a package");
    };
    let mut nonce = [0u8; 6];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| SignatureError("no system randomness".into()))?;
    let suffix = format!("{}-{}", std::process::id(), hex(&nonce));
    let body = serialize_signature(&sig);
    let temp = parent.join(format!(
        ".{}.{SIGNATURE_FILE}.{suffix}",
        base.to_string_lossy()
    ));
    match write_new(&temp, body.as_bytes(), 0o644) {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&temp, &file) {
                let _ = std::fs::remove_file(&temp);
                if e.kind() == std::io::ErrorKind::CrossesDevices {
                    return err(format!(
                        "{} is on another filesystem than its parent directory, where the signature is written first; sign a copy of the package that is not a mount point",
                        dir.display()
                    ));
                }
                return Err(io_err(&file, &e));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // The parent is not writable: write the temporary file inside the package.
            let inside = abs.join(format!(".{SIGNATURE_FILE}.{suffix}"));
            let done = write_new(&inside, body.as_bytes(), 0o644)
                .and_then(|()| std::fs::rename(&inside, &file));
            let _ = std::fs::remove_file(&inside);
            done.map_err(|e| io_err(&file, &e))?;
        }
        Err(e) => return Err(io_err(&temp, &e)),
    }
    Ok((content_hash, sig.key_id, file))
}

/// Sign a registry index file: writes `<file>.sig` beside it.
/// `(signature file, sha256:<hex of the index>, key id)`.
///
/// # Errors
/// The index cannot be read, is not JSON, or the signature cannot be written.
pub fn sign_registry_index_file(
    file: &Path,
    key: &SigningKey,
) -> Result<(PathBuf, String, String), SignatureError> {
    let bytes = std::fs::read(file).map_err(|e| io_err(file, &e))?;
    if serde_json::from_slice::<Value>(&bytes).is_err() {
        return err(format!(
            "{} is not valid JSON; a registry index is {{ \"packages\": [...] }}",
            file.display()
        ));
    }
    let sig = sign_registry_index(&bytes, key);
    write_detached(file, &bytes, sig)
}

/// Write `sig` to `<file>.sig` (0644, replacing one).
/// `(signature file, sha256:<hex of bytes>, key id)`.
pub(crate) fn write_detached(
    file: &Path,
    bytes: &[u8],
    sig: SignatureFile,
) -> Result<(PathBuf, String, String), SignatureError> {
    let mut name = file.as_os_str().to_owned();
    name.push(REGISTRY_INDEX_SIGNATURE_SUFFIX);
    let sig_file = PathBuf::from(name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o644);
    opts.open(&sig_file)
        .and_then(|mut f| f.write_all(serialize_signature(&sig).as_bytes()))
        .map_err(|e| io_err(&sig_file, &e))?;
    Ok((
        sig_file,
        format!("sha256:{}", sha256_hex(bytes)),
        sig.key_id,
    ))
}

/// Write a new key pair to `<prefix>.key` (0600) and `<prefix>.pub` (0644),
/// never over an existing file. `(key id, key file, pub file)`.
///
/// # Errors
/// An empty passphrase, an existing file, or a failed write.
pub fn keygen(
    prefix: &Path,
    passphrase: Option<&str>,
) -> Result<(String, PathBuf, PathBuf), SignatureError> {
    let (private_pem, public_pem, id) = generate_signing_key(passphrase)?;
    let with = |ext: &str| {
        let mut p = prefix.as_os_str().to_owned();
        p.push(ext);
        PathBuf::from(p)
    };
    let (key_file, pub_file) = (with(".key"), with(".pub"));
    write_new(&key_file, private_pem.as_bytes(), 0o600).map_err(|e| io_err(&key_file, &e))?;
    if let Err(e) = write_new(&pub_file, public_pem.as_bytes(), 0o644) {
        // Unlike Node (known issue 47): "No key was written" must hold.
        let _ = std::fs::remove_file(&key_file);
        return Err(io_err(&pub_file, &e));
    }
    Ok((id, key_file, pub_file))
}

// ── Permissions summary ──────────────────────────────────────────────────────

/// The hex sha256 of a file, or null when it cannot be read.
fn file_sha256(path: &Path) -> Value {
    std::fs::read(path).map_or(Value::Null, |b| Value::String(sha256_hex(&b)))
}

/// Node's `uiTreeHash`: hex sha256 over `octipus-plugin-ui/v1` and one line per
/// entry (`file <sha>`, `link <sha of target>`, `special`), or null.
fn ui_tree_hash(dir: &Path) -> Value {
    fn walk(abs: &Path, rel: &str, out: &mut Vec<(String, String)>) -> std::io::Result<()> {
        for item in std::fs::read_dir(abs)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let path = item.path();
            let kind = std::fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                walk(&path, &child, out)?;
            } else if kind.is_file() {
                out.push((
                    child,
                    format!("file {}", sha256_hex(&std::fs::read(&path)?)),
                ));
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path)?;
                out.push((
                    child,
                    format!("link {}", sha256_hex(target.as_os_str().as_encoded_bytes())),
                ));
            } else {
                out.push((child, "special".into()));
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    if walk(dir, "", &mut entries).is_err() {
        return Value::Null;
    }
    entries.sort_by(|a, b| crate::integrity::code_unit_cmp(&a.0, &b.0));
    let mut listing = String::from("octipus-plugin-ui/v1\n");
    for (rel, what) in entries {
        let quoted = serde_json::to_string(&rel).unwrap_or_default();
        listing.push_str(&what);
        listing.push(' ');
        listing.push_str(&quoted);
        listing.push('\n');
    }
    Value::String(sha256_hex(listing.as_bytes()))
}

fn rel_join(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(dir.to_path_buf(), |p, s| p.join(s))
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Sorted strings of an array (code-unit order as Node's sort for these ASCII ids).
fn sorted(v: Option<&Value>) -> Value {
    let mut out: Vec<String> = v
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Value::from(out)
}

fn trimmed(v: &Value, key: &str) -> Value {
    Value::from(str_of(v, key).trim())
}

fn sort_by_key(mut items: Vec<Value>, key: &str) -> Value {
    items.sort_by(|a, b| str_of(a, key).cmp(str_of(b, key)));
    Value::Array(items)
}

/// `{ ..., "input": <input> }` when the item declares an input (null included).
fn with_input(mut obj: serde_json::Map<String, Value>, item: &Value) -> Value {
    if let Some(input) = item.get("input") {
        obj.insert("input".into(), input.clone());
    }
    Value::Object(obj)
}

fn roles_of(obj: &mut serde_json::Map<String, Value>, v: &Value) {
    if let Some(roles) = v.get("roles") {
        obj.insert("roles".into(), sorted(Some(roles)));
    }
}

/// Node's `defaultMaxProtection`.
fn max_protection(m: &Value, pages: usize) -> Value {
    if pages > 0 {
        return Value::from(1);
    }
    if let Some(level) = m.get("maxProtection") {
        return level.clone();
    }
    let host: Vec<&str> = arr(m, "host").iter().filter_map(Value::as_str).collect();
    let leaves = !arr(m, "network").is_empty()
        || ["web:read", "agent:run", "mail:send"]
            .iter()
            .any(|s| host.contains(s));
    Value::from(if leaves { 1 } else { 4 })
}

/// What a package asks for, from its manifest and the prompt / page files in
/// `dir`: Node's `packagePermissions`, key for key and in the same order.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn package_permissions(m: &Value, dir: &Path) -> Value {
    use serde_json::json;
    let mut tools: Vec<Value> = m
        .get("tools")
        .and_then(Value::as_object)
        .map(|t| {
            t.iter()
                .map(|(name, d)| json!({ "name": name, "effect": d.get("effect").cloned().unwrap_or(Value::Null) }))
                .collect()
        })
        .unwrap_or_default();
    tools.sort_by(|a, b| str_of(a, "name").cmp(str_of(b, "name")));
    let count = |e: &str| tools.iter().filter(|t| str_of(t, "effect") == e).count();
    let effects =
        json!({ "read": count("read"), "write": count("write"), "external": count("external") });
    let ui = m.get("ui");
    let pages: Vec<Value> = ui
        .map(|u| arr(u, "pages"))
        .unwrap_or_default()
        .iter()
        .map(|p| json!({ "path": p.get("path"), "title": trimmed(p, "title"), "entry": p.get("entry") }))
        .collect();
    let pages = sort_by_key(pages, "path");
    let page_count = pages.as_array().map_or(0, Vec::len);
    let commands = arr(m, "commands")
        .iter()
        .map(|c| {
            let mut o = serde_json::Map::new();
            o.insert("name".into(), c.get("name").cloned().unwrap_or(Value::Null));
            o.insert("tool".into(), c.get("tool").cloned().unwrap_or(Value::Null));
            with_input(o, c)
        })
        .collect();
    let schedules = arr(m, "schedules")
        .iter()
        .map(|x| {
            let mut o = serde_json::Map::new();
            for k in ["id", "cron", "tool"] {
                o.insert(k.into(), x.get(k).cloned().unwrap_or(Value::Null));
            }
            with_input(o, x)
        })
        .collect();
    let mut events: Vec<Value> = arr(m, "events")
        .iter()
        .map(|e| json!({ "on": e.get("on"), "tool": e.get("tool") }))
        .collect();
    events.sort_by(|a, b| {
        (str_of(a, "on"), str_of(a, "tool")).cmp(&(str_of(b, "on"), str_of(b, "tool")))
    });
    let prompt = m.get("prompt").map_or(Value::Null, |p| {
        let file = str_of(p, "file");
        let mut o = serde_json::Map::new();
        o.insert("file".into(), Value::from(file));
        o.insert("sha256".into(), file_sha256(&rel_join(dir, file)));
        roles_of(&mut o, p);
        Value::Object(o)
    });
    let context = m.get("context").map_or(Value::Null, |c| {
        let mut o = serde_json::Map::new();
        o.insert("tool".into(), c.get("tool").cloned().unwrap_or(Value::Null));
        roles_of(&mut o, c);
        Value::Object(o)
    });
    let mut contributions = serde_json::Map::new();
    contributions.insert("commands".into(), sort_by_key(commands, "name"));
    contributions.insert("schedules".into(), sort_by_key(schedules, "id"));
    contributions.insert("events".into(), Value::Array(events));
    contributions.insert("prompt".into(), prompt);
    contributions.insert("context".into(), context);
    let roles = arr(m, "roles");
    if !roles.is_empty() {
        let roles = roles
            .iter()
            .map(|r| {
                let mut o = serde_json::Map::new();
                o.insert("id".into(), r.get("id").cloned().unwrap_or(Value::Null));
                for k in ["displayName", "description", "lane"] {
                    o.insert(k.into(), trimmed(r, k));
                }
                o.insert("tools".into(), sorted(r.get("tools")));
                if let Some(v) = r.get("coreTools") {
                    o.insert("coreTools".into(), sorted(Some(v)));
                }
                o.insert(
                    "promptSha256".into(),
                    file_sha256(&rel_join(dir, str_of(r, "prompt"))),
                );
                for k in ["spawns", "spawnedBy"] {
                    if let Some(v) = r.get(k) {
                        o.insert(k.into(), sorted(Some(v)));
                    }
                }
                let critical: Vec<Value> = arr(r, "criticalRules")
                    .iter()
                    .map(|s| Value::from(s.as_str().unwrap_or_default().trim()))
                    .collect();
                if !critical.is_empty() {
                    o.insert("criticalRules".into(), Value::Array(critical));
                }
                if r.get("readOnly") == Some(&Value::Bool(true)) {
                    o.insert("readOnly".into(), Value::Bool(true));
                }
                if let Some(limits) = r.get("limits") {
                    let mut l = serde_json::Map::new();
                    for k in ["maxTokens", "maxWallClockMs"] {
                        if let Some(v) = limits.get(k) {
                            l.insert(k.into(), v.clone());
                        }
                    }
                    o.insert("limits".into(), Value::Object(l));
                }
                Value::Object(o)
            })
            .collect();
        contributions.insert("roles".into(), sort_by_key(roles, "id"));
    }
    let ui_summary = if page_count > 0 {
        let ui_dir = ui
            .map(|u| str_of(u, "dir"))
            .filter(|d| !d.is_empty())
            .unwrap_or("ui");
        json!({ "dir": ui_dir, "sha256": ui_tree_hash(&rel_join(dir, ui_dir)) })
    } else {
        Value::Null
    };
    let dashboards = arr(m, "dashboards")
        .iter()
        .map(|d| {
            let widgets: Vec<Value> = arr(d, "widgets")
                .iter()
                .map(|w| {
                    let mut o = serde_json::Map::new();
                    for k in ["id", "type"] {
                        o.insert(k.into(), w.get(k).cloned().unwrap_or(Value::Null));
                    }
                    o.insert("title".into(), trimmed(w, "title"));
                    o.insert("tool".into(), w.get("tool").cloned().unwrap_or(Value::Null));
                    with_input(o, w)
                })
                .collect();
            json!({ "id": d.get("id"), "title": trimmed(d, "title"), "widgets": widgets })
        })
        .collect();
    let store = m.get("store").filter(|s| s.is_object()).map_or(Value::Null, |s| {
        json!({ "quotaBytes": s.get("quotaBytes").cloned().unwrap_or(Value::from(5 * 1024 * 1024)) })
    });
    let key_list = |k: &str| {
        let keys: Vec<Value> = arr(m, k)
            .iter()
            .map(|x| x.get("key").cloned().unwrap_or(Value::Null))
            .collect();
        sorted(Some(&Value::Array(keys)))
    };
    let mut out = serde_json::Map::new();
    out.insert("name".into(), m.get("name").cloned().unwrap_or(Value::Null));
    out.insert(
        "version".into(),
        m.get("version").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "apiVersion".into(),
        m.get("apiVersion").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "runtime".into(),
        m.get("runtime").cloned().unwrap_or(Value::from("package")),
    );
    out.insert("host".into(), sorted(m.get("host")));
    out.insert("network".into(), sorted(m.get("network")));
    out.insert("secrets".into(), key_list("secrets"));
    out.insert("settings".into(), key_list("settings"));
    out.insert("store".into(), store);
    out.insert("tools".into(), Value::Array(tools));
    out.insert("effects".into(), effects);
    out.insert("contributions".into(), Value::Object(contributions));
    out.insert("pages".into(), pages);
    out.insert("ui".into(), ui_summary);
    out.insert("dashboards".into(), sort_by_key(dashboards, "id"));
    out.insert(
        "trustedInput".into(),
        Value::Bool(m.get("model").and_then(|x| x.get("trustedInput")) == Some(&Value::Bool(true))),
    );
    out.insert("maxProtection".into(), max_protection(m, page_count));
    let companions = arr(m, "companions");
    if !companions.is_empty() {
        let items = companions
            .iter()
            .map(|c| {
                let mut o = serde_json::Map::new();
                for k in [
                    "id",
                    "title",
                    "description",
                    "optional",
                    "runsOn",
                    "platforms",
                    "requirements",
                    "dataAccess",
                    "privileges",
                    "installation",
                    "bundle",
                    "guide",
                ] {
                    let v = match c.get(k) {
                        Some(Value::String(s)) if !matches!(k, "id" | "bundle" | "guide") => {
                            Value::from(s.trim())
                        }
                        Some(Value::Array(a)) if matches!(k, "requirements" | "dataAccess") => a
                            .iter()
                            .map(|s| Value::from(s.as_str().unwrap_or_default().trim()))
                            .collect(),
                        Some(v) => v.clone(),
                        None => continue,
                    };
                    o.insert(k.into(), v);
                }
                Value::Object(o)
            })
            .collect();
        out.insert("companions".into(), sort_by_key(items, "id"));
    }
    let providers = arr(m, "providers");
    if !providers.is_empty() {
        let items = providers
            .iter()
            .map(|p| {
                let ids: Vec<Value> = arr(p, "models")
                    .iter()
                    .filter_map(|x| x.get("id").cloned())
                    .collect();
                json!({
                    "id": p.get("id"),
                    "tool": p.get("tool"),
                    "models": sorted(Some(&Value::Array(ids))),
                })
            })
            .collect();
        out.insert("providers".into(), sort_by_key(items, "id"));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_tree_hash_sorts_paths_in_code_unit_order_like_node() {
        let dir = crate::integrity::tests::unicode_tree();
        assert_eq!(
            ui_tree_hash(dir.path()),
            "1a595b1270a0a69dda52883cdca9d73da199928743833bad478f64f241ec38d6"
        );
    }

    #[test]
    fn der_lengths_round_trip() {
        let long = der(0x04, &[7u8; 300]);
        assert_eq!(&long[..4], &[0x04, 0x82, 0x01, 0x2c]);
        let (tag, body, rest) = tlv(&long).unwrap();
        assert_eq!((tag, body.len(), rest.len()), (0x04, 300, 0));
    }

    #[test]
    fn encrypted_key_round_trips_and_refuses_a_wrong_passphrase() {
        let (pem, public, id) = generate_signing_key(Some("pw")).unwrap();
        assert!(is_encrypted_private_key(&pem));
        let key = read_private_key(&pem, Some("pw")).unwrap();
        assert_eq!(key.key_id(), id);
        assert_eq!(key_id(&parse_public_key(&public).unwrap()), id);
        assert_eq!(
            read_private_key(&pem, Some("nope")).err().unwrap().0,
            WRONG_PASSPHRASE
        );
        assert!(read_private_key(&pem, None).is_err());
        assert!(generate_signing_key(Some("")).is_err());
    }

    #[test]
    fn signature_file_is_canonical_only() {
        let (pem, _, _) = generate_signing_key(None).unwrap();
        let sig = sign_content_hash("sha256:00", &read_private_key(&pem, None).unwrap());
        let text = serialize_signature(&sig);
        assert_eq!(parse_signature_file(&text, "x").unwrap(), sig);
        assert!(parse_signature_file(&text.replace("\n  ", "\n "), "x").is_err());
        assert!(parse_signature_file(text.trim_end(), "x").is_err());
    }
}
