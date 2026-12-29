//! Opt-in git worktree isolation for coding CLI children
//! (`src/core/swarm/worktree.ts`, `swarm.worktreeIsolation`).
//!
//! Each qualifying child gets its own worktree on its own branch
//! (`octipus/<id>`); on completion the framework records what it produced
//! (branch, head, diff stat) and tries to merge it back. The safety rules of
//! the Node module hold here unchanged:
//!
//! - Every git call is an argument vector, never a shell string; the only
//!   caller-supplied value reaching a path or ref is the id, validated to
//!   `[A-Za-z0-9][A-Za-z0-9_-]{0,63}`.
//! - Every call runs with hooks disabled, fsmonitor off and signing off
//!   ([`SERVER_GIT_CONFIG`]), and starts no program the repository's own
//!   configuration names ([`crate::repo_git`]).
//! - Tree-mutating commands get a long timeout; a failed merge is aborted.
//! - A merge is attempted only when the project is on a branch, clean, not
//!   mid-merge and still contains the base commit. A conflict is aborted and
//!   the branch kept; branches are deleted only with `git branch -d`.
//! - A worktree is never removed while its HEAD is on no local branch, nor
//!   while it holds uncommitted changes.
//!
//! The pipeline-lane helpers of the Node module (`commitWorktree`,
//! `mergeWorktree`, `rollbackProject`, `adoptWorktree`, …) are not ported
//! here: Rust lanes use [`crate::pipeline_lanes::GitLanes`].

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{ChildResult, ChildStatus};
use crate::repo_git::guard::Vars;
use octipus_core::swarm::SwarmConfig;

pub const WORKTREE_BRANCH_PREFIX: &str = "octipus/";

/// Read-only commands: short, a hang must not hold a child's completion.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Commands that write a tree: long, a kill mid-write is the worse outcome.
const MUTATE_TIMEOUT: Duration = Duration::from_mins(15);

/// Prepended to every git call: `-c` so nothing in the user's repo changes.
pub const SERVER_GIT_CONFIG: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "commit.gpgsign=false",
];

#[derive(Debug, Default)]
struct GitOut {
    ok: bool,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Read,
    Mutate,
}

