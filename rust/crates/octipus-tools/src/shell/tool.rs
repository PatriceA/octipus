//! The `shell` tool group (src/tools/shell/index.ts `ShellTool`): `run`,
//! `run_background`, `which` and `env` for an agent on this host, in its
//! workspace, with the run options `shellRunOptions`/`spaceRunOptions`/
//! `withHostServices` shape and the result `interpretExit` classifies.
//!
//! In a selected execution environment a command runs through its runtime
//! ([`crate::environment`]: host, bubblewrap sandbox or SSH, with its vault
//! bindings and credential masking).
//!
//! A turn in a shared space runs in the space's files with its own tool
//! home (`openSpaceToolHome`: the space's GitHub token only for a member who
//! may have the agent write, the member as git author), never the host's
//! git configuration, SSH agent or personal caches.
//!
//! Under an active egress policy ([`Shell::with_egress`]) a host command
//! gets the egress proxy's variables (advisory without a sandbox) or is
//! refused under `requireEnforcement`; an approved kubeconfig
//! ([`Shell::with_cli_kubeconfigs`]) reaches a personal host run only.
//!
//! A pipeline stage's command goes through its run permission profile
//! (`profileCommand`, [`Shell::with_run_profiles`]): an approved
//! verification variant runs as the approved command, and an SSH Compose
//! shorthand without a current approval is refused.
//!
//! Under bwrap or firejail a command with network gets no network of its
//! own but the egress proxy's unix socket, reached through the launcher
//! bridge ([`super::bridge`], [`Shell::with_bridge_launcher`]): enforced.
//!
//! Refused before anything runs: a space turn whose membership was not
//! resolved, a pipeline stage without the run-profile lookups, and a
//! sandboxed command with network under the egress policy when no bridge
//! launcher is known.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::cli_agent::command::redacted_command;
use crate::run_profile::{
    Call, ExecutionScope, PermissionProfile, implicit_verification_command, profile_allows,
    profile_verification_rewrite,
};

use serde_json::{Map, Value, json};

use super::exec::{self, ExecOptions, ShellExecResult};
use super::kubeconfig::{CliKubeconfig, with_cli_kubeconfig};
use super::sandbox::{CliRuntime, SandboxMode, approved_cli_runtimes};
use super::{
    SandboxOptions, effective_shell_timeout, match_elevated_command, permission_action,
    validate_command, with_host_services,
};
use crate::egress_proxy::{self, EgressProxy, ProxyOptions};
use crate::environment::{
    Backend, Env, ExecutionEnvironment, ToolHome, environment_exec, environment_shell_options,
    environment_tool_home, exec_in_environment, resolve_environment_cwd, set_all,
    spawn_in_environment, with_tool_home,
};
use crate::filesystem::session_cwd;
use crate::git::{EgressJudge, EgressTarget};
use crate::heavy::{HeavyLimits, Slot};
use crate::permissions::{Level, Permission};
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};

const ID: &str = "shell";

