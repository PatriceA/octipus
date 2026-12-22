//! Notes tool parity: the same calls run through Node's handlers
//! (tests/notes-tool-peer.ts, src/tools/notes/index.ts) and through
//! [`octipus_api::notes_tool::Notes`], each against its own copy of one
//! migrated and seeded database. Answers and the resulting `notes`,
//! `knowledge_links` and `index_backlog` rows must be equal, with fresh
//! times, capture clock times (`- HH:MM`) and new ids masked (ids numbered
//! by first appearance across answers and rows together, so an edge that
//! points at the wrong new note differs).
//! `fixtures/notes_tool.json` is Node's result, recorded with
//! `RECORD_NOTES_TOOL_FIXTURE=1`, so the check outlives src/.
//!
//! The calls Rust refuses on purpose (unported dependencies, known issue
//! #10) are checked by `rust_refuses_what_it_does_not_serve` and
//! `rust_fixes_node_defects`; the ones it once refused and now serves, live
//! against Node, by `ported_calls_match_node`.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_api::AppState;
use octipus_api::notes_tool::Notes;
use octipus_api::pipeline::Native;
use octipus_core::config::Env;
use octipus_tools::{ToolContext, ToolError, ToolGroup, call};
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const WS1: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd1";
const WS2: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd2";
const N1: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc1";
const N2: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc2";
const N3: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc3";
const N5: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc5";
const N8: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc8";
const ABSENT: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc9";

/// Seeded prefixes: kept by [`mask`].
const SEEDED: [&str; 5] = ["11111111", "22222222", "cccccccc", "dddddddd", "eeeeeeee"];

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd1', '11111111-1111-4111-8111-111111111111', 'personal', 'P1', 'p1', '/w/p1'),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd2', '11111111-1111-4111-8111-111111111111', 'personal', 'P2', 'p2', '/w/p2');
INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, frontmatter, tags, note_kind, note_date,
                   pinned, archived_at, created_at, updated_at)
SELECT id::uuid, user_id::uuid, ws::uuid, slug, title, body, encode(sha256(convert_to(body, 'UTF8')), 'hex'), fm::jsonb,
       tags::text[], kind, day::date, pinned, archived::timestamptz, at::timestamptz, at::timestamptz
FROM (VALUES
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc1', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'alpha-plan', 'Alpha plan', E'# Alpha\n\nSee [[Beta notes]] #project\n', '{}', '{project}', 'note', NULL, false, NULL,
   '2020-01-01 10:00:00.123456+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc2', '11111111-1111-4111-8111-111111111111', NULL,
   'beta-notes', 'Beta notes', 'Beta body', '{"status": "active"}', '{}', 'moc', '2020-01-02', true, NULL,
   '2020-01-02 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc3', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd2',
   'gamma', 'Gamma', 'Gamma #x', '{}', '{x}', 'note', NULL, false, NULL, '2020-01-03 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc4', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'moved-here', 'Moved here', 'Moved', '{"movedFrom": ["old-slug"], "status": "draft"}', '{}', 'note', NULL, false, NULL,
   '2020-01-04 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc5', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'marked', 'Marked', E'- [ ] do it ^todo-abcdef12\n', '{}', '{}', 'note', NULL, false, NULL, '2020-01-05 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc6', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'daily/2020-01-05', '2020-01-05', E'# 2020-01-05\n', '{}', '{}', 'daily', '2020-01-05', false,
   '2020-01-06 10:00:00+00', '2020-01-05 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc7', '11111111-1111-4111-8111-111111111111', NULL,
   'a-lesson', 'A lesson', 'Lesson', '{}', '{}', 'lesson', NULL, false, NULL, '2020-01-07 10:00:00+00'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc8', '22222222-2222-4222-8222-222222222222', NULL,
   'secret', 'Secret', 'Not yours', '{}', '{}', 'note', NULL, false, NULL, '2020-01-08 10:00:00+00')
) AS s(id, user_id, ws, slug, title, body, fm, tags, kind, day, pinned, archived, at);
INSERT INTO knowledge_links (id, user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, label, origin,
                             created_at, updated_at) VALUES
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee1', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc2', 'beta-notes', 'references',
   NULL, 'wikilink', '2020-01-01', '2020-01-01'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee2', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'tag', NULL, 'project', 'tagged', NULL, 'wikilink', '2020-01-01', '2020-01-01'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee3', '11111111-1111-4111-8111-111111111111', NULL,
   'profile', 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee9', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc2', 'beta-notes', 'mentions',
   'mentor', 'agent', '2020-01-01', '2020-01-01'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee4', '22222222-2222-4222-8222-222222222222', NULL,
   'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc8', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc2', 'beta-notes', 'references',
   NULL, 'wikilink', '2020-01-01', '2020-01-01'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee5', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc4', NULL, NULL, 'delta-plan', 'references', NULL, 'wikilink', '2020-01-01', '2020-01-01');