/// `runGit`: never fails; a missing binary or a timeout reads as `ok: false`.
///
/// Git runs in its own process group: `worktree add` forks a checkout that
/// holds the index lock, so a timeout kills the whole group and returns only
/// once every member holding git's pipes has exited.
async fn run_git(cwd: &Path, args: &[String], vars: &Vars, timeout: Duration) -> GitOut {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(crate::repo_git::environment(false))
        .envs(vars.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let out = match cmd.spawn() {
        Ok(child) => {
            let pid = child
                .id()
                .and_then(|p| rustix::process::Pid::from_raw(p.cast_signed()));
            let mut out = std::pin::pin!(child.wait_with_output());
            if let Ok(r) = tokio::time::timeout(timeout, &mut out).await {
                Some(r)
            } else {
                // The leader is unreaped until `out` finishes, so its pid
                // still names this group.
                if let Some(pid) = pid {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = out.await;
                None
            }
        }
        Err(e) => Some(Err(e)),
    };
    match out {
        Some(Ok(o)) => GitOut {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            timed_out: false,
        },
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound && cwd.is_dir() => {
            tracing::warn!("git binary not found; git-backed features unavailable");
            GitOut {
                stderr: "git not found".to_owned(),
                ..GitOut::default()
            }
        }
        Some(Err(e)) => GitOut {
            stderr: e.to_string(),
            ..GitOut::default()
        },
        None => GitOut {
            timed_out: true,
            ..GitOut::default()
        },
    }
}

async fn git(cwd: &Path, args: &[&str], mode: Mode) -> Result<GitOut, String> {
    let dir = cwd.to_owned();
    let untracked = crate::repo_git::changes_index(args);
    let guard = tokio::task::spawn_blocking(move || crate::repo_git::open(&dir, untracked))
        .await
        .map_err(|e| e.to_string())??;
    let mut options = SERVER_GIT_CONFIG.map(str::to_owned).to_vec();
    if mode == Mode::Mutate
        && matches!(args.first(), Some(&("commit" | "merge")))
        && !args.contains(&"--abort")
    {
        // Honour configured identity; supply only values git has none for.
        for (key, fallback) in [
            ("user.name", "Octipus agent"),
            ("user.email", "octipus-agent@localhost"),
        ] {
            if !guard.entries().any(|e| e.key == key && !e.value.is_empty()) {
                options.extend(["-c".to_owned(), format!("{key}={fallback}")]);
            }
        }
    }
    let run: Vec<&str> = options
        .iter()
        .map(String::as_str)
        .chain(args.iter().copied())
        .collect();
    let (full, vars) = guard.run(0, &run, false)?;
    let timeout = if mode == Mode::Mutate {
        MUTATE_TIMEOUT
    } else {
        READ_TIMEOUT
    };
    let mut out = run_git(cwd, &full, &vars, timeout).await;
    out.stderr = guard.shown(&out.stderr);
    // The copy git works with lasts as long as the run, also a dropped one's.
    tokio::task::spawn_blocking(move || guard.settle())
        .await
        .map_err(|e| e.to_string())??;
    Ok(out)
}

/// A read: an identity lookup never happens, so it cannot fail.
async fn read(cwd: &Path, args: &[&str]) -> GitOut {
    git(cwd, args, Mode::Read).await.unwrap_or_default()
}

async fn must(cwd: &Path, args: &[&str], mode: Mode) -> Result<String, String> {
    let r = git(cwd, args, mode).await?;
    if r.ok {
        Ok(r.stdout)
    } else {
        Err(format!(
            "git {} failed{}: {}",
            args.join(" "),
            if r.timed_out { " (timed out)" } else { "" },
            r.stderr.trim()
        ))
    }
}

fn path_str(p: &Path) -> Result<&str, String> {
    p.to_str()
        .ok_or_else(|| format!("path is not UTF-8: {}", p.display()))
}

/// Where worktrees live: `OCTIPUS_WORKTREES_DIR` when absolute, else
/// `~/.octipus/worktrees`.
#[must_use]
pub fn worktrees_root() -> PathBuf {
    match std::env::var_os("OCTIPUS_WORKTREES_DIR").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => std::env::home_dir()
            .unwrap_or_default()
            .join(".octipus")
            .join("worktrees"),
    }
}

#[must_use]
pub fn is_valid_worktree_id(id: &str) -> bool {
    let b = id.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

/// The canonical repo root when `dir` IS a git top level, else `None`: a
/// sub-folder of a larger repo does not qualify.
pub async fn git_top_level_of(dir: &Path) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() || !dir.exists() {
        return None;
    }
    let r = read(dir, &["rev-parse", "--show-toplevel"]).await;
    let top = r.stdout.trim();
    if !r.ok || top.is_empty() {
        return None;
    }
    let real_top = fs::canonicalize(top).ok()?;
    (fs::canonicalize(dir).ok()? == real_top).then_some(real_top)
}

/// Tracked uncommitted changes (or a merge in progress); a failure reads as yes.
pub async fn has_tracked_changes(repo: &Path) -> bool {
    if read(repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .await
        .ok
    {
        return true;
    }
    let r = read(repo, &["status", "--porcelain", "--untracked-files=no"]).await;
    !r.ok || !r.stdout.trim().is_empty()
}

/// Work that is only in the worktree `cwd`, untracked files included; a
/// failure reads as yes.
pub async fn has_uncommitted(cwd: &Path) -> bool {
    let r = read(cwd, &["status", "--porcelain"]).await;
    !r.ok || !r.stdout.trim().is_empty()
}

async fn is_ancestor(repo: &Path, a: &str, b: &str) -> bool {
    read(repo, &["merge-base", "--is-ancestor", a, b]).await.ok
}

async fn rev_parse(cwd: &Path, rev: &str) -> Option<String> {
    let r = read(
        cwd,
        &["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")],
    )
    .await;
    let s = r.stdout.trim();
    (r.ok && !s.is_empty()).then(|| s.to_owned())
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHandle {
    pub id: String,
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    /// Commit the worktree was created from — the diff baseline.
    pub base_sha: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    Merged,
    Conflict,
    SkippedDirty,
    SkippedDetached,
    SkippedMoved,
    SkippedStatus,
    SkippedOtherAttempt,
    NoChanges,
    Failed,
}

impl MergeOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Conflict => "conflict",
            Self::SkippedDirty => "skipped_dirty",
            Self::SkippedDetached => "skipped_detached",
            Self::SkippedMoved => "skipped_moved",
            Self::SkippedStatus => "skipped_status",
            Self::SkippedOtherAttempt => "skipped_other_attempt",
            Self::NoChanges => "no_changes",
            Self::Failed => "failed",
        }
    }
}

/// `WorktreeReport`: what the parent is told about a child's worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeReport {
    pub branch: String,
    pub worktree_path: String,
    pub base_sha: String,
    pub head_sha: String,
    /// `git diff --shortstat base..head`.
    pub diff_stat: String,
    pub files_changed: u64,
    pub merge: MergeOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_detail: Option<String>,
    /// False only once merged and deleted.
    pub branch_kept: bool,
    /// A ref created or moved so detached work stays reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_ref: Option<String>,
}

impl WorktreeReport {
    /// `formatWorktreeBlock`: the receipt's worktree line.
    #[must_use]
    pub fn block(&self) -> String {
        let esc = |v: &str| {
            v.replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let detail = self
            .merge_detail
            .as_deref()
            .map(|d| format!(" detail=\"{}\"", esc(d)))
            .unwrap_or_default();
        format!(
            "\n<worktree branch=\"{}\" head=\"{}\" merge=\"{}\" filesChanged=\"{}\" diffStat=\"{}\" branchKept=\"{}\"{detail}/>",
            esc(&self.branch),
            short(&self.head_sha),
            self.merge.as_str(),
            self.files_changed,
            esc(&self.diff_stat),
            self.branch_kept
        )
    }
}

// ── Ownership ──────────────────────────────────────────────────────────
// In process: ids whose child still runs here. Across processes: an
// `<id>.pid` file beside the worktree, so another server's reaper never
// judges a worktree whose owner is alive.

static LIVE: LazyLock<Mutex<HashMap<String, PathBuf>>> = LazyLock::new(Mutex::default);

fn live() -> std::sync::MutexGuard<'static, HashMap<String, PathBuf>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn pid_file(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{id}.pid"))
}

fn pid_alive(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        return Path::new("/proc").join(pid.to_string()).exists();
    }
    // EPERM: the process exists but belongs to someone else — alive.
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            o.status.success() || String::from_utf8_lossy(&o.stderr).contains("not permitted")
        })
}

