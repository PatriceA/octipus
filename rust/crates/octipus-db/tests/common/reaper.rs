//! Removes a test's Docker container when the test process dies without
//! running `Drop` (SIGKILL, nextest's `terminate-after`, a cancelled runner).
//!
//! [`Reaper::arm`] starts `sh` in its own process group, blocked reading a
//! pipe whose only write end this process holds. Any death of this process
//! closes the pipe: `read` sees EOF and `sh` runs `docker rm -f -v <name>`,
//! which also deletes the container's anonymous volumes. A group signal to
//! the test (how nextest and Octipus stop a run) does not reach the reaper.
//! [`Reaper::disarm`] writes a line first, so a normal drop exits without a
//! second `docker rm`. The reaper only ever touches the one container it was
//! armed for; other runs' containers and `octipus-arena-*` are never listed.
//!
//! Arm before `docker run`: an EOF before the container exists is a harmless
//! `rm` of nothing. ponytail: a kill while the daemon is still creating the
//! container can lose that race and leave one orphan; a retry loop in the
//! script would close it if it ever shows up.
#![allow(clippy::expect_used, dead_code)]

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

pub struct Reaper(Child);

impl Reaper {
    pub fn arm(container: &str) -> Self {
        Self(
            Command::new("sh")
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
                .expect("sh must be installed for the container reaper"),
        )
    }

    /// The container is gone or being removed by the caller: let the reaper
    /// exit without acting, and collect it.
    pub fn disarm(mut self) {
        if let Some(mut stdin) = self.0.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = self.0.wait();
    }
}
