//! `octipus rotate-master-key` and `octipus rotate-vault-keys`
//! (`scripts/rotate-master-key.ts`, `scripts/rotate-vault-keys.ts`).
//!
//! Both rewrite vault rows one `UPDATE` at a time, so a crash keeps the rows
//! already done; both are safe to re-run. Neither touches `MASTER_KEY` in the
//! deployment: swapping it is a separate operator step.

use octipus_security::crypto::{EncryptedData, decrypt};
use octipus_security::vault::{CURRENT_KEY_VERSION, VaultCiphertext, VaultKeyRow, VaultKeys};
use sqlx::PgPool;

/// `--dry-run` and `--batch=N` of both scripts (batches only pace the
/// progress log: every row is its own write).
#[derive(Debug, Clone, clap::Args)]
pub struct RotateArgs {
    /// Report the candidate rows only, write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Rows between progress lines.
    #[arg(long = "batch", default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    pub batch: u32,
}

#[derive(sqlx::FromRow)]
struct Row {
    user_id: String,
    scope: String,
    workspace_id: Option<String>,
    key_version: i32,
    encrypted_value: String,
    encryption_iv: String,
    encryption_auth_tag: String,
}

impl Row {
    fn key_row(&self) -> VaultKeyRow<'_> {
        VaultKeyRow {
            scope: &self.scope,
            user_id: &self.user_id,
            workspace_id: self.workspace_id.as_deref(),
        }
    }

    fn ciphertext(&self) -> VaultCiphertext {
        VaultCiphertext {
            encrypted_value: self.encrypted_value.clone(),
            encryption_iv: self.encryption_iv.clone(),
            encryption_auth_tag: self.encryption_auth_tag.clone(),
            key_version: self.key_version,
        }
    }

    fn encrypted(&self) -> EncryptedData {
        EncryptedData {
            ciphertext: self.encrypted_value.clone(),
            iv: self.encryption_iv.clone(),
            auth_tag: self.encryption_auth_tag.clone(),
            salt: None,
        }
    }
}

const ROW_COLUMNS: &str = "user_id, scope::text AS scope, workspace_id::text AS workspace_id, \
     key_version, encrypted_value, encryption_iv, encryption_auth_tag";

async fn load(db: &PgPool, id: &str) -> Result<Option<Row>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM vault WHERE id = $1::uuid"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

async fn write(db: &PgPool, id: &str, ct: &VaultCiphertext) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE vault SET encrypted_value = $2, encryption_iv = $3, encryption_auth_tag = $4,
                key_version = $5, updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(&ct.encrypted_value)
    .bind(&ct.encryption_iv)
    .bind(&ct.encryption_auth_tag)
    .bind(ct.key_version)
    .execute(db)
    .await
    .map(drop)
}

/// Outcome counts of a rotation run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub rotated: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// `requireEnv`: present and at least 32 characters (UTF-16 units, as JS).
fn require_key(env: &octipus_core::config::Env, name: &str) -> anyhow::Result<String> {
    match env.get(name) {
        Some(v) if v.encode_utf16().count() >= 32 => Ok(v.clone()),
        _ => anyhow::bail!("{name} env var is required and must be ≥32 characters"),
    }
}

/// `rotateVaultRowMasterKey`: decrypt with the OLD key's version-2 DEK of
/// the row only, else check whether the NEW key already opens it.
async fn rotate_row(
    db: &PgPool,
    id: &str,
    old: &VaultKeys,
    new: &VaultKeys,
) -> anyhow::Result<Outcome> {
    let Some(row) = load(db, id).await? else {
        return Ok(Outcome::Failed);
    };
    let data = row.encrypted();
    let Ok(plaintext) = decrypt(&data, &old.dek_for_row(row.key_row())?) else {
        let already = decrypt(&data, &new.dek_for_row(row.key_row())?).is_ok();
        return Ok(if already {
            Outcome::Skipped
        } else {
            Outcome::Failed
        });
    };
    // `encrypt(plaintext, newDek)`: sealed as is, no trim.
    write(db, id, &new.seal_for_row(row.key_row(), &plaintext)?).await?;
    Ok(Outcome::Rotated)
}

enum Outcome {
    Rotated,
    Skipped,
    Failed,
}

