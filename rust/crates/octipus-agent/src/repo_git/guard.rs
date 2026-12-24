//! A git run that works with the configuration that was judged.
//!
//! git reads a repository's configuration when it starts, and the
//! repository's user can write that file at any moment. So a run does not
//! get the repository's file: [`Guard::open`] copies it into a private
//! directory, judges the copy, and git starts with that directory as the
//! common one (`GIT_COMMON_DIR`). Everything else in it (objects, refs,
//! logs, …) is a link into the repository.
//!
//! git starts itself again for its own work, and once more in each submodule
//! it looks into, without the settings above. Those starts go through a small
//! program in the private directory: a submodule gets the copy made of its
//! configuration, and a repository that was not judged is refused.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use rustix::fs::{FlockOperation, Mode, OFlags};
use tempfile::TempDir;

use super::policy::ConfigEntry;
use super::{
    MAX_NESTING, changes_index, entered, hardened, judge, operator_filter, read_config, refusal,
    subcommand,
};

/// Variables laid over the environment of a git run.
pub type Vars = Vec<(String, String)>;

/// Asks git: `args` in `dir`, with variables laid over the environment.
pub type Ask<'a> = &'a dyn Fn(&str, &[String], &[(String, String)]) -> Result<Vec<u8>, String>;

/// Says why a repository may not be used, before anything in it is read.
pub type Allowed<'a> = &'a dyn Fn(&Repository) -> Result<(), String>;

/// A repository as git finds it, every path canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    /// The top of the work tree; `None` for a bare repository.
    pub top: Option<String>,
    pub git_dir: String,
    pub common_dir: String,
}

impl Repository {
    /// The repository git finds from `dir`; git's own message where it finds
    /// none.
    ///
    /// # Errors
    /// A path that is not usable, or an answer that is none: a git before 2.31
    /// repeats an option it does not know.
    pub fn find(dir: &str, ask: Ask<'_>) -> Result<Result<Self, String>, String> {
        const FORMAT: &str = "--path-format=absolute";
        // Nothing but git's own refusal means that there is no repository.
        let answer = |what: &[&str]| -> Result<Result<String, String>, String> {
            let args = ["rev-parse", FORMAT].iter().chain(what);
            let args = hardened(args.map(|a| (*a).to_owned()));
            let said = match ask(dir, &args, &[]) {
                Ok(said) => String::from_utf8(said)
                    .map_err(|_| format!("The repository path of {dir} is not UTF-8"))?,
                Err(said) => return Ok(Err(said)),
            };
            if said.starts_with(FORMAT) {
                return Err(
                    "git on the server is too old to check a repository; install git 2.31 or newer"
                        .to_owned(),
                );
            }
            Ok(Ok(said))
        };
        let real = |path: &str| -> Result<String, String> {
            std::fs::canonicalize(path)
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| format!("The repository path {path} cannot be read: {e}"))
        };
        let [git_dir, common_dir, top] =
            ["--absolute-git-dir", "--git-common-dir", "--show-toplevel"];
        if let Ok(all) = answer(&[git_dir, common_dir, top])?
            && let [git_dir, common_dir, top] = all.lines().collect::<Vec<_>>()[..]
        {
            return Ok(Ok(Self {
                top: Some(real(top)?),
                git_dir: real(git_dir)?,
                common_dir: real(common_dir)?,
            }));
        }
        // No work tree, or a path with a line break in it.
        let one = |said: &str| real(said.trim_end_matches('\n'));
        let git_dir = match answer(&[git_dir])? {
            Ok(said) => one(&said)?,
            Err(missing) => return Ok(Err(missing)),
        };
        Ok(Ok(Self {
            git_dir,
            common_dir: one(&answer(&[common_dir])??)?,
            top: answer(&[top])?.ok().map(|said| one(&said)).transpose()?,
        }))
    }

    /// The repository `common_dir` itself lists this work tree, as `git
    /// worktree add` records it: a folder cannot claim that on its own.
    #[must_use]
    pub fn is_registered_worktree(&self) -> bool {
        let git_dir = Path::new(&self.git_dir);
        let Some(top) = &self.top else {
            return false;
        };
        if self.worktree_name().is_none() {
            return false;
        }
        let recorded = std::fs::read_to_string(git_dir.join("gitdir")).unwrap_or_default();
        let recorded = git_dir.join(recorded.trim_end_matches('\n'));
        std::fs::canonicalize(recorded).is_ok_and(|p| p == Path::new(top).join(".git"))
    }

    /// The name under `worktrees` of a linked work tree's git directory.
    fn worktree_name(&self) -> Option<&OsStr> {
        let git_dir = Path::new(&self.git_dir);
        (git_dir.parent() == Some(&Path::new(&self.common_dir).join("worktrees")))
            .then(|| git_dir.file_name())
            .flatten()
    }

    /// Whether the work tree is the repository's own: its `.git` is the
    /// repository, or names it.
    fn owns_work_tree(&self) -> bool {
        let Some(top) = self.top.as_deref().map(Path::new) else {
            return false;
        };
        let marker = top.join(".git");
        let named = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|t| Some(top.join(t.strip_prefix("gitdir: ")?.trim_end_matches('\n'))));
        std::fs::canonicalize(named.as_deref().unwrap_or(&marker))
            .is_ok_and(|p| p == Path::new(&self.git_dir))
    }
}

