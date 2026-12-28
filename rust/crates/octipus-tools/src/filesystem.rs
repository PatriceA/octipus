//! The `filesystem` tool group (src/tools/filesystem/index.ts): eleven
//! handlers over the agent's workspace, with Node's session-directory
//! anchoring, project escape, sandbox gate and error texts.
//!
//! In an SSH execution environment every handler runs on the remote
//! account ([`crate::remote_fs`]).
//!
//! Not here yet: space
//! leases and the agent-configuration write refusal of a space, and the RAG
//! auto-index of written prose files (arrives with the indexer).

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::diff::compute_line_diff;
use crate::format::WORK_STREAM_META_KEY;
use crate::js_regex::{JsRegex, safe_regexp};
use crate::paths::{basename, dirname, is_inside, relative, resolve};
use crate::permissions::{Level, Permission};
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

/// `DIFF_SOURCE_MAX_BYTES`.
const DIFF_SOURCE_MAX_BYTES: u64 = 256 * 1024;

/// `PROJECT_MARKERS`.
const PROJECT_MARKERS: [&str; 11] = [
    ".git",
    "package.json",
    "pubspec.yaml",
    "Cargo.toml",
    "pyproject.toml",
    "go.mod",
    "composer.json",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
];

/// `withFileMutationQueue`.
// ponytail: one process-wide lock for every file mutation; per-path locks if
// concurrent writers ever queue behind each other noticeably.
static MUTATIONS: Mutex<()> = Mutex::new(());

const ID: &str = "filesystem";

/// The manifest's `permissions` (src/tools/filesystem/index.ts).
const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read file contents from the workspace directory (text, code, config files)",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Write, create, copy, or move files within the workspace directory",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "delete",
        description: "Permanently delete files or directories from the workspace filesystem",
        default_level: Level::Ask,
        dangerous: true,
    },
    Permission {
        action: "list",
        description: "List and search file/directory names within the workspace",
        default_level: Level::Allow,
        dangerous: false,
    },
];

pub struct Filesystem {
    config: WorkspaceConfig,
    handlers: Vec<Handler>,
}

impl Filesystem {
    #[must_use]
    pub fn new(config: WorkspaceConfig) -> Self {
        Self {
            config,
            handlers: handlers(),
        }
    }
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let s = |n, d, r| (n, "string", d, r, None);
    let p =
        |name, description, params: &[(&str, &str, &str, bool, Option<Value>)], action| Handler {
            name,
            description,
            parameters: parameter_schema(params),
            permission_action: action,
        };
    vec![
        p(
            "read_file",
            "Read the contents of a file",
            &[
                s("path", "Relative or absolute path to the file", true),
                (
                    "encoding",
                    "string",
                    "File encoding",
                    false,
                    Some(json!("utf-8")),
                ),
            ],
            "read",
        ),
        p(
            "write_file",
            "Write content to a file, creating it if it does not exist. Relative paths are resolved to the session output directory (if enabled) or workspace root.",
            &[
                s("path", "Relative or absolute path to the file", true),
                s("content", "Content to write", true),
                (
                    "createDirs",
                    "boolean",
                    "Create parent directories if needed",
                    false,
                    Some(json!(true)),
                ),
            ],
            "write",
        ),
        p(
            "edit_file",
            "Replace one exact text span in an existing file. Prefer this over write_file for changes to a file you have read: send only the old text and its replacement. old_string must match exactly once (include enough surrounding lines to make it unique) unless replace_all is true.",
            &[
                s(
                    "path",
                    "Relative or absolute path to an existing file",
                    true,
                ),
                s(
                    "old_string",
                    "Exact text to replace (whitespace and indentation included)",
                    true,
                ),
                s("new_string", "Replacement text", true),
                (
                    "replace_all",
                    "boolean",
                    "Replace every occurrence instead of requiring a unique match",
                    false,
                    Some(json!(false)),
                ),
            ],
            "write",
        ),
        p(
            "append_file",
            "Append content to a file",
            &[
                s("path", "Path to the file", true),
                s("content", "Content to append", true),
            ],
            "write",
        ),
        p(
            "list_directory",
            "List contents of a directory",
            &[
                ("path", "string", "Directory path", false, Some(json!("."))),
                (
                    "recursive",
                    "boolean",
                    "List recursively",
                    false,
                    Some(json!(false)),
                ),
                (
                    "includeHidden",
                    "boolean",
                    "Include hidden files",
                    false,
                    Some(json!(false)),
                ),
            ],
            "list",
        ),
        p(
            "file_info",
            "Get information about a file or directory",
            &[s("path", "Path to the file or directory", true)],
            "read",
        ),
        p(
            "create_directory",
            "Create a directory",
            &[
                s("path", "Directory path", true),
                (
                    "recursive",
                    "boolean",
                    "Create parent directories",
                    false,
                    Some(json!(true)),
                ),
            ],
            "write",
        ),
        p(
            "delete_file",
            "Delete a file or directory",
            &[
                s("path", "Path to delete", true),
                (
                    "recursive",
                    "boolean",
                    "Delete directories recursively",
                    false,
                    Some(json!(false)),
                ),
            ],
            "delete",
        ),
        p(
            "copy_file",
            "Copy a file",
            &[
                s("source", "Source path", true),
                s("destination", "Destination path", true),
            ],
            "write",
        ),
        p(
            "move_file",
            "Move or rename a file",
            &[
                s("source", "Source path", true),
                s("destination", "Destination path", true),
            ],
            "write",
        ),
        p(
            "search_files",
            "Search for files by name pattern",
            &[
                s("pattern", "Glob pattern or regex", true),
                (
                    "path",
                    "string",
                    "Directory to search in",
                    false,
                    Some(json!(".")),
                ),
                (
                    "maxResults",
                    "number",
                    "Maximum results",
                    false,
                    Some(json!(100)),
                ),
            ],
            "list",
        ),
    ]
}

