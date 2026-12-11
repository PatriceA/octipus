//! TOTP enrolment records and code checks, compatible with
//! `src/security/auth/totp.ts` (otplib 13).
//!
//! `users.totp_secret` holds `iv:authTag:ciphertext` (base64 each) of
//! AES-256-GCM over the JSON `{"secret":…,"backupCodes":[…]}`, keyed by the
//! HKDF DEK of the master key with scope `totp` and id `global`. The secret is
//! RFC 4648 base32 (20 random bytes when generated); codes are HMAC-SHA-1,
//! 6 digits, 30 s period, accepted within ±30 s of the server clock.
//!
//! Like Node, a code is not remembered after use: the same TOTP code verifies
//! again inside its window. Backup codes are single-use: a matched one is
//! removed and the caller must store the re-encrypted record.

use std::fmt::Write as _;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha1::Sha1;

use crate::crypto::{self, EncryptedData, Key};
use crate::{Result, SecurityError};

const PERIOD: u64 = 30;
const DIGITS: usize = 6;
/// otplib `epochTolerance` used by the Node code, in seconds.
const EPOCH_TOLERANCE: u64 = 30;
/// otplib guardrails on the decoded secret length.
const MIN_SECRET_BYTES: usize = 16;
const MAX_SECRET_BYTES: usize = 64;
const BACKUP_CHARSET: &[u8; 36] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// The record key: `deriveDek(MASTER_KEY, 'totp', 'global')`.
#[must_use]
pub fn record_key(master_key: &[u8]) -> Key {
    crypto::derive_dek(master_key, "totp", "global")
}

/// Decrypted content of `users.totp_secret`. Field order matches Node's
/// `JSON.stringify({ secret, backupCodes })`, so the plaintext is identical.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpRecord {
    pub secret: String,
    #[serde(rename = "backupCodes")]
    pub backup_codes: Vec<String>,
}

impl std::fmt::Debug for TotpRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TotpRecord(<redacted>)")
    }
}

/// Outcome of [`TotpRecord::verify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TotpCheck {
    /// A TOTP code inside the ±30 s window.
    Code,
    /// A backup code; it has been removed from the record, which must be
    /// re-encrypted and stored.
    BackupCode,
    Invalid,
}

impl TotpRecord {
    /// A fresh enrolment: `generateSecret()` (20 random bytes, unpadded
    /// base32) and ten 8-character backup codes over `A–Z0–9`.
    ///
    /// # Errors
    /// [`SecurityError::Random`] when the OS random source fails.
    pub fn generate() -> Result<Self> {
        let secret = base32_encode(&crypto::random_bytes::<20>()?);
        Ok(Self {
            secret,
            backup_codes: generate_backup_codes()?,
        })
    }

    /// Decrypt a `users.totp_secret` column value.
    ///
    /// # Errors
    /// [`SecurityError::Decrypt`] for a wrong key, tampered data or a value
    /// that is not `iv:authTag:ciphertext`; [`SecurityError::Invalid`] when
    /// the plaintext is not the record JSON.
    pub fn decrypt(column: &str, key: &Key) -> Result<Self> {
        // JS `const [iv, authTag, ciphertext] = value.split(':')`: extra
        // parts are ignored, a missing one makes `Buffer.from` throw.
        let mut parts = column.split(':');
        let (Some(iv), Some(auth_tag), Some(ciphertext)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(SecurityError::Decrypt);
        };
        let plain = crypto::decrypt(
            &EncryptedData {
                ciphertext: ciphertext.to_owned(),
                iv: iv.to_owned(),
                auth_tag: auth_tag.to_owned(),
                salt: None,
            },
            key,
        )?;
        serde_json::from_str(&plain).map_err(|_| SecurityError::Invalid("invalid TOTP record"))
    }

    /// Encrypt for `users.totp_secret` with a fresh IV.
    ///
    /// # Errors
    /// [`SecurityError::Random`] when no IV can be drawn.
    pub fn encrypt(&self, key: &Key) -> Result<String> {
        let json =
            serde_json::to_string(self).map_err(|_| SecurityError::Invalid("TOTP record"))?;
        let enc = crypto::encrypt(&json, key)?;
        Ok(format!("{}:{}:{}", enc.iv, enc.auth_tag, enc.ciphertext))
    }

    /// `TOTPAuth.verify`: the TOTP code first, then a backup code
    /// (case-insensitive), which is consumed. `now` is Unix seconds.
    pub fn verify(&mut self, code: &str, now: u64) -> TotpCheck {
        if verify_code(&self.secret, code, now) {
            return TotpCheck::Code;
        }
        let upper = code.to_uppercase();
        match self.backup_codes.iter().position(|c| *c == upper) {
            Some(i) => {
                self.backup_codes.remove(i);
                TotpCheck::BackupCode
            }
            None => TotpCheck::Invalid,
        }
    }

    /// `TOTPAuth.regenerateBackupCodes` after the caller checked the code.
    ///
    /// # Errors
    /// [`SecurityError::Random`] when the OS random source fails.
    pub fn regenerate_backup_codes(&mut self) -> Result<&[String]> {
        self.backup_codes = generate_backup_codes()?;
        Ok(&self.backup_codes)
    }
}

