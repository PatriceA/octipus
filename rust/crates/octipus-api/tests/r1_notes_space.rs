//! R1 K1 (D14): `/api/notes` acting in a shared space is served by Rust as
//! Node's `SpaceNoteRepo` / `NoteService` serve it (src/api/routes/notes.ts,
//! src/core/knowledge/notes.ts), over real HTTP against a throwaway Postgres
//! migrated with the repository's SQL migrations, with the live document hub
//! of the Rust gateway. Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed at the end of the test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const GUEST: &str = "33333333-3333-4333-8333-333333333333";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const SPACE: &str = "5bace000-0000-4000-8000-000000000001";

async fn serve(pool: &PgPool) -> String {
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()))
        .with_dark_groups(
            ["gateway", "notes", "spaces", "rooms", "tasks"]
                .iter()
                .map(|g| (*g).to_owned())
                .collect(),
        );
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    url
}

async fn session(pool: &PgPool, token: &str, user: &str, name: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": name, "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES
           ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false), ('{GUEST}', 'gus', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ALICE}', 'editor'), ('{SPACE}', '{BOB}', 'viewer');
         INSERT INTO workspace_members (workspace_id, user_id, role, scope)
           VALUES ('{SPACE}', '{GUEST}', 'guest', '{{\"folders\":[\"public\"],\"rooms\":[]}}');"
    )))
    .execute(pool)
    .await
    .unwrap();
    session(pool, "alice", ALICE, "alice").await;
    session(pool, "bob", BOB, "bob").await;
    session(pool, "gus", GUEST, "gus").await;
}

struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    async fn raw(
        &self,
        who: &str,
        space: bool,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth(who);
        if space {
            req = req.header("x-octipus-workspace", SPACE);
        }
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(b.to_vec());
        } else if method != "GET" {
            req = req.header("content-length", "0");
        }
        let res = req.send().await.unwrap();
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        let bytes = res.bytes().await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn space(
        &self,
        who: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let bytes = body.map(|b| b.to_string().into_bytes());
        self.raw(who, true, method, path, bytes.as_deref()).await
    }
}

fn sha(text: &str) -> String {
    octipus_collab::hub::sha256(text)
}

