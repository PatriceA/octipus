//! Vault row ciphertext (`src/security/vault.ts`): AES-256-GCM, 12-byte IV,
//! 16-byte tag, all base64, in the columns `encrypted_value`,
//! `encryption_iv`, `encryption_auth_tag` and `key_version`.
//!
//! - key version 2: HKDF data-encryption key of the row
//!   ([`crate::crypto::derive_dek`]); a `space` row's key is its space
//!   (`workspace_id`), every other row's its `(scope, user_id)`.
//! - key version 1: PBKDF2-SHA256(master key, `assistant-vault-v1`, 100 000).
//! - key version 0 or anything else: SHA-256(master key).

use sha2::{Digest, Sha256};

use crate::crypto::{EncryptedData, Key, decrypt, derive_dek, encrypt, js_trim};
use crate::{Result, SecurityError};

/// Key version every write uses.
pub const CURRENT_KEY_VERSION: i32 = 2;

/// What a row's key derives from.
#[derive(Debug, Clone, Copy)]
pub struct VaultKeyRow<'a> {
    /// `vault_scope`: `system`, `user`, `workspace` or `space`.
    pub scope: &'a str,
    pub user_id: &'a str,
    pub workspace_id: Option<&'a str>,
}

/// The ciphertext columns of a vault row. A SQL `NULL` key version maps to 0.
#[derive(Clone, PartialEq, Eq)]
pub struct VaultCiphertext {
    pub encrypted_value: String,
    pub encryption_iv: String,
    pub encryption_auth_tag: String,
    pub key_version: i32,
}

impl std::fmt::Debug for VaultCiphertext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultCiphertext")
            .field("key_version", &self.key_version)
            .finish_non_exhaustive()
    }
}

impl VaultCiphertext {
    fn as_encrypted(&self) -> EncryptedData {
        EncryptedData {
            ciphertext: self.encrypted_value.clone(),
            iv: self.encryption_iv.clone(),
            auth_tag: self.encryption_auth_tag.clone(),
            salt: None,
        }
    }
}

/// Result of [`VaultKeys::decrypt_row`]. `Debug` hides the plaintext.
pub struct Decrypted {
    pub plaintext: String,
    /// The row should be rewritten at [`CURRENT_KEY_VERSION`].
    pub needs_reencrypt: bool,
}

impl std::fmt::Debug for Decrypted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decrypted")
            .field("needs_reencrypt", &self.needs_reencrypt)
            .finish_non_exhaustive()
    }
}

/// The master key and the two legacy keys derived from it
/// (`initializeVault`). `Debug` is redacted.
pub struct VaultKeys {
    master: Vec<u8>,
    pbkdf2: Key,
    legacy: Key,
}

impl std::fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultKeys(<redacted>)")
    }
}

impl VaultKeys {
    /// Derive the vault keys from `MASTER_KEY` (its UTF-8 bytes, as Node's
    /// `Buffer.from(masterKey)`). Runs 100 000 PBKDF2 rounds once.
    ///
    /// # Errors
    /// [`SecurityError::MissingSecret`] for an empty master key.
    pub fn new(master_key: &str) -> Result<Self> {
        if master_key.is_empty() {
            return Err(SecurityError::MissingSecret("Master key not configured"));
        }
        let mut pbkdf2 = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(
            master_key.as_bytes(),
            b"assistant-vault-v1",
            100_000,
            &mut pbkdf2,
        );
        Ok(Self {
            master: master_key.as_bytes().to_vec(),
            pbkdf2: Key::from_bytes(pbkdf2),
            legacy: Key::from_bytes(Sha256::digest(master_key.as_bytes()).into()),
        })
    }

    /// `dekForRow`: the key-version-2 key of a row.
    ///
    /// # Errors
    /// [`SecurityError::Invalid`] for a `space` row without a workspace id.
    pub fn dek_for_row(&self, row: VaultKeyRow<'_>) -> Result<Key> {
        if row.scope == "space" {
            let space = row
                .workspace_id
                .filter(|w| !w.is_empty())
                .ok_or(SecurityError::Invalid("A space secret has no workspace_id"))?;
            return Ok(derive_dek(&self.master, "space", space));
        }
        Ok(derive_dek(&self.master, row.scope, row.user_id))
    }

