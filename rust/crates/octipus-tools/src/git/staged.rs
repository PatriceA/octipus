//! A clone is made where only the server writes, then moved to its folder.
//!
//! git reads the new repository's configuration several times while it
//! clones. In the folder the clone is meant for, the folder's user could
//! write that file in between. So the git directory is made beside the
//! workspaces first, moved when it is complete, and the files are checked
//! out like any other run in the repository ([`octipus_agent::repo_git`]).

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_agent::repo_git::guard::{Allowed, Ask, Held, open_dir, sweep};
use octipus_agent::repo_git::{Guard, child_env};

use crate::workspace_fs::WorkspaceFs;

/// A clone that is not in its folder yet; what is left of it is removed when
/// this is dropped.
pub(crate) struct Staged {
    dir: Held,
    /// The canonical path it is meant for.
    target: String,
}

const PREFIX: &str = ".clone-";

/// Removes what a server that was killed left of its clones.
pub fn sweep_clones(data_root: &Path) {
    for place in [data_root, &std::env::temp_dir()] {
        if place.is_dir() {
            sweep(place, PREFIX);
        }
    }
}

fn device(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.dev())
}

/// Folders `fs` does not reach, one on the file system of `target` first:
/// moving within one is immediate.
fn places(fs: &WorkspaceFs, data_root: Option<&str>, target: &str) -> Vec<PathBuf> {
    let everything = fs.resolve("/").is_ok();
    let wanted = device(Path::new(target));
    let mut out: Vec<PathBuf> = data_root
        .map(PathBuf::from)
        .into_iter()
        .chain([std::env::temp_dir()])
        .filter(|p| p.is_dir())
        .filter(|p| everything || fs.resolve(&p.join(PREFIX).to_string_lossy()).is_err())
        .collect();
    out.sort_by_key(|p| device(p) != wanted);
    out
}

impl Staged {
    /// A place for a clone meant for `target`, which `fs` allows.
    ///
    /// # Errors
    /// There is something at `target`, or no place for the clone.
    pub(crate) fn new(
        fs: &WorkspaceFs,
        data_root: Option<&str>,
        target: &str,
    ) -> Result<Self, String> {
        let taken = match std::fs::read_dir(target) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        if taken {
            return Err(format!(
                "fatal: destination path '{target}' already exists and is not an empty directory."
            ));
        }
        let mut failed = "every folder the server may write is open to this chat".to_owned();
        for place in places(fs, data_root, target) {
            match Held::new(&place, PREFIX) {
                Ok(dir) => {
                    return Ok(Self {
                        dir,
                        target: target.to_owned(),
                    });
                }
                Err(e) => failed = format!("{}: {e}", place.display()),
            }
        }
        Err(format!("There is no place to make the clone: {failed}"))
    }

    /// Where the repository is made.
    pub(crate) fn path(&self) -> String {
        self.dir.path().join("repo").to_string_lossy().into_owned()
    }

    /// `text` of git, which names the place instead of the folder.
    pub(crate) fn shown(&self, text: &str) -> String {
        text.replace(&self.path(), &self.target)
    }

    /// Moves the git directory to its folder.
    ///
    /// # Errors
    /// The folder changed, or cannot be written.
    pub(crate) fn settle(self, fs: &WorkspaceFs) -> Result<String, String> {
        let target = self.target.clone();
        let failed = |e: String| format!("The clone cannot be put at {target}: {e}");
        std::fs::create_dir_all(&target).map_err(|e| failed(e.to_string()))?;
        // The folders above it are the ones that were checked.
        if fs.resolve(&target).ok().as_deref() != Some(&target) {
            return Err(failed("the folder changed meanwhile".into()));
        }
        let folder = open_dir(Path::new(&target)).map_err(failed)?;
        let made =
            open_dir(&std::fs::canonicalize(self.path()).map_err(|e| failed(e.to_string()))?)
                .map_err(failed)?;
        match rustix::fs::renameat(&made, ".git", &folder, ".git") {
            Ok(()) => {}
            Err(rustix::io::Errno::XDEV) => self.copy(&folder, &target).map_err(failed)?,
            Err(e) => return Err(failed(e.to_string())),
        }
        Ok(target)
    }

    /// For another file system: the system's own copy, in the folder that
    /// was opened, whatever its path leads to by now.
    fn copy(&self, folder: &std::os::fd::OwnedFd, target: &str) -> Result<(), String> {
        use std::os::fd::AsRawFd as _;
        let here = if cfg!(target_os = "linux") {
            format!("/proc/self/fd/{}", folder.as_raw_fd())
        } else {
            target.to_owned()
        };
        // Under another name until it is complete.
        let part = self.dir.path().file_name().ok_or("no name for the copy")?;
        rustix::fs::mkdirat(folder, part, rustix::fs::Mode::from_raw_mode(0o777))
            .map_err(|e| e.to_string())?;
        let copied = Command::new("cp")
            .arg("-R")
            .arg(format!("{}/.git/.", self.path()))
            .arg(Path::new(".").join(part))
            .current_dir(&here)
            .env_clear()
            .envs(child_env())
            .output()
            .map_err(|e| format!("cp: {e}"))
            .and_then(|out| {
                if out.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
                }
            })
            .and_then(|()| {
                rustix::fs::renameat(folder, part, folder, ".git").map_err(|e| e.to_string())
            });
        copied.map_err(
            |e| match std::fs::remove_dir_all(Path::new(&here).join(part)) {
                Ok(()) => e,
                Err(left) => format!("{e}; {} stays there: {left}", part.display()),
            },
        )
    }
}

/// Runs git in the repository it is given.
type Run<'a> = &'a dyn Fn(&Guard, &[&str]) -> Result<String, String>;

/// Fills the work tree of the repository moved to `target`, as `git clone`
/// does at its end; `run` runs git in the `Guard` it is given.
///
/// # Errors
/// The files cannot be written.
pub(crate) fn check_out(
    target: &str,
    allowed: Allowed<'_>,
    ask: Ask<'_>,
    run: Run<'_>,
) -> Result<(), String> {
    let guard = Guard::open(target, true, allowed, ask)?;
    // A repository without commits has no files.
    if run(&guard, &["rev-parse", "--verify", "-q", "HEAD"]).is_err() {
        return Ok(());
    }
    run(&guard, &["read-tree", "-m", "-u", "HEAD"])
        .map(drop)
        .map_err(|e| format!("The clone succeeded, but its files could not be written: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy that breaks off leaves nothing git would take for a repository.
    #[test]
    fn a_copy_that_fails_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let target = std::fs::canonicalize(target).unwrap();
        let folder = open_dir(&target).unwrap();
        let staged = Staged {
            dir: Held::new(dir.path(), PREFIX).unwrap(),
            target: target.to_string_lossy().into_owned(),
        };
        let left = || {
            let names = std::fs::read_dir(&target).unwrap().flatten();
            names.map(|e| e.file_name()).collect::<Vec<_>>()
        };
        assert!(staged.copy(&folder, &staged.target).is_err());
        assert!(left().is_empty(), "{:?}", left());

        std::fs::create_dir_all(Path::new(&staged.path()).join(".git/refs")).unwrap();
        staged.copy(&folder, &staged.target).unwrap();
        assert_eq!(left(), [".git"]);
        assert!(target.join(".git/refs").is_dir());
    }
}
