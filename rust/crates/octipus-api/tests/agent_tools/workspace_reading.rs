//! What an agent, a request and a chat command of one personal workspace
//! reach: that workspace's entries and those that apply to everything. An
//! entry of another workspace answers as a missing one.
use super::steering::{Live, rows_with};
use super::workspace_project::whole;
use super::*;

const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const CHAT_B: &str = "cccccccc-0000-4000-8000-00000000000b";
const CHAT_NONE: &str = "cccccccc-0000-4000-8000-000000000010";
const MISSING: &str = "dddddddd-0000-4000-8000-0000000000ee";

/// Row ids by table letter and owner: `a`, `b`, `9` (everything), `5` (the
/// space), `7` (Bob).
fn id(table: &str, whose: &str) -> String {
    format!("dddddddd-0000-4000-8000-{table:0>4}{whose:0>8}")
}

/// Per place one note, hook, chat, pipeline and memory, each named after it.
/// Links: everything -> A -> everything (through A's note), and one of B.
async fn places(pool: &PgPool) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{WS_B}', '{ALICE}', 'b', 'B', 'b', 'personal'),
               ('{SPACE}', NULL, 's', 'S', 's', 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
               ('{CHAT_B}', '{ALICE}', '{WS_B}', 'webchat', 'cb', 'chat'),
               ('{CHAT_NONE}', '{ALICE}', NULL, 'webchat', 'cn', 'chat');"
        ),
    )
    .await;
    for (key, user, ws) in [
        ("a", ALICE, Some(WS_A)),
        ("b", ALICE, Some(WS_B)),
        ("9", ALICE, None),
        ("5", ALICE, Some(SPACE)),
        ("7", BOB, None),
    ] {
        let ws = ws.map_or("NULL".to_owned(), |w| format!("'{w}'"));
        let (note, hook, chat, run, memory) = (
            id("1", key),
            id("2", key),
            id("3", key),
            id("4", key),
            id("6", key),
        );
        exec(
            pool,
            &format!(
                "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
                   ('{note}', '{user}', {ws}, 'note-{key}', 'Lantern {key}', 'x', 'x');
                 INSERT INTO hooks (id, user_id, workspace_id, name, trigger, trigger_config, action, action_config) VALUES
                   ('{hook}', '{user}', {ws}, 'Lantern {key}', 'schedule', '{{\"cron\": \"0 9 * * *\"}}', 'spawn_agent', '{{\"prompt\": \"x\"}}');
                 INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title) VALUES
                   ('{chat}', '{user}', {ws}, 'webchat', '{key}', 'chat', 'Lantern {key}');
                 INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES
                   ('{run}', 'root-{key}', '{chat}', '{user}', {ws}, 'Lantern {key}', 'custom', 'completed');
                 INSERT INTO memories (id, user_id, workspace_id, fact_type, content, embedding, embedding_version) VALUES
                   ('{memory}', '{user}', {ws}, 'fact', 'Lantern {key}', '[1,0]', 'x');"
            ),
        )
        .await;
    }
    exec(
        pool,
        &format!(
            "INSERT INTO notes (id, user_id, slug, title, body, body_sha256) VALUES
               ('{far}', '{ALICE}', 'far', 'Lantern far', 'x', 'x');
             INSERT INTO knowledge_links (user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin) VALUES
               ('{ALICE}', NULL, 'note', '{all}', 'note', '{a}', 'note-a', 'references', 'agent'),
               ('{ALICE}', '{WS_A}', 'note', '{a}', 'note', '{far}', 'far', 'references', 'agent'),
               ('{ALICE}', '{WS_A}', 'note', '{a}', 'note', '{all}', 'note-9', 'references', 'agent'),
               ('{ALICE}', '{WS_B}', 'note', '{b}', 'note', '{all}', 'note-9', 'references', 'agent');",
            far = id("1", "fa"),
            all = id("1", "9"),
            a = id("1", "a"),
            b = id("1", "b"),
        ),
    )
    .await;
}