pub const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Inspect executable locations and non-secret runtime variables",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "execute",
        description: "Run shell commands (npm, bun, make, curl, etc.) in the workspace directory",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "execute_elevated",
        description: "Run privileged commands requiring sudo/root access (install packages, manage services, modify system config)",
        default_level: Level::Deny,
        dangerous: true,
    },
    Permission {
        action: "execute_destructive",
        description: "Run commands that destroy work irreversibly (rm -r, rm on a glob, git reset --hard, git clean -f, git push --force, dd, shred, find -delete)",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// The install settings the shell reads.
#[derive(Debug, Clone)]
pub struct ShellConfig {
    pub workspace: WorkspaceConfig,
    /// `security.shellSandbox`.
    pub sandbox_mode: SandboxMode,
    /// `security.shellSshAgent`.
    pub ssh_agent: bool,
    /// `security.cliRuntimes` as configured (checked per call).
    pub cli_runtimes: Vec<CliRuntime>,
    /// `agent.heavyCommand*` (#92).
    pub heavy: HeavyLimits,
}

impl ShellConfig {
    /// The slot of a build or test run on this machine (#92); `None` for
    /// other commands. Blocks while all are taken.
    ///
    /// # Errors
    /// `NotExecuted` with why the command must not start now.
    pub(crate) fn heavy_slot(
        &self,
        command: &str,
        cwd: &str,
        environment: Option<&ExecutionEnvironment>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Slot>, ToolError> {
        if environment.is_some_and(|e| e.backend == Backend::Ssh) {
            return Ok(None);
        }
        self.heavy
            .admit(command, Path::new(cwd), cancelled)
            .map_err(ToolError::NotExecuted)
    }
}

/// The pipeline lookups `profileCommand` reads; the agent-turn builder
/// supplies them over the pipeline row and the session's flow label.
pub trait RunProfiles: Send + Sync {
    /// `runPermissionProfile(context)`: the live pipeline's profile, approved
    /// by the caller, for this stage (`None`: no such profile).
    fn profile(&self, ctx: &ToolContext) -> Option<PermissionProfile>;
    /// `isApprovedCall(context, call, { requireFlowConsent: true })`.
    fn approved_with_flow_consent(&self, ctx: &ToolContext, call: &Call) -> bool;
}

pub struct Shell {
    config: ShellConfig,
    handlers: Vec<Handler>,
    egress: Option<Arc<dyn EgressJudge>>,
    kubeconfigs: Vec<CliKubeconfig>,
    run_profiles: Option<Arc<dyn RunProfiles>>,
    bridge_launcher: Option<std::path::PathBuf>,
}

impl Shell {
    #[must_use]
    pub fn new(config: ShellConfig) -> Self {
        Self {
            config,
            handlers: handlers(),
            egress: None,
            kubeconfigs: Vec::new(),
            run_profiles: None,
            bridge_launcher: None,
        }
    }

    /// The egress bridge launcher a sandboxed command with network runs
    /// under (the `octipus` executable, [`super::bridge`]). Without it such
    /// a command is refused under an active egress policy.
    #[must_use]
    pub fn with_bridge_launcher(mut self, launcher: std::path::PathBuf) -> Self {
        self.bridge_launcher = Some(launcher);
        self
    }

    /// Pipeline-stage commands run under their run permission profile.
    #[must_use]
    pub fn with_run_profiles(mut self, profiles: Arc<dyn RunProfiles>) -> Self {
        self.run_profiles = Some(profiles);
        self
    }

    /// The parts of a context this server does not run natively yet.
    fn refuse_unported(&self, ctx: &ToolContext) -> Result<(), ToolError> {
        let what = if ctx.in_space && ctx.space.is_none() {
            "Shell commands in a shared space"
        } else if ctx.pipeline_id.is_some() && self.run_profiles.is_none() {
            "Pipeline-stage shell commands (run permission profiles)"
        } else {
            return Ok(());
        };
        // ponytail: refuse rather than run without the identity/profile Node applies.
        Err(ToolError::NotExecuted(format!(
            "{what} are not supported by this server yet. No command was executed."
        )))
    }

    /// `profileCommand`: the command a pipeline stage executes for
    /// `requested` (an approved verification rewrite), or a refusal.
    fn profile_command(
        &self,
        requested: &str,
        args: &Map<String, Value>,
        cwd: &str,
        ctx: &ToolContext,
        tool_name: &str,
    ) -> Result<String, ToolError> {
        let Some(hook) = self
            .run_profiles
            .as_ref()
            .filter(|_| ctx.pipeline_id.is_some())
        else {
            return Ok(requested.to_owned());
        };
        let mut call_args = args.clone();
        call_args.insert("cwd".into(), json!(cwd));
        let call = Call {
            tool_id: ID.into(),
            tool_name: Some(tool_name.into()),
            action: permission_action(requested).into(),
            args: Some(call_args),
        };
        let source = ctx.authorization_source.as_deref().unwrap_or("");
        if source.starts_with("execution-environment:") {
            return Ok(requested.to_owned());
        }
        let run = hook.profile(ctx);
        if let Some(p) = &run {
            if p.execution_scope == ExecutionScope::Run && profile_allows(p, &call)
                || p.commands.iter().any(|c| c == requested)
            {
                return Ok(requested.to_owned());
            }
            if let Some(rewritten) = profile_verification_rewrite(p, &call) {
                return Ok(rewritten);
            }
        }
        if implicit_verification_command(requested)
            && !source.starts_with("approval:")
            && !hook.approved_with_flow_consent(ctx, &call)
        {
            return Err(ToolError::NotExecuted("The current approved Compose anchor is unavailable. No remote command was executed; use an explicit approved -f command or obtain consent for discovery.".into()));
        }
        Ok(requested.to_owned())
    }

    /// Under the operator's egress policy (`security.egressPolicy` active):
    /// a host command's network goes through an egress proxy
    /// (src/security/shell-egress.ts).
    #[must_use]
    pub fn with_egress(mut self, judge: Arc<dyn EgressJudge>) -> Self {
        self.egress = Some(judge);
        self
    }

    /// `security.cliKubeconfigs`: the approved kubeconfig of each user.
    #[must_use]
    pub fn with_cli_kubeconfigs(mut self, approved: Vec<CliKubeconfig>) -> Self {
        self.kubeconfigs = approved;
        self
    }

    /// `withCliKubeconfig` laid over a run's options.
    fn kubeconfig(&self, ctx: &ToolContext, options: &mut ExecOptions) -> Result<(), ToolError> {
        with_cli_kubeconfig(
            &self.kubeconfigs,
            ctx,
            &mut options.env,
            &mut options.extra_read_only,
        )
        .map_err(ToolError::Failed)
    }

    /// [`Self::shell_egress`] for a command in a selected environment:
    /// `None` for SSH (`shellEgressFor` skips a `remoteTransport`).
    fn environment_egress(
        &self,
        environment: &crate::environment::ExecutionEnvironment,
        ctx: &ToolContext,
        options: &mut ExecOptions,
    ) -> Result<Option<EgressProxy>, ToolError> {
        if environment.backend == Backend::Ssh {
            return Ok(None);
        }
        self.shell_egress(ctx, options)
    }

    /// `prepareShellEgress` for a command on this host: `None` when the
    /// policy has nothing to do with it (no policy, or a sandboxed command
    /// without network); otherwise the running proxy, kept until the
    /// command ends, with its variables laid over the environment.
    ///
    /// Unsandboxed, the proxy is advice only (`advisory`), or the command is
    /// refused under `requireEnforcement`, as in Node. Under bwrap/firejail
    /// the command runs through the bridge launcher in a namespace whose only
    /// way out is the proxy's unix socket (`enforced`).
    fn shell_egress(
        &self,
        ctx: &ToolContext,
        options: &mut ExecOptions,
    ) -> Result<Option<EgressProxy>, ToolError> {
        let Some(judge) = &self.egress else {
            return Ok(None);
        };
        let mode = options.sandbox_mode;
        let runner = (mode != SandboxMode::Off)
            .then(super::sandbox::detect_runner)
            .flatten();
        if runner.is_some() && !options.allow_network {
            return Ok(None);
        }
        if runner.is_none() && judge.require_enforcement() {
            let mode = mode.as_str();
            let why = if mode == "off" {
                ""
            } else {
                ", no working runner"
            };
            return Err(ToolError::NotExecuted(format!(
                "The egress policy requires enforced network confinement (security.egressPolicy.requireEnforcement), but shell commands run without a process sandbox here (security.shellSandbox={mode}{why}), so their network cannot be confined. The command was not run."
            )));
        }
        let confined = runner.is_some();
        let launcher = match (&self.bridge_launcher, confined) {
            (Some(l), true) => Some(l.clone()),
            (None, true) => {
                return Err(ToolError::NotExecuted(
                    "A sandboxed shell command with network under the egress policy needs the egress proxy bridge, which this server does not run. The command was not run.".into(),
                ));
            }
            (_, false) => None,
        };
        if !confined {
            ADVISORY_WARNED.call_once(|| tracing::warn!(?mode, "Egress policy NOT enforced for shell commands: no process sandbox confines them, so the egress proxy is advice only (set security.shellSandbox to auto/required with bwrap or firejail installed)"));
        }
        let (judge, cctx) = (Arc::clone(judge), ctx.clone());
        let proxy_options = ProxyOptions {
            decide: Arc::new(move |t: &EgressTarget| {
                let denial = judge.refuses(&cctx, t)?;
                judge.report_as(
                    "shell-proxy",
                    &cctx,
                    ID,
                    &denial.host,
                    t.port,
                    t.scheme,
                    &denial.rule,
                );
                Some(denial)
            }),
            resolve: Arc::new(|name: String| Box::pin(octipus_models::ssrf::system_resolve(name))),
            is_private: octipus_models::ssrf::is_private_ip,
        };
        let handle =
            tokio::runtime::Handle::try_current().map_err(|e| ToolError::Failed(e.to_string()))?;
        let Some(launcher) = launcher else {
            let proxy = handle
                .block_on(egress_proxy::start(proxy_options))
                .map_err(|e| ToolError::Failed(e.to_string()))?;
            set_all(&mut options.env, proxy_env(&proxy.url));
            return Ok(Some(proxy));
        };
        let parent = shell_socket_parent();
        if let Some(parent) = &parent {
            STALE_CLEANED.call_once(|| {
                egress_proxy::clean_stale_sockets(
                    parent,
                    process_started(),
                    &egress_proxy::process_alive,
                );
            });
        } else if runner.is_some_and(|r| r.runner == super::sandbox::Runner::Firejail) {
            tracing::warn!(
                "Shell egress under firejail without XDG_RUNTIME_DIR: the proxy socket falls back to the temp directory, which firejail hides, so the command will have no network"
            );
        }
        // Not under the workspace root: another sandboxed command, which
        // mounts workspace folders, must not reach this command's proxy.
        let proxy = handle
            .block_on(egress_proxy::start_with_socket(
                proxy_options,
                parent.as_deref(),
            ))
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let Some(socket) = proxy.socket.clone() else {
            return Err(ToolError::Failed(
                "The egress proxy socket did not open".into(),
            ));
        };
        bridged(&launcher, &socket, options);
        Ok(Some(proxy))
    }
}

/// The run options of a command bridged to the proxy's socket: the
/// launcher before it, the bridge's variables, no network of its own, the
/// socket directory and the launcher mounted in.
fn bridged(launcher: &Path, socket: &egress_proxy::ProxySocket, options: &mut ExecOptions) {
    options.argv_prefix = super::bridge::bridged_prefix(launcher, &socket.path);
    set_all(
        &mut options.env,
        [
            (
                super::bridge::NO_PROXY_VAR.to_owned(),
                super::bridge::SANDBOX_LOOPBACK.to_owned(),
            ),
            (super::bridge::TOKEN_VAR.to_owned(), socket.token.clone()),
        ],
    );
    // The namespace keeps only loopback; the proxy is the way out.
    options.allow_network = false;
    options
        .extra_read_write
        .push(socket.dir.to_string_lossy().into_owned());
    options
        .extra_read_only
        .push(launcher.to_string_lossy().into_owned());
}

/// `shellSocketParent()`: `$XDG_RUNTIME_DIR/octipus-shell-egress`, a private
/// directory outside any workspace mount.
fn shell_socket_parent() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| std::path::PathBuf::from(d).join("octipus-shell-egress"))
}

/// When this process started (`Date.now() - process.uptime()`), from
/// `/proc/self`'s change time; now when unknown (nothing pid-less is
/// then old enough to remove).
fn process_started() -> std::time::SystemTime {
    std::fs::metadata("/proc/self")
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now())
}

/// `staleCleaned`: stale socket directories are removed once per process.
static STALE_CLEANED: std::sync::Once = std::sync::Once::new();

fn cancelled(ctx: &ToolContext) -> bool {
    ctx.cancelled
        .as_ref()
        .is_some_and(|c| c.load(Ordering::SeqCst))
}

/// The exit hook that keeps a background command's proxy, slot and entry
/// among the session's processes until it ends.
#[allow(clippy::unnecessary_wraps)] // the parameter's type
fn on_exit(
    proxy: Option<EgressProxy>,
    slot: Option<Slot>,
    tracked: crate::session_processes::Entry,
) -> Option<Box<dyn FnOnce() + Send>> {
    Some(Box::new(move || drop((proxy, slot, tracked))))
}

