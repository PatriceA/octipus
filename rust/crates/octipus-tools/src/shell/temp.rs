//! `createManagedTemporaryDirectory` (src/core/temporary-directory.ts): the
//! private scratch directory a local command inherits as `TMPDIR`/`TMP`/
//! `TEMP`, removed once the command's process (group) has gone.
//!
//! `<tmpdir>/octipus-owned-temp-<uid>/run-XXXXXX/` holds `files/` (the
//! scratch) and `owner.json` (who owns it, which child it was handed to,
//! whether the owner released it). A run root is removed only when its owner
//! released it or is dead, a child was recorded (or the owner released it
//! before spawning), and that child (or its process group) is gone; anything
//! else is retained, so a background job keeps its scratch until it exits.
//!
//! Every Octipus process of this user sweeps the same base, so a finished
//! root is first renamed to `done-<uuid>`: one process wins it, and its old
//! path is gone at once instead of half deleted.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

const OWNER_FILE: &str = "owner.json";
const DONE_PREFIX: &str = "done-";

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// `kill(pid, 0)` succeeds or fails with anything but `ESRCH`; a negative
/// pid tests the process group.
fn signal_zero(pid: i32) -> bool {
    let Some(p) = rustix::process::Pid::from_raw(pid.abs()) else {
        return false;
    };
    let r = if pid < 0 {
        rustix::process::test_kill_process_group(p)
    } else {
        rustix::process::test_kill_process(p)
    };
    !matches!(r, Err(rustix::io::Errno::SRCH))
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_field_names)] // owner.json's field names
struct Owner {
    token: String,
    owner_pid: u32,
    released: bool,
    child_pid: Option<u32>,
    group: Option<bool>,
}

impl Owner {
    fn json(&self) -> String {
        let mut v = json!({ "version": 1, "token": self.token, "ownerPid": self.owner_pid, "released": self.released });
        if let Some(pid) = self.child_pid {
            v["childPid"] = json!(pid);
            v["group"] = json!(self.group.unwrap_or(false));
        }
        v.to_string()
    }
}

/// Is any process of the recorded child (or its group) still there? On
/// Linux a zombie that kept the group id alive does not count; when that
/// cannot be proven the files are retained.
fn child_alive(owner: &Owner) -> bool {
    let Some(pid) = owner.child_pid.and_then(|p| i32::try_from(p).ok()) else {
        return false;
    };
    if owner.group != Some(true) {
        return signal_zero(pid);
    }
    if !signal_zero(-pid) {
        return false;
    }
    if !cfg!(target_os = "linux") {
        return true;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let stat = match fs::read_to_string(format!("/proc/{name}/stat")) {
            Ok(s) => s,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            Err(_) => return true,
        };
        let Some(close) = stat.rfind(')') else {
            return true;
        };
        let fields: Vec<&str> = stat.get(close + 2..).unwrap_or("").split(' ').collect();
        if fields.get(2).and_then(|g| g.parse::<i32>().ok()) == Some(pid)
            && fields.first() != Some(&"Z")
        {
            return true;
        }
    }
    false
}

fn is_token(s: &str) -> bool {
    s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn read_owner(root: &Path) -> Option<Owner> {
    let stat = fs::symlink_metadata(root).ok()?;
    if !stat.is_dir() || stat.uid() != uid() {
        return None;
    }
    let marker_path = root.join(OWNER_FILE);
    let marker = fs::symlink_metadata(&marker_path).ok()?;
    if !marker.is_file() || marker.len() > 4096 {
        return None;
    }
    let data: Value = serde_json::from_str(&fs::read_to_string(&marker_path).ok()?).ok()?;
    let pid = |v: &Value| {
        v.as_u64()
            .filter(|p| *p > 0)
            .and_then(|p| u32::try_from(p).ok())
    };
    if data["version"] != 1 {
        return None;
    }
    let token = data["token"].as_str().filter(|t| is_token(t))?.to_owned();
    let owner_pid = pid(&data["ownerPid"])?;
    let released = data["released"].as_bool()?;
    let child_pid = match &data["childPid"] {
        Value::Null => None,
        v => Some(pid(v)?),
    };
    let group = match &data["group"] {
        Value::Null => None,
        v => Some(v.as_bool()?),
    };
    Some(Owner {
        token,
        owner_pid,
        released,
        child_pid,
        group,
    })
}

fn remove_if_finished(root: &Path, expected_token: Option<&str>) -> bool {
    let Some(owner) = read_owner(root) else {
        return false;
    };
    if expected_token.is_some_and(|t| t != owner.token) {
        return false;
    }
    if !owner.released && signal_zero(i32::try_from(owner.owner_pid).unwrap_or(i32::MAX)) {
        return false;
    }
    // A crash between allocation and recording the spawn: unknown outcome.
    if !owner.released && owner.child_pid.is_none() {
        return false;
    }
    if child_alive(&owner) {
        return false;
    }
    let done = root.with_file_name(format!("{DONE_PREFIX}{}", uuid::Uuid::new_v4()));
    match fs::rename(root, &done) {
        Ok(()) => {
            remove_done(&done);
            true
        }
        // Another process took it first.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!(root = %root.display(), error = %e, "Temporary directory cleanup failed; will retry");
            false
        }
    }
}

