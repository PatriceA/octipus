//! `octipus import-pglite`: the one-time upgrade of a Node embedded-mode
//! `DATA_DIR` (a PGlite cluster) to the bundled Postgres (decision D1).
//!
//! PGlite is Postgres compiled to wasm32: 18 since Octipus v0.3 (PGlite
//! 0.5), 17 in v0.1 and v0.2 (PGlite 0.3). A Postgres 17 cluster is served by
//! the server-only Postgres 17 bundle ([`embedded::install_legacy`]) and
//! dumped by the bundled Postgres 18 `pg_dump`; the rest is the same. Its
//! cluster has the on-disk
//! layout of a native one with a single difference: 8-byte types (`int8`,
//! `float8`, `timestamptz`, ...) are passed by reference, as on any 32-bit
//! build, and the catalogs say so. The bundled native server opens a scratch
//! copy once that is corrected; nothing of the Node install is needed:
//! 1. `DATA_DIR` stays in place and untouched until the end; everything
//!    below works on a scratch copy of it.
//! 2. The copy is made native ([`make_native`]): `pg_control` says
//!    "by value"; in single-user mode `pg_type`, `pg_attribute` and the
//!    `Const` nodes of stored expressions follow. The bundled `postgres` then
//!    serves it on a private Unix socket and the bundled `pg_dump` dumps it.
//! 3. A fresh embedded cluster starts in the sibling staging directory
//!    `.<DATA_DIR name>.pglite-import`; `pg_restore` loads the dump as the
//!    `octipus` role, so it owns the objects as after migrations.
//! 4. Every table's row count and content digest must match the source.
//! 5. Guard: `DATA_DIR` is renamed to the sibling
//!    `.<DATA_DIR name>.pglite-import.original`, where no newly started
//!    process can open it, and must be held by no process and still have the
//!    file list, sizes and modification times recorded before the copy. The
//!    old Node backend must stay stopped throughout; it is refused when it
//!    holds the directory at the start, and a start, write and stop during the
//!    conversion fails the guard: the original goes back to `DATA_DIR`
//!    unchanged and the staging directory is dropped.
//! 6. Activation: only after the guard passed, the marker
//!    `.<DATA_DIR name>.pglite-import.verified` (the backup path) is written
//!    atomically (temporary file, then rename), the original renamed to
//!    `DATA_DIR.pglite-backup-<unix time>`, the staging directory to
//!    `DATA_DIR`, and the marker removed.
//!
//! A failure before activation removes the staging directory: `DATA_DIR` is
//! as before. An interruption (kill, power loss) before the marker leaves an
//! unverified staging directory and possibly the moved-aside original; the
//! next run (or the next embedded start, see [`upgrade_if_needed`]) moves the
//! original back, discards the staging directory and imports again, so a
//! write the guard never saw is not lost. After the marker it finishes the
//! activation. A partial marker (written in place by older binaries), or a
//! marker next to a PGlite `DATA_DIR` (older binaries wrote it before the
//! guard), is discarded the same way. The active path never holds an
//! unverified cluster.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use tokio::process::{Child, Command};

use octipus_core::Secret;

use crate::embedded::{self, APP_ROLE, Conn, Embedded};

/// Tables of non-system schemas, schema-qualified and quoted.
const TABLES_SQL: &str = "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c \
    JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' \
    AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
    ORDER BY 1";

/// PGlite's bootstrap superuser, and the databases it keeps the data in:
/// `template1` up to PGlite 0.3 (Octipus v0.1, v0.2), `postgres` since.
const PGLITE_DB: &str = "postgres";
const PGLITE_DATABASES: [&str; 2] = ["template1", PGLITE_DB];

/// How long a process waits for another one's import before giving up.
const LOCK_WAIT: Duration = Duration::from_mins(30);

/// Convert the PGlite cluster in `data_dir`, or finish an interrupted
/// activation; returns the backup's path, or `None` when another process
/// finished the import while this one waited for the lock.
///
/// Import and recovery hold an exclusive lock on the sibling
/// `.<DATA_DIR name>.pglite-import.lock`, so overlapping `serve`, `migrate`
/// and `import-pglite` runs never share the staging directory or the marker.
///
/// # Errors
/// When `data_dir` is no PGlite cluster, the old Node backend still runs on
/// it, or any step fails; `data_dir` is then as before.
pub async fn run(data_dir: &Path, port: u16) -> anyhow::Result<Option<PathBuf>> {
    anyhow::ensure!(
        unfinished(data_dir),
        "DATA_DIR {} holds no PGlite database (no PG_VERSION file)",
        data_dir.display()
    );
    let _lock = lock(data_dir).await?;
    // Re-checked under the lock: a process that held it may have finished.
    if !unfinished(data_dir) && data_dir.join("postgres").is_dir() {
        return Ok(None);
    }
    run_locked(data_dir, port).await.map(Some)
}