fn owned_by_live_process(root: &Path, id: &str) -> bool {
    if live().contains_key(id) {
        return true;
    }
    fs::read_to_string(pid_file(root, id))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|pid| pid > 0 && pid != std::process::id() && pid_alive(pid))
}

#[must_use]
pub fn is_worktree_live(id: &str) -> bool {
    live().contains_key(id)
}

/// Stop owning a worktree without removing it.
pub fn release_worktree(id: &str) {
    if let Some(root) = live().remove(id) {
        let _ = fs::remove_file(pid_file(&root, id));
    }
}

/// Releases ownership unless disarmed: a failed or cancelled (dropped)
/// `create_worktree` must not leave a LIVE entry the reaper skips forever.
struct OwnerGuard(Option<String>);

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        if let Some(id) = &self.0 {
            release_worktree(id);
        }
    }
}

/// One merge at a time per repo: two children finishing together share one
/// index.
// ponytail: one lock per repo, never evicted; a handful of repos per server.
static REPO_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

fn repo_lock(repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
    REPO_LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(repo.to_path_buf())
        .or_default()
        .clone()
}

/// Create `<root>/<id>` as a worktree of `repo_root` on a new branch
/// `octipus/<id>` at HEAD (or `base_ref`). `root` defaults to
/// [`worktrees_root`].
///
/// # Errors
/// Any failure; the caller falls back to the shared tree.
pub async fn create_worktree(
    repo_root: &Path,
    id: &str,
    root: Option<&Path>,
    link_node_modules: bool,
    base_ref: Option<&str>,
) -> Result<WorktreeHandle, String> {
    if !is_valid_worktree_id(id) {
        return Err(format!("invalid worktree id: {id:?}"));
    }
    let top = git_top_level_of(repo_root)
        .await
        .ok_or_else(|| format!("not a git repository root: {}", repo_root.display()))?;
    let root = root.map_or_else(worktrees_root, Path::to_path_buf);
    if !root.is_absolute() || root.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "worktree root must be absolute: {}",
            root.display()
        ));
    }
    let path = root.join(id);
    if path.exists() {
        return Err(format!("worktree path already exists: {}", path.display()));
    }
    fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;

    let branch = format!("{WORKTREE_BRANCH_PREFIX}{id}");
    let base_sha = rev_parse(&top, base_ref.unwrap_or("HEAD"))
        .await
        .ok_or_else(|| match base_ref {
            Some(r) => format!("repository has no commit {r}: {}", top.display()),
            None => format!("repository has no HEAD commit: {}", top.display()),
        })?;
    // Owned before git creates it, so no reaper sees a half-born worktree.
    live().insert(id.to_owned(), root.clone());
    let owner = OwnerGuard(Some(id.to_owned()));
    fs::write(pid_file(&root, id), std::process::id().to_string())
        .map_err(|e| format!("cannot write owner pid: {e}"))?;
    // The checkout is a `git reset --hard`; dropping the
    // command would SIGKILL only the parent and orphan that reset mid-write,
    // still holding the new worktree's index lock. So the add runs in its own
    // task that also owns the guard: a cancelled create lets git finish and
    // releases ownership only once nothing writes the tree any more.
    let args = [
        "worktree".to_owned(),
        "add".to_owned(),
        "--no-checkout".to_owned(),
        "-b".to_owned(),
        branch.clone(),
        path_str(&path)?.to_owned(),
        base_sha.clone(),
    ];
    let git_top = top.clone();
    let wt = path_str(&path)?.to_owned();
    let (added, mut owner) = tokio::spawn(async move {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut added = must(&git_top, &args, Mode::Mutate).await;
        if added.is_ok() {
            // The files, as git does it, by the settings that were judged.
            added = must(Path::new(&wt), &CHECKOUT_WORKTREE, Mode::Mutate).await;
        }
        // git rolls back its own failures; a timed-out checkout is killed
        // instead and leaves a half-written tree with a stale index lock.
        // No handle was returned, so no child work can be in it.
        if added.is_err() && Path::new(&wt).exists() {
            let rm = ["worktree", "remove", "--force", "--force", wt.as_str()];
            if let Err(e) = must(&git_top, &rm, Mode::Mutate).await {
                tracing::warn!(%e, path = wt, "Swarm worktree: failed checkout not removed");
            }
        }
        (added, owner)
    })
    .await
    .map_err(|e| format!("git worktree add task failed: {e}"))?;
    added?;
    if link_node_modules {
        link_shim(&top, &path).await;
    }
    owner.0 = None;
    tracing::info!(id, repo_root = %top.display(), path = %path.display(), branch, "Swarm worktree created");
    Ok(WorktreeHandle {
        id: id.to_owned(),
        repo_root: top,
        path,
        branch,
        base_sha,
    })
}

/// What fills a worktree made with `--no-checkout`, as `git worktree add`
/// itself does it.
pub(crate) const CHECKOUT_WORKTREE: [&str; 4] =
    ["reset", "--hard", "--quiet", "--no-recurse-submodules"];

const SHIM: &str = "node_modules";
const EXCLUDE_LINE: &str = "/node_modules";

