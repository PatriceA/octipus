//! `maintenance-evidence.ts`: verification evidence bound to the source it
//! was recorded for. A tests, a build and an independent review verdict
//! count toward activation only for the exact source fingerprint (every
//! tracked and unignored file's path, size and bytes) and runtime binding
//! they were recorded under; an edit expires them.

use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use octipus_tools::ToolContext;
use octipus_tools::paths::is_inside;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::maintenance::{Host, Run, directory, result_json, run};
use crate::AppState;

/// Source larger than this cannot be verified.
const SOURCE_LIMIT: usize = 128 * 1024 * 1024;
/// `execFile`'s `maxBuffer` for the file list.
const LIST_LIMIT: usize = 8 * 1024 * 1024;
const REQUIRED: [&str; 3] = [
    "maintenance:tests",
    "maintenance:build",
    "maintenance:review",
];

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The tracked and unignored paths of `root`, as git lists them. The
/// listing is capped while it streams, and neither the user's nor the
/// checkout's own exclude configuration is trusted to hide a file: the
/// excludes file is neutralised here, and `info/exclude` is hashed by
/// [`scan`].
fn list_source(root: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        // The checkout's own config is not trusted to run anything (`fsmonitor`).
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.excludesFile=/dev/null",
        ])
        .args(["-C", root])
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git could not run: {e}"))?;
    let mut stderr = child.stderr.take().ok_or("git has no stderr")?;
    // Drained concurrently so a chatty git cannot stall on a full pipe.
    let errors = std::thread::spawn(move || {
        let mut head = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut head);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&head).trim().to_owned()
    });
    let mut list = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or("git has no stdout")?
        .take(LIST_LIMIT as u64 + 1)
        .read_to_end(&mut list);
    if read.is_err() || list.len() > LIST_LIMIT {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let errors = errors.join().unwrap_or_default();
    if read.is_err() || list.len() > LIST_LIMIT || !status.success() {
        return Err(format!("Maintenance source could not be listed: {errors}"));
    }
    Ok(list)
}

/// A file's bytes into `hash`, the length checked against what is left of
/// the verification limit before anything is read.
fn hash_file(
    hash: &mut Sha256,
    file: std::fs::File,
    len: u64,
    remaining: &mut u64,
) -> Result<(), String> {
    if len > *remaining {
        return Err("Maintenance source exceeds verification limit".into());
    }
    *remaining -= len;
    let copied = std::io::copy(&mut file.take(len), hash).map_err(|e| e.to_string())?;
    if copied != len {
        return Err("Maintenance source changed while it was verified".into());
    }
    Ok(())
}