/// `path`, absolute and canonical when it was checked, opened without
/// following a link anywhere in it.
///
/// # Errors
/// It is gone, or something else took the place of one of its folders.
pub fn open_dir(path: &Path) -> Result<OwnedFd, String> {
    #[cfg(target_os = "linux")]
    let flags = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let flags = OFlags::RDONLY;
    let flags = flags | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let failed = |e| format!("{} changed while it was read: {e}", path.display());
    let mut dir = rustix::fs::open("/", flags, Mode::empty()).map_err(failed)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            dir = rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(failed)?;
        }
    }
    Ok(dir)
}

/// No configuration git writes comes near this.
const MAX_CONFIG: u64 = 16 * 1024 * 1024;

/// The content of the configuration file `name` in `dir`, empty when there
/// is none.
fn read_file(dir: &OwnedFd, name: &str) -> Result<Vec<u8>, String> {
    let failed = |e: String| format!("The repository's {name} cannot be read: {e}");
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
        Err(rustix::io::Errno::LOOP) => return Err(failed("it is a link".into())),
        Err(e) => return Err(failed(e.to_string())),
    };
    let meta = file.metadata().map_err(|e| failed(e.to_string()))?;
    if !meta.is_file() || meta.len() > MAX_CONFIG {
        return Err(failed("it is not an ordinary file".into()));
    }
    let mut text = Vec::new();
    file.take(MAX_CONFIG)
        .read_to_end(&mut text)
        .map_err(|e| failed(e.to_string()))?;
    Ok(text)
}

/// What the private common directory links to.
const LINKED: [&str; 11] = [
    "HEAD",
    "info",
    "lfs",
    "logs",
    "objects",
    "packed-refs",
    "refs",
    "reftable",
    "rr-cache",
    "shallow",
    "worktrees",
];

/// Commands that start no program a configuration names and read or write
/// the repository's own files by name: they work on the repository itself.
const PLAIN: [&str; 6] = [
    "branch",
    "init",
    "rev-parse",
    "symbolic-ref",
    "update-ref",
    "worktree",
];

/// One repository of a run, with the copy of its configuration.
#[derive(Debug)]
struct Checked {
    repo: Repository,
    entries: Vec<ConfigEntry>,
    /// The private common directory.
    common: PathBuf,
    config: Vec<u8>,
}