/// `linkNodeModules`: `<wt>/node_modules` as one symlink to the repo's —
/// SHARED, an install inside the worktree writes into the real one. Kept out
/// of git via the common `info/exclude`; removed again if still not ignored.
async fn link_shim(repo_root: &Path, wt: &Path) {
    let src = repo_root.join(SHIM);
    let dest = wt.join(SHIM);
    if !src.is_dir() || dest.exists() {
        return;
    }
    if let Err(err) = try_link_shim(&src, wt).await {
        tracing::warn!(%err, wt = %wt.display(), "Swarm worktree: node_modules symlink not created");
        remove_shim(repo_root, wt);
    }
}

async fn try_link_shim(src: &Path, wt: &Path) -> Result<(), String> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, wt.join(SHIM)).map_err(|e| e.to_string())?;
    #[cfg(not(unix))]
    return Err(format!("symlinks unsupported here: {}", src.display()));
    if read(wt, &["check-ignore", "-q", SHIM]).await.ok {
        return Ok(());
    }
    let rel = must(wt, &["rev-parse", "--git-path", "info/exclude"], Mode::Read).await?;
    let exclude = wt.join(rel.trim());
    let current = fs::read_to_string(&exclude).unwrap_or_default();
    if !current.lines().any(|l| l.trim() == EXCLUDE_LINE) {
        if let Some(dir) = exclude.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let lead = if !current.is_empty() && !current.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let text = format!(
            "{current}{lead}# Added by Octipus swarm worktrees: keeps their node_modules symlink out of git status\n{EXCLUDE_LINE}\n"
        );
        fs::write(&exclude, text).map_err(|e| e.to_string())?;
    }
    if !read(wt, &["check-ignore", "-q", SHIM]).await.ok {
        return Err("node_modules symlink is not ignored — removed".to_owned());
    }
    Ok(())
}

/// Unlink the shim — only a symlink pointing at the repo's `node_modules`.
fn remove_shim(repo_root: &Path, wt: &Path) {
    let dest = wt.join(SHIM);
    let is_link = fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink());
    if is_link
        && fs::read_link(&dest).is_ok_and(|t| wt.join(t) == repo_root.join(SHIM))
        && let Err(err) = fs::remove_file(&dest)
    {
        tracing::warn!(%err, wt = %wt.display(), "Swarm worktree: could not remove node_modules symlink");
    }
}

/// Where the worktree HEAD points when it left its own branch.
async fn off_branch(path: &Path, branch: &str) -> Option<String> {
    let on = read(path, &["symbolic-ref", "-q", "HEAD"]).await.stdout;
    let on = on.trim();
    if on == format!("refs/heads/{branch}") {
        None
    } else if on.is_empty() {
        Some("detached".to_owned())
    } else {
        Some(on.to_owned())
    }
}

/// `finishWorktree`: commit what the child left uncommitted, report it, and
/// — when `merge` and safe — merge its branch into the project's branch.
///
/// # Errors
/// A git command that had to succeed failed.
pub async fn finish_worktree(
    h: &WorktreeHandle,
    merge: bool,
    skip_reason: Option<MergeOutcome>,
    label: Option<&str>,
) -> Result<WorktreeReport, String> {
    let mut report = WorktreeReport {
        branch: h.branch.clone(),
        worktree_path: h.path.to_string_lossy().into_owned(),
        base_sha: h.base_sha.clone(),
        head_sha: h.base_sha.clone(),
        diff_stat: String::new(),
        files_changed: 0,
        merge: MergeOutcome::NoChanges,
        merge_detail: None,
        branch_kept: true,
        kept_ref: None,
    };
    // The child moved its worktree onto another ref: change nothing and let
    // `remove_worktree` pin that HEAD.
    if let Some(off) = off_branch(&h.path, &h.branch).await {
        report.head_sha = rev_parse(&h.path, "HEAD")
            .await
            .unwrap_or_else(|| h.base_sha.clone());
        report.merge = MergeOutcome::Failed;
        report.merge_detail = Some(format!(
            "worktree HEAD is no longer on {} ({off})",
            h.branch
        ));
        return Ok(report);
    }
    if has_uncommitted(&h.path).await {
        must(&h.path, &["add", "-A"], Mode::Mutate).await?;
        if !read(&h.path, &["diff", "--no-ext-diff", "--cached", "--quiet"])
            .await
            .ok
        {
            let extra = label.map(|l| format!("\n\n{l}")).unwrap_or_default();
            let msg = format!("octipus: uncommitted work from swarm child {}{extra}", h.id);
            must(
                &h.path,
                &["commit", "--no-verify", "-m", &msg],
                Mode::Mutate,
            )
            .await?;
        }
    }
    must(&h.path, &["rev-parse", "HEAD"], Mode::Read)
        .await?
        .trim()
        .clone_into(&mut report.head_sha);
    if report.head_sha == h.base_sha {
        return Ok(report);
    }
    let range = [h.base_sha.as_str(), report.head_sha.as_str()];
    must(
        &h.path,
        &["diff", "--shortstat", range[0], range[1]],
        Mode::Read,
    )
    .await?
    .trim()
    .clone_into(&mut report.diff_stat);
    report.files_changed = must(
        &h.path,
        &["diff", "--name-only", range[0], range[1]],
        Mode::Read,
    )
    .await?
    .lines()
    .filter(|l| !l.is_empty())
    .count() as u64;
    if !merge {
        report.merge = skip_reason.unwrap_or(MergeOutcome::SkippedStatus);
        return Ok(report);
    }
    let lock = repo_lock(&h.repo_root);
    let _held = lock.lock().await;
    let (outcome, detail) = merge_into(h).await;
    report.merge = outcome;
    report.merge_detail = detail;
    Ok(report)
}