/// `maintenanceSourceFingerprint(root)` and the paths it covers: `root` is
/// a real path. Every listed path's kind, executable bit, size and bytes
/// count; a symlink must stay inside `root`; a nested repository or an
/// unreadable entry fails the scan rather than being skipped.
fn scan(root: &str) -> Result<(String, BTreeSet<String>), String> {
    let list = list_source(root)?;
    let mut paths: Vec<String> = list
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut hash = Sha256::new();
    // The checkout's own exclude file decides which files are listed.
    let found = Command::new("git")
        .args(["-C", root, "rev-parse", "--git-path", "info/exclude"])
        .output()
        .map_err(|e| format!("git could not run: {e}"))?;
    if !found.status.success() {
        return Err("Maintenance source is not a git checkout".into());
    }
    let exclude = Path::new(root).join(String::from_utf8_lossy(&found.stdout).trim());
    match std::fs::read(&exclude) {
        Ok(data) if data.len() <= LIST_LIMIT => {
            hash.update(format!("exclude\0{}\0", data.len()));
            hash.update(&data);
        }
        Ok(_) => return Err("Maintenance source exceeds verification limit".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => hash.update("exclude\0none\0"),
        Err(e) => return Err(e.to_string()),
    }
    let mut remaining = SOURCE_LIMIT as u64;
    let mut covered = BTreeSet::new();
    for path in paths {
        let full = Path::new(root).join(&path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hash.update(format!("deleted:{path}\0"));
                continue;
            }
            Err(e) => return Err(format!("{path}: {e}")),
        };
        let kind = meta.file_type();
        if kind.is_dir() {
            return Err(format!(
                "Maintenance source contains a nested repository: {path}"
            ));
        }
        if kind.is_symlink() {
            let target = std::fs::read_link(&full).map_err(|e| format!("{path}: {e}"))?;
            hash.update(format!("link:{path}\0{}\0", target.to_string_lossy()));
            // A dangling link points at nothing yet; one that resolves must stay inside.
            if let Ok(real) = std::fs::canonicalize(&full) {
                if !is_inside(root, &real.to_string_lossy()) {
                    return Err(format!(
                        "Maintenance source symlink leaves the root: {path}"
                    ));
                }
                if real.is_file() {
                    let file = std::fs::File::open(&real).map_err(|e| format!("{path}: {e}"))?;
                    let len = file.metadata().map_err(|e| e.to_string())?.len();
                    hash_file(&mut hash, file, len, &mut remaining)?;
                }
            }
            covered.insert(path);
            continue;
        }
        if !kind.is_file() {
            // A socket, device or FIFO: never opened (a FIFO would block), recorded by kind.
            hash.update(format!("special:{path}\0"));
            continue;
        }
        let real = std::fs::canonicalize(&full).map_err(|e| format!("{path}: {e}"))?;
        if !is_inside(root, &real.to_string_lossy()) {
            return Err(format!("Maintenance source path leaves the root: {path}"));
        }
        let file = std::fs::File::open(&real).map_err(|e| format!("{path}: {e}"))?;
        let opened = file.metadata().map_err(|e| e.to_string())?;
        if !opened.is_file() {
            return Err(format!(
                "Maintenance source changed while it was verified: {path}"
            ));
        }
        hash.update(format!(
            "{path}\0{}\0{}\0",
            opened.permissions().mode() & 0o111 != 0,
            opened.len()
        ));
        hash_file(&mut hash, file, opened.len(), &mut remaining)?;
        covered.insert(path);
    }
    Ok((hex(&hash.finalize()), covered))
}

/// `maintenanceSourceFingerprint(root)`.
///
/// # Errors
/// Git cannot list the source, it exceeds the verification limit, or an
/// entry cannot be verified.
pub(crate) fn fingerprint(root: &str) -> Result<String, String> {
    scan(root).map(|(f, _)| f)
}

/// Before the detached launcher runs `bin/octi`: it is a plain executable
/// file inside `root` (no symlink anywhere on its path), and the source the
/// accepted evidence covers (`expected`) still includes it unchanged.
///
/// # Errors
/// What is wrong with the launcher or the evidence.
pub(crate) fn check_launcher(root: &str, expected: &str) -> Result<(), String> {
    let (current, covered) = scan(root)?;
    if current != expected || !covered.contains("bin/octi") {
        return Err("The launcher is not part of the verified source".into());
    }
    launcher_file(root)
}

/// The launcher's own file checks, repeated right before it is started.
///
/// # Errors
/// A launcher that is not a plain executable file at `root/bin/octi`.
pub(crate) fn launcher_file(root: &str) -> Result<(), String> {
    let path = Path::new(root).join("bin/octi");
    let real = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
    let meta = std::fs::metadata(&real).map_err(|e| e.to_string())?;
    if real != path || !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err("The launcher is not a plain executable file inside the root".into());
    }
    Ok(())
}

async fn fingerprint_of(root: &str) -> Result<String, String> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || fingerprint(&root))
        .await
        .map_err(|e| e.to_string())?
}

/// One `verification_evidence` row, as acceptance reads it.
pub(crate) struct Row {
    pub passed: bool,
    pub detail: Value,
    /// `created_at` in microseconds since the epoch.
    pub at: i64,
}