INSERT INTO tasks (id, user_id, workspace_id, title, status, due_at, created_at, updated_at) VALUES
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeea1', '11111111-1111-4111-8111-111111111111', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'Do it', 'open', '2020-02-01 09:00:00.5+00', '2020-01-05', '2020-01-05'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeea2', '11111111-1111-4111-8111-111111111111', NULL,
   'Attached', 'done', NULL, '2020-01-05', '2020-01-05');
INSERT INTO task_note_links (task_id, note_id, anchor, created_by, created_at) VALUES
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeea2', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc5', NULL, '11111111-1111-4111-8111-111111111111', '2020-01-05 10:00:00+00'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeea1', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc5', 'abcdef12', '11111111-1111-4111-8111-111111111111', '2020-01-05 11:00:00+00');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notes_tool.json")
}

fn ctx(user: &str, ws: Option<&str>, root: bool) -> Value {
    json!({ "userId": user, "workspaceId": ws, "role": "general", "root": root })
}

fn op(c: Value, tool: &str, args: Value) -> Value {
    json!({ "ctx": c, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let a = || ctx(U1, Some(WS1), false);
    vec![
        op(a(), "list_notes", json!({})),
        op(a(), "list_notes", json!({ "kind": "moc" })),
        op(a(), "list_notes", json!({ "tag": "project", "limit": 1 })),
        op(ctx(U2, None, false), "list_notes", json!({})),
        op(a(), "read_note", json!({})),
        op(a(), "read_note", json!({ "id": N2 })),
        // By id: every personal workspace; by slug: the agent's.
        op(a(), "read_note", json!({ "id": N3 })),
        op(a(), "read_note", json!({ "slug": "gamma" })),
        op(
            ctx(U1, Some(WS2), false),
            "read_note",
            json!({ "slug": "gamma" }),
        ),
        op(a(), "read_note", json!({ "slug": "Old Slug" })),
        op(a(), "read_note", json!({ "id": N8 })),
        op(a(), "read_note", json!({ "id": ABSENT })),
        op(a(), "read_note", json!({ "id": N5 })),
        op(
            ctx(U1, None, false),
            "read_note",
            json!({ "slug": "beta-notes" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "Delta Plan", "body": "Links [[Alpha plan]] and [[nowhere]] #new\n" }),
        ),
        op(
            ctx(U1, Some(WS1), true),
            "write_note",
            json!({ "title": "Root note", "body": "x" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "id": N1, "title": "Alpha v2", "body": "See [[Delta Plan]] #project #more\n" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "id": N1, "title": "Alpha v2", "body": "See [[Delta Plan]] #project #more\n" }),
        ),
        op(a(), "write_note", json!({ "id": ABSENT, "title": "x" })),
        op(
            a(),
            "write_note",
            json!({ "title": "Beta notes", "body": "Replaced [[gamma]]" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "Gamma", "id": "", "slug": "" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "Tagged", "tags": ["a", "b"], "note_kind": "literature" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "Explicit", "slug": "Projects/Plan X", "body": "" }),
        ),
        op(a(), "write_note", json!({ "body": "no title" })),
        op(a(), "read_note", json!({ "slug": "delta-plan" })),
        op(
            a(),
            "capture_note",
            json!({ "text": "hello [[Alpha v2]] #cap", "date": "2020-01-03" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "second", "date": "2020-01-03" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "x", "date": "2020-01-05" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "x", "date": "2026-02-31" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "iso", "date": "2020-01-04T10:00:00Z" }),
        ),
        op(a(), "archive_note", json!({ "id": N3 })),
        op(a(), "archive_note", json!({ "id": N3 })),
        op(a(), "archive_note", json!({ "id": N8 })),
        op(a(), "query_notes", json!({ "sort": "bogus" })),
        op(a(), "query_notes", json!({ "order": "up" })),
        op(
            a(),
            "query_notes",
            json!({ "frontmatter": { "status": "active" } }),
        ),
        op(
            a(),
            "query_notes",
            json!({ "frontmatter": {}, "sort": "title", "order": "asc", "limit": 3 }),
        ),
        op(
            a(),
            "query_notes",
            json!({ "kind": "daily", "sort": "date" }),
        ),
        op(ctx(U2, None, false), "query_notes", json!({})),
        op(a(), "list_notes", json!({ "limit": 100 })),
        op(ctx("", None, false), "list_notes", json!({})),
        op(ctx("", None, false), "read_note", json!({})),
        op(a(), "nope", json!({})),
    ]
}

/// Calls Rust refuses on purpose although Node serves them: `(op, the
/// answer's start)`. Nothing may be written.
fn refused() -> Vec<(Value, &'static str)> {
    let space = json!({ "userId": U1, "workspaceId": WS1, "role": "general", "root": false, "space": true });
    vec![(
        op(space, "read_note", json!({ "id": N1 })),
        "notes: read_note in a shared space",
    )]
}

/// Profiles the meeting calls bind attendees to (one by an `email` fact,
/// one by exact name), on both sides.
const MEETING_SEED: &str = r#"
INSERT INTO profiles (id, user_id, name, facts, updated_at) VALUES
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeb1', '11111111-1111-4111-8111-111111111111', 'Countess',
   '[{"key": "Email", "value": " ADA@x.dev "}]', '2020-01-01'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeb2', '11111111-1111-4111-8111-111111111111', ' Carol ', '[]', '2020-01-02'),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeb3', '22222222-2222-4222-8222-222222222222', 'Bob', '[]', '2020-01-03');
"#;

/// Calls Rust once refused and now serves as Node does: to-do marker
/// writes, meeting notes, the canvas and the vault sync refusal.
fn ported() -> Vec<Value> {
    let a = || ctx(U1, Some(WS1), false);
    let space = json!({ "userId": U1, "workspaceId": WS1, "role": "general", "root": false, "space": true });
    vec![
        // The old body has a to-do marker: the to-dos are reconciled.
        op(
            a(),
            "write_note",
            json!({ "id": N5, "title": "m", "body": "no marker" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "New", "body": "- [ ] x ^todo-abcdef99" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "x ^todo-abcdef99", "date": "2020-01-03" }),
        ),
        op(
            a(),
            "write_meeting_note",
            json!({
                "title": "Weekly sync",
                "at": "2020-03-04T10:00:00+02:00",
                "body": "  Agreed X  ",
                "attendees": ["Ada Lovelace <ada@x.dev>", "bob@x.dev", "Carol", "  ", null, "\"Dee\" <dee@x.dev>", "Eve Smith", "Bob"],
                "source": "Transcript File",
            }),
        ),
        // The same title and day: the same note, updated.
        op(
            a(),
            "write_meeting_note",
            json!({ "title": "Weekly sync", "at": "2020-03-04T23:00:00Z", "attendees": ["Carol"] }),
        ),
        op(
            ctx(U1, None, true),
            "write_meeting_note",
            json!({ "title": "!!!", "at": "2020-03-05", "attendees": "Ada", "source": "" }),
        ),
        op(
            a(),
            "write_meeting_note",
            json!({ "title": "Bad", "at": "not a date" }),
        ),
        op(
            ctx("", None, false),
            "write_meeting_note",
            json!({ "title": "x" }),
        ),
        op(a(), "write_meeting_note", json!({})),
        op(
            a(),
            "export_canvas",
            json!({ "entry_type": "note", "entry_id": N1 }),
        ),
        op(
            a(),
            "export_canvas",
            json!({ "entry_type": "note", "entry_id": N2, "hops": 2 }),
        ),
        op(
            a(),
            "export_canvas",
            json!({ "entry_type": "profile", "entry_id": "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeee9", "hops": 1.5 }),
        ),
        op(
            space,
            "export_canvas",
            json!({ "entry_type": "note", "entry_id": N1 }),
        ),
        op(a(), "sync_vault", json!({ "direction": "export" })),
        op(
            a(),
            "sync_vault",
            json!({ "direction": "import", "force": true }),
        ),
    ]
}

/// Known issue #10: Node throws Drizzle's `Failed query: …` for these.
fn fixed() -> Vec<(Value, Value)> {
    let a = || ctx(U1, Some(WS1), false);
    vec![
        (
            op(a(), "read_note", json!({ "id": "not-a-uuid" })),
            json!({ "result": { "error": "Note not found." } }),
        ),
        (
            op(a(), "archive_note", json!({ "id": "not-a-uuid" })),
            json!({ "result": { "archived": false } }),
        ),
        (
            op(
                a(),
                "write_note",
                json!({ "id": "not-a-uuid", "title": "x" }),
            ),
            json!({ "error": "Note not-a-uuid not found for this user" }),
        ),
        (
            op(ctx("system", None, false), "list_notes", json!({})),
            json!({ "error": "Note query failed." }),
        ),
    ]
}

/// Fresh times and capture clock times masked, seeded (2020) kept. Each new
/// id becomes `<new N>`, N counting distinct ids in order of first
/// appearance within `v`: mask answers and rows as ONE document.
fn mask(v: &Value) -> Value {
    let time = Regex::new(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let clock = Regex::new(r"- \d\d:\d\d ").unwrap();
    let id = Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let text = v.to_string();
    let text = time.replace_all(&text, |c: &regex::Captures| {
        if c[0].starts_with("2020-") {
            c[0].to_owned()
        } else {
            "<time>".to_owned()
        }
    });
    let text = clock.replace_all(&text, "- HH:MM ");
    let mut seen: Vec<String> = Vec::new();
    let text = id.replace_all(&text, |c: &regex::Captures| {
        let id = &c[0];
        if SEEDED.iter().any(|p| id.starts_with(p)) {
            return id.to_owned();
        }
        let n = seen.iter().position(|s| s == id).unwrap_or_else(|| {
            seen.push(id.to_owned());
            seen.len() - 1
        });
        format!("<new {}>", n + 1)
    });
    serde_json::from_str(&text).unwrap()
}

fn snapshot(answers: Vec<Value>, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "rows": rows }))
}