async fn abort_if_merging(repo: &Path) -> Option<String> {
    if !read(repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .await
        .ok
    {
        return None;
    }
    let abort = git(repo, &["merge", "--abort"], Mode::Mutate)
        .await
        .unwrap_or_default();
    if abort.ok {
        return Some("aborted".to_owned());
    }
    tracing::error!(repo = %repo.display(), stderr = abort.stderr, "Swarm worktree: merge --abort failed");
    Some(format!("abort FAILED: {}", abort.stderr.trim()))
}

async fn merge_into(h: &WorktreeHandle) -> (MergeOutcome, Option<String>) {
    let repo = &h.repo_root;
    let head = read(repo, &["symbolic-ref", "-q", "--short", "HEAD"]).await;
    let target = head.stdout.trim().to_owned();
    if !head.ok || target.is_empty() {
        return (
            MergeOutcome::SkippedDetached,
            Some("project is not on a branch".to_owned()),
        );
    }
    if has_tracked_changes(repo).await {
        return (
            MergeOutcome::SkippedDirty,
            Some("project has uncommitted changes or a merge in progress".to_owned()),
        );
    }
    // Merging into a branch that dropped the base would drag that history in.
    if !is_ancestor(repo, &h.base_sha, "HEAD").await {
        return (
            MergeOutcome::SkippedMoved,
            Some(format!(
                "{target} no longer contains the base {}",
                short(&h.base_sha)
            )),
        );
    }
    let r = match git(
        repo,
        &["merge", "--no-ff", "--no-edit", &h.branch],
        Mode::Mutate,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return (MergeOutcome::Failed, Some(e)),
    };
    if r.ok {
        return (MergeOutcome::Merged, Some(target));
    }
    if let Some(aborted) = abort_if_merging(repo).await {
        let why = if r.timed_out {
            "merge timed out".to_owned()
        } else {
            format!("merge conflict into {target}")
        };
        return (
            MergeOutcome::Conflict,
            Some(format!("{why}; {aborted}, branch kept")),
        );
    }
    // Refused before starting (e.g. would overwrite untracked files).
    let msg = if r.timed_out {
        "merge timed out".to_owned()
    } else if r.stderr.is_empty() {
        r.stdout.trim().to_owned()
    } else {
        r.stderr.trim().to_owned()
    };
    (MergeOutcome::Failed, Some(msg.chars().take(500).collect()))
}

/// `protectHead`: the worktree's HEAD outlives the worktree. Fine when a
/// local branch contains it; else fast-forward `octipus/<id>`; else pin it as
/// `octipus/<id>-detached`. `Ok(kept_ref)`.
async fn protect_head(repo: &Path, path: &Path, branch: &str) -> Result<Option<String>, String> {
    let sha = rev_parse(path, "HEAD")
        .await
        .ok_or("cannot read the worktree HEAD")?;
    let containing = read(
        repo,
        &[
            "for-each-ref",
            "--contains",
            &sha,
            "--format=%(refname)",
            "refs/heads/",
        ],
    )
    .await;
    if !containing.ok {
        return Err("cannot tell which branches contain the worktree HEAD".to_owned());
    }
    if !containing.stdout.trim().is_empty() {
        return Ok(None);
    }
    let branch_ref = format!("refs/heads/{branch}");
    if let Some(branch_sha) = rev_parse(repo, &branch_ref).await {
        // Compare-and-set: moves the branch only if nobody moved it meanwhile.
        if is_ancestor(repo, &branch_sha, &sha).await
            && git(
                repo,
                &["update-ref", &branch_ref, &sha, &branch_sha],
                Mode::Mutate,
            )
            .await
            .is_ok_and(|r| r.ok)
        {
            return Ok(Some(branch.to_owned()));
        }
    }
    let keep = format!("{branch}-detached");
    let keep_ref = format!("refs/heads/{keep}");
    // Empty old value: create only.
    if git(repo, &["update-ref", &keep_ref, &sha, ""], Mode::Mutate)
        .await
        .is_ok_and(|r| r.ok)
        || rev_parse(repo, &keep_ref).await.as_deref() == Some(sha.as_str())
    {
        return Ok(Some(keep));
    }
    Err(format!(
        "worktree HEAD {} is on no branch and could not be pinned",
        short(&sha)
    ))
}

/// `removeWorktree`'s answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removal {
    pub removed: bool,
    pub branch_deleted: bool,
    pub kept_ref: Option<String>,
    pub reason: Option<String>,
}