/// The repository of a folder and those nested in it, judged for the git
/// runs of one operation.
#[derive(Debug)]
pub struct Guard {
    dir: String,
    /// git's message where there is no repository.
    missing: Option<String>,
    /// The repository found from `dir`, then the nested ones.
    checked: Vec<Checked>,
    /// The configuration outside a repository: the operator's.
    operator: Vec<ConfigEntry>,
    private: Held,
}

/// A private directory of this process: removed when this is dropped, and
/// by [`sweep`] when the process ended before that.
#[derive(Debug)]
pub struct Held {
    dir: TempDir,
    /// Locked for as long as the directory is in use.
    _lock: File,
}

const LOCK: &str = "lock";

/// The start of the names of the directories a [`Guard`] works with.
const PREFIX: &str = "octipus-git-";

impl Held {
    /// One in `base` whose name starts with `prefix`.
    ///
    /// # Errors
    /// It cannot be written.
    pub fn new(base: &Path, prefix: &str) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .permissions(PermissionsExt::from_mode(0o700))
            .tempdir_in(base)?;
        // It gets its name once it is locked, so [`sweep`] never finds one of
        // a running process unlocked.
        let new = dir.path().join("unlocked");
        let lock = File::create_new(&new)?;
        rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        std::fs::rename(new, dir.path().join(LOCK))?;
        Ok(Self { dir, _lock: lock })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// Removes the [`Held`] directories in `base` that a server left behind when
/// it was killed. Those of a process that still runs are locked.
pub fn sweep(base: &Path, prefix: &str) {
    let stale = |dir: &Path| -> std::io::Result<Option<File>> {
        let meta = dir.symlink_metadata()?;
        let mine = meta.uid() == rustix::process::geteuid().as_raw();
        let private = meta.mode() & 0o777 == 0o700;
        if !(meta.is_dir() && mine && private) {
            return Ok(None);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let lock = File::from(rustix::fs::open(dir.join(LOCK), flags, Mode::empty())?);
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(lock)),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => {
            let base = base.display();
            tracing::warn!("{base} is not checked for left-over folders: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(prefix.as_bytes()) {
            continue;
        }
        let dir = entry.path();
        let done = stale(&dir).and_then(|lock| match lock {
            Some(_held) => std::fs::remove_dir_all(&dir),
            None => Ok(()),
        });
        if let Err(e) = done
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("The left-over folder {} stays: {e}", dir.display());
        }
    }
}

/// [`sweep`] for the directories of git runs.
pub fn sweep_private() {
    match private_base() {
        Ok(base) => sweep(&base, PREFIX),
        Err(why) => tracing::warn!("{why}"),
    }
}

/// Where git keeps the programs it starts by name.
fn exec_path() -> Result<&'static Path, String> {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = PATH.get() {
        return Ok(path);
    }
    let out = super::output(&["--exec-path".to_owned()], "/")?;
    Ok(PATH.get_or_init(|| PathBuf::from(out.trim_end_matches('\n'))))
}

/// A folder for private directories in which programs may be started: `/tmp`
/// can be mounted without.
fn private_base() -> Result<PathBuf, String> {
    let runs = |dir: &Path| {
        rustix::fs::statvfs(dir)
            .is_ok_and(|s| !s.f_flag.contains(rustix::fs::StatVfsMountFlags::NOEXEC))
    };
    let temp = std::env::temp_dir();
    if runs(&temp) {
        return Ok(temp);
    }
    let own = std::env::home_dir().unwrap_or_default().join(".octipus");
    if own.is_absolute() && std::fs::create_dir_all(&own).is_ok() && runs(&own) {
        return Ok(own);
    }
    Err(format!(
        "git is not started: no program may run from {} or {}. Point TMPDIR at a folder that is not mounted noexec.",
        temp.display(),
        own.display()
    ))
}

fn quoted(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(|p| format!("'{}'", p.replace('\'', "'\\''")))
        .ok_or_else(|| format!("path is not UTF-8: {}", path.display()))
}

/// git's other half, for a repository nobody checked.
const UNCHECKED: &str = r#"#!/bin/sh
for repo; do :; done
echo "fatal: the repository ${repo-} was not checked for this run" >&2
exit 128
"#;

