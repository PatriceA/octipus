//! The process sandbox a shell command runs in (src/security/shell-sandbox.ts
//! `wrapCommand`, Linux runners) and the operator's SSH agent it may reach
//! (src/security/shell-ssh-agent.ts).
//!
//! `security.shellSandbox`: `off` runs unwrapped; `auto` (the default since
//! 2026-12-29) wraps when bwrap or firejail is found at a known system path
//! and starts a trivial command, and runs unwrapped otherwise (a container
//! whose seccomp profile refuses user namespaces has bwrap that cannot run);
//! `required` refuses when none is found. sandbox-exec (macOS) and the
//! Windows `AppContainer` runner are not ported: the shell tool uses
//! sandbox-exec only under `required`, so there this refuses as if no runner
//! were installed.

use std::path::Path;
use std::sync::OnceLock;

use crate::paths::resolve;

/// `SandboxMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    #[default]
    Off,
    Auto,
    Required,
}

impl SandboxMode {
    /// `getSandboxMode()` of a `security.shellSandbox` value.
    #[must_use]
    pub fn from_setting(v: Option<&str>) -> Self {
        match v {
            None | Some("auto") => Self::Auto,
            Some("required") => Self::Required,
            _ => Self::Off,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Required => "required",
        }
    }

    /// Commands of this mode run on this host with the server's own rights:
    /// the sandbox is off, or `auto` finds no runner that starts here.
    #[must_use]
    pub fn runs_unwrapped(self) -> bool {
        match self {
            Self::Off => true,
            Self::Auto => runner_for(self).is_none(),
            Self::Required => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    Bwrap,
    Firejail,
}

impl Runner {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bwrap => "bwrap",
            Self::Firejail => "firejail",
        }
    }
}

/// A runner found on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub runner: Runner,
    pub binary: String,
}

/// `detectRunner()` without sandbox-exec/AppContainer: bwrap, then firejail,
/// at their known system paths. Cached for the process.
#[must_use]
pub fn detect_runner() -> Option<Detected> {
    static CACHE: OnceLock<Option<Detected>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            [
                (
                    Runner::Bwrap,
                    ["/usr/bin/bwrap", "/usr/local/bin/bwrap", "/bin/bwrap"],
                ),
                (
                    Runner::Firejail,
                    [
                        "/usr/bin/firejail",
                        "/usr/local/bin/firejail",
                        "/bin/firejail",
                    ],
                ),
            ]
            .into_iter()
            .find_map(|(runner, paths)| {
                paths
                    .iter()
                    .find(|p| Path::new(p).exists())
                    .map(|b| Detected {
                        runner,
                        binary: (*b).to_owned(),
                    })
            })
        })
        .clone()
}

/// The runner `mode` wraps commands with: none when off; under `required`
/// the one found, which then fails loudly if it cannot run; under `auto` only
/// one that starts a trivial command here, checked once per process. The
/// check can take up to five seconds: [`warm_up`] runs it at start.
#[must_use]
pub fn runner_for(mode: SandboxMode) -> Option<Detected> {
    match mode {
        SandboxMode::Off => None,
        SandboxMode::Required => detect_runner(),
        SandboxMode::Auto => {
            static WORKING: OnceLock<Option<Detected>> = OnceLock::new();
            WORKING
                .get_or_init(|| {
                    let found = detect_runner()?;
                    if runs_here(&found) {
                        return Some(found);
                    }
                    tracing::warn!(
                        runner = %found.binary,
                        "security.shellSandbox=auto: the sandbox runner is installed but cannot start a command here (in Docker the default seccomp profile refuses user namespaces); shell commands run unsandboxed"
                    );
                    None
                })
                .clone()
        }
    }
}

/// Runs the `auto` check off the async workers, so that no request waits on
/// it (the server calls this at start).
pub async fn warm_up() {
    let _ = tokio::task::spawn_blocking(|| runner_for(SandboxMode::Auto)).await;
}

