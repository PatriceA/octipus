//! Which repository a git run in a folder works on, and whether all of it
//! lies in the folders the run may use. The folder alone does not say: git
//! looks for a repository upwards, a `.git` file and `core.worktree` name
//! other folders, a common directory, links and alternates lead to other
//! files, and a submodule is a repository of its own.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::Path;

use octipus_agent::repo_git::guard::Ask;
use octipus_agent::repo_git::{Guard, ask};

use crate::paths::resolve;
use crate::workspace_fs::WorkspaceFs;

pub use octipus_agent::repo_git::Repository;

/// The repository git works on from `dir`, once every part of it lies where
/// `fs` allows; `None` where git finds none. A work tree registered by its
/// main repository may have that one elsewhere. `untracked` as in
/// [`octipus_agent::repo_git::changes_index`].
///
/// # Errors
/// What lies outside, or cannot be checked.
pub fn contained(
    fs: &WorkspaceFs,
    dir: &str,
    untracked: bool,
) -> Result<Option<Repository>, String> {
    let guard = Guard::open(dir, untracked, &|repo| allowed(fs, repo), &ask)?;
    Ok(guard.repository().ok().cloned())
}

/// Every part of `repo` lies where `fs` allows.
///
/// # Errors
/// What lies outside, or cannot be checked.
pub fn allowed(fs: &WorkspaceFs, repo: &Repository) -> Result<(), String> {
    if fs.resolve("/").is_ok() {
        return Ok(());
    }
    check(fs, repo)
}

fn outside(what: &str) -> String {
    format!("The git repository uses {what}, which is outside the folders this chat may use")
}

fn check(fs: &WorkspaceFs, repo: &Repository) -> Result<(), String> {
    let inside = |p: &str| fs.resolve(p).is_ok();
    if let Some(top) = repo.top.as_deref().filter(|t| !inside(t)) {
        return Err(outside(top));
    }
    let registered = repo.is_registered_worktree();
    let mut seen = HashSet::new();
    for dir in [&repo.git_dir, &repo.common_dir] {
        if inside(dir) {
            links(fs, dir, &mut seen)?;
            alternates(fs, &resolve(&[dir, "objects"]), &mut seen)?;
        } else if !registered {
            return Err(outside(dir));
        }
    }
    Ok(())
}

/// Every link below `dir` leads to an allowed place. A submodule's own
/// directory (`modules`) is checked with the submodule.
fn links(fs: &WorkspaceFs, dir: &str, seen: &mut HashSet<String>) -> Result<(), String> {
    let mut todo = vec![dir.to_owned()];
    while let Some(dir) = todo.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let failed = |e: std::io::Error| format!("The git folder {dir} cannot be read: {e}");
        for entry in std::fs::read_dir(&dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let kind = entry.file_type().map_err(failed)?;
            let path = entry.path().to_string_lossy().into_owned();
            if kind.is_symlink() {
                let target = fs.resolve(&path).map_err(|_| outside(&path))?;
                if Path::new(&target).is_dir() {
                    todo.push(target);
                }
            } else if kind.is_dir() && entry.file_name() != "modules" {
                todo.push(path);
            }
        }
    }
    Ok(())
}

/// The object stores `objects` borrows from, and theirs.
fn alternates(fs: &WorkspaceFs, objects: &str, seen: &mut HashSet<String>) -> Result<(), String> {
    let mut todo = vec![objects.to_owned()];
    let mut done = HashSet::new();
    while let Some(objects) = todo.pop() {
        if !done.insert(objects.clone()) {
            continue;
        }
        let file = resolve(&[&objects, "info/alternates"]);
        let list = match std::fs::read(&file) {
            Ok(list) => list,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{file} cannot be read: {e}")),
        };
        let list = String::from_utf8(list).map_err(|_| format!("{file} is not UTF-8"))?;
        for line in list.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // git reads a leading quote as an escaped path.
            if line.starts_with('"') {
                return Err(outside(line));
            }
            let Ok(real) = std::fs::canonicalize(Path::new(&objects).join(line)) else {
                // git skips a store that is not there.
                continue;
            };
            let real = fs
                .resolve(&real.to_string_lossy())
                .map_err(|_| outside(line))?;
            links(fs, &real, seen)?;
            todo.push(real);
        }
    }
    Ok(())
}