/// The program git starts for its own commands ([module](self)).
fn launcher(private: &Path) -> Result<String, String> {
    let exec = exec_path()?;
    Ok(format!(
        r#"#!/bin/sh
PATH={exec}:$PATH
export PATH
case "${{GIT_DIR-}}" in
  {common}/worktrees/*)
    # git updates the files of the work tree that has a pushed branch checked
    # out, at the path recorded for it: only of the one that was checked.
    linked=
    [ ! -f {private}/linked/git_dir ] || IFS= read -r linked <{private}/linked/git_dir
    if [ "$GIT_DIR" != "$linked" ]; then
      echo "fatal: the work tree ${{GIT_DIR##*/}} was not checked for this run" >&2
      exit 128
    fi
    if [ -z "${{GIT_WORK_TREE-}}" ]; then
      IFS= read -r GIT_WORK_TREE <{private}/linked/top
      export GIT_WORK_TREE
      cd "$GIT_WORK_TREE" || exit 128
    fi
    ;;
esac
if [ "${{GIT_DIR-}}" = {common} ]; then
  # git takes the private directory for the main work tree, as when it
  # updates the files of a branch that was pushed.
  if [ ! -f {private}/top ]; then
    echo "fatal: the main work tree was not checked for this run" >&2
    exit 128
  fi
  IFS= read -r GIT_WORK_TREE <{private}/top
  IFS= read -r GIT_DIR <{private}/git_dir
  export GIT_DIR GIT_WORK_TREE
  cd "$GIT_WORK_TREE" || exit 128
elif [ -z "${{GIT_COMMON_DIR-}}" ]; then
  # Lists what an object store this one borrows from has: files only.
  case "${{1-}} ${{2-}}" in
    --git-dir=*" for-each-ref") exec {git} "$@" ;;
  esac
  # Git LFS asks where a repository on this machine keeps its files.
  [ "$*" != "rev-parse --git-dir" ] || exec {git} "$@"
  # git cleared its settings: it enters another repository.
  here=$(pwd -P)
  for repo in {nested}/*/; do
    [ -f "${{repo}}top" ] || continue
    IFS= read -r top <"${{repo}}top" || continue
    [ "$top" = "$here" ] || continue
    IFS= read -r GIT_DIR <"${{repo}}git_dir"
    GIT_COMMON_DIR=${{repo}}common
    GIT_WORK_TREE=$here
    export GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE
    exec {git} "$@"
  done
  echo "fatal: the repository at $here was not checked for this run" >&2
  exit 128
fi
exec {git} "$@"
"#,
        exec = quoted(exec)?,
        common = quoted(&private.join("common"))?,
        nested = quoted(&private.join("nested"))?,
        private = quoted(private)?,
        git = quoted(&exec.join("git"))?,
    ))
}

fn write(path: &Path, mode: u32, text: &[u8]) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?
        .write_all(text)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn private_failed(e: impl std::fmt::Display) -> String {
    format!("git's private directory cannot be written: {e}")
}

impl Checked {
    /// The variables that make git work on the repository with the copy.
    fn vars(&self, private: &Path) -> Vars {
        let mut vars = vec![
            ("GIT_COMMON_DIR".to_owned(), text(&self.common)),
            ("GIT_DIR".to_owned(), self.git_dir()),
            ("GIT_EXEC_PATH".to_owned(), text(&private.join("bin"))),
        ];
        vars.push(self.work_tree());
        vars
    }

    /// git tells its work trees apart by the paths under the common one.
    fn git_dir(&self) -> String {
        self.repo.worktree_name().map_or_else(
            || self.repo.git_dir.clone(),
            |name| text(&self.common.join("worktrees").join(name)),
        )
    }

    /// Tells the launcher where the repository is.
    fn name(&self, dir: &Path) -> Result<(), String> {
        let Some(top) = &self.repo.top else {
            return Ok(());
        };
        for (name, value) in [("top", top), ("git_dir", &self.git_dir())] {
            if value.contains('\n') {
                return Err(format!("The path of the repository {top} has a line break"));
            }
            write(&dir.join(name), 0o600, format!("{value}\n").as_bytes())
                .map_err(private_failed)?;
        }
        Ok(())
    }

    fn work_tree(&self) -> (String, String) {
        match &self.repo.top {
            Some(top) => ("GIT_WORK_TREE".to_owned(), top.clone()),
            None => ("GIT_IMPLICIT_WORK_TREE".to_owned(), "0".to_owned()),
        }
    }

    /// Copies the configuration of `repo` to `common` and reads it there.
    fn new(
        repo: Repository,
        dir: &str,
        common: PathBuf,
        private: &Path,
        ask: Ask<'_>,
    ) -> Result<Self, String> {
        let source = open_dir(Path::new(&repo.common_dir))?;
        std::fs::create_dir_all(&common).map_err(private_failed)?;
        for name in LINKED {
            symlink(Path::new(&repo.common_dir).join(name), common.join(name))
                .map_err(private_failed)?;
        }
        let mut out = Self {
            config: read_file(&source, "config")?,
            entries: Vec::new(),
            repo,
            common,
        };
        out.read(dir, private, ask)?;
        if out.worktree_config() {
            // A work tree's own file belongs to the copy, and git must not
            // look for it again.
            let own = open_dir(Path::new(&out.repo.git_dir))?;
            out.config.push(b'\n');
            out.config.extend(read_file(&own, "config.worktree")?);
            out.config
                .extend(b"\n[extensions]\n\tworktreeConfig = false\n");
            out.read(dir, private, ask)?;
            if out.worktree_config() {
                return Err("The repository's configuration does not end properly".to_owned());
            }
        }
        // As git writes it for a submodule, whose work tree points back.
        if out.repo.owns_work_tree() {
            out.entries
                .retain(|e| !(e.in_repository() && e.key == "core.worktree"));
        }
        Ok(out)
    }

    fn read(&mut self, dir: &str, private: &Path, ask: Ask<'_>) -> Result<(), String> {
        write(&self.common.join("config"), 0o600, &self.config).map_err(private_failed)?;
        let vars = self.vars(private);
        self.entries = read_config(|args| {
            ask(dir, args, &vars).map(|out| String::from_utf8_lossy(&out).into_owned())
        })?;
        Ok(())
    }

    fn worktree_config(&self) -> bool {
        self.entries
            .iter()
            .rfind(|e| e.in_repository() && e.key == "extensions.worktreeconfig")
            .is_some_and(|e| {
                !matches!(
                    e.value.to_ascii_lowercase().as_str(),
                    "false" | "no" | "off" | "0"
                )
            })
    }

    /// git creates these in the common directory when it first needs them,
    /// which a link to nothing prevents.
    fn make_folders(&self, filters: bool) -> Result<(), String> {
        let mut dir = None;
        for name in ["logs", "lfs"] {
            if (name == "lfs" && !filters) || self.common.join(name).exists() {
                continue;
            }
            if dir.is_none() {
                dir = Some(open_dir(Path::new(&self.repo.common_dir))?);
            }
            if let Some(dir) = &dir {
                match rustix::fs::mkdirat(dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(e) => return Err(format!("{}/{name}: {e}", self.repo.common_dir)),
                }
            }
        }
        Ok(())
    }
}

impl Guard {
    /// Judges the repository git finds from `dir` and those nested in it;
    /// `untracked` as in [`super::changes_index`].
    ///
    /// # Errors
    /// What `allowed` refuses, or what cannot be read.
    pub fn open(
        dir: &str,
        untracked: bool,
        allowed: Allowed<'_>,
        ask: Ask<'_>,
    ) -> Result<Self, String> {
        let private = Held::new(&private_base()?, PREFIX).map_err(private_failed)?;
        // Paths are compared as git and the shell report them.
        let root = std::fs::canonicalize(private.path()).map_err(private_failed)?;
        std::fs::create_dir(root.join("nested")).map_err(private_failed)?;
        let mut out = Self {
            dir: dir.to_owned(),
            missing: None,
            checked: Vec::new(),
            operator: Vec::new(),
            private,
        };
        let repo = match Repository::find(dir, ask)? {
            Ok(repo) => repo,
            Err(missing) => {
                out.operator = read_config(|args| {
                    ask("/", args, &[]).map(|out| String::from_utf8_lossy(&out).into_owned())
                })?;
                out.missing = Some(missing);
                return Ok(out);
            }
        };
        allowed(&repo)?;
        let bin = root.join("bin");
        std::fs::create_dir(&bin).map_err(private_failed)?;
        write(&bin.join("git"), 0o700, launcher(&root)?.as_bytes()).map_err(private_failed)?;
        // A repository on this machine is reached only through the service of
        // its own guard ([`Self::service`]), which starts neither by name.
        for service in ["git-upload-pack", "git-receive-pack", "git-upload-archive"] {
            write(&bin.join(service), 0o700, UNCHECKED.as_bytes()).map_err(private_failed)?;
        }
        for script in ["git-sh-setup", "git-sh-i18n"] {
            symlink(exec_path()?.join(script), bin.join(script)).map_err(private_failed)?;
        }
        let first = Checked::new(repo, dir, root.join("common"), &root, ask)?;
        if first.repo.git_dir == first.repo.common_dir {
            first.name(&root)?;
        } else if first.repo.worktree_name().is_some() {
            let linked = root.join("linked");
            std::fs::create_dir(&linked).map_err(private_failed)?;
            first.name(&linked)?;
        }
        out.checked.push(first);
        out.nested(&root, untracked, allowed, ask)?;
        Ok(out)
    }

    /// Judges the repositories git enters from the first one, theirs
    /// included.
    fn nested(
        &mut self,
        root: &Path,
        untracked: bool,
        allowed: Allowed<'_>,
        ask: Ask<'_>,
    ) -> Result<(), String> {
        let mut level = 0..self.checked.len();
        for _ in 0..=MAX_NESTING {
            let end = self.checked.len();
            for at in level.clone() {
                let outer = &self.checked[at];
                let dir = match at {
                    0 => self.dir.clone(),
                    _ => outer.repo.top.clone().unwrap_or_default(),
                };
                let vars = outer.vars(root);
                let list = |args: &[String]| ask(&dir, args, &vars);
                for path in entered(&dir, untracked && outer.repo.top.is_some(), &list)? {
                    self.enter(&path, root, allowed, ask)?;
                }
            }
            level = end..self.checked.len();
            if level.is_empty() {
                return Ok(());
            }
        }
        Err(format!(
            "The repository {} nests submodules too deeply",
            self.dir
        ))
    }

    fn enter(
        &mut self,
        path: &str,
        root: &Path,
        allowed: Allowed<'_>,
        ask: Ask<'_>,
    ) -> Result<(), String> {
        let repo = Repository::find(path, ask)
            .and_then(|found| found)
            .map_err(|e| format!("The submodule at {path} cannot be read: {e}"))?;
        let own = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
        // git finds the repository around it when this is none after all.
        if repo.top.as_deref().map(Path::new) != Some(own.as_path())
            || self.checked.iter().any(|c| c.repo == repo)
        {
            return Ok(());
        }
        allowed(&repo)?;
        let dir = root.join("nested").join(self.checked.len().to_string());
        let checked = Checked::new(repo, path, dir.join("common"), root, ask)?;
        checked.name(&dir)?;
        self.checked.push(checked);
        Ok(())
    }

    /// The repository of the folder; the error is git's message when there
    /// is none.
    ///
    /// # Errors
    /// There is no repository.
    pub fn repository(&self) -> Result<&Repository, String> {
        match (&self.missing, self.checked.first()) {
            (None, Some(first)) => Ok(&first.repo),
            (missing, _) => Err(missing.clone().unwrap_or_default()),
        }
    }

    /// The repositories git may work in, with what each configures: the
    /// folder's own first.
    pub fn repositories(&self) -> impl Iterator<Item = (&Repository, &[ConfigEntry])> {
        self.checked.iter().map(|c| (&c.repo, &c.entries[..]))
    }

    /// Everything git reads in them.
    pub fn entries(&self) -> impl Iterator<Item = &ConfigEntry> {
        self.checked
            .iter()
            .flat_map(|c| &c.entries)
            .chain(&self.operator)
    }

    /// The arguments and variables of `git <args>` in the `at`th of
    /// [`Self::repositories`]; `network`: it may connect to a remote.
    ///
    /// # Errors
    /// There is no repository, or its configuration holds what is not
    /// accepted.
    pub fn run(
        &self,
        at: usize,
        args: &[&str],
        network: bool,
    ) -> Result<(Vec<String>, Vars), String> {
        let command = subcommand(args);
        let own_dir = args
            .iter()
            .take_while(|a| Some(**a) != command)
            .any(|a| a.starts_with("--git-dir="));
        let anywhere =
            own_dir || matches!(command, Some("clone" | "config" | "init" | "ls-remote"));
        if let Some(missing) = self.missing.as_ref().filter(|_| !anywhere) {
            return Err(missing.clone());
        }
        let entries: Vec<ConfigEntry> = self.entries().cloned().collect();
        let filters = changes_index(args) && operator_filter(&entries);
        let options = judge(&entries, network || filters).map_err(|keys| refusal(&keys))?;
        let full = hardened(
            options
                .into_iter()
                .chain(args.iter().map(|a| (*a).to_owned())),
        );
        let Some(checked) = self.checked.get(at) else {
            return Ok((full, Vars::new()));
        };
        let root = self.root();
        if own_dir || command == Some("init") {
            return Ok((full, Vars::new()));
        }
        if !network && command.is_some_and(|c| PLAIN.contains(&c)) {
            let position = args.iter().position(|a| Some(*a) == command).unwrap_or(0);
            // These two look at files by the settings of the repository.
            if let ["worktree", action, rest @ ..] = &args[position..]
                && let Some(needed) = match *action {
                    "add" => Some("--no-checkout"),
                    "remove" => Some("--force"),
                    _ => None,
                }
                && !rest.contains(&needed)
            {
                return Err(format!("git worktree {action} needs {needed} here"));
            }
            let git_dir = ("GIT_DIR".to_owned(), checked.repo.git_dir.clone());
            return Ok((full, vec![git_dir, checked.work_tree()]));
        }
        if changes_repository(command) {
            checked.make_folders(filters)?;
        }
        Ok((full, checked.vars(&root)))
    }

    fn root(&self) -> PathBuf {
        // Canonical when it was made.
        std::fs::canonicalize(self.private.path())
            .unwrap_or_else(|_| self.private.path().to_path_buf())
    }

    /// The shell command that starts `service`, git's other half, for a
    /// connection to this repository.
    ///
    /// # Errors
    /// As [`Self::run`].
    pub fn service(&self, service: &str) -> Result<String, String> {
        let (args, vars) = self.run(0, &[service], false)?;
        let mut words = vec!["env".to_owned()];
        let offline = super::NO_NETWORK.map(|(k, v)| (k.to_owned(), v.to_owned()));
        for (name, value) in vars.into_iter().chain(offline) {
            // The service finds its own directory in the path it is given.
            if name != "GIT_DIR" && name != "GIT_WORK_TREE" && name != "GIT_IMPLICIT_WORK_TREE" {
                words.push(format!("{name}={value}"));
            }
        }
        words.push(text(&exec_path()?.join("git")));
        words.extend(args);
        words
            .iter()
            .map(|w| quoted(Path::new(w)))
            .collect::<Result<Vec<_>, _>>()
            .map(|w| w.join(" "))
    }

    /// What git says, with the repository's paths for the private ones.
    #[must_use]
    pub fn shown(&self, said: &str) -> String {
        let Some(first) = self.checked.first() else {
            return said.to_owned();
        };
        let (private, common) = (text(&first.common), &first.repo.common_dir);
        let main = common.strip_suffix("/.git").unwrap_or(common);
        said.replace(&format!("{private}/"), &format!("{common}/"))
            .replace(&private, main)
    }

    /// Takes over into the repository what a run wrote to the copy: a
    /// branch's upstream, and that a history is no longer shallow.
    ///
    /// # Errors
    /// The repository's configuration cannot be written.
    pub fn settle(&self) -> Result<(), String> {
        for checked in &self.checked {
            let file = checked.common.join("config");
            let now = std::fs::read(&file).map_err(private_failed)?;
            if now != checked.config {
                checked.keep_config(&file)?;
            }
            if checked.common.join("shallow").symlink_metadata().is_err() {
                let dir = open_dir(Path::new(&checked.repo.common_dir))?;
                match rustix::fs::unlinkat(dir, "shallow", rustix::fs::AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                    Err(e) => return Err(format!("{}/shallow: {e}", checked.repo.common_dir)),
                }
            }
        }
        Ok(())
    }
}

/// Commands that write nothing but the index.
fn changes_repository(command: Option<&str>) -> bool {
    !matches!(
        command,
        Some(
            "cat-file"
                | "check-ignore"
                | "cherry"
                | "config"
                | "diff"
                | "for-each-ref"
                | "log"
                | "ls-files"
                | "ls-remote"
                | "ls-tree"
                | "merge-base"
                | "remote"
                | "rev-list"
                | "show"
                | "status"
        )
    )
}

impl Checked {
    /// Repeats in the repository's file the changes git made in the copy.
    /// `git config` starts no program, and works on the file it is given.
    fn keep_config(&self, changed: &Path) -> Result<(), String> {
        let before = changed.with_extension("before");
        write(&before, 0o600, &self.config).map_err(private_failed)?;
        let list = |file: &Path| {
            let args = ["config", "--no-includes", "--list", "-z", "--file"].map(String::from);
            super::output(&[&args[..], &[text(file)]].concat(), "/").map(|out| {
                out.split_terminator('\0')
                    .map(|e| e.split_once('\n').unwrap_or((e, "true")))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect::<Vec<_>>()
            })
        };
        let (old, new) = (list(&before)?, list(changed)?);
        let of = |all: &[(String, String)], key: &str| -> Vec<String> {
            all.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect()
        };
        let target = text(&Path::new(&self.repo.common_dir).join("config"));
        let write = |args: &[&str]| {
            // git follows a link here, and one may have come since.
            read_file(&open_dir(Path::new(&self.repo.common_dir))?, "config")?;
            let args: Vec<String> = ["config", "--file", &target]
                .iter()
                .chain(args)
                .map(|a| (*a).to_owned())
                .collect();
            // Another git may hold the lock for a moment.
            let mut tries = 0;
            loop {
                match super::output(&args, "/") {
                    Err(e) if e.contains("could not lock") && tries < 40 => {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    done => return done.map(drop),
                }
            }
        };
        let mut done = std::collections::HashSet::new();
        for (key, _) in old.iter().chain(&new) {
            let (was, is) = (of(&old, key), of(&new, key));
            if was == is || !done.insert(key) {
                continue;
            }
            if let [one] = &is[..] {
                write(&["--replace-all", key, one])?;
                continue;
            }
            // Exit 5: there is nothing to unset, which is what is wanted.
            if let Err(e) = write(&["--unset-all", key])
                && !e.is_empty()
            {
                return Err(e);
            }
            for value in &is {
                write(&["--add", key, value])?;
            }
        }
        Ok(())
    }
}