/// Whether `runner` starts `true` with the namespaces a wrapped command uses
/// (the flags [`bwrap_args`] and [`firejail_args`] start every command with).
fn runs_here(runner: &Detected) -> bool {
    let args: &[&str] = match runner.runner {
        Runner::Bwrap => &[
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--die-with-parent",
            "--new-session",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--unshare-cgroup-try",
            "--unshare-net",
            "true",
        ],
        Runner::Firejail => &[
            "--quiet",
            "--noprofile",
            "--private-tmp",
            "--private-dev",
            "--net=none",
            "true",
        ],
    };
    let Ok(mut child) = std::process::Command::new(&runner.binary)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// An operator-approved CLI executable (`security.cliRuntimes`), checked
/// unchanged (`approvedCliRuntimes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRuntime {
    pub name: String,
    pub path: String,
    pub resolved_path: String,
}

/// `inspectCliRuntime(path)`.
///
/// # Errors
/// Node's refusal messages, or the filesystem error.
pub fn inspect_cli_runtime(path: &str) -> Result<CliRuntime, String> {
    if !path.starts_with('/') || path.chars().any(|c| u32::from(c) < 0x20) {
        return Err("Choose an absolute executable path on the Octipus server.".into());
    }
    let name = crate::paths::basename(path).to_owned();
    let valid = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if !valid {
        return Err("Unsupported executable name.".into());
    }
    let resolved = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if !resolved.is_file() {
        return Err("Choose an executable file, not a directory.".into());
    }
    if !super::exec::executable(&resolved) {
        return Err(format!(
            "EACCES: permission denied, access '{}'",
            resolved.display()
        ));
    }
    Ok(CliRuntime {
        name,
        path: path.to_owned(),
        resolved_path: resolved.to_string_lossy().into_owned(),
    })
}

/// `approvedCliRuntimes()`: the configured entries whose target is unchanged.
#[must_use]
pub fn approved_cli_runtimes(configured: &[CliRuntime]) -> Vec<CliRuntime> {
    configured
        .iter()
        .filter_map(|entry| {
            inspect_cli_runtime(&entry.path)
                .ok()
                .filter(|c| c.name == entry.name && c.resolved_path == entry.resolved_path)
        })
        .collect()
}

fn home() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::home_dir().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// `androidSdkPaths()`: `ANDROID_HOME`, `ANDROID_SDK_ROOT`, `~/Android/Sdk`,
/// absolute, real, not the home directory or an ancestor of it, with
/// `platforms` and `build-tools`.
#[must_use]
pub fn android_sdk_paths() -> Vec<String> {
    let home = home();
    let default = resolve(&[&home, "Android/Sdk"]);
    let mut out: Vec<String> = Vec::new();
    for p in [
        std::env::var("ANDROID_HOME").ok(),
        std::env::var("ANDROID_SDK_ROOT").ok(),
        Some(default),
    ]
    .into_iter()
    .flatten()
    .filter(|p| p.starts_with('/'))
    {
        if out.contains(&p) {
            continue;
        }
        let Ok(root) = std::fs::canonicalize(&p) else {
            continue;
        };
        let root = root.to_string_lossy().into_owned();
        if crate::paths::is_inside(&root, &home) {
            continue;
        }
        if ["platforms", "build-tools"]
            .iter()
            .all(|d| Path::new(&root).join(d).is_dir())
        {
            out.push(p);
        }
    }
    out
}

/// The operator's SSH agent a command may use (`ShellSshAgent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAgent {
    pub socket: String,
    pub known_hosts: Option<String>,
}

/// `shellSshAgent(disabled)` with `security.shellSshAgent` = `enabled`: only
/// the inherited `SSH_AUTH_SOCK`, which must be an absolute path to a socket.
///
/// # Errors
/// Node's messages for a missing, relative or non-socket agent, or an
/// unreadable `known_hosts`.
pub fn shell_ssh_agent(disabled: bool, enabled: bool) -> Result<Option<SshAgent>, String> {
    use std::os::unix::fs::FileTypeExt as _;
    if disabled || !enabled {
        return Ok(None);
    }
    let socket = std::env::var("SSH_AUTH_SOCK").unwrap_or_default();
    if socket.is_empty() || !socket.starts_with('/') {
        return Err("SSH agent forwarding is enabled, but SSH_AUTH_SOCK is missing or not absolute. Start Octipus with the agent environment.".into());
    }
    match std::fs::metadata(&socket) {
        Ok(m) if m.file_type().is_socket() => {}
        Ok(_) => {
            return Err(
                "SSH agent forwarding cannot use SSH_AUTH_SOCK: path is not a Unix socket".into(),
            );
        }
        Err(e) => {
            return Err(format!(
                "SSH agent forwarding cannot use SSH_AUTH_SOCK: {}",
                super::exec::node_fs_error(&e, "stat", &socket)
            ));
        }
    }
    let known_hosts = resolve(&[&home(), ".ssh", "known_hosts"]);
    match std::fs::metadata(&known_hosts) {
        Ok(m) if m.is_file() => Ok(Some(SshAgent {
            socket,
            known_hosts: Some(known_hosts),
        })),
        Ok(_) => Err("known_hosts is not a regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(SshAgent {
            socket,
            known_hosts: None,
        })),
        Err(e) => Err(super::exec::node_fs_error(&e, "stat", &known_hosts)),
    }
}

