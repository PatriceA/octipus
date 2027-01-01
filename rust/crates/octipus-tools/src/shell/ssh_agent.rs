//! The SSH agent shell commands use when `security.shellSshAgent` is on.
//!
//! The inherited agent is used when it holds a key. Otherwise Octipus runs its
//! own agent with the user's standard keys, so SSH works without `ssh-add`.
//! Keys are never added to the inherited agent: it can be forwarded from
//! another machine, which would then receive the private key.

use std::io;
use std::os::unix::fs::FileTypeExt as _;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(2);
/// Keys `ssh` itself tries by default, without hardware keys (they need a touch).
const KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

/// Octipus's own agent; its folder is private to the user. `child` is the
/// command the agent serves, not the agent, which can die on its own.
struct Own {
    child: Child,
    dir: tempfile::TempDir,
}

impl Drop for Own {
    fn drop(&mut self) {
        // Ends the child, and with it the agent.
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

static OWN: Mutex<Option<Own>> = Mutex::new(None);

pub(super) fn is_socket(path: &str) -> bool {
    path.starts_with('/') && std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

/// A program with nothing of the backend's environment but what it needs.
fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    c.env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in ["PATH", "HOME"] {
        if let Some(v) = std::env::var_os(name) {
            c.env(name, v);
        }
    }
    c
}

/// Runs `ssh-add` at most [`LIMIT`]: a broken relay accepts and never answers.
// ponytail: blocks the calling thread for some milliseconds per command (2 s
// with a hung relay), only with the setting on; cache the answer if it shows.
fn ssh_add(socket: &str, args: &[&Path]) -> io::Result<Output> {
    let mut child = command("ssh-add")
        .args(args)
        .env("SSH_AUTH_SOCK", socket)
        // A key with a passphrase is skipped; never ask on a terminal.
        .env("SSH_ASKPASS", "false")
        .env("SSH_ASKPASS_REQUIRE", "force")
        .spawn()?;
    let end = Instant::now() + LIMIT;
    while child.try_wait()?.is_none() {
        if Instant::now() >= end {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    child.wait_with_output()
}

#[derive(PartialEq, Eq, Debug)]
enum State {
    Loaded,
    Empty,
    Dead,
}

/// What the agent answers; `Err` when `ssh-add` is not installed.
fn state(socket: &str) -> io::Result<State> {
    Ok(match ssh_add(socket, &[Path::new("-l")])?.status.code() {
        Some(0) => State::Loaded,
        Some(1) => State::Empty,
        _ => State::Dead,
    })
}

fn start_own() -> io::Result<Own> {
    // Not under /tmp where there is a choice: firejail hides the real /tmp.
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = tempfile::Builder::new()
        .prefix("octipus-ssh-")
        .tempdir_in(parent)?;
    let socket = dir.path().join("agent");
    // `cat` ends when the backend's end of the pipe closes, however the
    // backend ended. The folder then goes, and the agent within seconds.
    let mut child = command("ssh-agent")
        .arg("-a")
        .arg(&socket)
        .args(["sh", "-c", r#"cat; rm -rf -- "$0""#])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .spawn()?;
    let end = Instant::now() + LIMIT;
    while !is_socket(&socket.to_string_lossy()) {
        if Instant::now() >= end || child.try_wait()?.is_some() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("ssh-agent did not start"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(Own { child, dir })
}

/// The socket of Octipus's own agent, started and loaded as needed.
fn own(ssh_dir: &Path) -> io::Result<String> {
    let mut own = OWN.lock().unwrap_or_else(PoisonError::into_inner);
    let path = |o: &Own| o.dir.path().join("agent").to_string_lossy().into_owned();
    let mut now = match own.as_ref() {
        Some(o) => state(&path(o))?,
        None => State::Dead,
    };
    if now == State::Dead {
        // Never started, or killed meanwhile.
        *own = None;
        let started = start_own()?;
        now = state(&path(&started))?;
        *own = Some(started);
    }
    let Some(socket) = own.as_ref().map(path) else {
        return Err(io::Error::other("no agent"));
    };
    if now != State::Loaded {
        let keys: Vec<_> = KEYS
            .iter()
            .map(|k| ssh_dir.join(k))
            .filter(|p| p.is_file())
            .collect();
        // One call per key: one that cannot be read does not stop the others.
        for key in &keys {
            ssh_add(&socket, &[key])?;
        }
        if keys.is_empty() || state(&socket)? != State::Loaded {
            tracing::debug!("no standard SSH key without a passphrase to load");
        }
    }
    Ok(socket)
}

/// The agent socket for a command: `inherited` when it holds a key, else
/// Octipus's own. Without any loadable key the agent is empty and `ssh`
/// reports the refusal; other commands are not affected.
///
/// # Errors
/// There is no inherited agent and none can be started.
pub(super) fn socket(inherited: &str, ssh_dir: &Path) -> Result<String, String> {
    let usable = is_socket(inherited);
    if usable && state(inherited).map_or(true, |s| s == State::Loaded) {
        return Ok(inherited.to_owned());
    }
    match own(ssh_dir) {
        Ok(socket) => Ok(socket),
        Err(_) if usable => Ok(inherited.to_owned()),
        Err(e) => Err(format!(
            "SSH agent forwarding is enabled, but no SSH agent could be started ({e}). Install the OpenSSH client or turn off security.shellSshAgent."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(path: &Path, passphrase: &str) {
        assert!(
            command("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", passphrase, "-f"])
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn an_empty_or_missing_agent_is_replaced_by_one_with_the_standard_keys() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path();
        // The user's own agent, empty.
        let theirs = start_own().unwrap();
        let inherited = theirs.dir.path().join("agent");
        let inherited = inherited.to_str().unwrap();

        // No key at all: an agent all the same, so other commands still run.
        let empty = socket("", ssh).unwrap();
        assert_eq!(state(&empty).unwrap(), State::Empty);

        // A key with a passphrase is skipped without a question, and does
        // not keep the next one from loading.
        key(&ssh.join("id_ed25519"), "secret");
        assert_eq!(state(&socket("", ssh).unwrap()).unwrap(), State::Empty);
        key(&ssh.join("id_rsa"), "");
        for given in ["", "relative", "/nonexistent", inherited] {
            let used = socket(given, ssh).unwrap();
            assert_eq!(used, empty, "one own agent, for {given:?}");
            assert_eq!(state(&used).unwrap(), State::Loaded);
        }
        assert_eq!(
            state(inherited).unwrap(),
            State::Empty,
            "no key goes into the user's agent"
        );

        // A killed agent is replaced, whether or not its socket is left.
        for signal in ["-TERM", "-KILL"] {
            let old = socket("", ssh).unwrap();
            let killed = command("pkill")
                .args([signal, "-f", &format!("ssh-agent -a {old} ")])
                .status()
                .unwrap();
            assert!(killed.success());
            std::thread::sleep(Duration::from_millis(200));
            let new = socket("", ssh).unwrap();
            assert_ne!(new, old);
            assert_eq!(state(&new).unwrap(), State::Loaded);
            assert!(!Path::new(&old).parent().unwrap().exists());
        }

        // With a key in it the user's agent is used.
        ssh_add(inherited, &[&ssh.join("id_rsa")]).unwrap();
        assert_eq!(socket(inherited, ssh).unwrap(), inherited);
    }
}
