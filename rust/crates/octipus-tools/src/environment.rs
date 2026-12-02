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
//! Not here: SSH and sandbox backends (their runtimes are not ported — a call
//! is refused before anything runs), the managed SSH agent
//! (`security.shellSshAgent`), the command's managed temporary directory,
//! `npm_config_store_dir` and the shell egress proxy of `LocalShellOperations`.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use octipus_models::js;
use serde_json::Value;

use crate::ToolError;
use crate::credential_redaction::redact_credential_data;
use crate::git::{child_env, is_sensitive_env_name};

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

/// `executionEnvironmentFor(context)`, as far as a tool's run reads it.
#[derive(Debug, Clone, Default)]
pub struct ExecutionEnvironment {
    pub id: String,
    pub user_id: String,
    pub backend: Backend,
    pub host_identity: bool,
    pub roots: Vec<String>,
    pub path_directories: Vec<String>,
    pub credentials: Vec<EnvironmentCredential>,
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
    Ok(Some(ToolHome {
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
/// `MAX_OUTPUT_SIZE` of `LocalShellOperations`.
const MAX_OUTPUT_SIZE: usize = 1024 * 1024;

/// What a run in an environment answered, already masked.
#[derive(Debug)]
pub struct EnvironmentRun {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub killed: bool,
}

/// `environmentCredentialOptions` + `shellOperationsFor(…).exec` of `argv`
/// in the environment's first root, for a host environment: `extra` laid
/// over the inherited environment minus `unset`, the vault bindings added,
/// and every credential value masked in the answer and in any error.
///
/// # Errors
/// An SSH or sandbox backend, an unavailable binding, the metacharacter
/// refusal, a missing working directory (all before anything ran), or a
/// failed spawn.
pub fn exec_in_environment(
    environment: &ExecutionEnvironment,
    argv: &[String],
    extra: Env,
    unset: &[&str],
    timeout: Duration,
) -> Result<EnvironmentRun, ToolError> {
    if environment.backend != Backend::Host {
        // ponytail: SSH and sandbox runtimes are not ported; refuse rather than run on the host.
        return Err(ToolError::NotExecuted(format!(
            "{} execution environments are not supported by this server yet. Select a host environment in Settings → Environments & Access.",
            if environment.backend == Backend::Ssh {
                "SSH"
            } else {
                "Sandbox"
            }
        )));
    }
    let host_identity = environment.host_identity;
    let mut values: Vec<String> = if host_identity {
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
    let mut env = extra;
    if !environment.path_directories.is_empty() {
        let base = get(&env, "PATH")
            .map(str::to_owned)
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let joined = [environment.path_directories.clone(), vec![base]]
            .concat()
            .join(":");
        set_all(&mut env, [("PATH".to_owned(), runtime_path(&joined))]);
    }
    for binding in &environment.credentials {
        // Node: `if (!value)` — an empty secret is refused like a missing one.
        let Some(Secret(value)) = binding.value.as_ref().filter(|s| !s.0.is_empty()) else {
            // Node marks this refusal for tool id `shell` (`context.toolId ?? 'shell'`),
            // so any other tool's executor sees an ordinary error.
            return Err(ToolError::Failed(format!(
                "Credential {} is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again.",
                binding.secret
            )));
        };
        set_all(&mut env, [(binding.variable.clone(), value.clone())]);
        values.push(value.clone());
    }
    let mask = |s: &str| -> String {
        if values.is_empty() {
            return s.to_owned();
        }
        match redact_credential_data(&Value::String(s.to_owned()), &values) {
            Value::String(m) => m,
            _ => String::new(),
        }
    };
    let mask_error = |e: ToolError| match e {
        ToolError::NotExecuted(m) => ToolError::NotExecuted(mask(&m)),
        ToolError::Failed(m) => ToolError::Failed(mask(&m)),
    };
    let run = local_exec(environment, argv, env, unset, timeout).map_err(mask_error)?;
    Ok(EnvironmentRun {
        stdout: mask(&run.0),
        stderr: mask(&run.1),
        exit_code: run.2,
        killed: run.3,
    })
}

type RawRun = (String, String, Option<i32>, bool);

/// `LocalShellOperations.exec` with `sandboxMode: 'off'`.
fn local_exec(
    environment: &ExecutionEnvironment,
    argv: &[String],
    env: Env,
    unset: &[&str],
    timeout: Duration,
) -> Result<RawRun, ToolError> {
    let mut env = env;
    let path = runtime_path(
        &get(&env, "PATH")
            .map(str::to_owned)
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default(),
    );
    set_all(&mut env, [("PATH".to_owned(), path)]);
    let command = argv
        .iter()
        .map(|a| quote_runtime_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let root = environment.roots.first().map_or("", String::as_str);
    let prepared = crate::shell::prepare_command(&command, root, false)?;
    let tokens = prepared.argv.unwrap_or_default();
    let Some((program, rest)) = tokens.split_first() else {
        return Err(ToolError::NotExecuted("empty command".into()));
    };
    let cwd = prepared.cwd;
    match std::fs::metadata(&cwd) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err(ToolError::NotExecuted(format!(
                "cwd is not a directory: {cwd}"
            )));
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Err(ToolError::NotExecuted(format!("cwd not found: {cwd}")));
        }
        Err(e) => {
            return Err(ToolError::NotExecuted(format!(
                "cwd unavailable: {cwd}: {e}"
            )));
        }
    }
    let mut base = if environment.host_identity {
        host_child_env()
    } else {
        os_env(child_env())
    };
    base.retain(|(k, _)| !unset.contains(&k.as_str()));
    set_all(&mut base, env);
    if !environment.host_identity || unset.contains(&"SSH_AUTH_SOCK") {
        base.retain(|(k, _)| k != "SSH_AUTH_SOCK" && k != "SSH_AGENT_PID");
    }
    let vars: HashMap<String, String> = base.into_iter().collect();
    let mut child = Command::new(program)
        .args(rest)
        .current_dir(&cwd)
        .env_clear()
        .envs(vars)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so the deadline kills the whole tree.
        .process_group(0)
        .spawn()
        .map_err(|e| {
            ToolError::NotExecuted(if e.kind() == std::io::ErrorKind::NotFound {
                format!("spawn {program} ENOENT")
            } else {
                format!("spawn {program}: {e}")
            })
        })?;
    let stdout = Drain::spawn(child.stdout.take());
    let stderr = Drain::spawn(child.stderr.take());
    let (status, killed) = wait_closed(&mut child, &stdout, &stderr, timeout);
    Ok((
        stdout.text(),
        stderr.text(),
        status.and_then(|s| s.code()),
        killed,
    ))
}

/// Waits for Node's `close`: the child exited and both pipes closed. The
/// deadline kills the group even when only descendants hold the pipes
/// (`sleep 2 & exit 0`), reporting `killed` only if the child itself ran.
fn wait_closed(
    child: &mut std::process::Child,
    stdout: &Drain,
    stderr: &Drain,
    timeout: Duration,
) -> (Option<std::process::ExitStatus>, bool) {
    let deadline = Instant::now() + timeout;
    let mut status = None;
    let mut exited = false;
    let mut killed = false;
    let mut group_killed_at: Option<Instant> = None;
    loop {
        if !exited {
            match child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    exited = true;
                }
                Ok(None) => {}
                Err(_) => exited = true,
            }
        }
        if exited && stdout.is_finished() && stderr.is_finished() {
            break;
        }
        let now = Instant::now();
        match group_killed_at {
            None if now >= deadline => {
                killed = !exited;
                if let Some(pid) = i32::try_from(child.id())
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                if !exited {
                    let _ = child.kill();
                }
                group_killed_at = Some(now);
            }
            // ponytail: a descendant that left the group (setsid) keeps the pipe open
            // forever; Node hangs there, this returns what was read after a grace.
            Some(at) if now >= at + PIPE_GRACE => break,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if !exited {
        status = child.try_wait().ok().flatten();
    }
    (status, killed)
}

/// How long a killed group's pipes may stay open before the run returns.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Bytes kept per stream: a UTF-16 unit takes at most three UTF-8 bytes, so
/// this always holds the first [`MAX_OUTPUT_SIZE`] units.
const MAX_OUTPUT_BYTES: usize = MAX_OUTPUT_SIZE * 3;

/// A pipe read to its end on a thread, keeping at most [`MAX_OUTPUT_BYTES`]
/// (the rest is read and discarded so the writer never blocks).
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    handle: std::thread::JoinHandle<()>,
}

impl Drain {
    fn spawn<R: Read + Send + 'static>(pipe: Option<R>) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&buf);
        let handle = std::thread::spawn(move || {
            let Some(mut p) = pipe else { return };
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        let mut b = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        let room = MAX_OUTPUT_BYTES.saturating_sub(b.len());
                        b.extend_from_slice(&chunk[..n.min(room)]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Self { buf, handle }
    }

    fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// The text read so far, capped at [`MAX_OUTPUT_SIZE`] UTF-16 units.
    // ponytail: Node drops whole chunks past the cap (chunking-dependent); this cuts at the cap.
    fn text(&self) -> String {
        let b = self.buf.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&b);
        let end = js::utf16_to_byte(&text, MAX_OUTPUT_SIZE);
        text[..end].to_owned()
    }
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

    #[test]
    fn drain_keeps_a_bounded_prefix_of_a_large_stream() {
        let len = u64::try_from(MAX_OUTPUT_BYTES * 2).unwrap();
        let d = Drain::spawn(Some(std::io::repeat(b'a').take(len)));
        while !d.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(d.buf.lock().unwrap().len(), MAX_OUTPUT_BYTES);
        assert_eq!(d.text().len(), MAX_OUTPUT_SIZE);
    }

    fn host_env_in(dir: &Path) -> ExecutionEnvironment {
        ExecutionEnvironment {
            roots: vec![path_str(dir)],
            ..ExecutionEnvironment::default()
        }
    }

    fn script(dir: &Path, body: &str) -> String {
        let path = dir.join("run.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path_str(&path)
    }

    #[test]
    fn deadline_releases_pipes_held_by_descendants() {
        let dir = tempfile::tempdir().unwrap();
        // One descendant in the group, one that left it: neither may hold the run.
        let cmd = script(
            dir.path(),
            "echo out\nsleep 30 &\nsetsid sleep 30 &\nexit 0",
        );
        let start = Instant::now();
        let run = exec_in_environment(
            &host_env_in(dir.path()),
            &[cmd],
            Vec::new(),
            &[],
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(run.stdout, "out\n");
        assert_eq!(run.exit_code, Some(0));
        assert!(!run.killed, "the command itself finished in time");
    }

    #[test]
    fn deadline_kills_a_running_command() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = script(dir.path(), "sleep 30");
        let run = exec_in_environment(
            &host_env_in(dir.path()),
            &[cmd],
            Vec::new(),
            &[],
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(run.killed);
        assert_eq!(run.exit_code, None);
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
        let cmd = script(dir.path(), &format!("touch '{}'", path_str(&marker)));
        let err =
            exec_in_environment(&env, &[cmd], Vec::new(), &[], Duration::from_secs(5)).unwrap_err();
        assert_eq!(
            err.message(),
            "Credential deploy is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again."
        );
        assert!(!marker.exists());
    }

    #[test]
    fn non_host_backends_are_refused_before_running() {
        let env = ExecutionEnvironment {
            backend: Backend::Ssh,
            roots: vec!["/".into()],
            ..ExecutionEnvironment::default()
        };
        let err = exec_in_environment(&env, &["true".into()], Vec::new(), &[], Duration::ZERO)
            .unwrap_err();
        assert!(matches!(err, ToolError::NotExecuted(_)), "{err:?}");
    }
}