/// Remove the worktree, and its branch only when `merged` (`git branch -d`).
/// Refuses while HEAD would become unreachable or anything is uncommitted.
pub async fn remove_worktree(
    id: &str,
    repo_root: &Path,
    path: &Path,
    branch: &str,
    merged: bool,
) -> Removal {
    let refuse = |kept_ref: Option<String>, reason: String| {
        tracing::warn!(path = %path.display(), reason, "Swarm worktree kept");
        Removal {
            kept_ref,
            reason: Some(reason),
            ..Removal::default()
        }
    };
    let mut kept_ref = None;
    if path.exists() {
        match protect_head(repo_root, path, branch).await {
            Ok(k) => kept_ref = k,
            Err(reason) => return refuse(None, reason),
        }
        if has_uncommitted(path).await {
            return refuse(kept_ref, "uncommitted changes".to_owned());
        }
        remove_shim(repo_root, path);
        let Ok(p) = path_str(path) else {
            return refuse(kept_ref, format!("path is not UTF-8: {}", path.display()));
        };
        // Nothing is uncommitted; a plain remove also refuses build output
        // that is ignored.
        let r = read_mutate(repo_root, &["worktree", "remove", "--force", p]).await;
        if !r.ok {
            return refuse(kept_ref, r.stderr.trim().to_owned());
        }
    } else {
        read_mutate(repo_root, &["worktree", "prune"]).await;
    }
    // `-d`, never `-D`; never when the branch was just moved to keep work.
    let branch_deleted = merged
        && kept_ref.as_deref() != Some(branch)
        && read_mutate(repo_root, &["branch", "-d", branch]).await.ok;
    release_worktree(id);
    Removal {
        removed: true,
        branch_deleted,
        kept_ref,
        reason: None,
    }
}

/// Remove the finished swarm worktree `path` (a folder of `root`), only when
/// nothing goes with it: no run works in it, it holds no uncommitted,
/// untracked or ignored file, and its HEAD is on a remote, in the project's
/// checkout or in one of `pushed` (heads known to be on the remote). Its
/// branch is always kept.
///
/// # Errors
/// Why the worktree stays, in words for its owner.
pub async fn remove_if_nothing_lost(
    path: &Path,
    root: &Path,
    pushed: &[String],
) -> Result<(), String> {
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| is_valid_worktree_id(n))
        .ok_or("it is not one of Octipus's worktrees")?;
    let same_folder = |a: &Path, b: &Path| matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b);
    if !path.parent().is_some_and(|p| same_folder(p, root)) {
        return Err("it is not in Octipus's worktree folder".to_owned());
    }
    if owned_by_live_process(root, id) {
        return Err("a run still works in it".to_owned());
    }
    let common = read(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await;
    let common = PathBuf::from(common.stdout.trim())
        .components()
        .collect::<PathBuf>();
    if common.file_name().is_none_or(|n| n != ".git") {
        return Err("it is no git worktree any more".to_owned());
    }
    let repo = common.parent().ok_or("its project is not known")?;
    let status = read(
        path,
        &[
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ],
    )
    .await;
    if !status.ok {
        return Err(format!("git status failed: {}", status.stderr.trim()));
    }
    let shim = fs::symlink_metadata(path.join("node_modules")).is_ok_and(|m| m.is_symlink());
    let mut ignored = None;
    for line in status.stdout.lines().filter(|l| !l.is_empty()) {
        match line.strip_prefix("!! ") {
            Some("node_modules") if shim => {}
            Some(file) => ignored = ignored.or(Some(file)),
            None => return Err("it has uncommitted changes".to_owned()),
        }
    }
    if let Some(file) = ignored {
        return Err(format!(
            "it holds files git ignores, which removing it would delete (such as {file})"
        ));
    }
    unseen_by_status(path).await?;
    let head = rev_parse(path, "HEAD")
        .await
        .ok_or("its HEAD could not be read")?;
    let on_remote = read(
        repo,
        &[
            "for-each-ref",
            "--contains",
            &head,
            "--count=1",
            "refs/remotes",
        ],
    )
    .await;
    let mut safe = (on_remote.ok && !on_remote.stdout.trim().is_empty())
        || is_ancestor(repo, &head, "HEAD").await;
    for other in pushed {
        safe = safe || is_ancestor(repo, &head, other).await;
    }
    if !safe {
        return Err(format!(
            "commit {} is neither pushed nor merged",
            short(&head)
        ));
    }
    // A submodule's own commits live with the worktree and would go with it.
    let git_dir = read(path, &["rev-parse", "--path-format=absolute", "--git-dir"]).await;
    let git_dir = git_dir.stdout.trim();
    if git_dir.is_empty() || Path::new(git_dir).join("modules").exists() {
        return Err("it has submodules, whose work cannot be checked".to_owned());
    }
    remove_shim(repo, path);
    // `--force` is what keeps git from running the repository's filters here;
    // everything it would override was looked at above.
    must(
        repo,
        &["worktree", "remove", "--force", path_str(path)?],
        Mode::Mutate,
    )
    .await?;
    release_worktree(id);
    let _ = fs::remove_file(pid_file(root, id));
    Ok(())
}

/// What `git status` does not show of the worktree `path`: a repository
/// inside it (a submodule, or one committed as a gitlink or around tracked
/// files) has branches, stashes and ignored files of its own, and git does not
/// look at a file marked skip-worktree or assume-unchanged.
async fn unseen_by_status(path: &Path) -> Result<(), String> {
    const REPOSITORY: &str =
        "it holds another repository or submodules, whose work cannot be checked";
    let index = read(path, &["ls-files", "--stage", "-v", "-z"]).await;
    if !index.ok {
        return Err(format!("git ls-files failed: {}", index.stderr.trim()));
    }
    // `<tag> <mode> <object> <stage>\t<file>`.
    for entry in index.stdout.split('\0').filter(|e| !e.is_empty()) {
        let (tag, rest) = entry.split_once(' ').unwrap_or((entry, ""));
        if rest.starts_with("160000 ") {
            return Err(REPOSITORY.to_owned());
        }
        if tag == "S" || tag.chars().any(|c| c.is_ascii_lowercase()) {
            return Err(
                "it has files git does not check for changes (skip-worktree or assume-unchanged)"
                    .to_owned(),
            );
        }
    }
    let top = path.to_owned();
    match tokio::task::spawn_blocking(move || has_repository_inside(&top)).await {
        Ok(Ok(false)) => Ok(()),
        Ok(Ok(true)) => Err(REPOSITORY.to_owned()),
        Ok(Err(e)) => Err(format!("it could not be read through: {e}")),
        Err(e) => Err(format!("it could not be read through: {e}")),
    }
}

