//! Workspace tests end to end: `octipus eval` against a fake backend whose
//! "agent" edits files in its workspace, then `octipus eval compare` over the
//! two saved runs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::cli;

const PROVIDER_DOWN: &str =
    "I encountered an error while processing your request: provider unavailable (503)";
const BROKEN_CALL: &str = "I encountered an error while processing your request: 500 Failed to parse tool call arguments as JSON";

struct Fake {
    /// The files root of the token's user.
    root: PathBuf,
    /// Every folder the agent was sent to.
    seen: Mutex<Vec<PathBuf>>,
    stopped: Mutex<Vec<String>>,
    /// Does an agent of the turn's session run?
    running: AtomicBool,
    /// How often its agents were asked for since the turn.
    looks: AtomicUsize,
    turns: AtomicUsize,
}

/// The fake agent. What it does depends on the model it is asked for.
async fn chat(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Response {
    assert_eq!(body["usage"], true);
    assert_eq!(body["sessionId"], "s1");
    let text = body["message"].as_str().unwrap();
    let dir = PathBuf::from(text.strip_prefix("Repair ").unwrap());
    assert!(dir.starts_with(&fake.root), "{text}");
    assert_eq!(
        std::fs::read_to_string(dir.join("answer")).unwrap(),
        "wrong\n",
        "every attempt starts from the fixture"
    );
    fake.seen.lock().unwrap().push(dir.clone());
    // A file with a bare name, from this agent and from its child.
    let sessions = fake.root.join("sessions");
    for own in ["2026-12-22-build-s1", "2026-12-22-general-s1"] {
        let own = sessions.join(own);
        assert!(!own.exists(), "left by an earlier attempt");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("answer"), "right\n").unwrap();
    }
    let model = body["model"].as_str().unwrap_or("default-model");
    let turn = fake.turns.fetch_add(1, Ordering::Relaxed);
    fake.running.store(true, Ordering::Relaxed);
    fake.looks.store(0, Ordering::Relaxed);
    let broken = |text: &str, metadata: Value| {
        let reply = json!({ "response": text, "sessionId": "s1", "metadata": metadata });
        Json(reply).into_response()
    };
    match (model, turn % 3) {
        // The connection breaks off, then a proxy answers for the backend.
        ("dead", _) | ("restarted", 0) => {
            let cut = futures_util::stream::iter([Err::<Bytes, _>(std::io::Error::other("cut"))]);
            return Body::from_stream(cut).into_response();
        }
        ("restarted", 1) => return StatusCode::BAD_GATEWAY.into_response(),
        _ => {}
    }
    match model {
        "breaks" => return broken(BROKEN_CALL, json!({})),
        // Works on one of the files, then the provider fails.
        "outage" => {
            std::fs::write(dir.join("answer"), "right\n").unwrap();
            return broken(PROVIDER_DOWN, json!({ "latencyMs": 5 }));
        }
        "shaky" if turn.is_multiple_of(3) => return broken(PROVIDER_DOWN, json!({})),
        "poor" => {
            let limit = json!({ "limit": { "code": "QUOTA_EXCEEDED" } });
            return broken("The daily budget is used up.", limit);
        }
        _ => {}
    }
    let task = dir.file_name().unwrap().to_str().unwrap().to_owned();
    let solves = match model {
        "base-id" => task.starts_with("easy"),
        "adapted" | "shaky" | "restarted" => true,
        "cheater" => {
            std::fs::write(dir.join("check.sh"), "exit 0\n").unwrap();
            false
        }
        "gone" => {
            let error = json!({ "error": "no model gone", "code": "model_unavailable" });
            return (StatusCode::BAD_REQUEST, Json(error)).into_response();
        }
        // As the real route: a program's turn is refused what it would have to
        // ask for, unless the program says that it looks after the questions.
        "waits" | "asks" if body["oneShot"] == true && body["waitForApproval"] != true => false,
        "waits" | "asks" | "sleeps" => std::future::pending().await,
        _ => false,
    };
    if solves {
        std::fs::write(dir.join("answer"), "right\n").unwrap();
    }
    let used = match model {
        // The registry name of the model id.
        "base-id" => "Base",
        "other" => "default-model",
        m => m,
    };
    let mut reply = json!({ "response": "done", "sessionId": "s1", "toolsUsed": ["filesystem"] });
    if model != "ignored" {
        reply["usage"] = json!({
            "inputTokens": 90, "outputTokens": 10, "totalTokens": 100, "modelCalls": 2,
            "toolCalls": if model == "adapted" { 5 } else { 10 }, "toolErrors": 0,
            "models": ["small-helper", used],
        });
    }
    Json(reply).into_response()
}