fn node(url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/notes-tool-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "notes peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    // The front's state: `export_canvas` reads the graph route through it.
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        db.clone(),
        Env::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    ));
    let group: Arc<dyn ToolGroup> = Arc::new(Notes::new(db.clone()).with_state(Arc::new(state)));
    let mut answers = Vec::new();
    for op in ops {
        let c = &op["ctx"];
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: c["userId"].as_str().unwrap().into(),
            role: c["role"].as_str().unwrap().into(),
            root: c["root"].as_bool().unwrap(),
            workspace_id: c["workspaceId"].as_str().map(Into::into),
            in_space: c["space"].as_bool().unwrap_or_default(),
            ..ToolContext::default()
        };
        let (g, name, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &name, &args, &ctx))
            .await
            .unwrap();
        answers.push(match answer {
            Ok(result) => json!({ "result": result }),
            Err(e @ ToolError::NotExecuted(_)) => json!({ "notExecuted": e.message() }),
            Err(e) => json!({ "error": e.message() }),
        });
    }
    answers
}

async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "notes": q(r#"SELECT concat_ws(' | ', id::text, user_id::text, coalesce(workspace_id::text, '-'), slug, title, body,
                tags::text, note_kind, coalesce(note_date::text, '-'), frontmatter::text, coalesce(created_by_agent_id, '-'),
                pinned, archived_at IS NOT NULL, body_sha256 = encode(sha256(convert_to(body, 'UTF8')), 'hex'),
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), updated_at > '2020-12-31')
            FROM notes ORDER BY user_id, slug, coalesce(workspace_id::text, '')"#).await,
        "links": q(r"SELECT concat_ws(' | ', k.user_id::text, coalesce(k.workspace_id::text, '-'), k.from_type, k.from_id::text,
                coalesce(k.to_type, '-'), coalesce(k.to_id::text, '-'), k.to_ref, k.link_type, coalesce(k.label, '-'), k.origin,
                coalesce(k.created_by_agent_id, '-'), coalesce(k.confidence::text, '-'), k.updated_at > '2020-12-31')
            FROM knowledge_links k LEFT JOIN notes n ON k.from_type = 'note' AND n.id = k.from_id
            ORDER BY coalesce(n.slug, k.from_id::text), k.link_type, k.to_ref").await,
        "backlog": q(r"SELECT concat_ws(' | ', b.kind, b.source_id, b.owner_user_id::text, coalesce(b.workspace_id::text, '-'),
                coalesce(b.purpose, '-'), b.metadata::text, b.attempts)
            FROM index_backlog b LEFT JOIN notes n ON b.source_id = n.id::text
            ORDER BY n.slug").await,
        "embeddings": q("SELECT count(*)::text FROM embeddings").await,
    })
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool) -> (String, String) {
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        sqlx::raw_sql(SEED).execute(&db).await.unwrap();
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/notes_tool.json (record with RECORD_NOTES_TOOL_FIXTURE=1)"),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(node(&node_url, &ops), rows(&node_db).await);

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_got = snapshot(rust(&rust_db, &ops).await, rows(&rust_db).await);

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    for table in ["notes", "links", "backlog", "embeddings"] {
        assert_eq!(
            rust_got["rows"][table], got["rows"][table],
            "the {table} rows differ"
        );
    }

    // Node still has known issue #10 (a malformed id leaks the query).
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let node_defects = node(&node_url, &defects);
    assert!(
        node_defects[0]["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("Failed query")),
        "{}",
        node_defects[0]
    );

    if std::env::var_os("RECORD_NOTES_TOOL_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(rust(&db, &ops()).await, rows(&db).await);
    assert_eq!(got, recorded());
}

/// What Rust does not serve yet is refused before anything is written, and
/// the refusal names what it waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_refuses_what_it_does_not_serve() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let (ops, starts): (Vec<Value>, Vec<&str>) = refused().into_iter().unzip();
    for (answer, start) in rust(&db, &ops).await.iter().zip(starts) {
        assert!(
            answer["notExecuted"]
                .as_str()
                .is_some_and(|m| m.starts_with(start)),
            "{answer} should start with {start}"
        );
    }
    assert_eq!(rows(&db).await, before, "a refused call wrote");
    // Served natively since KI #69: with no calendar connected it says so.
    let import = op(
        ctx(U1, Some(WS1), false),
        "import_calendar_meetings",
        json!({}),
    );
    assert_eq!(
        rust(&db, &[import]).await[0]["result"],
        json!({ "imported": [], "skipped": [], "message": "No calendar is connected for this user. Connect Google or Microsoft in Settings > Integrations first." })
    );
    // `requires: ['embedding']`: without a model the semantic tools answer
    // the capability refusal before their arguments are read.
    let semantic = [
        op(
            ctx(U1, Some(WS1), false),
            "search_notes",
            json!({ "query": "alpha" }),
        ),
        op(ctx(U1, Some(WS1), false), "suggest_links", json!({})),
    ];
    for answer in rust(&db, &semantic).await {
        assert_eq!(
            answer["result"]["error"].as_str(),
            Some(octipus_tools::knowledge::EMBEDDING_OFF),
            "{answer}"
        );
    }
    // The CLI bridge's async dispatch once panicked on this gate ("Cannot
    // start a runtime from within a runtime"): it must not block.
    let group: Arc<dyn ToolGroup> = Arc::new(Notes::new(db.clone()));
    let answer = octipus_tools::middleware::dispatch(
        &db,
        &octipus_tools::permissions::Rules::defaults(),
        &group,
        "search_notes",
        &json!({ "query": "alpha" }).as_object().cloned().unwrap(),
        &octipus_tools::middleware::Caller {
            user_id: U1.into(),
            ..Default::default()
        },
        &ToolContext {
            user_id: U1.into(),
            ..ToolContext::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        answer["error"].as_str(),
        Some(octipus_tools::knowledge::EMBEDDING_OFF),
        "{answer}"
    );
    // With a model the writes are served (C5 transfer 29c7ff8e); the index
    // fails here (no install state to embed with) and says so.
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, topic_roles)
         VALUES ('emb', 'openai', 'qa', '{\"embedding\":\"primary\"}')",
    )
    .execute(&db)
    .await
    .unwrap();
    let writes = [
        op(
            ctx(U1, Some(WS1), false),
            "write_note",
            json!({ "title": "E", "body": "e" }),
        ),
        op(
            ctx(U1, Some(WS1), false),
            "capture_note",
            json!({ "text": "e", "date": "2020-01-03" }),
        ),
    ];
    for answer in rust(&db, &writes).await {
        assert!(answer["result"].is_object(), "{answer}");
    }
    // The semantic tools run; a query that cannot be embedded ranks keyword-only.
    let found = rust(
        &db,
        &[op(
            ctx(U1, Some(WS1), false),
            "search_notes",
            json!({ "query": "e" }),
        )],
    )
    .await;
    assert!(found[0]["result"]["results"].is_array(), "{}", found[0]);
}