/// `WrapOptions` (the shell tool's subset).
#[derive(Debug, Clone, Default)]
pub struct WrapOptions {
    pub mode: SandboxMode,
    pub ssh_agent: Option<SshAgent>,
    pub workspace_root: String,
    pub allow_network: bool,
    pub allow_host_usb: bool,
    pub extra_read_only: Vec<String>,
    pub extra_read_write: Vec<String>,
    /// The command's `PATH`, before the mounted user executables.
    pub path: Option<String>,
    /// `approvedCliRuntimes()`.
    pub cli_runtimes: Vec<CliRuntime>,
}

/// `WrapResult`; the per-spawn scratch is removed when this is dropped.
#[derive(Debug)]
pub struct Wrapped {
    pub runner: Option<Runner>,
    pub argv: Vec<String>,
    _scratch: Option<tempfile::TempDir>,
}

impl Wrapped {
    #[must_use]
    pub fn wrapped(&self) -> bool {
        self.runner.is_some()
    }
}

/// The user runtime directories exposed read-only (never the home itself).
const RUNTIME_DIRS: [&str; 8] = [
    ".local/bin",
    ".local/lib",
    ".local/share/uv/tools",
    ".local/share/uv/python",
    ".npm-global/bin",
    ".npm-global/lib/node_modules",
    ".local/go",
    "go/bin",
];

fn playwright_path() -> String {
    std::env::var("PLAYWRIGHT_BROWSERS_PATH")
        .ok()
        .or_else(|| super::browser_runtime_paths().into_iter().next())
        .unwrap_or_default()
}

fn push_all(args: &mut Vec<String>, items: &[&str]) {
    args.extend(items.iter().map(|s| (*s).to_owned()));
}