async fn backend(root: &Path) -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake {
        root: root.to_path_buf(),
        seen: Mutex::default(),
        stopped: Mutex::default(),
        running: AtomicBool::new(false),
        looks: AtomicUsize::new(0),
        turns: AtomicUsize::new(0),
    });
    let app = axum::Router::new()
        .route(
            "/api/workspace",
            get(|State(f): State<Arc<Fake>>| async move { Json(json!({ "rootPath": f.root })) }),
        )
        .route(
            "/api/sessions",
            post(|| async { Json(json!({ "id": "s1" })) }),
        )
        .route("/api/chat", post(chat))
        .route(
            "/api/models",
            get(|| async { Json(json!({ "models": [{ "name": "Base", "modelId": "base-id" }] })) }),
        )
        .route(
            "/api/permission-requests/pending",
            get(|State(f): State<Arc<Fake>>| async move {
                // Only the turn of the model "waits" asks (see its test).
                let asks = f.root.join("asks").exists();
                let open = json!([
                    { "sessionId": "someone-else", "toolId": "git", "action": "push" },
                    { "sessionId": "s1", "toolId": "shell", "action": "execute" },
                ]);
                let uncertain = f.root.join("uncertain").exists();
                let open = if uncertain {
                    json!([{ "sessionId": "s1", "toolId": "action_recovery", "action": "retry" }])
                } else {
                    open
                };
                Json(json!({ "requests": if asks { open } else { json!([]) } }))
            }),
        )
        .route(
            "/api/chat/approvals/pending",
            get(|State(f): State<Arc<Fake>>| async move {
                let mut open = vec![json!({ "requestId": "old", "question": "Someone else?" })];
                // The agent's question comes with its turn.
                let turns = f.turns.load(Ordering::Relaxed);
                if turns > 0 && f.root.join("question").exists() {
                    let id = format!("new{turns}");
                    open.push(json!({ "requestId": id, "question": "Shall I go on?" }));
                }
                Json(json!({ "approvals": open }))
            }),
        )
        .route(
            "/api/agents",
            get(|State(f): State<Arc<Fake>>| async move {
                // The child of "late" starts after the reply.
                let early = f.looks.fetch_add(1, Ordering::Relaxed) < 2;
                let runs =
                    f.running.load(Ordering::Relaxed) && !(early && f.root.join("late").exists());
                let status = if runs { "running" } else { "stopped" };
                Json(json!({ "agents": [
                    { "id": "a1", "sessionId": "s1", "status": status },
                    { "id": "a0", "sessionId": "s1", "status": "completed" },
                    { "id": "b1", "sessionId": "someone-else", "status": "running" },
                ] }))
            }),
        )
        .route(
            "/api/agents/{id}/stop",
            post(
                |State(f): State<Arc<Fake>>,
                 axum::extract::Path(id): axum::extract::Path<String>| async move {
                    f.stopped.lock().unwrap().push(id);
                    f.running.store(false, Ordering::Relaxed);
                    // The last thing the child of "late" gets done.
                    if f.root.join("late").exists() {
                        let copy = f.seen.lock().unwrap().last().unwrap().clone();
                        std::fs::write(copy.join("answer"), "right\n").unwrap();
                    }
                    Json(json!({ "stopped": true }))
                },
            ),
        )
        .with_state(Arc::clone(&fake));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, fake)
}

