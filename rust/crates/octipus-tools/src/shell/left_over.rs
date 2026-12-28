//! What a killed server left running. On a normal stop
//! [`super::exec::reap_live_groups`] ends the commands under way; a killed
//! server cannot, and nobody reads their result any more while a resumed run
//! does the work again. So each such process group is noted in a file as
//! long as the server waits for it, and the next server to start ends those
//! whose server has gone. A background command is meant to stay and is not
//! noted, nor is what a finished command left running.
// ponytail: Linux only, as processes are told apart by /proc.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// `<pid namespace> <pid> <start time>`: this process and no later one. None
/// once it is gone, and without `/proc`.
fn mark(pid: i32) -> Option<String> {
    let own = std::fs::read_link("/proc/self/ns/pid").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name before the state may hold spaces and brackets.
    let mut fields = stat.get(stat.rfind(')')? + 2..)?.split(' ');
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    let started = fields.nth(18)?;
    Some(format!("{} {pid} {started}", own.display()))
}

/// The process this names, if it still runs. `Err`: it ran in another pid
/// namespace (a container with the same `/tmp`), so that cannot be told.
fn running(theirs: &str) -> Result<Option<i32>, ()> {
    let own = std::fs::read_link("/proc/self/ns/pid").map_err(|_| ())?;
    let mut parts = theirs.split(' ');
    if parts.next() != own.to_str() {
        return Err(());
    }
    let pid = parts.next().and_then(|pid| pid.parse().ok()).ok_or(())?;
    Ok((mark(pid).as_deref() == Some(theirs)).then_some(pid))
}

/// This user's own folder for the notes.
fn folder() -> Option<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    let dir = std::env::temp_dir().join(format!("octipus-running-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.is_dir() && meta.uid() == uid).then_some(dir)
}

/// The note on one process group, removed when dropped.
#[derive(Debug)]
pub struct Note(Option<PathBuf>);

impl Note {
    /// Note the group that `leader` leads.
    #[must_use]
    pub fn new(leader: i32) -> Self {
        static SERVER: LazyLock<Option<String>> =
            LazyLock::new(|| i32::try_from(std::process::id()).ok().and_then(mark));
        let note = || Self::write(&folder()?, SERVER.as_deref()?, &mark(leader)?);
        Self(note())
    }

    fn write(dir: &Path, server: &str, leader: &str) -> Option<PathBuf> {
        let path = dir.join(uuid::Uuid::new_v4().to_string());
        std::fs::write(&path, format!("{server}\n{leader}")).ok()?;
        Some(path)
    }
}

impl Drop for Note {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// End the groups of servers that have gone; returns how many.
#[must_use]
pub fn stop() -> usize {
    folder().map_or(0, |dir| stop_in(&dir))
}

fn stop_in(dir: &Path) -> usize {
    let mut stopped = 0;
    for note in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = note.path();
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some((server, leader)) = text.split_once('\n') else {
            continue;
        };
        if running(server) != Ok(None) {
            continue;
        }
        if let Ok(Some(leader)) = running(leader)
            && let Some(group) = rustix::process::Pid::from_raw(leader)
            && rustix::process::kill_process_group(group, rustix::process::Signal::KILL).is_ok()
        {
            stopped += 1;
        }
        let _ = std::fs::remove_file(&path);
    }
    stopped
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command};

    use super::*;

    fn sleeper() -> (Child, String) {
        let mut command = Command::new("sleep");
        let child = command.arg("60").process_group(0).spawn().unwrap();
        let mark = mark(child.id().try_into().unwrap()).unwrap();
        (child, mark)
    }

    #[test]
    fn only_a_gone_servers_group_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut server, gone) = sleeper();
        server.kill().unwrap();
        server.wait().unwrap();
        let mine = mark(std::process::id().try_into().unwrap()).unwrap();
        let elsewhere = gone.replace("pid:[", "pid:[9");

        let (mut left, mark) = sleeper();
        Note::write(dir.path(), &gone, &mark).unwrap();
        // The number of a process that has gone is another one's by now.
        let (mut later, mark) = sleeper();
        Note::write(dir.path(), &gone, &format!("{mark}0")).unwrap();
        let mut others = vec![later.id()];
        let mut children = Vec::new();
        for server in [&mine, &elsewhere] {
            let (child, mark) = sleeper();
            Note::write(dir.path(), server, &mark).unwrap();
            others.push(child.id());
            children.push(child);
        }
        assert_eq!(stop_in(dir.path()), 1);
        assert!(!left.wait().unwrap().success());
        let alive: Vec<bool> = others
            .iter()
            .map(|pid| super::mark((*pid).try_into().unwrap()).is_some())
            .collect();
        for child in children.iter_mut().chain([&mut later]) {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(alive, [true; 3]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_note_goes_with_its_command() {
        let (mut child, _) = sleeper();
        let note = Note::new(child.id().try_into().unwrap());
        let path = note.0.clone().unwrap();
        let noted = path.exists();
        drop(note);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(noted && !path.exists());
    }
}