/// `assertMaintenanceAcceptance`'s verdict: each of tests, build and review
/// has, for exactly this root, binding and source fingerprint, a newest
/// verdict that passed and no failing one at or after it.
pub(crate) fn accepted(rows: &[Row], root: &str, binding: &str, fingerprint: &str) -> bool {
    REQUIRED.iter().all(|scope| {
        let mut matching: Vec<&Row> = rows
            .iter()
            .filter(|r| {
                let d = &r.detail;
                d["checkScope"] == *scope
                    && d["root"] == root
                    && d["binding"] == binding
                    && d["fingerprint"] == fingerprint
            })
            .collect();
        matching.sort_by_key(|r| std::cmp::Reverse(r.at));
        matching
            .first()
            .is_some_and(|f| f.passed && !matching.iter().any(|r| !r.passed && r.at >= f.at))
    })
}

/// `assertMaintenanceAcceptance`: the current fingerprint when accepted.
///
/// # Errors
/// Node's message when the evidence does not cover the current source.
pub(crate) async fn assert_acceptance(
    db: &PgPool,
    session: &str,
    root: &str,
    binding: &str,
) -> Result<String, String> {
    let current = fingerprint_of(root).await?;
    let found: Vec<(bool, Option<String>, i64)> = sqlx::query_as(
        "SELECT passed, detail::text, (extract(epoch FROM created_at) * 1000000)::bigint
           FROM verification_evidence WHERE session_id = $1::uuid",
    )
    .bind(session)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let rows: Vec<Row> = found
        .into_iter()
        .map(|(passed, detail, at)| Row {
            passed,
            detail: detail
                .and_then(|d| serde_json::from_str(&d).ok())
                .unwrap_or(Value::Null),
            at,
        })
        .collect();
    if accepted(&rows, root, binding, &current) {
        Ok(current)
    } else {
        Err(
            "Activation needs passing tests, build and independent review for the current source"
                .into(),
        )
    }
}

/// `recordMaintenanceCheck`: run `command` in the runtime and record its
/// verdict for the source as it was before and after (an edit while it ran
/// fails it).
///
/// # Errors
/// Node's refusals.
pub(crate) async fn record_check(
    state: &AppState,
    ctx: &ToolContext,
    root: &str,
    kind: &str,
    command: &str,
    activation: Option<&str>,
) -> Result<Value, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let runtime = host.runtime(&ctx.user_id).map_err(|e| fail(&e))?;
    let root = directory(&runtime, root).map_err(|e| fail(&e))?;
    if octipus_tools::companion::maintenance_profile(db, &host.caller(ctx))
        .await
        .is_none()
    {
        return Err(fail("Unapproved maintenance source"));
    }
    if kind == "activation" && activation.is_none() {
        return Err(fail("Activation check needs a receipt"));
    }
    let before = fingerprint_of(&root).await.map_err(|e| fail(&e))?;
    let result = run(
        state,
        ctx,
        Run {
            command: command.to_owned(),
            cwd: root.clone(),
            timeout_ms: Some(1_800_000),
            network: true,
            use_shell: true,
        },
    )
    .await?;
    // The command ran: from here a failure is an unknown outcome, not a refusal.
    let after = fingerprint_of(&root).await.map_err(ToolError::Failed)?;
    let unchanged = before == after;
    let passed = result.exit_code == Some(0) && !result.killed && unchanged;
    let scope = match (kind, activation) {
        ("activation", Some(id)) => format!("activation:{id}"),
        _ => format!("maintenance:{kind}"),
    };
    let detail = json!({
        "checkScope": scope, "root": root, "fingerprint": before, "binding": runtime.binding,
        "command": command, "exitCode": result.exit_code,
    });
    let id = insert(db, &ctx.session_id, passed, &detail).await?;
    Ok(json!({ "evidenceId": id, "passed": passed, "result": result_json(&result) }))
}

async fn insert(
    db: &PgPool,
    session: &str,
    passed: bool,
    detail: &Value,
) -> Result<String, octipus_tools::ToolError> {
    sqlx::query_scalar(
        "INSERT INTO verification_evidence (session_id, kind, passed, detail)
         VALUES ($1::uuid, 'adhoc', $2, $3::jsonb) RETURNING id::text",
    )
    .bind(session)
    .bind(passed)
    .bind(detail.to_string())
    .fetch_one(db)
    .await
    .map_err(|e| octipus_tools::ToolError::Failed(e.to_string()))
}