/// What Rust once refused (to-do marker writes, meeting notes, the
/// canvas, the vault sync) answers and writes as Node does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ported_calls_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ported();
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    for db in [&node_db, &rust_db] {
        sqlx::raw_sql(MEETING_SEED).execute(db).await.unwrap();
    }
    let got = snapshot(node(&node_url, &ops), rows(&node_db).await);
    let rust_got = snapshot(rust(&rust_db, &ops).await, rows(&rust_db).await);
    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    for table in ["notes", "links", "backlog", "embeddings"] {
        assert_eq!(
            rust_got["rows"][table], got["rows"][table],
            "the {table} rows differ"
        );
    }
    // The calls did what they say: a bound attendee, a ghost, an update,
    // a canvas, and the refusals.
    let answers = &got["answers"];
    let meeting = answers[3]["result"].to_string();
    assert!(
        meeting.contains("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeb1")
            && meeting.contains("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeb2")
            && meeting.contains("\"profileId\":null"),
        "{meeting}"
    );
    assert_eq!(
        answers[4]["result"]["created"],
        json!(false),
        "{}",
        answers[4]
    );
    assert!(answers[9]["result"]["nodes"].is_array(), "{}", answers[9]);
    assert_eq!(answers[6], json!({ "error": "Invalid time value" }));
    assert_eq!(
        answers[12],
        json!({ "error": "export_canvas is not available in a shared space: the graph walk is per user." })
    );
    assert_eq!(
        answers[13],
        json!({ "error": "Vault sync is disabled. Enable vaultSync in config and set a path first." })
    );
}