/// `isValidTotpToken`: otplib `verify` with `epochTolerance: 30`. Anything
/// otplib would throw on (a token that is not exactly six ASCII digits, a
/// secret that is not base32 or decodes outside 16–64 bytes) is `false`.
#[must_use]
pub fn verify_code(secret: &str, token: &str, now: u64) -> bool {
    if token.len() != DIGITS || !token.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(key) = base32_decode(secret) else {
        return false;
    };
    if !(MIN_SECRET_BYTES..=MAX_SECRET_BYTES).contains(&key.len()) {
        return false;
    }
    let min = now.saturating_sub(EPOCH_TOLERANCE) / PERIOD;
    let max = now.saturating_add(EPOCH_TOLERANCE) / PERIOD;
    // Every step is computed (no early exit), like otplib's loop with a
    // constant-time comparison.
    (min..=max).fold(false, |ok, counter| {
        let code = hotp(&key, counter);
        ok | bool::from(subtle::ConstantTimeEq::ct_eq(
            code.as_bytes(),
            token.as_bytes(),
        ))
    })
}

/// The TOTP code for `secret` at Unix time `epoch`, or `None` for a secret
/// otplib refuses.
#[must_use]
pub fn generate_code(secret: &str, epoch: u64) -> Option<String> {
    let key = base32_decode(secret)?;
    (MIN_SECRET_BYTES..=MAX_SECRET_BYTES)
        .contains(&key.len())
        .then(|| hotp(&key, epoch / PERIOD))
}

/// `generateURI({ issuer, label, secret })` from otplib: label `issuer:label`
/// with each `:`-separated part `encodeURIComponent`-ed; SHA-1, 6 digits and
/// 30 s are defaults and therefore omitted.
#[must_use]
pub fn otpauth_url(issuer: &str, label: &str, secret: &str) -> String {
    let full = if issuer.is_empty() {
        label.to_owned()
    } else {
        format!("{issuer}:{label}")
    };
    let label = full
        .split(':')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join(":");
    let mut params = Vec::new();
    if !secret.is_empty() {
        params.push(format!("secret={}", encode_uri_component(secret)));
    }
    if !issuer.is_empty() {
        params.push(format!("issuer={}", encode_uri_component(issuer)));
    }
    format!("otpauth://totp/{label}?{}", params.join("&"))
}

fn hotp(key: &[u8], counter: u64) -> String {
    let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(key) else {
        return String::new();
    };
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let bin = u32::from_be_bytes([
        digest[offset] & 0x7f,
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]);
    format!("{:06}", bin % 1_000_000)
}

fn generate_backup_codes() -> Result<Vec<String>> {
    (0..10)
        .map(|_| {
            (0..8)
                .map(|_| Ok(char::from(BACKUP_CHARSET[random_below(36)?])))
                .collect::<Result<String>>()
        })
        .collect()
}

/// Uniform integer in `0..n` by rejection sampling, like `crypto.randomInt`.
fn random_below(n: u32) -> Result<usize> {
    let limit = u32::MAX - u32::MAX % n;
    loop {
        let v = u32::from_be_bytes(crypto::random_bytes::<4>()?);
        if v < limit {
            return usize::try_from(v % n).map_err(|_| SecurityError::Random);
        }
    }
}

fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in bytes {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(BASE32_ALPHABET[((buf >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(
            BASE32_ALPHABET[((buf << (5 - bits)) & 31) as usize],
        ));
    }
    out
}

/// otplib's scure plugin: upper-case, pad to a multiple of 8 with `=`, then
/// strict RFC 4648 (no stray padding, no non-zero trailing bits).
fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let upper = s.to_uppercase();
    let data = upper.trim_end_matches('=');
    let pad = upper.len() - data.len();
    // Valid unpadded lengths mod 8 and the padding they need.
    let expected_pad = match data.len() % 8 {
        0 => 0,
        2 => 6,
        4 => 4,
        5 => 3,
        7 => 1,
        _ => return None,
    };
    if pad != 0 && (!upper.len().is_multiple_of(8) || pad != expected_pad) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 5 / 8);
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in data.bytes() {
        let v = BASE32_ALPHABET.iter().position(|&a| a == c)?;
        buf = (buf << 5) | u32::try_from(v).ok()?;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buf >> bits) & 0xff).ok()?);
        }
    }
    (buf & ((1 << bits) - 1) == 0).then_some(out)
}