/// `advisoryWarned`: the unenforced-policy warning, once per process.
static ADVISORY_WARNED: std::sync::Once = std::sync::Once::new();

/// `proxyEnv(url)`: the proxy variables, `NO_PROXY` cleared so nothing
/// bypasses it.
fn proxy_env(url: &str) -> Vec<(String, String)> {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .map(|k| (k.to_owned(), url.to_owned()))
    .chain(["NO_PROXY", "no_proxy"].map(|k| (k.to_owned(), String::new())))
    .collect()
}

const ENV_DESC: &str = "Additional non-secret environment variables. Vault interpolation is prohibited in shell arguments, including env. Use a configured authenticated integration for credential-consuming operations.";
const USE_SHELL_DESC: &str = "Set true ONLY when the command genuinely needs shell features (pipes, redirects, $(), backticks). Audited. Default false.";
const NETWORK_DESC: &str = "Set true when the command needs the internet (npm install, pip install, git fetch/push, curl). Only has an effect when the process sandbox is enabled, where commands are network-isolated by default. Default false.";

fn handlers() -> Vec<Handler> {
    let h =
        |name, description, params: &[(&str, &str, &str, bool, Option<Value>)], action| Handler {
            name,
            description,
            parameters: parameter_schema(params),
            permission_action: action,
        };
    vec![
        h(
            "run",
            "Execute a shell command and return the output. Keep persistent files and Git worktrees inside the workspace, project, or configured additional workspace directories; these share host storage with filesystem tools. Other unmounted directories are read-only; /tmp is temporary per command. Simple commands are spawned directly with no shell. Set useShell:true if you need pipes, redirects, or command substitution (audited).",
            &[
                ("command", "string", "Shell command to execute", true, None),
                (
                    "cwd",
                    "string",
                    "Working directory for command execution",
                    false,
                    None,
                ),
                (
                    "timeout",
                    "number",
                    "Command timeout in milliseconds",
                    false,
                    Some(json!(30000)),
                ),
                ("env", "object", ENV_DESC, false, None),
                (
                    "useShell",
                    "boolean",
                    USE_SHELL_DESC,
                    false,
                    Some(json!(false)),
                ),
                (
                    "network",
                    "boolean",
                    NETWORK_DESC,
                    false,
                    Some(json!(false)),
                ),
            ],
            "execute",
        ),
        h(
            "run_background",
            "Execute a command in the background (detached), with the same persistent workspace/project/additional-directory access as run and filesystem tools. /tmp is temporary per command. Safe by default: simple commands are spawned with no shell. Set useShell:true only if you need pipes, redirects, or command substitution (audited).",
            &[
                ("command", "string", "Shell command to execute", true, None),
                ("cwd", "string", "Working directory", false, None),
                ("env", "object", ENV_DESC, false, None),
                (
                    "useShell",
                    "boolean",
                    USE_SHELL_DESC,
                    false,
                    Some(json!(false)),
                ),
                (
                    "network",
                    "boolean",
                    NETWORK_DESC,
                    false,
                    Some(json!(false)),
                ),
            ],
            "execute",
        ),
        h(
            "which",
            "Find the location of an executable",
            &[("name", "string", "Executable name", true, None)],
            "read",
        ),
        h(
            "env",
            "Get a specific environment variable by name. Bulk-listing is intentionally not supported — pass a name.",
            &[("name", "string", "Variable name to read", true, None)],
            "read",
        ),
    ]
}

impl ToolGroup for Shell {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    /// `resolvePermissionAction`: elevation first (DENY by default), then
    /// destruction, else `execute`.
    fn permission_action(&self, handler: &Handler, args: &Map<String, Value>) -> &'static str {
        match handler.name {
            "run" | "run_background" => args
                .get("command")
                .and_then(Value::as_str)
                .map_or("execute", permission_action),
            _ => handler.permission_action,
        }
    }

    /// `effectiveProfileCall`: `run`/`run_background` with the `cwd` they
    /// will execute in. An unresolvable `cwd` stays as given (no profile
    /// matches it, so the call asks).
    fn profile_args(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Map<String, Value> {
        let mut args = args.clone();
        if matches!(name, "run" | "run_background")
            && let Ok(cwd) = resolve_shell_cwd(args.get("cwd"), ctx, &self.config.workspace)
        {
            args.insert("cwd".into(), json!(cwd));
        }
        args
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "run" => self.run_command(args, ctx),
            "run_background" => self.run_background(args, ctx),
            "which" => self.which(args, ctx),
            "env" => self.env(args, ctx),
            _ => Ok(json!({ "error": format!("Tool 'shell__{name}' not found") })),
        }
    }
}

/// `resolveShellCwd(requested, context)` without an execution environment:
/// inside the workspace root, an allowed extra or the dev-mode project; a
/// relative one from the project, else the workspace root. Without a project
/// the session folder comes first once it exists, as for the file tools.
///
/// # Errors
/// A non-string `cwd` or one outside the workspace (`NotExecuted`), or a
/// context without a real user.
pub fn resolve_shell_cwd(
    requested: Option<&Value>,
    ctx: &ToolContext,
    config: &WorkspaceConfig,
) -> Result<String, ToolError> {
    let in_session = match requested {
        None | Some(Value::Null | Value::String(_)) => {
            session_cwd(requested.and_then(Value::as_str), ctx, config).map(Value::String)
        }
        Some(_) => None,
    };
    let requested = in_session.as_ref().or(requested);
    if let Some(cwd) = resolve_environment_cwd(requested, ctx)? {
        return Ok(cwd);
    }
    let fs = WorkspaceFs::for_agent(config, ctx).map_err(ToolError::Failed)?;
    let project = ctx
        .project_path
        .as_deref()
        .filter(|p| !p.is_empty() && !fs.is_space)
        .map(|p| crate::paths::resolve(&[p]));
    let base = project.unwrap_or_else(|| fs.root.clone());
    let requested = match requested {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(ToolError::NotExecuted("cwd must be a string".into())),
    };
    let target = match requested.filter(|r| !r.is_empty()) {
        Some(r) if r.starts_with('/') => r.to_owned(),
        Some(r) => crate::paths::resolve(&[&base, r]),
        None => base,
    };
    fs.resolve(&target).map_err(|_| {
        ToolError::NotExecuted(format!(
            "cwd '{}' is outside the workspace; run the command from the workspace or the project",
            requested.unwrap_or("undefined")
        ))
    })
}

fn home() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::home_dir().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// `spaceRunOptions(env, home)`: a space run's tool home replaces the host
/// identity; a personal run sees the host's git configuration read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceRunOptions {
    pub env: Option<Env>,
    pub unset_env: Vec<String>,
    pub extra_read_write: Vec<String>,
    pub extra_read_only: Option<Vec<String>>,
}

#[must_use]
pub fn space_run_options(env: Option<Env>, tool_home: Option<&ToolHome>) -> SpaceRunOptions {
    match tool_home {
        None => SpaceRunOptions {
            env,
            extra_read_only: Some(vec![
                crate::paths::resolve(&[&home(), ".gitconfig"]),
                crate::paths::resolve(&[&home(), ".config/git/config"]),
            ]),
            ..SpaceRunOptions::default()
        },
        Some(h) => SpaceRunOptions {
            env: Some(with_tool_home(env.unwrap_or_default(), h)),
            unset_env: crate::environment::HOST_IDENTITY_ENV
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            extra_read_write: vec![h.dir.to_string_lossy().into_owned()],
            extra_read_only: None,
        },
    }
}

/// `personalBuildCaches()`: writable Gradle/Android/Maven state and the
/// Robolectric lock file, never the whole home.
///
/// # Errors
/// A cache that resolves to the home or an ancestor, a symlinked lock, or
/// a filesystem error.
pub fn personal_build_caches() -> Result<(Vec<String>, Env), String> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let home = std::fs::canonicalize(home())
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let mut paths = Vec::new();
    for name in [".gradle", ".android", ".m2/repository"] {
        let path = crate::paths::resolve(&[&home, name]);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        let target = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
        if crate::paths::is_inside(&target.to_string_lossy(), &home) {
            return Err(format!(
                "Build cache {path} must not resolve to the home directory or an ancestor"
            ));
        }
        paths.push(path);
    }
    let lock = crate::paths::resolve(&[&home, ".robolectric-download-lock"]);
    match std::fs::symlink_metadata(&lock) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err("Robolectric lock file must not be a symlink".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&lock)
        .map_err(|e| e.to_string())?;
    paths.push(lock);
    let env = vec![
        ("GRADLE_USER_HOME".to_owned(), paths[0].clone()),
        ("ANDROID_USER_HOME".to_owned(), paths[1].clone()),
    ];
    Ok((paths, env))
}

