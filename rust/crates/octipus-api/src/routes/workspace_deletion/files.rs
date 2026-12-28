//! The folders and files Octipus made for one workspace: measuring them for
//! the preview and removing them after the rows are gone. A link is removed
//! as a link; nothing behind one is touched. A git repository stays, wherever
//! it is found.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use octipus_models::media::MEDIA_CACHE_DIR;

/// More entries than this are not counted; the preview says so.
const MAX_ENTRIES: usize = 100_000;

/// The folder in the data and the documents folder that has everybody's.
pub(super) const USERS: &str = "users";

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
    /// What was not looked at: something else uses it, or the workspace lists
    /// it as its repository.
    pub kept: Vec<PathBuf>,
    /// What a folder that is itself a link leads to: that stays too.
    pub linked: Vec<PathBuf>,
    /// The folders outside the documents folder with how many documents they
    /// have: those stay.
    pub elsewhere: BTreeMap<PathBuf, u64>,
    /// The folders that are not there while their disk is not: [`is_away`].
    pub roots: Vec<PathBuf>,
    /// The folders that go and are there, or on a disk that is not.
    pub there: HashSet<PathBuf>,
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
            kept: Vec::new(),
            linked: Vec::new(),
            elsewhere: BTreeMap::new(),
            roots: Vec::new(),
            there: HashSet::new(),
            seen: 0,
        }
    }
}

/// Whether `dir` is a git repository or a worktree of one: it has a `.git`,
/// or is a bare repository itself. An error says that nobody can tell.
pub(super) fn is_repository(dir: &Path) -> std::io::Result<bool> {
    let there = |name: &str| match std::fs::symlink_metadata(dir.join(name)) {
        Ok(_) => Ok(true),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(e),
    };
    Ok(there(".git")? || (there("HEAD")? && there("objects")? && there("refs")?))
}

/// `path` with the links on the way to it resolved, but not one that it is
/// itself.
fn real(path: &Path) -> std::io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(std::fs::canonicalize(parent)?.join(name)),
        _ => Err(ErrorKind::InvalidInput.into()),
    }
}