/// Whether a folder below `top` has its own `.git`. Symlinks are not followed.
fn has_repository_inside(top: &Path) -> std::io::Result<bool> {
    let mut folders = vec![top.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                if folder != top {
                    return Ok(true);
                }
            } else if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            }
        }
    }
    Ok(false)
}

/// A mutating call that is neither commit nor merge (no identity lookup).
async fn read_mutate(cwd: &Path, args: &[&str]) -> GitOut {
    git(cwd, args, Mode::Mutate).await.unwrap_or_default()
}

/// `settleWorktree`: commit, report and (when safe) merge a finished child's
/// worktree, then clean it up. Never fails: problems land in the result's
/// notes and the worktree stays for a human. Merged only when the child is
/// `ok` and its answer came from an attempt that ran in this worktree.
pub async fn settle_worktree(wt: &WorktreeHandle, result: Option<&mut ChildResult>) {
    let ok = result.as_ref().is_some_and(|r| r.status == ChildStatus::Ok);
    let from_this_tree = result
        .as_ref()
        .is_some_and(|r| r.attempt_tree.as_deref() == Some(wt.path.as_path()));
    let label = result
        .as_ref()
        .filter(|r| !r.node_id.is_empty())
        .map(|r| format!("swarm node {}", r.node_id));
    let skip = if ok {
        MergeOutcome::SkippedOtherAttempt
    } else {
        MergeOutcome::SkippedStatus
    };
    let mut report = match finish_worktree(wt, ok && from_this_tree, Some(skip), label.as_deref())
        .await
    {
        Ok(r) => r,
        Err(err) => {
            release_worktree(&wt.id);
            tracing::error!(%err, path = %wt.path.display(), branch = wt.branch, "Swarm worktree could not be finalised");
            if let Some(r) = result {
                push_note(
                    r,
                    &format!(
                        "Worktree {} (branch {}) could not be finalised and was left in place: {err}",
                        wt.path.display(),
                        wt.branch
                    ),
                );
            }
            return;
        }
    };
    let merged = matches!(report.merge, MergeOutcome::Merged | MergeOutcome::NoChanges);
    let cleaned = remove_worktree(&wt.id, &wt.repo_root, &wt.path, &wt.branch, merged).await;
    if !cleaned.removed {
        release_worktree(&wt.id);
    }
    report.branch_kept = !cleaned.branch_deleted;
    report.kept_ref.clone_from(&cleaned.kept_ref);
    tracing::info!(
        branch = wt.branch,
        merge = report.merge.as_str(),
        diff_stat = report.diff_stat,
        removed = cleaned.removed,
        "Swarm worktree settled"
    );
    let Some(r) = result else {
        return;
    };
    if !merged {
        let where_ = match &report.kept_ref {
            Some(k) if *k != wt.branch => format!("{} / {k}", wt.branch),
            _ => wt.branch.clone(),
        };
        let kept = if cleaned.removed {
            String::new()
        } else {
            format!(
                " Worktree left at {}{}.",
                wt.path.display(),
                cleaned
                    .reason
                    .as_deref()
                    .map(|x| format!(" ({x})"))
                    .unwrap_or_default()
            )
        };
        let stat = if report.diff_stat.is_empty() {
            "no diff"
        } else {
            &report.diff_stat
        };
        let detail = report
            .merge_detail
            .as_deref()
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        push_note(
            r,
            &format!(
                "Work is on branch {where_} ({stat}), NOT merged: {}{detail}.{kept}",
                report.merge.as_str()
            ),
        );
    }
    if let Some(rec) = r.receipt.as_mut() {
        rec.worktree = Some(report.clone());
    }
    r.worktree = Some(report);
}

fn push_note(r: &mut ChildResult, line: &str) {
    r.notes = Some(match r.notes.take() {
        Some(n) if !n.is_empty() => format!("{n}\n{line}"),
        _ => line.to_owned(),
    });
}

/// `prepareWorktree`'s git half: a worktree for a child under `project`, or
/// `None` when isolation is off, `project` is no git top level, or it has
/// tracked uncommitted changes (a worktree starts at HEAD and would not see
/// them). The caller has already ruled out inherited trees, non-host
/// environments and non-project sessions.
pub async fn prepare_worktree(cfg: &SwarmConfig, project: &Path) -> Option<WorktreeHandle> {
    if !cfg.worktree_isolation {
        return None;
    }
    let repo = git_top_level_of(project).await?;
    if has_tracked_changes(&repo).await {
        tracing::info!(root = %repo.display(), "Swarm worktree skipped — the project has uncommitted changes a worktree would not see; the child runs on the shared tree");
        return None;
    }
    // Minted here: a crash or contract retry runs on a new agent that reuses it.
    let id = format!("c{}", &uuid::Uuid::new_v4().simple().to_string()[..20]);
    match create_worktree(&repo, &id, None, cfg.worktree_link_node_modules, None).await {
        Ok(h) => Some(h),
        Err(err) => {
            tracing::warn!(%err, "Swarm worktree could not be created — the child runs on the shared tree");
            None
        }
    }
}

