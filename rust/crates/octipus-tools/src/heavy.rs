//! Known issue #92: builds and test runs of all agents share a few slots, and
//! none starts while disk space or memory is short.
//!
//! A slot is a file locked while the command runs. The lock is the kernel's:
//! it ends with its holder, so a crash leaves nothing to clean up, and it
//! needs only read access, so it also works from inside a vendor's sandbox.
//! The shell tool and the verification checks hold a slot themselves. A
//! vendor CLI runs its own commands: its pre-tool hook ([`hook_output`]) waits
//! for a free slot and puts [`wait_command`] in front of the command.
//!
//! This is a guard against overload, not a security boundary: what cannot be
//! read or locked lets the command through.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use rustix::fs::FlockOperation;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::shell::policy::{basename, command_positions};

/// Carries [`HeavyLimits`] to the hook of a vendor CLI and its commands.
pub const HEAVY_ENV: &str = "OCTIPUS_HEAVY";
/// `octipus heavy-wait <shell pid>`.
pub const WAIT_ARG: &str = "heavy-wait";
/// `octipus heavy-hold <shell pid>`, the slot's lock on stdin.
pub const HOLD_ARG: &str = "heavy-hold";

/// How long a command waits for a slot before it is refused.
pub const WAIT: Duration = Duration::from_mins(8);
/// In front of a vendor's command, whose own time limit already runs; the
/// hook did the long wait.
const SHORT_WAIT: Duration = Duration::from_mins(1);
const POLL: Duration = Duration::from_millis(500);
/// `EX_TEMPFAIL`: the command did not run and may be tried again.
const REFUSED: i32 = 75;

/// `agent.heavyCommand*`. The default limits nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavyLimits {
    /// Commands at once; 0 = no limit.
    pub max: u32,
    pub min_free_disk_mb: u64,
    pub min_free_memory_mb: u64,
    /// The folder of the slot files, shared by every process of the install.
    pub dir: PathBuf,
}

/// A place among the running heavy commands, free again on drop.
#[derive(Debug)]
pub struct Slot(File);

impl HeavyLimits {
    /// From the settings, with the slots under `home`.
    #[must_use]
    pub fn from_settings(get: impl Fn(&str) -> Option<u64>, home: &Path) -> Self {
        Self {
            max: get("agent.heavyCommandLimit")
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(2),
            min_free_disk_mb: get("agent.heavyCommandMinFreeDiskMb").unwrap_or(2048),
            min_free_memory_mb: get("agent.heavyCommandMinFreeMemoryMb").unwrap_or(512),
            dir: home.join(".octipus").join("heavy"),
        }
    }

    /// The value of [`HEAVY_ENV`]; the slot files exist afterwards, for a
    /// command whose sandbox may not write them.
    #[must_use]
    pub fn to_env(&self) -> String {
        for n in 0..self.max {
            drop(self.open(n));
        }
        json!(self).to_string()
    }

    fn from_env() -> Option<Self> {
        serde_json::from_str(&std::env::var(HEAVY_ENV).ok()?).ok()
    }

    fn open(&self, n: u32) -> std::io::Result<File> {
        let path = self.dir.join(format!("slot-{n}"));
        File::open(&path).or_else(|_| {
            std::fs::create_dir_all(&self.dir)?;
            // Not truncated: another command may hold it.
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
        })
    }

