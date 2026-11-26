//! `WorkspaceFS` (src/security/workspace-fs.ts), the personal-workspace
//! part: the per-(user, workspace) root an agent's file tools resolve paths
//! against, and the strict resolver that refuses anything outside it.
//!
//! Not here yet (each arrives with the item that needs it): space roots and
//! guest folders, execution environments, the companion's source files.

use std::path::Path;

use crate::ToolContext;
use crate::paths::{basename, dirname, is_inside, resolve};

/// The `workspace` section of Node's config the file tools read.
#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    /// `workspace.rootPath` (`WORKSPACE_PATH`, default `~/.octipus/workspace`).
    pub root_path: String,
    /// `workspace.additionalPaths` (`WORKSPACE_ADDITIONAL_PATHS`).
    pub additional_paths: Vec<String>,
    /// `workspace.sessionFolders` (default on).
    pub session_folders: bool,
}

/// A path the resolver refused (Node's `WorkspaceFsError`, any code: the
/// tools report every one of them the same way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutsideWorkspace;

/// A user id Node accepts as real (`isRealUserId`): a UUID.
#[must_use]
pub fn is_real_user_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// `os.tmpdir()`: `$TMPDIR` without a trailing slash, else `/tmp`.
fn tmpdir() -> String {
    let t = std::env::var("TMPDIR").unwrap_or_default();
    let t = t.trim_end_matches('/');
    if t.is_empty() {
        "/tmp".to_owned()
    } else {
        t.to_owned()
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceFs {
    /// Absolute path of this workspace's files directory (lexical).
    pub root: String,
    extra_allowed: Vec<String>,
}

impl WorkspaceFs {
    /// `WorkspaceFS.forAgent` for an agent of a real user in a personal
    /// workspace: `<rootPath>/users/<user>/workspaces/<segment>/files`, plus
    /// `additionalPaths`, the `/tmp/assistant-` scratch prefixes and the
    /// agent's `projectPath`.
    ///
    /// # Errors
    /// Node's message for a context without a real user.
    pub fn for_agent(config: &WorkspaceConfig, ctx: &ToolContext) -> Result<Self, String> {
        if !is_real_user_id(&ctx.user_id) {
            let who = if ctx.user_id.is_empty() {
                "none"
            } else {
                &ctx.user_id
            };
            return Err(format!(
                "agent context has no real user ({who}); a system job passes {{ system: true, root }}"
            ));
        }
        let data_root = resolve(&[if config.root_path.is_empty() {
            "./workspace"
        } else {
            &config.root_path
        }]);
        let segment = ctx.workspace_segment.as_deref().unwrap_or("default");
        let root = resolve(&[
            &data_root,
            "users",
            &ctx.user_id,
            "workspaces",
            segment,
            "files",
        ]);
        let mut extra: Vec<String> = config
            .additional_paths
            .iter()
            .map(|p| resolve(&[p]))
            .collect();
        extra.push("/tmp/assistant-".to_owned());
        extra.push(format!("{}/assistant-", tmpdir()));
        if let Some(project) = ctx.project_path.as_deref().filter(|p| !p.is_empty()) {
            extra.push(resolve(&[project]));
        }
        Ok(Self::with_root(&root, &extra))
    }

    /// `WorkspaceFS.withRoot`: an explicit root and extra allowed prefixes.
    #[must_use]
    pub fn with_root(root: &str, extra_allowed: &[String]) -> Self {
        Self {
            root: resolve(&[root]),
            extra_allowed: extra_allowed.iter().map(|p| resolve(&[p])).collect(),
        }
    }

    /// `ensureRootSync`: create the root when missing.
    ///
    /// # Errors
    /// The directory could not be created.
    pub fn ensure_root(&self) -> std::io::Result<()> {
        if Path::new(&self.root).exists() {
            Ok(())
        } else {
            std::fs::create_dir_all(&self.root)
        }
    }

    /// `resolve(userPath)`: the canonical (symlink-resolved) absolute path,
    /// or `OutsideWorkspace` when the lexical path or its real target lies
    /// outside the root and every extra prefix, or the path has a NUL.
    ///
    /// # Errors
    /// `OutsideWorkspace` as above.
    pub fn resolve(&self, user_path: &str) -> Result<String, OutsideWorkspace> {
        if user_path.contains('\0') {
            return Err(OutsideWorkspace);
        }
        let lexical = resolve(&[&self.root, user_path]);
        let real_root = real_path_best_effort(&self.root);
        if !is_inside(&self.root, &lexical)
            && !is_inside(&real_root, &lexical)
            && !self.in_extra_allowed(&lexical)
        {
            return Err(OutsideWorkspace);
        }
        let real = real_path_best_effort(&lexical);
        if !is_inside(&real_root, &real) && !self.in_extra_allowed(&real) {
            return Err(OutsideWorkspace);
        }
        Ok(real)
    }

    fn in_extra_allowed(&self, absolute: &str) -> bool {
        self.extra_allowed.iter().any(|p| {
            is_inside(p, absolute) || (is_transient(p) && absolute.starts_with(p.as_str()))
        })
    }
}

fn is_transient(prefix: &str) -> bool {
    prefix == "/tmp/assistant-" || prefix == resolve(&[&tmpdir(), "assistant-"])
}

/// `realPathBestEffort`: `realpath` of the path, or of its nearest existing
/// ancestor (at most 32 levels up) with the missing tail re-attached.
fn real_path_best_effort(lexical: &str) -> String {
    let canon = |p: &str| {
        std::fs::canonicalize(p)
            .ok()
            .map(|r| r.to_string_lossy().into_owned())
    };
    if Path::new(lexical).exists() {
        return canon(lexical).unwrap_or_else(|| lexical.to_owned());
    }
    let mut parent = dirname(lexical).to_owned();
    let mut tail = basename(lexical).to_owned();
    for _ in 0..32 {
        if Path::new(&parent).exists() {
            return canon(&parent).map_or_else(|| lexical.to_owned(), |r| resolve(&[&r, &tail]));
        }
        let next = dirname(&parent).to_owned();
        if next == parent {
            break;
        }
        tail = format!("{}/{tail}", basename(&parent));
        parent = next;
    }
    lexical.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_escapes_and_accepts_extras() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("out")).unwrap();
        let fs = WorkspaceFs::with_root(&root.to_string_lossy(), &["/tmp/assistant-".into()]);
        let real = std::fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(fs.resolve("a/b.txt").unwrap(), format!("{real}/a/b.txt"));
        assert_eq!(fs.resolve("../ws/x").unwrap(), format!("{real}/x"));
        assert!(fs.resolve("../x").is_err());
        assert!(fs.resolve("/etc/hostname").is_err());
        assert!(fs.resolve("out/hostname").is_err());
        assert!(fs.resolve("a\0b").is_err());
        assert!(fs.resolve("/tmp/assistant-123/x").is_ok());
        assert!(is_real_user_id("11111111-1111-4111-8111-111111111111"));
        assert!(!is_real_user_id("system"));
    }
}
