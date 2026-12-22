//! Security formats of the Octipus backend, byte-compatible with the Node
//! implementation they replace: vault ciphertext (`src/security/vault.ts`),
//! the AES-256-GCM and scrypt helpers and Argon2id password hashes
//! (`src/utils/crypto.ts`), the HS256 artifact token
//! (`src/core/artifacts/token.ts`), session tokens and cookies
//! (`src/api/session-cookie.ts`) and personal API tokens
//! (`src/security/api-tokens.ts`), TOTP records (`src/security/auth/totp.ts`),
//! passkey registration, option JSON and assertions
//! (`src/security/auth/passkey.ts`) and SAML login
//! responses (`src/api/routes/saml.ts` with samlify).
//!
//! Every format is pinned by `contract/fixtures/*.json`; the tests in
//! `tests/fixtures.rs` read those files, and `conformance/test/security.test.ts`
//! checks that what this crate produces verifies in the Node code.
//!
//! Key material never appears in `Debug` output: the types holding it
//! implement `Debug` by hand.

pub mod artifact_token;
pub mod crypto;
pub mod passkey;
pub mod password;
pub mod saml;
pub mod tokens;
pub mod totp;
pub mod vault;
mod xml;

/// Failures of the security primitives. Messages never contain key material
/// or plaintext.
#[derive(Debug, thiserror::Error)]
pub enum SecurityError {
    /// Authentication of an AES-GCM ciphertext failed (wrong key, tampered
    /// data, malformed IV), or the scheme could not be applied to the input.
    #[error("decryption failed")]
    Decrypt,
    /// A vault row decrypts under none of the known key versions.
    #[error("Decryption failed across all known key versions")]
    VaultDecrypt,
    /// A required secret (master key, signing secret) is not configured.
    #[error("{0}")]
    MissingSecret(&'static str),
    /// Input that the Node code rejects with an error as well.
    #[error("{0}")]
    Invalid(&'static str),
    /// The operating system's random source failed.
    #[error("random source unavailable")]
    Random,
}

pub type Result<T> = std::result::Result<T, SecurityError>;
