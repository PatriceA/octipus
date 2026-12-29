//! The model and embedding calls beside a protected chat's own answer: each
//! follows the chat's level, whoever starts it.
use super::project_folder::Folders;
use super::steering::{Live, rows_with};
use super::workspace_models::{add, asked, brief};
use super::workspace_project::whole;
use super::*;

const LOCAL: &str = r#"UPDATE model_config SET metadata = metadata || '{"dataPolicy": {"hosting": "local"}}' WHERE name = 'local-model'"#;
const REMOTE_EMBEDDER: &str = r#"UPDATE model_config SET metadata = metadata || '{"dataPolicy": {"hosting": "cloud"}}' WHERE name = 'embedder'"#;

/// The remote `chat-model` for every topic and background job, and
/// `local-model` for protected content, in a chat at `level`.
async fn install(pool: &PgPool, fake: &Fake, level: u8) -> Folders {
    let folders = Folders::new(pool, fake).await;
    add(pool, &["local-model"]).await;
    exec(pool, LOCAL).await;
    exec(
        pool,
        &format!(
            "UPDATE model_config SET topics = array_append(topics, 'background') WHERE name = 'chat-model';
             UPDATE sessions SET protection_level = {level} WHERE id = '{CHAT}'"
        ),
    )
    .await;
    setting(
        pool,
        "modules.enabled",
        &json!(["protection"]).to_string(),
        "json",
    )
    .await;
    folders
}

/// The models that were sent `marker`, each once: a chat model's id, or
/// `embedder`.
fn readers(fake: &Fake, marker: &str) -> Vec<String> {
    let mut out: Vec<String> = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c["messages"].to_string().contains(marker))
        .map(|c| c["model"].as_str().unwrap().to_owned())
        .collect();
    let embeds = fake.embeds.lock().unwrap();
    if embeds.iter().any(|e| e.to_string().contains(marker)) {
        out.push("embedder".into());
    }
    out.sort();
    out.dedup();
    out
}

