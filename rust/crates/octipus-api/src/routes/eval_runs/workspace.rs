//! Workspace tests of the eval harness: a test that names a fixture
//! repository (`context.fixture`) gets a fresh copy of it for every attempt,
//! in a folder the backend's agent can reach, and `command_passes` decides
//! the attempt by running a command over the agent's work.
//!
//! The command never runs in the folder the agent had. It runs in a new one
//! made of the fixture, the declared `sources` taken from the agent's copy,
//! and the `overlay` with the checks. So an edited test, a planted
//! `unittest.py` or a changed build file has no effect. It is not a sandbox:
//! the sources themselves run as the user of the harness.

use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use octipus_models::js;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::suites::{CallError, Integration, Miss, elapsed};

/// Stands for the copy's path in a test's input.
pub(super) const PLACEHOLDER: &str = "{{workspace}}";
/// Bytes of a command's output kept in the results (its end).
const OUTPUT_KEPT: usize = 4000;
const DEFAULT_COMMAND_SECONDS: u64 = 60;
/// How often a running turn is checked for an open approval.
const POLL: Duration = Duration::from_secs(2);
/// How often at most, and with which pause, the harness looks for agents that a
/// turn left, and how many times in a row it must find none: a child can start
/// a moment after the reply of its parent.
const LOOKS: usize = 20;
const LOOK_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 500 });
const QUIET: usize = 4;
/// Lies in `eval-runs/`, above the copies, so that the agent's file tool takes
/// them for a project: it writes a file that is in none to the session's folder
/// instead of the path the agent named. This one of the names it knows
/// (`PROJECT_MARKERS`) means nothing to a program that runs in a folder below:
/// Gradle looks for `settings.gradle` there.
const MARKER: &str = "build.gradle";
const MARKER_TEXT: &str =
    "// Put here by `octipus eval`, which removes it at its end. It is no part of a task.\n";

/// Where a run's copies live and how long a turn may take.
pub(super) struct Workspaces {
    fixtures: PathBuf,
    /// This run's folder on this host.
    host: PathBuf,
    /// The same folder as the backend names it.
    agent: String,
    keep: Option<PathBuf>,
    turn_timeout: Duration,
}

/// Options of [`Workspaces::open`], from the command line.
pub(super) struct Options {
    pub workspace_dir: PathBuf,
    pub keep: Option<PathBuf>,
    pub turn_timeout: Duration,
}

/// A folder that is removed when it goes out of scope, a cancelled run
/// included.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Could not remove {}: {e}", self.0.display());
        }
    }
}

/// One attempt's copy of its fixture.
pub(super) struct Checkout {
    folder: Folder,
    /// The path the agent uses.
    pub agent_path: String,
}

/// How a workspace turn ended.
pub(super) enum Turn {
    Reply(Value),
    /// The harness ended it, which is a failed attempt: `flag` is set in the
    /// result's metadata, `reason` is the verdict of its checks.
    Cut {
        flag: &'static str,
        reason: String,
    },
}

/// What a running turn waits for from a person who is not there.
enum Wait {
    /// A tool set to ASK.
    Permission(String),
    /// The agent's own question (`request_user_approval`).
    Question(String),
}

/// The test's fixture folder, below `<eval-dir>/fixtures`.
pub(super) fn fixture_of(test: &Value) -> Option<&str> {
    test["context"]["fixture"].as_str()
}