    /// `Ok(None)`: every slot is taken.
    fn take(&self) -> std::io::Result<Option<Slot>> {
        for n in 0..self.max {
            let file = self.open(n)?;
            match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(Slot(file))),
                Err(rustix::io::Errno::WOULDBLOCK) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    /// Why no build may start now for want of disk space or memory.
    fn shortage(&self, cwd: &Path) -> Option<String> {
        let short = |what: &str, free: u64, min: u64, key: &str| {
            (free < min).then(|| {
                format!(
                    "Not started: only {free} MB of {what} free, and builds and test runs need at least {min} MB ({key}). Free some first, for example by deleting build output that is no longer needed, or tell the user."
                )
            })
        };
        free_disk_mb(cwd)
            .and_then(|free| {
                short(
                    "disk space",
                    free,
                    self.min_free_disk_mb,
                    "agent.heavyCommandMinFreeDiskMb",
                )
            })
            .or_else(|| {
                short(
                    "memory",
                    free_memory_mb()?,
                    self.min_free_memory_mb,
                    "agent.heavyCommandMinFreeMemoryMb",
                )
            })
    }

    /// Wait for a slot for `command`, if it is a heavy one.
    ///
    /// # Errors
    /// Why the command must not start: too little disk space or memory, or
    /// every slot stayed taken.
    pub fn admit(
        &self,
        command: &str,
        cwd: &Path,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Slot>, String> {
        if !is_heavy(command) {
            return Ok(None);
        }
        self.admit_within(WAIT, cwd, cancelled)
    }

    fn admit_within(
        &self,
        wait: Duration,
        cwd: &Path,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Slot>, String> {
        let until = Instant::now() + wait;
        loop {
            // Judged again after a wait: the others used some up meanwhile.
            if let Some(why) = self.shortage(cwd) {
                return Err(why);
            }
            if cancelled() {
                return Err("Not started: the run was cancelled.".into());
            }
            if self.max == 0 {
                return Ok(None);
            }
            match self.take() {
                Ok(Some(slot)) => return Ok(Some(slot)),
                Ok(None) if Instant::now() >= until => {
                    return Err(format!(
                        "Not started: {} builds or test runs of other agents are still running, the most allowed at once (agent.heavyCommandLimit). Do other work first, then run this command again.",
                        self.max
                    ));
                }
                Ok(None) => std::thread::sleep(POLL.min(wait)),
                Err(err) => {
                    tracing::warn!(%err, dir = %self.dir.display(), "No slot for a heavy command; it runs without one");
                    return Ok(None);
                }
            }
        }
    }
}

fn free_disk_mb(cwd: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(cwd).ok()?;
    Some(s.f_bavail.saturating_mul(s.f_frsize) / (1024 * 1024))
}

/// `MemAvailable`; `None` where there is no `/proc` (macOS).
// ponytail: the machine's memory, not a container's own limit; read the
// cgroup too when a container install runs out.
fn free_memory_mb() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kb: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024)
}

/// Does `command` build or test a project? A command that stays up (a dev
/// server, `cargo run`, a watcher) is not one: it would keep its slot.
#[must_use]
pub fn is_heavy(command: &str) -> bool {
    command_positions(command)
        .iter()
        .any(|c| heavy_argv(&c.split_whitespace().collect::<Vec<_>>()))
}

fn heavy_argv(argv: &[&str]) -> bool {
    let Some((head, rest)) = argv.split_first() else {
        return false;
    };
    let asks = |w: &&str| matches!(*w, "--version" | "--help" | "-h" | "--watch" | "--watchall");
    if rest.iter().any(asks) {
        return false;
    }
    let has = |names: &[&str]| rest.iter().any(|w| names.contains(w));
    let script = |w: &&str| {
        ["build", "test", "e2e"].iter().any(|s| {
            w.strip_prefix(s)
                .is_some_and(|r| r.is_empty() || r.starts_with(':'))
        })
    };
    match basename(head).as_str() {
        "cargo" => {
            let sub = rest.iter().find(|w| !w.starts_with(['+', '-']));
            sub.is_some_and(|s| {
                [
                    "build",
                    "b",
                    "test",
                    "t",
                    "nextest",
                    "check",
                    "c",
                    "clippy",
                    "bench",
                    "doc",
                    "install",
                    "llvm-cov",
                    "tarpaulin",
                ]
                .contains(s)
            })
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            rest.iter().any(script)
                || rest
                    .iter()
                    .position(|w| matches!(*w, "exec" | "dlx"))
                    .is_some_and(|i| heavy_argv(&rest[i + 1..]))
        }
        "npx" | "bunx" => {
            let tool = rest.iter().position(|w| !w.starts_with('-'));
            tool.is_some_and(|i| heavy_argv(&rest[i..]))
        }
        "playwright" => has(&["test"]),
        "next" | "vite" => has(&["build"]),
        "go" | "swift" | "dotnet" | "bazel" | "bazelisk" => {
            has(&["build", "test", "vet", "install", "publish"])
        }
        "docker" | "podman" => {
            // `docker compose build`, `docker buildx build`, `docker compose up --build`.
            let sub = rest.iter().find(|w| !w.starts_with('-'));
            has(&["--build"])
                || matches!(sub, Some(&"build"))
                || (matches!(sub, Some(&("compose" | "buildx" | "image"))) && has(&["build"]))
        }
        "cmake" => has(&["--build"]),
        "python" | "python3" => rest.first() == Some(&"-m") && rest.get(1) == Some(&"pytest"),
        "vitest" | "jest" | "tsc" | "webpack" | "pytest" | "tox" | "nox" | "gradle" | "gradlew"
        | "mvn" | "mvnw" | "make" | "ninja" | "ctest" | "xcodebuild" => true,
        _ => false,
    }
}

/// The line in front of a vendor's command: it takes the slot, and a helper
/// keeps it until the shell that runs the command has ended. The command
/// itself stays as it was, in the same shell.
///
/// Only a refusal stops it: a sandbox without the program lets it run.
fn wait_command(exe: &Path, command: &str) -> String {
    let exe = exe.to_string_lossy().replace('\'', r"'\''");
    format!("'{exe}' {WAIT_ARG} $$; [ $? -ne {REFUSED} ] || exit {REFUSED}\n{command}")
}

/// Make a `Bash` call of a vendor, which Octipus just allowed, hold a slot.
pub fn hold_slot(input: &mut serde_json::Map<String, Value>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if let Some(Value::String(command)) = input.get_mut("command")
        && is_heavy(command)
    {
        *command = wait_command(&exe, command);
    }
}

/// The heavy-command part of the pre-tool hook: the vendor's payload in, its
/// answer (or nothing) out. It waits here, before the vendor's own time limit
/// for the command begins.
#[must_use]
pub fn hook_output(raw: &str) -> String {
    let (Some(limits), Ok(exe)) = (HeavyLimits::from_env(), std::env::current_exe()) else {
        return String::new();
    };
    hook_answer(raw, &limits, &exe, WAIT)
}

fn hook_answer(raw: &str, limits: &HeavyLimits, exe: &Path, wait: Duration) -> String {
    let Ok(input) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    let agy = input["toolCall"].is_object();
    let command = if agy {
        &input["toolCall"]["args"]["CommandLine"]
    } else {
        &input["tool_input"]["command"]
    };
    let Some(command) = command.as_str().filter(|c| is_heavy(c)) else {
        return String::new();
    };
    let cwd = PathBuf::from(input["cwd"].as_str().unwrap_or("."));
    match limits.admit_within(wait, &cwd, || false) {
        Err(why) if agy => json!({ "decision": "deny", "reason": why }).to_string(),
        Err(why) => json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse",
            "permissionDecision": "deny", "permissionDecisionReason": why } })
        .to_string(),
        Ok(None) => String::new(),
        // Free now, and freed again here: the line in front takes it.
        Ok(Some(_)) => {
            // Codex names its turn, and takes changed input only with
            // `allow`; Octipus starts it with approvals off, and its sandbox
            // still holds. Claude checks its permission rules against the
            // changed command, so it is changed only where none can refuse it;
            // where Claude asks, Octipus's answer changes it (`hold_slot`).
            let codex = input["turn_id"].is_string();
            if agy
                || input["tool_name"] != "Bash"
                || !(codex || input["permission_mode"] == "bypassPermissions")
            {
                return String::new();
            }
            let mut changed = input["tool_input"].clone();
            changed["command"] = json!(wait_command(exe, command));
            let mut out = json!({ "hookEventName": "PreToolUse", "updatedInput": changed });
            if codex {
                out["permissionDecision"] = json!("allow");
            }
            json!({ "hookSpecificOutput": out }).to_string()
        }
    }
}