async fn run_locked(data_dir: &Path, port: u16) -> anyhow::Result<PathBuf> {
    let (staging, marker) = staging_paths(data_dir);
    let original_dir = original_path(data_dir);
    if marker.is_file() {
        // Written only after the guard passed, so it finishes the activation.
        // A partial marker (older binaries wrote it in place), or one next to
        // a PGlite DATA_DIR (older binaries wrote it before the guard), does
        // not prove the staging cluster current: drop it and import again.
        if let Some(backup) = read_marker(data_dir, &marker)
            && !embedded::is_pglite(data_dir)
        {
            return activate(data_dir, &staging, &marker, &backup);
        }
        anyhow::ensure!(
            embedded::is_pglite(data_dir) || original_dir.is_dir(),
            "unreadable import marker {} and DATA_DIR {} is no PGlite database; restore from the newest {}.pglite-backup-* directory",
            marker.display(),
            data_dir.display(),
            data_dir.display()
        );
        std::fs::remove_file(&marker)
            .with_context(|| format!("cannot remove {}", marker.display()))?;
        sync_dir(parent(data_dir))?;
    }
    // Interrupted before the guard's verdict: the original, possibly written
    // during the conversion, goes back and is imported again.
    if original_dir.is_dir() {
        move_back(data_dir, &original_dir)?;
    }
    anyhow::ensure!(
        embedded::is_pglite(data_dir),
        "DATA_DIR {} holds no PGlite database (no PG_VERSION file)",
        data_dir.display()
    );
    refuse_live_writer(data_dir)?;
    // ponytail: a postmaster left running by a killed import shuts itself
    // down once its directory is gone (lock file check, about a minute).
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .with_context(|| format!("cannot remove the unverified {}", staging.display()))?;
    }
    match std::fs::remove_file(marker_tmp(&marker)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("cannot remove an unfinished import marker");
        }
        _ => {}
    }
    let original = fingerprint(data_dir)?;
    if let Err(err) = convert(data_dir, &staging, port).await {
        return Err(match std::fs::remove_dir_all(&staging) {
            Ok(()) => err.context("PGlite import failed; DATA_DIR is unchanged"),
            Err(_) if !staging.exists() => {
                err.context("PGlite import failed; DATA_DIR is unchanged")
            }
            Err(e) => err.context(format!(
                "PGlite import failed; DATA_DIR is unchanged, the partial import at {} could not be removed ({e})",
                staging.display()
            )),
        });
    }
    std::fs::rename(data_dir, &original_dir)
        .with_context(|| format!("cannot move {} aside", data_dir.display()))?;
    sync_dir(parent(data_dir))?;
    // The Node backend may have been started (and stopped) during the
    // conversion. Moved aside, the original can no longer be opened under
    // DATA_DIR; it must be as copied and held by no process.
    let changed = refuse_live_writer(&original_dir).err().or_else(|| {
        (fingerprint(&original_dir).ok().as_ref() != Some(&original)).then(|| {
            anyhow::anyhow!(
                "the PGlite database in DATA_DIR {} changed during the import: the old Octipus backend was started; stop the old Octipus process first, then retry",
                data_dir.display()
            )
        })
    });
    if let Some(err) = changed {
        return Err(match move_back(data_dir, &original_dir) {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(&staging);
                err.context("PGlite import stopped; DATA_DIR is unchanged")
            }
            Err(e) => err.context(format!("{e:#}")),
        });
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut name = data_dir.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".pglite-backup-{secs}"));
    let backup = parent(data_dir).join(name);
    write_marker(&marker, &backup)?;
    activate(data_dir, &staging, &marker, &backup)
}

/// Return the moved-aside original to `data_dir`; the staging cluster beside
/// it stays unverified and is dropped by the caller or the next run.
fn move_back(data_dir: &Path, original_dir: &Path) -> anyhow::Result<()> {
    let undo = || -> anyhow::Result<()> {
        anyhow::ensure!(
            !data_dir.exists(),
            "{} was recreated meanwhile",
            data_dir.display()
        );
        std::fs::rename(original_dir, data_dir)?;
        sync_dir(parent(data_dir))
    };
    undo().with_context(|| {
        format!(
            "PGlite import stopped, and the original could not be moved back: it is at {}; move it back to DATA_DIR {} by hand",
            original_dir.display(),
            data_dir.display()
        )
    })
}

/// Every file under `dir` with its size and modification time: a write
/// changes at least one of them.
fn fingerprint(dir: &Path) -> anyhow::Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in
            std::fs::read_dir(&d).with_context(|| format!("cannot read {}", d.display()))?
        {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                let rel = entry.path().strip_prefix(dir)?.to_path_buf();
                out.push((rel, meta.len(), meta.modified()?));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The exclusive advisory lock for `data_dir`'s import, held until the file
/// is dropped. Waits up to [`LOCK_WAIT`] for another process. The file is
/// never removed: a waiter would hold the removed inode while a newcomer
/// locks a fresh one.
async fn lock(data_dir: &Path) -> anyhow::Result<std::fs::File> {
    let name = data_dir.file_name().unwrap_or_default().to_string_lossy();
    let path = parent(data_dir).join(format!(".{name}.pglite-import.lock"));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let started = std::time::Instant::now();
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
        if !waited {
            waited = true;
            tracing::info!(lock = %path.display(), "waiting for another process importing the PGlite database");
        }
        anyhow::ensure!(
            started.elapsed() < LOCK_WAIT,
            "another Octipus process has held {} for {} minutes while importing the PGlite database in {}; let it finish or stop it, then retry",
            path.display(),
            LOCK_WAIT.as_secs() / 60,
            data_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Refuse while the Node backend still runs on `data_dir`. PGlite writes
/// `postmaster.pid` with the fake PID -42, removes it on a clean close and
/// keeps relation files open while running. So with that file present, any
/// other process holding a file under `data_dir` open is a live writer, as is
/// a live positive PID in it; without either, a killed process left it.
fn refuse_live_writer(data_dir: &Path) -> anyhow::Result<()> {
    let pid_file = data_dir.join("postmaster.pid");
    if !pid_file.exists() {
        return Ok(());
    }
    // ponytail: Linux `/proc` (WSL2 and Docker included); processes of other
    // users are invisible. Elsewhere the lock file must go by hand.
    anyhow::ensure!(
        Path::new("/proc/self/fd").is_dir(),
        "{} exists and running processes cannot be inspected here; stop the old Octipus process first, or remove that file if none runs",
        pid_file.display()
    );
    let me = std::process::id();
    let mut pids = holders(data_dir, me);
    let first = std::fs::read(&pid_file).ok().and_then(|b| {
        String::from_utf8_lossy(&b)
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
    });
    pids.extend(first.filter(|&p| p != me && Path::new("/proc").join(p.to_string()).exists()));
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return Ok(());
    }
    let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
    anyhow::bail!(
        "the old Octipus backend is still running on DATA_DIR {} (process {}); stop the old Octipus process first, then retry",
        data_dir.display(),
        pids.join(", ")
    )
}

/// Processes other than `me` with a file under `data_dir` open.
fn holders(data_dir: &Path, me: u32) -> Vec<u32> {
    let Ok(dir) = data_dir.canonicalize() else {
        return Vec::new();
    };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    procs
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != me)
        .filter(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                fds.filter_map(Result::ok)
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t.starts_with(&dir)))
            })
        })
        .collect()
}

