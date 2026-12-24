//! Where a tool's external program runs, and with whose identity:
//!
//! - a space's run (src/security/space-tool-env.ts, coworking §9.5): a fresh
//!   tool home per run that holds only what the space's own GitHub token
//!   provides, the host's identity variables removed;
//! - an execution environment (src/security/environment-credentials.ts,
//!   environment-identity.ts, environment-runtime.ts): the owner's vault
//!   bindings in the child's environment and every known credential value
//!   masked in what comes back.
//!
//! The caller resolves both (`ToolContext::space`, `ToolContext::environment`:
//! the space's token and member, `executionEnvironmentFor` and the vault
//! bindings); this module only applies them.
//!
//! A run goes through the shell's `LocalShellOperations` ([`exec`]): on this
//! host, under bubblewrap for a sandbox environment, or through the `ssh`
//! transport for an SSH one (`SshShellOperations`, [`REMOTE_COMMAND_PROGRAM`]
//! under the remote host's `sh`).
//!
//! Not here: the shell egress proxy (item 3e-3d).

use std::fmt;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use octipus_models::js;
use serde_json::Value;

use crate::ToolError;
use crate::credential_redaction::redact_credential_data;
use crate::git::is_sensitive_env_name;
use crate::shell::exec::{self, ExecOptions, ShellExecResult};
use crate::shell::policy::tokenize_safe;
use crate::shell::sandbox::SandboxMode;

/// A credential value; `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The member a space run is for, as git author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitAuthor {
    pub name: String,
    pub email: String,
}

/// `context.space`, with what its runs need resolved by the caller.
#[derive(Debug, Clone, Default)]
pub struct SpaceRun {
    pub workspace_id: String,
    /// `spaceGithubToken(agentPrincipal(context))`: the token an owner
    /// connected to the space, if any.
    pub github_token: Option<Secret>,
    /// `can(spaceRole, 'run_agent_write')`: only then is the tool home
    /// seeded with the token (a commenter's reads pass it to gh directly).
    pub may_write: bool,
    /// The member (`username`, `email` or `<username>@users.octipus.invalid`).
    pub author: Option<GitAuthor>,
    /// `context.space.scope?.folders`: a guest's folders (`None` for every
    /// other role).
    pub guest_folders: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Host,
    Sandbox,
    Ssh,
}

/// One owner-selected vault binding, decrypted by the caller (`None`:
/// unavailable, expired or not permitted).
#[derive(Debug, Clone)]
pub struct EnvironmentCredential {
    pub variable: String,
    pub secret: String,
    pub value: Option<Secret>,
}

/// The remote account of an SSH environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub user: String,
    pub port: u16,
}

/// `executionEnvironmentFor(context)`, as far as a tool's run reads it.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // the profile's own flags
pub struct ExecutionEnvironment {
    pub id: String,
    pub user_id: String,
    pub backend: Backend,
    pub host_identity: bool,
    pub roots: Vec<String>,
    pub path_directories: Vec<String>,
    pub credentials: Vec<EnvironmentCredential>,
    pub network: bool,
    pub host_services: bool,
    /// `installedPrograms: 'all'`: a sandbox mounts every PATH program.
    pub all_installed_programs: bool,
    /// Required for the SSH backend.
    pub ssh: Option<SshTarget>,
}

/// Host variables that carry a git, SSH or GitHub identity (`HOST_IDENTITY_ENV`).
pub const HOST_IDENTITY_ENV: [&str; 29] = [
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "GIT_ASKPASS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_HOST",
    "GH_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
];

pub type Env = Vec<(String, String)>;

/// One run's tool home: `HOME` and the variables laid over the run's
/// environment. A space's home is removed when this is dropped; an
/// environment's is persistent.
#[derive(Debug)]
pub struct ToolHome {
    pub dir: PathBuf,
    pub env: Env,
    /// Leading git options (`gitArgs`): an environment home's own SSH config.
    pub git_args: Vec<String>,
    _temp: Option<tempfile::TempDir>,
}

fn failed(msg: impl Into<String>) -> ToolError {
    ToolError::Failed(msg.into())
}

fn io_failed(e: &std::io::Error) -> ToolError {
    failed(e.to_string())
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn write_private(path: &Path, text: &str) -> Result<(), ToolError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| io_failed(&e))
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `openSpaceToolHome` over the caller-resolved space: the token only when
/// the member may have the agent write, and the member as git author.
///
/// # Errors
/// See [`create_space_tool_home`].
pub fn open_space_tool_home(space: &SpaceRun) -> Result<ToolHome, ToolError> {
    let seed = space
        .github_token
        .as_ref()
        .filter(|_| space.may_write)
        .map(|t| t.0.as_str());
    create_space_tool_home(&space.workspace_id, seed, space.author.as_ref())
}

