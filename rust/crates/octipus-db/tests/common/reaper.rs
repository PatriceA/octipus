//! Removes a test's Docker container when the test process dies without
//! running `Drop` (SIGKILL, nextest's `terminate-after`, a cancelled runner).
//!
//! [`Reaper::arm`] starts `sh` in its own process group, blocked reading a
//! pipe whose only write end this process holds. Any death of this process
//! closes the pipe: `read` sees EOF and `sh` runs `docker rm -f -v <name>`,
//! which also deletes the container's anonymous volumes. A group signal to
//! the test (how nextest and Octipus stop a run) does not reach the reaper.
//! [`Reaper::remove`] is the normal teardown: it disarms (writes a line, so
//! the reaper exits without a second `docker rm`) only after its own
//! `docker rm` succeeded, and fires the reaper when it failed. The reaper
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
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Reaper {
    child: Child,
    container: String,
}

impl Reaper {
    pub fn arm(container: &str) -> Self {
        let child = Command::new("sh")
            .args([
                "-c",
                r#"read -r _ || exec docker rm -f -v "$1" >/dev/null 2>&1"#,
                "octipus-test-reaper",
                container,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("sh must be installed for the container reaper");
        Self {
            child,
            container: container.to_owned(),
        }
    }

    /// Removes the container and its anonymous volumes. `false` when
    /// `docker rm` failed; the reaper then retries once on its own.
    pub fn remove(self) -> bool {
        let mut rm = Command::new("docker");
        rm.args(["rm", "-f", "-v", &self.container]);
        self.remove_with(&mut rm)
    }

    /// [`Self::remove`] with the removal command given, so a test can make
    /// it fail. Disarms only on success (`docker rm -f` of a missing
    /// container exits 0); otherwise closes the pipe so the reaper runs its
    /// own `docker rm`, and waits up to 30 s for it.
    pub fn remove_with(mut self, rm: &mut Command) -> bool {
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
        drop(self.child.stdin.take());
        // ponytail: bounded wait; a hung daemon leaves the reaper running in
        // its own process group, which is still the best available cleanup.
        let deadline = Instant::now() + Duration::from_secs(30);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        false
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