/// [`run`] when `data_dir` holds a PGlite cluster or an unfinished
/// activation, so every embedded entry point (`serve`, `migrate`, `seed`,
/// `setup`, `octi update`) upgrades a Node install on its first start.
///
/// # Errors
/// As [`run`].
pub async fn upgrade_if_needed(data_dir: &Path, port: u16) -> anyhow::Result<()> {
    if !unfinished(data_dir) {
        return Ok(());
    }
    tracing::info!(data_dir = %data_dir.display(), "importing the Node backend's PGlite database");
    if let Some(backup) = run(data_dir, port).await? {
        tracing::info!(
            data_dir = %data_dir.display(),
            backup = %backup.display(),
            "PGlite database imported. The backup can be removed once verified."
        );
    } else {
        tracing::info!(
            data_dir = %data_dir.display(),
            "PGlite database already imported by another process"
        );
    }
    Ok(())
}

/// The staging directory and the verified marker, siblings of `data_dir`.
fn staging_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
    let name = data_dir.file_name().unwrap_or_default().to_string_lossy();
    let parent = parent(data_dir);
    (
        parent.join(format!(".{name}.pglite-import")),
        parent.join(format!(".{name}.pglite-import.verified")),
    )
}

/// Where the original waits, moved aside, for the guard's verdict.
fn original_path(data_dir: &Path) -> PathBuf {
    let name = data_dir.file_name().unwrap_or_default().to_string_lossy();
    parent(data_dir).join(format!(".{name}.pglite-import.original"))
}