/// `createSpaceToolHome`: a fresh 0700 directory seeded with the space's
/// token (`gh` login + a github.com credential helper) and the member as
/// git author.
///
/// # Errors
/// A workspace id that is not a UUID, a malformed token, an unusable path or
/// a failed write (the directory is removed again).
pub fn create_space_tool_home(
    workspace_id: &str,
    github_token: Option<&str>,
    author: Option<&GitAuthor>,
) -> Result<ToolHome, ToolError> {
    if !is_uuid(workspace_id) {
        return Err(failed(format!(
            "space tool home: not a space id: {workspace_id}"
        )));
    }
    let temp = tempfile::Builder::new()
        .prefix("octipus-space-home-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|e| io_failed(&e))?;
    let dir = temp.path().to_path_buf();
    let config_home = dir.join(".config");
    let gh_dir = config_home.join("gh");
    let gitconfig = dir.join(".gitconfig");
    let mut helpers: Vec<(String, String)> = vec![("credential.helper".into(), String::new())];
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&gh_dir)
        .map_err(|e| io_failed(&e))?;
    if let Some(token) = github_token.filter(|t| !t.is_empty()) {
        let token = js::trim(token);
        if token.is_empty() || token.chars().any(js::js_space) {
            return Err(failed(
                "space tool home: the space's GitHub token is malformed",
            ));
        }
        let token_file = dir.join(".github-token");
        write_private(&token_file, token)?;
        let quoted = serde_json::to_string(token).unwrap_or_default();
        write_private(
            &gh_dir.join("hosts.yml"),
            &format!("github.com:\n    oauth_token: {quoted}\n    git_protocol: https\n"),
        )?;
        let file = path_str(&token_file);
        if file.contains(['\'', '\n', '\r']) {
            return Err(failed(format!(
                "space tool home: unusable path {}",
                serde_json::to_string(&file).unwrap_or_default()
            )));
        }
        helpers.push((
            "credential.https://github.com.helper".into(),
            format!(
                "!f() {{ test \"$1\" = get || exit 0; echo username=x-access-token; printf 'password=%s\\n' \"$(cat '{file}')\"; }}; f"
            ),
        ));
    }
    let quoted = |v: &str| {
        let mut out = String::from('"');
        for c in v.chars() {
            match c {
                '\\' | '"' => {
                    out.push('\\');
                    out.push(c);
                }
                '\n' | '\r' => out.push(' '),
                _ => out.push(c),
            }
        }
        out.push('"');
        out
    };
    let author = author.map_or_else(String::new, |a| {
        format!(
            "[user]\n\tname = {}\n\temail = {}\n",
            quoted(&a.name),
            quoted(&a.email)
        )
    });
    write_private(&gitconfig, &author)?;

    let mut env: Env = [
        ("HOME", path_str(&dir)),
        ("USERPROFILE", path_str(&dir)),
        ("XDG_CONFIG_HOME", path_str(&config_home)),
        ("GH_CONFIG_DIR", path_str(&gh_dir)),
        ("GIT_CONFIG_GLOBAL", path_str(&gitconfig)),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
        // SSH remotes: no host keys, no agent, no ~/.ssh/config, no prompt.
        ("GIT_SSH_COMMAND", "ssh -F /dev/null -o IdentityAgent=none -o IdentitiesOnly=yes -o IdentityFile=/dev/null -o BatchMode=yes".into()),
        ("GIT_CONFIG_COUNT", helpers.len().to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    for (i, (key, value)) in helpers.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{i}"), value));
    }
    Ok(ToolHome {
        dir,
        env,
        git_args: Vec::new(),
        _temp: Some(temp),
    })
}

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::home_dir().map(|p| path_str(&p)))
        .unwrap_or_default()
}

/// `environmentToolHome`: a stable private home for an isolated identity
/// (`~/.octipus/runtime-homes/<user>/<environment>`); none for SSH or a host
/// environment that keeps the host's identity.
///
/// # Errors
/// The directory cannot be created.
pub fn environment_tool_home(env: &ExecutionEnvironment) -> Result<Option<ToolHome>, ToolError> {
    if env.backend == Backend::Ssh || (env.backend == Backend::Host && env.host_identity) {
        return Ok(None);
    }
    let dir = Path::new(&home_dir())
        .join(".octipus/runtime-homes")
        .join(&env.user_id)
        .join(&env.id);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| io_failed(&e))?;
    let config = dir.join(".config");
    let vars: Env = [
        ("HOME", path_str(&dir)),
        ("USERPROFILE", path_str(&dir)),
        ("XDG_CONFIG_HOME", path_str(&config)),
        ("GH_CONFIG_DIR", path_str(&config.join("gh"))),
        ("GIT_CONFIG_GLOBAL", path_str(&dir.join(".gitconfig"))),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let ssh_config = serde_json::to_string(&path_str(&dir.join(".ssh/config"))).unwrap_or_default();
    Ok(Some(ToolHome {
        git_args: vec![
            "-c".into(),
            format!(
                "core.sshCommand=ssh -F {ssh_config} -o BatchMode=yes -o IdentityAgent=none -o IdentitiesOnly=yes"
            ),
        ],
        dir,
        env: vars,
        _temp: None,
    }))
}

