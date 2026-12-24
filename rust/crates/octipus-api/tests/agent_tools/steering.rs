//! Messages to an agent at work, over the real socket: they end its wait for
//! children, and a parent's message reaches a child inside its CLI run.
use super::*;
use futures_util::{SinkExt as _, StreamExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message;

/// A `claude` that takes live input. As a root it starts a child and waits for
/// it through the bridge, as a child it is busy with a command. It answers with
/// what it was given: the wait's result, then the message.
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
out(type="result", subtype="success", result=text, session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Live {
    app: Router,
    server: tokio::task::JoinHandle<()>,
    ws: Socket,
}

impl Live {
    async fn start(pool: &PgPool) -> Self {
        let app = router(Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
                .with_native(Native::new(pool.clone(), env())),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move {
            axum::serve(listener, service).await.unwrap();
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
            .await
            .unwrap();
        let mut live = Self { app, server, ws };
        live.send(json!({"type": "auth", "method": "session_token",
            "credentials": {"token": "alice"}, "clientType": "webchat"}))
            .await;
        live.until("auth_ok").await;
        live
    }

    async fn send(&mut self, frame: Value) {
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    async fn until(&mut self, kind: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = self.ws.next().await.unwrap().unwrap();
                if let Ok(v) = serde_json::from_str::<Value>(m.to_text().unwrap_or_default())
                    && v["type"] == kind
                {
                    return v;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind} frame"))
    }

    async fn steer(&mut self, text: &str) {
        self.send(
            json!({"type": "chat.steer", "sessionId": CHAT, "content": text, "mode": "steer"}),
        )
        .await;
    }

    /// A turn of the row `root-model`, running in the background.
    fn turn(&self, message: &str) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let (app, body) = (
            self.app.clone(),
            json!({"message": message, "sessionId": CHAT, "model": "root-model"}),
        );
        tokio::spawn(async move { request(&app, "POST", "/api/chat", body).await })
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// `root-model` beside the lanes' `chat-model`; `cli` names the row that runs
/// the stand-in `claude`.
async fn rows(pool: &PgPool, bin: &std::path::Path, cli: &str) -> std::path::PathBuf {
    let claude = bin.join("claude");
    std::fs::write(&claude, CLAUDE).unwrap();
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

/// The child would take 40 s. A message to its waiting parent ends the wait at
/// once, the parent's next request holds it, and the child keeps running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_ends_a_native_roots_wait_for_its_child() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 40_000, "content": "late"}),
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

    let sent = Instant::now();
    live.steer("STEER-MARK new plan").await;
    let (status, body) = turn.await.unwrap();
    assert!(sent.elapsed() < Duration::from_secs(10), "{body}");
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = body["response"].as_str().unwrap();
    assert!(answer.starts_with("ROOT-READ-IT"), "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    let last = chats.last().unwrap();
    let waited = &tool_results(last)["col"];
    assert!(waited.contains("guidance"), "{waited}");
    assert!(!waited.contains("late"), "{waited}");
    assert_eq!(child_status(&pool).await, "running");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The same for a root in a vendor CLI: the wait's answer already carries the
/// message, and the CLI gets it as a person's urgent input too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_ends_a_cli_roots_wait_for_its_child() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 40_000, "content": "late"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let claude = rows(&pool, bin.path(), "root-model").await;
    let mut live = Live::start(&pool).await;
    let turn = live.turn("delegate it");
    let waits = claude.with_extension("waits");
    until("the wait", async || waits.exists()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let sent = Instant::now();
    live.steer("STEER-MARK new plan").await;
    let (status, body) = turn.await.unwrap();
    assert!(sent.elapsed() < Duration::from_secs(10), "{body}");
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = body["response"].as_str().unwrap();
    let (waited, read) = answer.split_once(" READ ").expect(answer);
    assert!(waited.contains("STEER-MARK new plan"), "{waited}");
    assert!(!waited.contains("late"), "{waited}");
    // The answer ends with Octipus's own source line.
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