/// A PGlite `DATA_DIR`, or an import interrupted after it was moved aside.
fn unfinished(data_dir: &Path) -> bool {
    embedded::is_pglite(data_dir)
        || staging_paths(data_dir).1.is_file()
        || original_path(data_dir).is_dir()
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn marker_tmp(marker: &Path) -> PathBuf {
    let mut tmp = marker.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// The backup path a complete marker names: a `<DATA_DIR name>.pglite-backup-*`
/// sibling of `data_dir`. `None` for a missing, partial or foreign marker.
fn read_marker(data_dir: &Path, marker: &Path) -> Option<PathBuf> {
    let backup = PathBuf::from(String::from_utf8(std::fs::read(marker).ok()?).ok()?);
    let name = backup.file_name()?.to_str()?;
    let prefix = format!("{}.pglite-backup-", data_dir.file_name()?.to_string_lossy());
    (backup.parent() == Some(parent(data_dir))
        && name.len() > prefix.len()
        && name.starts_with(&prefix))
    .then_some(backup)
}

/// The marker naming `backup`, written atomically: absent or complete.
fn write_marker(marker: &Path, backup: &Path) -> anyhow::Result<()> {
    let path = backup.to_str().context("DATA_DIR is no UTF-8 path")?;
    let tmp = marker_tmp(marker);
    write_synced(&tmp, path.as_bytes())?;
    std::fs::rename(&tmp, marker).with_context(|| format!("cannot write {}", marker.display()))?;
    sync_dir(parent(marker))
}

/// Switch the verified `staging` into place, after the guard passed and the
/// marker naming `backup` was written. Each step is idempotent, so a rerun
/// after any interruption completes it.
fn activate(
    data_dir: &Path,
    staging: &Path,
    marker: &Path,
    backup: &Path,
) -> anyhow::Result<PathBuf> {
    let parent = parent(data_dir);
    let backup = backup.to_path_buf();
    let original_dir = original_path(data_dir);
    if original_dir.is_dir() {
        std::fs::rename(&original_dir, &backup)
            .with_context(|| format!("cannot move {} to the backup", original_dir.display()))?;
        sync_dir(parent)?;
    }
    if staging.exists() {
        anyhow::ensure!(
            !data_dir.exists(),
            "cannot activate the imported database: {} still exists",
            data_dir.display()
        );
        std::fs::rename(staging, data_dir)
            .with_context(|| format!("cannot move {} into place", staging.display()))?;
        sync_dir(parent)?;
    }
    anyhow::ensure!(
        data_dir.join("postgres").is_dir(),
        "the imported database is missing from {}; the PGlite original is at {}",
        data_dir.display(),
        backup.display()
    );
    std::fs::remove_file(marker).with_context(|| format!("cannot remove {}", marker.display()))?;
    sync_dir(parent)?;
    Ok(backup)
}

fn write_synced(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut file =
        std::fs::File::create(path).with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()
        .with_context(|| format!("cannot sync {}", path.display()))
}

/// Make renames in `dir` durable (no-op where directories cannot be opened).
fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("cannot sync {}", dir.display()))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

async fn convert(source_dir: &Path, staging: &Path, port: u16) -> anyhow::Result<()> {
    let scratch = tempfile::Builder::new()
        .prefix(".octipus-pglite-import-")
        .tempdir_in(parent(staging))
        .context("cannot create the scratch directory")?;
    let copy = scratch.path().join("pglite");
    copy_dir(source_dir, &copy)?;
    let version = std::fs::read_to_string(copy.join("PG_VERSION"))
        .context("cannot read PG_VERSION of the PGlite copy")?;
    let db = embedded::start(staging, port).await?;
    let result = async {
        let server = match version.trim() {
            "18" => db.bin_dir(),
            "17" => embedded::install_legacy(&scratch.path().join("postgres-17"))?,
            other => anyhow::bail!(
                "PGlite database of Postgres {other}: only Postgres 17 (Octipus v0.1, v0.2) and 18 (v0.3 and later) are supported"
            ),
        };
        let mut source = Source::start(&server, &copy, scratch.path()).await?;
        let dumped = match source.use_data_database(&db.bin_dir()).await {
            Ok(()) => dump(&db, &source, scratch.path()).await,
            Err(err) => Err(err),
        };
        source.stop().await;
        let (dump_file, source) = dumped?;
        restore(&db, &dump_file, scratch.path()).await?;
        let target = digests(&db.bin_dir(), &db.admin_conn()).await?;
        if target != source {
            anyhow::bail!(
                "restored data differs from the PGlite source:\n{}",
                diff(&source, &target)
            );
        }
        tracing::info!(tables = source.lines().count(), "PGlite data verified");
        anyhow::Ok(())
    }
    .await;
    let stopped = db.stop().await;
    result?;
    stopped
}

/// `pg_dump` of the PGlite copy plus the source's table digests.
async fn dump(db: &Embedded, source: &Source, dir: &Path) -> anyhow::Result<(PathBuf, String)> {
    let file = dir.join("pglite.dump");
    let conn = source.conn();
    let out = pg(&db.bin_dir(), "pg_dump", &conn)
        .args(["--format=custom", "--no-owner", "--no-privileges", "--file"])
        .arg(&file)
        .output()
        .await
        .context("cannot run pg_dump")?;
    check("pg_dump", &out)?;
    let source = digests(&db.bin_dir(), &conn).await?;
    Ok((file, source))
}

/// Restore as the application role. Extensions need a superuser: they are
/// created up front and their entries skipped. `BYPASSRLS` is lent for the
/// load only, since tables with `FORCE ROW LEVEL SECURITY` reject the owner's
/// `COPY` otherwise; `embedded::start` resets it on every start as well.
async fn restore(db: &Embedded, dump: &Path, dir: &Path) -> anyhow::Result<()> {
    let bin = db.bin_dir();
    let out = Command::new(bin.join("pg_restore"))
        .arg("--list")
        .arg(dump)
        .output()
        .await
        .context("cannot run pg_restore")?;
    check("pg_restore --list", &out)?;
    let (list, extensions) = restore_list(&String::from_utf8_lossy(&out.stdout))?;
    let list_file = dir.join("restore.list");
    std::fs::write(&list_file, list)?;
    let mut setup = String::new();
    for ext in &extensions {
        let _ = write!(setup, "CREATE EXTENSION IF NOT EXISTS \"{ext}\";");
    }
    let _ = write!(setup, "ALTER ROLE {APP_ROLE} BYPASSRLS;");
    let admin = db.admin_conn();
    psql(&bin, &admin, &setup).await?;
    let out = pg(&bin, "pg_restore", &db.app_conn())
        .args([
            "--no-owner",
            "--no-privileges",
            "--exit-on-error",
            "--single-transaction",
        ])
        .arg("--use-list")
        .arg(&list_file)
        .arg(dump)
        .output()
        .await
        .context("cannot run pg_restore")?;
    let reset = psql(&bin, &admin, &format!("ALTER ROLE {APP_ROLE} NOBYPASSRLS;")).await;
    check("pg_restore", &out)?;
    reset.map(drop)
}

/// The `pg_restore --list` without extension entries (and their comments),
/// and the extension names. Names are checked: they end up in SQL.
fn restore_list(list: &str) -> anyhow::Result<(String, Vec<String>)> {
    let mut kept = String::new();
    let mut extensions = Vec::new();
    for line in list.lines() {
        // `<id>; <tableoid> <oid> <type> <schema> <name> <owner>`
        let fields: Vec<&str> = line
            .split_once("; ")
            .map(|(_, rest)| rest.split(' ').collect())
            .unwrap_or_default();
        match fields.as_slice() {
            [_, _, "EXTENSION", _, name, ..] => {
                anyhow::ensure!(
                    name.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "unexpected extension name {name:?}"
                );
                extensions.push((*name).to_owned());
            }
            [_, _, "COMMENT", _, "EXTENSION", ..] => {}
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    Ok((kept, extensions))
}

/// One `<table> <rows>:<digest>` line per table, digest over the rows' text
/// in UTC, order-independent.
async fn digests(bin: &Path, conn: &Conn) -> anyhow::Result<String> {
    let tables = psql(bin, conn, TABLES_SQL).await?;
    let mut sql = String::from("SET TimeZone = 'UTC';\n");
    for t in tables.lines().filter(|t| !t.is_empty()) {
        let label = t.replace('\'', "''");
        let _ = writeln!(
            sql,
            "SELECT '{label}', count(*) || ':' || coalesce(md5(string_agg(md5(x::text), '' ORDER BY md5(x::text) COLLATE \"C\")), '') FROM {t} x;"
        );
    }
    psql(bin, conn, &sql).await
}

fn diff(source: &str, target: &str) -> String {
    let mut out = String::new();
    for line in source.lines().filter(|l| !target.lines().any(|t| t == *l)) {
        let _ = writeln!(out, "  source: {line}");
    }
    for line in target.lines().filter(|l| !source.lines().any(|s| s == *l)) {
        let _ = writeln!(out, "  target: {line}");
    }
    out
}

/// A connecting client tool: the password goes in its environment, never in
/// argv (see [`Conn`]).
fn pg(bin: &Path, tool: &str, conn: &Conn) -> Command {
    let mut cmd = Command::new(bin.join(tool));
    cmd.arg("--dbname")
        .arg(&conn.info)
        .env("PGPASSWORD", conn.password.expose())
        .env_remove("PGPASSFILE");
    cmd
}

/// Run `sql` as a script (every statement's rows are printed, unlike `-c`).
async fn psql(bin: &Path, conn: &Conn, sql: &str) -> anyhow::Result<String> {
    use tokio::io::AsyncWriteExt as _;
    let mut child = pg(bin, "psql", conn)
        .args([
            "-X",
            "-q",
            "-A",
            "-t",
            "-F",
            " ",
            "-v",
            "ON_ERROR_STOP=1",
            "-f",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot run psql")?;
    let mut stdin = child.stdin.take().context("no psql stdin")?;
    stdin.write_all(sql.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await.context("psql failed")?;
    check("psql", &out)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn check(what: &str, out: &std::process::Output) -> anyhow::Result<()> {
    anyhow::ensure!(
        out.status.success(),
        "{what} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// `pg_control` of Postgres 17 and 18 (`pg_control_version` 1700, 1800):
/// `float8ByVal` sits at the same offset; the CRC-32C over everything before
/// it moved by 4 bytes in 18 (`default_char_signedness`).
const FLOAT8_BYVAL_AT: usize = 248;
const CRC_AT: [(u32, usize); 2] = [(1700, 288), (1800, 292)];

/// CRC-32C (Castagnoli), as `pg_control` carries it.
fn crc32c(bytes: &[u8]) -> u32 {
    // ponytail: bitwise, 300 bytes once per import; table-driven if it ever runs hot.
    !bytes.iter().fold(!0_u32, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            (c >> 1) ^ (0x82F6_3B78 & (c & 1).wrapping_neg())
        })
    })
}

/// Mark a wasm32 `pg_control` as written by a 64-bit server; false when it
/// already was one (nothing else to correct then).
fn patch_control(control: &mut [u8]) -> anyhow::Result<bool> {
    let u32_at = |c: &[u8], at: usize| u32::from_le_bytes([c[at], c[at + 1], c[at + 2], c[at + 3]]);
    anyhow::ensure!(control.len() >= 296, "pg_control is truncated");
    let version = u32_at(control, 8);
    let Some(&(_, crc_at)) = CRC_AT.iter().find(|(v, _)| *v == version) else {
        anyhow::bail!(
            "pg_control version {version} is neither Postgres 17's nor 18's; this PGlite is not one Octipus shipped"
        );
    };
    anyhow::ensure!(
        u32_at(control, crc_at) == crc32c(&control[..crc_at]),
        "pg_control checksum mismatch"
    );
    match control[FLOAT8_BYVAL_AT] {
        1 => return Ok(false),
        0 => {}
        other => anyhow::bail!("unexpected float8ByVal {other} in pg_control"),
    }
    control[FLOAT8_BYVAL_AT] = 1;
    let crc = crc32c(&control[..crc_at]);
    control[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
    Ok(true)
}

/// Oids of the built-in types a 64-bit server passes by value and PGlite by
/// reference: the bundled server's own bootstrap catalog marks them
/// `FLOAT8PASSBYVAL`.
fn byval_types(bki: &str) -> anyhow::Result<Vec<u32>> {
    let oids: Vec<u32> = bki
        .lines()
        .filter(|l| l.contains(" FLOAT8PASSBYVAL "))
        .filter_map(|l| l.strip_prefix("insert ( ")?.split(' ').next()?.parse().ok())
        .collect();
    anyhow::ensure!(
        !oids.is_empty(),
        "postgres.bki lists no FLOAT8PASSBYVAL type"
    );
    Ok(oids)
}

/// Single-user SQL (one statement per line) correcting the catalogs of a
/// PGlite database for a 64-bit server:
/// - `pg_type.typbyval` / `pg_attribute.attbyval` of the 8-byte types and
///   domains over them;
/// - every `pg_node_tree` (defaults, views, policies, checks, index
///   expressions, ...): a `Const` of those types becomes by-value, and a
///   by-value `Const` (written with a 4-byte `Datum`) gets the 4 high bytes a
///   64-bit `Datum` has. The temporary text-to-`pg_node_tree` cast is dropped
///   again, so the dump does not carry it.
fn catalog_fix_sql(types: &[u32]) -> String {
    let list = types
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    [
        "BEGIN;".to_owned(),
        format!(
            "CREATE TEMP TABLE octipus_byval AS WITH RECURSIVE t(oid) AS (SELECT oid FROM pg_type WHERE oid IN ({list}) \
             UNION SELECT d.oid FROM pg_type d JOIN t ON d.typbasetype = t.oid) SELECT oid FROM t;"
        ),
        "UPDATE pg_type SET typbyval = true WHERE oid IN (SELECT oid FROM octipus_byval);".to_owned(),
        "UPDATE pg_attribute SET attbyval = true WHERE atttypid IN (SELECT oid FROM octipus_byval);".to_owned(),
        "CREATE CAST (text AS pg_node_tree) WITHOUT FUNCTION;".to_owned(),
        r"DO $$ DECLARE r record; types text; BEGIN SELECT string_agg(oid::text, '|') INTO types FROM octipus_byval; FOR r IN SELECT a.attrelid::regclass AS rel, a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE a.atttypid = 'pg_node_tree'::regtype AND c.relkind = 'r' AND c.relnamespace = 'pg_catalog'::regnamespace AND NOT a.attisdropped LOOP EXECUTE format('UPDATE %s SET %I = regexp_replace(regexp_replace(%I::text, %L, %L, %L), %L, %L, %L)::pg_node_tree WHERE %I IS NOT NULL', r.rel, r.attname, r.attname, '(\{CONST :consttype (?:' || types || ') :consttypmod -?\d+ :constcollid \d+ :constlen 8 :constbyval )false', '\1true', 'g', '(:constbyval true :constisnull false :location -?\d+ :constvalue \d+ \[(?: -?\d+){4}) \]', '\1 0 0 0 0 ]', 'g', r.attname); END LOOP; END $$;".to_owned(),
        "DROP CAST (text AS pg_node_tree);".to_owned(),
        "COMMIT;".to_owned(),
    ]
    .join("\n")
        + "\n"
}

/// Turn the scratch copy `dir` of a PGlite cluster into one the bundled
/// 64-bit server opens. Only the copy changes.
async fn make_native(bin: &Path, dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    // PGlite's settings, lock file and relation cache are not the native
    // server's: the copy runs with defaults, local trust (socket only, in a
    // private directory) and a rebuilt cache.
    for stale in ["postmaster.pid", "postmaster.opts", "postgresql.auto.conf"] {
        match std::fs::remove_file(dir.join(stale)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    std::fs::write(dir.join("postgresql.conf"), "")?;
    std::fs::write(dir.join("pg_hba.conf"), "local all all trust\n")?;
    remove_relcache_init(dir)?;
    let control_file = dir.join("global/pg_control");
    let mut control = std::fs::read(&control_file)
        .with_context(|| format!("cannot read {}", control_file.display()))?;
    if !patch_control(&mut control)? {
        return Ok(());
    }
    std::fs::write(&control_file, &control)?;
    let bki = bin.parent().unwrap_or(bin).join("share/postgres.bki");
    let bki =
        std::fs::read_to_string(&bki).with_context(|| format!("cannot read {}", bki.display()))?;
    let sql = catalog_fix_sql(&byval_types(&bki)?);
    // `pg_type` and `pg_attribute` are per database: both candidates.
    for database in PGLITE_DATABASES {
        let mut child = Command::new(bin.join("postgres"))
            .arg("--single")
            .arg("-D")
            .arg(dir)
            .args(["-c", "exit_on_error=on", "-c", "autovacuum=off", database])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot run postgres --single")?;
        let mut stdin = child.stdin.take().context("no postgres stdin")?;
        tokio::io::AsyncWriteExt::write_all(&mut stdin, sql.as_bytes()).await?;
        drop(stdin);
        let out = child.wait_with_output().await?;
        check(
            &format!("postgres --single (catalog correction of {database})"),
            &out,
        )?;
    }
    remove_relcache_init(dir)
}

/// `pg_internal.init` files cache catalog rows; the server rebuilds them.
fn remove_relcache_init(dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            remove_relcache_init(&path)?;
        } else if path.file_name().is_some_and(|n| n == "pg_internal.init") {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// The bundled server running the corrected PGlite copy. It listens on a Unix
/// socket in a private (0700) directory only: no TCP port, no other user.
struct Source {
    child: Child,
    bin: PathBuf,
    dir: PathBuf,
    socket: tempfile::TempDir,
    /// The one of [`PGLITE_DATABASES`] that holds tables.
    database: &'static str,
}

impl Source {
    async fn start(bin: &Path, dir: &Path, scratch: &Path) -> anyhow::Result<Self> {
        make_native(bin, dir).await?;
        // Socket paths are limited to ~100 bytes: a short directory of its own.
        let socket = tempfile::Builder::new()
            .prefix("octipus-pglite-")
            .tempdir()
            .context("cannot create the socket directory")?;
        let sock = socket.path().to_string_lossy();
        anyhow::ensure!(
            !sock.contains(['"', ',', '\'', '\\']),
            "unusable temporary directory {sock}"
        );
        let log = scratch.join("source.log");
        let child = Command::new(bin.join("postgres"))
            .arg("-D")
            .arg(dir)
            .args(["-c", "listen_addresses=", "-c", "autovacuum=off", "-c"])
            .arg(format!("unix_socket_directories=\"{sock}\""))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log)?)
            .kill_on_drop(true)
            .spawn()
            .context("cannot run postgres")?;
        let mut source = Self {
            child,
            bin: bin.to_path_buf(),
            dir: dir.to_path_buf(),
            socket,
            database: PGLITE_DB,
        };
        if let Err(err) = source.ready().await {
            source.stop().await;
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            return Err(err.context(format!("the PGlite copy did not start:\n{}", log.trim())));
        }
        Ok(source)
    }

    /// The database holding the application's tables; an error when none or
    /// both do, so an empty import is never verified as complete.
    /// `client`: the bundled Postgres 18 tools (the 17 bundle has no `psql`).
    async fn use_data_database(&mut self, client: &Path) -> anyhow::Result<()> {
        let mut found = Vec::new();
        for database in PGLITE_DATABASES {
            self.database = database;
            let tables = psql(client, &self.conn(), TABLES_SQL).await?;
            if tables.lines().any(|t| !t.is_empty()) {
                found.push(database);
            }
        }
        match found[..] {
            [database] => {
                self.database = database;
                Ok(())
            }
            [] => anyhow::bail!("the PGlite database holds no tables; nothing to import"),
            _ => anyhow::bail!(
                "both PGlite databases {} hold tables; cannot tell which one Octipus used",
                PGLITE_DATABASES.join(" and ")
            ),
        }
    }

    async fn ready(&mut self) -> anyhow::Result<()> {
        for _ in 0..600 {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("postgres exited ({status})");
            }
            let ok = Command::new(self.bin.join("pg_isready"))
                .arg("-q")
                .arg("-h")
                .arg(self.socket.path())
                .args(["-d", PGLITE_DB, "-U", PGLITE_DB])
                .status()
                .await
                .context("cannot run pg_isready")?;
            if ok.success() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("postgres was not ready within 60 s")
    }

    fn conn(&self) -> Conn {
        let host = self.socket.path().to_string_lossy().replace('\'', "\\'");
        Conn {
            info: format!("host='{host}' user={PGLITE_DB} dbname={}", self.database),
            password: Secret::new(""),
        }
    }

    async fn stop(&mut self) {
        let stopped = Command::new(self.bin.join("pg_ctl"))
            .args(["stop", "-m", "fast", "-w", "-D"])
            .arg(&self.dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success());
        if !stopped {
            let _ = self.child.start_kill();
        }
        let _ = self.child.wait().await;
    }
}

/// Recursive copy of a PGlite directory (plain files and directories only).
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &dest)
                .with_context(|| format!("cannot copy {}", entry.path().display()))?;
        } else {
            anyhow::bail!(
                "unexpected non-file {} in the PGlite directory",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_marker_requires_a_named_backup_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let (_, marker) = staging_paths(&data);
        assert_eq!(read_marker(&data, &marker), None);

        let backup = tmp.path().join("data.pglite-backup-1");
        std::fs::write(&marker, backup.to_str().unwrap()).unwrap();
        assert_eq!(read_marker(&data, &marker), Some(backup));

        let missing_suffix = tmp.path().join("data.pglite-backup-");
        let foreign = tmp.path().join("other/data.pglite-backup-1");
        for invalid in [
            b"".as_slice(),
            b"\xff",
            missing_suffix.to_str().unwrap().as_bytes(),
            foreign.to_str().unwrap().as_bytes(),
        ] {
            std::fs::write(&marker, invalid).unwrap();
            assert_eq!(read_marker(&data, &marker), None, "{invalid:?}");
        }
    }

    #[test]
    fn verification_marker_replaces_an_abandoned_temporary_write() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let (_, marker) = staging_paths(&data);
        let pending = marker_tmp(&marker);
        let backup = tmp.path().join("data.pglite-backup-1");

        std::fs::write(&pending, backup.to_str().unwrap()).unwrap();
        assert_eq!(read_marker(&data, &marker), None);

        let next_backup = tmp.path().join("data.pglite-backup-22");
        write_marker(&marker, &next_backup).unwrap();
        assert_eq!(read_marker(&data, &marker), Some(next_backup));
        assert!(!pending.exists());
    }

    #[test]
    fn client_tools_get_the_password_in_their_environment_not_argv() {
        let conn = Conn {
            info: "host=127.0.0.1 port=1 user=postgres dbname=octipus".into(),
            password: Secret::new("pw-4f1c9e"),
        };
        for tool in ["psql", "pg_dump", "pg_restore"] {
            let cmd = pg(Path::new("/bin"), tool, &conn);
            let cmd = cmd.as_std();
            assert!(
                cmd.get_args()
                    .all(|a| !a.to_string_lossy().contains("pw-4f1c9e")),
                "{tool} argv carries the password"
            );
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == "PGPASSWORD" && v.is_some_and(|v| v == "pw-4f1c9e"))
            );
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == "PGPASSFILE" && v.is_none())
            );
        }
    }

    #[test]
    fn restore_list_preserves_empty_archives_and_non_extension_comments() {
        assert_eq!(restore_list("").unwrap(), (String::new(), vec![]));
        let list = "; archive\n230; 1259 16400 TABLE public t postgres\n\
                    231; 0 0 COMMENT public TABLE t postgres\n";
        assert_eq!(restore_list(list).unwrap(), (list.to_owned(), vec![]));
        assert!(restore_list("2; 3079 1 EXTENSION - ünïcödé \n").is_err());
    }

    #[test]
    fn digest_diff_ignores_table_order_but_reports_missing_extra_and_changed_rows() {
        let source = "public.a 2:abc\npublic.b 0:\n";
        assert!(diff(source, "public.b 0:\npublic.a 2:abc\n").is_empty());
        assert_eq!(
            diff(source, "public.a 3:def\npublic.c 1:xyz\n"),
            concat!(
                "  source: public.a 2:abc\n",
                "  source: public.b 0:\n",
                "  target: public.a 3:def\n",
                "  target: public.c 1:xyz\n"
            )
        );
        assert!(diff("", "").is_empty());
    }

    #[test]
    fn copy_preserves_nested_binary_files_empty_dirs_and_source() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source with spaces");
        let target = tmp.path().join("target with spaces");
        std::fs::create_dir_all(source.join("ünïcödé/empty")).unwrap();
        let bytes = [0, 10, 128, 255];
        std::fs::write(source.join("ünïcödé/rows.bin"), bytes).unwrap();
        copy_dir(&source, &target).unwrap();
        assert!(target.join("ünïcödé/empty").is_dir());
        assert_eq!(
            std::fs::read(target.join("ünïcödé/rows.bin")).unwrap(),
            bytes
        );
        std::fs::write(target.join("ünïcödé/rows.bin"), b"changed").unwrap();
        assert_eq!(
            std::fs::read(source.join("ünïcödé/rows.bin")).unwrap(),
            bytes
        );
    }

    #[test]
    fn restore_list_drops_extension_entries() {
        let list = ";\n; Archive created\n2; 3079 16385 EXTENSION - vector \n3; 0 0 COMMENT - EXTENSION vector \n\
                    230; 1259 16400 TABLE public t postgres\n4; 3079 1 EXTENSION - uuid-ossp \n";
        let (kept, ext) = restore_list(list).unwrap();
        assert_eq!(ext, ["vector", "uuid-ossp"]);
        assert_eq!(
            kept,
            ";\n; Archive created\n230; 1259 16400 TABLE public t postgres\n"
        );
        assert!(restore_list("2; 3079 1 EXTENSION - x\";drop \n").is_err());
    }

    #[test]
    fn control_patch_flips_float8_byval_once_and_keeps_the_checksum_valid() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        // Postgres 17 (v0.1/v0.2 PGlite) and 18: the CRC sits at 288 and 292.
        for (version, crc_at) in CRC_AT {
            let mut control = vec![0_u8; 8192];
            control[8..12].copy_from_slice(&version.to_le_bytes());
            control[100] = 7;
            let crc = crc32c(&control[..crc_at]);
            control[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
            let wasm = control.clone();
            assert!(patch_control(&mut control).unwrap());
            assert_eq!(control[FLOAT8_BYVAL_AT], 1);
            assert_eq!(control[100], 7);
            assert_eq!(
                control[crc_at..crc_at + 4],
                crc32c(&control[..crc_at]).to_le_bytes()
            );
            assert!(!patch_control(&mut control).unwrap(), "already native");

            let mut corrupt = wasm.clone();
            corrupt[100] = 8;
            assert!(patch_control(&mut corrupt).is_err());
            let mut other = wasm;
            other[8..12].copy_from_slice(&1600_u32.to_le_bytes());
            assert!(patch_control(&mut other).is_err());
        }
        assert!(patch_control(&mut [0; 16]).is_err());
    }

    #[test]
    fn control_patch_rejects_an_invalid_byval_flag_without_mutating_the_copy() {
        let (version, crc_at) = CRC_AT[1];
        let mut control = vec![0_u8; crc_at + 4];
        control[8..12].copy_from_slice(&version.to_le_bytes());
        control[FLOAT8_BYVAL_AT] = 2;
        let crc = crc32c(&control[..crc_at]);
        control[crc_at..].copy_from_slice(&crc.to_le_bytes());
        let untouched = control.clone();

        assert_eq!(
            patch_control(&mut control).unwrap_err().to_string(),
            "unexpected float8ByVal 2 in pg_control"
        );
        assert_eq!(control, untouched);
        assert_eq!(
            patch_control(&mut control[..crc_at + 3])
                .unwrap_err()
                .to_string(),
            "pg_control is truncated"
        );
        assert_eq!(control, untouched);
    }

    #[test]
    fn byval_types_come_from_the_bootstrap_catalog() {
        let bki = "create pg_type 1247\n\
                   insert ( 16 bool 11 10 1 t b B t t ',' 0 - 0 1000 )\n\
                   insert ( 20 int8 11 10 8 FLOAT8PASSBYVAL b N f t ',' 0 - 0 1016 )\n\
                   insert ( 1184 timestamptz 11 10 8 FLOAT8PASSBYVAL b D t t ',' 0 )\n";
        assert_eq!(byval_types(bki).unwrap(), [20, 1184]);
        assert!(byval_types("insert ( 16 bool )\n").is_err());
        let sql = catalog_fix_sql(&[20, 1184]);
        assert!(sql.contains("oid IN (20,1184)"));
        assert!(
            sql.lines().all(|l| !l.trim().is_empty()),
            "one statement per line"
        );
        assert!(sql.starts_with("BEGIN;\n") && sql.ends_with("COMMIT;\n"));
    }
}