/// An eval folder with two tasks, the agent's workspace and the backend.
struct Setup {
    dir: tempfile::TempDir,
    url: String,
    fake: Arc<Fake>,
}

impl Setup {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("eval/fixtures/fit/repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(repo.join("answer"), "wrong\n").unwrap();
        std::fs::write(repo.join("check.sh"), "grep -q right answer\n").unwrap();
        let task = |id: &str| {
            format!(
                "  - id: {id}\n    context:\n      fixture: fit/repo\n    input: Repair {{{{workspace}}}}\n    assertions:\n      - type: command_passes\n        command: sh check.sh\n        sources: [answer]\n"
            )
        };
        std::fs::write(
            dir.path().join("eval/fit.yaml"),
            format!("name: fit\ntests:\n{}{}", task("easy"), task("hard")),
        )
        .unwrap();
        let (url, fake) = backend(&dir.path().canonicalize().unwrap().join("ws")).await;
        Self { dir, url, fake }
    }

    async fn eval(&self, args: &[&str]) -> i32 {
        let mut all = vec!["fit", "-i", "--base-url", &self.url];
        all.extend(args);
        let args: Vec<String> = all.into_iter().map(str::to_owned).collect();
        cli::run(&args, self.dir.path(), None, "eval-token").await
    }

    /// The one saved results file, moved to `name`.
    fn saved(&self, name: &str) -> Value {
        let results = self.dir.path().join("eval/results");
        let files: Vec<PathBuf> = std::fs::read_dir(&results)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let to = self.dir.path().join(name);
        std::fs::rename(&files[0], &to).unwrap();
        serde_json::from_str(&std::fs::read_to_string(to).unwrap()).unwrap()
    }

    /// The outcome of a run of one attempt per task that is a setup error.
    async fn setup_error(&self, args: &[&str]) -> String {
        assert_eq!(self.eval(args).await, 1, "{args:?}");
        let r = self.saved("setup.json");
        let r = &r["suites"][0]["results"][0];
        r["metadata"]["setupError"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_owned()
    }
}

#[tokio::test]
async fn two_runs_and_their_comparison() {
    let s = Setup::new().await;
    let ws = ["--workspace-dir", "ws", "-r", "3", "-m"];
    let run = async |model: &str| {
        let args: Vec<&str> = ws.iter().copied().chain([model]).collect();
        s.eval(&args).await
    };
    assert_eq!(run("base-id").await, 1, "the hard task fails");
    let base = s.saved("base.json");
    assert_eq!(run("adapted").await, 0);
    let adapted = s.saved("adapted.json");
    let suite = &base["suites"][0];
    assert_eq!(
        (&suite["model"], &suite["passed"]),
        (&json!("base-id"), &json!(3))
    );
    let (won, lost) = (&suite["results"][0], &suite["results"][3]);
    assert_eq!(won["usage"]["toolCalls"], 10);
    assert_eq!(won["metadata"]["modelConfirmed"], true);
    assert_eq!(won["metadata"]["answeredBy"], "Base");
    assert_eq!(won["input"], "Repair {{workspace}}");
    let check = &lost["assertions"][0];
    assert_eq!(check["exitCode"], 1);
    assert_eq!(check["timedOut"], false);
    assert_eq!(check["output"], "");
    assert!(check["durationMs"].is_u64(), "{check}");
    assert_eq!(adapted["suites"][0]["fingerprints"], suite["fingerprints"]);
    // Every attempt had a folder of its own, and none is left.
    let mut seen = s.fake.seen.lock().unwrap().clone();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 12);
    assert_eq!(
        std::fs::read_dir(s.dir.path().join("ws")).unwrap().count(),
        0
    );

