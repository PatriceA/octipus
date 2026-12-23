//! A terminal multiplexer can leave `SSH_AUTH_SOCK` pointing at a dead relay.
//! Only use the user's advertised agents, never sockets found by scanning /tmp.
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(2);

#[derive(PartialEq, Eq, Debug)]
enum Agent {
    Loaded,
    Empty,
    Unavailable,
    Unverified,
}

async fn probe(path: &Path) -> Agent {
    if !path.is_absolute() || !path.metadata().is_ok_and(|m| m.file_type().is_socket()) {
        return Agent::Unavailable;
    }
    // Only list identities. Do not log the output or load any keys.
    let mut list = tokio::process::Command::new("ssh-add");
    list.arg("-l")
        .env("LC_ALL", "C")
        .env("SSH_AUTH_SOCK", path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match timeout(LIMIT, list.output()).await {
        Ok(Ok(out)) if out.status.success() => Agent::Loaded,
        // Exit 1 alone can also mean a protocol error or a broken relay.
        Ok(Ok(out))
            if out.status.code() == Some(1)
                && out.stdout.trim_ascii() == b"The agent has no identities." =>
        {
            Agent::Empty
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => Agent::Unverified,
        _ => Agent::Unavailable,
    }
}

#[derive(serde::Deserialize)]
struct Desktop {
    #[serde(rename = "SSH_AUTH_SOCK")]
    socket: PathBuf,
}

async fn desktop_socket() -> Option<PathBuf> {
    // Parse data, never evaluate systemctl's shell-escaped environment.
    let mut show = tokio::process::Command::new("systemctl");
    show.args(["--user", "show-environment", "--output=json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(LIMIT, show.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    if let Ok(desktop) = serde_json::from_slice::<Desktop>(&output.stdout) {
        return Some(desktop.socket);
    }
    // Older systemd versions print assignments even with --output=json.
    // Accept only a plain absolute path, without interpreting shell syntax.
    std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("SSH_AUTH_SOCK="))
        .filter(|value| value.starts_with('/') && !value.contains(['\\', '\'', '"', '`', '$']))
        .map(PathBuf::from)
}

pub(super) async fn configure(child: &mut Command) {
    let inherited = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from);
    if let Some(path) = &inherited {
        // Respect an explicitly chosen or forwarded agent, even if locked.
        // On minimal systems without ssh-add, keep a reachable socket.
        match probe(path).await {
            Agent::Loaded | Agent::Empty => return,
            Agent::Unverified
                if matches!(
                    timeout(LIMIT, tokio::net::UnixStream::connect(path)).await,
                    Ok(Ok(_))
                ) =>
            {
                return;
            }
            Agent::Unavailable | Agent::Unverified => {}
        }
        child
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("SSH_AGENT_PID");
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let desktop = desktop_socket().await;
    let service = runtime.map(|dir| dir.join("ssh-agent.socket"));
    if let Some((path, state)) = choose(desktop, service).await {
        child
            .env("SSH_AUTH_SOCK", &path)
            .env_remove("SSH_AGENT_PID");
        super::info(&format!("Using SSH agent at {}", path.display()));
        if state == Agent::Empty {
            super::warn(
                "SSH agent has no identities. Load a key into this agent before using SSH.",
            );
        }
    } else if inherited.is_some() {
        super::warn(
            "SSH_AUTH_SOCK is unreachable and no usable desktop SSH agent was found. Starting without an SSH agent.",
        );
    }
}

async fn choose(desktop: Option<PathBuf>, service: Option<PathBuf>) -> Option<(PathBuf, Agent)> {
    let mut empty = None;
    for path in [desktop, service].into_iter().flatten() {
        match probe(&path).await {
            Agent::Loaded => return Some((path, Agent::Loaded)),
            Agent::Empty => {
                empty.get_or_insert(path);
            }
            Agent::Unavailable | Agent::Unverified => {}
        }
    }
    empty.map(|path| (path, Agent::Empty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::os::unix::net::UnixListener;

    // Run selection in a child so neither PATH nor the desktop environment of
    // other tests (or the developer's real agents) is touched.
    #[tokio::test]
    async fn startup_socket() {
        if let Ok(expected) = std::env::var("TEST_OCTIPUS_EXPECT_SOCKET") {
            let mut backend = Command::new("/bin/sh");
            backend.args(["-c", r#"printf '%s|%s' "$SSH_AUTH_SOCK" "$SSH_AGENT_PID""#]);
            configure(&mut backend).await;
            let output = backend.output().unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let install = |name, body| {
            let file = dir.join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        install(
            "systemctl",
            r#"if [ "$TEST_LEGACY" = yes ]; then echo "SSH_AUTH_SOCK=$TEST_DESKTOP"; exit; fi
            printf '{"SSH_AUTH_SOCK":"%s"}' "$TEST_DESKTOP""#,
        );
        install(
            "ssh-add",
            r#"
            [ "$1" = -l ] || exit 2
            case "$SSH_AUTH_SOCK" in
                */bad-relay) exit 1 ;;
                */ssh-agent.socket) [ "$TEST_LEGACY" = yes ] || exit 0; echo 'The agent has no identities.'; exit 1 ;;
                */empty) echo 'The agent has no identities.'; exit 1 ;;
                *) exit 0 ;;
            esac"#,
        );
        let _listeners = ["forwarded", "bad-relay", "empty", "ssh-agent.socket"]
            .map(|name| UnixListener::bind(dir.join(name)).unwrap());
        symlink("herdr.sock.unavailable", dir.join("herdr.sock.agent")).unwrap();
        for (inherited, desktop, selected) in [
            ("forwarded", "empty", "forwarded"),
            ("empty", "forwarded", "empty"),
            ("herdr.sock.agent", "forwarded", "forwarded"),
            ("herdr.sock.agent", "empty", "empty"),
            ("bad-relay", "empty", "ssh-agent.socket"),
            ("", "missing", "ssh-agent.socket"),
        ] {
            let mut test = Command::new(std::env::current_exe().unwrap());
            test.args([
                "--exact",
                "ops::ssh_agent::tests::startup_socket",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("TEST_DESKTOP", dir.join(desktop))
            .env("SSH_AGENT_PID", "123")
            .env(
                "TEST_OCTIPUS_EXPECT_SOCKET",
                format!(
                    "{}|{}",
                    dir.join(selected).display(),
                    if selected == inherited { "123" } else { "" }
                ),
            );
            if inherited == "herdr.sock.agent" && desktop == "empty" {
                test.env("TEST_LEGACY", "yes");
            }
            if !inherited.is_empty() {
                test.env("SSH_AUTH_SOCK", dir.join(inherited));
            }
            let output = test.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "inherited {inherited}: {output:?}"
            );
        }
    }
}
