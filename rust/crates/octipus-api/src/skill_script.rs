//! `run_skill_script` (src/skills/script-runner.ts): a packaged script of a
//! skill assigned to the agent's role, run offline in a bubblewrap sandbox
//! that can write only the session workspace. No unconfined fallback.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use octipus_tools::paths::is_inside;
use octipus_tools::shell::sandbox::{Runner, detect_runner};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::AppState;
use crate::skill_tools::{agent, assigned_ids, bundle_root, principal, resolve_in_bundle, text};
use crate::swarm_host::Caller;

const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const TIMEOUT: Duration = Duration::from_mins(2);
/// `slice(-64 * 1024)`.
const TAIL: usize = 64 * 1024;

/// `whichSync(interpreter, { PATH })`.
fn which(bin: &str) -> Option<PathBuf> {
    PATH.split(':').map(|d| Path::new(d).join(bin)).find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// The last `TAIL` bytes of a stream.
async fn tail(mut r: impl AsyncRead + Unpin) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(n) = r.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 2 * TAIL {
            buf.drain(..buf.len() - TAIL);
        }
    }
    let start = buf.len().saturating_sub(TAIL);
    String::from_utf8_lossy(&buf[start..]).into_owned()
}

/// Python only. Node ran JavaScript here too; the backend never starts Node (D14).
fn interpreter(entry: &Path) -> Result<&'static str, String> {
    match entry.extension().and_then(|e| e.to_str()) {
        Some("py") => Ok("python3"),
        Some("mjs" | "cjs" | "js") => Err(
            "JavaScript skill scripts are not supported. Only packaged Python (.py) scripts can run."
                .into(),
        ),
        _ => Err("Only packaged Python (.py) scripts are supported.".into()),
    }
}

fn signal_name(n: i32) -> String {
    match n {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        11 => "SIGSEGV".into(),
        15 => "SIGTERM".into(),
        n => format!("SIG{n}"),
    }
}

/// The bwrap params: read-only system, a private `/tmp`, the session workspace
/// writable, the skill bundle read-only, nothing from the environment.
fn sandbox_args(
    scratch: &Path,
    workspace: &str,
    root: &Path,
    workdir: &str,
    runtime: &Path,
    entry: &Path,
    args: &[String],
) -> Vec<String> {
    let s = |v: &str| v.to_owned();
    let mut a: Vec<String> = [
        "--die-with-parent",
        "--unshare-all",
        "--new-session",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind-try",
        "/bin",
        "/bin",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/etc/fonts",
        "/etc/fonts",
        "--ro-bind-try",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
    ]
    .map(s)
    .into();
    let p = |x: &Path| x.to_string_lossy().into_owned();
    a.extend([
        s("--bind"),
        p(scratch),
        s("/tmp"),
        s("--proc"),
        s("/proc"),
        s("--dev"),
        s("/dev"),
    ]);
    a.extend([
        s("--bind"),
        s(workspace),
        s(workspace),
        s("--ro-bind"),
        p(root),
        p(root),
    ]);
    a.extend([
        s("--chdir"),
        s(workdir),
        s("--setenv"),
        s("HOME"),
        s("/tmp"),
    ]);
    a.extend([
        s("--setenv"),
        s("TMPDIR"),
        s("/tmp"),
        s("--setenv"),
        s("PATH"),
        s(PATH),
    ]);
    a.extend([s("--setenv"), s("LANG"), s("C.UTF-8")]);
    // Chromium may run inside this outer user/mount/network sandbox.
    a.extend([s("--setenv"), s("ARCHIFY_CHROME_NO_SANDBOX"), s("1")]);
    a.extend([s("--"), p(runtime), p(entry)]);
    a.extend(args.iter().cloned());
    a
}