/// `browserRuntimeDiagnostic(stderr)`: why Playwright could not find its
/// browser, without downloading another.
#[must_use]
pub fn browser_runtime_diagnostic(stderr: &str) -> Option<&'static str> {
    const MARK: &str = "Executable doesn't exist at ";
    let start = stderr.find(MARK)? + MARK.len();
    let rest = &stderr[start..];
    let line = &rest[..rest.find(['\r', '\n']).unwrap_or(rest.len())];
    let expected = js::trim(line);
    if expected.is_empty() || !expected.starts_with('/') {
        return None;
    }
    let cache = super::browser_runtime_paths().into_iter().find(|root| {
        let rel = crate::paths::relative(root, expected);
        !rel.is_empty() && !rel.starts_with("..") && !rel.starts_with('/')
    });
    let Some(cache) = cache else {
        return Some(
            "Browser executable is outside the shared cache. Configure a server-side absolute PLAYWRIGHT_BROWSERS_PATH and provision the required revision there once.",
        );
    };
    Some(if Path::new(expected).exists() {
        "The required browser executable exists on the host but the job could not access it. Check sandbox cache mounts and executable permissions; do not download another copy."
    } else if !Path::new(&cache).exists() {
        "The shared browser cache is absent on the host. Configure and provision it once before retrying the job."
    } else {
        "The shared browser cache exists, but this project requires a browser revision that is missing on the host. Provision that compatible revision once through operator maintenance; no per-job download was attempted."
    })
}

use octipus_models::js;

/// `String(value)` for an `env` entry (JavaScript spreads whatever it got).
fn env_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    env_value(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        other => js::stringify(other),
    }
}

fn args_env(args: &Map<String, Value>) -> Option<Env> {
    match args.get("env") {
        Some(Value::Object(m)) => Some(m.iter().map(|(k, v)| (k.clone(), env_value(v))).collect()),
        _ => None,
    }
}

/// `shellRunOptions(context, env, home, cwd)` + `withHostServices` on this
/// host: the workspace's persistent roots writable; a personal run also gets
/// the personal build caches, the host git configuration and SSH agent, a
/// space run (`tool_home`) only the space's roots and its own tool home.
///
/// # Errors
/// A context without a real user, an unusable root, cache or cwd.
pub fn shell_run_options(
    config: &ShellConfig,
    ctx: &ToolContext,
    env: Option<Env>,
    tool_home: Option<&ToolHome>,
    cwd: Option<&str>,
) -> Result<ExecOptions, ToolError> {
    run_options(config, ctx, env, tool_home, cwd, true)
}

/// `withHostServices(undefined, …)`'s browser mounts and
/// `PLAYWRIGHT_BROWSERS_PATH`, when `apply`.
fn browser_runtime(
    env: Env,
    extra_read_only: Vec<String>,
    apply: bool,
) -> Result<(Env, Vec<String>), ToolError> {
    if !apply {
        return Ok((env, extra_read_only));
    }
    let shaped = with_host_services(
        None,
        SandboxOptions {
            env: Some(env.into_iter().collect()),
            extra_read_only: Some(extra_read_only),
            ..SandboxOptions::default()
        },
    )
    .map_err(|e| ToolError::Failed(e.to_string()))?;
    Ok((
        shaped.env.unwrap_or_default().into_iter().collect(),
        shaped.extra_read_only.unwrap_or_default(),
    ))
}

/// `shellRunOptions`, with `withHostServices` applied for a run and not for
/// an environment probe (`which`, `env`).
fn run_options(
    config: &ShellConfig,
    ctx: &ToolContext,
    env: Option<Env>,
    tool_home: Option<&ToolHome>,
    cwd: Option<&str>,
    host_services: bool,
) -> Result<ExecOptions, ToolError> {
    let runtime = ctx.environment.as_ref().map(environment_shell_options);
    if let (Some(environment), Some(runtime)) = (&ctx.environment, &runtime)
        && environment.backend == Backend::Ssh
    {
        let (env, extra_read_only) =
            browser_runtime(env.unwrap_or_default(), Vec::new(), host_services)?;
        return Ok(ExecOptions {
            env,
            extra_read_only,
            allowed_cwd_roots: Some(environment.roots.clone()),
            ..runtime.clone()
        });
    }
    let fs = WorkspaceFs::for_agent(&config.workspace, ctx).map_err(ToolError::Failed)?;
    fs.ensure_root()
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let space = space_run_options(env, tool_home);
    let roots = fs.persistent_roots();
    let isolated = ctx.environment.as_ref().is_some_and(|e| !e.host_identity);
    let (cache_paths, cache_env) = if fs.is_space || isolated {
        (Vec::new(), Env::new())
    } else {
        personal_build_caches().map_err(ToolError::Failed)?
    };
    let mut merged = cache_env;
    set_all(&mut merged, space.env.unwrap_or_default());
    let mut extra_read_write = roots.clone();
    let mut extra_read_only = space.extra_read_only.unwrap_or_default();
    if let Some(runtime) = &runtime {
        set_all(&mut merged, runtime.env.iter().cloned());
        extra_read_write.extend(runtime.extra_read_write.iter().cloned());
        extra_read_only.extend(runtime.extra_read_only.iter().cloned());
    }
    // `laneEnv(context.metadata)` last, as Node (#44).
    set_all(&mut merged, super::lane_env_of(&ctx.agent_id));
    extra_read_write.extend(space.extra_read_write);
    extra_read_write.extend(cache_paths);
    let mut allowed = roots;
    if let Some(cwd) = cwd {
        allowed.push(
            fs.resolve(cwd)
                .map_err(|_| ToolError::Failed(fs.refusal_message(cwd)))?,
        );
    }
    let (env, extra_read_only) = browser_runtime(merged, extra_read_only, host_services)?;
    let base = runtime.unwrap_or(ExecOptions {
        sandbox_mode: config.sandbox_mode,
        allow_host_ssh_agent: Some(true),
        ..ExecOptions::default()
    });
    Ok(ExecOptions {
        env,
        allow_host_ssh_agent: Some(!fs.is_space && base.allow_host_ssh_agent == Some(true)),
        ssh_agent_enabled: config.ssh_agent,
        unset_env: space.unset_env,
        extra_read_write,
        extra_read_only,
        allowed_cwd_roots: Some(allowed),
        cli_runtimes: approved_cli_runtimes(&config.cli_runtimes),
        ..base
    })
}