    let compare = async |a: &str, b: &str| {
        let args = ["compare", a, b].map(str::to_owned);
        cli::run(&args, s.dir.path(), None, "").await
    };
    assert_eq!(compare("base.json", "adapted.json").await, 0);
    assert_eq!(compare("adapted.json", "base.json").await, 1);
    assert_eq!(compare("base.json", "base.json").await, 2);

    assert_eq!(run("cheater").await, 1);
    let cheater = s.saved("cheater.json");
    assert_eq!(
        cheater["suites"][0]["passed"], 0,
        "a changed check does not count"
    );

    // A backend that ignores `model` reports no usage: graded, but no evidence.
    assert_eq!(run("ignored").await, 1);
    let old = s.saved("old.json");
    let r = &old["suites"][0]["results"][0];
    assert_eq!(r["metadata"]["modelConfirmed"], false);
    assert!(r.get("usage").is_none(), "{r}");
    assert_eq!(compare("base.json", "old.json").await, 2);
}

#[tokio::test]
async fn attempts_that_prove_nothing_are_setup_errors() {
    let s = Setup::new().await;
    let ws = |model| ["--workspace-dir", "ws", "-m", model];
    let e = s.setup_error(&["-m", "adapted"]).await;
    assert!(e.contains("--workspace-dir"), "{e}");
    let e = s.setup_error(&ws("other")).await;
    assert!(
        e.contains("asked for model \"other\", but small-helper,default-model answered"),
        "{e}"
    );
    let e = s.setup_error(&ws("gone")).await;
    assert!(e.contains("model_unavailable"), "{e}");
    let e = s.setup_error(&ws("poor")).await;
    assert!(
        e.contains("a limit refused the turn (QUOTA_EXCEEDED): The daily"),
        "{e}"
    );
    // The agent asks for an approval that nobody gives.
    std::fs::write(s.dir.path().join("ws/asks"), "").unwrap();
    s.fake.stopped.lock().unwrap().clear();
    let e = s.setup_error(&ws("waits")).await;
    assert!(e.contains("approval of shell/execute"), "{e}");
    assert_eq!(*s.fake.stopped.lock().unwrap(), ["a1", "a1"]);
    std::fs::write(s.dir.path().join("ws/uncertain"), "").unwrap();
    let e = s.setup_error(&ws("waits")).await;
    assert!(e.contains("/api/auth/recovery-policy"), "{e}");

    let e = s.eval(&["--workspace-dir", "missing"]).await;
    assert_eq!(e, 2);
    std::fs::create_dir(s.dir.path().join("other")).unwrap();
    assert_eq!(
        s.eval(&["--workspace-dir", "other"]).await,
        2,
        "not the agent's folder"
    );
    let inside = ["--workspace-dir", "ws", "--keep-workspaces", "ws/kept"];
    assert_eq!(s.eval(&inside).await, 2);
    // What a killed run left, solutions perhaps.
    std::fs::create_dir_all(s.dir.path().join("ws/eval-runs/old/easy-1")).unwrap();
    assert_eq!(s.eval(&ws("adapted")).await, 2);
    std::fs::remove_dir_all(s.dir.path().join("ws/eval-runs")).unwrap();
    std::os::unix::fs::symlink(s.dir.path(), s.dir.path().join("ws/eval-runs")).unwrap();
    assert_eq!(s.eval(&ws("adapted")).await, 2);
}

#[tokio::test]
async fn a_failed_turn_is_repeated_and_never_graded() {
    let s = Setup::new().await;
    let ws = |model| ["--workspace-dir", "ws", "-m", model];
    assert_eq!(s.eval(&ws("outage")).await, 1);
    let saved = s.saved("outage.json");
    for r in saved["suites"][0]["results"].as_array().unwrap() {
        assert_eq!(r["passed"], false);
        assert_eq!(r["metadata"]["turnFailed"], PROVIDER_DOWN);
        assert_eq!(r["metadata"]["failedTurns"].as_array().unwrap().len(), 3);
        assert_eq!(r["assertions"][0]["actual"], "TURN_FAILED");
        assert_eq!(r["assertions"][0]["message"], PROVIDER_DOWN);
        assert!(r["metadata"]["setupError"].is_null());
    }
    // Every try had a new copy (the fake checks that it is untouched).
    let mut seen = std::mem::take(&mut *s.fake.seen.lock().unwrap());
    assert_eq!(seen.len(), 6);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 6);

    s.fake.turns.store(0, Ordering::Relaxed);
    assert_eq!(s.eval(&ws("shaky")).await, 0, "the second try answers");
    let saved = s.saved("shaky.json");
    let r = &saved["suites"][0]["results"][0];
    assert_eq!(r["passed"], true);
    assert_eq!(r["metadata"]["failedTurns"], json!([PROVIDER_DOWN]));
    assert_eq!(saved["suites"][0]["turnTimeoutSeconds"], 1800);
}