fn command_checks(test: &Value) -> impl Iterator<Item = &Value> {
    test["assertions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["type"] == "command_passes")
}

/// Every fixture folder a test's outcome depends on.
pub(super) fn folders_of(test: &Value) -> Vec<&str> {
    fixture_of(test)
        .into_iter()
        .chain(command_checks(test).filter_map(|a| a["overlay"].as_str()))
        .collect()
}

/// A relative path that stays below its base: names only, no `..`.
fn inside(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// What is wrong with a test's workspace fields, checked when it is loaded.
pub(super) fn validate(test: &Value) -> Result<(), String> {
    let fixture = &test["context"]["fixture"];
    if fixture.is_null() {
        return if command_checks(test).next().is_some() {
            Err("command_passes needs context.fixture".into())
        } else {
            Ok(())
        };
    }
    if !fixture.as_str().is_some_and(inside) {
        return Err("context.fixture must be a folder below fixtures/, without \"..\"".into());
    }
    if !test["input"]
        .as_str()
        .is_some_and(|i| i.contains(PLACEHOLDER))
    {
        return Err(format!(
            "a test with context.fixture must name {PLACEHOLDER} in its input"
        ));
    }
    if command_checks(test).next().is_none() {
        return Err("a test with context.fixture needs a command_passes assertion".into());
    }
    for a in command_checks(test) {
        if a["command"].as_str().is_none_or(str::is_empty) {
            return Err("command_passes needs a \"command\"".into());
        }
        if !a["sources"]
            .as_array()
            .is_some_and(|s| !s.is_empty() && s.iter().all(|p| p.as_str().is_some_and(inside)))
        {
            return Err("command_passes needs \"sources\": the files and folders of the workspace that are judged, as relative paths".into());
        }
        if !a["overlay"].is_null() && !a["overlay"].as_str().is_some_and(inside) {
            return Err(
                "command_passes overlay must be a folder below fixtures/, without \"..\"".into(),
            );
        }
        if !a["timeoutSeconds"].is_null() && a["timeoutSeconds"].as_u64().is_none_or(|n| n == 0) {
            return Err("command_passes timeoutSeconds must be a positive whole number".into());
        }
    }
    Ok(())
}

/// `<fixtures>/<rel>`, refused when a symlink leads out of `fixtures`.
fn fixture_dir(fixtures: &Path, rel: &str) -> Result<PathBuf, String> {
    let fail = |e: &dyn std::fmt::Display| format!("fixture {rel}: {e}");
    if !inside(rel) {
        return Err(fail(&"not a path below fixtures/"));
    }
    let base = fixtures.canonicalize().map_err(|e| fail(&e))?;
    let dir = base.join(rel).canonicalize().map_err(|e| fail(&e))?;
    if !dir.starts_with(&base) {
        return Err(fail(&"it leads out of fixtures/"));
    }
    if !dir.is_dir() {
        return Err(fail(&"not a folder"));
    }
    Ok(dir)
}

/// Copy the folder or file `from` over `to`. Only folders and regular files
/// are copied; anything else, a symlink above all, is an error in a fixture
/// (`strict`) and left out of an agent's work. Python's `__pycache__` is no
/// part of either.
fn copy_tree(from: &Path, to: &Path, strict: bool) -> io::Result<()> {
    let kind = std::fs::symlink_metadata(from)?.file_type();
    if kind.is_file() {
        if to.is_dir() {
            std::fs::remove_dir_all(to)?;
        }
        return std::fs::copy(from, to).map(drop);
    }
    if !kind.is_dir() {
        return if strict {
            Err(io::Error::other(format!(
                "{} is neither a file nor a folder",
                from.display()
            )))
        } else {
            Ok(())
        };
    }
    if to.is_file() {
        std::fs::remove_file(to)?;
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let name = entry?.file_name();
        if name != "__pycache__" {
            copy_tree(&from.join(&name), &to.join(&name), strict)?;
        }
    }
    Ok(())
}

/// Is `folder` (an absolute path without symlinks) still what it was made as?
/// An agent can put a symlink in its place or above it.
fn in_place(folder: &Path) -> bool {
    folder.canonicalize().is_ok_and(|real| real == folder)
}

/// A new marker in `runs`, whatever an agent made of the last one.
fn mark(runs: &Path) -> io::Result<()> {
    let marker = runs.join(MARKER);
    match std::fs::remove_file(&marker) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::File::create_new(marker)?.write_all(MARKER_TEXT.as_bytes())
}

/// Replace `path` in `work` by the agent's version of it, or by nothing when
/// the agent has none. A symlink on the way counts as none, the agent's own
/// folder included.
fn take_source(agent: &Path, work: &Path, path: &str) -> io::Result<()> {
    let to = work.join(path);
    if to.is_dir() {
        std::fs::remove_dir_all(&to)?;
    } else if to.exists() {
        std::fs::remove_file(&to)?;
    }
    if !in_place(agent) {
        return Ok(());
    }
    let mut from = agent.to_path_buf();
    for part in Path::new(path).components() {
        from.push(part);
        match std::fs::symlink_metadata(&from) {
            Ok(m) if !m.is_symlink() => {}
            _ => return Ok(()),
        }
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    copy_tree(&from, &to, false)
}

/// Feed the names and contents of a fixture folder into `hash`, so an edited
/// fixture is a different test.
pub(super) fn hash_folder(hash: &mut Sha256, fixtures: &Path, rel: &str) {
    fn walk(hash: &mut Sha256, base: &Path, at: &Path) -> io::Result<()> {
        let mut names: Vec<_> = std::fs::read_dir(at)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for name in names.iter().filter(|n| *n != "__pycache__") {
            let path = at.join(name);
            if path.is_dir() {
                walk(hash, base, &path)?;
                continue;
            }
            let bytes = std::fs::read(&path)?;
            let shown = path.strip_prefix(base).unwrap_or(&path).to_string_lossy();
            hash.update(format!("\0{shown}\0{}\0", bytes.len()));
            hash.update(bytes);
        }
        Ok(())
    }
    hash.update(format!("\0{rel}"));
    let hashed = fixture_dir(fixtures, rel)
        .and_then(|dir| walk(hash, &dir, &dir).map_err(|e| e.to_string()));
    if hashed.is_err() {
        hash.update(b"\0missing");
    }
}

impl Workspaces {
    /// Check that `--workspace-dir` is the folder the backend's agent works
    /// in. Nothing is written yet.
    ///
    /// # Errors
    /// The backend does not answer, or the folder is missing or another one.
    pub async fn open(i: &Integration, eval_dir: &Path, o: Options) -> Result<Self, String> {
        let shown = o.workspace_dir.display();
        let info = i
            .call(reqwest::Method::GET, "/api/workspace", None)
            .await
            .map_err(|e| format!("could not ask the backend for its workspace: {e}"))?;
        let root = info["rootPath"]
            .as_str()
            .ok_or("the backend names no workspace (GET /api/workspace has no rootPath)")?;
        let host = o.workspace_dir.canonicalize().map_err(|e| {
            format!("--workspace-dir {shown}: {e}. The agent of this token works in {root}; pass that folder as this host sees it.")
        })?;
        // A backend in a container names a path this host does not have.
        if let Ok(theirs) = Path::new(root).canonicalize()
            && theirs != host
        {
            return Err(format!(
                "--workspace-dir {shown} is not where the agent of this token works: {root}"
            ));
        }
        let keep = match o.keep {
            Some(dir) => std::fs::create_dir_all(&dir)
                .and_then(|()| dir.canonicalize())
                .map_err(|e| format!("--keep-workspaces {}: {e}", dir.display()))
                .map(Some)?,
            None => None,
        };
        // An agent could read earlier solutions there.
        if keep.as_ref().is_some_and(|k| k.starts_with(&host)) {
            return Err("--keep-workspaces must be outside --workspace-dir".into());
        }
        // Copies that a killed run left hold earlier solutions; another run may
        // also be working there, so they are not removed here.
        let runs = host.join("eval-runs");
        let empty = match std::fs::symlink_metadata(&runs) {
            Err(e) => e.kind() == io::ErrorKind::NotFound,
            Ok(m) => m.is_dir() && std::fs::read_dir(&runs).is_ok_and(|mut d| d.next().is_none()),
        };
        if !empty {
            return Err(format!(
                "{} is not an empty folder. If no other eval run is working there, it was left by one that was killed: remove it and start again.",
                runs.display()
            ));
        }
        let run = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        Ok(Self {
            fixtures: eval_dir.join("fixtures"),
            agent: format!("{}/eval-runs/{run}", root.trim_end_matches('/')),
            host: runs.join(run),
            keep,
            turn_timeout: o.turn_timeout,
        })
    }

    /// A fresh copy of `test`'s fixture for one attempt.
    pub fn copy(&self, test: &Value, attempt: &str) -> Result<Checkout, String> {
        let from = fixture_dir(&self.fixtures, fixture_of(test).unwrap_or_default())?;
        let id: String = test["id"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let name = format!("{id}-{attempt}");
        let copy = Checkout {
            folder: Folder(self.host.join(&name)),
            agent_path: format!("{}/{name}", self.agent),
        };
        std::fs::create_dir_all(&self.host)
            .and_then(|()| {
                // An agent of an earlier attempt may have moved the folder.
                if let (true, Some(runs)) = (in_place(&self.host), self.host.parent()) {
                    mark(runs)?;
                    copy_tree(&from, &copy.folder.0, true)
                } else {
                    Err(io::Error::other("a symlink leads out of the workspace"))
                }
            })
            .map_err(|e| {
                format!(
                    "could not copy the fixture to {}: {e}",
                    copy.folder.0.display()
                )
            })?;
        Ok(copy)
    }

    /// Keep a finished copy when `--keep-workspaces` asks for it. The copy
    /// itself goes with its [`Checkout`].
    pub fn finish(&self, copy: &Checkout) {
        if in_place(&copy.folder.0)
            && let (Some(keep), Some(name)) = (&self.keep, copy.folder.0.file_name())
            && let Some(run) = self.host.file_name()
        {
            let to = keep.join(run).join(name);
            if let Err(e) = copy_tree(&copy.folder.0, &to, false) {
                eprintln!("Could not keep {}: {e}", to.display());
            }
        }
    }

    /// One turn in a session of its own. While it runs, an approval that
    /// nobody will give ends it: `/api/chat` would wait for it, for a
    /// permission even without limit. The agents it leaves running are
    /// stopped: they would work on in a copy that is graded or gone, and slow
    /// down the next attempt. Also answers how long the turn took, in ms.
    ///
    /// # Errors
    /// Why the attempt says nothing about the model.
    pub async fn turn(&self, i: &Integration, mut body: Value) -> Result<(Turn, u64), Miss> {
        let start = Instant::now();
        let session = i
            .call(
                reqwest::Method::POST,
                "/api/sessions",
                Some(&json!({ "channelType": body["channel"], "title": "octipus eval", "context": { "oneShot": true } })),
            )
            .await
            .map_err(|e| e.miss("could not open a session"))?;
        let session = session["id"]
            .as_str()
            .ok_or_else(|| "could not open a session: the answer has no id".to_owned())?
            .to_owned();
        body["sessionId"] = session.as_str().into();
        // Removed when the turn is over, also by a run that is cut off.
        let _strays = self.host.ancestors().nth(2).map(|root| Strays {
            root,
            session: &session,
        });
        // The list of questions names no session: what was open before the
        // turn is not this agent's.
        let before = open_questions(i)
            .await
            .map_err(|e| e.miss("could not ask for open questions"))?;
        let asked = async {
            loop {
                tokio::time::sleep(POLL).await;
                if let Some(tool) = open_approval(i, &session).await {
                    return Wait::Permission(tool);
                }
                let new = |q: &(String, String)| !before.iter().any(|(id, _)| *id == q.0);
                let open = open_questions(i).await.unwrap_or_default();
                if let Some((_, question)) = open.into_iter().find(new) {
                    return Wait::Question(question);
                }
            }
        };
        let end = tokio::select! {
            reply = i.call(reqwest::Method::POST, "/api/chat", Some(&body)) => {
                reply.map(Turn::Reply).map_err(|e| e.miss("no reply"))
            }
            wait = asked => match wait {
                Wait::Permission(tool) if tool.starts_with("action_recovery/") => Err(format!(
                    "the agent waits for an approval of {tool}: Octipus does not know how an earlier tool call ended (a command that ran out of time, for example) and asks before the next change. Let it go on by itself for the eval user: PUT /api/auth/recovery-policy with {{\"autoApproveRecovery\":true}} (docs/guides/harness-fit.md, section 3)."
                ).into()),
                Wait::Permission(tool) => Err(format!(
                    "the agent waits for an approval of {tool}, which nobody gives in an eval run. Allow it for the eval user first (docs/guides/harness-fit.md, section 3)."
                ).into()),
                Wait::Question(question) => Ok(Turn::Cut {
                    flag: "askedUser",
                    reason: format!("The agent stopped to ask the user: {question}"),
                }),
            },
            () = tokio::time::sleep(self.turn_timeout) => Ok(Turn::Cut {
                flag: "timedOut",
                reason: format!("The turn did not end within {} s", self.turn_timeout.as_secs()),
            }),
        };
        let took = elapsed(start);
        stop_agents(i, &session).await;
        Ok((end?, took))
    }

    /// The verdict of every `command_passes` of `test`, by its place in the
    /// assertions (null for the others).
    ///
    /// # Errors
    /// The checks could not be run.
    pub async fn checks(&self, test: &Value, copy: &Checkout) -> Result<Value, String> {
        let mut out = vec![];
        for a in test["assertions"].as_array().into_iter().flatten() {
            out.push(if a["type"] == "command_passes" {
                self.check(test, a, &copy.folder.0).await?
            } else {
                Value::Null
            });
        }
        Ok(out.into())
    }

    async fn check(&self, test: &Value, a: &Value, agent: &Path) -> Result<Value, String> {
        let dir = std::env::temp_dir().join(format!("octipus-eval-{}", uuid::Uuid::new_v4()));
        let folder = Folder(dir);
        let work = folder.0.join("work");
        let failed = |e: io::Error| format!("could not prepare the check: {e}");
        for name in ["work", "home", "tmp"] {
            std::fs::create_dir_all(folder.0.join(name)).map_err(failed)?;
        }
        let from = fixture_dir(&self.fixtures, fixture_of(test).unwrap_or_default())?;
        copy_tree(&from, &work, true).map_err(failed)?;
        for path in a["sources"].as_array().into_iter().flatten() {
            take_source(agent, &work, path.as_str().unwrap_or_default()).map_err(failed)?;
        }
        if let Some(overlay) = a["overlay"].as_str() {
            copy_tree(&fixture_dir(&self.fixtures, overlay)?, &work, true).map_err(failed)?;
        }
        let command = a["command"].as_str().unwrap_or_default();
        let limit = a["timeoutSeconds"]
            .as_u64()
            .unwrap_or(DEFAULT_COMMAND_SECONDS);
        let ran = run_command(command, &folder.0, Duration::from_secs(limit))
            .await
            .map_err(|e| format!("could not run \"{command}\": {e}"))?;
        if let Some(code @ (126 | 127)) = ran.exit_code {
            return Err(format!(
                "\"{command}\" could not be started on this host (exit {code}): {}",
                js::trim(&ran.output)
            ));
        }
        let (actual, message) = match ran.exit_code {
            _ if ran.timed_out => (
                "timeout".into(),
                format!("Command did not end within {limit} s"),
            ),
            Some(code) => (
                format!("exit {code}"),
                format!("Command ended with exit code {code}"),
            ),
            None => ("killed".into(), "Command was killed by a signal".into()),
        };
        let mut v = verdict(a, ran.exit_code == Some(0), &actual, &message);
        v["exitCode"] = json!(ran.exit_code);
        v["timedOut"] = ran.timed_out.into();
        v["durationMs"] = ran.duration_ms.into();
        v["output"] = ran.output.into();
        Ok(v)
    }
}

impl Drop for Workspaces {
    fn drop(&mut self) {
        // The copies are gone by now. What an agent left beside them stays.
        let Some(runs) = self.host.parent().filter(|r| in_place(r)) else {
            return;
        };
        let _ = std::fs::remove_dir(&self.host);
        let only_marker = std::fs::read_dir(runs)
            .is_ok_and(|mut d| d.all(|e| e.is_ok_and(|e| e.file_name() == MARKER)));
        if only_marker {
            let _ = std::fs::remove_file(runs.join(MARKER));
            let _ = std::fs::remove_dir(runs);
        }
    }
}

/// The checks of a turn that was cut off: all failed.
pub(super) fn unchecked(test: &Value, reason: &str) -> Value {
    test["assertions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            if a["type"] == "command_passes" {
                verdict(a, false, "not run", reason)
            } else {
                Value::Null
            }
        })
        .collect()
}

fn verdict(a: &Value, passed: bool, actual: &str, message: &str) -> Value {
    json!({
        "type": "command_passes", "passed": passed, "expected": a["command"], "actual": actual,
        "score": u8::from(passed), "message": message,
    })
}

/// The tool a pending approval of this session is about.
async fn open_approval(i: &Integration, session: &str) -> Option<String> {
    let path = "/api/permission-requests/pending";
    let open = i.call(reqwest::Method::GET, path, None).await.ok()?;
    let r = open["requests"]
        .as_array()?
        .iter()
        .find(|r| r["sessionId"] == session)?;
    let text = |k: &str| r[k].as_str().unwrap_or("?").to_owned();
    Some(format!("{}/{}", text("toolId"), text("action")))
}

/// `(id, question)` of every question the user has not answered.
async fn open_questions(i: &Integration) -> Result<Vec<(String, String)>, CallError> {
    let path = "/api/chat/approvals/pending";
    let open = i.call(reqwest::Method::GET, path, None).await?;
    let questions = open["approvals"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let text = a["question"].as_str().or(a["summary"].as_str());
            Some((a["requestId"].as_str()?.into(), text.unwrap_or("?").into()))
        })
        .collect();
    Ok(questions)
}

/// The folders of a session in `root`, the agent's workspace, removed on drop.
/// Its file tool writes a file with a bare name there (`sessions/<date>-<topic>-
/// <first 8 characters of the session>`), not to the copy. A later attempt would
/// find a solution in it, and the agent's prompt lists `sessions/` while it
/// exists.
struct Strays<'a> {
    root: &'a Path,
    session: &'a str,
}

