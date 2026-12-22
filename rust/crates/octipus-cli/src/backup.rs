//! `octipus backup [list | verify <id> | restore <id>]`: `scripts/backup.ts`
//! over `src/core/backup/service.ts`, same directory layout and manifest
//! (`backup.path/<id>/manifest.json`, `last-run.json`), so Node and Rust
//! list, check and restore each other's backups.
//!
//! Deviation from Node: the Rust backend's embedded mode is a real Postgres
//! (decision D1), so every Rust backup dumps with `pg_dump` (`kind:
//! "pg_dump"`); a Node PGlite backup (`kind: "pglite"`) is listed and its
//! checksums checked, but it cannot be loaded back here — restore it with the
//! Node build, then `octipus import-pglite`.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_core::config::Env;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::process::Command;

pub const MANIFEST: &str = "manifest.json";
const STATUS: &str = "last-run.json";
/// How many vault rows the key check decrypts.
const KEY_CHECK_ROWS: i64 = 3;

#[derive(Debug, Clone, clap::Subcommand)]
pub enum BackupCommand {
    /// The backups in the backup directory.
    List,
    /// Check a backup again.
    Verify { backup: String },
    /// Restore a backup, with the server stopped.
    Restore {
        backup: String,
        /// Only the database.
        #[arg(long)]
        database: bool,
        /// Only the files.
        #[arg(long)]
        files: bool,
        /// Restore the files into this empty directory instead.
        #[arg(long)]
        to: Option<PathBuf>,
        /// Replace the tables of an external database.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub sha256: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Check {
    pub at: String,
    pub ok: bool,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VaultInfo {
    pub rows: i64,
    pub key_checked: bool,
}

/// `BackupManifest` (format 1), key order as Node writes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u8,
    pub id: String,
    pub created_at: String,
    pub reason: String,
    pub octipus_version: String,
    pub storage_mode: String,
    pub database: Part,
    pub vault: VaultInfo,
    pub files: Option<Vec<Part>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rechecked: Option<Check>,
}

/// The settings `getConfig().backup` / `.workspace` / `.database` give Node,
/// from the same environment variables (`src/config/legacy-loader.ts`).
#[derive(Debug, Clone)]
pub struct Settings {
    pub root: PathBuf,
    pub keep: usize,
    pub include_files: bool,
    pub file_roots: Vec<PathBuf>,
    pub data_dir: PathBuf,
    pub storage_mode: &'static str,
    pub version: String,
}

fn expand_home(p: &str, home: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => Path::new(home).join(rest),
        None if p == "~" => PathBuf::from(home),
        None => PathBuf::from(p),
    }
}

/// `path.resolve`: absolute, `.`/`..` folded, no filesystem access.
fn resolve(p: &Path) -> PathBuf {
    let base = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    let mut out = PathBuf::new();
    for c in base.join(p).components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}