/// ECMAScript `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_vectors() {
        // RFC 6238 appendix B, SHA-1 seed "12345678901234567890", 8 digits
        // there; the last six digits are the 6-digit code.
        let secret = base32_encode(b"12345678901234567890");
        assert_eq!(generate_code(&secret, 59).as_deref(), Some("287082"));
        assert_eq!(
            generate_code(&secret, 1_111_111_109).as_deref(),
            Some("081804")
        );
        assert_eq!(
            generate_code(&secret, 20_000_000_000).as_deref(),
            Some("353130")
        );
    }

    #[test]
    fn base32_round_trip_and_strictness() {
        let bytes = b"\x00\x01\xfe\xffhello world";
        let enc = base32_encode(bytes);
        assert_eq!(base32_decode(&enc).unwrap(), bytes);
        assert_eq!(base32_decode(&enc.to_lowercase()).unwrap(), bytes);
        assert!(base32_decode("A").is_none());
        assert!(base32_decode("AB=C").is_none());
        assert!(base32_decode("AB").is_none(), "non-zero trailing bits");
        assert!(base32_decode("AA").is_some());
        assert!(base32_decode("AA======").is_some());
        assert!(base32_decode("AA=====").is_none());
        assert!(base32_decode("A1").is_none());
    }

    #[test]
    fn qa_secret_byte_limits_are_inclusive_with_padded_and_unpadded_base32() {
        // Fixed synthetic test data; exercise decoded byte limits rather than
        // character counts, including both RFC 4648 storage forms.
        for (size, accepted) in [(15, false), (16, true), (64, true), (65, false)] {
            let secret = base32_encode(&vec![0x42; size]);
            let padded = format!("{secret}{}", "=".repeat((8 - secret.len() % 8) % 8));
            for encoded in [secret.clone(), secret.to_lowercase(), padded] {
                let code = generate_code(&encoded, 59);
                assert_eq!(code.is_some(), accepted, "decoded bytes: {size}");
                if let Some(code) = code {
                    assert!(verify_code(&encoded, &code, 59));
                } else {
                    assert!(!verify_code(&encoded, "000000", 59));
                }
            }
        }
    }

    #[test]
    fn qa_extreme_epochs_keep_the_current_step_inside_the_window() {
        let secret = base32_encode(b"12345678901234567890");
        for now in [0, 1, 29, 30, u64::MAX - 30, u64::MAX - 1, u64::MAX] {
            let code = generate_code(&secret, now).unwrap();
            assert!(verify_code(&secret, &code, now), "epoch {now}");
        }
    }

    #[test]
    fn qa_invalid_attempts_preserve_backups_and_totp_takes_precedence() {
        let secret = base32_encode(b"12345678901234567890");
        let code = generate_code(&secret, 59).unwrap();
        let mut record = TotpRecord {
            secret,
            backup_codes: vec![code.clone(), "ABCDEFGH".into(), "IJKLMNOP".into()],
        };
        let original = record.clone();
        for bad in ["", " ABCDEFGH", "ABCDEFGH ", "ABCDEFGH\n", "not-a-code"] {
            assert_eq!(record.verify(bad, 59), TotpCheck::Invalid);
            assert_eq!(record, original);
        }
        assert_eq!(record.verify(&code, 59), TotpCheck::Code);
        assert_eq!(record, original, "TOTP must not consume a numeric backup");
        assert_eq!(record.verify("abcdefgh", 59), TotpCheck::BackupCode);
        assert_eq!(record.backup_codes, [code, "IJKLMNOP".into()]);
        let consumed = record.clone();
        assert_eq!(record.verify("ABCDEFGH", 59), TotpCheck::Invalid);
        assert_eq!(record, consumed);
    }

    #[test]
    fn qa_consumed_backup_stays_consumed_after_encrypted_storage() {
        let key = record_key(b"synthetic-c11-test-master-key");
        let mut record = TotpRecord {
            secret: base32_encode(b"12345678901234567890"),
            backup_codes: vec!["ABCDEFGH".into(), "IJKLMNOP".into()],
        };
        assert_eq!(record.verify("abcdefgh", 59), TotpCheck::BackupCode);
        let column = record.encrypt(&key).unwrap();
        let mut restored = TotpRecord::decrypt(&column, &key).unwrap();
        assert_eq!(restored, record);
        assert_eq!(restored.verify("ABCDEFGH", 59), TotpCheck::Invalid);
        assert_eq!(restored.verify("ijklmnop", 59), TotpCheck::BackupCode);
        assert!(restored.backup_codes.is_empty());
        assert_eq!(restored.verify("287082", 59), TotpCheck::Code);
    }

    #[test]
    fn uri_component_encoding() {
        assert_eq!(encode_uri_component("a b/ä!*"), "a%20b%2F%C3%A4!*");
        assert_eq!(
            otpauth_url("My Co", "a@b:c", "S"),
            "otpauth://totp/My%20Co:a%40b:c?secret=S&issuer=My%20Co"
        );
        assert_eq!(otpauth_url("", "u", "S"), "otpauth://totp/u?secret=S");
    }

    #[test]
    fn generated_records_have_node_shape() {
        let r = TotpRecord::generate().unwrap();
        assert_eq!(r.secret.len(), 32);
        assert_eq!(base32_decode(&r.secret).unwrap().len(), 20);
        assert_eq!(r.backup_codes.len(), 10);
        assert!(
            r.backup_codes
                .iter()
                .all(|c| c.len() == 8 && c.bytes().all(|b| BACKUP_CHARSET.contains(&b)))
        );
        assert_eq!(format!("{r:?}"), "TotpRecord(<redacted>)");
    }
}