/// `scripts/rotate-master-key.ts`: re-encrypt every active row from
/// `OLD_MASTER_KEY` to `NEW_MASTER_KEY`.
///
/// # Errors
/// Missing or identical keys, or a database error while listing rows. A
/// row that fails is counted and logged, the run goes on.
pub async fn rotate_master_key(
    db: &PgPool,
    env: &octipus_core::config::Env,
    args: &RotateArgs,
) -> anyhow::Result<Counts> {
    let old = require_key(env, "OLD_MASTER_KEY")?;
    let new = require_key(env, "NEW_MASTER_KEY")?;
    anyhow::ensure!(
        old != new,
        "OLD_MASTER_KEY and NEW_MASTER_KEY are identical — nothing to rotate"
    );
    if env.get("MASTER_KEY").is_some_and(|v| !v.is_empty()) {
        tracing::warn!(
            "MASTER_KEY env var is set; ignoring it. Rotation uses OLD_MASTER_KEY / NEW_MASTER_KEY only."
        );
    }
    let (old, new) = (VaultKeys::new(&old)?, VaultKeys::new(&new)?);
    let all: Vec<(String, bool)> = sqlx::query_as("SELECT id::text, is_active FROM vault")
        .fetch_all(db)
        .await?;
    let ids: Vec<String> = all.iter().filter(|r| r.1).map(|r| r.0.clone()).collect();
    tracing::info!(
        total_rows = all.len(),
        active_rows = ids.len(),
        batch_size = args.batch,
        dry_run = args.dry_run,
        "Master-key rotation: candidates identified"
    );
    let mut counts = Counts::default();
    if args.dry_run {
        tracing::info!(count = ids.len(), "Dry run complete — no changes written");
        return Ok(counts);
    }
    for (i, id) in ids.iter().enumerate() {
        match rotate_row(db, id, &old, &new).await {
            Ok(Outcome::Rotated) => counts.rotated += 1,
            Ok(Outcome::Skipped) => counts.skipped += 1,
            Ok(Outcome::Failed) => counts.failed += 1,
            Err(err) => {
                counts.failed += 1;
                tracing::error!(id, %err, "rotate-master-key: failed to rotate row");
            }
        }
        progress(i, ids.len(), args.batch, || {
            tracing::info!(
                processed = i + 1,
                total = ids.len(),
                rotated = counts.rotated,
                skipped = counts.skipped,
                failed = counts.failed,
                "rotate-master-key: progress"
            );
        });
    }
    tracing::info!(
        rotated = counts.rotated,
        skipped = counts.skipped,
        failed = counts.failed,
        "Master-key rotation complete"
    );
    if counts.failed > 0 {
        tracing::warn!(
            "Some rows failed to rotate — they remain readable with OLD_MASTER_KEY. Investigate before swapping the deployment env var."
        );
    }
    Ok(counts)
}

/// Log after each full batch and after the last row.
fn progress(i: usize, total: usize, batch: u32, log: impl FnOnce()) {
    let done = i + 1;
    if done == total || done.is_multiple_of(batch as usize) {
        log();
    }
}

/// `upgradeVaultRow`: rewrite at the current key version unless current.
async fn upgrade_row(db: &PgPool, id: &str, keys: &VaultKeys) -> anyhow::Result<bool> {
    let Some(row) = load(db, id).await? else {
        return Ok(false);
    };
    let plain = keys.decrypt_row(row.key_row(), &row.ciphertext())?;
    if !plain.needs_reencrypt && row.key_version == CURRENT_KEY_VERSION {
        return Ok(true);
    }
    write(
        db,
        id,
        &keys.encrypt_for_row(row.key_row(), &plain.plaintext)?,
    )
    .await?;
    Ok(true)
}

/// `scripts/rotate-vault-keys.ts`: rewrite every active key-version-1 row
/// at version 2 under `MASTER_KEY`.
///
/// # Errors
/// No `MASTER_KEY`, or a database error while listing rows. A row that
/// does not decrypt is left at version 1, counted and logged.
pub async fn rotate_vault_keys(
    db: &PgPool,
    env: &octipus_core::config::Env,
    args: &RotateArgs,
) -> anyhow::Result<Counts> {
    let keys = VaultKeys::new(env.get("MASTER_KEY").map_or("", String::as_str))?;
    let v1: Vec<(String, String, String, String, bool)> = sqlx::query_as(
        "SELECT id::text, user_id, scope::text, name, is_active FROM vault WHERE key_version = 1",
    )
    .fetch_all(db)
    .await?;
    let active: Vec<_> = v1.iter().filter(|r| r.4).collect();
    tracing::info!(
        total_v1 = v1.len(),
        active_v1 = active.len(),
        batch_size = args.batch,
        dry_run = args.dry_run,
        "Vault rotation: candidates identified"
    );
    let mut counts = Counts::default();
    if args.dry_run {
        for (id, user_id, scope, name, _) in &active {
            tracing::info!(id, user_id, scope, name, "would rotate");
        }
        tracing::info!(
            count = active.len(),
            "Dry run complete — no changes written"
        );
        return Ok(counts);
    }
    for (i, (id, user_id, ..)) in active.iter().enumerate() {
        match upgrade_row(db, id, &keys).await {
            Ok(true) => counts.rotated += 1,
            Ok(false) => {
                tracing::warn!(id, "rotate: row vanished");
                counts.failed += 1;
            }
            Err(err) => {
                counts.failed += 1;
                tracing::error!(id, user_id, %err, "rotate: decrypt failed — leaving row at v1");
            }
        }
        progress(i, active.len(), args.batch, || {
            tracing::info!(
                processed = i + 1,
                total = active.len(),
                rotated = counts.rotated,
                failed = counts.failed,
                "rotate: progress"
            );
        });
    }
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM vault WHERE key_version = 1")
        .fetch_one(db)
        .await?;
    tracing::info!(
        rotated = counts.rotated,
        failed = counts.failed,
        remaining_v1 = remaining,
        "Vault rotation complete"
    );
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_key_length_matches_javascript_utf16_boundaries() {
        for (value, valid) in [
            (String::new(), false),
            ("x".repeat(31), false),
            ("x".repeat(32), true),
            ("😀".repeat(15), false),
            ("😀".repeat(16), true),
        ] {
            let env = [("OLD_MASTER_KEY".into(), value)].into();
            assert_eq!(require_key(&env, "OLD_MASTER_KEY").is_ok(), valid);
        }
        assert!(require_key(&octipus_core::config::Env::default(), "NEW_MASTER_KEY").is_err());
    }

    #[test]
    fn progress_reports_full_batches_and_final_partial_batch_once() {
        let mut seen = Vec::new();
        for i in 0..5 {
            progress(i, 5, 2, || seen.push(i + 1));
        }
        assert_eq!(seen, [2, 4, 5]);
        let mut calls = 0;
        progress(0, 1, 1, || calls += 1);
        assert_eq!(calls, 1);
    }
}