impl Settings {
    #[must_use]
    pub fn from_env(env: &Env, embedded: bool) -> Self {
        let home = env.get("HOME").cloned().unwrap_or_default();
        let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
        let path = |p: String| resolve(&expand_home(&p, &home));
        let workspace =
            get("WORKSPACE_PATH").unwrap_or_else(|| format!("{home}/.octipus/workspace"));
        let documents =
            get("DOCUMENTS_PATH").unwrap_or_else(|| format!("{home}/.octipus/workspace/documents"));
        // `fileRoots`: a root inside one listed is dropped, one holding a listed root replaces it.
        let mut file_roots: Vec<PathBuf> = Vec::new();
        for p in [workspace, documents] {
            let abs = path(p);
            if file_roots.iter().any(|r| within(&abs, r)) {
                continue;
            }
            file_roots.retain(|r| !within(r, &abs));
            file_roots.push(abs);
        }
        Self {
            root: path(get("BACKUP_PATH").unwrap_or_else(|| format!("{home}/.octipus/backups"))),
            keep: get("BACKUP_KEEP").and_then(|v| v.parse().ok()).unwrap_or(7),
            include_files: get("BACKUP_INCLUDE_FILES").is_none_or(|v| v != "false"),
            file_roots,
            data_dir: path(get("DATA_DIR").unwrap_or_else(|| "~/.octipus/data".into())),
            storage_mode: if embedded { "embedded" } else { "external" },
            // Node reads `package.json` of the working directory.
            version: std::fs::read_to_string("package.json")
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v["version"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".into()),
        }
    }
}

/// `backupId`: `20261023T020000Z`.
#[must_use]
pub fn backup_id(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

fn is_id(name: &str) -> bool {
    name.len() == 16
        && name.bytes().enumerate().all(|(i, b)| match i {
            8 => b == b'T',
            15 => b == b'Z',
            _ => b.is_ascii_digit(),
        })
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::File::open(path)?;
        let mut h = Sha256::new();
        let bytes = std::io::copy(&mut f, &mut h)?;
        Ok((format!("{:x}", h.finalize()), bytes))
    })
    .await
    .map_err(std::io::Error::other)?
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run(cmd: &str, args: &[String], env: &[(&str, String)]) -> std::io::Result<Run> {
    let out = Command::new(cmd)
        .args(args)
        .envs(env.iter().cloned())
        .output()
        .await?;
    Ok(Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// JS `slice(0, n)` on a trimmed message (char-based; messages are ASCII-ish).
fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

/// `pgConnection`: the URL as given minus its password, which goes in
/// `PGPASSWORD`, never in the arguments.
///
/// # Errors
/// An unparsable URL.
pub fn pg_connection(
    database_url: &str,
) -> anyhow::Result<(Vec<String>, Vec<(&'static str, String)>)> {
    let mut url = url::Url::parse(database_url).context("DATABASE_URL is not a URL")?;
    let mut env = Vec::new();
    if let Some(pw) = url.password() {
        // URL userinfo uses percent decoding, not form semantics: literal
        // '+' and '&' belong to the password, not spaces or field separators.
        let encoded = pw.replace('+', "%2B").replace('&', "%26");
        let pw = url::form_urlencoded::parse(format!("p={encoded}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        env.push(("PGPASSWORD", pw));
        let _ = url.set_password(None);
    }
    Ok((vec![format!("--dbname={url}")], env))
}

/// `vaultKeyCheck`: the row count, and whether `MASTER_KEY` opens the
/// newest rows.
async fn vault_key_check(
    db: &PgPool,
    keys: &VaultKeys,
) -> Result<(i64, bool, Option<String>), sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vault")
        .fetch_one(db)
        .await?;
    if count == 0 {
        return Ok((0, false, None));
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, String, Option<String>, i32, String, String, String)> = sqlx::query_as(
        "SELECT user_id, scope::text, workspace_id::text, key_version, encrypted_value, encryption_iv, encryption_auth_tag
           FROM vault ORDER BY created_at DESC LIMIT $1",
    )
    .bind(KEY_CHECK_ROWS)
    .fetch_all(db)
    .await?;
    for (user_id, scope, ws, key_version, v, iv, tag) in rows {
        let row = VaultKeyRow {
            scope: &scope,
            user_id: &user_id,
            workspace_id: ws.as_deref(),
        };
        let ct = VaultCiphertext {
            encrypted_value: v,
            encryption_iv: iv,
            encryption_auth_tag: tag,
            key_version,
        };
        if keys.decrypt_row(row, &ct).is_err() {
            return Ok((
                count,
                false,
                Some("The current master key does not decrypt the vault in this backup".into()),
            ));
        }
    }
    Ok((count, true, None))
}

fn write_manifest(dir: &Path, m: &Manifest) -> anyhow::Result<()> {
    let tmp = dir.join(format!("{MANIFEST}.tmp"));
    write_private(&tmp, serde_json::to_string_pretty(m)?.as_bytes())?;
    std::fs::rename(tmp, dir.join(MANIFEST))?;
    Ok(())
}

/// Write `bytes` readable by the owner only (0600).
///
/// # Errors
/// The filesystem error.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)?;
    chmod(path, 0o600)
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
#[cfg(not(unix))]
fn chmod(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

/// Create `dir` (and its parents) for the owner only (0700).
///
/// # Errors
/// The filesystem error.
pub fn mkdir_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    chmod(dir, 0o700)
}

async fn dump_database(dir: &Path, database_url: &str) -> anyhow::Result<Part> {
    let file = "database.dump";
    let (mut args, env) = pg_connection(database_url)?;
    args.extend(["--format=custom".into(), "--no-owner".into()]);
    args.push(format!("--file={}", dir.join(file).display()));
    let r = run("pg_dump", &args, &env).await.map_err(|e| {
        anyhow::anyhow!("pg_dump could not run ({e}); install the PostgreSQL client tools")
    })?;
    if r.code != Some(0) {
        bail!("pg_dump failed: {}", clip(&r.stderr, 300));
    }
    chmod(&dir.join(file), 0o600)?;
    let (sha256, bytes) = sha256_file(&dir.join(file)).await?;
    Ok(Part {
        file: file.into(),
        kind: Some("pg_dump".into()),
        bytes,
        sha256,
        root: None,
    })
}

async fn is_gnu_tar() -> bool {
    run("tar", &["--version".into()], &[])
        .await
        .is_ok_and(|r| r.code == Some(0) && r.stdout.contains("GNU tar"))
}

async fn archive_files(dir: &Path, s: &Settings) -> anyhow::Result<Option<Vec<Part>>> {
    let roots: Vec<&PathBuf> = s.file_roots.iter().filter(|r| r.is_dir()).collect();
    if roots.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for (i, root) in roots.into_iter().enumerate() {
        let file = format!("files-{}.tar.gz", i + 1);
        let mut args = vec!["-czf".into(), dir.join(&file).display().to_string()];
        for ex in [&s.root, &s.data_dir] {
            if ex != root
                && let Ok(rel) = ex.strip_prefix(root)
            {
                args.push(format!("--exclude=./{}", rel.display()));
            }
        }
        args.extend(["-C".into(), root.display().to_string(), ".".into()]);
        let r = run("tar", &args, &[])
            .await
            .map_err(|e| anyhow::anyhow!("tar could not run: {e}"))?;
        if r.code != Some(0) {
            // GNU tar exits 1 when a file changed while read: the archive is still whole.
            if r.code == Some(1) && is_gnu_tar().await {
                tracing::warn!(root = %root.display(), stderr = %clip(&r.stderr, 500), "backup: files changed while being archived");
            } else {
                bail!("tar failed: {}", clip(&r.stderr, 300));
            }
        }
        chmod(&dir.join(&file), 0o600)?;
        let (sha256, bytes) = sha256_file(&dir.join(&file)).await?;
        out.push(Part {
            file,
            kind: None,
            bytes,
            sha256,
            root: Some(root.display().to_string()),
        });
    }
    Ok(Some(out))
}

/// `verifyBackup`: checksums, then the dump's table of contents and each
/// files archive. Records the outcome in the manifest (`verified` on the
/// first check, `rechecked` after).
///
/// # Errors
/// An unreadable manifest, or one that cannot be written back.
pub async fn verify(dir: &Path, initial: bool) -> anyhow::Result<Check> {
    let mut m: Manifest = serde_json::from_str(&std::fs::read_to_string(dir.join(MANIFEST))?)?;
    let mut problems = Vec::new();
    for part in std::iter::once(&m.database).chain(m.files.iter().flatten()) {
        match sha256_file(&dir.join(&part.file)).await {
            Err(_) => problems.push(format!("{} is missing", part.file)),
            Ok((sha, _)) if sha != part.sha256 => {
                problems.push(format!("{} does not match its checksum", part.file));
            }
            Ok(_) => {}
        }
    }
    if problems.is_empty() {
        if m.database.kind.as_deref() == Some("pglite") {
            problems.push(
                "A PGlite backup cannot be loaded back by the Rust build: restore it with the Node build, then run `octipus import-pglite`".into(),
            );
        } else {
            let file = dir.join(&m.database.file).display().to_string();
            match run("pg_restore", &["--list".into(), file], &[]).await {
                Err(e) => problems.push(format!(
                    "pg_restore cannot read the dump: {}",
                    clip(&e.to_string(), 200)
                )),
                Ok(r) if r.code != Some(0) => {
                    problems.push(format!(
                        "pg_restore cannot read the dump: {}",
                        clip(&r.stderr, 200)
                    ));
                }
                Ok(r) if !has_vault_data(&r.stdout) => {
                    problems.push("The dump holds no vault data".into());
                }
                Ok(_) => {}
            }
        }
        for part in m.files.iter().flatten() {
            let file = dir.join(&part.file).display().to_string();
            let r = run("tar", &["-tzf".into(), file], &[]).await;
            let err = match r {
                Err(e) => Some(e.to_string()),
                Ok(r) if r.code != Some(0) => Some(r.stderr),
                Ok(_) => None,
            };
            if let Some(err) = err {
                problems.push(format!("{} cannot be read: {}", part.file, clip(&err, 200)));
            }
        }
    }
    let check = Check {
        at: iso(Utc::now()),
        ok: problems.is_empty(),
        problems,
    };
    if initial {
        m.verified = Some(check.clone());
    } else {
        m.rechecked = Some(check.clone());
    }
    write_manifest(dir, &m)?;
    Ok(check)
}

/// `/TABLE DATA \S+ vault /` over `pg_restore --list`.
fn has_vault_data(list: &str) -> bool {
    list.lines().any(|l| {
        l.split_once("TABLE DATA ").is_some_and(|(_, rest)| {
            let mut w = rest.split(' ');
            w.next().is_some_and(|schema| !schema.is_empty())
                && w.next() == Some("vault")
                && w.next().is_some()
        })
    })
}

/// `listBackups`: complete backups, newest first.
#[must_use]
pub fn list(root: &Path) -> Vec<Manifest> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<Manifest> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_id) && e.path().is_dir())
        .filter_map(|e| {
            let m: Manifest =
                serde_json::from_str(&std::fs::read_to_string(e.path().join(MANIFEST)).ok()?)
                    .ok()?;
            (Some(m.id.as_str()) == e.file_name().to_str()).then_some(m)
        })
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}

/// `pruneBackups`: keep the newest `keep` good backups and failed ones
/// newer than the oldest kept; drop `.partial` leftovers older than a day.
///
/// # Errors
/// A removal that fails.
pub fn prune(keep: usize, root: &Path, now: DateTime<Utc>) -> std::io::Result<Vec<String>> {
    let backups = list(root);
    let good: Vec<&Manifest> = backups
        .iter()
        .filter(|b| b.verified.as_ref().is_some_and(|v| v.ok))
        .collect();
    let keep_ids: Vec<&str> = good.iter().take(keep).map(|b| b.id.as_str()).collect();
    let oldest_kept = keep
        .min(good.len())
        .checked_sub(1)
        .map(|i| good[i].id.as_str());
    let mut removed = Vec::new();
    for b in &backups {
        let ok = b.verified.as_ref().is_some_and(|v| v.ok);
        if keep_ids.contains(&b.id.as_str())
            || (!ok && oldest_kept.is_some_and(|o| b.id.as_str() > o))
        {
            continue;
        }
        std::fs::remove_dir_all(root.join(&b.id))?;
        removed.push(b.id.clone());
    }
    for e in std::fs::read_dir(root)?.flatten() {
        if !e.file_name().to_string_lossy().ends_with(".partial") {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| DateTime::<Utc>::from(t) < now - chrono::Duration::hours(24));
        if old {
            std::fs::remove_dir_all(e.path())?;
        }
    }
    Ok(removed)
}

/// `BackupRunStatus`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStatus {
    pub at: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub duration_ms: u64,
    pub reason: String,
}

/// `runBackup('manual')`: write, check and keep one backup; never fails,
/// the outcome goes to `last-run.json` and, on failure, to the admins.
pub async fn run_backup(
    db: &PgPool,
    database_url: &str,
    keys: &VaultKeys,
    s: &Settings,
    now: DateTime<Utc>,
) -> RunStatus {
    run_backup_as(db, database_url, keys, s, now, "manual").await
}

/// `runBackup(reason)`: [`run_backup`] with the reason (`manual` or
/// `scheduled`) the status and the manifest record.
pub async fn run_backup_as(
    db: &PgPool,
    database_url: &str,
    keys: &VaultKeys,
    s: &Settings,
    now: DateTime<Utc>,
    reason: &str,
) -> RunStatus {
    let started = std::time::Instant::now();
    let id = backup_id(now);
    let partial = s.root.join(format!("{id}.partial"));
    let result = write_backup(db, database_url, keys, s, now, &id, &partial, reason).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let status = match result {
        Ok(()) => {
            tracing::info!(id, duration_ms, "backup: written and checked");
            RunStatus {
                at: iso(now),
                ok: true,
                id: Some(id),
                error: None,
                duration_ms,
                reason: reason.into(),
            }
        }
        Err(err) => {
            let error: String = err.to_string().chars().take(500).collect();
            let _ = std::fs::remove_dir_all(&partial);
            tracing::error!(%error, "backup: failed");
            if let Err(e) = notify_admins(db, &error).await {
                tracing::warn!(%e, "backup: could not notify an admin");
            }
            RunStatus {
                at: iso(now),
                ok: false,
                id: None,
                error: Some(error),
                duration_ms,
                reason: reason.into(),
            }
        }
    };
    let _ = mkdir_private(&s.root);
    if let Ok(text) = serde_json::to_string_pretty(&status) {
        let _ = write_private(&s.root.join(STATUS), text.as_bytes());
    }
    status
}

#[allow(clippy::too_many_arguments)]
async fn write_backup(
    db: &PgPool,
    database_url: &str,
    keys: &VaultKeys,
    s: &Settings,
    now: DateTime<Utc>,
    id: &str,
    partial: &Path,
    reason: &str,
) -> anyhow::Result<()> {
    mkdir_private(&s.root)?;
    if s.root.join(id).exists() {
        bail!("A backup {id} already exists");
    }
    let _ = std::fs::remove_dir_all(partial);
    std::fs::create_dir(partial)?;
    chmod(partial, 0o700)?;
    let database = dump_database(partial, database_url).await?;
    let (rows, key_checked, problem) = vault_key_check(db, keys).await?;
    if let Some(p) = problem {
        bail!(p);
    }
    let files = if s.include_files {
        archive_files(partial, s).await?
    } else {
        None
    };
    let manifest = Manifest {
        format: 1,
        id: id.into(),
        created_at: iso(now),
        reason: reason.into(),
        octipus_version: s.version.clone(),
        storage_mode: s.storage_mode.into(),
        database,
        vault: VaultInfo { rows, key_checked },
        files,
        verified: None,
        rechecked: None,
    };
    write_manifest(partial, &manifest)?;
    let check = verify(partial, true).await?;
    if !check.ok {
        bail!(
            "The backup did not pass its check: {}",
            check.problems.join("; ")
        );
    }
    std::fs::rename(partial, s.root.join(id))?;
    if let Err(err) = prune(s.keep, &s.root, now) {
        tracing::warn!(%err, "backup: removing old backups failed");
    }
    Ok(())
}

/// `notifyAdmins`: the stored notification row of every active admin (the
/// live push is the gateway's, as in `schedule_fire`).
async fn notify_admins(db: &PgPool, error: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         SELECT id, NULL, 'backup_failed', 'Backup failed', $1, '{}'::jsonb FROM users
          WHERE is_admin AND is_active ON CONFLICT DO NOTHING",
    )
    .bind(error)
    .execute(db)
    .await
    .map(drop)
}