#[tokio::test]
async fn space_notes_are_served_natively_as_node_serves_them() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let c = Client {
        http: reqwest::Client::new(),
        base: serve(&pool).await,
    };

    // Create: the member writes into the space, with its first revision.
    let body = "# Plan\r\nSee [[roadmap]] #ops\n";
    let (st, made) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "title": "Team plan", "body": body })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{made}");
    let id = made["note"]["id"].as_str().unwrap().to_owned();
    let normalized = "# Plan\nSee [[roadmap]] #ops\n";
    assert_eq!(
        (
            &made["note"]["workspaceId"],
            &made["note"]["userId"],
            &made["note"]["slug"],
            &made["note"]["body"],
            &made["note"]["bodySha256"],
            &made["note"]["tags"],
        ),
        (
            &json!(SPACE),
            &json!(ALICE),
            &json!("team-plan"),
            &json!(normalized),
            &json!(sha(normalized)),
            &json!(["ops"])
        )
    );
    assert_eq!(
        (
            &made["created"],
            &made["indexed"],
            &made["indexQueued"],
            &made["merged"]
        ),
        (&json!(true), &json!(false), &json!(true), &json!(false))
    );
    let revisions = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM note_revisions WHERE note_id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(revisions().await, 1);

    // Every member reads the space's notes; the personal scope never does.
    let (st, list) = c.space("bob", "GET", "/api/notes", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (list["total"].clone(), list["notes"][0]["id"].clone()),
        (json!(1), json!(id))
    );
    let (st, mine) = c.raw("alice", false, "GET", "/api/notes", None).await;
    assert_eq!((st, mine["total"].clone()), (StatusCode::OK, json!(0)));
    let (_, index) = c.space("bob", "GET", "/api/notes/index", None).await;
    assert_eq!(index["notes"][0]["slug"], "team-plan");
    let (_, tags) = c.space("bob", "GET", "/api/notes/tags", None).await;
    assert_eq!(tags, json!({ "tags": [{ "tag": "ops", "count": 1 }] }));

    // A viewer may not write: the role's SpaceError, nothing written.
    let (st, refused) = c
        .space(
            "bob",
            "POST",
            "/api/notes",
            Some(json!({ "title": "Nope" })),
        )
        .await;
    assert_eq!(
        (st, &refused["code"]),
        (StatusCode::FORBIDDEN, &json!("forbidden_role")),
        "{refused}"
    );
    let (st, refused) = c
        .space(
            "bob",
            "PATCH",
            &format!("/api/notes/{id}/pin"),
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(
        (st, &refused["code"]),
        (StatusCode::FORBIDDEN, &json!("forbidden_role"))
    );

    // A body write to an existing space note names its base.
    let one = format!("/api/notes/{id}");
    let next = "# Plan\nSee [[roadmap]] #ops\nsecond line\n";
    let (st, no_base) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "id": id, "title": "Team plan", "body": next })),
        )
        .await;
    assert_eq!(
        (st, &no_base["code"], &no_base["currentSha256"]),
        (
            StatusCode::BAD_REQUEST,
            &json!("base_required"),
            &json!(sha(normalized))
        ),
        "{no_base}"
    );
    let (st, stale) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "id": id, "title": "Team plan", "body": next, "baseSha256": sha("something else") })),
        )
        .await;
    assert_eq!(
        (st, &stale["code"]),
        (StatusCode::CONFLICT, &json!("stale")),
        "{stale}"
    );
    let (st, saved) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "id": id, "title": "Team plan", "body": next, "baseSha256": sha(normalized) })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{saved}");
    assert_eq!(
        (&saved["created"], &saved["merged"], &saved["note"]["body"]),
        (&json!(false), &json!(false), &json!(next))
    );
    assert_eq!(revisions().await, 2);
    // A metadata-only save keeps the text (no base needed).
    let (st, renamed) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "id": id, "title": "Team plan v2" })),
        )
        .await;
    assert_eq!(
        (st, &renamed["note"]["title"], &renamed["note"]["body"]),
        (StatusCode::OK, &json!("Team plan v2"), &json!(next))
    );

    // The single read: links in the space's scope, to-dos it reaches.
    let (st, got) = c.space("bob", "GET", &one, None).await;
    assert_eq!(st, StatusCode::OK, "{got}");
    assert_eq!(
        (&got["body"], &got["linkedTasks"], &got["backlinks"]),
        (&json!(next), &json!([]), &json!([]))
    );
    assert_eq!(
        got["outgoing"][0]["endpoint"],
        json!({ "type": "note", "ref": "roadmap", "resolved": false })
    );

    // Pin, capture into the space's daily note, move, archive, restore.
    let (st, pinned) = c
        .space(
            "alice",
            "PATCH",
            &format!("{one}/pin"),
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(
        (st, pinned),
        (StatusCode::OK, json!({ "id": id, "pinned": true }))
    );
    let day = "2026-12-17";
    let (st, cap) = c
        .space(
            "alice",
            "POST",
            "/api/notes/capture",
            Some(json!({ "text": "first", "date": day })),
        )
        .await;
    assert_eq!(
        (st, &cap["slug"]),
        (StatusCode::OK, &json!(format!("daily/{day}"))),
        "{cap}"
    );
    let (st, _) = c
        .space(
            "alice",
            "POST",
            "/api/notes/capture",
            Some(json!({ "text": "second", "date": day })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, daily) = c
        .space("bob", "GET", &format!("/api/notes/daily?date={day}"), None)
        .await;
    let daily_body = daily["note"]["body"].as_str().unwrap();
    assert!(
        daily_body.starts_with(&format!("# {day}\n\n## Notes\n\n## Tasks\n- ")),
        "{daily_body}"
    );
    assert!(
        daily_body.contains(" first\n- ") && daily_body.ends_with(" second\n"),
        "{daily_body}"
    );
    assert_eq!(daily["note"]["workspaceId"], SPACE);

    let (st, moved) = c
        .space(
            "alice",
            "POST",
            &format!("{one}/move"),
            Some(json!({ "slug": "plans/team" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{moved}");
    assert_eq!(
        (
            &moved["note"]["slug"],
            &moved["note"]["frontmatter"]["movedFrom"]
        ),
        (&json!("plans/team"), &json!(["team-plan"]))
    );
    let (st, gone) = c.space("alice", "DELETE", &one, None).await;
    assert_eq!(
        (st, gone),
        (StatusCode::OK, json!({ "deleted": true, "hard": false }))
    );
    let (st, back) = c
        .space("alice", "POST", &format!("{one}/restore"), None)
        .await;
    assert_eq!((st, back), (StatusCode::OK, json!({ "restored": true })));

    // A guest reaches the notes of their folders only.
    let (st, public) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "title": "Hello", "slug": "public/hello", "body": "hi\n" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{public}");
    let (_, seen) = c.space("gus", "GET", "/api/notes", None).await;
    let slugs: Vec<&str> = seen["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, ["public/hello"], "{seen}");
    let (st, hidden) = c.space("gus", "GET", &one, None).await;
    assert_eq!(
        (st, hidden),
        (StatusCode::NOT_FOUND, json!({ "error": "Note not found" }))
    );

    // A body that is not JSON is Node's schema failure, answered here.
    let (st, bad) = c.raw("alice", true, "POST", "/api/notes", Some(b"{")).await;
    assert_eq!(
        (st, bad),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "Invalid request data" })
        )
    );
}

/// KI #54: a space note refreshed after an accepted edit (closed note, so
/// Rust's `refreshSpaceNote` runs, as the hub's last-leave refresh does)
/// makes the tick its to-do still owes the note (`healNoteLines`) and binds
/// the ghost link waiting for a note that now exists, in the space's link
/// scope.
#[tokio::test]
async fn a_typed_live_note_tick_completes_the_linked_task() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let c = Client {
        http: reqwest::Client::new(),
        base: serve(&pool).await,
    };
    let (status, made) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({
                "title": "Typed tick",
                "body": "- [ ] ship the build\n",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let id = made["note"]["id"].as_str().unwrap();
    let (status, todos) = c
        .space(
            "alice",
            "POST",
            &format!("/api/notes/{id}/todos"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{todos}");
    let task_status = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT t.status::text FROM tasks t JOIN task_note_links l ON l.task_id = t.id
             WHERE l.note_id = $1::uuid AND l.anchor IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(task_status().await, "open");

    let url = format!("ws://{}/gateway", c.base.strip_prefix("http://").unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let frame = |value: Value| Message::Text(value.to_string().into());
    socket
        .send(frame(json!({
            "type":"auth", "method":"session_token", "clientType":"webchat",
            "credentials":{"token":"alice"},
        })))
        .await
        .unwrap();

    let mut document = octipus_collab::Document::new("");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message.unwrap() else {
                continue;
            };
            let received: Value = serde_json::from_str(&text).unwrap();
            match received["type"].as_str() {
                Some("auth_ok") => socket
                    .send(frame(json!({"type":"doc.join", "noteId":id})))
                    .await
                    .unwrap(),
                Some("doc.sync") => {
                    let snapshot = B64.decode(received["state"].as_str().unwrap()).unwrap();
                    document.apply_update(&snapshot).unwrap();
                    let before = document.body();
                    assert!(before.contains("^todo-"), "{before}");
                    let body = before.replace("[ ]", "[x]");
                    assert_ne!(before, body);
                    let update = document.replace_text(&body).unwrap();
                    socket
                        .send(frame(json!({
                            "type":"doc.update", "noteId":id, "epoch":received["epoch"],
                            "update":B64.encode(update),
                        })))
                        .await
                        .unwrap();
                }
                Some("doc.saved") => {
                    // Reconciliation runs detached after the save.
                    for _ in 0..100 {
                        if task_status().await == "done" {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    panic!("the task never followed the ticked line");
                }
                Some("auth_error" | "doc.error" | "error") => panic!("{received}"),
                _ => {}
            }
        }
        panic!("live document socket closed before saving");
    })
    .await
    .unwrap();
    socket.close(None).await.unwrap();
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn space_note_refresh_heals_owed_ticks_and_binds_ghosts() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let c = Client {
        http: reqwest::Client::new(),
        base: serve(&pool).await,
    };
    let body = "# Release\n- [ ] ship the build\nSee [[later-note]]\n";
    let (st, made) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "title": "Release", "body": body })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{made}");
    let id = made["note"]["id"].as_str().unwrap().to_owned();
    // The target appears later, without a save that would bind the ghost.
    let (st, later) = c
        .space(
            "alice",
            "POST",
            "/api/notes",
            Some(json!({ "title": "Draft", "body": "later" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{later}");
    let later = later["note"]["id"].as_str().unwrap().to_owned();
    sqlx::query("UPDATE notes SET slug = 'later-note' WHERE id = $1::uuid")
        .bind(&later)
        .execute(&pool)
        .await
        .unwrap();
    let ghost = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT to_id::text FROM knowledge_links WHERE from_id = $1::uuid AND to_ref = 'later-note'",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(ghost().await, None);

    // A to-do from the line, whose tick could not reach the note: owed.
    let (st, todos) = c
        .space(
            "alice",
            "POST",
            &format!("/api/notes/{id}/todos"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{todos}");
    let owed = sqlx::query(
        "UPDATE task_note_links SET pending_checked = true WHERE note_id = $1::uuid AND anchor IS NOT NULL",
    )
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(owed, 1, "{todos}");

    // Bob proposes an edit; Alice accepts it while nobody has the note open.
    let (current, sha): (String, String) =
        sqlx::query_as("SELECT body, body_sha256 FROM notes WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let proposal: String = sqlx::query_scalar(
        "INSERT INTO note_edit_proposals (note_id, workspace_id, user_id, proposer_key, title, base_body, base_sha256, body)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'bob', 'Release', $4, $5, $6) RETURNING id::text",
    )
    .bind(&id)
    .bind(SPACE)
    .bind(BOB)
    .bind(&current)
    .bind(&sha)
    .bind(format!("{current}Owner: bob\n"))
    .fetch_one(&pool)
    .await
    .unwrap();
    let (st, accepted) = c
        .space(
            "alice",
            "POST",
            &format!("/api/notes/proposals/{proposal}/accept"),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["status"], "accepted", "{accepted}");

    let (stored, pending): (String, Option<bool>) = sqlx::query_as(
        "SELECT n.body, l.pending_checked FROM notes n JOIN task_note_links l ON l.note_id = n.id
         WHERE n.id = $1::uuid AND l.anchor IS NOT NULL",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, None, "{stored}");
    assert!(stored.contains("- [x] ship the build"), "{stored}");
    assert!(stored.contains("Owner: bob"), "{stored}");
    assert_eq!(ghost().await.as_deref(), Some(later.as_str()));
}