/// Known issue #10: no SQL in an answer, and nothing written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let (ops, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    assert_eq!(rust(&db, &ops).await, expected);
    assert_eq!(rows(&db).await, before, "a refused call wrote");
}

/// A missing workspace widens id/list/query reads, but never slug lookup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_less_reads_keep_id_and_slug_scopes_distinct() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    // Even a member's space notes are absent from personal-scope reads.
    let shared = "INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES
          ('dddddddd-dddd-4ddd-8ddd-ddddddddddd3', 'shared', 'Team', 'team', '/w/team');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
          ('dddddddd-dddd-4ddd-8ddd-ddddddddddd3', '11111111-1111-4111-8111-111111111111', 'editor');
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
          ('cccccccc-cccc-4ccc-8ccc-ccccccccccca', '11111111-1111-4111-8111-111111111111',
           'dddddddd-dddd-4ddd-8ddd-ddddddddddd3', 'shared-secret', 'Shared', '', 'x');";
    for db in [&node_db, &rust_db] {
        sqlx::raw_sql(shared).execute(db).await.unwrap();
    }
    let c = || ctx(U1, None, false);
    let calls = [
        op(c(), "list_notes", json!({})),
        op(
            c(),
            "query_notes",
            json!({ "sort": "title", "order": "asc" }),
        ),
        op(c(), "read_note", json!({ "id": N3 })),
        op(c(), "read_note", json!({ "slug": "gamma" })),
        op(c(), "read_note", json!({ "slug": "beta-notes" })),
        op(c(), "read_note", json!({ "id": N8 })),
        op(
            c(),
            "read_note",
            json!({ "id": "cccccccc-cccc-4ccc-8ccc-ccccccccccca" }),
        ),
        op(c(), "list_notes", json!({ "limit": 1 })),
        op(c(), "query_notes", json!({ "limit": -1 })),
        op(c(), "query_notes", json!({ "tag": "absent" })),
    ];
    let before = rows(&rust_db).await;
    let started = std::time::Instant::now();
    let answers = rust(&rust_db, &calls).await;
    eprintln!(
        "notes tool read benchmark: {} calls in {:?}",
        calls.len(),
        started.elapsed()
    );
    assert_eq!(answers, node(&node_url, &calls));
    for answer in &answers[..2] {
        let mut slugs: Vec<_> = answer["result"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["slug"].as_str().unwrap())
            .collect();
        slugs.sort_unstable();
        assert_eq!(
            slugs,
            [
                "a-lesson",
                "alpha-plan",
                "beta-notes",
                "gamma",
                "marked",
                "moved-here"
            ]
        );
    }
    assert_eq!(answers[2]["result"]["id"], N3);
    assert_eq!(
        answers[3],
        json!({ "result": { "error": "Note not found." } })
    );
    assert_eq!(answers[4]["result"]["id"], N2);
    for i in [5, 6] {
        assert_eq!(
            answers[i],
            json!({ "result": { "error": "Note not found." } })
        );
    }
    for i in [7, 8] {
        assert_eq!(answers[i]["result"]["notes"].as_array().unwrap().len(), 1);
    }
    assert_eq!(answers[9]["result"]["notes"], json!([]));
    assert_eq!(rows(&rust_db).await, before, "a read changed stored data");
}