/// `backupDir`: an id under the root, or a path (absolute or with a `/`).
///
/// # Errors
/// No manifest there.
pub fn backup_dir(root: &Path, arg: &str) -> anyhow::Result<PathBuf> {
    let dir = if Path::new(arg).is_absolute() || arg.contains('/') {
        resolve(Path::new(arg))
    } else {
        root.join(arg)
    };
    anyhow::ensure!(
        dir.join(MANIFEST).exists(),
        "No backup at {}",
        dir.display()
    );
    Ok(dir)
}

fn empty_or_missing(dir: &Path) -> bool {
    std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_none())
}

/// Restore options of `restore`.
#[derive(Debug, Clone, Default)]
pub struct RestoreOpts {
    pub database: bool,
    pub files: bool,
    pub to: Option<PathBuf>,
    pub force: bool,
}

/// `restore`: check first, then the database (`pg_restore --clean` only with
/// `--force`) and the files, each into an empty or missing directory.
///
/// # Errors
/// A failed check, a non-empty target, a missing `--force`, a tool failure.
pub async fn restore(
    dir: &Path,
    opts: &RestoreOpts,
    database_url: Option<&str>,
) -> anyhow::Result<()> {
    let m: Manifest = serde_json::from_str(&std::fs::read_to_string(dir.join(MANIFEST))?)?;
    let want_db = opts.database || !opts.files;
    let want_files = opts.files || !opts.database;
    let parts = m.files.clone().unwrap_or_default();
    for p in &parts {
        let root_ok = p
            .root
            .as_deref()
            .is_some_and(|r| Path::new(r).is_absolute());
        if !root_ok || !is_files_archive(&p.file) {
            bail!("The manifest names an unexpected files archive: {}", p.file);
        }
    }
    println!("Checking {} before restoring…", m.id);
    let check = verify(dir, false).await?;
    if !check.ok {
        bail!(
            "The backup did not pass its check: {}",
            check.problems.join("; ")
        );
    }
    if want_db {
        if m.database.kind.as_deref() == Some("pglite") {
            bail!(
                "A PGlite backup is restored with the Node build; then run `octipus import-pglite`."
            );
        }
        if !opts.force {
            bail!(
                "Restoring into DATABASE_URL replaces the tables there. Stop the server and run again with --force."
            );
        }
        let (mut args, env) = pg_connection(database_url.context("DATABASE_URL is required")?)?;
        let mut full = vec!["--clean".into(), "--if-exists".into(), "--no-owner".into()];
        full.append(&mut args);
        full.push(dir.join(&m.database.file).display().to_string());
        let r = run("pg_restore", &full, &env).await?;
        if r.code != Some(0) {
            bail!("pg_restore failed: {}", clip(&r.stderr, 500));
        }
        println!("Database restored");
    }
    if want_files && !parts.is_empty() {
        let targets: Vec<(&Part, PathBuf)> = parts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let root = PathBuf::from(p.root.clone().unwrap_or_default());
                let target = match &opts.to {
                    Some(to) => {
                        let base = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        resolve(to).join(format!("{}-{base}", i + 1))
                    }
                    None => root,
                };
                (p, target)
            })
            .collect();
        for (_, t) in &targets {
            if !empty_or_missing(t) {
                bail!(
                    "{} is not empty. Move it aside, or restore the files into an empty directory with --to <dir>.",
                    t.display()
                );
            }
        }
        for (p, t) in &targets {
            mkdir_private(t)?;
            let args = [
                "-xzf".into(),
                dir.join(&p.file).display().to_string(),
                "-C".into(),
                t.display().to_string(),
            ];
            let r = run("tar", &args, &[]).await?;
            if r.code != Some(0) {
                bail!("tar failed: {}", clip(&r.stderr, 10_000));
            }
            let _ = run(
                "chmod",
                &["-R".into(), "go-rwx".into(), t.display().to_string()],
                &[],
            )
            .await;
            println!("Files restored into {}", t.display());
        }
    }
    println!("The vault needs the same master key (MASTER_KEY) the backup was written with.");
    Ok(())
}