/// `octipus heavy-wait <shell pid>` and `octipus heavy-hold <shell pid>`;
/// the exit code.
#[must_use]
pub fn run(mode: &str, shell: &str) -> i32 {
    let Ok(pid) = shell.parse::<u32>() else {
        return 0;
    };
    if mode == HOLD_ARG {
        while alive(pid) {
            std::thread::sleep(POLL);
        }
        return 0;
    }
    let (Some(limits), Ok(exe)) = (HeavyLimits::from_env(), std::env::current_exe()) else {
        return 0;
    };
    match limits.admit_within(SHORT_WAIT, Path::new("."), || false) {
        Err(why) => {
            eprintln!("{why}");
            REFUSED
        }
        Ok(None) => 0,
        Ok(Some(Slot(file))) => {
            use std::os::unix::process::CommandExt as _;
            // Its own group: the vendor waits for the command, not for this.
            let held = std::process::Command::new(exe)
                .args([HOLD_ARG, shell])
                .stdin(file)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn();
            if let Err(err) = held {
                eprintln!("octipus: this command runs without a build slot: {err}");
            }
            0
        }
    }
}

fn alive(pid: u32) -> bool {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    pid.is_some_and(|p| {
        // Another user's process answers EPERM: it exists.
        !matches!(
            rustix::process::test_kill_process(p),
            Err(rustix::io::Errno::SRCH)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(dir: &Path, max: u32) -> HeavyLimits {
        HeavyLimits {
            max,
            dir: dir.join("slots"),
            ..HeavyLimits::default()
        }
    }

    #[test]
    fn builds_and_test_runs_are_heavy_issue92() {
        for c in [
            "cargo test",
            "cargo +nightly build --release",
            "cd rust && RUSTFLAGS=-g timeout 600 cargo nextest run --workspace",
            "bash -c 'cargo clippy --all-targets'",
            "npm test",
            "npm run build --workspace web",
            "npm run test:unit",
            "pnpm --filter web build",
            "npx -y playwright test",
            "./gradlew assembleDebug",
            "/usr/bin/make -j8",
            "go test ./...",
            "docker build -t x .",
            "docker compose up --build -d",
            "python3 -m pytest -q",
            "cargo test 2>&1 | tail -5",
        ] {
            assert!(is_heavy(c), "{c}");
        }
        for c in [
            "ls",
            "cargo --version",
            "cargo run",
            "cargo fmt --all",
            "npm run dev",
            "npm install",
            "npx vitest --watch",
            "git commit -m 'cargo test passes'",
            "grep -rn 'cargo test' docs",
            "echo make",
            "docker ps",
            "docker run build",
        ] {
            assert!(!is_heavy(c), "{c}");
        }
    }

    /// With the limit at 2, three agents that start a gate at once run at
    /// most two at a time, and all of them get their turn.
    #[test]
    fn three_builds_run_two_at_a_time_issue92() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (now, peak, ran) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    let slot = limits(dir.path(), 2)
                        .admit("cargo test", dir.path(), || false)
                        .unwrap();
                    assert!(slot.is_some());
                    peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                    now.fetch_sub(1, Ordering::SeqCst);
                    ran.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(peak.into_inner(), 2);
        assert_eq!(ran.into_inner(), 3);
    }

    #[test]
    fn a_full_or_short_machine_refuses_with_the_reason_issue92() {
        let dir = tempfile::tempdir().unwrap();
        let one = limits(dir.path(), 1);
        let held = one.take().unwrap().unwrap();
        let wait = Duration::from_millis(50);
        let why = one.admit_within(wait, dir.path(), || false).unwrap_err();
        assert!(why.contains("agent.heavyCommandLimit"), "{why}");
        // A command that is not heavy does not wait, nor does a cancelled run.
        assert!(one.admit("ls", dir.path(), || false).unwrap().is_none());
        let why = one.admit("make", dir.path(), || true).unwrap_err();
        assert!(why.contains("cancelled"), "{why}");
        drop(held);
        assert!(one.take().unwrap().is_some());

        let disk = HeavyLimits {
            min_free_disk_mb: u64::MAX,
            ..HeavyLimits::default()
        };
        let why = disk.admit("make", dir.path(), || false).unwrap_err();
        assert!(why.contains("disk space"), "{why}");
        if cfg!(target_os = "linux") {
            let memory = HeavyLimits {
                min_free_memory_mb: u64::MAX,
                ..HeavyLimits::default()
            };
            let why = memory.admit("make", dir.path(), || false).unwrap_err();
            assert!(why.contains("of memory free"), "{why}");
        }
        // Without limits nothing is refused.
        assert!(
            HeavyLimits::default()
                .admit("make", dir.path(), || false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_hook_answers_each_vendor_issue92() {
        let dir = tempfile::tempdir().unwrap();
        let one = limits(dir.path(), 1);
        let ask = |v: Value| {
            hook_answer(
                &v.to_string(),
                &one,
                Path::new("/opt/it's/octipus"),
                Duration::from_millis(50),
            )
        };
        let claude = |mode: &str, command: &str| {
            json!({ "tool_name": "Bash", "permission_mode": mode, "cwd": dir.path(),
                "tool_input": { "command": command, "timeout": 5000 } })
        };
        assert_eq!(ask(claude("bypassPermissions", "ls")), "");
        let out: Value =
            serde_json::from_str(&ask(claude("bypassPermissions", "cd x && make"))).unwrap();
        let out = &out["hookSpecificOutput"];
        assert_eq!(
            out["updatedInput"]["command"],
            "'/opt/it'\\''s/octipus' heavy-wait $$; [ $? -ne 75 ] || exit 75\ncd x && make"
        );
        assert_eq!(out["updatedInput"]["timeout"], 5000, "other fields stay");
        assert!(out.get("permissionDecision").is_none(), "{out}");
        // Its rules judge the command as the agent wrote it.
        assert_eq!(ask(claude("acceptEdits", "make")), "");
        let mut codex = claude("default", "make");
        codex["turn_id"] = json!("t");
        let out: Value = serde_json::from_str(&ask(codex)).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "allow");

        let _held = one.take().unwrap().unwrap();
        let out: Value = serde_json::from_str(&ask(claude("acceptEdits", "make"))).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        let agy = json!({ "toolCall": { "args": { "CommandLine": "make" } } });
        let out: Value = serde_json::from_str(&ask(agy)).unwrap();
        assert_eq!(out["decision"], "deny");
    }
}