/// `worktreeCwdOverride`: `metadata.worktreePath` as a CLI cwd, accepted only
/// for an existing directory directly under `root` with a valid id.
#[must_use]
pub fn worktree_cwd_override(
    metadata: &serde_json::Map<String, serde_json::Value>,
    root: &Path,
) -> Option<PathBuf> {
    let p = Path::new(metadata.get("worktreePath")?.as_str()?);
    if !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let name = p.file_name()?.to_str()?;
    (p.parent()? == root && is_valid_worktree_id(name) && p.is_dir()).then(|| p.to_path_buf())
}

/// `inheritedTreeMetadata`: CLI cwd and tool paths in the same tree.
#[must_use]
pub fn inherited_tree_metadata(worktree_path: &str) -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("worktreePath", worktree_path.to_owned()),
        ("projectPath", worktree_path.to_owned()),
    ])
}

/// A pipeline lane's worktree (Node names them `lane-<item>-<n>`).
#[must_use]
pub fn is_lane_worktree_id(id: &str) -> bool {
    id.starts_with("lane-")
}

#[must_use]
pub fn has_lane_worktrees(root: &Path) -> bool {
    fs::read_dir(root).is_ok_and(|d| {
        d.flatten()
            .any(|e| e.file_name().to_str().is_some_and(is_lane_worktree_id))
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StaleReport {
    pub id: String,
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleWorktreeResult {
    pub pruned: Vec<String>,
    pub reported: Vec<StaleReport>,
}

/// The reaper's worktree pass settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSweep {
    /// `swarm.worktreeIsolation`, re-read per pass.
    pub isolation: bool,
    pub root: PathBuf,
    /// Younger worktrees are left alone (Node: 1 h).
    pub min_age: Duration,
}

impl WorktreeSweep {
    #[must_use]
    pub fn new(isolation: bool) -> Self {
        Self {
            isolation,
            root: worktrees_root(),
            min_age: Duration::from_hours(1),
        }
    }
}

/// `reapStaleWorktrees`: worktrees whose owner is gone are removed only when
/// clean, contained in the project's HEAD and with their branch merged there.
/// Everything else is reported, never deleted.
pub async fn reap_stale_worktrees(
    root: &Path,
    min_age: Duration,
    only: Option<fn(&str) -> bool>,
) -> StaleWorktreeResult {
    let mut out = StaleWorktreeResult::default();
    let Ok(dir) = fs::read_dir(root) else {
        return out;
    };
    let mut names: Vec<String> = dir
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_valid_worktree_id(n) && only.is_none_or(|f| f(n)))
        .collect();
    names.sort();
    for id in names {
        if owned_by_live_process(root, &id) {
            continue;
        }
        let path = root.join(&id);
        match judge_stale(root, &id, &path, min_age).await {
            Ok(true) => out.pruned.push(id),
            Ok(false) => {}
            Err(reason) => out.reported.push(StaleReport { id, path, reason }),
        }
    }
    if !out.pruned.is_empty() || !out.reported.is_empty() {
        tracing::info!(pruned = ?out.pruned, reported = ?out.reported.iter().take(10).collect::<Vec<_>>(), "Swarm worktree reaper — pruned merged worktrees, kept the rest");
    }
    out
}

/// `Ok(true)` pruned, `Ok(false)` too young, `Err(reason)` kept and reported.
async fn judge_stale(
    root: &Path,
    id: &str,
    path: &Path,
    min_age: Duration,
) -> Result<bool, String> {
    let age = fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())?
        .elapsed()
        .unwrap_or_default();
    if age < min_age {
        return Ok(false);
    }
    let common = read(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await;
    let common = PathBuf::from(common.stdout.trim())
        .components()
        .collect::<PathBuf>();
    if common.file_name().is_none_or(|n| n != ".git") {
        return Err("not a git worktree of a non-bare repository".to_owned());
    }
    let repo = common.parent().unwrap_or(Path::new("/")).to_path_buf();
    let branch = format!("{WORKTREE_BRANCH_PREFIX}{id}");
    if has_uncommitted(path).await {
        return Err("uncommitted changes".to_owned());
    }
    let wt_head = rev_parse(path, "HEAD").await;
    match &wt_head {
        Some(h) if is_ancestor(&repo, h, "HEAD").await => {}
        _ => {
            return Err(format!(
                "worktree HEAD {} is not merged into {}",
                wt_head.as_deref().map_or("?", short),
                repo.display()
            ));
        }
    }
    if rev_parse(&repo, &format!("refs/heads/{branch}"))
        .await
        .is_some()
        && !is_ancestor(&repo, &branch, "HEAD").await
    {
        return Err(format!(
            "branch {branch} is not merged into {}",
            repo.display()
        ));
    }
    let r = remove_worktree(id, &repo, path, &branch, true).await;
    if !r.removed {
        return Err(r
            .reason
            .unwrap_or_else(|| "git worktree remove refused".to_owned()));
    }
    let _ = fs::remove_file(pid_file(root, id));
    Ok(true)
}
