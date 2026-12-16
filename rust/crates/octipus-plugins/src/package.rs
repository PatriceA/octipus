//! Runtime `package`: `server.command` as a stdio MCP server inside the OS
//! sandbox runner the shell tool uses (`octipus_tools::shell::sandbox`):
//! no network, the package directory read-only, its data directory the only
//! writable place besides a private `/tmp`, a clean environment.
//!
//! Like [`crate::wasm`], each exchange is a fresh process: requests on
//! stdin, EOF, answers on stdout, then the process is gone.
//!
//! A package with declared `network` hosts or granted host scopes gets an
//! egress proxy for the exchange ([`LaunchEgress`], Node's
//! src/plugins/packages/network.ts): sandboxed, it keeps a network namespace
//! with only loopback and reaches the proxy's unix socket through the bridge
//! launcher (`octipus __egress-bridge`), so the proxy is its only way out;
//! unwrapped (`plugins.sandbox: off`), it is pointed at the proxy's TCP
//! listener, which is advice only.
// ponytail: process per exchange; a long-lived server with id-matched requests when start-up latency matters.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use octipus_tools::egress_proxy::{self, PluginEgress, ProxyOptions};
use octipus_tools::shell::bridge::{NO_PROXY_VAR, SANDBOX_LOOPBACK, TOKEN_VAR, bridged_prefix};
use octipus_tools::shell::sandbox::{Runner, SandboxMode, WrapOptions, detect_runner, wrap_with};

use crate::PluginError;
use crate::mcp::{self, Session};

/// The network of one `package` server: its egress proxy.
#[derive(Clone)]
pub struct LaunchEgress {
    /// The package label, its declared hosts and the host API address.
    pub egress: PluginEgress,
    /// The operator's egress policy and the resolver (deny wins).
    pub options: ProxyOptions,
    /// The `octipus` binary that runs `__egress-bridge` inside the sandbox.
    pub launcher: Option<PathBuf>,
    /// Where the proxy's socket directory is made (mounted into the sandbox).
    pub socket_parent: Option<PathBuf>,
}

impl std::fmt::Debug for LaunchEgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchEgress")
            .field("egress", &self.egress)
            .field("launcher", &self.launcher)
            .field("socket_parent", &self.socket_parent)
            .finish_non_exhaustive()
    }
}

/// `proxyEnv(url)`: the proxy variables, `NO_PROXY` cleared so nothing bypasses it.
fn proxy_env(url: &str) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .map(|k| (k.to_owned(), url.to_owned()))
    .collect();
    env.extend(["NO_PROXY", "no_proxy"].map(|k| (k.to_owned(), String::new())));
    env
}

/// How a `package` server is started.
#[derive(Debug, Clone)]
pub struct Launch {
    /// The package directory (mounted read-only; the server's working directory).
    pub dir: PathBuf,
    /// The data directory (read-write); `None`: a throwaway one.
    pub data_dir: Option<PathBuf>,
    /// `server.command` and `server.args`.
    pub command: String,
    /// `server.args`.
    pub args: Vec<String>,
    /// Environment the server sees (nothing else is inherited but `PATH`).
    pub env: Vec<(String, String)>,
    /// `required` refuses to run without a runner; `auto` runs unsandboxed
    /// (with a warning) where none exists; `off` never sandboxes.
    pub sandbox: SandboxMode,
    /// Wall-clock deadline for one exchange.
    pub timeout: Duration,
    /// What the server may write to stdout, in bytes.
    pub max_output: usize,
    /// Its egress proxy; `None`: fully offline.
    pub egress: Option<LaunchEgress>,
}

