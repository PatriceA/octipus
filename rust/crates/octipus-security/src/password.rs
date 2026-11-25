//! Argon2id password hashes in the PHC string format of `src/utils/crypto.ts`:
//! `$argon2id$v=19$m=65536,t=3,p=1$<salt>$<tag>`, unpadded standard base64,
//! 16-byte salt, 32-byte tag.
//!
//! Both functions are CPU- and memory-heavy (64 MiB, three passes); async
//! callers run them on a blocking thread.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use subtle::ConstantTimeEq;

use crate::crypto::{node_base64_decode, random_bytes};
use crate::{Result, SecurityError};

const MEMORY_KIB: u32 = 65536;
const PASSES: u32 = 3;
const PARALLELISM: u32 = 1;
const TAG_BYTES: usize = 32;
const SALT_BYTES: usize = 16;

fn argon2id(password: &str, salt: &[u8], m: u32, t: u32, p: u32, out: &mut [u8]) -> Option<()> {
    let params = Params::new(m, t, p, Some(out.len())).ok()?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, out)
        .ok()
}

/// `hashPassword`.
///
/// # Errors
/// [`SecurityError::Random`] when no salt can be drawn.
pub fn hash_password(password: &str) -> Result<String> {
    let salt: [u8; SALT_BYTES] = random_bytes()?;
    let mut tag = [0u8; TAG_BYTES];
    argon2id(password, &salt, MEMORY_KIB, PASSES, PARALLELISM, &mut tag)
        .ok_or(SecurityError::Invalid("argon2 failed"))?;
    Ok(format!(
        "$argon2id$v={}$m={MEMORY_KIB},t={PASSES},p={PARALLELISM}${}${}",
        0x13,
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(tag)
    ))
}

/// `verifyPassword`: cost parameters come from the stored hash, so raising
/// today's constants does not lock anyone out. Like Node, the `v=` field is
/// not checked and a malformed hash is `false`.
// ponytail: Node rejects (throws) when argon2 refuses the parameters, e.g. a
// salt under 8 bytes; here that is `false`. Node never writes such a hash.
#[must_use]
pub fn verify_password(password: &str, hash: &str) -> bool {
    let parts: Vec<&str> = hash.split('$').collect();
    if parts.len() != 6 || parts[1] != "argon2id" {
        return false;
    }
    let (mut m, mut t, mut p) = (0u32, 0u32, 0u32);
    for pair in parts[3].split(',') {
        // JS `kv.split('=')` destructured to `[k, v]`: text after a second `=` is dropped.
        let mut fields = pair.split('=');
        let name = fields.next().unwrap_or("");
        let value = fields
            .next()
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or(0);
        match name {
            "m" => m = value,
            "t" => t = value,
            "p" => p = value,
            _ => {}
        }
    }
    if m == 0 || t == 0 || p == 0 {
        return false;
    }
    let salt = node_base64_decode(parts[4]);
    let expected = node_base64_decode(parts[5]);
    if salt.is_empty() || expected.is_empty() {
        return false;
    }
    let mut actual = vec![0u8; expected.len()];
    argon2id(password, &salt, m, t, p, &mut actual).is_some() && bool::from(actual.ct_eq(&expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_malformed() {
        let h = hash_password("pw").expect("hash");
        assert!(h.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"));
        assert!(verify_password("pw", &h));
        assert!(!verify_password("pW", &h));
        assert!(!verify_password(
            "pw",
            "$argon2i$v=19$m=65536,t=3,p=1$AAAA$AAAA"
        ));
        assert!(!verify_password(
            "pw",
            "$argon2id$v=19$m=x,t=3,p=1$AAAAAAAAAAA$AAAA"
        ));
        assert!(!verify_password("pw", "not a hash"));
        // salt under 8 bytes: Node throws, here false (see ponytail above).
        assert!(!verify_password(
            "pw",
            "$argon2id$v=19$m=8,t=1,p=1$AAAA$AAAAAAAA"
        ));
    }
}
