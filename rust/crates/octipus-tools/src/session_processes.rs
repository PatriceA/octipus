//! The background commands each session started (`shell.run_background`, a
//! dev server among them) and that still run, so that a settling session can
//! stop them. Kept in memory: after a restart of the server nothing is known
//! of the earlier ones, and nothing unknown is ever signalled.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Tracked {
    key: u64,
    session: String,
    /// `None` until the process is spawned.
    pid: Option<u32>,
    command: String,
    /// The process here only carries a command that runs on another machine.
    remote: bool,
}

static RUNNING: LazyLock<Mutex<Vec<Tracked>>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(1);
/// How long a process has to end by itself before it is killed.
const GRACE: Duration = Duration::from_secs(3);

fn running() -> MutexGuard<'static, Vec<Tracked>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One command's entry, gone when this is dropped (the process exited, or it
/// never started).
#[derive(Debug)]
pub struct Entry(u64);

impl Drop for Entry {
    fn drop(&mut self) {
        running().retain(|t| t.key != self.0);
    }
}

/// An entry for a command `session` is about to start. `command` is what the
/// owner reads, so it comes redacted.
#[must_use]
pub fn starting(session: &str, command: String, remote: bool) -> (u64, Entry) {
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    running().push(Tracked {
        key,
        session: session.to_owned(),
        pid: None,
        command,
        remote,
    });
    (key, Entry(key))
}

/// The process of entry `key`; nothing if it has already exited.
pub fn started(key: u64, pid: Option<u32>) {
    if let Some(t) = running().iter_mut().find(|t| t.key == key) {
        t.pid = pid;
    }
}

/// What became of one command [`stop`] was asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub command: String,
    pub pid: u32,
    pub outcome: StopOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    /// It runs on another machine; stopping the carrier would not stop it.
    Remote,
    /// Still there after it was killed.
    StillRunning,
}

/// Signal the group of entry `key` while its process has not been waited for,
/// so its id is still its own. `false` when it has exited.
fn signal(key: u64, force: bool) -> bool {
    let all = running();
    let Some(pid) = all
        .iter()
        .find(|t| t.key == key)
        .and_then(|t| t.pid)
        .and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    let signal = if force {
        rustix::process::Signal::KILL
    } else {
        rustix::process::Signal::TERM
    };
    // Gone already: the waiting thread has yet to remove the entry.
    let _ = rustix::process::kill_process_group(pid, signal);
    true
}

fn until(end: Instant, done: impl Fn() -> bool) -> bool {
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn gone(keys: &[u64], within: Duration) -> bool {
    until(Instant::now() + within, || {
        !running().iter().any(|t| keys.contains(&t.key))
    })
}

/// Kill what is left of the groups of commands that have exited: a child of
/// theirs that did not end with them. A group's id stays its own while it has
/// a member.
fn end_groups(pids: &[u32]) {
    let groups: Vec<_> = pids
        .iter()
        .filter_map(|p| i32::try_from(*p).ok())
        .filter_map(rustix::process::Pid::from_raw)
        .collect();
    until(Instant::now() + GRACE, || {
        groups
            .iter()
            .all(|g| rustix::process::test_kill_process_group(*g).is_err())
    });
    for group in groups {
        // No such group: everything in it has ended.
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
}

/// Stop what `session` started and still runs: asked to end, then killed.
/// Blocking, a few seconds at most. No other session's and no other
/// process's is touched.
#[must_use]
pub fn stop(session: &str) -> Vec<Stopped> {
    if session.is_empty() {
        return Vec::new();
    }
    let mine: Vec<Tracked> = running()
        .iter()
        .filter(|t| t.session == session && t.pid.is_some())
        .cloned()
        .collect();
    let local: Vec<u64> = mine.iter().filter(|t| !t.remote).map(|t| t.key).collect();
    for key in &local {
        signal(*key, false);
    }
    if !gone(&local, GRACE) {
        for key in &local {
            signal(*key, true);
        }
        gone(&local, GRACE);
    }
    let pids: Vec<u32> = mine
        .iter()
        .filter(|t| !t.remote)
        .filter_map(|t| t.pid)
        .collect();
    end_groups(&pids);
    mine.into_iter()
        .filter_map(|t| {
            let outcome = if t.remote {
                StopOutcome::Remote
            } else if running().iter().any(|r| r.key == t.key) {
                StopOutcome::StillRunning
            } else {
                StopOutcome::Stopped
            };
            Some(Stopped {
                pid: t.pid?,
                command: t.command,
                outcome,
            })
        })
        .collect()
}
