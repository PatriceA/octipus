//! Messages to an agent at work, over the real socket: they end its wait for
//! children, and a parent's message reaches a child inside its CLI run.
use super::*;
use futures_util::{SinkExt as _, StreamExt as _};
use std::os::unix::fs::PermissionsExt as _;
use tokio_tungstenite::tungstenite::Message;

/// A `claude` that takes live input. As a root it starts a child and waits for
/// it through the bridge, as a child it is busy with a command. It answers with
/// what it was given: the wait's result, then the message. Asked to merge its
/// child's result, it repeats that answer and what it was asked.
const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
def call(name, args):
    r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
        json.dumps({"name": name, "arguments": args}).encode(),
        {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
        return json.dumps(json.load(a))
def tool(id, name): out(type="assistant", message={"id": id, "content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]})
def done(id): out(type="user", message={"content": [{"type": "tool_result", "tool_use_id": id, "content": "x"}]})
task = sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
seen = ""
def result(text):
    out(type="result", subtype="success", result=text, session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
    sys.exit()
if "subagents reported" in task:
    result(open(sys.argv[0] + ".answer").read() + " MERGED " + task)
if "MARK-CHILD" in task:
    tool("t1", "Bash")
else:
    call("spawn_child", {"role": "coding", "taskBrief": "MARK-CHILD wait"})
    tool("t1", "mcp__octipus__collect_children")
    open(sys.argv[0] + ".waits", "w").close()
    seen = call("collect_children", {})
    done("t1")
frame = json.loads(sys.stdin.readline())
out(type="user", uuid=frame["uuid"], message={"content": "read"})
text = seen + " READ " + json.dumps(frame)
with open(sys.argv[0] + ".part", "w") as f: f.write(text)
os.rename(sys.argv[0] + ".part", sys.argv[0] + ".answer")
result(text)
"#;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct Live {
    pub(super) app: Router,
    addr: SocketAddr,
    server: Option<tokio::task::JoinHandle<()>>,
    ws: Socket,
}

impl Live {
    pub(super) async fn start(pool: &PgPool) -> Self {
        Self::serve(&Self::state(pool)).await
    }

    pub(super) fn state(pool: &PgPool) -> Arc<AppState> {
        Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
                .with_native(Native::new(pool.clone(), env())),
        )
    }

    pub(super) async fn serve(state: &Arc<AppState>) -> Self {
        let app = router(Arc::clone(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move {
            axum::serve(listener, service).await.unwrap();
        });
        Self::connect(app, addr, Some(server), "webchat").await
    }

    /// One more client of the same server.
    pub(super) async fn again(&self) -> Self {
        self.again_as("webchat").await
    }

    /// One more client, of the type `client`.
    pub(super) async fn again_as(&self, client: &str) -> Self {
        Self::connect(self.app.clone(), self.addr, None, client).await
    }

    async fn connect(
        app: Router,
        addr: SocketAddr,
        server: Option<tokio::task::JoinHandle<()>>,
        client: &str,
    ) -> Self {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
            .await
            .unwrap();
        let mut live = Self {
            app,
            addr,
            server,
            ws,
        };
        live.send(json!({"type": "auth", "method": "session_token",
            "credentials": {"token": "alice"}, "clientType": client}))
            .await;
        live.until("auth_ok").await;
        live
    }

    /// Subscribe to every event; the snapshot of open questions it brings.
    pub(super) async fn subscribe(&mut self) -> Value {
        self.send(json!({"type": "subscribe", "patterns": ["*"]}))
            .await;
        self.until("permission.pending").await
    }

    pub(super) async fn send(&mut self, frame: Value) {
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    pub(super) async fn until(&mut self, kind: &str) -> Value {
        self.frame(kind, &mut Vec::new(), |f| f["type"] == kind)
            .await
    }

    /// The next event of `kind`; every frame read goes into `seen`.
    pub(super) async fn event(&mut self, kind: &str, seen: &mut Vec<Value>) -> Value {
        self.frame(kind, seen, |f| f["event"]["type"] == kind).await["event"].take()
    }

    /// Everything the server has sent so far.
    pub(super) async fn drain(&mut self, seen: &mut Vec<Value>) {
        self.send(json!({"type": "ping"})).await;
        self.frame("pong", seen, |f| f["type"] == "pong").await;
    }

    async fn frame(
        &mut self,
        what: &str,
        seen: &mut Vec<Value>,
        wanted: impl Fn(&Value) -> bool,
    ) -> Value {
        let found = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let m = self.ws.next().await.unwrap().unwrap();
                if let Ok(v) = serde_json::from_str::<Value>(m.to_text().unwrap_or_default()) {
                    seen.push(v.clone());
                    if wanted(&v) {
                        return v;
                    }
                }
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("no {what} frame after {}", json!(seen)))
    }

    async fn steer(&mut self, text: &str) {
        self.send(
            json!({"type": "chat.steer", "sessionId": CHAT, "content": text, "mode": "steer"}),
        )
        .await;
    }

    /// A turn of the row `root-model`, running in the background.
    pub(super) fn turn(&self, message: &str) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let (app, body) = (
            self.app.clone(),
            json!({"message": message, "sessionId": CHAT, "model": "root-model"}),
        );
        tokio::spawn(async move { request(&app, "POST", "/api/chat", body).await })
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

/// `root-model` beside the lanes' `chat-model`; `cli` names the row that runs
/// the stand-in `claude`.
async fn rows(pool: &PgPool, bin: &std::path::Path, cli: &str) -> std::path::PathBuf {
    rows_with(pool, bin, cli, CLAUDE).await
}

/// [`rows`], with `script` as the stand-in.
pub(super) async fn rows_with(
    pool: &PgPool,
    bin: &std::path::Path,
    cli: &str,
    script: &str,
) -> std::path::PathBuf {
    let claude = bin.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    setting(
        pool,
        "cliModels.claudeCode.binaryPath",
        &claude.to_string_lossy(),
        "string",
    )
    .await;
    exec(
        pool,
        &format!(
            "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
             SELECT 'root-model', provider, 'root-model', endpoint, metadata, true, true
               FROM model_config WHERE name = 'chat-model';
             UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = '{cli}';"
        ),
    )
    .await;
    claude
}

async fn until(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out: {what}");
}

async fn child_status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status::text FROM agents WHERE role = 'coding'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Children whose result nobody took.
async fn uncollected(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM swarm_nodes WHERE parent_node_id IS NOT NULL AND collected_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// What the child of a waiting root reports in the end.
const LATE: &str = "LATE-FINDINGS lighthouse opens tuesday after the storm season";

/// A message to a parent that waits for its child ends the wait at once, the
/// parent's next request holds it, and the child keeps running. The parent
/// then answers without collecting: the turn still waits for the child, and
/// its result is in the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_ends_a_native_roots_wait_for_its_child() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 15_000, "content": LATE}),
        json!({"when": "WAIT-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD wait"})),
        ]}),
        json!({"when": SPAWNED, "content": "", "tool_calls": [
            call("col", "collect_children", &json!({})),
        ]}),
        json!({"when": "STEER-MARK", "content": "ROOT-READ-IT"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    rows(&pool, bin.path(), "none").await;
    let mut live = Live::start(&pool).await;
    let turn = live.turn("WAIT-RUN delegate it");
    // Child and root have both called: the root now waits in its collect.
    until("the wait", async || fake.chats.lock().unwrap().len() >= 3).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    live.steer("STEER-MARK new plan").await;
    until("the message", async || {
        fake.chats.lock().unwrap().len() >= 4
    })
    .await;
    assert_eq!(child_status(&pool).await, "running");
    let read = fake.chats.lock().unwrap()[3].clone();
    assert!(read["messages"].to_string().contains("STEER-MARK"));
    let waited = &tool_results(&read)["col"];
    assert!(waited.contains("guidance"), "{waited}");
    assert!(!waited.contains(LATE), "{waited}");

    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(child_status(&pool).await, "completed");
    // The model was given the result, said "done", and the user still sees it.
    let merge = fake.chats.lock().unwrap().last().unwrap().clone();
    let given = merge["messages"].as_array().unwrap().last().unwrap();
    assert!(given.to_string().contains(LATE), "{given}");
    let answer = body["response"].as_str().unwrap();
    assert!(answer.starts_with("done"), "{answer}");
    assert!(answer.contains(LATE), "{answer}");
    assert_eq!(uncollected(&pool).await, 0);
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A parent whose run fails leaves no child at work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_root_stops_its_child() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let refused = json!({"when": SPAWNED, "delay_ms": 2000, "status": 400});
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 60_000, "content": LATE}),
        json!({"when": "FAIL-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD wait"})),
        ]}),
        refused.clone(),
        refused.clone(),
        refused.clone(),
        refused,
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    rows(&pool, bin.path(), "none").await;
    let live = Live::start(&pool).await;
    let (status, body) = live.turn("FAIL-RUN delegate it").await.unwrap();
    assert!(!body.to_string().contains(LATE), "{status} {body}");
    until("the child's end", async || {
        child_status(&pool).await != "running"
    })
    .await;
    assert_eq!(child_status(&pool).await, "stopped", "{status} {body}");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The same for a root in a vendor CLI: the wait's answer already carries the