impl ToolGroup for Filesystem {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        // `executionEnvironmentFor(context)?.backend === 'ssh'`: every
        // handler runs on the remote account instead.
        if ctx
            .environment
            .as_ref()
            .is_some_and(|e| e.backend == crate::environment::Backend::Ssh)
        {
            return crate::remote_fs::remote_filesystem_operation(name, args, ctx);
        }
        let call = Call {
            args,
            ctx,
            config: &self.config,
        };
        match name {
            "read_file" => call.read_file(),
            "write_file" => call.write_file(),
            "edit_file" => call.edit_file(),
            "append_file" => call.append_file(),
            "list_directory" => call.list_directory(),
            "file_info" => call.file_info(),
            "create_directory" => call.create_directory(),
            "delete_file" => call.delete_file(),
            "copy_file" => call.copy_or_move(false),
            "move_file" => call.copy_or_move(true),
            "search_files" => call.search_files(),
            _ => Err(ToolError::Failed(format!(
                "unknown filesystem handler {name}"
            ))),
        }
    }
}

fn not_executed(msg: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(msg.into())
}

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JavaScript `String.prototype.trim` (Rust's `trim` plus U+FEFF).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// A Node fs error: `ENOENT: no such file or directory, open '<path>'`.
pub(crate) fn fs_error(
    err: &io::Error,
    syscall: &str,
    path: &str,
    dest: Option<&str>,
) -> ToolError {
    let (code, text) = match err.raw_os_error() {
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ENOTEMPTY) => ("ENOTEMPTY", "directory not empty"),
        Some(libc::EXDEV) => ("EXDEV", "cross-device link not permitted"),
        Some(libc::EINVAL) => ("EINVAL", "invalid argument"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::ENAMETOOLONG) => ("ENAMETOOLONG", "name too long"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        Some(libc::EROFS) => ("EROFS", "read-only file system"),
        Some(libc::EBUSY) => ("EBUSY", "resource busy or locked"),
        Some(libc::EIO) => ("EIO", "i/o error"),
        Some(libc::EMFILE) => ("EMFILE", "too many open files"),
        Some(libc::EFBIG) => ("EFBIG", "file too large"),
        Some(libc::ETXTBSY) => ("ETXTBSY", "text file is busy"),
        _ => return ToolError::Failed(err.to_string()),
    };
    let dest = dest.map(|d| format!(" -> '{d}'")).unwrap_or_default();
    ToolError::Failed(format!("{code}: {text}, {syscall} '{path}'{dest}"))
}

fn eisdir() -> io::Error {
    io::Error::from_raw_os_error(libc::EISDIR)
}

/// Node's `ERR_INVALID_ARG_TYPE` rendering of the received value.
fn received(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => {
            let shown = if s.chars().count() > 28 {
                format!("{}...", s.chars().take(25).collect::<String>())
            } else {
                s.clone()
            };
            format!("type string ('{shown}')")
        }
        Some(Value::Number(n)) => format!(
            "type number ({})",
            octipus_models::js::stringify(&Value::Number(n.clone()))
        ),
        Some(Value::Array(_)) => "an instance of Array".into(),
        Some(Value::Object(_)) => "an instance of Object".into(),
        Some(Value::Bool(b)) => format!("type boolean ({b})"),
    }
}