/// `paths` as they are written and with their links resolved, sorted.
pub(super) fn both(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = paths
        .iter()
        .flat_map(|p| [Some(p.clone()), real(p).ok(), std::fs::canonicalize(p).ok()])
        .flatten()
        .collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// Add the files under `root` to `tree`, without those in `keep` or in a
/// repository.
pub(super) fn measure(root: &Path, keep: &[PathBuf], own: bool, tree: &mut Tree) {
    let looked = real(root).and_then(|root| Ok((std::fs::symlink_metadata(&root)?, root)));
    let root = match looked {
        Ok((meta, root)) if meta.is_dir() => root,
        Ok((_, root)) => {
            // It goes as a link.
            match std::fs::canonicalize(&root) {
                Ok(target) if target != root => tree.linked.push(target),
                Ok(_) => {}
                Err(_) => tree.linked.extend(std::fs::read_link(&root).ok()),
            }
            return;
        }
        Err(e) => {
            tree.complete &= missing(&e);
            return;
        }
    };
    let keep = both(keep);
    let mut todo = vec![(root, own)];
    while let Some((dir, own)) = todo.pop() {
        if keep.contains(&dir) {
            continue;
        }
        match is_repository(&dir) {
            Ok(false) => {}
            Ok(true) => {
                tree.repositories.push(dir);
                continue;
            }
            Err(_) => {
                tree.complete = false;
                continue;
            }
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

/// What could not be removed. Why is in the log.
pub(super) type Failed = Vec<PathBuf>;

/// Nothing is at the path any more, or a file is where its folder was.
fn missing(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// The one way the deletion removes anything: `path` and everything in it but
/// what is in `keep` and every git repository. Links on the way to `path` are
/// followed, `path` itself and everything in it is not. What is not there is
/// fine; what cannot be read or removed stays, is answered and does not stop
/// the rest.
pub(super) fn remove(path: &Path, keep: &[PathBuf]) -> Failed {
    let mut failed = Vec::new();
    match real(path) {
        Ok(path) => {
            clear(&path, &both(keep), &mut failed);
        }
        Err(e) if missing(&e) => {}
        Err(e) => note(path, &e, &mut failed),
    }
    failed
}

fn note(path: &Path, e: &std::io::Error, failed: &mut Failed) {
    tracing::warn!(path = %path.display(), err = %e, "A file of a deleted workspace could not be removed");
    failed.push(path.to_owned());
}

/// Whether nothing is at `path` any more.
fn clear(path: &Path, keep: &[PathBuf], failed: &mut Failed) -> bool {
    if keep.binary_search_by(|k| k.as_path().cmp(path)).is_ok() {
        return false;
    }
    let gone = std::fs::symlink_metadata(path).and_then(|meta| {
        if !meta.is_dir() {
            return std::fs::remove_file(path).map(|()| true);
        }
        if is_repository(path)? {
            return Ok(false);
        }
        let entries: Vec<_> = std::fs::read_dir(path)?.collect::<Result<_, _>>()?;
        let mut empty = true;
        for entry in entries {
            empty &= clear(&entry.path(), keep, failed);
        }
        if empty {
            std::fs::remove_dir(path)?;
        }
        Ok(empty)
    });
    gone.unwrap_or_else(|e| {
        let gone = missing(&e);
        if !gone {
            note(path, &e, failed);
        }
        gone
    })
}

/// Whether removing the worktree `path` would take a git repository with it:
/// one in it, also where git does not look, or the store of a submodule. Also
/// when nobody can tell.
pub(super) fn holds_repository(path: &Path) -> bool {
    let holds = || -> std::io::Result<bool> {
        let link = std::fs::read_to_string(path.join(".git"))?;
        let git = link.trim().strip_prefix("gitdir: ");
        let modules = path
            .join(git.ok_or(ErrorKind::InvalidData)?)
            .join("modules");
        match std::fs::symlink_metadata(modules) {
            Ok(_) => return Ok(true),
            Err(e) if missing(&e) => {}
            Err(e) => return Err(e),
        }
        let mut todo = vec![path.to_owned()];
        while let Some(dir) = todo.pop() {
            if dir != path && is_repository(&dir)? {
                return Ok(true);
            }
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    todo.push(entry.path());
                }
            }
        }
        Ok(false)
    };
    holds().unwrap_or(true)
}

/// Where `<folder>/.octipus/<name>` is for each of `names`, such as
/// `attachments/<chat>`; an error when nobody can tell. The folder can belong
/// to a project, and a link in it leads into something else: nothing behind
/// one is answered.
pub(super) fn kept_paths(
    folder: &Path,
    names: &HashSet<String>,
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let real = |dir: &Path| match std::fs::symlink_metadata(dir) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(e),
    };
    let own = folder.join(".octipus");
    let mut found = Vec::new();
    if names.is_empty() || !real(&own)? {
        return Ok(found);
    }
    for name in names {
        let path = Path::new(name);
        let mut inside = path.components().all(|c| matches!(c, Component::Normal(_)));
        for parent in path.ancestors().skip(1) {
            inside = inside && real(&own.join(parent))?;
        }
        if inside {
            found.push((name.clone(), own.join(name)));
        }
    }
    Ok(found)
}

/// Where Octipus keeps files for the chats that worked in `folder`; not behind
/// a link, as in [`kept_paths`].
pub(super) fn kept_areas(folder: &Path) -> Vec<PathBuf> {
    let own = folder.join(".octipus");
    if own.is_symlink() {
        return Vec::new();
    }
    unlinked(&["attachments", "media", "tool-output"].map(|area| own.join(area)))
}

/// Whether a git repository is among what Octipus kept in `folder` for any
/// chat; also when nobody can tell.
pub(super) fn kept_repository(folder: &Path) -> bool {
    let mut tree = Tree::default();
    match kept_paths(folder, &["attachments", "media"].map(str::to_owned).into()) {
        Ok(found) => found
            .iter()
            .for_each(|(_, path)| measure(path, &[], false, &mut tree)),
        Err(_) => return true,
    }
    !tree.complete || !tree.repositories.is_empty()
}

/// Remove those of `names` in `folder`, with the copies made of their images,
/// but nothing in `shared` and not what is in `keep`. Answers the names that
/// could not be removed.
pub(super) fn remove_kept(
    folder: &Path,
    names: &HashSet<String>,
    shared: &[PathBuf],
    keep: &[PathBuf],
    failed: &mut Failed,
) -> Vec<String> {
    let found = match kept_paths(folder, names) {
        Ok(found) => found,
        Err(e) => {
            note(&folder.join(".octipus"), &e, failed);
            return names.iter().cloned().collect();
        }
    };
    let (shared, mut again) = (both(shared), Vec::new());
    for (name, path) in found {
        // In a folder that something else works in.
        if both(std::slice::from_ref(&path))
            .iter()
            .any(|p| shared.iter().any(|s| p.starts_with(s)))
        {
            continue;
        }
        if is_repository(&path).is_ok_and(|is| !is) {
            remove_copies(folder, &path);
        }
        let left = remove(&path, keep);
        if !left.is_empty() {
            again.push(name);
            failed.extend(left);
        }
    }
    again
}

/// The model-ready copies of the images in `path`, named by their content.
/// Another chat with the same image makes its copy again.
fn remove_copies(folder: &Path, path: &Path) {
    let real = |dir: &Path| std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    let cache = folder.join(MEDIA_CACHE_DIR);
    if !cache.parent().is_some_and(real) || !real(&cache) {
        return;
    }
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
            remove(&cache.join(format!("{name}.{ext}")), &[]);
        }
    }
}