/// `assertNoCredentialTemplates` runs on the assembled save input: a
/// capture into a daily note whose stored text holds a template is refused
/// like Node, and neither side writes anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_templates_in_the_assembled_save_are_refused_like_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let daily = r"INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, note_kind, note_date,
                            created_at, updated_at)
         VALUES ('cccccccc-cccc-4ccc-8ccc-cccccccccccb', '11111111-1111-4111-8111-111111111111',
          'dddddddd-dddd-4ddd-8ddd-ddddddddddd1', 'daily/2020-01-04', '2020-01-04',
          E'# 2020-01-04\n\nkey {{ Secret :api}}\n', 'x', 'daily', '2020-01-04',
          '2020-01-04 10:00:00+00', '2020-01-04 10:00:00+00');";
    for db in [&node_db, &rust_db] {
        sqlx::raw_sql(daily).execute(db).await.unwrap();
    }
    let a = || ctx(U1, Some(WS1), false);
    let calls = [
        // The line is clean; the stored body is not.
        op(
            a(),
            "capture_note",
            json!({ "text": "plain", "date": "2020-01-04" }),
        ),
        op(
            a(),
            "capture_note",
            json!({ "text": "use ${ vault.k}", "date": "2020-01-04" }),
        ),
        op(
            a(),
            "write_note",
            json!({ "title": "T", "body": "b", "tags": ["{{secret:x}}"] }),
        ),
    ];
    let before = rows(&rust_db).await;
    let node_answers = node(&node_url, &calls);
    let rust_answers = rust(&rust_db, &calls).await;
    for (i, (n, r)) in node_answers.iter().zip(&rust_answers).enumerate() {
        let message = n["error"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("Vault interpolation is disabled"),
            "op {i}: Node {n}"
        );
        assert_eq!(r["notExecuted"].as_str(), Some(message), "op {i}: Rust {r}");
    }
    assert_eq!(rust_answers.len(), calls.len());
    assert_eq!(rows(&node_db).await, before, "Node wrote");
    assert_eq!(rows(&rust_db).await, before, "Rust wrote");
}

