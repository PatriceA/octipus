//! The folders and files Octipus made for one workspace: measuring them for
//! the preview and removing them after the rows are gone. A link is removed
//! as a link; nothing behind one is touched. A git repository stays, wherever
//! it is found.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use octipus_models::media::MEDIA_CACHE_DIR;

/// More entries than this are not counted; the preview says so.
const MAX_ENTRIES: usize = 100_000;

/// What the walk of a workspace's folders found.
#[derive(Debug)]
pub(super) struct Tree {
    pub count: u64,
    pub bytes: u64,
    /// The walk saw everything.
    pub complete: bool,
    /// The files outside `.octipus` in the workspace folder: what people and
    /// agents put there.
    pub own: u64,
    pub own_bytes: u64,
    /// The git repositories it came to: they stay.
    pub repositories: Vec<PathBuf>,
    seen: usize,
}

impl Default for Tree {
    fn default() -> Self {
        Self {
            count: 0,
            bytes: 0,
            complete: true,
            own: 0,
            own_bytes: 0,
            repositories: Vec::new(),
            seen: 0,
        }
    }
}

/// Whether `dir` is a git repository or a worktree of one: it has a `.git`,
/// or is a bare repository itself.
pub(super) fn is_repository(dir: &Path) -> bool {
    let there = |name: &str| std::fs::symlink_metadata(dir.join(name)).is_ok();
    there(".git") || (there("HEAD") && there("objects") && there("refs"))
}

/// `keep` with and without its links resolved.
fn both(keep: &[PathBuf]) -> Vec<PathBuf> {
    keep.iter()
        .flat_map(|p| [Some(p.clone()), std::fs::canonicalize(p).ok()])
        .flatten()
        .collect()
}

/// Add the files under `root` to `tree`, without those in `keep` or in a
/// repository.
pub(super) fn measure(root: &Path, keep: &[PathBuf], own: bool, tree: &mut Tree) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let keep = both(keep);
    let mut todo = vec![(root, own)];
    while let Some((dir, own)) = todo.pop() {
        if keep.contains(&dir) {
            continue;
        }
        if is_repository(&dir) {
            tree.repositories.push(dir);
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if missing(&e) => continue,
            Err(_) => {
                tree.complete = false;
                continue;
            }
        };
        for entry in entries {
            if tree.seen >= MAX_ENTRIES {
                tree.complete = false;
                return;
            }
            tree.seen += 1;
            let Ok((path, meta)) = entry.and_then(|e| Ok((e.path(), e.metadata()?))) else {
                tree.complete = false;
                continue;
            };
            if meta.is_dir() {
                let own = own && path.file_name().is_none_or(|n| n != ".octipus");
                todo.push((path, own));
            } else if !keep.contains(&path) {
                tree.count += 1;
                tree.bytes += meta.len();
                if own {
                    tree.own += 1;
                    tree.own_bytes += meta.len();
                }
            }
        }
    }
}

/// What could not be removed, as `<path>: <why>`.
pub(super) type Failed = Vec<String>;