/// Whether the stored document `path` is there, but outside `root` with links
/// resolved: then its file stays.
pub(super) fn is_elsewhere(root: &Path, path: &Path) -> std::io::Result<bool> {
    let found = real(path).and_then(|p| std::fs::symlink_metadata(&p).map(|_| p));
    match (found, std::fs::canonicalize(root)) {
        (Ok(found), Ok(root)) => Ok(!found.starts_with(root)),
        // Below no folder that is there, so not in that one either.
        (Ok(_), Err(e)) if missing(&e) => Ok(true),
        (Err(e), _) if missing(&e) => Ok(false),
        (Ok(_), Err(e)) | (Err(e), _) => Err(e),
    }
}

/// Whether `folder` is in one of `homes` that is only a link, by whatever
/// name: nothing behind that link goes.
pub(super) fn is_behind_link(folder: &Path, homes: &[PathBuf]) -> bool {
    homes.iter().filter(|h| h.is_symlink()).any(|home| {
        let homes = both(std::slice::from_ref(home));
        both(&[folder.to_owned()])
            .iter()
            .any(|f| homes.iter().any(|h| f.starts_with(h)))
    })
}

/// Whether `path` is `link` or leads through it, by whatever name of the
/// folder that `link` is in.
pub(super) fn is_through(link: &Path, path: &Path) -> bool {
    real(link).is_ok_and(|link| path.ancestors().any(|a| real(a).is_ok_and(|a| a == link)))
}

/// Those of `folders` that are no link: such a one goes as a link, so what it
/// leads to is not in it.
pub(super) fn unlinked(folders: &[PathBuf]) -> Vec<PathBuf> {
    let real = folders.iter().filter(|f| !f.is_symlink());
    real.cloned().collect()
}

/// `path` and what the links on the way lead to, also while nothing is there.
pub(super) fn names(path: &Path) -> Vec<PathBuf> {
    let mut names = vec![path.to_owned()];
    // More links than this are a circle.
    while names.len() < 40 {
        let led = names.last().and_then(|now| {
            now.ancestors().find_map(|link| {
                let target = link.parent()?.join(std::fs::read_link(link).ok()?);
                let mut led = PathBuf::new();
                for part in target.join(now.strip_prefix(link).ok()?).components() {
                    if part == Component::ParentDir {
                        led.pop();
                    } else {
                        led.push(part);
                    }
                }
                Some(led)
            })
        });
        let Some(led) = led else { break };
        names.push(led);
    }
    names
}