/// `readFile(path, { encoding })` decoding.
pub(crate) fn decode(bytes: &[u8], encoding: &str) -> Option<String> {
    Some(match encoding.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => String::from_utf8_lossy(bytes).into_owned(),
        "latin1" | "binary" => bytes.iter().map(|b| char::from(*b)).collect(),
        "ascii" => bytes.iter().map(|b| char::from(b & 0x7f)).collect(),
        "base64" => base64::engine::general_purpose::STANDARD.encode(bytes),
        "base64url" => base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes),
        "hex" => bytes.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        }),
        "ucs2" | "ucs-2" | "utf16le" | "utf-16le" => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => return None,
    })
}

/// `readFile(path, 'utf-8')` with Node's error texts (`open`, then `read`).
fn read_bytes(path: &str) -> Result<Vec<u8>, ToolError> {
    let mut f = fs::File::open(path).map_err(|e| fs_error(&e, "open", path, None))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)
        .map_err(|e| fs_error(&e, "read", path, None))?;
    Ok(buf)
}

fn read_utf8(path: &str) -> Result<String, ToolError> {
    read_bytes(path).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `writeFile(path, content, 'utf-8')`.
fn write_utf8(path: &str, content: &str) -> Result<(), ToolError> {
    let at = Path::new(path);
    let (file, new) = crate::save::open(at).map_err(|e| fs_error(&e, "open", path, None))?;
    crate::save::fill(file, new, at, content.as_bytes())
        .map_err(|e| fs_error(&e, "write", path, None))
}

fn diff_meta(before: &str, after: &str) -> Value {
    let d = compute_line_diff(before, after);
    json!({ "diff": { "patch": d.patch, "added": d.added, "removed": d.removed } })
}

/// `findProjectRoot`: the nearest directory at or above `abs_path`, below
/// the workspace root, that carries a project marker.
// ponytail: no per-process cache (Node keeps one for 60 s); add it if the
// marker walk ever shows up in profiles.
fn find_project_root(abs_path: &str, workspace_root: &str) -> Option<String> {
    let mut dir = abs_path.to_owned();
    if fs::metadata(&dir).is_ok_and(|m| m.is_file()) {
        dirname(&dir).to_owned().clone_into(&mut dir);
    }
    if !is_inside(workspace_root, &dir) {
        return None;
    }
    while dir.len() > workspace_root.len() && dir != workspace_root {
        if PROJECT_MARKERS.iter().any(|m| exists(&resolve(&[&dir, m]))) {
            return Some(dir);
        }
        dirname(&dir).to_owned().clone_into(&mut dir);
    }
    None
}

/// `sessionDirPath`: where a run without a project keeps its new files.
fn session_dir(config: &WorkspaceConfig, ctx: &ToolContext, root: &str) -> Option<String> {
    if !config.session_folders || ctx.session_id.is_empty() {
        return None;
    }
    let date = chrono::Utc::now().format("%Y-%m-%d");
    let topic = ctx
        .topic
        .as_deref()
        .filter(|t| !t.is_empty())
        .or(Some(ctx.role.as_str()).filter(|r| !r.is_empty()))
        .unwrap_or("general");
    let short: String = ctx.session_id.chars().take(8).collect();
    Some(resolve(&[
        root,
        "sessions",
        &format!("{date}-{}-{short}", topic_slug(topic)),
    ]))
}

/// The folder a shell command starts in when the file tools of the same run
/// use the session folder: that folder, or `requested` (relative) inside it.
/// `None` until it exists, and for a run with a project, a pipeline stage
/// (its approved profile names the folders) or an SSH environment.
pub(crate) fn session_cwd(
    requested: Option<&str>,
    ctx: &ToolContext,
    config: &WorkspaceConfig,
) -> Option<String> {
    let ssh = |e: &crate::environment::ExecutionEnvironment| {
        e.backend == crate::environment::Backend::Ssh
    };
    if ctx.project_path.as_deref().is_some_and(|p| !p.is_empty())
        || ctx.pipeline_id.is_some()
        || ctx.environment.as_ref().is_some_and(ssh)
    {
        return None;
    }
    let fs = WorkspaceFs::for_agent(config, ctx).ok()?;
    let dir = session_dir(config, ctx, &fs.root)?;
    let target = match requested.filter(|r| !r.is_empty()) {
        None => dir.clone(),
        Some(r) if r.starts_with('/') => return None,
        Some(r) => Call::session_resolve(r, &fs.root, &dir, true),
    };
    (is_inside(&dir, &target) && Path::new(&target).is_dir() && fs.resolve(&target).is_ok())
        .then_some(target)
}

/// JavaScript's `.replace(/[^a-zA-Z0-9_-]/g, '-').slice(0, 40)` over UTF-16 units.
fn topic_slug(topic: &str) -> String {
    topic
        .encode_utf16()
        .take(40)
        .map(|u| match u8::try_from(u) {
            Ok(b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => char::from(b),
            _ => '-',
        })
        .collect()
}

struct Target {
    path: String,
}

/// `resolveForRead(rawPath, context)`: the path as the read tools resolve it
/// and the root of the sandbox it passed, for tools that read a directory.
///
/// # Errors
/// The sandbox's refusal in the tool's words.
pub fn resolve_for_read(
    config: &WorkspaceConfig,
    ctx: &ToolContext,
    raw: &str,
) -> Result<(String, String), ToolError> {
    let call = Call {
        args: &Map::new(),
        ctx,
        config,
    };
    let fs = call.workspace()?;
    let path = call.resolve_session_aware(raw, &fs)?;
    Ok((path, fs.root))
}

struct Call<'a> {
    args: &'a Map<String, Value>,
    ctx: &'a ToolContext,
    config: &'a WorkspaceConfig,
}

impl Call<'_> {
    fn str_arg(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }

    /// `requireString`.
    fn require_string(&self, key: &str) -> Result<&str, ToolError> {
        match self.str_arg(key) {
            Some(s) if !s.is_empty() => Ok(s),
            _ => Err(not_executed(format!(
                "Missing required parameter \"{key}\". The tool call arguments may have been truncated or malformed."
            ))),
        }
    }

    /// A path argument Node reads as `args.x as string`: a non-string here
    /// throws Node's `path` type error.
    fn path_arg(&self, key: &str) -> Result<&str, ToolError> {
        match self.args.get(key) {
            Some(Value::String(s)) => Ok(s),
            other => Err(ToolError::Failed(format!(
                "The \"path\" argument must be of type string. Received {}",
                received(other)
            ))),
        }
    }

    /// `workspaceFor`: the sandbox, its root created.
    fn workspace(&self) -> Result<WorkspaceFs, ToolError> {
        let fs = WorkspaceFs::for_agent(self.config, self.ctx).map_err(ToolError::Failed)?;
        fs.ensure_root()
            .map_err(|e| fs_error(&e, "mkdir", &fs.root, None))?;
        Ok(fs)
    }

    fn project_path(&self) -> Option<&str> {
        self.ctx.project_path.as_deref().filter(|p| !p.is_empty())
    }

    fn session_dir(&self, root: &str) -> Option<String> {
        session_dir(self.config, self.ctx, root)
    }

    /// `resolveSafe`.
    fn resolve_safe(fs: &WorkspaceFs, path: &str) -> Result<String, ToolError> {
        fs.resolve(path).map_err(|_| {
            not_executed(format!(
                "Path '{path}' is outside allowed workspace directories"
            ))
        })
    }

    /// `isFirstSegmentProject`.
    fn is_first_segment_project(raw: &str, root: &str) -> bool {
        let first = raw.split(['/', '\\']).next().unwrap_or("");
        if first.is_empty() {
            return false;
        }
        let candidate = resolve(&[root, first]);
        is_inside(root, &candidate)
            && exists(&candidate)
            && find_project_root(&candidate, root).is_some()
    }

    /// `sessionResolve`: the shared session-directory anchoring decision.
    fn session_resolve(raw: &str, root: &str, session_dir: &str, prefer_existing: bool) -> String {
        if !raw.starts_with('/') {
            if Self::is_first_segment_project(raw, root) {
                return resolve(&[root, raw]);
            }
            let in_session = resolve(&[session_dir, raw]);
            if !prefer_existing || exists(&in_session) {
                return in_session;
            }
            let at_root = resolve(&[root, raw]);
            return if exists(&at_root) {
                at_root
            } else {
                in_session
            };
        }
        let resolved = resolve(&[raw]);
        let inside = is_inside(root, &resolved);
        let excluded = resolved.contains("/sessions/")
            || resolved.contains("/extensions/")
            || resolved.contains("/.octipus/");
        let project = if inside && !excluded {
            find_project_root(&resolved, root)
        } else {
            None
        };
        if inside && !excluded && project.is_none() {
            let redirected = resolve(&[session_dir, &relative(root, &resolved)]);
            if !prefer_existing || exists(&redirected) {
                return redirected;
            }
            return if exists(&resolved) {
                resolved
            } else {
                redirected
            };
        }
        resolved
    }

    /// `sessionAwareCandidate`: the lexical path before the sandbox gate.
    fn session_aware_candidate(
        &self,
        raw: &str,
        fs: &WorkspaceFs,
        prefer_existing: bool,
    ) -> String {
        if raw.starts_with('/') {
            let session = if self.project_path().is_some() {
                None
            } else {
                self.session_dir(&fs.root)
            };
            return match session {
                Some(dir) => Self::session_resolve(raw, &fs.root, &dir, prefer_existing),
                None => resolve(&[raw]),
            };
        }
        if let Some(project) = self.project_path() {
            return resolve(&[project, raw]);
        }
        match self.session_dir(&fs.root) {
            Some(dir) => Self::session_resolve(raw, &fs.root, &dir, prefer_existing),
            None => resolve(&[&fs.root, raw]),
        }
    }

    /// `resolveSessionAware`.
    fn resolve_session_aware(&self, raw: &str, fs: &WorkspaceFs) -> Result<String, ToolError> {
        Self::resolve_safe(fs, &self.session_aware_candidate(raw, fs, true))
    }

    /// `writeTarget` (the lease spellings matter only in a space).
    fn write_target(
        &self,
        raw: &str,
        fs: &WorkspaceFs,
        prefer_existing: bool,
    ) -> Result<Target, ToolError> {
        let lexical = self.session_aware_candidate(raw, fs, prefer_existing);
        Ok(Target {
            path: Self::resolve_safe(fs, &lexical)?,
        })
    }

    fn read_file(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let path = self.resolve_session_aware(self.require_string("path")?, &fs)?;
        let encoding = match self.args.get("encoding") {
            v if !truthy(v) => "utf-8".to_owned(),
            Some(Value::String(s)) => s.clone(),
            other => {
                return Err(ToolError::Failed(format!(
                    "The argument 'encoding' is invalid encoding. Received {}",
                    other.map(octipus_models::js::stringify).unwrap_or_default()
                )));
            }
        };
        if decode(&[], &encoding).is_none() {
            return Err(ToolError::Failed(format!(
                "The argument 'encoding' is invalid encoding. Received '{encoding}'"
            )));
        }
        let content = decode(&read_bytes(&path)?, &encoding).unwrap_or_default();
        Ok(json!({ "content": content, "path": path, "size": js_len(&content) }))
    }

    fn write_file(&self) -> Result<Value, ToolError> {
        let raw = self.require_string("path")?;
        self.require_string("content")?;
        let fs = self.workspace()?;
        let root = fs.root.clone();
        let session = if self.project_path().is_some() {
            None
        } else {
            self.session_dir(&root)
        };
        let mut redirected = false;
        let lexical = if let Some(dir) = session {
            let p = Self::session_resolve(raw, &root, &dir, false);
            let no_redirect = if raw.starts_with('/') {
                resolve(&[raw])
            } else {
                resolve(&[&root, raw])
            };
            redirected = p != no_redirect;
            p
        } else if let (Some(project), false) = (self.project_path(), raw.starts_with('/')) {
            resolve(&[project, raw])
        } else {
            resolve(&[&root, raw])
        };
        let path = Self::resolve_safe(&fs, &lexical)?;
        let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let before: Option<String> = if exists(&path) {
            fs::metadata(&path)
                .ok()
                .filter(|m| m.len() <= DIFF_SOURCE_MAX_BYTES)
                .and_then(|_| read_utf8(&path).ok())
        } else {
            Some(String::new())
        };
        if self.args.get("createDirs") != Some(&Value::Bool(false)) {
            let dir = dirname(&path);
            if !exists(dir) {
                fs::create_dir_all(dir).map_err(|e| fs_error(&e, "mkdir", dir, None))?;
            }
        }
        let content = self.str_arg("content").unwrap_or_default();
        write_utf8(&path, content)?;
        let mut result = Map::new();
        result.insert("success".into(), json!(true));
        result.insert("path".into(), json!(path));
        result.insert("bytesWritten".into(), json!(js_len(content)));
        if redirected {
            result.insert("requestedPath".into(), json!(raw));
            result.insert("redirected".into(), json!(true));
            result.insert("reason".into(), json!("No project context for this session, so the write went to the session output directory instead of the workspace root. To write into a real project, use a path starting with the project directory, or run with a project selected."));
        }
        if let Some(before) = before.filter(|_| js_len(content) as u64 <= DIFF_SOURCE_MAX_BYTES) {
            result.insert(WORK_STREAM_META_KEY.into(), diff_meta(&before, content));
        }
        Ok(Value::Object(result))
    }

    fn edit_file(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let raw = self.require_string("path")?;
        let path = self.write_target(raw, &fs, true)?.path;
        let old = self.require_string("old_string")?;
        let new = self.str_arg("new_string").unwrap_or_default();
        if old == new {
            return Err(not_executed(
                "old_string and new_string are identical — nothing to change.",
            ));
        }
        let replace_all = self.args.get("replace_all") == Some(&Value::Bool(true));
        let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let before = read_utf8(&path)?;
        let count = before.matches(old).count();
        if count == 0 {
            let wanted: Vec<&str> = old
                .split('\n')
                .map(js_trim)
                .filter(|l| !l.is_empty())
                .collect();
            let have: Vec<&str> = before.split('\n').collect();
            let hit = wanted
                .first()
                .and_then(|w| have.iter().position(|l| js_trim(l) == *w));
            let near = hit.map_or_else(String::new, |hit| {
                let end = (hit + wanted.len() + 1).min(have.len());
                let lines: Vec<String> = have[hit..end]
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format!("{}: {l}", hit + i + 1))
                    .collect();
                format!(
                    "\nNearest match, lines {}-{end} as they are now:\n{}",
                    hit + 1,
                    lines.join("\n")
                )
            });
            return Err(not_executed(format!(
                "old_string was not found in {path} (nothing was changed). Copy the text exactly as it is now, whitespace included.{near}"
            )));
        }
        if count > 1 && !replace_all {
            return Err(not_executed(format!(
                "old_string matches {count} places in {path} (nothing was changed). Include more surrounding lines so it is unique, or set replace_all: true."
            )));
        }
        let content = if replace_all {
            before.replace(old, new)
        } else {
            before.replacen(old, new, 1)
        };
        write_utf8(&path, &content)?;
        let at = before.find(old).unwrap_or(0);
        let lines: Vec<&str> = content.split('\n').collect();
        let line = content[..at].split('\n').count() - 1;
        let from = line.saturating_sub(2);
        let to = lines.len().min(line + new.split('\n').count() + 2);
        let snippet: Vec<String> = lines[from..to]
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{}: {l}", from + i + 1))
            .collect();
        let mut result = Map::new();
        result.insert("success".into(), json!(true));
        result.insert("path".into(), json!(path));
        result.insert(
            "replacements".into(),
            json!(if replace_all { count } else { 1 }),
        );
        result.insert("snippet".into(), json!(snippet.join("\n")));
        if js_len(&content) as u64 <= DIFF_SOURCE_MAX_BYTES {
            result.insert(WORK_STREAM_META_KEY.into(), diff_meta(&before, &content));
        }
        Ok(Value::Object(result))
    }

    fn append_file(&self) -> Result<Value, ToolError> {
        self.require_string("content")?;
        let fs = self.workspace()?;
        let path = self
            .write_target(self.require_string("path")?, &fs, true)?
            .path;
        let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let existing = if exists(&path) {
            read_utf8(&path)?
        } else {
            String::new()
        };
        let content = self.str_arg("content").unwrap_or_default();
        let next = format!("{existing}{content}");
        write_utf8(&path, &next)?;
        let mut result = Map::new();
        result.insert("success".into(), json!(true));
        result.insert("path".into(), json!(path));
        if (js_len(&existing) + js_len(content)) as u64 <= DIFF_SOURCE_MAX_BYTES {
            result.insert(WORK_STREAM_META_KEY.into(), diff_meta(&existing, &next));
        }
        Ok(Value::Object(result))
    }

    /// `(args.path as string) || '.'`.
    fn dir_arg(&self) -> Result<&str, ToolError> {
        if truthy(self.args.get("path")) {
            self.path_arg("path")
        } else {
            Ok(".")
        }
    }

    fn list_directory(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let dir = self.resolve_session_aware(self.dir_arg()?, &fs)?;
        let mut entries = Vec::new();
        list_dir(
            &dir,
            truthy(self.args.get("recursive")),
            truthy(self.args.get("includeHidden")),
            &fs.root,
            &mut entries,
        )?;
        Ok(json!({ "path": dir, "entries": entries }))
    }

    fn file_info(&self) -> Result<Value, ToolError> {
        use std::os::unix::fs::MetadataExt;
        let fs = self.workspace()?;
        let path = self.resolve_session_aware(self.path_arg("path")?, &fs)?;
        let m = fs::metadata(&path).map_err(|e| fs_error(&e, "stat", &path, None))?;
        let (born_secs, born_nanos) = m
            .created()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((m.ctime(), m.ctime_nsec()), |d| {
                (
                    i64::try_from(d.as_secs()).unwrap_or(0),
                    i64::from(d.subsec_nanos()),
                )
            });
        let mode = format!("{:o}", m.mode());
        Ok(json!({
            "path": path,
            "name": basename(&path),
            "isFile": m.is_file(),
            "isDirectory": m.is_dir(),
            "size": m.len(),
            "created": iso_time(born_secs, born_nanos),
            "modified": iso_time(m.mtime(), m.mtime_nsec()),
            "permissions": &mode[mode.len().saturating_sub(3)..],
        }))
    }

    fn create_directory(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let path = self.write_target(self.path_arg("path")?, &fs, false)?.path;
        let made = if self.args.get("recursive") == Some(&Value::Bool(false)) {
            fs::create_dir(&path)
        } else {
            fs::create_dir_all(&path)
        };
        made.map_err(|e| fs_error(&e, "mkdir", &path, None))?;
        Ok(json!({ "success": true, "path": path }))
    }

    fn delete_file(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let path = self.write_target(self.path_arg("path")?, &fs, true)?.path;
        let recursive = match self.args.get("recursive") {
            Some(Value::Bool(b)) => *b,
            other => {
                return Err(ToolError::Failed(format!(
                    "The \"options.recursive\" property must be of type boolean. Received {}",
                    received(other)
                )));
            }
        };
        let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let meta = fs::symlink_metadata(&path).map_err(|e| fs_error(&e, "lstat", &path, None))?;
        if meta.is_dir() {
            if !recursive {
                return Err(ToolError::Failed(format!(
                    "Path is a directory: rm returned EISDIR (is a directory) {path}"
                )));
            }
            fs::remove_dir_all(&path).map_err(|e| fs_error(&e, "rm", &path, None))?;
        } else {
            fs::remove_file(&path).map_err(|e| fs_error(&e, "unlink", &path, None))?;
        }
        Ok(json!({ "success": true, "path": path }))
    }

    fn copy_or_move(&self, moving: bool) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let source = self.path_arg("source")?;
        let src = if moving {
            self.write_target(source, &fs, true)?.path
        } else {
            self.resolve_session_aware(source, &fs)?
        };
        let dest = self
            .write_target(self.path_arg("destination")?, &fs, false)?
            .path;
        let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
        if moving {
            fs::rename(&src, &dest).map_err(|e| fs_error(&e, "rename", &src, Some(&dest)))?;
        } else {
            let err = |e: io::Error| fs_error(&e, "copyfile", &src, Some(&dest));
            // `fs::copy` opens a directory source and fails without an errno;
            // Node's copyfile says EISDIR for either side.
            let src_meta = fs::metadata(&src);
            if src_meta.as_ref().is_ok_and(fs::Metadata::is_dir)
                || (src_meta.is_ok() && fs::metadata(&dest).is_ok_and(|m| m.is_dir()))
            {
                return Err(err(eisdir()));
            }
            // libuv's copyfile is a no-op when both name the same inode (same
            // path, hard link, symlink to it); `fs::copy` would truncate the
            // destination first and so empty the source.
            let same = |a: &fs::Metadata, b: &fs::Metadata| {
                use std::os::unix::fs::MetadataExt;
                a.dev() == b.dev() && a.ino() == b.ino()
            };
            if let (Ok(s), Ok(d)) = (&src_meta, fs::metadata(&dest))
                && same(s, &d)
            {
                return Ok(json!({ "success": true, "source": src, "destination": dest }));
            }
            fs::copy(&src, &dest).map_err(err)?;
        }
        Ok(json!({ "success": true, "source": src, "destination": dest }))
    }

    fn search_files(&self) -> Result<Value, ToolError> {
        let fs = self.workspace()?;
        let dir = self.resolve_session_aware(self.dir_arg()?, &fs)?;
        let pattern_arg = self.args.get("pattern").cloned().unwrap_or(Value::Null);
        let raw = pattern_arg.as_str().unwrap_or_default();
        let Some(pattern) = safe_regexp(&glob_or_regex(raw)) else {
            return Ok(
                json!({ "pattern": pattern_arg, "results": [], "error": "Invalid or too complex regex pattern" }),
            );
        };
        // `results.length >= (args.maxResults as number || 100)`.
        let limit = match self.args.get("maxResults") {
            v if !truthy(v) => 100.0,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(100.0),
            Some(Value::String(s)) => js_trim(s).parse::<f64>().unwrap_or(f64::NAN),
            _ => f64::NAN,
        };
        let mut results = Vec::new();
        search(&dir, &pattern, limit, &fs.root, &mut results)?;
        Ok(json!({ "pattern": pattern_arg, "results": results }))
    }
}