type Tool = octipus_agent::service::ToolExecutor;

async fn agent_in(state: &Arc<AppState>, ws: Option<&str>) -> Tool {
    executor(
        state,
        Turn {
            workspace_id: ws.map(str::to_owned),
            ..turn()
        },
    )
    .await
    .unwrap()
}

/// The tool's answer, or its error as text.
async fn ask(tool: &Tool, name: &str, args: Value) -> String {
    match tool(name, args).expect("installed").await {
        Ok(text) => text,
        Err(e) => format!("{e:?}"),
    }
}

/// Which of the places `text` names.
fn named(text: &str) -> Vec<&'static str> {
    ["a", "b", "9", "5", "7"]
        .into_iter()
        .filter(|key| text.contains(&format!("Lantern {key}\"")))
        .collect()
}

async fn scalar(pool: &PgPool, sql: &str) -> Option<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

/// Every row an agent's write could have touched.
async fn stored(pool: &PgPool) -> Option<String> {
    scalar(
        pool,
        "SELECT concat((SELECT json_agg(n ORDER BY id) FROM notes n), (SELECT json_agg(h ORDER BY id) FROM hooks h),
                       (SELECT json_agg(k ORDER BY id) FROM knowledge_links k))",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one seed, every tool
async fn an_agent_reads_and_changes_only_what_its_workspace_reaches() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'scheduling', 'write', 'ALLOW'), ('{ALICE}', 'scheduling', 'delete', 'ALLOW'),
               ('{ALICE}', 'notes', 'write', 'ALLOW'), ('{ALICE}', 'notes', 'delete', 'ALLOW'),
               ('{ALICE}', 'knowledge', 'write', 'ALLOW');"
        ),
    )
    .await;
    let state = whole(&pool);
    let _app = router(Arc::clone(&state));
    let b = agent_in(&state, Some(WS_B)).await;
    let anywhere = agent_in(&state, None).await;
    let before = stored(&pool).await;

    for (name, args) in [
        ("list_notes", json!({})),
        ("query_notes", json!({})),
        ("list_hooks", json!({})),
    ] {
        let found = ask(&b, name, args.clone()).await;
        assert_eq!(named(&found), ["b", "9"], "{name}: {found}");
        let found = ask(&anywhere, name, args).await;
        assert_eq!(named(&found), ["a", "b", "9"], "{name}: {found}");
    }

    // A's entries answer exactly as ones that do not exist.
    let (a, absent) = (id("1", "a"), MISSING);
    for (name, foreign, missing) in [
        ("read_note", json!({"id": a}), json!({"id": absent})),
        (
            "read_note",
            json!({"slug": "note-a"}),
            json!({"slug": "note-x"}),
        ),
        ("archive_note", json!({"id": a}), json!({"id": absent})),
        (
            "toggle_hook",
            json!({"id": id("2", "a"), "enabled": false}),
            json!({"id": absent, "enabled": false}),
        ),
        (
            "update_hook",
            json!({"id": id("2", "a"), "name": "taken"}),
            json!({"id": absent, "name": "taken"}),
        ),
        (
            "delete_hook",
            json!({"id": id("2", "a")}),
            json!({"id": absent}),
        ),
        (
            "link_knowledge",
            json!({"from_type": "note", "from_id": id("1", "9"), "to_type": "note", "to_id": a}),
            json!({"from_type": "note", "from_id": id("1", "9"), "to_type": "note", "to_id": absent}),
        ),
        (
            "link_knowledge",
            json!({"from_type": "memory", "from_id": id("6", "a"), "to_type": "note", "to_id": id("1", "9")}),
            json!({"from_type": "memory", "from_id": absent, "to_type": "note", "to_id": id("1", "9")}),
        ),
    ] {
        let own = foreign.clone();
        let foreign = ask(&b, name, foreign).await;
        let missing = ask(&b, name, missing).await;
        let blank = |text: &str| {
            [a.as_str(), absent, &id("6", "a"), &id("2", "a")]
                .iter()
                .fold(text.to_owned(), |t, id| t.replace(id, "ID"))
        };
        assert_eq!(blank(&foreign), blank(&missing), "{name} {own}");
        assert!(
            foreign.to_lowercase().contains("found") || foreign.contains("\"archived\":false"),
            "{name}: {foreign}"
        );
    }
    assert_eq!(stored(&pool).await, before, "a refused call changed a row");

    // A link A already has stays A's: B cannot take it over by saving it again.
    let again = ask(
        &b,
        "link_knowledge",
        json!({"from_type": "note", "from_id": id("1", "9"), "to_type": "note", "to_id": id("1", "fa"), "link_type": "references"}),
    )
    .await;
    assert!(!again.contains("not found"), "{again}");
    assert_eq!(
        scalar(
            &pool,
            &format!("SELECT count(*)::text FROM knowledge_links WHERE workspace_id = '{WS_A}'")
        )
        .await
        .as_deref(),
        Some("2")
    );

    // From everything through A's note to everything: B sees neither step.
    let read = ask(&b, "read_note", json!({"id": id("1", "9")})).await;
    assert!(read.contains(&id("1", "b")), "{read}");
    assert!(!read.contains(&a), "{read}");
    let walk =
        json!({"entry_type": "note", "entry_id": id("1", "9"), "direction": "both", "hops": 3});
    let walked = ask(&b, "traverse_knowledge", walk.clone()).await;
    assert!(walked.contains(&id("1", "b")), "{walked}");
    assert!(!walked.contains(&a), "{walked}");
    let walked = ask(&anywhere, "traverse_knowledge", walk).await;
    assert!(walked.contains(&a), "{walked}");

    // What applies to everything, and B's own, can be changed from B.
    for key in ["9", "b"] {
        let done = ask(
            &b,
            "toggle_hook",
            json!({"id": id("2", key), "enabled": false}),
        )
        .await;
        assert!(!done.contains("not found"), "{done}");
        let done = ask(&b, "archive_note", json!({"id": id("1", key)})).await;
        assert!(done.contains("true"), "{done}");
    }
    let left = "SELECT string_agg(name, ',' ORDER BY name) FROM hooks WHERE is_enabled";
    assert_eq!(
        scalar(&pool, left).await.as_deref(),
        Some("Lantern 5,Lantern 7,Lantern a")
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_finds_the_entries_of_its_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let app = router(whole(&pool));
    let get = async |ws: &str, path: &str| {
        let (status, body) = request_in(&app, ws, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    };
    let of = |body: &Value, list: &str, field: &str| {
        let mut names: Vec<String> = body[list]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e[field].as_str().and_then(|t| t.strip_prefix("Lantern ")))
            .map(str::to_owned)
            .collect();
        names.sort();
        names.dedup();
        names
    };
    for (ws, seen) in [
        (WS_A, vec!["9", "a"]),
        (WS_B, vec!["9", "b"]),
        // The default workspace, which is A: without a header, and in a space,
        // since these routes are personal.
        ("", vec!["9", "a"]),
        (SPACE, vec!["9", "a"]),
    ] {
        let found = get(ws, "/api/search?q=lantern&limit=50").await;
        for kind in ["session", "hook"] {
            let mut names: Vec<&str> = found["results"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["type"] == kind)
                .filter_map(|r| r["title"].as_str()?.strip_prefix("Lantern "))
                .collect();
            names.sort_unstable();
            assert_eq!(names, seen, "{kind} in {ws:?}: {found}");
        }
        let runs = get(ws, "/api/pipelines").await;
        assert_eq!(of(&runs, "pipelines", "title"), seen, "{ws:?}: {runs}");
        let graph = get(ws, "/api/graph").await;
        let mut notes = seen.clone();
        notes.push("far");
        assert_eq!(of(&graph, "nodes", "label"), notes, "{ws:?}: {graph}");
        let foreign = if ws == WS_B { "a" } else { "b" };
        assert!(
            !graph["edges"].to_string().contains(&id("1", foreign)),
            "{ws:?}: {graph}"
        );
    }
    // An agent's page opens from any workspace of its owner, never a space's.
    for (key, there) in [
        ("a", true),
        ("b", true),
        ("9", true),
        ("5", false),
        ("7", false),
    ] {
        let run = get(WS_B, &format!("/api/pipelines?rootAgentId=root-{key}")).await;
        let want: &[&str] = if there { &[key] } else { &[] };
        assert_eq!(of(&run, "pipelines", "title"), want, "{run}");
    }

    // Everything -> A -> everything is cut in B, whole and by neighbourhood.
    let around = format!("entryType=note&entryId={}&hops=3", id("1", "9"));
    let near = get(WS_B, &format!("/api/graph?{around}")).await;
    assert_eq!(of(&near, "nodes", "label"), ["9", "b"], "{near}");
    let canvas = get(WS_B, &format!("/api/graph/canvas?{around}")).await;
    for hidden in [id("1", "a"), id("1", "fa"), "note-a".to_owned()] {
        assert!(!canvas.to_string().contains(&hidden), "{canvas}");
    }
    let near = get(WS_A, &format!("/api/graph?{around}")).await;
    assert_eq!(of(&near, "nodes", "label"), ["9", "a", "far"], "{near}");

    // A run starts on a chat of the request's workspace only. The retry count
    // is refused after the chat was found, so nothing runs here.
    exec(
        &pool,
        r#"INSERT INTO pipeline_templates (name, is_preset, steps) VALUES
             ('one-step', true, '[{"name": "Read", "topic": "research", "promptTemplate": "read"}]')"#,
    )
    .await;
    for (session, status, error) in [
        (id("3", "a"), 404, "Session not found"),
        (id("3", "5"), 404, "Session not found"),
        (MISSING.to_owned(), 404, "Session not found"),
        (
            id("3", "b"),
            400,
            "maxRetries must be an integer between 0 and 10",
        ),
    ] {
        let body = json!({"templateName": "one-step", "description": "x", "sessionId": session, "maxRetries": 0.5});
        let got = request_in(&app, WS_B, "POST", "/api/pipelines", body).await;
        assert_eq!(got.0.as_u16(), status, "{session}: {}", got.1);
        assert_eq!(got.1["error"], error, "{session}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A wikilink binds to a note of its own workspace or one that applies to
/// everything, whatever workspace the save came from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wikilink_stays_in_its_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let app = router(whole(&pool));
    let save = async |ws: &str, body: Value| {
        let (status, note) = request_in(&app, ws, "POST", "/api/notes", body).await;
        assert_eq!(status, StatusCode::OK, "{note}");
        note["note"]["id"]
            .as_str()
            .or(note["id"].as_str())
            .unwrap()
            .to_owned()
    };
    let bound = async |from: &str, r: &str| {
        scalar(
            &pool,
            &format!("SELECT to_id::text FROM knowledge_links WHERE from_id = '{from}' AND to_ref = '{r}'"),
        )
        .await
    };
    let link = json!({"title": "Pointer", "body": "[[harbour]] [[quay]]"});
    let (in_a, in_b) = (save(WS_A, link.clone()).await, save(WS_B, link).await);
    // The note that applies to everything, saved from B.
    save(
        WS_B,
        json!({"id": id("1", "9"), "title": "Lantern 9", "body": "[[harbour]] [[quay]]"}),
    )
    .await;
    let harbour = save(WS_B, json!({"title": "Harbour", "body": "x"})).await;
    assert_eq!(bound(&in_b, "harbour").await.as_ref(), Some(&harbour));
    assert_eq!(bound(&in_a, "harbour").await, None);
    assert_eq!(bound(&id("1", "9"), "harbour").await, None);
    // Saved again from B, it still links only to what applies to everything.
    save(
        WS_B,
        json!({"id": id("1", "9"), "title": "Lantern 9", "body": "[[harbour]] [[quay]] again"}),
    )
    .await;
    assert_eq!(bound(&id("1", "9"), "harbour").await, None);
    // A note for everything takes the open links of all of them.
    let quay = id("1", "fa");
    exec(
        &pool,
        &format!("UPDATE notes SET slug = 'quay' WHERE id = '{quay}'"),
    )
    .await;
    save(WS_B, json!({"id": quay, "title": "Quay", "body": "x"})).await;
    for from in [&in_a, &in_b, &id("1", "9")] {
        assert_eq!(bound(from, "quay").await.as_ref(), Some(&quay), "{from}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_commands_save_and_look_in_the_chats_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let mut live = Live::serve(&whole(&pool)).await;
    let say = async |app: &Router, ws: Option<&str>, message: &str, session: &str| {
        let body = json!({"message": message, "sessionId": session});
        let ws = ws.unwrap_or_default();
        let (status, body) = request_in(app, ws, "POST", "/api/chat", body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    for (chat, ws) in [(CHAT_B, Some(WS_B)), (CHAT, Some(WS_A)), (CHAT_NONE, None)] {
        let mark = &chat[24..];
        say(&live.app, ws, &format!("/capture kept-{mark}"), chat).await;
        say(&live.app, ws, &format!("/todo todo-{mark}"), chat).await;
        for sql in [
            format!(
                "SELECT coalesce(workspace_id::text, 'none') FROM notes WHERE body LIKE '%kept-{mark}%'"
            ),
            format!(
                "SELECT coalesce(workspace_id::text, 'none') FROM tasks WHERE title = 'todo-{mark}'"
            ),
        ] {
            assert_eq!(
                scalar(&pool, &sql).await.as_deref(),
                Some(ws.unwrap_or("none")),
                "{sql}"
            );
        }
    }
    // The connection is in the default workspace (A); the chat decides.
    for (chat, seen) in [(CHAT_B, vec!["b", "9"]), (CHAT, vec!["a", "9"])] {
        live.send(json!({"type": "command", "name": "sessions", "args": {}, "sessionId": chat}))
            .await;
        let answer = live.until("command.result").await;
        assert_eq!(named(&answer.to_string()), seen, "{answer}");
    }
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that asks for the notes through the bridge, in a script as the
/// prompt tells it, and answers with what it was given.
const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
def call(name, args):
    r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
        json.dumps({"name": name, "arguments": args}).encode(),
        {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
        return a.read().decode()
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
said = call("codemode", {"code": """
    const id = "dddddddd-0000-4000-8000-00010000000a";
    const said = [];
    said.push(await tools.notes__list_notes({}));
    said.push(await tools.notes__query_notes({}));
    said.push(await tools.notes__read_note({ id }));
    said.push(await tools.notes__archive_note({ id }));
    return JSON.stringify(said);
"""})
out(type="result", subtype="success", result=said, session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// The same calls from a vendor CLI through the tool bridge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vendor_cli_reaches_only_its_chats_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    rows_with(&pool, bin.path(), "root-model", CLAUDE).await;
    let live = Live::start(&pool).await;
    let (status, body) = request_in(
        &live.app,
        WS_B,
        "POST",
        "/api/chat",
        json!({"message": "Read my notes", "sessionId": CHAT_B, "model": "root-model"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let said = body["response"].as_str().unwrap().replace('\\', "");
    assert_eq!(named(&said), ["b", "9"], "{said}");
    assert!(said.contains("Note not found"), "{said}");
    assert!(said.contains("\"archived\":false"), "{said}");
    let kept = format!(
        "SELECT (archived_at IS NULL)::text FROM notes WHERE id = '{}'",
        id("1", "a")
    );
    assert_eq!(scalar(&pool, &kept).await.as_deref(), Some("true"));
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}