/// Capture validates the stored title as well as incoming arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_checks_stored_title_before_saving() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let calls = [op(
        ctx(U1, Some(WS1), false),
        "capture_note",
        json!({ "text": "clean capture", "date": "2040-01-05" }),
    )];
    for title in ["{{secret:title}}", "${vault.title}", "{{ Secret :title}}"] {
        for db in [&node_db, &rust_db] {
            sqlx::query(
                "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256,
                                    tags, frontmatter, note_kind, note_date, created_at, updated_at)
                 VALUES ('cccccccc-cccc-4ccc-8ccc-cccccccccccb', $1::uuid, $2::uuid,
                         'daily/2040-01-05', $3, 'clean body', 'x', $4, $5::jsonb, 'daily', '2040-01-05',
                         '2040-01-05 10:00:00+00', '2040-01-05 10:00:00+00')
                 ON CONFLICT (id) DO UPDATE SET title = $3, tags = $4, frontmatter = $5::jsonb",
            )
            .bind(U1)
            .bind(WS1)
            .bind(title)
            .bind(Vec::<String>::new())
            .bind("{}")
            .execute(db)
            .await
            .unwrap();
        }
        let before = rows(&rust_db).await;
        assert_eq!(rows(&node_db).await, before);
        let n = node(&node_url, &calls);
        let r = rust(&rust_db, &calls).await;
        assert_eq!(n.len(), 1);
        assert_eq!(r.len(), 1);
        assert_eq!(
            n[0]["error"],
            json!(octipus_tools::middleware::CREDENTIAL_REFUSAL),
            "title={title}"
        );
        assert_eq!(r[0]["notExecuted"], n[0]["error"]);
        assert_eq!(rows(&node_db).await, before, "Node wrote");
        assert_eq!(rows(&rust_db).await, before, "Rust wrote");
    }
    // Clean metadata remains usable after a refusal. Both peers append once.
    for db in [&node_db, &rust_db] {
        sqlx::query("UPDATE notes SET title = 'Daily', tags = '{}', frontmatter = '{}' WHERE slug = 'daily/2040-01-05'")
            .execute(db)
            .await
            .unwrap();
    }
    let node_answers = node(&node_url, &calls);
    let started = std::time::Instant::now();
    let rust_answers = rust(&rust_db, &calls).await;
    eprintln!(
        "clean daily capture: {:?} (informational, no timing threshold)",
        started.elapsed()
    );
    assert_eq!(rust_answers[0]["result"]["captured"], true);
    assert_eq!(rust_answers, node_answers);
    assert_eq!(
        snapshot(rust_answers, rows(&rust_db).await),
        snapshot(node_answers, rows(&node_db).await)
    );
}