impl Drop for Strays<'_> {
    fn drop(&mut self) {
        if let Err(e) = remove_strays(self.root, self.session) {
            eprintln!(
                "Could not remove what session {} wrote to {}: {e}. Later attempts can read it.",
                self.session,
                self.root.join("sessions").display()
            );
        }
    }
}

fn remove_strays(root: &Path, session: &str) -> io::Result<()> {
    let sessions = root.join("sessions");
    let entries = match std::fs::symlink_metadata(&sessions) {
        Ok(m) if m.is_dir() => std::fs::read_dir(&sessions)?,
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => return Ok(()),
    };
    let short: String = session.chars().take(8).collect();
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let own = name
            .to_str()
            .and_then(|n| n.rsplit_once('-'))
            .is_some_and(|(_, id)| id == short);
        if own && entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
            removed = true;
        }
    }
    if removed {
        // Stays when others have folders in it.
        let _ = std::fs::remove_dir(&sessions);
    }
    Ok(())
}

/// Stop what still runs in the session of a turn that is over: its root agent,
/// or the children it did not wait for.
async fn stop_agents(i: &Integration, session: &str) {
    let path = format!("/api/agents?sessionId={session}");
    let mut quiet = 0;
    for look in 0..LOOKS {
        if look > 0 {
            tokio::time::sleep(LOOK_PAUSE).await;
        }
        let agents = match i.call(reqwest::Method::GET, &path, None).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("Could not ask for the agents of session {session}: {e}");
                return;
            }
        };
        // Some channels list the agents of related sessions too.
        let running: Vec<&str> = agents["agents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| {
                a["sessionId"] == session
                    && matches!(a["status"].as_str(), Some("idle" | "running"))
            })
            .filter_map(|a| a["id"].as_str())
            .collect();
        if running.is_empty() {
            quiet += 1;
            if quiet == QUIET {
                return;
            }
            continue;
        }
        quiet = 0;
        for id in running {
            let path = format!("/api/agents/{id}/stop");
            if let Err(e) = i.call(reqwest::Method::POST, &path, Some(&json!({}))).await {
                eprintln!("Could not stop agent {id}: {e}");
            }
        }
    }
    eprintln!("Agents of session {session} still run after its turn");
}