/// message, and the CLI gets it as a person's urgent input too. Its child's
/// result reaches it in one more turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_ends_a_cli_roots_wait_for_its_child() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 15_000, "content": LATE}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let claude = rows(&pool, bin.path(), "root-model").await;
    let state = Live::state(&pool);
    let mut live = Live::serve(&state).await;
    let turn = live.turn("delegate it");
    let waits = claude.with_extension("waits");
    until("the wait", async || waits.exists()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // It waits without events: the orphan reaper must see it as busy.
    let agents = state.agent_manager().unwrap().get_by_session(CHAT);
    let waiting = agents.iter().find(|a| a.context().root).unwrap();
    assert!(waiting.activity().blocked_since.is_some());

    live.steer("STEER-MARK new plan").await;
    let first = claude.with_extension("answer");
    until("the first answer", async || first.exists()).await;
    assert_eq!(child_status(&pool).await, "running");
    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(waiting.activity().blocked_since.is_none());
    assert_eq!(child_status(&pool).await, "completed");
    assert_eq!(uncollected(&pool).await, 0);
    let (answer, merge) = body["response"]
        .as_str()
        .unwrap()
        .split_once(" MERGED ")
        .expect("a merge turn");
    assert!(merge.contains(LATE), "{merge}");
    let (waited, read) = answer.split_once(" READ ").expect(answer);
    assert!(waited.contains("STEER-MARK new plan"), "{waited}");
    assert!(!waited.contains(LATE), "{waited}");
    let frame = serde_json::Deserializer::from_str(read)
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(frame["message"]["content"], "STEER-MARK new plan");
    assert_eq!(frame["priority"], "now");
    assert_eq!(frame["origin"]["kind"], "human");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that writes its report before its last tool call.
const REPORTER: &str = r#"#!/usr/bin/env python3
import json, sys
def out(**e): print(json.dumps(e), flush=True)
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
out(type="assistant", message={"id": "m1", "content": [{"type": "text", "text": "REPORT the lighthouse opens tuesday"}]})
out(type="assistant", message={"id": "m1", "content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": "true"}}]})
out(type="user", message={"content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]})
out(type="assistant", message={"id": "m2", "content": [{"type": "text", "text": "Done, see above"}]})
out(type="result", subtype="success", result="Done, see above", session_id="v", num_turns=2, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// What a vendor CLI writes between its tool calls stays in the chat: its last
/// message may only point to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_cli_says_before_its_answer_is_stored() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![]).await;
    seed(&pool, &fake, root.path()).await;
    rows_with(&pool, bin.path(), "root-model", REPORTER).await;
    let mut live = Live::start(&pool).await;
    live.subscribe().await;
    let (status, body) = live.turn("report").await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, content, metadata->>'kind' FROM messages
          WHERE session_id = $1::uuid AND role = 'assistant' AND agent_id IS NOT NULL
          ORDER BY created_at, id",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    let report = "REPORT the lighthouse opens tuesday";
    let shown: Vec<_> = stored
        .iter()
        .map(|(_, text, kind)| (text.as_str(), kind.as_deref()))
        .collect();
    assert_eq!(
        shown,
        [(report, Some("progress")), ("Done, see above", None)]
    );
    // The open chat keeps it by its row, not as a passing status line.
    let event = live.event("rootAgent.status", &mut Vec::new()).await;
    assert_eq!(event["payload"]["message"], report);
    assert_eq!(event["payload"]["messageId"], json!(stored[0].0));
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A child's `claude` that writes a file outside the chat's folder with its own
/// tool (`SIDE-TREE`), or only says it did after its edit failed.
const WRITER: &str = r#"#!/usr/bin/env python3
import json, sys
def out(**e): print(json.dumps(e), flush=True)
task = sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
if "SIDE-TREE" in task:
    path = sys.argv[0] + ".side-tree"
    open(path, "w").write("x")
    out(type="assistant", message={"id": "m", "content": [{"type": "tool_use", "id": "w", "name": "Write", "input": {"file_path": path, "content": "x"}}]})
    out(type="user", message={"content": [{"type": "tool_result", "tool_use_id": "w", "content": "ok"}]})
else:
    out(type="assistant", message={"id": "m", "content": [{"type": "tool_use", "id": "w", "name": "Edit", "input": {"file_path": "/x", "old_string": "a", "new_string": "b"}}]})
    out(type="user", message={"content": [{"type": "tool_result", "tool_use_id": "w", "is_error": True, "content": "no such text"}]})
out(type="result", subtype="success", result="I changed the file", session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// An agent's own edits are the evidence of a `code-diff`, not only what differs
/// in the chat's folder: a vendor CLI may edit another worktree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_childs_own_edits_count_wherever_they_are() {
    for (cli, task, done) in [
        ("chat-model", "SIDE-TREE change it", true),
        ("chat-model", "NOTHING change it", false),
        // An API model, and so each CLI that has only Octipus's tools.
        ("none", "OCTIPUS-TOOL change it", true),
    ] {
        let (pg, _url, pool) = common::start_pg().await;
        let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let fake = Fake::start(vec![
            json!({"when": "EDIT-RUN", "content": "", "tool_calls": [
                call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": task,
                    "expectedOutput": {"shape": "code-diff"}})),
            ]}),
            json!({"when": "OCTIPUS-TOOL", "content": "", "tool_calls": [
                call("w", "filesystem__write_file", &json!({"path": "made.txt", "content": "x"})),
            ]}),
        ])
        .await;
        seed(&pool, &fake, root.path()).await;
        rows_with(&pool, bin.path(), cli, WRITER).await;
        role_tools(&pool, "coding", &json!(["filesystem"])).await;
        exec(
            &pool,
            &format!(
                "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
                   ('{ALICE}', 'filesystem', 'write', 'ALLOW')"
            ),
        )
        .await;
        let live = Live::start(&pool).await;
        let (status, body) = live.turn("EDIT-RUN do it").await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let results: Vec<String> = sqlx::query_scalar(
            "SELECT result::text FROM swarm_nodes WHERE parent_node_id IS NOT NULL ORDER BY created_at",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let first: Value = serde_json::from_str(&results[0]).unwrap();
        let changed = &first["receipt"]["sideEffects"]["filesChanged"];
        if done {
            assert_eq!(
                (&first["status"], changed),
                (&json!("ok"), &json!(1)),
                "{first}"
            );
            assert_eq!(results.len(), 1, "no retry");
        } else {
            assert_eq!(first["status"], "contract_failed", "{first}");
            assert_eq!(changed, &json!(0));
        }
        drop(live);
        drop(fake);
        pool.close().await;
        drop(pg);
    }
}

/// `steer_child` reaches a child's vendor CLI while that works, as an ordinary
/// message: a parent agent is not a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parents_message_reaches_a_child_inside_its_cli_run() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "TELL-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD wait"})),
        ]}),
        // Until the child's CLI has started, the wait only times out.
        json!({"when": SPAWNED, "delay_ms": 3000, "content": "", "tool_calls": [
            call("tell", "steer_child", &json!({"childId": "$CHILD", "message": "PARENT-MARK"})),
            call("col", "collect_children", &json!({})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    rows(&pool, bin.path(), "chat-model").await;
    let live = Live::start(&pool).await;
    let (status, body) = tokio::time::timeout(Duration::from_secs(40), live.turn("TELL-RUN it"))
        .await
        .expect("the child never read the message")
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    let results = tool_results(chats.last().unwrap());
    assert!(
        results["tell"].starts_with("Guidance queued"),
        "{results:?}"
    );
    let collected = &results["col"];
    assert!(collected.contains("PARENT-MARK"), "{collected}");
    assert!(!collected.contains("priority"), "{collected}");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `/stop` and `/status` from the web chat reach a running turn at once, not
/// after its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_control_command_does_not_wait_for_the_running_turn() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "LONG-RUN", "delay_ms": 30_000, "content": "TOO-LATE"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    rows(&pool, bin.path(), "none").await;
    let mut live = Live::start(&pool).await;
    let turn = live.turn("LONG-RUN think");
    until("the model call", async || {
        !fake.chats.lock().unwrap().is_empty()
    })
    .await;
    live.send(json!({"type": "chat.send", "sessionId": CHAT, "content": "NEXT", "mode": "queue"}))
        .await;
    live.until("chat.delivery").await;
    for (command, says) in [
        ("/status", "running"),
        (
            "/stop",
            "Stopped 1 running agent; 1 queued message dropped.",
        ),
    ] {
        live.send(
            json!({"type": "chat.send", "sessionId": CHAT, "content": command, "turnId": command}),
        )
        .await;
        // Other events of the turn pass by until the command's own answer.
        let answer = loop {
            let event = live.until("event").await;
            if event["event"]["type"] == "chat.response"
                && event["event"]["payload"]["turnId"] == command
            {
                break event["event"]["payload"]["response"].to_string();
            }
        };
        assert!(answer.contains(says), "{command}: {answer}");
    }
    let (_, body) = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the stopped turn ends")
        .unwrap();
    assert!(!body.to_string().contains("TOO-LATE"), "{body}");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `/stop` right after the message: the turn has no agent yet, and still
/// never asks the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_reaches_a_turn_that_is_still_starting() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![json!({"when": "LONG-RUN", "content": "TOO-LATE"})]).await;
    seed(&pool, &fake, root.path()).await;
    rows(&pool, bin.path(), "none").await;
    let mut live = Live::start(&pool).await;
    for text in ["LONG-RUN think", "/stop"] {
        live.send(json!({"type": "chat.send", "sessionId": CHAT, "content": text, "turnId": text}))
            .await;
        if text != "/stop" {
            live.until("chat.delivery").await;
        }
    }
    let (mut stop, mut turn) = (None, None);
    while stop.is_none() || turn.is_none() {
        let event = live.until("event").await["event"].take();
        if event["type"] == "chat.response" {
            let answer = event["payload"]["response"].to_string();
            if event["payload"]["turnId"] == "/stop" {
                stop = Some(answer);
            } else {
                turn = Some(answer);
            }
        } else if event["type"] == "chat.error" {
            // The stop came before the kept message was taken from the queue.
            assert_eq!(event["payload"]["turnId"], "LONG-RUN think", "{event}");
            assert_eq!(event["payload"]["cancelled"], true, "{event}");
            turn = Some(event["payload"]["error"].to_string());
        }
    }
    let (stop, turn) = (stop.unwrap(), turn.unwrap());
    assert!(stop.contains("Stopped 1 running agent"), "{stop}");
    assert!(!turn.contains("TOO-LATE"), "{turn}");
    assert!(fake.chats.lock().unwrap().is_empty(), "{turn}");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}