/// `/intake` writes its brief on the local model, and without one says why
/// and keeps the answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_brief_of_a_protected_chat_is_written_by_a_local_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = install(&pool, &fake, 3).await;
    let app = router(whole(&pool));
    brief(&app, "BRIEF-ONE").await;
    assert_eq!(asked(&fake, "BRIEF-ONE").await, "local-model");
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'local-model'",
    )
    .await;
    brief(&app, "BRIEF-TWO").await;
    let kept: String = sqlx::query_scalar(
        "SELECT string_agg(content, ' ') || (SELECT context::text FROM sessions WHERE id::text = $1) FROM messages",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(kept.contains("protection level 3"), "{kept}");
    assert_eq!(readers(&fake, "BRIEF-ONE"), ["local-model"]);
    assert_eq!(readers(&fake, "BRIEF-TWO"), Vec::<String>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// With more facts than fit, the message picks them through the embedder, and
/// `list_tools` ranks by its query: neither reaches a remote one, and the turn
/// and the tool answer all the same. At level 1 both do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recall_and_tool_search_of_a_protected_chat_do_not_reach_a_remote_embedder() {
    let (pg, _url, pool) = common::start_pg().await;
    let ask_tools = |when: &str, query: &str| json!({"when": when, "content": "", "tool_calls": [call("lt", "list_tools", &json!({"query": query}))]});
    let fake = Fake::start(vec![
        ask_tools("RECALL-OPEN", "notes for QUERY-OPEN"),
        ask_tools("RECALL-SHUT", "notes for QUERY-SHUT"),
    ])
    .await;
    let _folders = install(&pool, &fake, 1).await;
    exec(&pool, REMOTE_EMBEDDER).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO memories (user_id, workspace_id, fact_type, content, embedding, embedding_version)
             SELECT '{ALICE}', '{WS_A}', 'preference', 'FACT number ' || i, '[0.1,0.2,0.3]', 'nomic-embed-text' FROM generate_series(1, 30) i"
        ),
    )
    .await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    let app = router(whole(&pool));
    let (status, body) = chat(&app, "RECALL-OPEN please").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"),
    )
    .await;
    let (status, body) = chat(&app, "RECALL-SHUT please").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (facts, tools) = {
        let chats = fake.chats.lock().unwrap();
        let last = chats
            .iter()
            .rfind(|c| c["messages"].to_string().contains("QUERY-SHUT"))
            .unwrap();
        (
            last["messages"].to_string().contains("FACT number"),
            tool_results(last)["lt"].clone(),
        )
    };
    let embedded = |marker: &str| readers(&fake, marker).contains(&"embedder".to_owned());
    assert_eq!(
        ["RECALL-OPEN", "QUERY-OPEN", "RECALL-SHUT", "QUERY-SHUT"].map(embedded),
        [true, true, false, false]
    );
    assert!(facts, "facts are still handed over");
    assert!(tools.contains("notes"), "{tools}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What an agent writes from a protected chat into a note is summarized and
/// linked by the local model; a remote embedder gets neither the note, nor a
/// search, nor the text links are suggested for. The note is saved in any
/// case, and one a person typed is indexed as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notes_written_in_a_protected_chat_stay_off_remote_models() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = install(&pool, &fake, 3).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    let run = executor(&state, turn()).await.unwrap();
    let long = |marker: &str| {
        format!(
            "{marker} house rules. {}",
            "Nobody runs inside. ".repeat(20)
        )
    };
    let write = |title: &str, body: String| {
        run("notes__write_note", json!({"title": title, "body": body})).unwrap()
    };
    write("House rules of the clinic", long("NOTE-LOCAL"))
        .await
        .unwrap();
    write("Week", "Read [[LINK rules of the clinic]].".into())
        .await
        .unwrap();
    assert_eq!(asked(&fake, "NOTE-LOCAL").await, "local-model");
    assert_eq!(asked(&fake, "LINK TEXT").await, "local-model");
    assert_eq!(readers(&fake, "NOTE-LOCAL"), ["embedder", "local-model"]);

    exec(&pool, REMOTE_EMBEDDER).await;
    let saved = write("Rules again", long("NOTE-SHUT")).await.unwrap();
    let id = serde_json::from_str::<Value>(&saved).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    run(
        "notes__capture_note",
        json!({"text": "CAPTURE-SHUT call back"}),
    )
    .unwrap()
    .await
    .unwrap();
    let _ = run("notes__search_notes", json!({"query": "SEARCH-SHUT"}))
        .unwrap()
        .await;
    let _ = run("notes__suggest_links", json!({"note_id": id}))
        .unwrap()
        .await;
    let typed = json!({"title": "Typed", "body": long("NOTE-TYPED")});
    let (status, body) = request(&app, "POST", "/api/notes", typed).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for _ in 0..80 {
        if readers(&fake, "NOTE-TYPED").len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(readers(&fake, "NOTE-TYPED"), ["chat-model", "embedder"]);
    let seen = |marker: &str| {
        let mut r = readers(&fake, marker);
        r.retain(|m| m != "local-model");
        r
    };
    assert_eq!(
        ["NOTE-SHUT", "CAPTURE-SHUT", "SEARCH-SHUT"].map(seen),
        [const { Vec::<String>::new() }; 3]
    );
    // The note remembers where it was written, whoever edits it next.
    let edit = json!({"id": id, "title": "Rules again", "body": long("NOTE-SHUT edited")});
    let (status, body) = request(&app, "POST", "/api/notes", edit).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(seen("NOTE-SHUT edited"), Vec::<String>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Distilling a skill from a protected chat, and merging it into the proposal
/// it repeats, is the local model's work; a remote embedder gets no
/// description of it. Without a local model the tool says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skill_is_distilled_and_merged_by_a_local_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let skill = |marker: &str| {
        let text = json!({"name": "answer-callers", "description": format!("{marker} answer callers"),
            "content": format!("{marker} 1. Pick up. 2. Greet.")});
        json!({"when": "DISTILL-MARK", "content": text.to_string()})
    };
    let merged =
        json!({"verdict": "merged", "description": "MERGED callers", "content": "1. Pick up."});
    let fake = Fake::start(vec![
        skill("SKILL-ONE"),
        skill("SKILL-TWO"),
        json!({"when": "INCOMING", "content": merged.to_string()}),
    ])
    .await;
    let _folders = install(&pool, &fake, 3).await;
    exec(&pool, REMOTE_EMBEDDER).await;
    exec(
        &pool,
        &format!("INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', 'DISTILL-MARK how we answer callers')"),
    )
    .await;
    let state = whole(&pool);
    // The router binds the install the proposals are embedded with.
    let _app = router(Arc::clone(&state));
    let run = executor(&state, turn()).await.unwrap();
    let distill = || {
        run(
            "skill-distill__distill_skill",
            json!({"source": "conversation"}),
        )
        .unwrap()
    };
    let first = distill().await.unwrap();
    assert!(first.contains("answer-callers"), "{first}");
    distill().await.unwrap();
    assert_eq!(
        ["DISTILL-MARK", "SKILL-ONE", "SKILL-TWO", "MERGED"].map(|m| readers(&fake, m)),
        [
            vec!["local-model".to_owned()],
            vec!["local-model".to_owned()],
            vec!["local-model".to_owned()],
            vec![]
        ]
    );
    let asked = fake.chats.lock().unwrap().len();
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'local-model'",
    )
    .await;
    let refused = format!("{:?}", distill().await);
    assert!(refused.contains("protection level 3"), "{refused}");
    assert_eq!(fake.chats.lock().unwrap().len(), asked);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `remember_this` answers with the refusal when no model may judge the fact,
/// and the fact can be told again once one may.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remember_this_says_why_a_fact_was_not_stored() {
    let (pg, _url, pool) = common::start_pg().await;
    let turn = |when: &str| {
        let args = json!({"fact": "The user prefers tea", "fact_type": "preference", "quote": "I prefer tea"});
        json!({"when": when, "content": "", "tool_calls": [call("rt", "remember_this", &args)]})
    };
    let fake = Fake::start(vec![turn("TEA-ONE"), turn("TEA-TWO"), turn("TEA-THREE")]).await;
    let _folders = install(&pool, &fake, 3).await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    // A fact close to it, so that the background model has to judge.
    exec(
        &pool,
        &format!(
            "INSERT INTO memories (user_id, workspace_id, fact_type, content, embedding, embedding_version)
             VALUES ('{ALICE}', '{WS_A}', 'preference', 'The user prefers hot drinks', '[0.1,0.2,0.3]', 'nomic-embed-text')"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let answer = async |marker: &str| -> Value {
        chat(&app, &format!("{marker} I prefer tea")).await;
        let chats = fake.chats.lock().unwrap();
        let last = chats
            .iter()
            .rfind(|c| {
                c["messages"].to_string().contains(marker) && tool_results(c).contains_key("rt")
            })
            .unwrap();
        serde_json::from_str(&tool_results(last)["rt"]).unwrap()
    };
    let judge = answer("TEA-ONE").await;
    assert_eq!(judge["stored"], false, "{judge}");
    let why = judge["reason"].as_str().unwrap_or_default();
    assert!(why.contains("protection level 3"), "{judge}");
    exec(&pool, REMOTE_EMBEDDER).await;
    let embedder = answer("TEA-TWO").await;
    let why = embedder["reason"].as_str().unwrap_or_default();
    assert!(why.contains("protection level 3"), "{embedder}");
    exec(
        &pool,
        r#"UPDATE model_config SET metadata = metadata || '{"dataPolicy": {"hosting": "local"}}'"#,
    )
    .await;
    let third = answer("TEA-THREE").await;
    let why = third["reason"].as_str().unwrap_or_default();
    assert!(!why.contains("already handled"), "{third}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that calls three tools of Octipus, waits a moment for live
/// input, and answers with all it was given.
const READING_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, select, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
def call(name, args):
    r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
        json.dumps({"name": name, "arguments": args}).encode(),
        {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
        return json.dumps(json.load(a))
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
given = []
for name in ["tasks__list_tasks", "documents__list_documents", "tasks__list_tasks", "get_cli_run_context"]:
    if "__" in name:
        given.append(call("codemode", {"code": "return JSON.stringify(await tools." + name + "({}));"}))
    else:
        given.append(call(name, {}))
open(sys.argv[0] + ".read", "w").close()
while select.select([sys.stdin], [], [], 5)[0]:
    line = sys.stdin.readline()
    if not line: break
    given.append(line)
with open(sys.argv[0] + ".given", "w") as f: f.write(json.dumps(given))
out(type="result", subtype="success", result="CLI-DONE", session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// A CLI agent that was running when the conversation rose is given nothing
/// more of it: not the result that raised it, no later one, and no message a
/// person sends into the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_cli_agent_gets_nothing_once_the_chat_is_protected() {
    let (pg, _url, pool) = common::start_pg().await;
    let bin = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    let _folders = install(&pool, &fake, 1).await;
    let claude = rows_with(&pool, bin.path(), "root-model", READING_CLAUDE).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO tasks (user_id, workspace_id, title) VALUES ('{ALICE}', '{WS_A}', 'TASK-OPEN');
             INSERT INTO documents (user_id, workspace_id, filename, original_name, mime_type, size, storage_path, status, protection_level)
               VALUES ('{ALICE}', '{WS_A}', 'd.pdf', 'DOC-SHUT.pdf', 'application/pdf', 1, '/x', 'completed', 3)"
        ),
    )
    .await;
    let mut live = Live::start(&pool).await;
    let turn = live.turn("read them");
    let read = claude.with_extension("read");
    for _ in 0..600 {
        if read.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    live.send(
        json!({"type": "chat.steer", "sessionId": CHAT, "content": "STEER-SHUT", "mode": "steer"}),
    )
    .await;
    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(claude.with_extension("given")).unwrap();
    let given: Vec<String> = serde_json::from_str(&text).unwrap();
    assert_eq!(given.len(), 4, "{given:?}");
    assert!(given[0].contains("TASK-OPEN"), "{}", given[0]);
    assert!(!text.contains("DOC-SHUT"), "{text}");
    assert!(!text.contains("STEER-SHUT"), "{text}");
    for later in &given[1..] {
        assert!(later.contains("protection level 3"), "{later}");
        assert!(!later.contains("TASK-OPEN"), "{later}");
    }
    // The person is told why their message was not passed on.
    let answer = body["response"].as_str().unwrap();
    assert!(answer.contains("protection level 3"), "{answer}");
    assert_eq!(readers(&fake, "STEER-SHUT"), Vec::<String>::new());
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that starts a child, waits for it and answers with what the wait
/// gave it.
const WAITING_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
def call(name, args):
    r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
        json.dumps({"name": name, "arguments": args}).encode(),
        {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
        return json.dumps(json.load(a))
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
call("spawn_child", {"role": "coding", "taskBrief": "MARK-CHILD wait"})
open(sys.argv[0] + ".waits", "w").close()
seen = call("collect_children", {})
with open(sys.argv[0] + ".given", "w") as f: f.write(seen)
out(type="result", subtype="success", result="CLI-DONE", session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// The chat rises while a CLI agent waits for its child: the CLI is not given
/// the result, the user is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_childs_result_withheld_from_the_cli_reaches_the_user() {
    let (pg, _url, pool) = common::start_pg().await;
    let bin = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 6000, "content": "CHILD-FOUND the lighthouse opens tuesday"}),
    ])
    .await;
    let _folders = install(&pool, &fake, 1).await;
    let claude = rows_with(&pool, bin.path(), "root-model", WAITING_CLAUDE).await;
    let live = Live::start(&pool).await;
    let turn = live.turn("delegate it");
    let waits = claude.with_extension("waits");
    for _ in 0..600 {
        if waits.exists() && !readers(&fake, "MARK-CHILD").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"),
    )
    .await;
    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let given = std::fs::read_to_string(claude.with_extension("given")).unwrap();
    assert!(given.contains("protection level 3"), "{given}");
    assert!(!given.contains("CHILD-FOUND"), "{given}");
    let answer = body["response"].as_str().unwrap();
    assert!(answer.starts_with("CLI-DONE"), "{answer}");
    assert!(answer.contains("CHILD-FOUND"), "{answer}");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that proposes a change of a space's connection.
const PROPOSING_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
args = {"connection": "Plants", "reason": "It was watered", "calls": [{"tool": "update", "arguments": {"id": 1, "text": "wet"}}]}
r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
    json.dumps({"name": "project_connections__propose", "arguments": args}).encode(),
    {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
    given = json.dumps(json.load(a))
with open(sys.argv[0] + ".given", "w") as f: f.write(given)
out(type="result", subtype="success", result="CLI-DONE", session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// The MCP server of the space: `entry` reads, `update` changes. Gone with
/// this value.
struct Plants {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Plants {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Plants {
    async fn start() -> Self {
        let answer = |axum::Json(msg): axum::Json<Value>| async move {
            let schema = json!({"type": "object", "properties": {"id": {"type": "integer"}, "text": {"type": "string"}}});
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({"capabilities": {"tools": {}}}),
                Some("tools/list") => json!({"tools": [
                    {"name": "entry", "description": "Reads", "inputSchema": schema},
                    {"name": "update", "description": "Changes", "inputSchema": schema}]}),
                Some("tools/call") => {
                    json!({"content": [{"type": "text", "text": "ENTRY-SHUT"}]})
                }
                _ => json!({}),
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}))
        };
        let app = Router::new().route("/mcp", axum::routing::post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, task }
    }
}

/// Proposing reads the entry, which raises the chat above what the CLI agent
/// may read. It is told that the call ran, so that it does not propose twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposal_that_raises_the_chat_is_withheld_from_the_cli_and_filed() {
    const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
    let (pg, _url, pool) = common::start_pg().await;
    let bin = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    let plants = Plants::start().await;
    let _folders = install(&pool, &fake, 1).await;
    let claude = rows_with(&pool, bin.path(), "root-model", PROPOSING_CLAUDE).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
             UPDATE sessions SET workspace_id = '{SPACE}' WHERE id = '{CHAT}';
             UPDATE users SET is_admin = true WHERE id = '{ALICE}';
             UPDATE kv_store SET value = replace(value, '\"isAdmin\":false', '\"isAdmin\":true')"
        ),
    )
    .await;
    let mut live = Live::serve(&whole(&pool)).await;
    live.subscribe().await;
    let base = format!("/api/spaces/{SPACE}/connections");
    let body = json!({"name": "Plants", "protectionLevel": 3, "endpoint": {"transport": "http", "url": plants.url}});
    let (status, made) = request(&live.app, "POST", &base, body).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let tools = format!("{base}/{}/tools", made["id"].as_str().unwrap());
    let (_, listed) = request(&live.app, "GET", &tools, Value::Null).await;
    let hash = |name: &str| {
        let all = listed["tools"].as_array().unwrap();
        all.iter().find(|t| t["name"] == name).unwrap()["hash"].clone()
    };
    for release in [
        json!({"name": "entry", "mode": "read", "hash": hash("entry")}),
        json!({"name": "update", "mode": "propose", "hash": hash("update"),
            "check": {"tool": "entry", "arguments": {"id": "id"}}}),
    ] {
        let (status, body) = request(&live.app, "PUT", &tools, release).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // A chat of a space is reached over the socket only.
    let mut done = Value::Null;
    for text in ["/model root-model", "note it"] {
        live.send(json!({"type": "chat.send", "sessionId": CHAT, "content": text}))
            .await;
        done = live.event("chat.response", &mut Vec::new()).await;
    }
    assert_eq!(done["payload"]["response"]["outcome"], "success", "{done}");
    let given = std::fs::read_to_string(claude.with_extension("given")).unwrap();
    assert!(given.contains("ran, but its result is withheld"), "{given}");
    assert!(given.contains("protection level 3"), "{given}");
    assert!(!given.contains("ENTRY-SHUT"), "{given}");
    assert!(!given.contains("change #1"), "{given}");
    let filed: Vec<(String, i16)> =
        sqlx::query_as("SELECT state, protection_level FROM space_changes")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(filed, [("waiting".to_owned(), 3)]);
    drop(live);
    drop(plants);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A document that waits for an embedding model that may read it is indexed
/// after somebody gives it a lower level; the others keep waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lowered_document_is_indexed_by_the_catch_up() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = install(&pool, &fake, 1).await;
    exec(&pool, REMOTE_EMBEDDER).await;
    let id = |n: u8| format!("eeeeeeee-0000-4000-8000-00000000000{n}");
    for n in [1, 2] {
        exec(
            &pool,
            &format!(
                "INSERT INTO documents (id, user_id, workspace_id, filename, original_name, mime_type, size, storage_path, status, ocr_text, protection_level)
                   VALUES ('{0}', '{ALICE}', '{WS_A}', 'd.txt', 'd.txt', 'text/plain', 1, '/x', 'completed', 'WAITING-{n} words', 3);
                 INSERT INTO index_backlog (kind, source_id, owner_user_id, workspace_id, purpose, metadata, last_error)
                   VALUES ('document', '{0}', '{ALICE}', '{WS_A}', 'document', '{{\"refused\": true}}', 'r')",
                id(n)
            ),
        )
        .await;
    }
    let app = router(state(&pool));
    let run = async || {
        let done = octipus_api::boot_workers::run_index_backlog(&pool, 25)
            .await
            .unwrap();
        (done.indexed, done.refused)
    };
    assert_eq!(run().await, (0, 0));
    let uri = format!("/api/protection/document/{}", id(1));
    let (status, body) = request(&app, "PUT", &uri, json!({"level": 1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(run().await, (1, 0));
    assert_eq!(readers(&fake, "WAITING-1"), ["embedder"]);
    assert_eq!(readers(&fake, "WAITING-2"), Vec::<String>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}