#[tokio::test]
async fn a_broken_tool_call_is_the_models_failure() {
    let s = Setup::new().await;
    assert_eq!(s.eval(&["--workspace-dir", "ws", "-m", "breaks"]).await, 1);
    assert_eq!(s.fake.turns.load(Ordering::Relaxed), 2, "no second try");
    let saved = s.saved("breaks.json");
    for r in saved["suites"][0]["results"].as_array().unwrap() {
        assert_eq!(r["passed"], false);
        assert_eq!(r["metadata"]["brokenCall"], BROKEN_CALL);
        assert!(r["metadata"]["turnFailed"].is_null());
        assert_eq!(r["assertions"][0]["actual"], "BROKEN_CALL");
    }
}

/// What an agent wrote next to its copy is gone before the next attempt; what
/// other sessions wrote stays.
#[tokio::test]
async fn the_session_folders_of_an_attempt_are_removed() {
    let s = Setup::new().await;
    let sessions = s.dir.path().join("ws/sessions");
    // The fake agent checks that it finds none of its own.
    let ws = |model| ["--workspace-dir", "ws", "-r", "2", "-m", model];
    assert_eq!(s.eval(&ws("adapted")).await, 0);
    assert!(!sessions.exists(), "the prompt would list it");
    s.saved("adapted.json");

    let others = ["2026-12-22-build-0s1", "2026-12-22-s1-3f7f186c"];
    for other in others {
        std::fs::create_dir_all(sessions.join(other)).unwrap();
    }
    let elsewhere = s.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("kept"), "").unwrap();
    std::os::unix::fs::symlink(&elsewhere, sessions.join("link-s1")).unwrap();
    // Also after a turn that failed.
    assert_eq!(s.eval(&ws("outage")).await, 1);
    let mut left: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [others[0], others[1], "link-s1"]);
    assert!(elsewhere.join("kept").exists());
}

#[tokio::test]
async fn a_backend_that_comes_back_costs_no_attempt() {
    let s = Setup::new().await;
    let ws = |model| ["--workspace-dir", "ws", "-r", "4", "-m", model];
    assert_eq!(s.eval(&ws("restarted")).await, 0);
    let saved = s.saved("restarted.json");
    let r = &saved["suites"][0]["results"][0];
    let tries = r["metadata"]["failedTurns"].as_array().unwrap();
    assert!(tries[0].as_str().unwrap().starts_with("no reply: error"));
    assert_eq!(tries[1], "no reply: API returned 502: ");
    assert_eq!(saved["suites"][0]["passed"], 8);
    // One that stays away ends the run; what is known stays.
    s.fake.turns.store(0, Ordering::Relaxed);
    assert_eq!(s.eval(&ws("dead")).await, 2);
    assert_eq!(s.fake.turns.load(Ordering::Relaxed), 9);
    let saved = s.saved("dead.json");
    let results = saved["suites"][0]["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for r in results {
        assert_eq!(r["metadata"]["noAnswer"], true);
        assert!(r["metadata"]["turnFailed"].is_string());
        assert!(r["metadata"]["setupError"].is_null());
    }
}