/// Those of `roots` that are not there: their disk is not mounted.
pub(super) fn away(roots: &[PathBuf]) -> Vec<PathBuf> {
    // A link to it can be there all the same.
    let away = |root: &&PathBuf| std::fs::metadata(root).is_err();
    roots.iter().filter(away).cloned().collect()
}

/// Whether `path` is on the disk of one of `away`, so that nobody can tell
/// whether it is gone. That disk can be back by now.
pub(super) fn is_away(away: &[PathBuf], path: &Path) -> bool {
    let below = |root: &PathBuf| {
        // `users` is in the folder that is the root.
        let disk = root.parent().filter(|_| root.ends_with(USERS));
        path.starts_with(disk.unwrap_or(root))
    };
    away.iter().any(below)
}

/// Whether nothing is at `path`; an error when nobody can tell.
pub(super) fn is_missing(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if missing(&e) => Ok(true),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "text").unwrap();
    }

    fn kept_gone(folder: &Path, names: &HashSet<String>) -> bool {
        let mut failed = Vec::new();
        remove_kept(folder, names, &[], &[], &mut failed).is_empty() && failed.is_empty()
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
        assert!(kept_gone(&linked, &names));
        assert!(repo.join(".octipus/attachments/mine/a.png").exists());
        assert!(kept_gone(&repo, &names));
        assert!(!repo.join(".octipus/attachments/mine").exists());
        assert!(repo.join(".octipus/attachments/theirs/a.png").exists());
        assert!(!copy(b"text").exists() && copy(b"another").exists());
        // A file where the project was.
        assert!(kept_gone(
            &repo.join(".octipus/attachments/theirs/a.png"),
            &names
        ));
    }

    #[test]
    fn a_document_outside_the_documents_folder_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("documents"), dir.path().join("outside"));
        write(&root.join("a.pdf"));
        write(&outside.join("b.pdf"));
        symlink(&outside, root.join("link")).unwrap();
        let elsewhere = |root: &Path, path: &Path| is_elsewhere(root, path).unwrap();
        assert!(!elsewhere(&root, &root.join("a.pdf")));
        assert!(!elsewhere(&root, &root.join("missing.pdf")));
        assert!(elsewhere(&root, &outside.join("b.pdf")));
        assert!(elsewhere(&root, &root.join("link/b.pdf")));
        assert!(elsewhere(&dir.path().join("missing"), &root.join("a.pdf")));
        let circle = dir.path().join("circle");
        symlink(&circle, &circle).unwrap();
        assert!(is_elsewhere(&circle, &root.join("a.pdf")).is_err());
    }

    #[test]
    fn what_stays_is_found_through_a_linked_root() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, root) = (dir.path().join("disk"), dir.path().join("root"));
        write(&disk.join("ws/files/listed/a.rs"));
        write(&disk.join("ws/files/other/b.rs"));
        write(&disk.join("ws/files/c.txt"));
        symlink(&disk, &root).unwrap();
        // One as it is written, one with the link resolved.
        let real = std::fs::canonicalize(&disk).unwrap();
        let keep = [root.join("ws/files/listed"), real.join("ws/files/other")];
        let mut tree = Tree::default();
        measure(&root.join("ws"), &keep, true, &mut tree);
        assert_eq!(tree.count, 1);
        assert!(remove(&root.join("ws"), &keep).is_empty());
        assert!(disk.join("ws/files/listed/a.rs").exists());
        assert!(disk.join("ws/files/other/b.rs").exists());
        assert!(!disk.join("ws/files/c.txt").exists());
        // A home that is a link itself goes as one.
        symlink(disk.join("ws"), dir.path().join("home")).unwrap();
        let mut tree = Tree::default();
        measure(&dir.path().join("home"), &[], true, &mut tree);
        assert_eq!((tree.count, tree.linked), (0, vec![disk.join("ws")]));
        assert!(remove(&root.join("../home"), &[]).is_empty());
        assert!(!dir.path().join("home").exists() && disk.join("ws/files/other").exists());
    }

    #[test]
    fn what_is_on_a_disk_that_is_not_there_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (data, other) = (dir.path().join("data"), dir.path().join("other"));
        write(&data.join("a.txt"));
        write(&other.join("b.txt"));
        // The folder it is mounted at is there.
        let away = away(&[data.join(USERS), other]);
        assert_eq!(away, [data.join(USERS)]);
        for (path, is) in [
            ("data/users/x", true),
            ("data/trajectories/x.jsonl", true),
            ("data/a.txt", true),
            ("other/missing", false),
            ("database/x", false),
        ] {
            assert_eq!(is_away(&away, &dir.path().join(path)), is, "{path}");
        }
    }

    #[test]
    fn a_folder_has_its_names_also_while_its_disk_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let at = |path: &str| dir.path().join(path);
        symlink("mnt/../two", at("one")).unwrap();
        symlink(at("disk"), at("two")).unwrap();
        assert_eq!(
            names(&at("one/users")),
            [at("one/users"), at("two/users"), at("disk/users")]
        );
        assert_eq!(away(&[at("one")]), [at("one")]);
        symlink(at("circle"), at("circle")).unwrap();
        assert_eq!(names(&at("circle")).len(), 40);
    }

    #[test]
    fn a_repository_in_an_upload_stays() {
        let dir = tempfile::tempdir().unwrap();
        let upload = dir.path().join(".octipus/attachments/mine");
        write(&upload.join("notes.txt"));
        write(&upload.join("unpacked/.git/HEAD"));
        write(&upload.join("unpacked/work.rs"));
        let names = HashSet::from(["attachments/mine".to_owned()]);
        assert!(kept_gone(dir.path(), &names));
        assert!(upload.join("unpacked/work.rs").exists() && !upload.join("notes.txt").exists());
        let mut tree = Tree::default();
        for (_, path) in kept_paths(dir.path(), &names).unwrap() {
            measure(&path, &[], false, &mut tree);
        }
        assert_eq!(tree.repositories.len(), 1);
    }

    #[test]
    fn what_cannot_be_looked_at_stays_and_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        // Too long a name for `<dir>/.git` is an error that is not "not there".
        let mut deep = dir.path().join("ws");
        std::fs::create_dir(&deep).unwrap();
        write(&deep.join("a.txt"));
        assert!(is_repository(&deep).is_ok_and(|is| !is));
        assert!(is_repository(&deep.join("a.txt")).is_ok_and(|is| !is));
        assert!(is_repository(&deep.join("missing")).is_ok_and(|is| !is));
        while deep.as_os_str().len() < 4200 {
            deep.push("x".repeat(200));
        }
        assert!(is_repository(&deep).is_err());
        // A link in a circle on the way.
        let circle = dir.path().join("circle");
        symlink(&circle, &circle).unwrap();
        assert!(is_repository(&circle).is_err());
        assert_eq!(remove(&circle.join("x"), &[]), [circle.join("x")]);
        let mut tree = Tree::default();
        measure(&dir.path().join("missing"), &[], true, &mut tree);
        assert!(tree.complete);
        measure(&circle.join("x"), &[], true, &mut tree);
        assert!(!tree.complete, "nobody could look");
        // What was kept in a folder that cannot be read is tried again.
        let names = HashSet::from(["attachments/mine".to_owned()]);
        let mut failed = Vec::new();
        assert_eq!(
            remove_kept(&circle, &names, &[], &[], &mut failed),
            ["attachments/mine"]
        );
        assert_eq!(failed, [circle.join(".octipus")]);
        assert!(remove(&circle, &[]).is_empty() && !circle.is_symlink());
    }

    #[test]
    fn a_worktree_with_a_repository_in_it_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let (git, tree) = (dir.path().join("git"), dir.path().join("tree"));
        write(&git.join("HEAD"));
        write(&tree.join("src/a.rs"));
        assert!(holds_repository(&tree), "nobody can tell");
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        assert!(!holds_repository(&tree));
        std::fs::create_dir(git.join("modules")).unwrap();
        assert!(holds_repository(&tree));
        std::fs::remove_dir(git.join("modules")).unwrap();
        write(&tree.join("target/clone/.git/HEAD"));
        assert!(holds_repository(&tree));
    }
}