fn is_git_config_pair(k: &str) -> bool {
    ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"].iter().any(|p| {
        k.strip_prefix(p)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// `withToolHome`: `env` without the host's identity variables (and git's
/// `KEY_n`/`VALUE_n` pairs), the home's laid over it.
#[must_use]
pub fn with_tool_home(env: Env, home: &ToolHome) -> Env {
    let mut out: Env = env
        .into_iter()
        .filter(|(k, _)| !HOST_IDENTITY_ENV.contains(&k.as_str()) && !is_git_config_pair(k))
        .collect();
    set_all(&mut out, home.env.iter().cloned());
    out
}

/// Lay `vars` over `env` (`{ ...env, ...vars }`).
pub fn set_all(env: &mut Env, vars: impl IntoIterator<Item = (String, String)>) {
    for (k, v) in vars {
        match env.iter_mut().find(|(n, _)| *n == k) {
            Some(slot) => slot.1 = v,
            None => env.push((k, v)),
        }
    }
}

fn get<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The environment variables of the settings registry's secret settings
/// (`SETTINGS_REGISTRY … isSecret && envVar`), from the contract capture.
fn secret_setting_env_vars() -> &'static [String] {
    static VARS: OnceLock<Vec<String>> = OnceLock::new();
    VARS.get_or_init(|| {
        let registry: Value =
            serde_json::from_str(include_str!("../../../../contract/settings-registry.json"))
                .unwrap_or_default();
        registry["registry"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["isSecret"] == true)
            .filter_map(|d| d["envVar"].as_str().map(str::to_owned))
            .collect()
    })
}

/// `buildHostChildEnv`: the host's environment for an owner-identity run —
/// everything but Octipus's own root secrets, the secret settings (GitHub
/// tokens excepted) and provider/Octipus keys.
#[must_use]
pub fn host_child_env() -> Env {
    const EXACT: [&str; 6] = [
        "MASTER_KEY",
        "JWT_SECRET",
        "SESSION_SECRET",
        "DATABASE_URL",
        "REDIS_URL",
        "POSTGRES_PASSWORD",
    ];
    const PROVIDERS: [&str; 12] = [
        "OPENAI_",
        "ANTHROPIC_",
        "OPENROUTER_",
        "DEEPSEEK_",
        "LITELLM_",
        "GEMINI_",
        "GOOGLE_AI_",
        "MISTRAL_",
        "META_",
        "GROQ_",
        "XAI_",
        "AZURE_OPENAI_",
    ];
    let ends_secret = |rest: &str, words: &[&str]| {
        words
            .iter()
            .any(|w| rest.ends_with(w) && rest.len() >= w.len())
    };
    let blocked = |k: &str| {
        EXACT.contains(&k)
            || (k != "GH_TOKEN"
                && k != "GITHUB_TOKEN"
                && secret_setting_env_vars().iter().any(|v| v == k))
            || PROVIDERS.iter().any(|p| {
                k.strip_prefix(p)
                    .is_some_and(|rest| ends_secret(rest, &["KEY", "TOKEN", "SECRET"]))
            })
            || k == "BOOTSTRAP_API_KEY"
            || k.strip_prefix("OCTIPUS_")
                .is_some_and(|rest| ends_secret(rest, &["TOKEN", "KEY", "SECRET", "PASSWORD"]))
    };
    std::env::vars().filter(|(k, _)| !blocked(k)).collect()
}