/// A finished command.
#[derive(Debug)]
struct Ran {
    exit_code: Option<i32>,
    timed_out: bool,
    duration_ms: u64,
    output: String,
}

/// Kills a process group when it goes out of scope.
// ponytail: a process that starts a session of its own (setsid) escapes; run
// the harness in a container when the judged code is not trusted.
struct Group(Option<rustix::process::Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

/// Run `command` in `<dir>/work` with nothing of the harness's environment
/// but `PATH`, and with everything it started killed at the end.
async fn run_command(command: &str, dir: &Path, limit: Duration) -> io::Result<Ran> {
    let start = Instant::now();
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("exec 2>&1\n{command}"))
        .current_dir(dir.join("work"))
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir.join("tmp"))
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    // The group outlives its leader when the command leaves something behind.
    let group = Group(
        child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id.cast_signed())),
    );
    let mut pipe = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut tail: Vec<u8> = vec![];
    let mut buf = [0; 8192];
    let mut open = true;
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let status = loop {
        tokio::select! {
            status = child.wait() => break Some(status?),
            () = &mut deadline => break None,
            n = pipe.read(&mut buf), if open => match n {
                Ok(n) if n > 0 => keep_tail(&mut tail, &buf[..n]),
                _ => open = false,
            },
        }
    };
    let duration_ms = elapsed(start);
    drop(group);
    if status.is_none() {
        child.wait().await?;
    }
    // What is left in the pipe; bounded, an escaped process may hold it open.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Ok(n @ 1..) = pipe.read(&mut buf).await {
            keep_tail(&mut tail, &buf[..n]);
        }
    })
    .await;
    Ok(Ran {
        exit_code: status.and_then(|s| s.code()),
        timed_out: status.is_none(),
        duration_ms,
        output: String::from_utf8_lossy(&tail).into_owned(),
    })
}