/// `/^files-\d+\.tar\.gz$/`.
fn is_files_archive(name: &str) -> bool {
    name.strip_prefix("files-")
        .and_then(|r| r.strip_suffix(".tar.gz"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// One `list` line, as Node prints it.
#[must_use]
pub fn list_line(b: &Manifest) -> String {
    let size = b.database.bytes + b.files.iter().flatten().map(|f| f.bytes).sum::<u64>();
    #[allow(clippy::cast_precision_loss)]
    let mb = size as f64 / 1_048_576.0;
    let checked = if b.verified.as_ref().is_some_and(|v| v.ok) {
        "checked"
    } else {
        "NOT CHECKED"
    };
    format!(
        "{}  {checked}  {mb:.1} MB  {}  vault rows: {}",
        b.id, b.storage_mode, b.vault.rows
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_patterns() {
        let at = DateTime::parse_from_rfc3339("2026-10-23T02:00:00.123Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(backup_id(at), "20261023T020000Z");
        assert!(is_id("20261023T020000Z"));
        assert!(!is_id("20261023T020000Z.partial"));
        assert!(is_files_archive("files-12.tar.gz"));
        assert!(!is_files_archive("files-.tar.gz"));
        assert!(!is_files_archive("--x-1.tar.gz"));
        assert!(has_vault_data(
            "3345; 0 16500 TABLE DATA public vault postgres\n"
        ));
        assert!(!has_vault_data(
            "3345; 0 16500 TABLE DATA public vaults postgres\n"
        ));
    }

    #[test]
    fn password_goes_to_the_environment() {
        let (args, env) = pg_connection("postgres://u:p%40ss@h:5/db?sslmode=disable").unwrap();
        assert_eq!(args, ["--dbname=postgres://u@h:5/db?sslmode=disable"]);
        assert_eq!(env, [("PGPASSWORD", "p@ss".to_owned())]);
    }

    #[test]
    fn prune_keeps_newest_good_and_newer_failures() {
        let root = tempfile::tempdir().unwrap();
        let mk = |id: &str, ok: bool| {
            let dir = root.path().join(id);
            std::fs::create_dir(&dir).unwrap();
            let m = Manifest {
                format: 1,
                id: id.into(),
                created_at: String::new(),
                reason: "manual".into(),
                octipus_version: "x".into(),
                storage_mode: "external".into(),
                database: Part {
                    file: "database.dump".into(),
                    kind: Some("pg_dump".into()),
                    bytes: 1,
                    sha256: String::new(),
                    root: None,
                },
                vault: VaultInfo {
                    rows: 0,
                    key_checked: false,
                },
                files: None,
                verified: Some(Check {
                    at: String::new(),
                    ok,
                    problems: vec![],
                }),
                rechecked: None,
            };
            write_manifest(&dir, &m).unwrap();
        };
        mk("20260101T000000Z", true);
        mk("20260102T000000Z", false);
        mk("20260103T000000Z", true);
        mk("20260104T000000Z", false);
        mk("20260105T000000Z", true);
        let removed = prune(2, root.path(), Utc::now()).unwrap();
        assert_eq!(removed, ["20260102T000000Z", "20260101T000000Z"]);
        let left: Vec<_> = list(root.path()).into_iter().map(|m| m.id).collect();
        assert_eq!(
            left,
            ["20260105T000000Z", "20260104T000000Z", "20260103T000000Z"]
        );
    }
}