/// Delete a root already taken out of use. A sweep repeats it when a process
/// died halfway, so another one may be deleting the same files.
fn remove_done(done: &Path) {
    if let Err(e) = fs::remove_dir_all(done)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(root = %done.display(), error = %e, "Temporary directory cleanup failed; will retry");
    }
}

/// `sweepTemporaryDirectories(base)`: remove every finished `run-*` root of
/// the private base, and what an interrupted removal left. Never matches
/// arbitrary `/tmp` names.
#[must_use]
pub fn sweep(base: &Path) -> usize {
    let Ok(stat) = fs::symlink_metadata(base) else {
        return 0;
    };
    if !stat.is_dir() || stat.uid() != uid() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.strip_prefix(DONE_PREFIX).is_some_and(is_token) {
            remove_done(&entry.path());
        } else if name
            .strip_prefix("run-")
            .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric()))
            && remove_if_finished(&entry.path(), None)
        {
            removed += 1;
        }
    }
    removed
}

/// Bases swept every minute (`setInterval(…, 60_000)`).
fn register_base(base: PathBuf) {
    static BASES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    let mut started = false;
    let bases = BASES.get_or_init(|| {
        started = true;
        Mutex::new(Vec::new())
    });
    {
        let mut b = bases.lock().unwrap_or_else(PoisonError::into_inner);
        if !b.contains(&base) {
            b.push(base);
        }
    }
    if started {
        let _ = std::thread::Builder::new()
            .name("octipus-temp-sweep".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_mins(1));
                    let list = bases.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    for base in list {
                        let _ = sweep(&base);
                    }
                }
            });
    }
}

/// One command's managed scratch directory.
#[derive(Debug)]
pub struct ManagedTemp {
    pub dir: PathBuf,
    root: PathBuf,
    ino: u64,
    owner: Owner,
    disposed: bool,
}