/// A repository on this machine that git connects to.
#[derive(Debug)]
pub(super) struct Source {
    pub path: String,
    /// `None` for a bundle, which configures nothing.
    pub guard: Option<Guard>,
}

/// The local repository (or bundle) git opens for `spec`, a path relative to
/// `base` or a `file:` URL, all of it where `fs` allows.
/// git also tries the name with `.git` added. `untracked` as in
/// [`contained`].
///
/// # Errors
/// It is not there, is no repository, or uses something outside.
pub(super) fn local_source(
    fs: &WorkspaceFs,
    base: &str,
    spec: &str,
    untracked: bool,
    ask: Ask<'_>,
) -> Result<Source, String> {
    let path = match super::scheme_before(spec, "://") {
        Some(_) => file_url_path(spec)?,
        None if spec.starts_with('~') => {
            return Err(format!("{spec} names a home folder; use an absolute path"));
        }
        None => spec.to_owned(),
    };
    // Joined, not normalised: the system follows a link before `..`.
    let path = Path::new(base).join(path).to_string_lossy().into_owned();
    let path = path.trim_end_matches('/');
    for candidate in [path.to_owned(), format!("{path}.git")] {
        let Ok(real) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        let real = real.to_string_lossy().into_owned();
        fs.resolve(&real).map_err(|_| {
            format!("The repository {spec} is outside the folders this chat may use")
        })?;
        if Path::new(&real).is_dir() {
            let marked = |name| Path::new(&real).join(name).symlink_metadata().is_ok();
            if !marked(".git") && !marked("HEAD") {
                continue;
            }
            let guard = Guard::open(&real, untracked, &|repo| allowed(fs, repo), ask)?;
            let itself = guard.repository().is_ok_and(|r| {
                r.git_dir == real
                    || r.top.as_deref() == Some(&real)
                    || r.git_dir == resolve(&[&real, ".git"])
            });
            if !itself {
                return Err(format!("{spec} is not a git repository"));
            }
            return Ok(Source {
                path: real,
                guard: Some(guard),
            });
        }
        // A bundle; any other file could name a repository elsewhere.
        let mut magic = [0; 3];
        let bundle = std::fs::File::open(&real).and_then(|mut f| f.read_exact(&mut magic));
        if bundle.is_ok() && magic == *b"# v" {
            return Ok(Source {
                path: real,
                guard: None,
            });
        }
        return Err(format!("{spec} is not a git repository"));
    }
    Err(format!("There is no git repository at {spec}"))
}

/// The path a `file:` URL names on this machine, read as git reads it: no
/// host, and no query or fragment, which git takes for part of the path.
pub(super) fn file_url_path(url: &str) -> Result<String, String> {
    let bad = |why: &str| format!("Invalid file URL {url}: {why}");
    let path = super::scheme_before(url, "://")
        .map(|scheme| &url[scheme.len() + 3..])
        .filter(|p| p.starts_with('/'))
        .ok_or_else(|| bad("it needs an absolute path and no host"))?;
    if path.contains(['?', '#', '\\']) {
        return Err(bad("a query, fragment or backslash is not supported"));
    }
    let mut out = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let code = rest
            .get(..2)
            .and_then(|h| std::str::from_utf8(h).ok())
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .filter(|b| *b != 0)
            .ok_or_else(|| bad("an escape is not valid"))?;
        out.push(code);
        rest = &rest[2..];
    }
    String::from_utf8(out).map_err(|_| bad("the path is not UTF-8"))
}
