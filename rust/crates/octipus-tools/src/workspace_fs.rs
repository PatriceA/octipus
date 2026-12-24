//! `WorkspaceFS` (src/security/workspace-fs.ts), the personal-workspace
//! part: the per-(user, workspace) root an agent's file tools resolve paths
//! against, and the strict resolver that refuses anything outside it.
//!
//! A space turn gets the space's root (`forSpace`), narrowed to a guest's
//! folders.

use std::path::Path;

use crate::ToolContext;
use crate::environment::{Backend, ExecutionEnvironment};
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
    /// The root was judged as its canonical path ([`Self::at`]) and stays
    /// that: a link put in its place later leads out of it.
    fixed: bool,
    /// Where a relative path starts instead of `root`: the run's project
    /// folder or worktree, which is also an extra prefix.
    project: Option<String>,
    extra_allowed: Vec<String>,
    /// Single files outside the root and the prefixes ([`Self::with_files`]).
    files: Vec<String>,
    /// `isSpace`: rooted at a shared space's files, not a member's.
    pub is_space: bool,
    /// `guestFolders`: a guest reaches only these folders of the space
    /// (`None`: every member role but guest).
    guest_folders: Option<Vec<String>>,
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
        if let Some(space) = &ctx.space {
            return Self::for_space(config, &space.workspace_id, space.guest_folders.clone());
        }
        // A space turn whose membership was not resolved: no folder at all (fail closed).
        if ctx.in_space {
            return Self::for_space(
                config,
                ctx.workspace_id.as_deref().unwrap_or_default(),
                Some(Vec::new()),
            );
        }
        if let Some(environment) = ctx
            .environment
            .as_ref()
            .filter(|e| e.backend != Backend::Ssh)
        {
            return Self::for_environment(
                environment,
                ctx.project_path.as_deref(),
                ctx.account_authority,
            );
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
        let project = ctx
            .project_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| resolve(&[p]));
        extra.extend(project.clone());
        let mut fs = Self::with_root(&root, &extra);
        // An SSH environment's project is a path on the remote machine.
        fs.project = project.filter(|_| ctx.environment.is_none());
        Ok(fs)
    }

    /// `forAgent` in a host or sandbox execution environment
    /// ([`Self::in_environment`]).
    ///
    /// # Errors
    /// A project outside the environment's folders.
    pub fn for_environment(
        environment: &ExecutionEnvironment,
        project_path: Option<&str>,
        account: bool,
    ) -> Result<Self, String> {
        Self::in_environment(&environment.roots, project_path, account)
    }

    /// The files of a host or sandbox execution environment with these
    /// `roots`: rooted at the project (else the first root), which must lie
    /// in them once every link is followed, with the roots as extras (with
    /// account authority: the whole filesystem, `accountFileRoots`).
    ///
    /// # Errors
    /// A project outside the environment's folders.
    pub fn in_environment(
        roots: &[String],
        project_path: Option<&str>,
        account: bool,
    ) -> Result<Self, String> {
        let folder = project_path.map_or_else(
            || roots.first().cloned().unwrap_or_default(),
            |p| resolve(&[p]),
        );
        let folder = real_path_best_effort(&folder);
        if account {
            return Ok(Self::at(&folder, &["/".to_owned()]));
        }
        // A root may itself be a link: it allows where it leads.
        let real: Vec<String> = roots
            .iter()
            .map(|r| real_path_best_effort(&resolve(&[r])))
            .collect();
        if !real.iter().any(|r| is_inside(r, &folder)) {
            return Err("Project is outside the selected environment folders".into());
        }
        Ok(Self::at(&folder, &[roots, &real].concat()))
    }

    /// `WorkspaceFS.forSpace`: `<rootPath>/spaces/<id>/files`, no extras;
    /// a guest only under `guest_folders`.
    ///
    /// # Errors
    /// `not a space id: <id>` for anything but a UUID.
    pub fn for_space(
        config: &WorkspaceConfig,
        workspace_id: &str,
        guest_folders: Option<Vec<String>>,
    ) -> Result<Self, String> {
        if !is_real_user_id(workspace_id) {
            return Err(format!("not a space id: {workspace_id}"));
        }
        let data_root = if config.root_path.is_empty() {
            "./workspace"
        } else {
            &config.root_path
        };
        Ok(Self {
            root: resolve(&[data_root, "spaces", workspace_id, "files"]),
            fixed: false,
            project: None,
            extra_allowed: Vec::new(),
            files: Vec::new(),
            is_space: true,
            guest_folders,
        })
    }

    /// `WorkspaceFS.withRoot`: an explicit root and extra allowed prefixes.
    #[must_use]
    pub fn with_root(root: &str, extra_allowed: &[String]) -> Self {
        Self {
            root: resolve(&[root]),
            fixed: false,
            project: None,
            extra_allowed: extra_allowed.iter().map(|p| resolve(&[p])).collect(),
            files: Vec::new(),
            is_space: false,
            guest_folders: None,
        }
    }

    /// [`Self::with_root`] at a canonical path that was checked before: when
    /// a link takes its place, everything in it is refused.
    #[must_use]
    pub fn at(canonical: &str, extra_allowed: &[String]) -> Self {
        Self {
            fixed: true,
            ..Self::with_root(canonical, extra_allowed)
        }
    }

    /// The same files with more allowed prefixes.
    #[must_use]
    pub fn with_extra(mut self, prefixes: &[String]) -> Self {
        self.extra_allowed
            .extend(prefixes.iter().map(|p| resolve(&[p])));
        self
    }

    /// Whether something else took the place of a root that was checked
    /// ([`Self::at`]).
    #[must_use]
    pub fn moved(&self) -> bool {
        self.fixed && real_path_best_effort(&self.root) != self.root
    }

    /// Where the root leads.
    fn real_root(&self) -> String {
        if self.fixed {
            self.root.clone()
        } else {
            real_path_best_effort(&self.root)
        }
    }

    /// Also allow exactly these files, by their canonical paths: nothing
    /// beside or below them, and not once the path leads elsewhere.
    #[must_use]
    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = files;
        self
    }

    /// The folder relative paths start in: the project, else the root.
    #[must_use]
    pub fn base(&self) -> &str {
        self.project.as_deref().unwrap_or(&self.root)
    }

    /// Whether a resolved path lies in the root or the project itself, not
    /// in another allowed folder.
    #[must_use]
    pub fn owns(&self, resolved: &str) -> bool {
        [self.root.as_str(), self.base()].iter().any(|folder| {
            is_inside(folder, resolved) || is_inside(&real_path_best_effort(folder), resolved)
        })
    }

    /// Where a file the app keeps for the run goes (`.octipus/…`): under the
    /// root, not in the project. Answers the path to report, which is
    /// absolute when a relative one would start in the project, and the
    /// resolved path.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub fn kept(&self, relative: &str) -> Result<(String, String), OutsideWorkspace> {
        let target = self.resolve(&resolve(&[&self.root, relative]))?;
        let shown = if self.project.is_some() {
            target.clone()
        } else {
            relative.to_owned()
        };
        Ok((shown, target))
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
        let lexical = resolve(&[self.base(), user_path]);
        if self.files.contains(&lexical)
            && std::fs::canonicalize(&lexical).is_ok_and(|p| p == Path::new(&lexical))
            && Path::new(&lexical).is_file()
        {
            return Ok(lexical);
        }
        let real_root = self.real_root();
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
        // Deviation from Node (stricter): Node's `existsSync` follows a
        // dangling link, sees nothing and re-attaches the link name under its
        // parent, so a write through a link whose missing target is outside
        // escapes the workspace. The returned path stays Node's (delete and
        // move act on the link itself); only the refusal is added.
        let followed = followed_path(&lexical);
        if followed != real
            && !is_inside(&real_root, &followed)
            && !self.in_extra_allowed(&followed)
        {
            return Err(OutsideWorkspace);
        }
        // A dangling link can still point into another folder of this space.
        // The best-effort real path retains its lexical name; check its target too.
        if !self.in_guest_folders(&real_root, &real)
            || !self.in_guest_folders(&real_root, &followed)
        {
            return Err(OutsideWorkspace);
        }
        Ok(real)
    }

    /// `spaceRelative(absolute)`: `absolute` relative to a space's root (its
    /// lexical or real spelling), `/`-separated; `None` for a non-space root
    /// or a path outside it.
    #[must_use]
    pub fn space_relative(&self, absolute: &str) -> Option<String> {
        if !self.is_space {
            return None;
        }
        [self.root.clone(), self.real_root()]
            .into_iter()
            .find(|root| is_inside(root, absolute))
            .map(|root| crate::paths::relative(&root, absolute))
    }

    /// A guest's path lies under one of their folders, judged on the real
    /// path so a link inside a folder cannot reach the rest of the space.
    fn in_guest_folders(&self, real_root: &str, real: &str) -> bool {
        self.guest_folders.as_ref().is_none_or(|folders| {
            folders
                .iter()
                .any(|f| is_inside(&resolve(&[real_root, f]), real))
        })
    }

    /// Node's `WorkspaceFsError` message for a path [`Self::resolve`]
    /// refused.
    #[must_use]
    pub fn refusal_message(&self, user_path: &str) -> String {
        if user_path.contains('\0') {
            return "path contains a null byte".into();
        }
        let lexical = resolve(&[self.base(), user_path]);
        let real_root = self.real_root();
        if !is_inside(&self.root, &lexical)
            && !is_inside(&real_root, &lexical)
            && !self.in_extra_allowed(&lexical)
        {
            return format!("path resolves outside workspace: {lexical}");
        }
        let real = real_path_best_effort(&lexical);
        let followed = followed_path(&lexical);
        if (is_inside(&real_root, &real) || self.in_extra_allowed(&real))
            && (is_inside(&real_root, &followed) || self.in_extra_allowed(&followed))
            && (!self.in_guest_folders(&real_root, &real)
                || !self.in_guest_folders(&real_root, &followed))
        {
            let inside = crate::paths::relative(&self.root, &lexical);
            return format!(
                "path is outside the folders you were given in this space: {}",
                if inside.is_empty() { "." } else { &inside }
            );
        }
        let target = if !is_inside(&real_root, &real) && !self.in_extra_allowed(&real) {
            real
        } else {
            followed_path(&lexical)
        };
        format!("path resolves to a target outside workspace via symlink: {target}")
    }

    /// `persistentRoots()`: the host paths a shell command may write, from
    /// the same policy: the root and the non-transient extras that exist,
    /// resolved. Never a prefix's parent (notably /tmp).
    #[must_use]
    pub fn persistent_roots(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let candidates: Vec<String> = match &self.guest_folders {
            Some(folders) => folders.iter().map(|f| resolve(&[&self.root, f])).collect(),
            None => std::iter::once(&self.root)
                .chain(self.extra_allowed.iter().filter(|p| !is_transient(p)))
                .cloned()
                .collect(),
        };
        let candidates = candidates
            .iter()
            .filter(|p| Path::new(p).exists())
            .filter_map(|p| self.resolve(p).ok());
        for r in candidates {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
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
/// ancestor with the missing tail re-attached. Unbounded on purpose: a
/// depth cap fell back to the lexical path, which let a deep write under an
/// escaping symlink pass the check (Node had the same 32-level cap).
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
    loop {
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

/// Where a write to `lexical` lands, resolved one component at a time as the
/// kernel does for `open(O_CREAT)`: a symlink (dangling or not) is replaced by
/// its target and `..` pops the *physical* path built so far. Resolving a
/// link target as text instead let `link -> sub/inner/../..` escape when
/// `inner` was itself a symlink. Missing components are appended as-is;
/// nothing below them can be a link. Fails closed: on a loop or an unreadable
/// link it returns `/`, which is outside every workspace.
fn followed_path(lexical: &str) -> String {
    use std::collections::VecDeque;
    use std::path::{Component, PathBuf};
    let mut todo: VecDeque<std::ffi::OsString> = Path::new(lexical)
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect();
    let mut cur = PathBuf::from("/");
    let mut hops = 0u32;
    while let Some(part) = todo.pop_front() {
        if part == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(&part);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                let Ok(target) = std::fs::read_link(&next) else {
                    return "/".to_owned();
                };
                if hops > MAX_SYMLINK_HOPS {
                    return "/".to_owned();
                }
                if target.is_absolute() {
                    cur = PathBuf::from("/");
                }
                for c in target.components().rev() {
                    match c {
                        Component::Normal(n) => todo.push_front(n.to_owned()),
                        Component::ParentDir => todo.push_front("..".into()),
                        _ => {}
                    }
                }
            }
            _ => cur = next,
        }
    }
    cur.to_string_lossy().into_owned()
}

/// Symlink hops before giving up, as Linux `MAXSYMLINKS` (ELOOP).
const MAX_SYMLINK_HOPS: u32 = 40;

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

    #[test]
    fn a_checked_root_does_not_follow_a_link_put_in_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        for name in ["repo", "other"] {
            std::fs::create_dir(base.join(name)).unwrap();
            std::fs::write(base.join(name).join("a.txt"), name).unwrap();
        }
        let root = base.join("repo").to_string_lossy().into_owned();
        let fs = WorkspaceFs::at(&root, &[]);
        assert_eq!(fs.resolve("a.txt").unwrap(), format!("{root}/a.txt"));
        assert!(!fs.moved());
        std::fs::rename(base.join("repo"), base.join("away")).unwrap();
        std::os::unix::fs::symlink(base.join("other"), base.join("repo")).unwrap();
        for path in ["a.txt", ".", "new.txt"] {
            assert!(fs.resolve(path).is_err(), "{path}");
        }
        assert!(fs.moved());
        // A root that was not judged follows its link, as before.
        assert!(WorkspaceFs::with_root(&root, &[]).resolve("a.txt").is_ok());
    }

    #[test]
    fn an_environment_compares_folders_with_their_links_followed() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let at = |name: &str| base.join(name).to_string_lossy().into_owned();
        for name in ["root/repo", "other"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(at("other"), at("root/link")).unwrap();
        std::os::unix::fs::symlink(at("root"), at("alias")).unwrap();
        let files = |roots: &[String], project: &str, account| {
            WorkspaceFs::in_environment(roots, Some(&at(project)), account)
        };
        assert!(files(&[at("root")], "root/link", false).is_err());
        assert!(files(&[at("root")], "other", false).is_err());
        assert_eq!(
            files(&[at("root")], "root/link", true).unwrap().root,
            at("other")
        );
        // A root that is a link itself, by either spelling of the project.
        for project in ["alias/repo", "root/repo"] {
            let fs = files(&[at("alias")], project, false).unwrap();
            assert_eq!(fs.root, at("root/repo"));
            assert!(fs.resolve(&at("alias/new.txt")).is_ok());
            assert!(fs.resolve(&at("root/link/x")).is_err());
        }
    }

    #[test]
    fn a_project_is_where_relative_paths_start() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let project = base.join("repo");
        std::fs::create_dir_all(&project).unwrap();
        let config = WorkspaceConfig {
            root_path: base.join("root").to_string_lossy().into_owned(),
            additional_paths: vec![base.join("extra").to_string_lossy().into_owned()],
            session_folders: true,
        };
        let mut ctx = ToolContext {
            user_id: "11111111-1111-4111-8111-111111111111".into(),
            ..ToolContext::default()
        };
        let plain = WorkspaceFs::for_agent(&config, &ctx).unwrap();
        let in_root = format!("{}/a.txt", plain.root);
        assert_eq!(plain.resolve("a.txt").unwrap(), in_root);
        assert_eq!(
            plain.kept("a.txt").unwrap(),
            ("a.txt".into(), in_root.clone())
        );

        ctx.project_path = Some(project.to_string_lossy().into_owned());
        let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
        let in_project = format!("{}/a.txt", project.display());
        assert_eq!(fs.resolve("a.txt").unwrap(), in_project);
        assert!(fs.resolve("../outside.txt").is_err());
        // What the app keeps stays out of the project, at a path that resolves.
        let (shown, kept) = fs.kept("a.txt").unwrap();
        assert_eq!(kept, in_root);
        assert_eq!(fs.resolve(&shown).unwrap(), in_root);
        let extra = format!("{}/extra/a.txt", base.display());
        assert_eq!(fs.resolve(&extra).unwrap(), extra);
        assert!(fs.owns(&in_root) && fs.owns(&in_project) && !fs.owns(&extra));
    }

    #[test]
    fn a_listed_file_allows_itself_only() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let at = |name: &str| base.join(name).to_string_lossy().into_owned();
        std::fs::create_dir_all(base.join("root")).unwrap();
        std::fs::create_dir_all(base.join("folder")).unwrap();
        std::fs::write(base.join("listed"), "x").unwrap();
        std::fs::write(base.join("beside"), "x").unwrap();
        std::fs::write(base.join("folder/inner"), "x").unwrap();
        let fs = WorkspaceFs::with_root(&at("root"), &[]).with_files(vec![
            at("listed"),
            at("folder"),
            "/".into(),
        ]);
        assert_eq!(fs.resolve(&at("listed")).unwrap(), at("listed"));
        for refused in ["beside", "listed/x", "folder", "folder/inner"] {
            assert!(fs.resolve(&at(refused)).is_err(), "{refused}");
        }
        std::fs::remove_file(base.join("listed")).unwrap();
        std::os::unix::fs::symlink(base.join("beside"), base.join("listed")).unwrap();
        assert!(fs.resolve(&at("listed")).is_err());
    }

    /// On POSIX a backslash is a name character. Node split on it and let a
    /// link named `a\b` escape (upstream patch workspace-fs-posix-backslash).
    #[test]
    fn backslash_link_name_is_literal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a\\b")).unwrap();
        std::os::unix::fs::symlink("a\\b/new-file", root.join("entry")).unwrap();
        let fs = WorkspaceFs::with_root(&root.to_string_lossy(), &[]);
        assert!(fs.resolve("entry").is_err());
    }
}
