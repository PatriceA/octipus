//! Port of `src/utils/crypto.ts`: AES-256-GCM with base64 fields, scrypt
//! password encryption, the HKDF data-encryption key, hashing and random
//! tokens.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::{DecodePaddingMode, general_purpose};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{Result, SecurityError};

const IV_LENGTH: usize = 12;
const AUTH_TAG_LENGTH: usize = 16;
const SALT_LENGTH: usize = 32;

/// A 256-bit symmetric key. `Debug` is redacted.
#[derive(Clone)]
pub struct Key(pub(crate) [u8; 32]);

impl Key {
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(<redacted>)")
    }
}

/// `EncryptedData` of the Node code: every field standard, padded base64.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedData {
    pub ciphertext: String,
    pub iv: String,
    pub auth_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub salt: Option<String>,
}

impl std::fmt::Debug for EncryptedData {
    // Ciphertext is not secret, but there is no reason to log it either.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EncryptedData(<redacted>)")
    }
}

/// Fill `N` bytes from the operating system's random source.
///
/// # Errors
/// [`SecurityError::Random`] when the OS source fails.
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|_| SecurityError::Random)?;
    Ok(buf)
}

/// AES-256-GCM over the UTF-8 bytes of `data` with a fresh 12-byte IV.
///
/// # Errors
/// [`SecurityError::Random`] when no IV can be drawn.
pub fn encrypt(data: &str, key: &Key) -> Result<EncryptedData> {
    let iv: [u8; IV_LENGTH] = random_bytes()?;
    encrypt_with_iv(data, key, &iv)
}

pub(crate) fn encrypt_with_iv(
    data: &str,
    key: &Key,
    iv: &[u8; IV_LENGTH],
) -> Result<EncryptedData> {
    let cipher = Aes256Gcm::new((&key.0).into());
    let mut sealed = cipher
        .encrypt(Nonce::from_slice(iv), data.as_bytes())
        .map_err(|_| SecurityError::Decrypt)?;
    let tag = sealed.split_off(sealed.len() - AUTH_TAG_LENGTH);
    Ok(EncryptedData {
        ciphertext: STANDARD.encode(&sealed),
        iv: STANDARD.encode(iv),
        auth_tag: STANDARD.encode(&tag),
        salt: None,
    })
}

/// Inverse of [`encrypt`]. Invalid UTF-8 in the plaintext becomes U+FFFD, as
/// Node's `decipher.update(…, 'utf8')` does.
///
/// # Errors
/// [`SecurityError::Decrypt`] on a wrong key, tampered data or an IV that is
/// not 12 bytes.
// ponytail: Node accepts any GCM IV length; every row Node writes has 12 bytes,
// so other lengths are refused here instead of hashed into a counter block.
pub fn decrypt(encrypted: &EncryptedData, key: &Key) -> Result<String> {
    let iv = node_base64_decode(&encrypted.iv);
    let tag = node_base64_decode(&encrypted.auth_tag);
    if iv.len() != IV_LENGTH || tag.len() != AUTH_TAG_LENGTH {
        return Err(SecurityError::Decrypt);
    }
    let mut sealed = node_base64_decode(&encrypted.ciphertext);
    sealed.extend_from_slice(&tag);
    let plain = Aes256Gcm::new((&key.0).into())
        .decrypt(Nonce::from_slice(&iv), sealed.as_slice())
        .map_err(|_| SecurityError::Decrypt)?;
    Ok(String::from_utf8_lossy(&plain).into_owned())
}

/// scrypt(N=16384, r=8, p=1) over `password`, 32-byte key.
fn scrypt_key(password: &str, salt: &[u8]) -> Result<Key> {
    let params = scrypt::Params::new(14, 8, 1, 32)
        .map_err(|_| SecurityError::Invalid("scrypt parameters"))?;
    let mut key = [0u8; 32];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut key)
        .map_err(|_| SecurityError::Invalid("scrypt output length"))?;
    Ok(Key(key))
}

/// `encryptWithPassword`: scrypt key over a fresh 32-byte salt, then
/// AES-256-GCM. The salt travels base64 in [`EncryptedData::salt`].
///
/// # Errors
/// [`SecurityError::Random`] when the OS random source fails.
pub fn encrypt_with_password(data: &str, password: &str) -> Result<EncryptedData> {
    let salt: [u8; SALT_LENGTH] = random_bytes()?;
    let mut out = encrypt(data, &scrypt_key(password, &salt)?)?;
    out.salt = Some(STANDARD.encode(salt));
    Ok(out)
}

/// `decryptWithPassword`.
///
/// # Errors
/// [`SecurityError::Invalid`] without a salt, [`SecurityError::Decrypt`] for
/// a wrong password or tampered data.
pub fn decrypt_with_password(encrypted: &EncryptedData, password: &str) -> Result<String> {
    let salt = encrypted.salt.as_deref().ok_or(SecurityError::Invalid(
        "Salt is required for password-based decryption",
    ))?;
    decrypt(encrypted, &scrypt_key(password, &node_base64_decode(salt))?)
}

