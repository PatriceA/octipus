//! What a killed server left running. On a normal stop
//! [`super::exec::reap_live_groups`] ends the commands under way; a killed
//! server cannot, and nobody reads their result any more while a resumed run
//! does the work again. So every such process group carries the server that
//! started it in its environment, and the next one to start ends those whose
//! server has gone. A background command is meant to stay and has no mark.

use std::sync::LazyLock;

/// `<pid namespace> <pid> <start time>` of the server.
pub const MARK: &str = "OCTIPUS_STARTED_BY";

static MINE: LazyLock<String> = LazyLock::new(|| {
    i32::try_from(std::process::id())
        .ok()
        .and_then(mark)
        .unwrap_or_default()
});

/// The server's mark, for the environment of a process group it waits for.
#[must_use]
pub fn mine() -> (&'static str, &'static str) {
    (MARK, &MINE)
}

/// The numbers of `/proc/<pid>/stat` after its state: parent, group, session
/// and so on. None once the process is gone, and without `/proc`.
fn stat(pid: i32) -> Option<Vec<u64>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name before it may hold spaces and brackets.
    let (state, rest) = stat.get(stat.rfind(')')? + 2..)?.split_once(' ')?;
    (!matches!(state, "Z" | "X")).then(|| {
        rest.split(' ')
            .map(|n| n.trim().parse().unwrap_or(0))
            .collect()
    })
}

fn mark(pid: i32) -> Option<String> {
    let own = std::fs::read_link("/proc/self/ns/pid").ok()?;
    let started = *stat(pid)?.get(18)?;
    Some(format!("{} {pid} {started}", own.display()))
}

/// Whether the server that left this mark has gone. One in another pid
/// namespace (a container that shares these processes) cannot be told.
fn gone(theirs: &str) -> bool {
    let Ok(own) = std::fs::read_link("/proc/self/ns/pid") else {
        return false;
    };
    let mut parts = theirs.split(' ');
    parts.next() == own.to_str()
        && parts
            .next()
            .and_then(|pid| pid.parse().ok())
            .is_some_and(|pid| mark(pid).as_deref() != Some(theirs))
}

/// End the groups of servers that have gone; returns how many.
// ponytail: Linux only, as the mark is read from /proc.
pub fn stop() -> usize {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut stopped = 0;
    for process in processes.flatten() {
        let name = process.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<i32>().ok()) else {
            continue;
        };
        let (group, session) = match stat(pid).as_deref() {
            Some([_, group, session, ..]) => (*group, *session),
            _ => continue,
        };
        // Only the group's leader: what a finished command left on purpose
        // (`nohup … &`) has none, and a daemon leads a session of its own.
        let leads = u64::try_from(pid).unwrap_or_default();
        if group != leads || session == leads {
            continue;
        }
        let Ok(environment) = std::fs::read(process.path().join("environ")) else {
            continue;
        };
        let theirs = environment
            .split(|b| *b == 0)
            .find_map(|v| v.strip_prefix(MARK.as_bytes())?.strip_prefix(b"="))
            .and_then(|v| std::str::from_utf8(v).ok());
        if theirs.is_some_and(gone)
            && let Some(group) = rustix::process::Pid::from_raw(pid)
            && rustix::process::kill_process_group(group, rustix::process::Signal::KILL).is_ok()
        {
            stopped += 1;
        }
    }
    stopped
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command};
    use std::time::Duration;

    use super::*;

    fn sleeper(mark: &str) -> Child {
        let mut command = Command::new("sleep");
        command.arg("60").env(MARK, mark).process_group(0);
        command.spawn().unwrap()
    }

    #[test]
    fn only_a_gone_servers_group_is_stopped() {
        let mut server = Command::new("sleep").arg("60").spawn().unwrap();
        let theirs = mark(server.id().try_into().unwrap()).unwrap();
        server.kill().unwrap();
        server.wait().unwrap();
        let elsewhere = theirs.replace("pid:[", "pid:[9");

        let mut left = sleeper(&theirs);
        let mut others = [mine().1, elsewhere.as_str(), ""].map(sleeper);
        assert!(stop() >= 1);
        assert!(!left.wait().unwrap().success());
        std::thread::sleep(Duration::from_millis(100));
        for other in &mut others {
            let running = other.try_wait().unwrap().is_none();
            other.kill().unwrap();
            other.wait().unwrap();
            assert!(running);
        }
    }
}