impl Shell {
    fn command(
        args: &Map<String, Value>,
        refusal: fn(String) -> ToolError,
    ) -> Result<&str, ToolError> {
        args.get("command")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| {
                refusal(
                    "Missing required parameter \"command\". The tool call arguments may have been truncated or malformed."
                        .into(),
                )
            })
    }

    fn run_command(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let requested = Self::command(args, ToolError::NotExecuted)?;
        self.refuse_unported(ctx)?;
        let cwd = resolve_shell_cwd(args.get("cwd"), ctx, &self.config.workspace)?;
        let command = &self.profile_command(requested, args, &cwd, ctx, "run")?;
        let timeout = effective_shell_timeout(args.get("timeout"), pipeline_metadata(ctx).as_ref());
        let unsafe_shell = args.get("useShell") == Some(&Value::Bool(true));
        validate_command(command, ctx.account_authority)?;
        if let Some(elevated) = match_elevated_command(command) {
            tracing::warn!(
                ?elevated,
                "Elevated command detected — requires elevated permission"
            );
        }
        tracing::info!(
            cwd,
            unsafe_shell,
            agent_id = ctx.agent_id,
            role = ctx.role,
            "Shell command executing"
        );
        let home = tool_home(ctx)?;
        let mut options =
            shell_run_options(&self.config, ctx, args_env(args), home.as_ref(), Some(&cwd))?;
        options.timeout = Some(timer_duration(timeout));
        options.unsafe_shell = unsafe_shell;
        self.kubeconfig(ctx, &mut options)?;
        // Waited for outside the command's own time limit.
        let _slot = self
            .config
            .heavy_slot(command, &cwd, ctx.environment.as_ref(), &|| cancelled(ctx))?;
        // The environment's `network` wins over the call's (`...shellRunOptions`).
        let result = if let Some(environment) = &ctx.environment {
            // A local (host or sandbox) environment runs on this machine, so the
            // egress policy holds its network as for any host command; an SSH
            // command runs elsewhere (Node's `remoteTransport`).
            let _proxy = self.environment_egress(environment, ctx, &mut options)?;
            exec_in_environment(
                environment,
                ID,
                command,
                &cwd,
                options,
                ctx.account_authority,
            )?
        } else {
            options.allow_network = args.get("network") == Some(&Value::Bool(true));
            let _proxy = self.shell_egress(ctx, &mut options)?;
            exec::exec(command, &cwd, &options)?
        };
        let mut out = shape(command, requested, timeout, &result, ctx)?;
        self.name_session_cwd(&mut out, args, ctx, &cwd);
        Ok(out)
    }

    /// Tells the model that its command started in the session folder.
    fn name_session_cwd(
        &self,
        out: &mut Value,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        cwd: &str,
    ) {
        let requested = args.get("cwd").and_then(Value::as_str);
        if session_cwd(requested, ctx, &self.config.workspace).is_some() {
            out["cwd"] = json!(cwd);
        }
    }

    fn run_background(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let requested = Self::command(args, ToolError::Failed)?;
        self.refuse_unported(ctx)?;
        let cwd = resolve_shell_cwd(args.get("cwd"), ctx, &self.config.workspace)?;
        let command = &self.profile_command(requested, args, &cwd, ctx, "run_background")?;
        validate_command(command, ctx.account_authority)?;
        tracing::info!(
            cwd,
            background = true,
            agent_id = ctx.agent_id,
            "Shell background command spawning"
        );
        let home = tool_home(ctx)?;
        let mut options =
            shell_run_options(&self.config, ctx, args_env(args), home.as_ref(), Some(&cwd))?;
        options.unsafe_shell = args.get("useShell") == Some(&Value::Bool(true));
        self.kubeconfig(ctx, &mut options)?;
        let slot = self
            .config
            .heavy_slot(command, &cwd, ctx.environment.as_ref(), &|| cancelled(ctx))?;
        // Known to the session, so that settling it can stop the command.
        let (key, tracked) = crate::session_processes::starting(
            &ctx.session_id,
            redacted_command(command),
            ctx.environment
                .as_ref()
                .is_some_and(|e| e.backend == crate::environment::Backend::Ssh),
        );
        let pid = if let Some(environment) = &ctx.environment {
            let proxy = self.environment_egress(environment, ctx, &mut options)?;
            spawn_in_environment(
                environment,
                ID,
                command,
                &cwd,
                options,
                ctx.account_authority,
                on_exit(proxy, slot, tracked),
            )?
        } else {
            options.allow_network = args.get("network") == Some(&Value::Bool(true));
            // The proxy lives as long as the background process.
            let proxy = self.shell_egress(ctx, &mut options)?;
            exec::spawn_background(command, &cwd, &options, on_exit(proxy, slot, tracked))?
        };
        crate::session_processes::started(key, pid);
        let mut out = json!({ "pid": pid, "command": command, "status": "running" });
        if let (Some(o), Some(r)) = (out.as_object_mut(), rewrite_fields(requested, command)) {
            o.extend(r);
        }
        self.name_session_cwd(&mut out, args, ctx, &cwd);
        Ok(out)
    }
}

/// `setTimeout`'s delay: at least 1 ms, and a delay past 2^31-1 ms fires
/// after 1 ms.
fn timer_duration(ms: f64) -> std::time::Duration {
    let ms = if (1.0..=2_147_483_647.0).contains(&ms) {
        ms.trunc()
    } else {
        1.0
    };
    std::time::Duration::from_secs_f64(ms / 1000.0)
}

/// The `run` result: the process outcome, a browser-runtime diagnostic and
/// the exit code's interpretation (a killed command is an error, with which
/// kill and the budget it had).
/// `metadata.pipelineId` for `effectiveShellTimeout`'s pipeline floor.
fn pipeline_metadata(ctx: &ToolContext) -> Option<Map<String, Value>> {
    let id = ctx.pipeline_id.as_ref()?;
    let mut m = Map::new();
    m.insert("pipelineId".into(), json!(id));
    Some(m)
}

/// The disclosure of an executed run-profile rewrite (redacted, for the model).
fn rewrite_fields(requested: &str, command: &str) -> Option<Map<String, Value>> {
    if command == requested {
        return None;
    }
    let reason = if command.starts_with("ssh ") {
        "Anchored to the explicitly approved Compose file"
    } else {
        "Execute the approved verification command without its fallback comment"
    };
    let mut m = Map::new();
    m.insert(
        "requestedCommand".into(),
        json!(redacted_command(requested)),
    );
    m.insert("executedCommand".into(), json!(redacted_command(command)));
    m.insert("rewriteReason".into(), json!(reason));
    Some(m)
}

fn shape(
    command: &str,
    requested: &str,
    timeout: f64,
    r: &ShellExecResult,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    if r.aborted {
        return Err(if r.not_executed {
            ToolError::NotExecuted("Shell command cancelled before execution".into())
        } else {
            ToolError::Failed("Shell command cancelled".into())
        });
    }
    let (outcome, semantic) = match r.exit_code {
        Some(code) if !r.killed => {
            let i = super::interpret_exit(command, i64::from(code), &r.stderr);
            (i.outcome, i.semantic.map(str::to_owned))
        }
        _ => (
            "error",
            r.timed_out
                .then(|| format!("timed_out_after_{}ms", js::number_to_string(timeout))),
        ),
    };
    if outcome == "expected_nonzero" && semantic.as_deref() == Some("no_match") {
        tracing::info!(exit_code = ?r.exit_code, agent_id = ctx.agent_id, "Shell search completed with no matches");
    }
    if outcome == "error" {
        let snippet: String = r.stderr.chars().take(200).collect();
        tracing::warn!(exit_code = ?r.exit_code, killed = r.killed, timed_out = r.timed_out, signal = ?r.signal, stderr_snippet = %snippet, agent_id = ctx.agent_id, "Shell command failed");
    }
    let mut out = json!({
        "stdout": &r.stdout, "stderr": &r.stderr, "exitCode": r.exit_code, "killed": r.killed,
        "timedOut": r.timed_out, "aborted": r.aborted, "signal": r.signal,
    });
    if let (Some(o), Some(f)) = (out.as_object_mut(), rewrite_fields(requested, command)) {
        o.extend(f);
    }
    if let Some(d) = browser_runtime_diagnostic(&r.stderr) {
        out["environmentDiagnostic"] = json!(d);
    }
    out["outcome"] = json!(outcome);
    if let Some(s) = semantic {
        out["semantic"] = json!(s);
    }
    Ok(out)
}

/// `toolHomeFor(context)`: a space's tool home, else the environment's
/// private home.
pub(crate) fn tool_home(ctx: &ToolContext) -> Result<Option<ToolHome>, ToolError> {
    if let Some(space) = &ctx.space {
        return crate::environment::open_space_tool_home(space).map(Some);
    }
    match &ctx.environment {
        Some(environment) => environment_tool_home(environment),
        None => Ok(None),
    }
}

impl Shell {
    /// A probe in the selected environment's first root, with its run
    /// options but without its vault bindings (`shellOperationsFor().exec`).
    fn probe(
        &self,
        ctx: &ToolContext,
        environment: &crate::environment::ExecutionEnvironment,
        command: &str,
        unsafe_shell: bool,
    ) -> Result<ShellExecResult, ToolError> {
        let home = tool_home(ctx)?;
        let mut options = run_options(&self.config, ctx, None, home.as_ref(), None, false)?;
        options.unsafe_shell = unsafe_shell;
        options.timeout = Some(std::time::Duration::from_secs(15));
        let root = environment.roots.first().map_or("", String::as_str);
        environment_exec(environment, command, root, &options, ctx.account_authority)
    }

