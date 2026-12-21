//! Removes a test's Docker container (or network, or process group with its
//! work directory: [`Reaper::arm_network`], [`Reaper::arm_process_group`])
//! when the test process dies without running `Drop` (SIGKILL, nextest's
//! `terminate-after`, a cancelled runner).
//!
//! [`Reaper::arm`] starts `sh` in its own process group, blocked reading a
//! pipe whose only write end this process holds. Any death of this process
//! closes the pipe: `read` sees EOF and `sh` runs `docker rm -f -v <name>`,
//! which also deletes the container's anonymous volumes. A group signal to
//! the test (how nextest and Octipus stop a run) does not reach the reaper.
//! [`Reaper::remove`] is the normal teardown: it disarms (writes a line, so
//! the reaper exits without a second `docker rm`) only after its own
//! `docker rm` succeeded, and fires the reaper when it failed, then waits for
//! the reaper to exit and reports its exit status. A fired reaper retries
//! `docker rm` up to 60 times, 2 s apart (a loaded daemon, e.g. under
//! concurrent full gate runs, can fail or stall calls for minutes) and exits 0 only once removal succeeded. The reaper
//! only ever touches the one container it was armed for; other runs'
//! containers and `octipus-arena-*` are never listed.
//!
//! Arm before `docker run`: an EOF before the container exists is a harmless
//! `rm` of nothing. ponytail: a kill while the daemon is still creating the
//! container can lose that race and leave one orphan; a retry loop in the
//! script would close it if it ever shows up.
#![allow(clippy::expect_used, dead_code)]

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub struct Reaper {
    child: Child,
    container: String,
}

impl Reaper {
    pub fn arm(container: &str) -> Self {
        // `docker rm -f` of a missing container exits 0.
        Self::arm_cleanup(r#"docker rm -f -v "$1""#, &[container])
    }

    /// A Docker network (`PublicNet`): removed, or already gone.
    pub fn arm_network(network: &str) -> Self {
        Self::arm_cleanup(
            r#"docker network rm "$1" >/dev/null 2>&1 || ! docker network inspect "$1" >/dev/null 2>&1"#,
            &[network],
        )
    }

    /// A process group the test started (a Node peer in its own group) and
    /// its work directory. ponytail: a group id reused after the group ended
    /// and before `disarm` is killed too; disarm right after the group's
    /// own teardown to keep that window to the test's death.
    pub fn arm_process_group(pgid: u32, dir: &std::path::Path) -> Self {
        Self::arm_cleanup(
            // `-s KILL --`: dash (Ubuntu's /bin/sh) rejects `kill -KILL -- -PGID`.
            r#"kill -s KILL -- "-$1" 2>/dev/null; rm -rf -- "$2""#,
            &[&pgid.to_string(), &dir.to_string_lossy()],
        )
    }

    /// [`Self::arm`] for any resource: on the test's death `sh` runs
    /// `cleanup` (`$1`… = `args`) until it exits 0, with the same retry
    /// budget. [`Self::remove`] treats `args[0]` as a container name.
    pub fn arm_cleanup(cleanup: &str, args: &[&str]) -> Self {
        let child = Command::new("sh")
            .args([
                "-c",
                r#"read -r _ && exit 0
i=0
until sh -c "$OCTIPUS_REAPER_CLEANUP" octipus-test-reaper "$@" >/dev/null 2>&1; do
  i=$((i + 1)); [ "$i" -ge 60 ] && exit 1; sleep 2
done"#,
                "octipus-test-reaper",
            ])
            .args(args)
            .env("OCTIPUS_REAPER_CLEANUP", cleanup)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("sh must be installed for the test reaper");
        Self {
            child,
            container: args.first().copied().unwrap_or_default().to_owned(),
        }
    }

    /// Removes the container and its anonymous volumes. `false` when
    /// `docker rm` failed; the reaper then removes it on its own.
    pub fn remove(self) -> bool {
        let mut rm = Command::new("docker");
        rm.args(["rm", "-f", "-v", &self.container]);
        self.remove_with(&mut rm)
    }

    /// [`Self::remove`] with the removal command given, so a test can make
    /// it fail. Disarms only on success (`docker rm -f` of a missing
    /// container exits 0); otherwise fires the reaper via [`Self::fire`].
    pub fn remove_with(self, rm: &mut Command) -> bool {
        let error = match rm.output() {
            Ok(out) if out.status.success() => {
                self.disarm();
                return true;
            }
            Ok(out) => format!("{}: {}", out.status, String::from_utf8_lossy(&out.stderr)),
            Err(e) => e.to_string(),
        };
        eprintln!(
            "removing test container {} failed ({}); falling back to its reaper",
            self.container,
            error.trim()
        );
        let container = self.container.clone();
        eprintln!("reaper for {container} exited: {:?}", self.fire());
        false
    }

    /// Closes the pipe so the reaper runs its `docker rm` loop, and waits
    /// for it to exit. Returns the reaper's exit status (0 = removed),
    /// `None` when it was still running at the deadline.
    pub fn fire(mut self) -> Option<ExitStatus> {
        drop(self.child.stdin.take());
        // ponytail: bounded wait, far above the reaper's own retry budget
        // (60 tries, 2 s apart) but below nextest's terminate-after (600 s);
        // a hung daemon leaves the reaper running in its own process group,
        // which is still the best available cleanup.
        let deadline = Instant::now() + Duration::from_mins(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) | Err(_) => return None,
            }
        }
    }

    /// The container is gone or being removed by the caller: let the reaper
    /// exit without acting, and collect it.
    pub fn disarm(mut self) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = self.child.wait();
    }
}