/// `Date.toISOString()` of a file time.
pub(crate) fn iso_time(secs: i64, nanos: i64) -> String {
    chrono::DateTime::from_timestamp(secs, u32::try_from(nanos).unwrap_or(0))
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// The search pattern as Node builds it: a bare `*`/`?` pattern without
/// regex syntax is a glob over the entry name, anything else a regex.
pub(crate) fn glob_or_regex(raw: &str) -> String {
    let has_wild = raw.contains(['*', '?']);
    let regexy = raw.contains(['(', ')', '[', ']', '^', '$', '|', '+', '\\'])
        || raw.contains(".*")
        || raw.contains(".?");
    if !has_wild || regexy {
        return raw.to_owned();
    }
    let name = raw.rfind('/').map_or(raw, |i| &raw[i + 1..]);
    let mut out = String::from("^");
    for c in name.chars() {
        match c {
            '.' | '{' | '}' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            c => out.push(c),
        }
    }
    out.push('$');
    out
}

/// `readdir`: libuv's `scandir` hands the entries back sorted by `strcmp`.
fn read_dir_sorted(dir: &str) -> Result<Vec<fs::DirEntry>, ToolError> {
    let mut entries = fs::read_dir(dir)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(|e| fs_error(&e, "scandir", dir, None))?;
    entries.sort_by(|a, b| {
        a.file_name()
            .as_encoded_bytes()
            .cmp(b.file_name().as_encoded_bytes())
    });
    Ok(entries)
}

/// `listDir`: entries in directory order, a directory before its children.
fn list_dir(
    dir: &str,
    recursive: bool,
    hidden: bool,
    root: &str,
    out: &mut Vec<Value>,
) -> Result<(), ToolError> {
    for entry in read_dir_sorted(dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') {
            continue;
        }
        let full = resolve(&[dir, &name]);
        let rel = relative(root, &full);
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            out.push(json!({ "name": name, "path": rel, "isDirectory": true }));
            if recursive {
                list_dir(&full, true, hidden, root, out)?;
            }
        } else {
            let size = fs::metadata(&full)
                .map_err(|e| fs_error(&e, "stat", &full, None))?
                .len();
            out.push(json!({ "name": name, "path": rel, "isDirectory": false, "size": size }));
        }
    }
    Ok(())
}