/// `deriveDek`: HKDF-SHA256(ikm = master key bytes,
/// salt = `octipus-dek-salt-v2:<id>`, info = `octipus-vault-dek-v2:<scope>:<id>`).
#[must_use]
pub fn derive_dek(master_key: &[u8], scope: &str, id: &str) -> Key {
    hkdf_sha256(
        master_key,
        format!("octipus-dek-salt-v2:{id}").as_bytes(),
        format!("octipus-vault-dek-v2:{scope}:{id}").as_bytes(),
    )
}

pub(crate) fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> Key {
    let mut okm = [0u8; 32];
    // 32 bytes is far below HKDF-SHA256's 8160-byte limit, so expand cannot fail.
    if Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, &mut okm)
        .is_err()
    {
        unreachable!("HKDF-SHA256 output of 32 bytes is always valid");
    }
    Key(okm)
}

/// Lower-case hex SHA-256 of `data` (`sha256` in Node).
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `generateToken(length)`: `length` random bytes as lower-case hex.
///
/// # Errors
/// [`SecurityError::Random`] when the OS random source fails.
pub fn generate_token<const N: usize>() -> Result<String> {
    Ok(hex(&random_bytes::<N>()?))
}

/// `secureCompare`: compares SHA-256 digests, so neither length nor content
/// leaks through timing.
#[must_use]
pub fn secure_compare(a: &str, b: &str) -> bool {
    Sha256::digest(a.as_bytes())
        .ct_eq(&Sha256::digest(b.as_bytes()))
        .into()
}

/// `String.prototype.trim`: JS white space and line terminators. Differs from
/// [`str::trim`] in U+FEFF (trimmed by JS) and U+0085 (kept by JS).
#[must_use]
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone),
);

/// `Buffer.from(s, 'base64')`: accepts both alphabets, skips characters
/// outside them, stops at the first `=`, ignores a dangling sixth bit group.
/// Like Node, each UTF-16 code unit is read as its low byte, so `U+0147`
/// counts as `G` and `U+013D` (or an emoji surrogate) as `=`. Never fails.
#[must_use]
pub fn node_base64_decode(s: &str) -> Vec<u8> {
    let mut clean: String = s
        .encode_utf16()
        .map(|unit| char::from(unit.to_le_bytes()[0]))
        .take_while(|&c| c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c if c.is_ascii_alphanumeric() || c == '+' || c == '/' => Some(c),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    LENIENT.decode(clean).unwrap_or_default()
}

/// Unpadded base64url, as the Node code writes tokens.
#[must_use]
pub fn base64url(bytes: &[u8]) -> String {
    general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_trim_matches_ecmascript_white_space() {
        assert_eq!(js_trim("\u{FEFF} a \u{3000}\n"), "a");
        assert_eq!(js_trim("\u{0085}a\u{0085}"), "\u{0085}a\u{0085}");
        assert_eq!(js_trim("\t\u{2028}a b\u{A0}"), "a b");
    }

    #[test]
    fn node_base64_is_lenient() {
        assert_eq!(node_base64_decode("aGk="), b"hi");
        assert_eq!(node_base64_decode("aGk"), b"hi");
        assert_eq!(node_base64_decode("a G\nk"), b"hi");
        assert_eq!(node_base64_decode("-_8"), node_base64_decode("+/8"));
        assert_eq!(node_base64_decode("aGkx="), b"hi1");
        assert!(node_base64_decode("!!").is_empty());
    }

    #[test]
    fn node_base64_reads_utf16_low_bytes() {
        // Expected bytes captured from Node 26 `Buffer.from(s, 'base64')`.
        for (input, node_hex) in [
            ("a\u{147}k", "6869"),
            ("aG\u{13D}k", "68"),
            ("a\u{120}Gk", "6869"),
            ("aG\u{1F600}k", "68"),
            ("aGk\u{12B}", "68693e"),
            ("\u{C1}aGk", "6869"),
            ("aG\u{100}k", "6869"),
        ] {
            assert_eq!(hex(&node_base64_decode(input)), node_hex, "{input:?}");
        }
    }

    #[test]
    fn key_and_ciphertext_debug_is_redacted() {
        let key = Key([7; 32]);
        assert_eq!(format!("{key:?}"), "Key(<redacted>)");
        let enc = encrypt("top secret", &key).expect("encrypt");
        assert!(!format!("{enc:?}").contains(&enc.ciphertext));
    }

    #[test]
    fn decrypt_refuses_bad_iv_and_tag_lengths() {
        let key = Key([1; 32]);
        let mut enc = encrypt("x", &key).expect("encrypt");
        enc.iv = STANDARD.encode([0u8; 16]);
        assert!(decrypt(&enc, &key).is_err());
        let mut enc = encrypt("x", &key).expect("encrypt");
        enc.auth_tag = STANDARD.encode([0u8; 8]);
        assert!(decrypt(&enc, &key).is_err());
    }
}
