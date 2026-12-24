//! git in a repository of a host environment, for the plugin host and the
//! credential connections: its user writes the repository, so nothing its
//! configuration names runs, and all of it lies in the approved folders.

use std::process::{Output, Stdio};
use std::time::Duration;

use octipus_agent::repo_git::{Guard, Run, ask, environment};
use octipus_tools::WorkspaceFs;
use octipus_tools::git::repository::allowed;
use tokio::io::AsyncWriteExt as _;

/// `git <args>` in `cwd`, whose repository lies in `roots` (canonical), with
/// `input` as its standard input. It connects to no remote and reads no
/// system or global configuration.
///
/// # Errors
/// The repository is refused, or git does not start or end in time.
pub(crate) async fn run(
    roots: &[String],
    cwd: &str,
    args: &[&str],
    input: Option<&str>,
    timeout: Duration,
) -> Result<Output, String> {
    let (roots, dir) = (roots.to_vec(), cwd.to_owned());
    let words: Vec<String> = std::iter::once("--no-replace-objects")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let work = async {
        let Run { command, guard } = tokio::task::spawn_blocking(move || {
            let files = WorkspaceFs::in_environment(&roots, None, false)?;
            let guard = Guard::open(&dir, false, &|repo| allowed(&files, repo), &ask)?;
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let (full, vars) = guard.run(0, &words, false)?;
            let mut command = std::process::Command::new("git");
            command
                .args(full)
                .current_dir(&dir)
                .env_clear()
                .envs(environment(false))
                .envs(vars)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_OPTIONAL_LOCKS", "0");
            Ok::<_, String>(Run { command, guard })
        })
        .await
        .map_err(|e| e.to_string())??;
        let mut child = tokio::process::Command::from(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take()
            && let Some(text) = input
        {
            // git may end without reading all of it, and says why.
            let _ = stdin.write_all(text.as_bytes()).await;
        }
        let mut out = child.wait_with_output().await.map_err(|e| e.to_string())?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            out.stderr = guard.shown(&said).into_bytes();
        }
        Ok(out)
    };
    tokio::time::timeout(timeout, work)
        .await
        .unwrap_or_else(|_| Err("cancelled or timed out".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn a_repository_that_borrows_from_elsewhere_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (mine, other) = (base.join("mine"), base.join("other"));
        for repo in [&mine, &other] {
            std::fs::create_dir(repo).unwrap();
            git(repo, &["init", "-q"]);
            git(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        }
        let roots = [mine.to_string_lossy().into_owned()];
        let time = Duration::from_secs(10);
        let head = git(&mine, &["rev-parse", "HEAD"]);
        let make = format!("create refs/tags/made {head}\n");
        let args = ["update-ref", "--stdin"];
        let out = run(&roots, &roots[0], &args, Some(&make), time).await;
        assert!(out.as_ref().is_ok_and(|o| o.status.success()), "{out:?}");
        assert_eq!(git(&mine, &["rev-parse", "made"]), head);

        let objects = format!("{}\n", other.join(".git/objects").display());
        std::fs::write(mine.join(".git/objects/info/alternates"), objects).unwrap();
        let said = run(&roots, &roots[0], &["for-each-ref"], None, time).await;
        assert!(
            matches!(&said, Err(e) if e.contains("outside the folders")),
            "{said:?}"
        );
    }
}