impl ManagedTemp {
    /// `createManagedTemporaryDirectory()` under the system temp directory.
    ///
    /// # Errors
    /// The base is not a directory this user owns, or a create/write failed
    /// (a freshly allocated root is removed again).
    pub fn create() -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    /// [`Self::create`] under `tmp`.
    ///
    /// # Errors
    /// As [`Self::create`].
    pub fn create_in(tmp_root: &Path) -> std::io::Result<Self> {
        let base = fs::canonicalize(tmp_root)?.join(format!("octipus-owned-temp-{}", uid()));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)?;
        let stat = fs::symlink_metadata(&base)?;
        if !stat.is_dir() || stat.uid() != uid() {
            return Err(std::io::Error::other(
                "Managed temporary directory base is not an owned directory",
            ));
        }
        let _ = sweep(&base);
        register_base(base.clone());
        let root = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&base)?
            .keep();
        let ino = fs::symlink_metadata(&root)?.ino();
        let mut temp = Self {
            dir: root.join("files"),
            root,
            ino,
            owner: Owner {
                token: uuid::Uuid::new_v4().to_string(),
                owner_pid: std::process::id(),
                released: false,
                child_pid: None,
                group: None,
            },
            disposed: false,
        };
        let made = fs::DirBuilder::new()
            .mode(0o700)
            .create(&temp.dir)
            .and_then(|()| temp.save());
        if let Err(e) = made {
            // No process has been launched yet: this fresh root is ours.
            let _ = fs::remove_dir_all(&temp.root);
            temp.disposed = true;
            return Err(e);
        }
        Ok(temp)
    }

    fn save(&self) -> std::io::Result<()> {
        let stat = fs::symlink_metadata(&self.root)?;
        if stat.ino() != self.ino || stat.file_type().is_symlink() {
            return Err(std::io::Error::other(
                "Managed temporary directory ownership changed",
            ));
        }
        let path = self.root.join(OWNER_FILE);
        let next = self.root.join(format!("{OWNER_FILE}.new"));
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&next)?
            .write_all(self.owner.json().as_bytes())?;
        fs::rename(next, path)
    }

    /// `TMPDIR`, `TMP` and `TEMP`, all the scratch directory.
    #[must_use]
    pub fn env(&self) -> Vec<(String, String)> {
        let d = self.dir.to_string_lossy().into_owned();
        ["TMPDIR", "TMP", "TEMP"]
            .into_iter()
            .map(|k| (k.to_owned(), d.clone()))
            .collect()
    }

    /// Record the spawned child (`group`: it leads its own process group).
    pub fn attach(&mut self, pid: u32, group: bool) {
        if self.disposed {
            return;
        }
        self.owner.child_pid = Some(pid);
        self.owner.group = Some(group);
        if let Err(e) = self.save() {
            tracing::warn!(root = %self.root.display(), error = %e, "Could not record temporary directory child ownership; retaining it on uncertainty");
        }
    }

    /// Release it: removed now when its child has gone, else by a later sweep.
    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.owner.released = true;
        match self.save() {
            Ok(()) => {
                remove_if_finished(&self.root, Some(&self.owner.token));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(root = %self.root.display(), error = %e, "Temporary cleanup could not establish ownership; retaining directory");
            }
        }
    }
}

impl Drop for ManagedTemp {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn released_before_spawn_is_removed_and_attached_live_child_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = ManagedTemp::create_in(tmp.path()).unwrap();
        let root = t.root.clone();
        assert!(t.dir.is_dir());
        assert_eq!(t.env()[0].0, "TMPDIR");
        t.dispose();
        assert!(!root.exists());

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut t = ManagedTemp::create_in(tmp.path()).unwrap();
        let root = t.root.clone();
        t.attach(child.id(), false);
        t.dispose();
        assert!(root.exists(), "a live child keeps its scratch");
        child.kill().unwrap();
        child.wait().unwrap();
        let base = root.parent().unwrap();
        assert_eq!(sweep(base), 1);
        assert!(!root.exists());
    }

    /// Other processes sweep the same base every minute and before each command.
    #[test]
    fn a_disposed_directory_is_gone_at_once_while_others_sweep() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let first = ManagedTemp::create_in(tmp.path()).unwrap();
        let base = first.root.parent().unwrap().to_owned();
        drop(first);
        let stop = AtomicBool::new(false);
        let left = std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = sweep(&base);
                    }
                });
            }
            let left = (0..300)
                .filter(|_| {
                    let mut t = ManagedTemp::create_in(tmp.path()).unwrap();
                    for i in 0..20 {
                        fs::write(t.dir.join(i.to_string()), "x").unwrap();
                    }
                    t.dispose();
                    t.root.exists()
                })
                .count();
            stop.store(true, Ordering::Relaxed);
            left
        });
        assert_eq!(left, 0, "disposed directories still there");
        let _ = sweep(&base);
        assert_eq!(
            fs::read_dir(&base).unwrap().count(),
            0,
            "nothing left behind"
        );
    }

    #[test]
    fn a_sweep_finishes_an_interrupted_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let t = ManagedTemp::create_in(tmp.path()).unwrap();
        let base = t.root.parent().unwrap().to_owned();
        let done = base.join(format!("{DONE_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(done.join("files")).unwrap();
        fs::create_dir(base.join("done-other")).unwrap();
        assert_eq!(sweep(&base), 0);
        assert!(!done.exists());
        assert!(t.root.exists() && base.join("done-other").exists());
    }

    #[test]
    fn unreadable_or_foreign_markers_are_retained() {
        let tmp = tempfile::tempdir().unwrap();
        let t = ManagedTemp::create_in(tmp.path()).unwrap();
        let root = t.root.clone();
        std::mem::forget(t);
        fs::write(root.join(OWNER_FILE), "{\"version\":2}").unwrap();
        assert_eq!(sweep(root.parent().unwrap()), 0);
        assert!(root.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