/// `buildBwrapArgs`.
#[allow(clippy::too_many_lines)] // one flag list, in bwrap order
fn bwrap_args(binary: &str, o: &WrapOptions, scratch: &str) -> Vec<String> {
    let home = home();
    let android = android_sdk_paths().into_iter().next();
    let project_bin = resolve(&[&o.workspace_root, ".venv", "bin"]);
    let path = crate::environment::runtime_path(
        &o.path
            .clone()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default(),
    );
    let command_path = [
        if o.cli_runtimes.is_empty() {
            ""
        } else {
            "/tmp/octipus-cli-bin"
        }
        .to_owned(),
        if Path::new(&project_bin).exists() {
            project_bin
        } else {
            String::new()
        },
        path,
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(":");
    let mut a: Vec<String> = vec![binary.to_owned()];
    push_all(
        &mut a,
        &[
            "--die-with-parent",
            "--new-session",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--unshare-cgroup-try",
        ],
    );
    if !o.allow_network {
        a.push("--unshare-net".into());
    }
    push_all(
        &mut a,
        &[
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/etc",
            "/etc",
            "--ro-bind-try",
            "/opt",
            "/opt",
        ],
    );
    for d in RUNTIME_DIRS {
        let p = resolve(&[&home, d]);
        a.extend(["--ro-bind-try".to_owned(), p.clone(), p]);
    }
    a.extend(["--setenv".into(), "PATH".into(), command_path]);
    a.extend(["--setenv".into(), "TMPDIR".into(), "/tmp".into()]);
    a.extend([
        "--setenv".into(),
        "PLAYWRIGHT_BROWSERS_PATH".into(),
        playwright_path(),
    ]);
    if let Some(sdk) = &android {
        a.extend(["--setenv".into(), "ANDROID_HOME".into(), sdk.clone()]);
        a.extend(["--setenv".into(), "ANDROID_SDK_ROOT".into(), sdk.clone()]);
    }
    // The scratch before the workspace: a workspace under /tmp is not shadowed.
    a.extend(["--bind".into(), scratch.to_owned(), "/tmp".into()]);
    a.extend([
        "--bind".into(),
        o.workspace_root.clone(),
        o.workspace_root.clone(),
    ]);
    push_all(&mut a, &["--proc", "/proc", "--dev", "/dev", "--chdir"]);
    a.push(o.workspace_root.clone());
    for p in &o.extra_read_only {
        a.extend(["--ro-bind-try".into(), p.clone(), p.clone()]);
    }
    for p in &o.extra_read_write {
        a.extend(["--bind-try".into(), p.clone(), p.clone()]);
    }
    if o.allow_host_usb {
        push_all(
            &mut a,
            &[
                "--dev-bind-try",
                "/dev/bus/usb",
                "/dev/bus/usb",
                "--ro-bind-try",
                "/sys/bus/usb",
                "/sys/bus/usb",
                "--ro-bind-try",
                "/sys/devices",
                "/sys/devices",
            ],
        );
    }
    for tool in &o.cli_runtimes {
        a.extend([
            "--ro-bind".into(),
            tool.resolved_path.clone(),
            format!("/tmp/octipus-cli-bin/{}", tool.name),
        ]);
    }
    if let Some(agent) = &o.ssh_agent {
        if Path::new("/etc/ssh/ssh_config.d").exists() {
            push_all(&mut a, &["--tmpfs", "/etc/ssh/ssh_config.d"]);
        }
        a.extend([
            "--ro-bind".into(),
            agent.socket.clone(),
            agent.socket.clone(),
            "--setenv".into(),
            "SSH_AUTH_SOCK".into(),
            agent.socket.clone(),
        ]);
        if let Some(k) = &agent.known_hosts {
            a.extend(["--ro-bind".into(), k.clone(), k.clone()]);
        }
    }
    // Synthetic parents stay read-only: nothing written there is lost on exit.
    push_all(&mut a, &["--remount-ro", "/", "--"]);
    a
}

/// `buildFirejailArgs`.
fn firejail_args(binary: &str, o: &WrapOptions) -> Vec<String> {
    let home = home();
    let android = android_sdk_paths().into_iter().next();
    let mut a: Vec<String> = vec![binary.to_owned()];
    push_all(
        &mut a,
        &["--quiet", "--noprofile", "--private-tmp", "--private-dev"],
    );
    if o.allow_host_usb {
        push_all(
            &mut a,
            &["--read-only=/sys/bus/usb", "--read-only=/sys/devices"],
        );
    } else {
        a.push("--blacklist=/dev/bus/usb".into());
    }
    push_all(
        &mut a,
        &["--noroot", "--seccomp", "--caps.drop=all", "--nonewprivs"],
    );
    a.push(format!("--whitelist={}", o.workspace_root));
    if !o.allow_network {
        a.push("--net=none".into());
    }
    let runtime = RUNTIME_DIRS.iter().map(|d| resolve(&[&home, d]));
    for p in runtime
        .chain(o.extra_read_only.iter().cloned())
        .filter(|p| Path::new(p).exists())
    {
        a.push(format!("--whitelist={p}"));
        a.push(format!("--read-only={p}"));
    }
    for tool in &o.cli_runtimes {
        let mut paths = vec![tool.path.clone()];
        if tool.resolved_path != tool.path {
            paths.push(tool.resolved_path.clone());
        }
        for p in paths {
            a.push(format!("--whitelist={p}"));
            a.push(format!("--read-only={p}"));
        }
    }
    let mut cli_path: Vec<String> = Vec::new();
    for tool in &o.cli_runtimes {
        let dir = tool.path[..tool.path.rfind('/').unwrap_or(0)].to_owned();
        if !cli_path.contains(&dir) {
            cli_path.push(dir);
        }
    }
    cli_path.push(crate::environment::runtime_path(
        &o.path
            .clone()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default(),
    ));
    a.push(format!("--env=PATH={}", cli_path.join(":")));
    a.push("--env=TMPDIR=/tmp".into());
    a.push(format!(
        "--env=PLAYWRIGHT_BROWSERS_PATH={}",
        playwright_path()
    ));
    if let Some(sdk) = &android {
        a.push(format!("--env=ANDROID_HOME={sdk}"));
        a.push(format!("--env=ANDROID_SDK_ROOT={sdk}"));
    }
    for p in &o.extra_read_write {
        a.push(format!("--whitelist={p}"));
    }
    if let Some(agent) = &o.ssh_agent {
        for p in std::iter::once(&agent.socket).chain(agent.known_hosts.iter()) {
            a.push(format!("--whitelist={p}"));
            a.push(format!("--read-only={p}"));
        }
        a.push(format!("--env=SSH_AUTH_SOCK={}", agent.socket));
    }
    // $HOME is never exposed: an empty private one unless a whitelist reaches it.
    let under_home = a
        .iter()
        .filter_map(|x| x.strip_prefix("--whitelist="))
        .any(|p| {
            p == home
                || p.strip_prefix(home.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        });
    if !under_home {
        a.push("--private".into());
    }
    a.push("--".into());
    a
}

/// `wrapCommand(argv, options)` with an explicit runner (tests force one).
///
/// # Errors
/// `required` without a runner, or the per-spawn scratch could not be made.
pub fn wrap_with(
    argv: Vec<String>,
    options: &WrapOptions,
    detected: Option<Detected>,
) -> Result<Wrapped, String> {
    let mut o = options.clone();
    let mounts = super::browser_runtime_mounts().map_err(|e| e.to_string())?;
    for p in mounts.into_iter().chain(android_sdk_paths()) {
        if !o.extra_read_only.contains(&p) {
            o.extra_read_only.push(p);
        }
    }
    let mut seen = Vec::with_capacity(o.extra_read_only.len());
    o.extra_read_only.retain(|p| {
        let fresh = !seen.contains(p);
        seen.push(p.clone());
        fresh
    });
    if o.mode == SandboxMode::Off {
        return Ok(Wrapped {
            runner: None,
            argv,
            _scratch: None,
        });
    }
    let Some(detected) = detected else {
        if o.mode == SandboxMode::Required {
            return Err("security.shellSandbox=required but no sandbox runner (bwrap or firejail on Linux, /usr/bin/sandbox-exec on macOS) was found".into());
        }
        tracing::warn!(
            mode = o.mode.as_str(),
            "security.shellSandbox=auto: no sandbox runner (bwrap/firejail/sandbox-exec) found; running unsandboxed"
        );
        return Ok(Wrapped {
            runner: None,
            argv,
            _scratch: None,
        });
    };
    match detected.runner {
        Runner::Bwrap => {
            let scratch = tempfile::Builder::new()
                .prefix("octipus-shell-")
                .tempdir()
                .map_err(|e| e.to_string())?;
            let mut out = bwrap_args(&detected.binary, &o, &scratch.path().to_string_lossy());
            out.extend(argv);
            Ok(Wrapped {
                runner: Some(Runner::Bwrap),
                argv: out,
                _scratch: Some(scratch),
            })
        }
        Runner::Firejail => {
            let mut out = firejail_args(&detected.binary, &o);
            out.extend(argv);
            Ok(Wrapped {
                runner: Some(Runner::Firejail),
                argv: out,
                _scratch: None,
            })
        }
    }
}

/// `wrapCommand(argv, options)`.
///
/// # Errors
/// As [`wrap_with`].
pub fn wrap_command(argv: Vec<String>, options: &WrapOptions) -> Result<Wrapped, String> {
    wrap_with(argv, options, runner_for(options.mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(mode: SandboxMode) -> WrapOptions {
        WrapOptions {
            mode,
            workspace_root: "/srv/ws".into(),
            extra_read_write: vec!["/srv/data".into()],
            extra_read_only: vec!["/srv/ro".into(), "/srv/ro".into()],
            ..WrapOptions::default()
        }
    }

    fn bwrap() -> Detected {
        Detected {
            runner: Runner::Bwrap,
            binary: "/usr/bin/bwrap".into(),
        }
    }

    #[test]
    fn auto_uses_a_runner_only_when_it_starts_a_command() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Detected {
                runner: Runner::Bwrap,
                binary: path.to_string_lossy().into_owned(),
            }
        };
        // Runs the command it is given, as a working bwrap does.
        assert!(runs_here(&fake(
            "works",
            r#"for a; do last=$a; done; exec "$last""#
        )));
        // Refused user namespaces, as under Docker's default seccomp profile.
        assert!(!runs_here(&fake(
            "refused",
            "echo 'bwrap: No permissions' >&2; exit 1"
        )));
        assert!(!runs_here(&Detected {
            runner: Runner::Bwrap,
            binary: dir.path().join("missing").to_string_lossy().into_owned(),
        }));
        assert!(runner_for(SandboxMode::Off).is_none());
        assert_eq!(SandboxMode::from_setting(None), SandboxMode::Auto);
        assert_eq!(SandboxMode::from_setting(Some("off")), SandboxMode::Off);
    }

    #[test]
    fn off_and_auto_without_runner_run_unwrapped_required_refuses() {
        let argv = vec!["true".to_owned()];
        let w = wrap_with(argv.clone(), &opts(SandboxMode::Off), Some(bwrap())).unwrap();
        assert!(!w.wrapped());
        assert_eq!(w.argv, argv);
        assert!(
            !wrap_with(argv.clone(), &opts(SandboxMode::Auto), None)
                .unwrap()
                .wrapped()
        );
        assert!(
            wrap_with(argv, &opts(SandboxMode::Required), None)
                .unwrap_err()
                .contains("no sandbox runner")
        );
    }

    #[test]
    fn bwrap_profile_drops_network_binds_workspace_and_ends_read_only() {
        let w = wrap_with(
            vec!["git".into(), "status".into()],
            &opts(SandboxMode::Required),
            Some(bwrap()),
        )
        .unwrap();
        let a = &w.argv;
        assert_eq!(a[0], "/usr/bin/bwrap");
        assert!(a.contains(&"--unshare-net".to_owned()));
        let at = |flag: &str, path: &str| {
            a.windows(3)
                .any(|w| w[0] == flag && w[1] == path && w[2] == path)
        };
        assert!(at("--bind", "/srv/ws"));
        assert!(at("--bind-try", "/srv/data"));
        assert!(at("--ro-bind-try", "/srv/ro"));
        assert_eq!(
            a.iter().filter(|x| *x == "/srv/ro").count(),
            2,
            "deduplicated"
        );
        let tail: Vec<&str> = a[a.len() - 5..].iter().map(String::as_str).collect();
        assert_eq!(tail, ["--remount-ro", "/", "--", "git", "status"]);
        let scratch = a
            .windows(3)
            .find(|w| w[0] == "--bind" && w[2] == "/tmp")
            .unwrap()[1]
            .clone();
        assert!(Path::new(&scratch).is_dir());
        drop(w);
        assert!(
            !Path::new(&scratch).exists(),
            "scratch removed with the wrap"
        );

        let mut net = opts(SandboxMode::Auto);
        net.allow_network = true;
        assert!(
            !wrap_with(vec!["x".into()], &net, Some(bwrap()))
                .unwrap()
                .argv
                .contains(&"--unshare-net".to_owned())
        );
    }

    #[test]
    fn firejail_profile_whitelists_and_hides_home() {
        let w = wrap_with(
            vec!["ls".into()],
            &opts(SandboxMode::Auto),
            Some(Detected {
                runner: Runner::Firejail,
                binary: "/usr/bin/firejail".into(),
            }),
        )
        .unwrap();
        assert!(w.argv.contains(&"--net=none".to_owned()));
        assert!(w.argv.contains(&"--whitelist=/srv/ws".to_owned()));
        assert!(w.argv.contains(&"--whitelist=/srv/data".to_owned()));
        assert!(w.argv.contains(&"--blacklist=/dev/bus/usb".to_owned()));
        assert_eq!(&w.argv[w.argv.len() - 2..], ["--", "ls"]);
    }

    #[test]
    fn ssh_agent_off_unless_enabled_and_allowed() {
        assert_eq!(shell_ssh_agent(true, true), Ok(None));
        assert_eq!(shell_ssh_agent(false, false), Ok(None));
    }
}