/// `(String, String)` pairs of an OS environment (non-UTF-8 entries dropped).
#[must_use]
pub fn os_env(vars: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> Env {
    vars.into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// `runtimePath`: PATH without empty entries, the user's tool directories
/// appended, first occurrence kept.
#[must_use]
pub fn runtime_path(path: &str) -> String {
    runtime_path_in(path, &home_dir())
}

/// [`runtime_path`] for a run whose home is `home` (`os.homedir()` of the
/// server the run belongs to).
#[must_use]
pub fn runtime_path_in(path: &str, home: &str) -> String {
    let extra = [".local/bin", ".npm-global/bin", ".local/go/bin", "go/bin"]
        .map(|d| path_str(&Path::new(home).join(d)));
    let mut out: Vec<String> = Vec::new();
    for p in path
        .split(':')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .chain(extra)
    {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.join(":")
}

/// `quoteRuntimeArg`.
#[must_use]
pub fn quote_runtime_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `MIN_INHERITED_SECRET_LENGTH`.
const MIN_INHERITED_SECRET_LENGTH: usize = 8;

/// What the SSH transport runs on the remote host, with the account's own
/// POSIX `sh` and nothing else. The first line on stdin ([`remote_request`])
/// sets the directory, the environment and the command (as `$1`); so none of
/// them is in the transport's argv. What follows it is the command's stdin:
/// `read` takes a pipe byte by byte, so it leaves that untouched. A connection
/// lost inside the line runs nothing.
///
/// One line without single quotes, so that any login shell passes it on.
pub const REMOTE_COMMAND_PROGRAM: &str = r#"__octipus_nl=$(printf "\n."); __octipus_nl=${__octipus_nl%.}; IFS= read -r __octipus_run || exit 127; eval "$__octipus_run"; sh -c "$1"; exit $?"#;

/// The line [`REMOTE_COMMAND_PROGRAM`] evaluates. Every value is one quoted
/// word; a newline in it is the program's `$__octipus_nl`.
fn remote_request(
    cwd: &str,
    path_directories: &[String],
    env: &[(String, String)],
    command: &str,
) -> Result<String, ToolError> {
    use std::fmt::Write as _;
    let word = |s: &str| quote_runtime_arg(s).replace('\n', "'\"$__octipus_nl\"'");
    let mut line = format!("cd -P {} || exit 127; ", word(cwd));
    for (name, value) in env {
        let mut chars = name.chars();
        if !chars
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            return Err(ToolError::NotExecuted(format!(
                "\"{name}\" is not a valid environment variable name"
            )));
        }
        let _ = write!(line, "export {name}={}; ", word(value));
    }
    if !path_directories.is_empty() {
        // Before the run's own PATH, else before the account's.
        line += "export PATH=";
        for dir in path_directories {
            let _ = write!(line, "{}:", word(dir));
        }
        line += "\"$PATH\"; ";
    }
    let _ = writeln!(line, "set -- {}", word(command));
    if line.contains('\0') {
        return Err(ToolError::NotExecuted(
            "A remote command cannot contain a null character".into(),
        ));
    }
    Ok(line)
}

/// `pathInEnvironment(root, target)`.
#[must_use]
pub fn path_in_environment(root: &str, target: &str) -> bool {
    let rel = crate::paths::relative(
        &crate::paths::resolve(&[root]),
        &crate::paths::resolve(&[target]),
    );
    rel.is_empty() || (rel != ".." && !rel.starts_with("../") && !rel.starts_with('/'))
}

/// `installedProgramPaths(searchPath)`: the PATH directories (never the
/// filesystem root, the home or one of its ancestors, or a private config
/// directory) and the targets of the executables symlinked from them, for a
/// sandbox that may run every installed program.
#[must_use]
pub fn installed_program_paths(search_path: &str) -> Vec<String> {
    let home = home_dir();
    let mut private: Vec<String> = [".ssh", ".kube", ".aws", ".config", ".octipus", ".gnupg"]
        .iter()
        .map(|n| crate::paths::resolve(&[&home, n]))
        .collect();
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
        && x.starts_with('/')
    {
        private.push(x);
    }
    let private: Vec<String> = private
        .into_iter()
        .flat_map(|r| {
            let real = std::fs::canonicalize(&r).ok().map(|p| path_str(&p));
            std::iter::once(r).chain(real)
        })
        .collect();
    let is_private = |file: &str| {
        private.iter().any(|root| {
            let rel = crate::paths::relative(root, file);
            rel.is_empty() || !rel.starts_with("..")
        })
    };
    let mut directories: Vec<String> = Vec::new();
    let mut targets: Vec<String> = Vec::new();
    for entry in search_path.split(':').filter(|e| e.starts_with('/')) {
        let Ok(directory) = std::fs::canonicalize(entry).map(|p| path_str(&p)) else {
            continue;
        };
        let to_home = crate::paths::relative(&directory, &home);
        if directory == "/"
            || to_home.is_empty()
            || !to_home.starts_with("..")
            || is_private(&directory)
            || !Path::new(&directory).is_dir()
        {
            continue;
        }
        if !directories.contains(&directory) {
            directories.push(directory.clone());
        }
        let Ok(read) = std::fs::read_dir(&directory) else {
            continue;
        };
        // libuv's scandir sorts by name.
        let mut names: Vec<String> = read
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names.into_iter().take(8192) {
            let file = crate::paths::resolve(&[&directory, &name]);
            if rustix::fs::access(file.as_str(), rustix::fs::Access::EXEC_OK).is_err() {
                continue;
            }
            let Ok(target) = std::fs::canonicalize(&file).map(|p| path_str(&p)) else {
                continue;
            };
            if target != file
                && !is_private(&target)
                && Path::new(&target).is_file()
                && !targets.contains(&target)
            {
                targets.push(target);
            }
        }
    }
    directories.extend(targets);
    directories
}

/// `environmentShellOptions(caller)`: how a run in `environment` is
/// spawned (sandbox, identity, network, host services, PATH, writable
/// roots).
#[must_use]
pub fn environment_shell_options(environment: &ExecutionEnvironment) -> ExecOptions {
    let host = environment.backend == Backend::Host;
    let mut options = ExecOptions {
        sandbox_mode: if environment.backend == Backend::Sandbox {
            SandboxMode::Required
        } else {
            SandboxMode::Off
        },
        inherit_host_identity: host && environment.host_identity,
        allow_host_ssh_agent: Some(host && environment.host_identity),
        allow_network: environment.network,
        allow_host_usb: environment.host_services,
        extra_read_write: environment
            .roots
            .iter()
            .cloned()
            .chain(
                environment
                    .host_services
                    .then(|| "/var/run/docker.sock".to_owned()),
            )
            .collect(),
        ..ExecOptions::default()
    };
    let path = || {
        runtime_path(
            &[
                environment.path_directories.clone(),
                vec![std::env::var("PATH").unwrap_or_default()],
            ]
            .concat()
            .join(":"),
        )
    };
    if environment.backend != Backend::Ssh && !environment.path_directories.is_empty() {
        options.env = vec![("PATH".to_owned(), path())];
    }
    if environment.backend == Backend::Sandbox && environment.all_installed_programs {
        options.extra_read_only = installed_program_paths(&path());
    }
    options
}

/// `environmentCwd(profile, requested, account)`: `requested` from the first
/// root, inside the environment's roots unless the caller has account
/// authority.
///
/// # Errors
/// A directory outside the roots (`NotExecuted`).
pub fn environment_cwd(
    environment: &ExecutionEnvironment,
    requested: Option<&str>,
    account: bool,
) -> Result<String, ToolError> {
    let root = environment.roots.first().map_or("/", String::as_str);
    let cwd = crate::paths::resolve(&[root, requested.filter(|r| !r.is_empty()).unwrap_or(".")]);
    if !account
        && !environment
            .roots
            .iter()
            .any(|r| path_in_environment(r, &cwd))
    {
        return Err(ToolError::NotExecuted(
            "Working directory is outside this environment’s approved folders. Open Settings → Environments & Access.".into(),
        ));
    }
    Ok(cwd)
}

/// `resolveEnvironmentCwd(requested, context)`: the cwd of a run in the
/// selected environment (`None` without one) — from the project, else the
/// first root; symlinks resolved as the file tools do, except over SSH.
///
/// # Errors
/// A non-string `cwd` or one outside the environment.
pub fn resolve_environment_cwd(
    requested: Option<&Value>,
    ctx: &crate::ToolContext,
) -> Result<Option<String>, ToolError> {
    let Some(environment) = &ctx.environment else {
        return Ok(None);
    };
    let requested = match requested {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(ToolError::NotExecuted("cwd must be a string".into())),
    };
    let project = ctx
        .project_path
        .clone()
        .or_else(|| environment.roots.first().cloned())
        .unwrap_or_default();
    let target = match requested.filter(|r| !r.is_empty()) {
        Some(r) => crate::paths::resolve(&[&project, r]),
        None => project.clone(),
    };
    let cwd = environment_cwd(environment, Some(&target), ctx.account_authority)?;
    if environment.backend == Backend::Ssh {
        return Ok(Some(cwd));
    }
    let fs = crate::workspace_fs::WorkspaceFs::for_environment(
        environment,
        ctx.project_path.as_deref(),
        ctx.account_authority,
    )
    .map_err(ToolError::Failed)?;
    fs.resolve(&cwd)
        .map(Some)
        .map_err(|_| ToolError::Failed(fs.refusal_message(&cwd)))
}

/// The SSH command line that carries a run to the selected host.
fn ssh_transport(environment: &ExecutionEnvironment) -> Result<String, ToolError> {
    let Some(remote) = &environment.ssh else {
        return Err(ToolError::NotExecuted(
            "Remote execution needs an SSH host and account".into(),
        ));
    };
    let payload = format!("sh -c {}", quote_runtime_arg(REMOTE_COMMAND_PROGRAM));
    let port = remote.port.to_string();
    let target = format!("{}@{}", remote.user, remote.host);
    Ok([
        "ssh",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=10",
        "-p",
        &port,
        "--",
        &target,
        &payload,
    ]
    .map(quote_runtime_arg)
    .join(" "))
}

/// `SshShellOperations`: the command (tokenised and quoted unless
/// `useShell`), its cwd and environment on the transport's stdin.
fn ssh_payload(
    environment: &ExecutionEnvironment,
    command: &str,
    cwd: &str,
    options: &ExecOptions,
    account: bool,
) -> Result<(String, ExecOptions), ToolError> {
    let command = if options.unsafe_shell {
        command.to_owned()
    } else {
        tokenize_safe(command)
            .ok_or_else(|| {
                ToolError::NotExecuted(
                    "This command needs useShell:true for shell operators".into(),
                )
            })?
            .iter()
            .map(|a| quote_runtime_arg(a))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut input = remote_request(
        &environment_cwd(environment, Some(cwd), account)?,
        &environment.path_directories,
        &options.env,
        &command,
    )?;
    input += options.input.as_deref().unwrap_or_default();
    let transport = ExecOptions {
        timeout: options.timeout,
        input: Some(input),
        abort: options.abort.clone(),
        on_data: options.on_data.clone(),
        allow_network: true,
        allow_host_ssh_agent: Some(true),
        ..ExecOptions::default()
    };
    Ok((ssh_transport(environment)?, transport))
}

/// `shellOperationsFor(context).exec`: over SSH for an SSH environment,
/// else this host's `LocalShellOperations` (bubblewrap for a sandbox one).
///
/// # Errors
/// As [`exec::exec`], and the SSH payload's refusals.
pub fn environment_exec(
    environment: &ExecutionEnvironment,
    command: &str,
    cwd: &str,
    options: &ExecOptions,
    account: bool,
) -> Result<ShellExecResult, ToolError> {
    if environment.backend != Backend::Ssh {
        return exec::exec(command, cwd, options);
    }
    let (transport, options) = ssh_payload(environment, command, cwd, options, account)?;
    exec::exec(&transport, &home_dir(), &options)
}

/// `shellOperationsFor(context).spawnBackground`; `on_exit` runs when the
/// process ends (a command's egress proxy is dropped there).
///
/// # Errors
/// As [`exec::spawn_background`], and the SSH payload's refusals.
pub fn environment_spawn_background(
    environment: &ExecutionEnvironment,
    command: &str,
    cwd: &str,
    options: &ExecOptions,
    account: bool,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Option<u32>, ToolError> {
    if environment.backend != Backend::Ssh {
        return exec::spawn_background(command, cwd, options, on_exit);
    }
    let (transport, mut options) = ssh_payload(environment, command, cwd, options, account)?;
    options.timeout = None;
    exec::spawn_background(&transport, &home_dir(), &options, on_exit)
}

/// The credential values a run's answer is masked with.
pub(crate) struct Mask(Vec<String>);

impl Mask {
    pub(crate) fn text(&self, s: &str) -> String {
        if self.0.is_empty() {
            return s.to_owned();
        }
        match redact_credential_data(&Value::String(s.to_owned()), &self.0) {
            Value::String(m) => m,
            _ => String::new(),
        }
    }

    fn error(&self, e: ToolError) -> ToolError {
        match e {
            ToolError::NotExecuted(m) => ToolError::NotExecuted(self.text(&m)),
            ToolError::Failed(m) => ToolError::Failed(self.text(&m)),
        }
    }
}

/// `environmentCredentialOptions`: PATH with the environment's directories
/// (not over SSH), the vault bindings laid over `options.env`, and the
/// values to mask (with an owner-identity host run, also the host's own
/// credential-looking variables).
fn credential_options(
    environment: &ExecutionEnvironment,
    tool_id: &str,
    options: &mut ExecOptions,
) -> Result<Mask, ToolError> {
    let mut values: Vec<String> =
        if environment.backend == Backend::Host && environment.host_identity {
            host_child_env()
                .into_iter()
                .filter(|(k, v)| {
                    is_sensitive_env_name(k) && js::utf16_len(v) >= MIN_INHERITED_SECRET_LENGTH
                })
                .map(|(_, v)| v)
                .collect()
        } else {
            Vec::new()
        };
    if environment.backend != Backend::Ssh && !environment.path_directories.is_empty() {
        let base = get(&options.env, "PATH")
            .map(str::to_owned)
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let joined = [environment.path_directories.clone(), vec![base]]
            .concat()
            .join(":");
        set_all(
            &mut options.env,
            [("PATH".to_owned(), runtime_path(&joined))],
        );
    }
    for binding in &environment.credentials {
        // Node: `if (!value)` — an empty secret is refused like a missing one.
        let Some(Secret(value)) = binding.value.as_ref().filter(|s| !s.0.is_empty()) else {
            let msg = format!(
                "Credential {} is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again.",
                binding.secret
            );
            // Node marks the refusal for `context.toolId ?? 'shell'`: only the
            // shell's executor sees it as not executed.
            return Err(if tool_id == "shell" {
                ToolError::NotExecuted(msg)
            } else {
                ToolError::Failed(msg)
            });
        };
        set_all(
            &mut options.env,
            [(binding.variable.clone(), value.clone())],
        );
        values.push(value.clone());
    }
    Ok(Mask(values))
}

/// The whole environment of a program that [`exec_in_environment`] starts on
/// this machine, and the values to mask in what it says.
pub(crate) fn whole_environment(
    environment: &ExecutionEnvironment,
    tool_id: &str,
    mut options: ExecOptions,
) -> Result<(Env, Mask), ToolError> {
    let mask = credential_options(environment, tool_id, &mut options)?;
    Ok((exec::build_child_env(&options), mask))
}

/// `environmentCredentialOptions` + `shellOperationsFor(…).exec`: `command`
/// in `cwd` of the selected environment with its vault bindings, every
/// credential value masked in the answer and in any error.
///
/// # Errors
/// An unavailable binding (before anything ran; `NotExecuted` for the
/// shell, else `Failed`), or [`environment_exec`]'s refusals.
pub fn exec_in_environment(
    environment: &ExecutionEnvironment,
    tool_id: &str,
    command: &str,
    cwd: &str,
    mut options: ExecOptions,
    account: bool,
) -> Result<ShellExecResult, ToolError> {
    let mask = credential_options(environment, tool_id, &mut options)?;
    let mut run = environment_exec(environment, command, cwd, &options, account)
        .map_err(|e| mask.error(e))?;
    run.stdout = mask.text(&run.stdout);
    run.stderr = mask.text(&run.stderr);
    Ok(run)
}

/// [`exec_in_environment`] for a background command.
///
/// # Errors
/// As [`exec_in_environment`].
pub fn spawn_in_environment(
    environment: &ExecutionEnvironment,
    tool_id: &str,
    command: &str,
    cwd: &str,
    mut options: ExecOptions,
    account: bool,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Option<u32>, ToolError> {
    let mask = credential_options(environment, tool_id, &mut options)?;
    environment_spawn_background(environment, command, cwd, &options, account, on_exit)
        .map_err(|e| mask.error(e))
}

/// `argv` quoted for the runtime (`['gh', …].map(quoteRuntimeArg).join(' ')`).
#[must_use]
pub fn runtime_command(argv: &[String]) -> String {
    argv.iter()
        .map(|a| quote_runtime_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACE: &str = "0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b";

    #[test]
    fn space_home_is_seeded_and_removed_on_drop() {
        let author = GitAuthor {
            name: "a\"b\\c\nd".into(),
            email: "e@x".into(),
        };
        let home = create_space_tool_home(SPACE, Some(" tok_1 "), Some(&author)).unwrap();
        let dir = home.dir.clone();
        let hosts = std::fs::read_to_string(dir.join(".config/gh/hosts.yml")).unwrap();
        assert_eq!(
            hosts,
            "github.com:\n    oauth_token: \"tok_1\"\n    git_protocol: https\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".github-token")).unwrap(),
            "tok_1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitconfig")).unwrap(),
            "[user]\n\tname = \"a\\\"b\\\\c d\"\n\temail = \"e@x\"\n"
        );
        assert_eq!(get(&home.env, "GIT_CONFIG_COUNT"), Some("2"));
        assert_eq!(get(&home.env, "GIT_CONFIG_VALUE_0"), Some(""));
        drop(home);
        assert!(!dir.exists());
    }

    #[test]
    fn space_home_refuses_bad_ids_and_tokens() {
        assert_eq!(
            create_space_tool_home("nope", None, None)
                .unwrap_err()
                .message(),
            "space tool home: not a space id: nope"
        );
        assert_eq!(
            create_space_tool_home(SPACE, Some("a b"), None)
                .unwrap_err()
                .message(),
            "space tool home: the space's GitHub token is malformed"
        );
        let home = create_space_tool_home(SPACE, None, None).unwrap();
        assert!(!home.dir.join(".config/gh/hosts.yml").exists());
        assert_eq!(get(&home.env, "GIT_CONFIG_COUNT"), Some("1"));
    }

    #[test]
    fn with_tool_home_drops_host_identity() {
        let home = create_space_tool_home(SPACE, None, None).unwrap();
        let env = vec![
            ("GH_TOKEN".into(), "x".into()),
            ("GIT_CONFIG_KEY_3".into(), "x".into()),
            ("KEEP".into(), "1".into()),
        ];
        let out = with_tool_home(env, &home);
        assert_eq!(get(&out, "GH_TOKEN"), None);
        assert_eq!(get(&out, "GIT_CONFIG_KEY_3"), None);
        assert_eq!(get(&out, "KEEP"), Some("1"));
        assert_eq!(get(&out, "HOME"), Some(path_str(&home.dir).as_str()));
    }

    #[test]
    fn space_homes_keep_credentials_private_and_separate() {
        let first = create_space_tool_home(SPACE, Some("first-test-token"), None).unwrap();
        let second = create_space_tool_home(SPACE, Some("second-test-token"), None).unwrap();
        assert_ne!(first.dir, second.dir);
        for (home, token) in [(&first, "first-test-token"), (&second, "second-test-token")] {
            assert_eq!(
                std::fs::metadata(&home.dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            for path in [".github-token", ".config/gh/hosts.yml", ".gitconfig"] {
                assert_eq!(
                    std::fs::metadata(home.dir.join(path))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600,
                    "private file permissions: {path}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(home.dir.join(".github-token")).unwrap(),
                token
            );
        }
        let first_path = first.dir.clone();
        let second_path = second.dir.clone();
        drop(first);
        assert!(!first_path.exists());
        assert!(second_path.exists());
        drop(second);
        assert!(!second_path.exists());
    }

    fn host_env_in(dir: &Path) -> ExecutionEnvironment {
        ExecutionEnvironment {
            roots: vec![path_str(dir)],
            ..ExecutionEnvironment::default()
        }
    }

    fn opts(secs: u64) -> ExecOptions {
        ExecOptions {
            timeout: Some(std::time::Duration::from_secs(secs)),
            ..ExecOptions::default()
        }
    }

    #[test]
    fn host_run_masks_bindings_in_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = host_env_in(dir.path());
        env.credentials = vec![EnvironmentCredential {
            variable: "DEPLOY_TOKEN".into(),
            secret: "deploy".into(),
            value: Some(Secret("s3cret-binding".into())),
        }];
        let run = exec_in_environment(
            &env,
            "shell",
            "sh -c 'echo $DEPLOY_TOKEN'",
            &path_str(dir.path()),
            opts(5),
            false,
        )
        .unwrap();
        assert_eq!(run.stdout, "[REDACTED_CREDENTIAL]\n");
        assert_eq!(run.exit_code, Some(0));
    }

    #[test]
    fn empty_credential_binding_is_refused_before_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = host_env_in(dir.path());
        env.credentials = vec![EnvironmentCredential {
            variable: "DEPLOY_TOKEN".into(),
            secret: "deploy".into(),
            value: Some(Secret(String::new())),
        }];
        let marker = dir.path().join("ran");
        let cmd = format!("touch {}", quote_runtime_arg(&path_str(&marker)));
        let cwd = path_str(dir.path());
        let err = exec_in_environment(&env, "github", &cmd, &cwd, opts(5), false).unwrap_err();
        assert_eq!(
            err,
            ToolError::Failed("Credential deploy is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again.".into())
        );
        let err = exec_in_environment(&env, "shell", &cmd, &cwd, opts(5), false).unwrap_err();
        assert!(matches!(err, ToolError::NotExecuted(_)), "{err:?}");
        assert!(!marker.exists());
    }

    #[test]
    fn ssh_without_a_target_or_outside_its_roots_is_refused() {
        let mut env = ExecutionEnvironment {
            backend: Backend::Ssh,
            roots: vec!["/srv/app".into()],
            ..ExecutionEnvironment::default()
        };
        let err = environment_exec(&env, "true", "/srv/app", &opts(1), false).unwrap_err();
        assert_eq!(
            err.message(),
            "Remote execution needs an SSH host and account"
        );
        env.ssh = Some(SshTarget {
            host: "h".into(),
            user: "u".into(),
            port: 22,
        });
        let err = environment_exec(&env, "true", "/etc", &opts(1), false).unwrap_err();
        assert!(
            err.message().starts_with("Working directory is outside"),
            "{err:?}"
        );
        let err = environment_exec(&env, "a | b", "/srv/app", &opts(1), false).unwrap_err();
        assert_eq!(
            err.message(),
            "This command needs useShell:true for shell operators"
        );
    }

    #[test]
    fn ssh_transport_names_only_the_host_and_the_program() {
        let env = ExecutionEnvironment {
            backend: Backend::Ssh,
            path_directories: vec!["/opt/it's".into()],
            ssh: Some(SshTarget {
                host: "box".into(),
                user: "me".into(),
                port: 2222,
            }),
            ..ExecutionEnvironment::default()
        };
        let t = ssh_transport(&env).unwrap();
        let argv = tokenize_safe(&t).unwrap();
        assert_eq!(
            argv[..11],
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=10",
                "-p",
                "2222",
                "--",
                "me@box"
            ]
        );
        assert_eq!(
            argv[11],
            format!("sh -c {}", quote_runtime_arg(REMOTE_COMMAND_PROGRAM))
        );
    }

    /// `request` run as `sshd` runs it: by the login shell, on stdin.
    fn remotely(request: &str) -> std::process::Output {
        use std::io::Write as _;
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("sh -c {}", quote_runtime_arg(REMOTE_COMMAND_PROGRAM)),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // A refused request may close the pipe first.
        let _ = child.stdin.take().unwrap().write_all(request.as_bytes());
        child.wait_with_output().unwrap()
    }

    #[test]
    fn a_remote_request_arrives_unchanged() {
        assert!(!REMOTE_COMMAND_PROGRAM.contains(['\'', '\n']));
        let odd = "it's \"$HOME\" `id` \\n $(id)\n\nlast 😀 \n";
        let env = [("ODD".to_owned(), odd.to_owned())];
        let request = remote_request(
            "/usr",
            &["/opt/it's".to_owned(), "/b c".to_owned()],
            &env,
            "printf '%s|' \"$ODD\" \"$PWD\" \"$PATH\"\ncat\nexit 7",
        )
        .unwrap();
        assert_eq!(request.matches('\n').count(), 1);
        let input = "first\nsecond \\ line\n\n";
        let out = remotely(&format!("{request}{input}"));
        let path = std::env::var("PATH").unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{odd}|/usr|/opt/it's:/b c:{path}|{input}")
        );
        assert_eq!(out.status.code(), Some(7));

        // The run's own PATH goes after the environment's directories.
        let env = [("PATH".to_owned(), "/usr/bin:/bin".to_owned())];
        let request = remote_request("/", &["/x".to_owned()], &env, "echo $PATH").unwrap();
        assert_eq!(remotely(&request).stdout, b"/x:/usr/bin:/bin\n");
    }

    #[test]
    fn a_remote_request_that_cannot_run_as_asked_does_not_run() {
        let request = remote_request("/no such dir", &[], &[], "echo ran").unwrap();
        let out = remotely(&request);
        assert_eq!(
            (out.status.code(), out.stdout.as_slice()),
            (Some(127), &b""[..])
        );
        assert!(!out.stderr.is_empty());
        // The connection was lost inside the request.
        let request = remote_request("/", &[], &[], "echo ran").unwrap();
        let out = remotely(request.trim_end());
        assert_eq!(
            (out.status.code(), out.stdout.as_slice()),
            (Some(127), &b""[..])
        );
        for name in ["", "1A", "A-B", "A=B", "A;id", "É"] {
            let env = [(name.to_owned(), String::new())];
            assert!(remote_request("/", &[], &env, "true").is_err(), "{name}");
        }
        assert!(remote_request("/", &[], &[], "a\0b").is_err());
    }

    #[test]
    fn environment_options_follow_the_backend() {
        let mut env = ExecutionEnvironment {
            backend: Backend::Sandbox,
            roots: vec!["/r".into()],
            path_directories: vec!["/x/bin".into()],
            host_services: true,
            ..ExecutionEnvironment::default()
        };
        let o = environment_shell_options(&env);
        assert_eq!(o.sandbox_mode, SandboxMode::Required);
        assert_eq!(o.allow_host_ssh_agent, Some(false));
        assert_eq!(o.extra_read_write, ["/r", "/var/run/docker.sock"]);
        assert!(get(&o.env, "PATH").unwrap().starts_with("/x/bin:"));
        env.backend = Backend::Ssh;
        assert!(environment_shell_options(&env).env.is_empty());
        assert!(path_in_environment("/r", "/r/a"));
        assert!(!path_in_environment("/r", "/ra"));
    }
}
