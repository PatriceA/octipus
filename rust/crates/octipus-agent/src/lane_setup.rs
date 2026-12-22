//! Lane set-up (known issue #42): a fresh lane worktree holds only tracked
//! files, so dependencies installed in the run checkout (`node_modules`,
//! build caches) are missing. Before the lane's first stage the run's
//! declared set-up runs in the worktree, from `metadata.laneSetup`:
//!
//! - `link`: repository-relative paths linked from the run checkout into the
//!   worktree when the worktree lacks them (the shared dependency folder);
//! - `command`: a shell command run in the worktree (package installs);
//! - `repair`: a command run once when `command` fails, after which `command`
//!   is retried: the coordinator's repair and resume in one step.
//!
//! A failure blocks only that lane with a repair hint; a missing program
//! (exit 127) names the missing toolchain.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

/// The longest a set-up command may run.
const SETUP_TIMEOUT: Duration = Duration::from_mins(10);

/// Run `setup` (`metadata.laneSetup`) for the lane worktree `worktree` of
/// the run checkout `repo`, with the lane's `env`. Return the shared link
/// paths so the lane merge can leave them out of its commit. Blocking.
///
/// # Errors
/// Why the lane cannot start, with the repair hint.
pub fn run(
    setup: &Value,
    repo: &Path,
    worktree: &Path,
    env: &[(String, String)],
) -> Result<Vec<String>, String> {
    let mut shared_links = Vec::new();
    for rel in setup["link"].as_array().into_iter().flatten() {
        let Some(rel) = rel.as_str() else {
            return Err("Lane setup: laneSetup.link entries must be strings.".into());
        };
        let rel = crate::pipeline_lanes::normalize_touch(rel)
            .map_err(|e| format!("Lane setup: laneSetup.link: {e}"))?;
        let (from, to) = (repo.join(&rel), worktree.join(&rel));
        if to.symlink_metadata().is_ok() {
            if to.read_link().is_ok_and(|target| target == from) {
                shared_links.push(rel);
            }
            continue;
        }
        if !from.exists() {
            return Err(format!(
                "Lane setup: {rel} is missing in the run checkout {} as well. Repair: install the dependencies there, then resume the lane.",
                repo.display()
            ));
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Lane setup: {e}"))?;
        }
        std::os::unix::fs::symlink(&from, &to)
            .map_err(|e| format!("Lane setup: could not link {rel}: {e}"))?;
        shared_links.push(rel);
    }
    let Some(command) = setup["command"].as_str().filter(|c| !c.trim().is_empty()) else {
        return Ok(shared_links);
    };
    let Err(first) = shell(command, worktree, env) else {
        return Ok(shared_links);
    };
    if let Some(repair) = setup["repair"].as_str().filter(|c| !c.trim().is_empty()) {
        tracing::info!(command, repair, "Lane setup failed; running its repair");
        shell(repair, worktree, env)
            .map_err(|e| hint(repair, &e, worktree, "the repair command"))?;
        return shell(command, worktree, env)
            .map(|()| shared_links)
            .map_err(|e| hint(command, &e, worktree, "it"));
    }
    Err(hint(command, &first, worktree, "it"))
}

/// The block text: what failed, the missing toolchain when the shell could
/// not find a program, and how to repair.
fn hint(command: &str, failure: &Failure, worktree: &Path, what: &str) -> String {
    let missing = if failure.code == Some(127) {
        format!(" Missing toolchain: {}.", failure.tail.trim())
    } else {
        String::new()
    };
    format!(
        "Lane setup failed: `{command}` {}: {}.{missing} Repair: install what is missing, run {what} in {} (or set laneSetup.repair), then resume the lane.",
        failure
            .code
            .map_or_else(|| "did not finish".to_owned(), |c| format!("exited {c}")),
        failure.tail.trim(),
        worktree.display()
    )
}

struct Failure {
    code: Option<i32>,
    /// The end of stderr (or stdout when stderr is empty).
    tail: String,
}

fn shell(command: &str, cwd: &Path, env: &[(String, String)]) -> Result<(), Failure> {
    let child = Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| Failure {
            code: None,
            tail: e.to_string(),
        })?;
    let pid = child.id().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    // The reader thread drains both pipes, so a chatty install cannot stall.
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(SETUP_TIMEOUT) {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return Err(Failure {
                code: None,
                tail: e.to_string(),
            });
        }
        Err(_) => {
            let _ = Command::new("kill").args(["-KILL", &pid]).output();
            return Err(Failure {
                code: None,
                tail: format!("timed out after {} s", SETUP_TIMEOUT.as_secs()),
            });
        }
    };
    if out.status.success() {
        return Ok(());
    }
    let text = if out.stderr.is_empty() {
        out.stdout
    } else {
        out.stderr
    };
    let text = String::from_utf8_lossy(&text);
    let tail: String = text
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Err(Failure {
        code: out.status.code(),
        tail,
    })
}