/// The sandbox binds the whole space workspace writable, so only a member who
/// may write (never a guest, whose reach is limited to folders) in a live space
/// may run a script.
fn space_gate(role: &str, archived: bool) -> Result<(), String> {
    if archived {
        return Err("This space is archived; skill scripts cannot run.".into());
    }
    if !crate::routes::spaces::can(Some(role), "run_agent_write") {
        return Err(
            "Your role in this space cannot run skill scripts (they write to the space workspace)."
                .into(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // one port of one Node function
pub(crate) async fn run(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let params: Vec<String> = match args.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or(
                "Expected skill_id, script, optional cwd strings and an array of string args.",
            )?,
        Some(_) => {
            return Err(
                "Expected skill_id, script, optional cwd strings and an array of string args."
                    .into(),
            );
        }
    };
    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(
                "Expected skill_id, script, optional cwd strings and an array of string args."
                    .into(),
            );
        }
    };
    let (Some(skill_id), Some(script)) = (text(args, "skill_id"), text(args, "script")) else {
        return Err(
            "Expected skill_id, script, optional cwd strings and an array of string args.".into(),
        );
    };
    if params.len() > 100 || params.concat().chars().count() > 32_768 {
        return Err("Skill arguments exceed the execution limit.".into());
    }
    // Assigned scripts get an offline OS sandbox, not the role's general shell.
    let me = agent(c, state).ok_or("Script execution needs a running agent.")?;
    let snap = crate::routes::skills::snapshot(state)
        .await
        .map_err(|e| e.to_string())?;
    let assigned = assigned_ids(state, &snap, &me.role).await?;
    if !assigned.iter().any(|id| id == snap.canonical_id(&skill_id)) {
        return Err(
            "Script execution requires this skill to be assigned to the agent role.".into(),
        );
    }
    let root = bundle_root(state, &c.user_id, c.workspace_id.as_deref(), &skill_id).await?;
    let entry = resolve_in_bundle(&root, &script)?;
    if !entry.is_file() {
        return Err("Skill script must be a file.".into());
    }
    let interpreter = interpreter(&entry)?;
    let runtime = which(interpreter)
        .ok_or_else(|| format!("Skill runtime {interpreter} is not installed."))?;
    let session = crate::routes::sessions::find_any(&c.db, &c.session_id)
        .await
        .map_err(|e| e.to_string())?
        .filter(|s| s.user_id() == c.user_id && s.kind() != Some("room"))
        .ok_or("Session not found.")?;
    if session.context().get("planMode") == Some(&Value::Bool(true)) {
        return Err("Skill script execution is unavailable in plan mode.".into());
    }
    // No additional workspace prefixes: they must not widen the writable mount.
    let principal = principal(c).await;
    if let Some((_, role, archived)) = crate::routes::sessions::space_of(&principal) {
        space_gate(role, archived)?;
    }
    let fs = crate::routes::sessions::files::session_fs(state, &principal, &session, &[])
        .await
        .map_err(|_| "The session workspace is unavailable.".to_owned())?;
    fs.ensure_root().map_err(|e| e.to_string())?;
    let workspace = std::fs::canonicalize(&fs.root)
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let workdir = match &cwd {
        Some(d) => fs
            .resolve(d)
            .map_err(|_| "Script cwd must be inside this session workspace.")?,
        None => workspace.clone(),
    };
    let root_s = root.to_string_lossy().into_owned();
    if !is_inside(&workspace, &workdir) {
        return Err("Script cwd must be inside this session workspace.".into());
    }
    if is_inside(&root_s, &workspace) {
        return Err("The writable workspace must not be inside the skill bundle.".into());
    }
    let sandbox =
        detect_runner().filter(|d| cfg!(target_os = "linux") && d.runner == Runner::Bwrap);
    let Some(sandbox) = sandbox else {
        return Err("Assigned skill scripts require bubblewrap on Linux; no unconfined fallback is allowed.".into());
    };
    let cancel = crate::agent_host::live_manager(state)
        .and_then(|m| m.get(&me.id))
        .map(|h| h.cancelled());
    if cancel
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err("Skill execution cancelled.".into());
    }
    let scratch = std::env::temp_dir().join(format!("octipus-skill-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&scratch)
        .map_err(|e| e.to_string())?;
    let out = launch(
        &sandbox.binary,
        &scratch,
        &workspace,
        &root,
        &workdir,
        &runtime,
        &entry,
        &params,
        cancel,
    )
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    out.map(|v| v.to_string())
}

#[allow(clippy::too_many_arguments)] // the sandbox's inputs, each distinct
async fn launch(
    binary: &str,
    scratch: &Path,
    workspace: &str,
    root: &Path,
    workdir: &str,
    runtime: &Path,
    entry: &Path,
    params: &[String],
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> Result<Value, String> {
    let mut child = tokio::process::Command::new(binary)
        .args(sandbox_args(
            scratch, workspace, root, workdir, runtime, entry, params,
        ))
        .current_dir(workdir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let out = tokio::spawn(tail(child.stdout.take().ok_or("no stdout")?));
    let err = tokio::spawn(tail(child.stderr.take().ok_or("no stderr")?));
    let cancelled = async {
        match &cancel {
            Some(t) => t.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let (mut timed_out, mut aborted) = (false, false);
    let status = tokio::select! {
        s = child.wait() => s.map_err(|e| e.to_string())?,
        () = tokio::time::sleep(TIMEOUT) => { timed_out = true; kill(&mut child).await? }
        () = cancelled => { aborted = true; kill(&mut child).await? }
    };
    Ok(json!({
        "stdout": out.await.unwrap_or_default(),
        "stderr": err.await.unwrap_or_default(),
        "exitCode": status.code(),
        "signal": status.signal().map(signal_name),
        "timedOut": timed_out,
        "aborted": aborted,
    }))
}

/// `killProcessTree`: bwrap is the init of its own pid namespace
/// (`--unshare-all`), so killing it takes the whole script down.
async fn kill(child: &mut tokio::process::Child) -> Result<std::process::ExitStatus, String> {
    let _ = child.start_kill();
    child.wait().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_is_offline_and_only_the_workspace_is_writable() {
        let a = sandbox_args(
            Path::new("/scratch"),
            "/ws",
            Path::new("/skills/x"),
            "/ws/d",
            Path::new("/usr/bin/python3"),
            Path::new("/skills/x/run.py"),
            &["a".into()],
        );
        let at = |flag: &str| a.iter().position(|x| x == flag);
        assert!(at("--unshare-all").is_some() && at("--clearenv").is_some());
        let bind = a
            .windows(3)
            .filter(|w| w[0] == "--bind")
            .map(|w| w[1].as_str())
            .collect::<Vec<_>>();
        assert_eq!(bind, ["/scratch", "/ws"]);
        assert!(
            a.windows(3)
                .any(|w| w == ["--ro-bind", "/skills/x", "/skills/x"])
        );
        assert_eq!(
            &a[a.len() - 4..],
            ["--", "/usr/bin/python3", "/skills/x/run.py", "a"]
        );
    }

    #[test]
    fn only_python_scripts_have_an_interpreter() {
        assert_eq!(interpreter(Path::new("/s/run.py")), Ok("python3"));
        for name in ["run.js", "run.mjs", "run.cjs"] {
            let e = interpreter(&Path::new("/s").join(name)).unwrap_err();
            assert!(e.starts_with("JavaScript skill scripts are not"), "{name}");
        }
        for name in ["run.sh", "run"] {
            assert!(interpreter(&Path::new("/s").join(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn space_gate_and_workspace_bind() {
        assert!(space_gate("owner", false).is_ok());
        assert!(space_gate("editor", false).is_ok());
        assert!(space_gate("owner", true).is_err());
        for r in ["viewer", "commenter", "guest"] {
            assert!(space_gate(r, false).is_err(), "{r}");
        }
        let a = sandbox_args(
            Path::new("/s"),
            "/ws",
            Path::new("/b"),
            "/ws",
            Path::new("/usr/bin/python3"),
            Path::new("/b/x.py"),
            &[],
        );
        assert!(a.windows(3).any(|w| w == ["--bind", "/ws", "/ws"]));
    }
}