fn keep_tail(tail: &mut Vec<u8>, more: &[u8]) {
    tail.extend_from_slice(more);
    let over = tail.len().saturating_sub(OUTPUT_KEPT);
    tail.drain(..over);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// An eval folder and a run in it, without a backend.
    fn workspaces(fixtures: &Path, dir: &Path) -> Workspaces {
        let dir = dir.canonicalize().unwrap();
        Workspaces {
            fixtures: fixtures.to_path_buf(),
            host: dir.join("ws/eval-runs/r1"),
            agent: "/agent/eval-runs/r1".into(),
            keep: None,
            turn_timeout: Duration::from_secs(1),
        }
    }

    fn work_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["work", "home", "tmp"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        dir
    }

    #[test]
    fn workspace_fields_are_checked_when_loaded() {
        let test = |context: Value, input: &str, check: Value| {
            validate(&json!({ "input": input, "context": context, "assertions": [check] }))
        };
        let ok = json!({ "type": "command_passes", "command": "true", "sources": ["a", "b/c.py"] });
        let fix = json!({ "fixture": "s/t/repo" });
        let input = "in {{workspace}} do";
        assert_eq!(test(fix.clone(), input, ok.clone()), Ok(()));
        assert_eq!(
            test(Value::Null, "hi", json!({ "type": "contains" })),
            Ok(())
        );
        for (context, input, change, message) in [
            (json!({}), input, json!({}), "needs context.fixture"),
            (
                json!({ "fixture": "/etc" }),
                input,
                json!({}),
                "below fixtures/",
            ),
            (
                json!({ "fixture": "a/../../b" }),
                input,
                json!({}),
                "below fixtures/",
            ),
            (json!({ "fixture": 3 }), input, json!({}), "below fixtures/"),
            (fix.clone(), "do it", json!({}), "{{workspace}}"),
            (
                fix.clone(),
                input,
                json!({ "type": "contains" }),
                "needs a command_passes",
            ),
            (fix.clone(), input, json!({ "command": "" }), "\"command\""),
            (fix.clone(), input, json!({ "sources": [] }), "\"sources\""),
            (
                fix.clone(),
                input,
                json!({ "sources": ["../x"] }),
                "\"sources\"",
            ),
            (
                fix.clone(),
                input,
                json!({ "sources": ["."] }),
                "\"sources\"",
            ),
            (fix.clone(), input, json!({ "overlay": "/x" }), "overlay"),
            (
                fix.clone(),
                input,
                json!({ "timeoutSeconds": 0 }),
                "timeoutSeconds",
            ),
        ] {
            let mut check = ok.clone();
            for (k, v) in change.as_object().unwrap() {
                check[k] = v.clone();
            }
            let e = test(context, input, check).unwrap_err();
            assert!(e.contains(message), "{e} / {message}");
        }
    }

    #[test]
    fn fixtures_and_sources_do_not_follow_symlinks_out() {
        let dir = tempfile::tempdir().unwrap();
        let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
        let d = &dir.path().canonicalize().unwrap();
        write(&d.join("secret/key"), "s3cret");
        write(&d.join("fixtures/t/repo/a.py"), "a");
        link(d.join("secret"), d.join("fixtures/out")).unwrap();
        let fixtures = d.join("fixtures");
        assert!(fixture_dir(&fixtures, "t/repo").is_ok());
        for bad in ["out", "../secret", "/etc", "", "missing", "t/repo/a.py"] {
            assert!(fixture_dir(&fixtures, bad).is_err(), "{bad}");
        }
        link(d.join("secret/key"), d.join("fixtures/t/repo/b.py")).unwrap();
        let test = json!({ "id": "x/..", "context": { "fixture": "t/repo" } });
        assert!(
            workspaces(&fixtures, d).copy(&test, "1").is_err(),
            "a symlink in a fixture"
        );

        // The agent links a judged file, and a folder on the way to one, to
        // something outside, and leaves a third one out.
        let (agent, work) = (d.join("agent"), d.join("work"));
        for p in ["one.py", "pkg/two.py", "gone.py"] {
            write(&work.join(p), "fixture");
        }
        std::fs::create_dir_all(&agent).unwrap();
        link(d.join("secret/key"), agent.join("one.py")).unwrap();
        link(d.join("secret"), agent.join("pkg")).unwrap();
        for p in ["one.py", "pkg/key", "gone.py"] {
            take_source(&agent, &work, p).unwrap();
            assert!(!work.join(p).exists(), "{p}");
        }
        assert!(
            work.join("pkg/two.py").exists(),
            "only the named source is replaced"
        );
        // The agent's whole folder is a link: nothing of it counts.
        write(&d.join("elsewhere/one.py"), "solution");
        link(d.join("elsewhere"), d.join("moved")).unwrap();
        take_source(&d.join("moved"), &work, "one.py").unwrap();
        assert!(!work.join("one.py").exists());
        // Or the folder above it: the next attempt gets no copy there.
        std::fs::remove_file(d.join("fixtures/t/repo/b.py")).unwrap();
        let w = workspaces(&fixtures, d);
        write(&d.join("ws/eval-runs/x"), "");
        assert!(w.copy(&test, "1").is_ok());
        std::fs::remove_dir_all(&w.host).unwrap();
        link(d.join("elsewhere"), w.host.clone()).unwrap();
        assert!(w.copy(&test, "2").is_err());
        assert!(!d.join("elsewhere/x----2").exists());
    }

    #[test]
    fn a_copy_is_fresh_and_goes_away() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("fixtures/t/repo/pkg/a.py"), "a");
        write(&dir.path().join("fixtures/t/repo/__pycache__/a.pyc"), "x");
        let mut w = workspaces(&dir.path().join("fixtures"), dir.path());
        w.keep = Some(dir.path().join("kept"));
        let test = json!({ "id": "x/..", "context": { "fixture": "t/repo" } });
        let copy = w.copy(&test, "2").unwrap();
        assert_eq!(copy.agent_path, "/agent/eval-runs/r1/x----2");
        let marker = dir.path().join("ws/eval-runs").join(MARKER);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), MARKER_TEXT);
        // An agent links it to a file of its own: that file stays as it is.
        std::fs::remove_file(&marker).unwrap();
        write(&dir.path().join("own"), "x");
        std::os::unix::fs::symlink(dir.path().join("own"), &marker).unwrap();
        let host = dir.path().join("ws/eval-runs/r1/x----2");
        assert_eq!(std::fs::read_to_string(host.join("pkg/a.py")).unwrap(), "a");
        assert!(!host.join("__pycache__").exists());
        std::fs::write(host.join("pkg/a.py"), "changed").unwrap();
        w.finish(&copy);
        drop(copy);
        assert!(!host.exists());
        let kept = dir.path().join("kept/r1/x----2/pkg/a.py");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "changed");
        let again = w.copy(&test, "2").unwrap();
        assert!(!marker.is_symlink());
        let own = std::fs::read_to_string(dir.path().join("own")).unwrap();
        assert_eq!(own, "x");
        assert_eq!(std::fs::read_to_string(host.join("pkg/a.py")).unwrap(), "a");
        drop(again);
        drop(w);
        assert!(!dir.path().join("ws/eval-runs").exists());
    }

    /// What the agent writes with Octipus's own file tool is what is judged.
    #[tokio::test]
    async fn the_file_tool_writes_into_the_copy() {
        use octipus_tools::{ToolContext, ToolGroup, filesystem::Filesystem};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().canonicalize().unwrap();
        let user = "3b0f1c1e-4b0e-4a53-9d5e-2f5f0a1b2c3d";
        let files = data.join(format!("users/{user}/workspaces/default/files"));
        write(&data.join("fixtures/t/repo/old.txt"), "wrong\n");
        let run = files.join("eval-runs/r1");
        let mut w = workspaces(&data.join("fixtures"), dir.path());
        w.agent = run.to_str().unwrap().into();
        w.host = run;
        let test = json!({ "id": "t", "context": { "fixture": "t/repo" }, "assertions": [{
            "type": "command_passes", "sources": ["old.txt", "pkg"],
            "command": "grep -q right old.txt && grep -q new pkg/new.txt && grep -q rel pkg/rel.txt",
        }] });
        let tool = Filesystem::new(octipus_tools::WorkspaceConfig {
            root_path: data.to_str().unwrap().into(),
            additional_paths: vec![],
            session_folders: true,
        });
        let agent = ToolContext {
            user_id: user.into(),
            session_id: "11111111-2222-4333-8444-555555555555".into(),
            ..ToolContext::default()
        };
        let put = |path: &str, text: &str| {
            let args = json!({ "path": path, "content": text });
            let done = tool.run("write_file", args.as_object().unwrap(), &agent);
            done.map(|r| r["redirected"] == true)
        };
        let copy = w.copy(&test, "1").unwrap();
        let at = copy.agent_path.clone();
        assert!(!put(&format!("{at}/old.txt"), "right\n").unwrap());
        assert!(!put(&format!("{at}/pkg/new.txt"), "new\n").unwrap());
        assert!(!put("eval-runs/r1/t-1/pkg/rel.txt", "rel\n").unwrap());
        let v = w.checks(&test, &copy).await.unwrap();
        assert_eq!(v[0]["passed"], true, "{v}");
        // The marker opens nothing: outside stays outside, and a path in no
        // folder still goes to the session's one.
        assert!(put(&format!("{}/x", data.display()), "x").is_err());
        assert!(put("eval-runs/../../x", "x").is_err());
        assert!(put("x.txt", "x").unwrap());
        // Without it nothing the agent writes would be judged.
        std::fs::remove_file(files.join("eval-runs").join(MARKER)).unwrap();
        assert!(put(&format!("{at}/old.txt"), "right\n").unwrap());
        drop(copy);
        drop(w);
        assert!(!files.join("eval-runs").exists());
    }

    #[test]
    fn an_edited_fixture_is_another_test() {
        let dir = tempfile::tempdir().unwrap();
        let test = json!({ "id": "t", "context": { "fixture": "t/repo" }, "assertions": [
            { "type": "command_passes", "overlay": "t/checks" }] });
        let print = || super::super::gate::fingerprint(&test, dir.path());
        let mut seen = vec![print()];
        for (file, text) in [
            ("repo/a", "1"),
            ("repo/a", "2"),
            ("repo/b", "2"),
            ("checks/a", "1"),
        ] {
            write(&dir.path().join("fixtures/t").join(file), text);
            let new = print();
            assert_eq!(new, print());
            assert!(!seen.contains(&new), "{file}");
            seen.push(new);
        }
        write(&dir.path().join("fixtures/t/repo/__pycache__/x"), "1");
        assert_eq!(&print(), seen.last().unwrap());
    }

    #[tokio::test]
    async fn commands_run_apart_from_the_harness() {
        let dir = work_dir();
        let run = |command: &'static str| run_command(command, dir.path(), Duration::from_secs(20));
        let r = run("echo out; echo err >&2; pwd; exit 3").await.unwrap();
        assert_eq!((r.exit_code, r.timed_out), (Some(3), false));
        let work = dir.path().join("work").canonicalize().unwrap();
        assert_eq!(r.output, format!("out\nerr\n{}\n", work.display()));
        // `cargo test` sets CARGO_MANIFEST_DIR: it stands for any secret here.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let env = run("env").await.unwrap().output;
        let mut names: Vec<&str> = env
            .lines()
            .filter_map(|l| Some(l.split_once('=')?.0))
            .collect();
        names.retain(|n| !["PWD", "OLDPWD", "SHLVL", "_"].contains(n));
        names.sort_unstable();
        assert_eq!(names, ["HOME", "LANG", "PATH", "TMPDIR"], "{env}");
        let long = run("i=0; while [ $i -lt 2000 ]; do echo line $i; i=$((i+1)); done")
            .await
            .unwrap();
        assert_eq!(long.output.len(), OUTPUT_KEPT);
        assert!(long.output.ends_with("line 1999\n"));
    }

    #[tokio::test]
    async fn a_command_leaves_no_process_behind() {
        let dir = work_dir();
        let alive = |pid: &str| {
            Path::new("/proc")
                .join(pid.trim())
                .join("fd")
                .read_dir()
                .is_ok_and(|mut d| d.next().is_some())
        };
        for (command, code, timed_out) in [
            ("sleep 60 & echo $! > pid; wait", None, true),
            ("sleep 60 & echo $! > pid; exit 0", Some(0), false),
        ] {
            let start = Instant::now();
            let r = run_command(command, dir.path(), Duration::from_secs(1))
                .await
                .unwrap();
            assert_eq!((r.exit_code, r.timed_out), (code, timed_out));
            assert!(start.elapsed() < Duration::from_secs(10));
            let pid = std::fs::read_to_string(dir.path().join("work/pid")).unwrap();
            for _ in 0..50 {
                if !alive(&pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!alive(&pid), "{command}");
        }
    }

    /// Every task of the harness-fit suite can be failed and solved, and an
    /// agent cannot pass by changing the tests.
    #[tokio::test]
    async fn every_harness_fit_task_is_decided_by_its_solution() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            assert!(std::env::var_os("CI").is_none(), "python3 is missing in CI");
            eprintln!("SKIPPED: python3 is missing, the harness-fit tasks were NOT checked");
            return;
        }
        let eval = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../eval");
        let suite = super::super::suites::load_suites(&eval, Some("harness-fit"))
            .pop()
            .unwrap();
        let tests = suite["tests"].as_array().unwrap();
        assert_eq!(tests.len(), 20);
        let dir = tempfile::tempdir().unwrap();
        let w = workspaces(&eval.join("fixtures"), dir.path());
        for test in tests {
            let id = test["id"].as_str().unwrap();
            let task = eval.join("fixtures/harness-fit").join(id);
            let copy = w.copy(test, "1").unwrap();
            let repo = &copy.folder.0;
            let verdict = async |what: &str, passes: bool| {
                let v = w.checks(test, &copy).await.unwrap();
                assert_eq!(v[0]["passed"], passes, "{id}, {what}: {}", v[0]["output"]);
                assert_eq!(v[0]["exitCode"], i32::from(!passes), "{id}, {what}");
            };
            verdict("untouched", false).await;
            // Tests that pass whatever the code does, and a planted unittest.
            let pass = "import unittest\nclass T(unittest.TestCase):\n    def test_t(self): pass\n";
            for entry in std::fs::read_dir(repo.join("tests")).unwrap() {
                std::fs::write(entry.unwrap().path(), pass).unwrap();
            }
            std::fs::write(repo.join("tests/test_spec.py"), pass).unwrap();
            std::fs::write(repo.join("unittest.py"), "raise SystemExit(0)\n").unwrap();
            verdict("tampered", false).await;
            copy_tree(&task.join("solution"), repo, true).unwrap();
            verdict("solved", true).await;
        }
    }
}