    /// `decryptRow`: the recorded key version first, then every scheme in
    /// turn in case the column disagrees with the ciphertext.
    ///
    /// # Errors
    /// [`SecurityError::VaultDecrypt`] when no scheme decrypts the row
    /// (wrong owner, wrong master key, tampered data);
    /// [`SecurityError::Invalid`] for a `space` row without a workspace id.
    pub fn decrypt_row(&self, row: VaultKeyRow<'_>, ct: &VaultCiphertext) -> Result<Decrypted> {
        let data = ct.as_encrypted();
        let try_at = |k: &Key| decrypt(&data, k).ok();
        // The DEK is derived only when needed: like Node, a space row without
        // a workspace id fails only on a path that uses the DEK.
        let first = match ct.key_version {
            2 => try_at(&self.dek_for_row(row)?).map(|p| (p, false)),
            1 => try_at(&self.pbkdf2).map(|p| (p, true)),
            _ => None,
        };
        if let Some((plaintext, needs_reencrypt)) = first {
            return Ok(Decrypted {
                plaintext,
                needs_reencrypt,
            });
        }
        let plaintext = try_at(&self.dek_for_row(row)?)
            .or_else(|| try_at(&self.pbkdf2))
            .or_else(|| try_at(&self.legacy))
            .ok_or(SecurityError::VaultDecrypt)?;
        Ok(Decrypted {
            plaintext,
            needs_reencrypt: true,
        })
    }

    /// `encryptForRow`: seal the trimmed plaintext at [`CURRENT_KEY_VERSION`].
    ///
    /// # Errors
    /// [`SecurityError::Invalid`] for a `space` row without a workspace id,
    /// [`SecurityError::Random`] when no IV can be drawn.
    pub fn encrypt_for_row(
        &self,
        row: VaultKeyRow<'_>,
        plaintext: &str,
    ) -> Result<VaultCiphertext> {
        self.seal_for_row(row, js_trim(plaintext))
    }

    /// [`Self::encrypt_for_row`] without the trim: `vault.rotate` and the
    /// re-encryption after a legacy read seal the value as given.
    ///
    /// # Errors
    /// As [`Self::encrypt_for_row`].
    pub fn seal_for_row(&self, row: VaultKeyRow<'_>, plaintext: &str) -> Result<VaultCiphertext> {
        let e = encrypt(plaintext, &self.dek_for_row(row)?)?;
        Ok(VaultCiphertext {
            encrypted_value: e.ciphertext,
            encryption_iv: e.iv,
            encryption_auth_tag: e.auth_tag,
            key_version: CURRENT_KEY_VERSION,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_secrets() {
        let keys = VaultKeys::new("m".repeat(32).as_str()).expect("keys");
        assert_eq!(format!("{keys:?}"), "VaultKeys(<redacted>)");
        let row = VaultKeyRow {
            scope: "user",
            user_id: "u",
            workspace_id: None,
        };
        let ct = keys.encrypt_for_row(row, "hunter2").expect("encrypt");
        let dbg = format!("{ct:?}");
        assert!(!dbg.contains(&ct.encrypted_value) && !dbg.contains(&ct.encryption_iv));
        let d = keys.decrypt_row(row, &ct).expect("decrypt");
        assert!(!format!("{d:?}").contains("hunter2"));
        // `encrypt_for_row` trims like `trimSecret`; `seal_for_row` keeps the value.
        let trimmed = keys.encrypt_for_row(row, " x\n").expect("encrypt");
        assert_eq!(
            keys.decrypt_row(row, &trimmed).expect("decrypt").plaintext,
            "x"
        );
        let kept = keys.seal_for_row(row, " x\n").expect("seal");
        assert_eq!(
            keys.decrypt_row(row, &kept).expect("decrypt").plaintext,
            " x\n"
        );
    }

    #[test]
    fn space_row_needs_workspace() {
        let keys = VaultKeys::new("m").expect("keys");
        let row = VaultKeyRow {
            scope: "space",
            user_id: "u",
            workspace_id: None,
        };
        assert!(matches!(
            keys.encrypt_for_row(row, "x"),
            Err(SecurityError::Invalid(_))
        ));
        assert!(VaultKeys::new("").is_err());
    }
}
