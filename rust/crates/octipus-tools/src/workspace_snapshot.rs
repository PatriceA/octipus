//! Workspace snapshots (src/core/agent/workspace-snapshot.ts): the files a
//! run left behind, measured from the filesystem rather than from the tool
//! counters, which miss everything written through `shell__run`.
//!
//! A snapshot maps each regular file's relative path to a stamp of its
//! modification time and size; diffing two counts creations, rewrites and
//! deletions. Every limit makes a snapshot report less change, never more:
//! caches and bytecode are pruned, a tree over the file cap or with an
//! unreadable directory is `truncated` and never diffed.
//!
//! Not here: the SSH execution environment's remote snapshot (environments
//! are refused by this server's shell paths).

use std::collections::HashMap;
use std::path::{MAIN_SEPARATOR, Path};

use crate::spill::SPILL_DIR;

/// Directories never walked: huge, or written by running the code.
const PRUNED_DIRS: [&str; 12] = [
    "node_modules",
    ".git",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    "venv",
    ".gradle",
    ".next",
    ".turbo",
];

/// Compiled output wherever it lands.
const IGNORED_SUFFIXES: [&str; 4] = [".pyc", ".pyo", ".class", ".o"];

/// What setuptools writes into `<name>.egg-info/`, ignored by exact name.
const EGG_INFO_FILES: [&str; 8] = [
    "PKG-INFO",
    "SOURCES.txt",
    "dependency_links.txt",
    "entry_points.txt",
    "namespace_packages.txt",
    "not-zip-safe",
    "requires.txt",
    "top_level.txt",
];

/// Built packages: by-product or deliverable, the caller decides.
const PACKAGE_SUFFIXES: [&str; 3] = [".whl", ".egg", ".tar.gz"];

/// `SNAPSHOT_MAX_FILES`.
pub const SNAPSHOT_MAX_FILES: usize = 20_000;

/// `WorkspaceSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    /// Relative path → `"<mtime ns>:<size>"`.
    pub files: HashMap<String, String>,
    /// The walk did not see the whole tree: not to be diffed.
    pub truncated: bool,
}

/// `relative(...).split(sep).join('/')`: the filters below match on `/`
/// paths; the stored key keeps the native separator, as Node's does.
fn to_slash(rel: &str, sep: char) -> std::borrow::Cow<'_, str> {
    if sep == '/' {
        rel.into()
    } else {
        rel.replace(sep, "/").into()
    }
}

/// `isHarnessArtifact`: the tool-output spill, by relative path.
fn is_harness_artifact(rel: &str) -> bool {
    rel == SPILL_DIR
        || rel
            .strip_prefix(SPILL_DIR)
            .is_some_and(|r| r.starts_with('/'))
}

/// `isEggInfoMetadata`.
fn is_egg_info_metadata(rel: &str) -> bool {
    let mut parts = rel.rsplit('/');
    let (Some(file), Some(dir)) = (parts.next(), parts.next()) else {
        return false;
    };
    dir.ends_with(".egg-info") && EGG_INFO_FILES.contains(&file)
}

fn is_package(rel: &str) -> bool {
    PACKAGE_SUFFIXES.iter().any(|s| rel.ends_with(s))
}

fn stamp(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{mtime}:{}", meta.len())
}

struct Walk<'a> {
    root: &'a Path,
    max_files: usize,
    files: HashMap<String, String>,
    truncated: bool,
}

impl Walk<'_> {
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    fn dir(&mut self, dir: &Path) {
        if self.truncated {
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            // Removed under us: the parent's listing shows the change.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                self.truncated = true;
                return;
            }
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        // Sorted (JavaScript string order) so the file cap cuts at the same
        // point on two walks of an unchanged tree.
        entries.sort_by(|a, b| {
            let (a, b) = (a.file_name(), b.file_name());
            a.to_string_lossy()
                .encode_utf16()
                .cmp(b.to_string_lossy().encode_utf16())
        });
        for entry in entries {
            if self.truncated {
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if PRUNED_DIRS.contains(&name.as_str())
                    || is_harness_artifact(&to_slash(&self.rel(&path), MAIN_SEPARATOR))
                {
                    continue;
                }
                self.dir(&path);
                continue;
            }
            // Symlinks are skipped, not followed.
            if !kind.is_file() || IGNORED_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                continue;
            }
            let rel = self.rel(&path);
            if is_egg_info_metadata(&to_slash(&rel, MAIN_SEPARATOR)) {
                continue;
            }
            if self.files.len() >= self.max_files {
                self.truncated = true;
                return;
            }
            // Vanished between listing and stat: the diff shows it.
            if let Ok(meta) = std::fs::metadata(&path) {
                self.files.insert(rel, stamp(&meta));
            }
        }
    }
}