/// The reply does not end what the agent started.
#[tokio::test]
async fn agents_left_running_are_stopped_before_the_check() {
    let s = Setup::new().await;
    std::fs::write(s.dir.path().join("ws/late"), "").unwrap();
    assert_eq!(s.eval(&["--workspace-dir", "ws", "-m", "late"]).await, 0);
    assert_eq!(*s.fake.stopped.lock().unwrap(), ["a1", "a1"]);
    s.saved("late.json");
    // A failed turn is stopped before it is repeated.
    std::fs::remove_file(s.dir.path().join("ws/late")).unwrap();
    s.fake.stopped.lock().unwrap().clear();
    assert_eq!(s.eval(&["--workspace-dir", "ws", "-m", "outage"]).await, 1);
    assert_eq!(s.fake.stopped.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn an_agent_that_asks_the_user_has_failed() {
    let s = Setup::new().await;
    std::fs::write(s.dir.path().join("ws/question"), "").unwrap();
    assert_eq!(s.eval(&["--workspace-dir", "ws", "-m", "asks"]).await, 1);
    let saved = s.saved("asks.json");
    let r = &saved["suites"][0]["results"][0];
    assert_eq!(r["metadata"]["askedUser"], true, "{r}");
    assert_eq!(
        r["assertions"][0]["message"],
        "The agent stopped to ask the user: Shall I go on?"
    );
    assert_eq!(*s.fake.stopped.lock().unwrap(), ["a1", "a1"]);
}

#[tokio::test]
async fn a_turn_without_end_is_a_failed_attempt() {
    let s = Setup::new().await;
    let args = [
        "--workspace-dir",
        "ws",
        "--turn-timeout",
        "1",
        "-m",
        "sleeps",
    ];
    assert_eq!(s.eval(&args).await, 1);
    let saved = s.saved("slow.json");
    let r = &saved["suites"][0]["results"][0];
    assert_eq!(r["metadata"]["timedOut"], true);
    assert!(r["metadata"]["setupError"].is_null());
    assert_eq!(
        r["assertions"][0]["message"],
        "The turn did not end within 1 s"
    );
    assert_eq!(*s.fake.stopped.lock().unwrap(), ["a1", "a1"]);

    // Cancelled in the middle of a turn: the copy goes away, the results of
    // the finished test stay.
    let args = [
        "--workspace-dir",
        "ws",
        "--turn-timeout",
        "2",
        "-m",
        "sleeps",
    ];
    let cut = tokio::time::timeout(std::time::Duration::from_secs(3), s.eval(&args)).await;
    assert!(cut.is_err());
    assert_eq!(s.fake.seen.lock().unwrap().len(), 4);
    let kept = s.saved("cut.json");
    let suite = &kept["suites"][0];
    assert_eq!(suite["results"].as_array().unwrap().len(), 1);
    assert!(suite["fingerprints"]["easy"].is_string());
    assert_eq!(suite["turnTimeoutSeconds"], 2);
    assert_eq!(
        std::fs::read_dir(s.dir.path().join("ws")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn runs_without_a_workspace_leave_these_suites_alone() {
    let s = Setup::new().await;
    std::fs::write(
        s.dir.path().join("eval/plain.yaml"),
        "name: plain\ntests:\n  - id: hi\n    input: hi\n    assertions:\n      - type: latency_under\n        value: 60000\n",
    )
    .unwrap();
    let run = async |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        cli::run(&args, s.dir.path(), None, "").await
    };
    assert_eq!(run(&[]).await, 0);
    let all = s.saved("all.json");
    assert_eq!(all["summary"]["totalSuites"], 1);
    // Asked for by name, unit mode says what is missing.
    assert_eq!(run(&["fit"]).await, 1);
    let r = s.saved("unit.json");
    let e = &r["suites"][0]["results"][0]["metadata"]["setupError"];
    assert!(e.as_str().unwrap().contains("--workspace-dir"), "{e}");
    assert_eq!(
        run(&["fit", "--workspace-dir", "ws"]).await,
        1,
        "needs --integration"
    );
}