fn failure(path: &Path, e: &std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

/// Nothing is at the path any more, or a file is where its folder was.
fn missing(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Remove `path` and everything in it but what is in `keep` and every git
/// repository. One that is not there is fine; one that cannot be read or
/// removed does not stop the others.
pub(super) fn remove(path: &Path, keep: &[PathBuf]) -> Failed {
    let (mut keep, mut failed) = (both(keep), Vec::new());
    // First what stays, so that a folder with nothing to keep goes as one.
    let mut todo = vec![path.to_owned()];
    while let Some(dir) = todo.pop() {
        if keep.contains(&dir) || !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if is_repository(&dir) {
            keep.push(dir);
            continue;
        }
        match std::fs::read_dir(&dir).and_then(Iterator::collect::<std::io::Result<Vec<_>>>) {
            Ok(entries) => todo.extend(
                entries
                    .iter()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(std::fs::DirEntry::path),
            ),
            Err(e) if missing(&e) => {}
            // What is in it is not known, so it stays.
            Err(e) => {
                failed.push(failure(&dir, &e));
                keep.push(dir);
            }
        }
    }
    remove_all(path, &keep, &mut failed);
    failed
}

fn remove_all(path: &Path, keep: &[PathBuf], failed: &mut Failed) {
    if keep.iter().any(|k| k == path) {
        return;
    }
    let mut note = |r: std::io::Result<()>| {
        if let Err(e) = r
            && !missing(&e)
        {
            failed.push(failure(path, &e));
        }
    };
    match std::fs::symlink_metadata(path) {
        Err(e) => note(Err(e)),
        Ok(meta) if !meta.is_dir() => note(std::fs::remove_file(path)),
        Ok(_) if !keep.iter().any(|k| k.starts_with(path)) => note(std::fs::remove_dir_all(path)),
        Ok(_) => match std::fs::read_dir(path).and_then(Iterator::collect) {
            Err(e) => note(Err(e)),
            Ok(entries) => {
                let entries: Vec<std::fs::DirEntry> = entries;
                for entry in entries {
                    remove_all(&entry.path(), keep, failed);
                }
            }
        },
    }
}

/// Remove `<folder>/.octipus/<name>` for each of `names`, such as
/// `attachments/<chat>`, with the copies made of its images. The folder can
/// belong to a project, and a link in it leads into something else: nothing
/// is removed through one.
pub(super) fn remove_kept(folder: &Path, names: &HashSet<String>) -> Failed {
    let real = |dir: &Path| std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    let own = folder.join(".octipus");
    let mut failed = Vec::new();
    if !real(&own) {
        return failed;
    }
    let cache = folder.join(MEDIA_CACHE_DIR);
    let cache = (real(&own.join("media")) && real(&cache)).then_some(cache);
    for name in names {
        let name = Path::new(name);
        let plain = name.components().all(|c| matches!(c, Component::Normal(_)));
        let parents = name
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty());
        if !plain || !parents.into_iter().all(|p| real(&own.join(p))) {
            continue;
        }
        let path = own.join(name);
        if let Some(cache) = &cache {
            remove_copies(&path, cache);
        }
        remove_all(&path, &[], &mut failed);
    }
    failed
}

/// The model-ready copies of the images in `path`, named by their content.
/// Another chat with the same image makes its copy again.
fn remove_copies(path: &Path, cache: &Path) {
    let files = std::fs::read_dir(path).map_or_else(
        |_| vec![path.to_owned()],
        |entries| entries.flatten().map(|e| e.path()).collect(),
    );
    for file in files {
        if !std::fs::symlink_metadata(&file)
            .is_ok_and(|m| m.is_file() && m.len() <= octipus_models::images::MAX_SOURCE_IMAGE_BYTES)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let name = octipus_security::crypto::sha256_hex(&bytes);
        for ext in ["png", "jpg"] {
            // The daily prune takes one that is left.
            let _ = std::fs::remove_file(cache.join(format!("{name}.{ext}")));
        }
    }
}

/// Remove one stored document, only inside `root` with links resolved.
pub(super) fn remove_document(root: &Path, path: &Path) -> Failed {
    let (Some(parent), Some(name), Ok(root)) = (
        path.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        path.file_name(),
        std::fs::canonicalize(root),
    ) else {
        return Vec::new();
    };
    if !parent.starts_with(&root) {
        tracing::warn!(path = %path.display(), "A document of a deleted workspace is outside the documents folder; its file stays");
        return Vec::new();
    }
    let mut failed = Vec::new();
    remove_all(&parent.join(name), &[], &mut failed);
    failed
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "text").unwrap();
    }

    #[test]
    fn a_link_goes_and_what_it_points_at_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, other) = (dir.path().join("ws"), dir.path().join("other"));
        write(&ws.join("files/a.txt"));
        write(&ws.join("files/.octipus/tool-output/x.txt"));
        write(&other.join("keep.txt"));
        symlink(&other, ws.join("files/link")).unwrap();
        symlink(other.join("keep.txt"), ws.join("files/file-link")).unwrap();
        let mut tree = Tree::default();
        measure(&ws, &[], true, &mut tree);
        assert_eq!((tree.count, tree.own, tree.complete), (4, 3, true));
        assert!(remove(&ws, &[]).is_empty());
        assert!(!ws.exists());
        assert!(other.join("keep.txt").exists());
        assert!(remove(&ws, &[]).is_empty());
    }

    #[test]
    fn a_folder_somebody_else_uses_stays_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        write(&ws.join("files/repos/shared/src/a.rs"));
        write(&ws.join("files/repos/own/b.rs"));
        write(&ws.join("files/c.txt"));
        let keep = [ws.join("files/repos/shared")];
        let mut tree = Tree::default();
        measure(&ws, &keep, true, &mut tree);
        assert_eq!(tree.count, 2);
        assert!(remove(&ws, &keep).is_empty());
        assert!(ws.join("files/repos/shared/src/a.rs").exists());
        assert!(!ws.join("files/repos/own").exists() && !ws.join("files/c.txt").exists());
    }

    #[test]
    fn a_repository_stays_whole_wherever_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        write(&ws.join("files/deep/er/repo/.git/HEAD"));
        write(&ws.join("files/deep/er/repo/work.rs"));
        write(&ws.join("files/deep/er/other.txt"));
        // A worktree, and a bare repository.
        write(&ws.join("files/tree/.git"));
        for part in ["HEAD", "objects/x", "refs/x"] {
            write(&ws.join("files/bare.git").join(part));
        }
        write(&ws.join("files/a.txt"));
        let mut tree = Tree::default();
        measure(&ws, &[], true, &mut tree);
        let real = std::fs::canonicalize(&ws).unwrap();
        tree.repositories.sort();
        assert_eq!(
            tree.repositories,
            ["bare.git", "deep/er/repo", "tree"].map(|p| real.join("files").join(p))
        );
        assert_eq!((tree.own, tree.own_bytes), (2, 8));
        assert!(remove(&ws, &[]).is_empty());
        assert!(!ws.join("files/a.txt").exists() && !ws.join("files/deep/er/other.txt").exists());
        for kept in ["deep/er/repo/work.rs", "tree/.git", "bare.git/objects/x"] {
            assert!(ws.join("files").join(kept).exists(), "{kept}");
        }
        // The folder itself is one.
        write(&ws.join(".git/HEAD"));
        write(&ws.join("b.txt"));
        assert!(remove(&ws, &[]).is_empty());
        assert!(ws.join("b.txt").exists());
    }

    #[test]
    fn kept_files_are_removed_by_name_and_never_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, linked) = (dir.path().join("repo"), dir.path().join("linked"));
        for id in ["mine", "theirs"] {
            write(&repo.join(format!(".octipus/attachments/{id}/a.png")));
        }
        let copy = |bytes: &[u8]| {
            repo.join(MEDIA_CACHE_DIR).join(format!(
                "{}.png",
                octipus_security::crypto::sha256_hex(bytes)
            ))
        };
        write(&copy(b"text"));
        write(&copy(b"another"));
        std::fs::create_dir_all(&linked).unwrap();
        symlink(repo.join(".octipus"), linked.join(".octipus")).unwrap();
        let names: HashSet<String> = [
            "attachments/mine",
            "attachments/../attachments/theirs",
            "/etc/x",
            "attachments/missing",
            "media/generated/missing.png",
        ]
        .map(str::to_owned)
        .into();
        assert!(remove_kept(&linked, &names).is_empty());
        assert!(repo.join(".octipus/attachments/mine/a.png").exists());
        assert!(remove_kept(&repo, &names).is_empty());
        assert!(!repo.join(".octipus/attachments/mine").exists());
        assert!(repo.join(".octipus/attachments/theirs/a.png").exists());
        assert!(!copy(b"text").exists() && copy(b"another").exists());
        // A file where the project was.
        assert!(remove_kept(&repo.join(".octipus/attachments/theirs/a.png"), &names).is_empty());
    }

    #[test]
    fn a_document_is_removed_only_inside_the_documents_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("documents"), dir.path().join("outside"));
        write(&root.join("a.pdf"));
        write(&outside.join("b.pdf"));
        symlink(&outside, root.join("link")).unwrap();
        assert!(remove_document(&root, &root.join("a.pdf")).is_empty());
        assert!(remove_document(&root, &outside.join("b.pdf")).is_empty());
        assert!(remove_document(&root, &root.join("link/b.pdf")).is_empty());
        assert!(!root.join("a.pdf").exists());
        assert!(outside.join("b.pdf").exists());
    }
}
