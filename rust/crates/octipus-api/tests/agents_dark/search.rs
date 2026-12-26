//! `GET /api/sessions/search`: the caller's chats by what was said in them.
use super::*;

const TRIP: &str = "cccccccc-0000-4000-8000-0000000000a1";
const BOBS: &str = "cccccccc-0000-4000-8000-0000000000b1";
const ROOM: &str = "cccccccc-0000-4000-8000-0000000000c1";

async fn say(pool: &PgPool, session: &str, role: &str, content: &str, minute: u32) -> String {
    sqlx::query_scalar(
        "INSERT INTO messages (session_id, role, content, created_at)
         VALUES ($1::uuid, $2::message_role, $3, '2026-01-01T00:00:00Z'::timestamptz + $4 * interval '1 minute')
         RETURNING id::text",
    )
    .bind(session)
    .bind(role)
    .bind(content)
    .bind(f64::from(minute))
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn find(app: &Router, query: &str, user: &str) -> Value {
    let (status, body) = call(
        app,
        "GET",
        &format!("/api/sessions/search?q={query}"),
        Some(user),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The ids of the chats found, in order.
fn chats(body: &Value) -> Vec<&str> {
    let results = body["results"].as_array().unwrap().iter();
    results
        .map(|r| r["session"]["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one database for every query
async fn a_search_finds_the_callers_own_chats_by_their_messages() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, room_visibility, updated_at) VALUES
               ('{TRIP}', '{ALICE}', '{WS_A}', 'webchat', 'c3', 'chat', 'Lisbon in spring', NULL, '2025-01-01'),
               ('{BOBS}', '{BOB}', '{WS_B}', 'webchat', 'c4', 'chat', 'needle', NULL, now()),
               ('{ROOM}', '{ALICE}', '{SPACE}', 'webchat', 'c5', 'room', 'needle', 'space', now());"
        ),
    )
    .await;
    for n in 0..5 {
        say(
            &pool,
            CHAT,
            "user",
            &format!("Needle number {n} in the hay"),
            n,
        )
        .await;
    }
    let newest = say(&pool, CHAT, "assistant", "The NEEDLE is at 50%_done", 9).await;
    let older = say(
        &pool,
        TRIP,
        "assistant",
        "Eine Reiserücktrittsversicherung fehlt",
        1,
    )
    .await;
    say(&pool, TRIP, "user", "a needle, too", 2).await;
    // Not for a search: what the chat does not show, and others' chats.
    say(&pool, TRIP, "tool", "hidden-word", 3).await;
    say(&pool, TRIP, "system", "hidden-word", 3).await;
    let internal = say(&pool, TRIP, "user", "hidden-word", 3).await;
    exec(&pool, &format!("UPDATE messages SET metadata = '{{\"visibility\": \"internal\"}}' WHERE id = '{internal}'")).await;
    for session in [BOBS, ROOM, SPACE_CHAT] {
        say(&pool, session, "user", "needle secret-word", 4).await;
    }
    let app = app(&pool, &["sessions"]);

    let body = find(&app, "needle", "alice").await;
    // Newest match first; the space's chat is found in the space only.
    assert_eq!(chats(&body), [CHAT, TRIP], "{body}");
    assert_eq!(body["hasMore"], false);
    let first = &body["results"][0];
    assert_eq!(first["count"], 6);
    assert_eq!(first["messages"].as_array().unwrap().len(), 3);
    assert_eq!(first["messages"][0]["id"], newest.as_str());
    assert_eq!(first["messages"][0]["role"], "assistant");
    assert_eq!(
        first["messages"][0]["createdAt"],
        "2026-01-01T00:09:00.000Z"
    );
    assert_eq!(
        first["messages"][0]["snippet"],
        json!([{"text": "The ", "match": false}, {"text": "NEEDLE", "match": true}, {"text": " is at 50%_done", "match": false}])
    );

    // Every word in one message, a phrase, a part of a word, literal wildcards.
    assert_eq!(chats(&find(&app, "hay%20NUMBER", "alice").await), [CHAT]);
    assert!(chats(&find(&app, "hay%20done", "alice").await).is_empty());
    assert_eq!(
        chats(&find(&app, "%22number%203%22", "alice").await),
        [CHAT]
    );
    assert!(chats(&find(&app, "%223%20number%22", "alice").await).is_empty());
    let part = find(&app, "R%C3%9CCKTRITT", "alice").await;
    assert_eq!(part["results"][0]["messages"][0]["id"], older.as_str());
    assert_eq!(chats(&find(&app, "50%25_", "alice").await), [CHAT]);
    assert!(chats(&find(&app, "5%25done", "alice").await).is_empty());

    // A title alone finds its chat, without messages.
    let title = find(&app, "lisbon%20spring", "alice").await;
    assert_eq!(chats(&title), [TRIP]);
    assert_eq!(title["results"][0]["count"], 0);
    assert_eq!(title["results"][0]["messages"], json!([]));

    assert!(chats(&find(&app, "hidden-word", "alice").await).is_empty());
    assert!(chats(&find(&app, "secret-word", "alice").await).is_empty());
    assert!(chats(&find(&app, "number", "bob").await).is_empty());
    // An admin finds their own chats, not everyone's.
    assert!(chats(&find(&app, "needle", "admin").await).is_empty());

    let one = find(&app, "needle&limit=1", "alice").await;
    assert_eq!(chats(&one), [CHAT]);
    assert_eq!(one["hasMore"], true);
    for nothing in ["", "%20", "n", "%22%22"] {
        assert!(chats(&find(&app, nothing, "alice").await).is_empty());
    }
    let long = "x".repeat(201);
    for bad in ["", "?q=a%00b", &format!("?q={long}")] {
        let (status, body) = call(
            &app,
            "GET",
            &format!("/api/sessions/search{bad}"),
            Some("alice"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (status, _) = call(&app, "GET", "/api/sessions/search?q=needle", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
