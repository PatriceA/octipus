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

async fn systemd_socket() -> Option<PathBuf> {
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

#[derive(Clone, Copy)]
pub(super) enum Host {
    Linux,
    Wsl,
    Mac,
}

impl Host {
    pub(super) fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else if std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::env::var_os("WSL_INTEROP").is_some()
            || std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"))
        {
            Self::Wsl
        } else {
            Self::Linux
        }
    }

    async fn candidates(self) -> Vec<PathBuf> {
        if matches!(self, Self::Mac) {
            let mut launchctl = tokio::process::Command::new("launchctl");
            launchctl
                .args(["getenv", "SSH_AUTH_SOCK"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Ok(Ok(out)) = timeout(LIMIT, launchctl.output()).await
                && out.status.success()
                && let Ok(path) = std::str::from_utf8(&out.stdout)
            {
                return vec![PathBuf::from(path.trim_end_matches(['\r', '\n']))];
            }
            return Vec::new();
        }

        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let mut paths = Vec::from_iter(systemd_socket().await);
        // Windows named pipes are not Unix sockets. Check existing bridges
        // in the systemd and interactive locations used by wsl2-ssh-agent.
        if matches!(self, Self::Wsl) {
            if let Some(dir) = &runtime {
                paths.push(dir.join("wsl2-ssh-agent.sock"));
            }
            if let Some(home) = std::env::var_os("HOME") {
                paths.push(PathBuf::from(home).join(".ssh/wsl2-ssh-agent.sock"));
            }
        }
        if let Some(dir) = runtime {
            paths.push(dir.join("ssh-agent.socket"));
        }
        paths
    }
}

pub(super) async fn configure(child: &mut Command, host: Host) {
    let inherited = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from);
    if let Some(path) = &inherited {
        match probe(path).await {
            Agent::Loaded => return,
            Agent::Empty => {
                // In an SSH login an empty relay can be the intentionally
                // forwarded agent. Preserve it and report which socket to load.
                let ssh_login = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
                    .iter()
                    .any(|name| std::env::var_os(name).is_some());
                let managed = path
                    .file_name()
                    .is_some_and(|name| name == "herdr.sock.agent")
                    || std::env::var_os("XDG_RUNTIME_DIR")
                        .is_some_and(|dir| Path::new(&dir).join("ssh-agent.socket") == *path);
                if !ssh_login
                    && managed
                    && let Some((loaded, Agent::Loaded)) = choose(host.candidates().await).await
                {
                    use_agent(child, &loaded);
                    return;
                }
                warn_empty(path);
                return;
            }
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
    if let Some((path, state)) = choose(host.candidates().await).await {
        use_agent(child, &path);
        if state == Agent::Empty {
            warn_empty(&path);
        }
    } else if inherited.is_some() {
        super::warn(
            "SSH_AUTH_SOCK is unreachable and no usable desktop SSH agent was found. Starting without an SSH agent.",
        );
    }
}

fn use_agent(child: &mut Command, path: &Path) {
    child.env("SSH_AUTH_SOCK", path).env_remove("SSH_AGENT_PID");
    super::info(&format!("Using SSH agent at {}", path.display()));
}

fn warn_empty(path: &Path) {
    super::warn(&format!(
        "SSH agent at {} has no identities. Load your deployment key into this socket with ssh-add before using SSH.",
        path.display()
    ));
}

async fn choose(paths: Vec<PathBuf>) -> Option<(PathBuf, Agent)> {
    let mut empty = None;
    for path in paths {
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
            let host = match std::env::var("TEST_HOST").as_deref() {
                Ok("mac") => Host::Mac,
                Ok("linux") => Host::Linux,
                Ok("wsl") => Host::Wsl,
                _ => Host::current(),
            };
            configure(&mut backend, host).await;
            let output = backend.output().unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
            return;
        }

        run_cases();
    }

    fn run_cases() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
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
            "launchctl",
            r#"[ "$*" = "getenv SSH_AUTH_SOCK" ] || exit 2
            printf '%s\n' "$TEST_DESKTOP""#,
        );
        install(
            "ssh-add",
            r#"
            [ "$1" = -l ] || exit 2
            case "$SSH_AUTH_SOCK" in
                */bad-relay) exit 1 ;;
                */ssh-agent.socket) [ "$TEST_EMPTY_SYSTEMD" = yes ] || exit 0; echo 'The agent has no identities.'; exit 1 ;;
                */empty|*/herdr.sock.agent) echo 'The agent has no identities.'; exit 1 ;;
                *) exit 0 ;;
            esac"#,
        );
        let _listeners = ["forwarded", "bad-relay", "empty", "ssh-agent.socket"]
            .map(|name| UnixListener::bind(dir.join(name)).unwrap());
        symlink("herdr.sock.unavailable", dir.join("stale-herdr.sock.agent")).unwrap();
        std::fs::create_dir(dir.join(".ssh")).unwrap();
        let _home_bridge = UnixListener::bind(dir.join(".ssh/wsl2-ssh-agent.sock")).unwrap();
        let _runtime_bridge = UnixListener::bind(dir.join("wsl2-ssh-agent.sock")).unwrap();
        let _custom = UnixListener::bind(dir.join("custom agent.sock")).unwrap();
        let _herdr = UnixListener::bind(dir.join("herdr.sock.agent")).unwrap();
        for (host, inherited, desktop, selected) in [
            ("linux", "forwarded", "empty", "forwarded"),
            ("linux", "empty", "forwarded", "empty"),
            ("linux", "empty", "empty", "empty"),
            ("linux", "ssh-agent.socket", "forwarded", "forwarded"),
            ("linux", "herdr.sock.agent", "forwarded", "forwarded"),
            ("linux", "herdr.sock.agent", "forwarded", "herdr.sock.agent"),
            ("linux", "herdr.sock.agent", "empty", "herdr.sock.agent"),
            ("linux", "stale-herdr.sock.agent", "empty", "empty"),
            ("linux", "bad-relay", "empty", "ssh-agent.socket"),
            ("linux", "", "missing", "ssh-agent.socket"),
            (
                "mac",
                "stale-herdr.sock.agent",
                "custom agent.sock",
                "custom agent.sock",
            ),
            ("mac", "forwarded", "empty", "forwarded"),
            ("mac", "bad-relay", "missing", ""),
            ("wsl", "herdr.sock.agent", "empty", "wsl2-ssh-agent.sock"),
            ("wsl", "custom agent.sock", "empty", "custom agent.sock"),
            ("wsl", "", "missing", ".ssh/wsl2-ssh-agent.sock"),
        ] {
            assert_selection(dir, host, inherited, desktop, selected);
        }
    }

    fn assert_selection(dir: &Path, host: &str, inherited: &str, desktop: &str, selected: &str) {
        let mut test = Command::new(std::env::current_exe().unwrap());
        test.args([
            "--exact",
            "ops::ssh_agent::tests::startup_socket",
            "--nocapture",
        ])
        .env_clear()
        .env("PATH", dir)
        .env("HOME", dir)
        .env("TEST_HOST", host)
        .env("XDG_RUNTIME_DIR", dir)
        .env("TEST_DESKTOP", dir.join(desktop))
        .env("SSH_AGENT_PID", "123")
        .env(
            "TEST_OCTIPUS_EXPECT_SOCKET",
            format!(
                "{}|{}",
                if selected.is_empty() {
                    PathBuf::new()
                } else {
                    dir.join(selected)
                }
                .display(),
                if selected == inherited { "123" } else { "" }
            ),
        );
        if selected.starts_with(".ssh/") {
            test.env_remove("XDG_RUNTIME_DIR");
        }
        if host == "linux" && desktop == "empty" && inherited.ends_with("herdr.sock.agent") {
            test.env("TEST_LEGACY", "yes")
                .env("TEST_EMPTY_SYSTEMD", "yes");
        }
        if inherited == "herdr.sock.agent" && desktop == "forwarded" && selected == inherited {
            test.env("SSH_CONNECTION", "forwarded fixture");
        }
        if inherited == "ssh-agent.socket" {
            test.env("TEST_EMPTY_SYSTEMD", "yes");
        }
        if !inherited.is_empty() {
            test.env("SSH_AUTH_SOCK", dir.join(inherited));
        }
        let output = test.output().unwrap();
        if ["empty", "herdr.sock.agent"].contains(&selected) {
            let output = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.contains(&format!(
                    "SSH agent at {} has no identities",
                    dir.join(selected).display()
                )),
                "{output}"
            );
        }
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "inherited {inherited}: {output:?}"
        );
    }
}