/// `recordMaintenanceReview`: a verdict from an independent child reviewer
/// of this session. The root implementer, or an agent with no parent in
/// this session, cannot approve its own change.
///
/// # Errors
/// Node's refusals.
pub(crate) async fn record_review(
    state: &AppState,
    ctx: &ToolContext,
    root: &str,
    passed: bool,
    summary: &str,
) -> Result<Value, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let runtime = host.runtime(&ctx.user_id).map_err(|e| fail(&e))?;
    let root = directory(&runtime, root).map_err(|e| fail(&e))?;
    if octipus_tools::companion::maintenance_profile(db, &host.caller(ctx))
        .await
        .is_none()
    {
        return Err(fail("Unapproved maintenance review"));
    }
    let worker: Option<Option<String>> = sqlx::query_scalar(
        "SELECT parent_agent_id FROM agents WHERE id = $1 AND session_id = $2::uuid
           AND user_id = $3 AND status = 'running'",
    )
    .bind(&ctx.agent_id)
    .bind(&ctx.session_id)
    .bind(&ctx.user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| fail(&e.to_string()))?;
    let parent = match worker.flatten() {
        Some(p) if !ctx.root => p,
        _ => {
            return Err(fail(
                "Maintenance review must come from an independent child reviewer",
            ));
        }
    };
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM agents WHERE id = $1 AND session_id = $2::uuid AND user_id = $3",
    )
    .bind(&parent)
    .bind(&ctx.session_id)
    .bind(&ctx.user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| fail(&e.to_string()))?;
    if found.is_none() {
        return Err(fail("Reviewer parent is unavailable"));
    }
    let fingerprint = fingerprint_of(&root).await.map_err(|e| fail(&e))?;
    let detail = json!({
        "checkScope": "maintenance:review", "root": root, "fingerprint": fingerprint,
        "binding": runtime.binding, "reviewer": ctx.agent_id, "parent": parent, "summary": summary,
    });
    let id = insert(db, &ctx.session_id, passed, &detail).await?;
    Ok(json!({ "evidenceId": id, "passed": passed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/srv/octipus";
    const BINDING: &str = "bind";

    fn row(scope: &str, passed: bool, fp: &str, at: i64) -> Row {
        Row {
            passed,
            detail: json!({ "checkScope": scope, "root": ROOT, "binding": BINDING, "fingerprint": fp }),
            at,
        }
    }

    fn all(fp: &str) -> Vec<Row> {
        REQUIRED.iter().map(|s| row(s, true, fp, 10)).collect()
    }

    #[test]
    fn acceptance_needs_all_three_for_this_source() {
        assert!(accepted(&all("a"), ROOT, BINDING, "a"));
        // A source change (new fingerprint) expires every verdict.
        assert!(!accepted(&all("a"), ROOT, BINDING, "b"));
        // Another binding or root does not count.
        assert!(!accepted(&all("a"), ROOT, "other", "a"));
        assert!(!accepted(&all("a"), "/elsewhere", BINDING, "a"));
        // Review missing.
        let mut rows = all("a");
        rows.pop();
        assert!(!accepted(&rows, ROOT, BINDING, "a"));
        // A later failure supersedes; a later pass restores.
        let mut rows = all("a");
        rows.push(row("maintenance:build", false, "a", 20));
        assert!(!accepted(&rows, ROOT, BINDING, "a"));
        rows.push(row("maintenance:build", true, "a", 30));
        assert!(accepted(&rows, ROOT, BINDING, "a"));
        // A failure recorded for an older source never blocks the current one.
        let mut rows = all("b");
        rows.push(row("maintenance:tests", false, "a", 99));
        assert!(accepted(&rows, ROOT, BINDING, "b"));
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn an_edit_changes_the_fingerprint_so_stale_evidence_stops_counting() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "one").unwrap();
        git(&root, &["add", "a.txt"]);
        let root_s = root.to_string_lossy().into_owned();
        let before = fingerprint(&root_s).unwrap();
        assert_eq!(before, fingerprint(&root_s).unwrap());
        let rows: Vec<Row> = REQUIRED
            .iter()
            .map(|s| Row {
                passed: true,
                detail: json!({ "checkScope": s, "root": root_s, "binding": BINDING, "fingerprint": before }),
                at: 1,
            })
            .collect();
        assert!(accepted(&rows, &root_s, BINDING, &before));
        // Edit a tracked file, then add an untracked one: each changes it.
        std::fs::write(root.join("a.txt"), "two").unwrap();
        let edited = fingerprint(&root_s).unwrap();
        assert_ne!(before, edited);
        assert!(!accepted(&rows, &root_s, BINDING, &edited));
        std::fs::write(root.join("b.txt"), "new").unwrap();
        assert_ne!(edited, fingerprint(&root_s).unwrap());
        // A tracked file removed is `deleted:`, not skipped.
        std::fs::remove_file(root.join("a.txt")).unwrap();
        assert!(fingerprint(&root_s).is_ok());
    }

    fn repo() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q"]);
        let s = root.to_string_lossy().into_owned();
        (dir, root, s)
    }

    #[test]
    fn an_oversized_file_is_refused_before_it_is_read() {
        let (_d, root, s) = repo();
        // Sparse: 129 MiB of length, no bytes on disk, and nothing may be buffered.
        let big = std::fs::File::create(root.join("big.bin")).unwrap();
        big.set_len(SOURCE_LIMIT as u64 + 1024 * 1024).unwrap();
        let err = fingerprint(&s).unwrap_err();
        assert!(err.contains("verification limit"), "{err}");
    }

    #[test]
    fn editing_the_exclude_file_or_the_exec_bit_changes_the_fingerprint() {
        let (_d, root, s) = repo();
        std::fs::write(root.join("a.sh"), "x").unwrap();
        std::fs::write(root.join("hidden.txt"), "x").unwrap();
        let plain = fingerprint(&s).unwrap();
        std::fs::write(root.join(".git/info/exclude"), "hidden.txt\n").unwrap();
        let excluded = fingerprint(&s).unwrap();
        assert_ne!(plain, excluded);
        std::fs::set_permissions(root.join("a.sh"), PermissionsExt::from_mode(0o755)).unwrap();
        assert_ne!(excluded, fingerprint(&s).unwrap());
    }

    #[test]
    fn a_symlink_out_of_the_root_fails_the_scan() {
        let (_d, root, s) = repo();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("link")).unwrap();
        let err = fingerprint(&s).unwrap_err();
        assert!(err.contains("leaves the root"), "{err}");
        // Inside the root is fine, and a FIFO is recorded without being opened.
        std::fs::remove_file(root.join("link")).unwrap();
        std::fs::write(root.join("real"), "r").unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(root.join("pipe"))
                .status()
                .unwrap()
                .success()
        );
        assert!(fingerprint(&s).is_ok());
    }

    #[test]
    fn the_launcher_must_be_a_verified_plain_executable() {
        let (_d, root, s) = repo();
        std::fs::create_dir(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/octi"), "#!/bin/sh\n").unwrap();
        let fp = fingerprint(&s).unwrap();
        assert!(check_launcher(&s, &fp).is_err(), "not executable");
        std::fs::set_permissions(root.join("bin/octi"), PermissionsExt::from_mode(0o755)).unwrap();
        let fp = fingerprint(&s).unwrap();
        assert!(check_launcher(&s, &fp).is_ok());
        assert!(check_launcher(&s, "stale").is_err());
        // Hidden from the listing: not covered.
        std::fs::write(root.join(".git/info/exclude"), "bin/octi\n").unwrap();
        let hidden = fingerprint(&s).unwrap();
        assert!(check_launcher(&s, &hidden).is_err());
    }
}