impl Launch {
    /// The launch a manifest describes (`server.command`, `server.args`,
    /// `server.requestTimeoutMs`), sandbox required.
    ///
    /// # Errors
    /// A manifest that is not a valid `package` manifest.
    pub fn from_manifest(dir: &Path, manifest: &Value) -> Result<Self, PluginError> {
        let problems = octipus_core::plugin_runtime::runtime_problems(manifest);
        if !problems.is_empty() {
            return Err(PluginError::Manifest(problems.join("; ")));
        }
        let server = manifest
            .get("server")
            .filter(|_| {
                manifest
                    .get("runtime")
                    .and_then(Value::as_str)
                    .unwrap_or("package")
                    == "package"
            })
            .ok_or_else(|| PluginError::Manifest("a package plugin needs a server".into()))?;
        let command = server
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::Manifest("server.command is required".into()))?;
        let args = server
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let timeout = server
            .get("requestTimeoutMs")
            .and_then(Value::as_u64)
            .map_or(Duration::from_mins(1), Duration::from_millis);
        Ok(Self {
            dir: dir.to_path_buf(),
            data_dir: None,
            command: command.to_owned(),
            args,
            env: Vec::new(),
            sandbox: SandboxMode::Required,
            timeout,
            max_output: 16 * 1024 * 1024,
            egress: None,
        })
    }

    /// One exchange: `lines` on stdin, then EOF; what the server answered.
    ///
    /// # Errors
    /// No runner while one is required, a server that cannot start, the
    /// deadline, or stdout that is not JSON lines.
    #[allow(clippy::too_many_lines)] // one exchange: proxy, sandbox, process, I/O
    pub async fn session(&self, lines: &[Value]) -> Result<Session, PluginError> {
        let scratch;
        let data = if let Some(d) = &self.data_dir {
            d.clone()
        } else {
            scratch = tempfile::tempdir()
                .map_err(|e| PluginError::Load(format!("data directory: {e}")))?;
            scratch.path().to_path_buf()
        };
        let dir = self.dir.to_string_lossy().into_owned();
        // The command as an absolute path, its directory mounted read-only:
        // a runtime outside the system directories (e.g. a bundled node) exists in the sandbox.
        let program = resolve_command(&self.command, &self.dir);
        let mut extra_read_only = vec![dir.clone()];
        if let Some(bin_dir) = program.parent().filter(|p| p.is_absolute()) {
            extra_read_only.push(bin_dir.to_string_lossy().into_owned());
        }
        let mut argv = vec![program.to_string_lossy().into_owned()];
        argv.extend(self.args.iter().cloned());
        let detected = if self.sandbox == SandboxMode::Off {
            None
        } else {
            detect_runner()
        };
        let mut env = self.env.clone();
        let mut extra_read_write = Vec::new();
        // Kept until the exchange ends: the proxy (and its stamp) go with it.
        let proxy = match &self.egress {
            None => None,
            Some(e) if detected.is_some() => {
                let Some(launcher) = &e.launcher else {
                    return Err(PluginError::Load(
                        "the egress bridge launcher is not configured, so a sandboxed package with network or host scopes cannot start".into(),
                    ));
                };
                let proxy = egress_proxy::start_plugin(
                    e.options.clone(),
                    e.egress.clone(),
                    Some(e.socket_parent.as_deref()),
                )
                .await
                .map_err(|err| PluginError::Load(format!("egress proxy: {err}")))?;
                let socket = proxy.socket.clone().ok_or_else(|| {
                    PluginError::Load("the egress proxy socket did not open".into())
                })?;
                let mut bridged = bridged_prefix(launcher, &socket.path);
                bridged.append(&mut argv);
                argv = bridged;
                env.push((NO_PROXY_VAR.to_owned(), SANDBOX_LOOPBACK.to_owned()));
                env.push((TOKEN_VAR.to_owned(), socket.token.clone()));
                extra_read_write.push(socket.dir.to_string_lossy().into_owned());
                extra_read_only.push(launcher.to_string_lossy().into_owned());
                Some(proxy)
            }
            Some(e) => {
                let proxy = egress_proxy::start_plugin(e.options.clone(), e.egress.clone(), None)
                    .await
                    .map_err(|err| PluginError::Load(format!("egress proxy: {err}")))?;
                tracing::warn!(pkg = %e.egress.label, "Plugin package network is NOT enforced: it runs unsandboxed and is only pointed at the egress proxy");
                env.extend(proxy_env(&proxy.url));
                Some(proxy)
            }
        };
        let options = WrapOptions {
            mode: self.sandbox,
            // The data directory is the writable root; the package is read-only on top.
            workspace_root: data.to_string_lossy().into_owned(),
            extra_read_only,
            extra_read_write,
            path: std::env::var("PATH").ok(),
            ..WrapOptions::default()
        };
        let wrapped = wrap_with(argv.clone(), &options, detected).map_err(PluginError::Load)?;
        let full = start_in(wrapped.argv.clone(), wrapped.runner, argv.len(), &dir);
        let (program, rest) = full
            .split_first()
            .ok_or_else(|| PluginError::Load("empty command".into()))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(rest)
            .current_dir(&self.dir)
            .env_clear()
            .envs(std::env::var("PATH").ok().map(|p| ("PATH".to_owned(), p)))
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| PluginError::Load(format!("cannot start {}: {e}", self.command)))?;
        let mut input = String::new();
        for l in lines {
            input.push_str(&l.to_string());
            input.push('\n');
        }
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| PluginError::Load("no stdin".into()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Load("no stdout".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| PluginError::Load("no stderr".into()))?;
        let max = u64::try_from(self.max_output).unwrap_or(u64::MAX);
        let io = async {
            // A server that exits early closes stdin; what it wrote still counts.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut so = (&mut stdout).take(max);
            let mut se = (&mut stderr).take(64 * 1024);
            let (o, e) = tokio::join!(so.read_to_end(&mut out), se.read_to_end(&mut err));
            o.and(e).map(|_| (out, err))
        };
        let (out, err) = match tokio::time::timeout(self.timeout, io).await {
            Err(_) => {
                let _ = child.kill().await;
                return Err(PluginError::Timeout(self.timeout));
            }
            Ok(r) => r.map_err(|e| PluginError::Crashed(e.to_string()))?,
        };
        let _ = child.kill().await;
        drop(wrapped);
        drop(proxy);
        Ok(Session {
            answers: mcp::parse_answers(&out)?,
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    }

    /// The tools the server lists.
    ///
    /// # Errors
    /// As [`Launch::session`].
    pub async fn list_tools(&self) -> Result<Vec<Value>, PluginError> {
        let (lines, ids) = mcp::lines(vec![mcp::list_request()]);
        mcp::tools_of(mcp::results(&self.session(&lines).await?, &ids)?)
    }

    /// One `tools/call`, `meta` as `params._meta`.
    ///
    /// # Errors
    /// As [`Launch::session`].
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: &Value,
        meta: Option<&Value>,
    ) -> Result<Value, PluginError> {
        let (lines, ids) = mcp::lines(vec![mcp::call_request(tool, arguments, meta)]);
        Ok(mcp::results(&self.session(&lines).await?, &ids)?
            .pop()
            .unwrap_or(Value::Null))
    }
}