/// `workspaceSnapshotConfig(maxFiles)`: the walk's rules for the remote
/// program (`REMOTE_FILESYSTEM_PROGRAM`'s `snapshot`).
#[must_use]
pub fn snapshot_config(max_files: usize) -> serde_json::Value {
    serde_json::json!({
        "maxFiles": max_files,
        "pruned": PRUNED_DIRS,
        "suffixes": IGNORED_SUFFIXES,
        "egg": EGG_INFO_FILES,
        "spill": SPILL_DIR,
    })
}

/// The remote program's `{ files: [[path, stamp]], truncated }`; `None`
/// for any other shape.
#[must_use]
pub fn from_remote(answer: &serde_json::Value) -> Option<WorkspaceSnapshot> {
    let files = answer
        .get("files")?
        .as_array()?
        .iter()
        .map(|f| {
            Some((
                f.get(0)?.as_str()?.to_owned(),
                f.get(1)?.as_str()?.to_owned(),
            ))
        })
        .collect::<Option<HashMap<_, _>>>()?;
    Some(WorkspaceSnapshot {
        files,
        truncated: answer.get("truncated")?.as_bool()?,
    })
}

/// `snapshotWorkspace(root)`: a missing root is an empty snapshot (all that
/// is written later counts); `None` only when the root exists but cannot be
/// read.
#[must_use]
pub fn snapshot_workspace(root: &str, max_files: usize) -> Option<WorkspaceSnapshot> {
    let root = Path::new(root);
    match std::fs::read_dir(root) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some(WorkspaceSnapshot::default());
        }
        Err(e) => {
            tracing::warn!(err = %e, root = %root.display(), "Workspace snapshot: root unreadable");
            return None;
        }
    }
    let mut walk = Walk {
        root,
        max_files,
        files: HashMap::new(),
        truncated: false,
    };
    walk.dir(root);
    Some(WorkspaceSnapshot {
        files: walk.files,
        truncated: walk.truncated,
    })
}

/// `countChangedFiles(before, after, { countPackages })`: created, rewritten
/// or deleted files; `None` (no evidence, never "no change") when either
/// side is missing or truncated. A package the run created counts only with
/// `count_packages`; one that existed and changed always counts.
#[must_use]
pub fn count_changed_files(
    before: Option<&WorkspaceSnapshot>,
    after: Option<&WorkspaceSnapshot>,
    count_packages: bool,
) -> Option<u64> {
    let (before, after) = (before?, after?);
    if before.truncated || after.truncated {
        return None;
    }
    let changed = after
        .files
        .iter()
        .filter(|(path, stamp)| {
            before.files.get(*path) != Some(*stamp)
                && (count_packages || !is_package(path) || before.files.contains_key(*path))
        })
        .count()
        + before
            .files
            .keys()
            .filter(|p| !after.files.contains_key(*p))
            .count();
    u64::try_from(changed).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_separators_match_filters() {
        let spill = to_slash(".octipus\\tool-output", '\\');
        assert!(is_harness_artifact(&spill));
        assert!(!is_harness_artifact(&to_slash(".octipus\\plans", '\\')));
        assert!(is_egg_info_metadata(&to_slash(
            "src\\p.egg-info\\PKG-INFO",
            '\\'
        )));
        assert!(!is_egg_info_metadata(&to_slash(
            "p.egg-info\\notes.txt",
            '\\'
        )));
        assert_eq!(to_slash("a\\b", '/'), "a\\b");
    }

    #[test]
    fn diffs_count_writes_and_skip_by_products() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let w = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w("keep.txt", "a");
        w("gone.txt", "a");
        w("old.whl", "a");
        let r = root.to_str().unwrap();
        let before = snapshot_workspace(r, SNAPSHOT_MAX_FILES).unwrap();
        w("keep.txt", "ab");
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        w("new.txt", "x");
        w("node_modules/x.js", "x");
        w("pkg/__pycache__/m.pyc", "x");
        w("a.pyc", "x");
        w("p.egg-info/PKG-INFO", "x");
        w(".octipus/tool-output/1.txt", "x");
        w(".octipus/plans/p.md", "x");
        w("dist/new.whl", "x");
        let after = snapshot_workspace(r, SNAPSHOT_MAX_FILES).unwrap();
        // keep (rewritten), gone (deleted), new, .octipus/plans/p.md.
        assert_eq!(
            count_changed_files(Some(&before), Some(&after), false),
            Some(4)
        );
        assert_eq!(
            count_changed_files(Some(&before), Some(&after), true),
            Some(5)
        );
        assert_eq!(count_changed_files(None, Some(&after), true), None);
        let capped = snapshot_workspace(r, 2).unwrap();
        assert!(capped.truncated);
        assert_eq!(
            count_changed_files(Some(&before), Some(&capped), true),
            None
        );
        assert_eq!(
            snapshot_workspace(&format!("{r}/missing"), 10),
            Some(WorkspaceSnapshot::default())
        );
    }
}