/// Each served personal handler must refuse a shared space before any write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_personal_handler_refuses_space_without_mutation() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let c = || json!({ "userId": U1, "workspaceId": WS1, "role": "general", "root": false, "space": true });
    let calls = [
        op(
            c(),
            "write_note",
            json!({ "id": N1, "title": "Changed", "body": "changed" }),
        ),
        op(c(), "read_note", json!({ "id": N1 })),
        op(c(), "list_notes", json!({})),
        op(
            c(),
            "capture_note",
            json!({ "text": "changed", "date": "2020-01-03" }),
        ),
        op(c(), "archive_note", json!({ "id": N1 })),
        op(c(), "query_notes", json!({})),
    ];
    for (call, answer) in calls.iter().zip(rust(&db, &calls).await) {
        let message = answer["notExecuted"].as_str().unwrap();
        assert!(message.contains(call["tool"].as_str().unwrap()), "{answer}");
        assert!(
            message.contains("Yjs DocHub and edit proposals"),
            "{answer}"
        );
    }
    assert_eq!(
        rows(&db).await,
        before,
        "a space refusal changed stored data"
    );
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "read_note requires id or slug",
        "Note not found.",
        "not found for this user",
        "Missing required parameter",
        "is archived: restore it",
        "Invalid date for daily note: 2026-02-31",
        "Unknown sort",
        "Unknown order",
        "Agent context has no userId",
        "^todo-abcdef12",
        "mentor",
        "agent-1",
        "- HH:MM hello",
        "daily/2020-01-04",
        "\"archived\":true",
        "\"archived\":false",
        "2020-01-01T10:00:00.123Z",
        "<time>",
        "<new 1>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