    fn which(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let name = match args.get("name") {
            Some(v) => env_value(v),
            None => "undefined".into(),
        };
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !valid {
            return Err(ToolError::Failed(format!(
                "Invalid executable name: {name}"
            )));
        }
        if let Some(environment) = &ctx.environment {
            let r = self.probe(ctx, environment, &format!("command -v '{name}'"), true)?;
            let path = (r.exit_code == Some(0)).then(|| js::trim(&r.stdout).to_owned());
            return Ok(
                json!({ "executable": name, "path": path, "environmentId": environment.id }),
            );
        }
        Ok(json!({ "executable": name, "path": exec::which(&name) }))
    }

    fn env(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let Some(name) = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            return Err(ToolError::Failed(
                "env requires a \"name\" parameter — bulk env dump is not exposed.".into(),
            ));
        };
        // A withheld credential must not look like an unset variable.
        if crate::git::is_sensitive_env_name(name) {
            let mut out = Map::new();
            out.insert(name.to_owned(), Value::Null);
            out.insert("redacted".into(), json!(true));
            out.insert("reason".into(), json!("looks like a credential — withheld"));
            return Ok(Value::Object(out));
        }
        if let Some(environment) = &ctx.environment {
            let valid = name.bytes().enumerate().all(|(i, b)| {
                b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
            });
            if !valid {
                return Err(ToolError::NotExecuted("Choose one variable name".into()));
            }
            let mut out = Map::new();
            if environment.credentials.iter().any(|c| c.variable == name) {
                out.insert(name.to_owned(), Value::Null);
                out.insert("redacted".into(), json!(true));
                out.insert("reason".into(), json!("bound credential — withheld"));
                return Ok(Value::Object(out));
            }
            // Node runs `node -e` there; printenv answers the same without a JS runtime.
            let r = self.probe(ctx, environment, &format!("printenv {name}"), false)?;
            let value = match r.exit_code {
                Some(0) => {
                    Value::String(r.stdout.strip_suffix('\n').unwrap_or(&r.stdout).to_owned())
                }
                Some(1) => Value::Null,
                _ => {
                    return Err(ToolError::Failed(
                        "Could not inspect the selected runtime variable".into(),
                    ));
                }
            };
            out.insert(name.to_owned(), value);
            return Ok(Value::Object(out));
        }
        let value = exec::get_env(Some(name))
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v);
        let mut out = Map::new();
        out.insert(name.to_owned(), value.map_or(Value::Null, Value::String));
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known issue #92: a build that must not start is refused before it runs,
    /// also once its run was cancelled, and a background one keeps its slot
    /// until it ends. Other commands are not affected.
    #[tokio::test]
    async fn builds_wait_for_room_and_hold_their_slot_issue92() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            ..ToolContext::default()
        };
        let shell = |heavy: HeavyLimits| {
            Shell::new(ShellConfig {
                workspace: WorkspaceConfig {
                    root_path: root.path().to_string_lossy().into_owned(),
                    additional_paths: Vec::new(),
                    session_folders: false,
                },
                sandbox_mode: SandboxMode::Off,
                ssh_agent: false,
                cli_runtimes: Vec::new(),
                heavy,
            })
        };
        let args = |command: &str| {
            let mut m = Map::new();
            m.insert("command".into(), json!(command));
            m
        };
        let one = HeavyLimits {
            max: 1,
            dir: root.path().join("slots"),
            ..HeavyLimits::default()
        };
        let cwd = resolve_shell_cwd(None, &ctx, &shell(one.clone()).config.workspace).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let make = Path::new(&cwd).join("make");
        std::fs::write(&make, "#!/bin/sh\ntouch built\nsleep 1\n").unwrap();
        std::fs::set_permissions(&make, std::fs::Permissions::from_mode(0o755)).unwrap();
        let built = Path::new(&cwd).join("built");

        let full = shell(HeavyLimits {
            min_free_disk_mb: u64::MAX,
            ..HeavyLimits::default()
        });
        for run in [Shell::run_command, Shell::run_background] {
            let err = run(&full, &args("./make"), &ctx).unwrap_err();
            assert!(matches!(&err, ToolError::NotExecuted(m) if m.contains("disk space")));
        }
        assert!(full.run_command(&args("echo ok"), &ctx).is_ok());

        let mut stopped = ctx.clone();
        drop(crate::middleware::CallGuard::new(&mut stopped));
        let s = shell(one.clone());
        let err = s.run_command(&args("./make"), &stopped).unwrap_err();
        assert!(err.message().contains("cancelled"), "{}", err.message());
        assert!(!built.exists());

        s.run_background(&args("./make"), &ctx).unwrap();
        assert!(one_is_taken(&one));
        // Waits for the background build, then runs.
        s.run_command(&args("./make"), &ctx).unwrap();
        assert!(built.exists() && !one_is_taken(&one));
    }

    /// Is the only slot of `limits` held?
    fn one_is_taken(limits: &HeavyLimits) -> bool {
        let slot = std::fs::File::open(limits.dir.join("slot-0")).unwrap();
        rustix::fs::flock(&slot, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err()
    }

    #[test]
    fn permission_action_follows_the_command() {
        let s = Shell::new(ShellConfig {
            workspace: WorkspaceConfig {
                root_path: String::new(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        });
        let run = &s.handlers()[0];
        let a = |c: &str| {
            let mut m = Map::new();
            m.insert("command".into(), json!(c));
            s.permission_action(run, &m)
        };
        assert_eq!(a("ls"), "execute");
        assert_eq!(a("sudo ls"), "execute_elevated");
        assert_eq!(a("rm -rf build"), "execute_destructive");
        assert_eq!(s.permission_action(&s.handlers()[2], &Map::new()), "read");
    }

    #[test]
    fn personal_runs_mount_git_config_read_only_space_runs_get_their_home() {
        // src/tools/shell/git-identity.test.ts
        let personal = space_run_options(None, None);
        assert_eq!(
            personal.extra_read_only.unwrap(),
            [
                crate::paths::resolve(&[&home(), ".gitconfig"]),
                crate::paths::resolve(&[&home(), ".config/git/config"])
            ]
        );
        let space = crate::environment::create_space_tool_home(
            "0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b",
            None,
            None,
        )
        .unwrap();
        let shared = space_run_options(Some(Vec::new()), Some(&space));
        assert!(shared.extra_read_only.is_none());
        let env = shared.env.unwrap();
        assert!(
            env.iter()
                .any(|(k, v)| k == "HOME" && *v == space.dir.to_string_lossy())
        );
        assert!(shared.unset_env.iter().any(|k| k == "GH_TOKEN"));
    }

    #[test]
    fn a_space_turn_runs_in_the_space_with_its_own_home_and_an_unresolved_one_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let s = Shell::new(ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        });
        let space = "0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b";
        let mut ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            in_space: true,
            workspace_id: Some(space.into()),
            ..ToolContext::default()
        };
        let mut args = Map::new();
        args.insert("command".into(), json!("sh -c 'pwd; echo $HOME'"));
        args.insert("useShell".into(), json!(true));
        let refused = s.run_command(&args, &ctx).unwrap_err();
        assert!(matches!(refused, ToolError::NotExecuted(_)), "{refused:?}");
        ctx.space = Some(crate::environment::SpaceRun {
            workspace_id: space.into(),
            ..Default::default()
        });
        let out = s.run_command(&args, &ctx).unwrap();
        assert_eq!(out["exitCode"], 0, "{out}");
        let stdout = out["stdout"].as_str().unwrap();
        let mut lines = stdout.lines();
        let files = root.path().join(format!("spaces/{space}/files"));
        assert_eq!(
            lines.next().unwrap(),
            std::fs::canonicalize(&files).unwrap().to_string_lossy()
        );
        let home = lines.next().unwrap();
        assert!(home.contains("octipus-space-home-"), "{stdout}");
        // The tool home is removed when the run ends.
        assert!(!std::path::Path::new(home).exists());
    }

    /// `profileCommand`: a stage command runs under its run permission
    /// profile; without the lookups a stage is refused, an approved
    /// verification variant executes as the approved command and an SSH
    /// Compose shorthand needs a current approval.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_pipeline_stage_command_goes_through_its_run_profile() {
        struct Fixed(Option<PermissionProfile>, bool, String);
        impl RunProfiles for Fixed {
            fn profile(&self, _: &ToolContext) -> Option<PermissionProfile> {
                self.0.clone()
            }
            fn approved_with_flow_consent(&self, _: &ToolContext, call: &Call) -> bool {
                assert_eq!(call.args.as_ref().unwrap()["cwd"], json!(self.2));
                self.1
            }
        }
        let root = tempfile::tempdir().unwrap();
        let config = ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        };
        let ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            pipeline_id: Some("p".into()),
            ..ToolContext::default()
        };
        // The stage cwd as the shell resolves it (the user\'s workspace files).
        let repo = resolve_shell_cwd(None, &ctx, &config.workspace).unwrap();
        let health = "curl --fail --silent --max-time 2 http://127.0.0.1:9/api/health";
        let ssh = "ssh root@192.168.1.156 'cd /opt/stacks/app && docker compose ps'";
        let profile = PermissionProfile::parse(&json!({ "repoPath": repo,
            "commands": [health, "ssh root@192.168.1.156 'docker compose -f /opt/stacks/app/compose.yaml ps'"] }));
        let mut args = Map::new();
        args.insert(
            "command".into(),
            json!(format!("{health}\n# octipus-fallback: approved GET")),
        );
        let refused = Shell::new(config.clone())
            .run_command(&args, &ctx)
            .unwrap_err();
        assert!(
            refused
                .message()
                .starts_with("Pipeline-stage shell commands"),
            "{refused:?}"
        );

        let s = Shell::new(config.clone()).with_run_profiles(Arc::new(Fixed(
            profile.clone(),
            false,
            repo.clone(),
        )));
        let requested = args["command"].as_str().unwrap();
        assert_eq!(
            s.profile_command(requested, &args, &repo, &ctx, "run")
                .unwrap(),
            health
        );
        // Executed as the approved command, disclosed with the request.
        let out = s.run_command(&args, &ctx).unwrap();
        assert_eq!(out["executedCommand"], json!(health), "{out}");
        assert_eq!(out["requestedCommand"], json!(requested));
        assert_eq!(
            out["rewriteReason"],
            json!("Execute the approved verification command without its fallback comment")
        );
        let mut ssh_args = args.clone();
        ssh_args.insert("command".into(), json!(ssh));
        // The shorthand is anchored to the approved file ...
        assert_eq!(
            s.profile_command(ssh, &ssh_args, &repo, &ctx, "run")
                .unwrap(),
            "ssh root@192.168.1.156 'docker compose -f /opt/stacks/app/compose.yaml ps'"
        );
        // ... and without that profile needs a current approval.
        let bare = Shell::new(config.clone()).with_run_profiles(Arc::new(Fixed(
            None,
            false,
            repo.clone(),
        )));
        let err = bare
            .profile_command(ssh, &ssh_args, &repo, &ctx, "run")
            .unwrap_err();
        assert!(
            matches!(err, ToolError::NotExecuted(ref m) if m.starts_with("The current approved Compose anchor is unavailable")),
            "{err:?}"
        );
        let granted =
            Shell::new(config.clone()).with_run_profiles(Arc::new(Fixed(None, true, repo.clone())));
        assert_eq!(
            granted
                .profile_command(ssh, &ssh_args, &repo, &ctx, "run")
                .unwrap(),
            ssh
        );
        for source in ["approval:1", "execution-environment:e"] {
            let approved = ToolContext {
                authorization_source: Some(source.into()),
                ..ctx.clone()
            };
            assert_eq!(
                bare.profile_command(ssh, &ssh_args, &repo, &approved, "run")
                    .unwrap(),
                ssh
            );
        }
        // An execution-environment authorization runs the request as asked.
        let env = ToolContext {
            authorization_source: Some("execution-environment:e".into()),
            ..ctx.clone()
        };
        assert_eq!(
            s.profile_command(requested, &args, &repo, &env, "run")
                .unwrap(),
            requested
        );
        // Outside a pipeline nothing is rewritten.
        let personal = ToolContext {
            pipeline_id: None,
            ..ctx
        };
        assert_eq!(
            s.profile_command(requested, &args, &repo, &personal, "run")
                .unwrap(),
            requested
        );
    }

    /// `prepareShellEgress` without a sandbox: the command gets the proxy's
    /// variables (advisory), the proxy refuses and audits a denied host as
    /// `shell-proxy`, and `requireEnforcement` refuses before anything runs.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn an_unsandboxed_command_gets_the_egress_proxy_or_is_refused_under_enforcement() {
        use crate::egress_policy::{EgressPolicy, PolicyJudge};
        use std::sync::Mutex;
        struct Recorder(Mutex<Vec<String>>, PolicyJudge);
        impl EgressJudge for Recorder {
            fn refuses(&self, ctx: &ToolContext, t: &EgressTarget) -> Option<crate::git::Denial> {
                self.1.refuses(ctx, t)
            }
            fn require_enforcement(&self) -> bool {
                self.1.require_enforcement()
            }
            #[allow(clippy::too_many_arguments)]
            fn report_as(
                &self,
                path: &'static str,
                _: &ToolContext,
                tool: &str,
                host: &str,
                _: u32,
                _: &str,
                _: &str,
            ) {
                self.0.lock().unwrap().push(format!("{path} {tool} {host}"));
            }
        }
        let judge_for = |require: bool| {
            let policy: EgressPolicy = serde_json::from_value(json!({
                "requireEnforcement": require,
                "rules": [{ "action": "deny", "host": "denied.example" }],
            }))
            .unwrap();
            Arc::new(Recorder(
                Mutex::new(Vec::new()),
                PolicyJudge::active(policy, "shell", "shell", None)
                    .unwrap()
                    .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()]))),
            ))
        };
        let root = tempfile::tempdir().unwrap();
        let config = ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        };
        let ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            ..ToolContext::default()
        };
        let mut args = Map::new();
        args.insert(
            "command".into(),
            json!("sh -c 'echo \"$HTTPS_PROXY [$NO_PROXY]\"'"),
        );
        args.insert("useShell".into(), json!(true));

        let advisory = judge_for(false);
        let shell = Arc::new(Shell::new(config.clone()).with_egress(advisory.clone()));
        let (s, a, c) = (Arc::clone(&shell), args.clone(), ctx.clone());
        let out = tokio::task::spawn_blocking(move || s.run_command(&a, &c))
            .await
            .unwrap()
            .unwrap();
        let line = out["stdout"].as_str().unwrap().trim().to_owned();
        assert!(
            line.starts_with("http://127.0.0.1:") && line.ends_with(" []"),
            "{out}"
        );

        let (s, c) = (Arc::clone(&shell), ctx.clone());
        let (proxy, env) = tokio::task::spawn_blocking(move || {
            let mut options = ExecOptions::default();
            let proxy = s.shell_egress(&c, &mut options).unwrap().unwrap();
            (proxy, options.env)
        })
        .await
        .unwrap();
        assert_eq!(env, proxy_env(&proxy.url));
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(&proxy.url).unwrap())
            .build()
            .unwrap();
        let res = client.get("http://denied.example/").send().await.unwrap();
        assert_eq!(res.status().as_u16(), 403);
        assert!(
            res.headers()
                .contains_key(crate::egress_proxy::EGRESS_REFUSED_HEADER)
        );
        assert_eq!(
            *advisory.0.lock().unwrap(),
            ["shell-proxy shell denied.example"]
        );

        let enforced = Arc::new(Shell::new(config).with_egress(judge_for(true)));
        let (s, a, c) = (enforced, args, ctx);
        let refused = tokio::task::spawn_blocking(move || s.run_command(&a, &c))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            refused,
            ToolError::NotExecuted("The egress policy requires enforced network confinement (security.egressPolicy.requireEnforcement), but shell commands run without a process sandbox here (security.shellSandbox=off), so their network cannot be confined. The command was not run.".into())
        );
    }

    /// Review finding (C1bc): a command in a selected local (host-backend)
    /// environment is held by the egress policy like any host command, in
    /// the foreground and in the background; `requireEnforcement` refuses
    /// both before anything runs (Node's `LocalShellOperations`, which only
    /// skips the SSH `remoteTransport`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_environment_command_is_held_by_the_egress_policy() {
        use crate::egress_policy::{EgressPolicy, PolicyJudge};
        use crate::environment::ExecutionEnvironment;
        let judge = |require: bool| -> Arc<dyn EgressJudge> {
            let policy: EgressPolicy = serde_json::from_value(json!({
                "requireEnforcement": require,
                "rules": [{ "action": "deny", "host": "denied.example" }],
            }))
            .unwrap();
            Arc::new(PolicyJudge::active(policy, "shell", "shell", None).unwrap())
        };
        let root = tempfile::tempdir().unwrap();
        let env_root = tempfile::tempdir().unwrap();
        let env_dir = std::fs::canonicalize(env_root.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let config = ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        };
        let ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            environment: Some(ExecutionEnvironment {
                id: "env-local".into(),
                backend: crate::environment::Backend::Host,
                host_identity: true,
                roots: vec![env_dir.clone()],
                network: true,
                ..ExecutionEnvironment::default()
            }),
            ..ToolContext::default()
        };
        let args = |command: &str| {
            let mut a = Map::new();
            a.insert("command".into(), json!(command));
            a.insert("useShell".into(), json!(true));
            a
        };
        let fg = args("echo \"$HTTPS_PROXY\"");
        let bg = args("echo \"$HTTPS_PROXY\" > bg.out");

        let advisory = Arc::new(Shell::new(config.clone()).with_egress(judge(false)));
        let (s, a, c) = (Arc::clone(&advisory), fg.clone(), ctx.clone());
        let out = tokio::task::spawn_blocking(move || s.run_command(&a, &c))
            .await
            .unwrap()
            .unwrap();
        let line = out["stdout"].as_str().unwrap().trim().to_owned();
        assert!(line.starts_with("http://127.0.0.1:"), "{out}");

        let (s, a, c) = (advisory, bg.clone(), ctx.clone());
        tokio::task::spawn_blocking(move || s.run_background(&a, &c))
            .await
            .unwrap()
            .unwrap();
        let written = std::path::Path::new(&env_dir).join("bg.out");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let text = loop {
            match std::fs::read_to_string(&written) {
                Ok(t) if t.ends_with('\n') => break t,
                _ if std::time::Instant::now() > deadline => panic!("background output missing"),
                _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        assert!(text.starts_with("http://127.0.0.1:"), "{text}");
        std::fs::remove_file(&written).unwrap();

        let enforced = Arc::new(Shell::new(config).with_egress(judge(true)));
        for background in [false, true] {
            let (s, c) = (Arc::clone(&enforced), ctx.clone());
            let a = if background { bg.clone() } else { fg.clone() };
            let err = tokio::task::spawn_blocking(move || {
                if background {
                    s.run_background(&a, &c)
                } else {
                    s.run_command(&a, &c)
                }
            })
            .await
            .unwrap()
            .unwrap_err();
            assert!(
                matches!(&err, ToolError::NotExecuted(m) if m.contains("requireEnforcement")),
                "{err:?}"
            );
        }
        assert!(!written.exists(), "refused background command ran");
    }

    /// A returned background job owns its proxy until its process exits.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn background_job_keeps_advisory_proxy_until_exit_and_enforcement_never_spawns() {
        use crate::egress_policy::{EgressPolicy, PolicyJudge};
        use std::time::{Duration, Instant};

        struct Job(rustix::process::Pid);
        impl Drop for Job {
            fn drop(&mut self) {
                let _ = rustix::process::kill_process(self.0, rustix::process::Signal::KILL);
                let deadline = Instant::now() + Duration::from_secs(5);
                while rustix::process::test_kill_process(self.0).is_ok() {
                    if Instant::now() >= deadline {
                        eprintln!("background fixture process did not exit: {:?}", self.0);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        let root = tempfile::tempdir().unwrap();
        let config = ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.path().to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: crate::heavy::HeavyLimits::default(),
        };
        let judge = |enforced| {
            Arc::new(
                PolicyJudge::active(
                    serde_json::from_value::<EgressPolicy>(json!({
                        "requireEnforcement": enforced,
                        "rules": [{"action": "deny", "host": "denied.example"}],
                    }))
                    .unwrap(),
                    "shell",
                    "shell",
                    None,
                )
                .unwrap()
                .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()]))),
            )
        };
        let ctx = ToolContext {
            user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            ..ToolContext::default()
        };
        let mut args = Map::new();
        args.insert("command".into(), json!(
            "printf '%s\\n%s\\n%s\\n' \"$HTTPS_PROXY\" \"$NO_PROXY\" \"$TMPDIR\" > ready; exec sleep 30"
        ));
        let workspace = WorkspaceFs::for_agent(&config.workspace, &ctx)
            .unwrap()
            .root;
        args.insert("cwd".into(), json!(workspace));
        args.insert("useShell".into(), json!(true));
        let started = Instant::now();
        let shell = Shell::new(config.clone()).with_egress(judge(false));
        let (a, c) = (args.clone(), ctx.clone());
        let out = tokio::task::spawn_blocking(move || shell.run_background(&a, &c))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out["status"], "running");
        let pid =
            rustix::process::Pid::from_raw(i32::try_from(out["pid"].as_u64().unwrap()).unwrap())
                .unwrap();
        let job = Job(pid);
        let ready = std::path::Path::new(&workspace).join("ready");
        let content = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&ready)
                    && text.lines().count() == 3
                {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background fixture writes complete readiness record");
        let lines: Vec<_> = content.lines().collect();
        let proxy = lines[0];
        let scratch = std::path::Path::new(lines[2]);
        assert!(proxy.starts_with("http://127.0.0.1:"), "{content}");
        assert_eq!(lines[1], "", "NO_PROXY must not bypass policy");
        assert!(scratch.is_dir());
        assert!(rustix::process::test_kill_process(pid).is_ok());
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(proxy).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = client.get("http://denied.example/").send().await.unwrap();
        assert_eq!(response.status().as_u16(), 403);
        assert!(
            response
                .headers()
                .contains_key(crate::egress_proxy::EGRESS_REFUSED_HEADER)
        );
        drop(response);
        drop(client);

        // Terminate only our job; the reaper must release proxy and scratch.
        tokio::task::spawn_blocking(move || drop(job))
            .await
            .unwrap();
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
        let address = proxy.strip_prefix("http://").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !scratch.exists() && tokio::net::TcpStream::connect(address).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background proxy and scratch released after exit");
        eprintln!(
            "background advisory proxy startup, refusal and teardown: {:?} (observational)",
            started.elapsed()
        );

        // With mandatory enforcement the exact same launch cannot create its marker.
        std::fs::remove_file(&ready).unwrap();
        let enforced = Shell::new(config).with_egress(judge(true));
        let refused = tokio::task::spawn_blocking(move || enforced.run_background(&args, &ctx))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(refused, ToolError::NotExecuted(ref message)
            if message.contains("requires enforced network confinement")));
        assert!(!ready.exists(), "refused background command ran");
    }

    #[test]
    fn timer_and_env_values_follow_javascript() {
        assert_eq!(timer_duration(150.7), std::time::Duration::from_millis(150));
        assert_eq!(timer_duration(3e9), std::time::Duration::from_millis(1));
        assert_eq!(env_value(&json!(1)), "1");
        assert_eq!(env_value(&json!({ "a": 1 })), "[object Object]");
        assert_eq!(env_value(&json!(null)), "null");
    }

    #[test]
    fn browser_diagnostic_only_for_missing_executables() {
        assert_eq!(browser_runtime_diagnostic("boom"), None);
        assert_eq!(
            browser_runtime_diagnostic("Executable doesn't exist at rel/x"),
            None
        );
        assert!(
            browser_runtime_diagnostic("Executable doesn't exist at /nowhere/chrome\n")
                .unwrap()
                .starts_with("Browser executable is outside")
        );
    }
}