/// The runner's `full` argv (ending in the server's `command_len` words)
/// with the server starting in `dir`, before the runner's `--` that ends its
/// options: bwrap's last `--chdir` wins; firejail has no `--chdir` and takes
/// `--private-cwd=<dir>`. Unwrapped, `current_dir` does it.
fn start_in(
    mut full: Vec<String>,
    runner: Option<Runner>,
    command_len: usize,
    dir: &str,
) -> Vec<String> {
    let flag = match runner {
        None => return full,
        Some(Runner::Bwrap) => vec!["--chdir".to_owned(), dir.to_owned()],
        Some(Runner::Firejail) => vec![format!("--private-cwd={dir}")],
    };
    let mut at = full.len().saturating_sub(command_len);
    if at > 0 && full[at - 1] == "--" {
        at -= 1;
    }
    full.splice(at..at, flag);
    full
}

/// `command` as the file it runs: a path relative to the package, or the
/// first match on `PATH`, links resolved; unchanged when none is found.
fn resolve_command(command: &str, dir: &Path) -> PathBuf {
    let candidates: Vec<PathBuf> = if command.contains('/') {
        vec![dir.join(command)]
    } else {
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).map(|d| d.join(command)).collect())
            .unwrap_or_default()
    };
    candidates
        .into_iter()
        .find(|c| c.is_file())
        .and_then(|c| c.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from(command))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn each_runner_starts_the_server_in_its_package_directory() {
        let server = ["/usr/bin/node", "server.js"];
        let bwrap = start_in(
            argv(&[
                "bwrap",
                "--chdir",
                "/data",
                "--remount-ro",
                "/",
                "--",
                server[0],
                server[1],
            ]),
            Some(Runner::Bwrap),
            server.len(),
            "/pkg",
        );
        assert_eq!(
            bwrap,
            argv(&[
                "bwrap",
                "--chdir",
                "/data",
                "--remount-ro",
                "/",
                "--chdir",
                "/pkg",
                "--",
                server[0],
                server[1]
            ])
        );
        // firejail refuses an unknown `--chdir`: its option is --private-cwd.
        let firejail = start_in(
            argv(&[
                "firejail",
                "--quiet",
                "--whitelist=/pkg",
                "--",
                server[0],
                server[1],
            ]),
            Some(Runner::Firejail),
            server.len(),
            "/pkg",
        );
        assert_eq!(
            firejail,
            argv(&[
                "firejail",
                "--quiet",
                "--whitelist=/pkg",
                "--private-cwd=/pkg",
                "--",
                server[0],
                server[1]
            ])
        );
        assert!(!firejail.iter().any(|a| a == "--chdir"));
        let unwrapped = argv(&server);
        assert_eq!(start_in(unwrapped.clone(), None, 2, "/pkg"), unwrapped);
    }
}
