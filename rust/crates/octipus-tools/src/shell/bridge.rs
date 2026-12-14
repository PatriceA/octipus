//! The launcher a sandboxed shell command with network runs under when an
//! egress policy is active (src/security/egress-proxy.ts
//! `SANDBOX_BRIDGE_SOURCE` / `bridgedArgv`).
//!
//! Under bwrap or firejail the command has a network namespace with nothing
//! but loopback. The egress proxy's unix socket is mounted in, and this
//! launcher (the `octipus` binary itself, `octipus __egress-bridge <socket>
//! <command> [args...]`) listens on the namespace's own 127.0.0.1, forwards
//! each connection to the socket after the proxy's token line, and runs the
//! command with the proxy variables pointing at that listener. The proxy is
//! the only way out: enforced.
//!
//! Node runs the same launcher with its own binary (`node -e`); the Rust
//! port runs no Node, so the launcher is this executable.

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;

use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};

/// The hidden first argument that turns `octipus` into the launcher.
pub const BRIDGE_ARG: &str = "__egress-bridge";

/// `SANDBOX_LOOPBACK`: inside a network namespace loopback is the
/// sandbox's own, never proxied.
pub const SANDBOX_LOOPBACK: &str = "localhost,127.0.0.1,::1";

/// The proxy's token (`socketToken`), not passed on to the command.
pub const TOKEN_VAR: &str = "OCTIPUS_BRIDGE_TOKEN";
/// Becomes the command's `NO_PROXY`; not passed on either.
pub const NO_PROXY_VAR: &str = "OCTIPUS_BRIDGE_NO_PROXY";

const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// `bridgedArgv`: the launcher's argv prefix; the command's argv follows.
#[must_use]
pub fn bridged_prefix(launcher: &Path, socket: &Path) -> Vec<String> {
    vec![
        launcher.to_string_lossy().into_owned(),
        BRIDGE_ARG.to_owned(),
        socket.to_string_lossy().into_owned(),
    ]
}

/// The launcher's body: `args` are `<socket> <command> [args...]` (after
/// [`BRIDGE_ARG`]). Returns the command's exit code: its own, 128 when a
/// signal ended it, 127 when it could not start, 1 when the launcher could
/// not listen.
pub async fn run(args: Vec<OsString>) -> i32 {
    let mut args = args.into_iter();
    let (Some(socket), Some(program)) = (args.next(), args.next()) else {
        eprintln!("usage: octipus {BRIDGE_ARG} <socket> <command> [args...]");
        return 127;
    };
    let rest: Vec<OsString> = args.collect();
    let token = std::env::var(TOKEN_VAR).unwrap_or_default();
    let no_proxy = std::env::var(NO_PROXY_VAR).unwrap_or_default();
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("egress bridge: cannot listen on 127.0.0.1: {err}");
            return 1;
        }
    };
    let url = match listener.local_addr() {
        Ok(a) => format!("http://127.0.0.1:{}", a.port()),
        Err(err) => {
            eprintln!("egress bridge: {err}");
            return 1;
        }
    };
    let line = format!("{token}\n");
    let forward = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                continue;
            };
            let (socket, line) = (socket.clone(), line.clone());
            tokio::spawn(async move {
                let Ok(mut upstream) = UnixStream::connect(&socket).await else {
                    return;
                };
                if upstream.write_all(line.as_bytes()).await.is_ok() {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });
    let mut command = tokio::process::Command::new(&program);
    command
        .args(&rest)
        .env_remove(TOKEN_VAR)
        .env_remove(NO_PROXY_VAR)
        .env("NO_PROXY", &no_proxy)
        .env("no_proxy", &no_proxy)
        .envs(PROXY_VARS.map(|k| (k, url.as_str())));
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("{err}");
            forward.abort();
            return 127;
        }
    };
    let code = wait_forwarding_signals(&mut child).await;
    forward.abort();
    code
}

/// Wait for the command, passing SIGTERM, SIGINT and SIGHUP on to it.
async fn wait_forwarding_signals(child: &mut tokio::process::Child) -> i32 {
    let pid = child
        .id()
        .and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw);
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        return exit_code(&child.wait().await);
    };
    loop {
        let forwarded = tokio::select! {
            status = child.wait() => return exit_code(&status),
            _ = term.recv() => rustix::process::Signal::TERM,
            _ = int.recv() => rustix::process::Signal::INT,
            _ = hup.recv() => rustix::process::Signal::HUP,
        };
        if let Some(pid) = pid {
            let _ = rustix::process::kill_process(pid, forwarded);
        }
    }
}

/// `code ?? (signal ? 128 : 1)`.
fn exit_code(status: &std::io::Result<std::process::ExitStatus>) -> i32 {
    match status {
        Ok(s) => s
            .code()
            .unwrap_or(if s.signal().is_some() { 128 } else { 1 }),
        Err(_) => 1,
    }
}