fn search(
    dir: &str,
    pattern: &JsRegex,
    limit: f64,
    root: &str,
    out: &mut Vec<String>,
) -> Result<(), ToolError> {
    #[allow(clippy::cast_precision_loss)] // result counts stay far below 2^52
    let full = |out: &Vec<String>| out.len() as f64 >= limit;
    if full(out) {
        return Ok(());
    }
    for entry in read_dir_sorted(dir)? {
        if full(out) {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = resolve(&[dir, &name]);
        // Deviation: Node hangs on catastrophic backtracking; Rust stops at the
        // engine's step budget and fails the call instead.
        match pattern.test(&name) {
            Some(true) => out.push(relative(root, &path)),
            Some(false) => {}
            None => {
                return Err(ToolError::Failed(
                    "Regex match exceeded its backtracking budget".into(),
                ));
            }
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) && !name.starts_with('.') {
            search(&path, pattern, limit, root, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_safety() {
        assert_eq!(glob_or_regex("*.csv"), "^.*\\.csv$");
        assert_eq!(glob_or_regex("logs/daily?.log"), "^daily.\\.log$");
        assert_eq!(glob_or_regex("a.*b"), "a.*b");
        assert_eq!(glob_or_regex("plain"), "plain");
        assert!(safe_regexp("(").is_none());
        assert!(safe_regexp(".*.*.*").is_none());
        assert!(safe_regexp("(a+)+").is_none());
        assert!(safe_regexp("(a+)(a+)+").is_none());
        assert!(safe_regexp("(a+)b+").is_some());
        assert!(safe_regexp("^re(port)?\\d$").is_some());
        assert_eq!(topic_slug("t x/é"), "t-x--");
        assert_eq!(
            received(Some(&json!("abcdefghijklmnopqrstuvwxyz0123"))),
            "type string ('abcdefghijklmnopqrstuvwxy...')"
        );
    }
}
