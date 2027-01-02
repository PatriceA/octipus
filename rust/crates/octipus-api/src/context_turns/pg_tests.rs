//! Context hooks on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop): an eligible start injects the notes index and writes a
//! `context_turns` row that finishing completes truthfully; a group thread,
//! a room of another install (content storage off), a space the user is not
//! a member of, an email turn and the recall module off get neither a block
//! nor a record. In a space recall searches the space's knowledge (a guest
//! only their folders); a short follow-up is searched with the previous
//! typed message when it finds nothing alone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use octipus_core::config::Env;
use serde_json::Value;
use sqlx::PgPool;

use super::{Start, context_for_agent_start, context_for_typed_start, note_tool_use};
use crate::AppState;
use crate::pipeline::Native;

const U: &str = "11111111-1111-4111-8111-0000000000c1";
const P: &str = "22222222-2222-4222-8222-0000000000c1";
const S: &str = "22222222-2222-4222-8222-0000000000c2";
const OWN: &str = "33333333-3333-4333-8333-0000000000c1";
const GROUP: &str = "33333333-3333-4333-8333-0000000000c2";
const REMOTE: &str = "33333333-3333-4333-8333-0000000000c3";
const SPACE: &str = "33333333-3333-4333-8333-0000000000c4";

async fn state(db: &PgPool, modules: &str) -> Arc<AppState> {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', $1, 'json', 'modules')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(modules)
    .execute(db)
    .await
    .unwrap();
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    )
}

async fn seed(db: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username, preferences) VALUES ('{U}', 'owner', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind) VALUES
             ('{P}', '{U}', '{U}', 'default', 'Default', 'default', true, 'personal'),
             ('{S}', NULL, '{U}', 'team', 'Team', 'team', false, 'shared');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, group_channel_id, context) VALUES
             ('{OWN}', '{U}', '{P}', 'web', 'c1', 'Own', NULL, '{{}}'),
             ('{GROUP}', '{U}', '{P}', 'telegram', 'c2', 'Group', '{GROUP}', '{{}}'),
             ('{REMOTE}', '{U}', '{P}', 'web', 'c3', 'Remote', NULL, '{{"remoteRoom":{{"roomId":"r"}}}}'),
             ('{SPACE}', '{U}', '{S}', 'web', 'c4', 'Space', NULL, '{{}}');
           INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256, pinned) VALUES
             ('{U}', NULL, 'pricing', 'Pricing Policy', 'Enterprise costs 4,950 EUR.', 'x', true),
             ('{U}', '{P}', 'journal', 'Journal', 'Today.', 'x', false),
             ('{U}', '{S}', 'team', 'Team Secret', 'Not personal.', 'x', false);"#
    )))
    .execute(db)
    .await
    .unwrap();
}

fn start(session: &str, channel: Option<&str>) -> Start {
    Start {
        event: "turn_start",
        user_id: U.into(),
        workspace_id: Some(P.into()),
        session_id: session.into(),
        query: "What does the enterprise plan cost per year?".into(),
        role: Some("general".into()),
        channel: channel.map(str::to_owned),
        access_on_start: false,
    }
}

async fn rows(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM context_turns")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn eligible_turns_inject_and_record_and_shared_ones_do_neither() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let state = state(&db, r#"["recall"]"#).await;

    let out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    assert!(out.text.contains("<notes-index>"), "{}", out.text);
    assert!(
        out.text.contains("The user keeps 2 notes in Octipus."),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Pinned: Pricing Policy\nRecently changed: Journal"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Team Secret"));
    let turn = out.turn.expect("a record");
    note_tool_use(OWN, "knowledge", "search_knowledge", None);
    note_tool_use(OWN, "notes", "write_note", None);
    turn.finish(&db, None, Some("See Pricing Policy."), Some("success"))
        .await;
    let (event, role, channel, hooks, injected, knowledge, notes, cited, used, outcome, finished): (
        String,
        String,
        String,
        String,
        i32,
        i32,
        i32,
        i32,
        Option<i32>,
        String,
        bool,
    ) = sqlx::query_as(
        "SELECT event, role, channel, hooks::text, injected_items, knowledge_tool_calls,
                notes_tool_calls, cited_items, used_items, outcome, finished_at IS NOT NULL
           FROM context_turns WHERE session_id = $1",
    )
    .bind(OWN)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (event.as_str(), role.as_str(), channel.as_str()),
        ("turn_start", "general", "web")
    );
    // The notes index is listed, not counted or cited; recall needs an embedding model.
    let hooks: Value = serde_json::from_str(&hooks).unwrap();
    let kinds: Vec<(&str, &str)> = hooks
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["kind"].as_str().unwrap(), h["status"].as_str().unwrap()))
        .collect();
    assert_eq!(kinds, [("recall", "skipped"), ("notes_index", "injected")]);
    assert_eq!(hooks[0]["reason"], "no_embedding_model");
    assert_eq!(hooks[1]["items"], serde_json::json!([]));
    assert_eq!(
        (injected, knowledge, notes, cited, used),
        (0, 1, 0, 0, None)
    );
    assert_eq!((outcome.as_str(), finished), ("success", true));

    // Others read the reply, nothing may be copied, a space without a
    // membership, or a forgeable channel: no block, no record.
    for (session, channel) in [
        (GROUP, None),
        (REMOTE, None),
        (SPACE, None),
        (OWN, Some("email")),
    ] {
        let out = context_for_agent_start(&state, start(session, channel)).await;
        assert!(
            out.text.is_empty() && out.turn.is_none(),
            "{session} {channel:?}"
        );
    }
    assert_eq!(rows(&db).await, 1);
}

async fn state_off(db: &PgPool) -> Arc<AppState> {
    state(db, "[]").await
}

const G: &str = "11111111-1111-4111-8111-0000000000c2";
const GUEST_SESSION: &str = "33333333-3333-4333-8333-0000000000c5";
const ROADMAP: &str = "44444444-4444-4444-8444-0000000000c1";
const SALARY: &str = "44444444-4444-4444-8444-0000000000c2";
const TEAM: &str = "44444444-4444-4444-8444-0000000000c3";

/// An embedding model that cannot be reached: recall runs, keyword rules only.
async fn embedding_model(db: &PgPool) {
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('embedder', 'ollama', 'embed-model', 'http://127.0.0.1:9', '{}'::jsonb, true,
                 ARRAY['embedding'], '{\"embedding\": \"primary\"}')",
    )
    .execute(db)
    .await
    .unwrap();
}

async fn passage(
    db: &PgPool,
    n: u8,
    user: &str,
    workspace: Option<&str>,
    note: &str,
    content: &str,
) {
    sqlx::query(
        "INSERT INTO embeddings (id, user_id, workspace_id, purpose, source_id, content, embedding, model,
             content_sha256, embedding_version, metadata)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'note', 'note:' || $4, $5, '[1,0,0,0]', 'fake', md5($5),
                 'fake/4', '{}'::jsonb)",
    )
    .bind(format!("00000000-0000-4000-8000-0000000000{n:02}"))
    .bind(user)
    .bind(workspace)
    .bind(note)
    .bind(content)
    .execute(db)
    .await
    .unwrap();
}

/// The turn's stored hook records, once its insert is done.
async fn record(db: &PgPool, turn: &mut super::Turn) -> Value {
    assert!((&mut turn.recorded).await.unwrap(), "turn recorded");
    let hooks: String =
        sqlx::query_scalar("SELECT hooks::text FROM context_turns WHERE id = $1::uuid")
            .bind(&turn.id)
            .fetch_one(db)
            .await
            .unwrap();
    serde_json::from_str(&hooks).unwrap()
}

#[tokio::test]
async fn a_space_session_recalls_the_space_and_a_guest_only_their_folders() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    embedding_model(&db).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username, preferences) VALUES ('{G}', 'guest', '{{}}');
           INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
             ('{S}', '{U}', 'editor', NULL),
             ('{S}', '{G}', 'guest', '{{"folders":["Plans"]}}');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, group_channel_id, context) VALUES
             ('{GUEST_SESSION}', '{G}', '{S}', 'web', 'c5', 'Guest', NULL, '{{}}');
           INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
             ('{ROADMAP}', '{U}', '{S}', 'plans/roadmap', 'Roadmap', 'r', 'x'),
             ('{SALARY}', '{U}', '{S}', 'hr/salary', 'Salary', 's', 'x');"#
    )))
    .execute(&db)
    .await
    .unwrap();
    passage(
        &db,
        1,
        U,
        Some(S),
        ROADMAP,
        "The enterprise plan costs 4,950 EUR per year on the roadmap.",
    )
    .await;
    passage(
        &db,
        2,
        U,
        Some(S),
        SALARY,
        "The enterprise plan costs 9,999 EUR per year in salary talks.",
    )
    .await;
    // A personal passage never reaches a space's agent.
    passage(
        &db,
        3,
        U,
        None,
        TEAM,
        "The enterprise plan costs 1,111 EUR per year, personally.",
    )
    .await;
    let state = state(&db, r#"["recall"]"#).await;

    let guest = || Start {
        user_id: G.into(),
        // The saved session workspace wins even if the caller supplies a
        // personal workspace as its fallback.
        ..start(GUEST_SESSION, Some("web"))
    };
    let mut out = context_for_agent_start(&state, guest()).await;
    assert!(out.text.contains("4,950"), "{}", out.text);
    assert!(
        !out.text.contains("9,999") && !out.text.contains("1,111"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("<notes-index>"), "{}", out.text);
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks[0]["status"], "injected", "{hooks}");
    assert_eq!(hooks[0]["degraded"], "embedding_failed");
    eprintln!("Guest space recall: {} ms", hooks[0]["latencyMs"]);
    assert_eq!(
        (hooks[1]["status"].as_str(), hooks[1]["reason"].as_str()),
        (Some("skipped"), Some("space"))
    );

    // A member of the space sees all of its knowledge, still none of their own.
    let member = Start {
        workspace_id: Some(S.into()),
        ..start(SPACE, Some("web"))
    };
    let text = context_for_agent_start(&state, member).await.text;
    assert!(text.contains("4,950") && text.contains("9,999"), "{text}");
    assert!(
        !text.contains("1,111") && !text.contains("Team Secret"),
        "{text}"
    );

    sqlx::query("UPDATE workspace_members SET scope = '{\"folders\":[]}' WHERE user_id = $1::uuid")
        .bind(G)
        .execute(&db)
        .await
        .unwrap();
    let mut out = context_for_agent_start(&state, guest()).await;
    assert!(out.text.is_empty(), "{}", out.text);
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks[0]["reason"], "nothing_relevant", "{hooks}");

    // The existing session remains after access is revoked.
    let rows_before_revocation = rows(&db).await;
    sqlx::query(
        "DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid
         RETURNING user_id",
    )
    .bind(S)
    .bind(G)
    .fetch_one(&db)
    .await
    .unwrap();
    let out = context_for_agent_start(&state, guest()).await;
    assert!(out.text.is_empty() && out.turn.is_none());
    assert_eq!(rows(&db).await, rows_before_revocation);
}

#[tokio::test]
async fn a_short_follow_up_is_searched_with_the_previous_typed_message() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    embedding_model(&db).await;
    passage(
        &db,
        1,
        U,
        None,
        TEAM,
        "The team plan costs 1,200 EUR per year.",
    )
    .await;
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, metadata, created_at) VALUES
           ('55555555-5555-4555-8555-0000000000c1', $1::uuid, 'user'::message_role,
            'What does the enterprise plan cost per year?', '{}'::jsonb, '2026-01-01 00:01:00+00'),
           ('55555555-5555-4555-8555-0000000000c2', $1::uuid, 'assistant'::message_role,
            'A newer reply must not become the search subject.', '{}'::jsonb, '2026-01-01 00:02:00+00'),
           ('55555555-5555-4555-8555-0000000000c3', $1::uuid, 'user'::message_role,
            'And for teams?', '{}'::jsonb, '2026-01-01 00:03:00+00')",
    )
    .bind(OWN)
    .execute(&db)
    .await
    .unwrap();
    let state = state(&db, r#"["recall"]"#).await;
    // Typed in a conversation generation (the session's is "" until a clear).
    let follow_up = || Start {
        query: "And for teams?".into(),
        ..start(OWN, Some("web"))
    };

    // Alone (a worker's brief, an automated turn) it names too little.
    let mut out = context_for_agent_start(&state, follow_up()).await;
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(
        (hooks[0]["status"].as_str(), hooks[0]["reason"].as_str()),
        (Some("abstained"), Some("nothing_relevant")),
        "{hooks}"
    );
    assert!(!out.text.contains("1,200"));
    eprintln!("Single-query recall: {} ms", hooks[0]["latencyMs"]);

    // Typed by the user: the slots left go to the search with the previous message.
    let out = context_for_typed_start(&state, follow_up(), String::new()).await;
    assert!(out.text.contains("1,200"), "{}", out.text);
    let mut turn = out.turn.unwrap();
    let hooks = record(&db, &mut turn).await;
    assert_eq!(hooks[0]["status"], "injected", "{hooks}");
    eprintln!("Combined-query recall: {} ms", hooks[0]["latencyMs"]);
    assert_eq!(
        turn.shown[0].1,
        "What does the enterprise plan cost per year?\nAnd for teams?"
    );

    // A clear between messages invalidates the old subject, even when the
    // current message has already been saved.
    sqlx::query(
        "UPDATE sessions SET context = '{\"clearedAt\":\"2026-01-01T00:02:30Z\"}' WHERE id = $1::uuid",
    )
    .bind(OWN)
    .execute(&db)
    .await
    .unwrap();
    let cleared = "2026-01-01T00:02:30Z";
    let mut out = context_for_typed_start(&state, follow_up(), cleared.into()).await;
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks[0]["reason"], "nothing_relevant", "{hooks}");
    assert!(!out.text.contains("1,200"));

    // The new conversation asks the subject again; the follow-up of that
    // generation is searched with it.
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, metadata, created_at) VALUES
           ('55555555-5555-4555-8555-0000000000c4', $1::uuid, 'user'::message_role,
            'What does the enterprise plan cost per year?', $2::jsonb, '2026-01-01 00:04:00+00')",
    )
    .bind(OWN)
    .bind(serde_json::json!({ "sessionGeneration": cleared }).to_string())
    .execute(&db)
    .await
    .unwrap();
    let out = context_for_typed_start(&state, follow_up(), cleared.into()).await;
    assert!(out.text.contains("1,200"), "{}", out.text);

    // A question asked before the clear whose hooks run after it (a side
    // question beside a running turn) keeps its own generation: the new
    // conversation's message is not its subject.
    let mut out = context_for_typed_start(&state, follow_up(), String::new()).await;
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks[0]["reason"], "nothing_relevant", "{hooks}");
    assert!(!out.text.contains("1,200"));
}

/// A fake hosted endpoint: counts the connections it is offered and drops them.
async fn hosted_endpoint() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, hits, task)
}

#[tokio::test]
async fn a_protected_session_never_sends_its_query_to_a_hosted_embedder() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let (url, hits, endpoint) = hosted_endpoint().await;
    // Hosted by its data policy, though it listens on this machine.
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('embedder', 'ollama', 'embed-model', $1, '{\"dataPolicy\": {\"hosting\": \"remote\"}}'::jsonb,
                 true, ARRAY['embedding'], '{\"embedding\": \"primary\"}')",
    )
    .bind(&url)
    .execute(&db)
    .await
    .unwrap();
    passage(
        &db,
        1,
        U,
        None,
        "pricing",
        "The enterprise plan costs 4,950 EUR per year.",
    )
    .await;
    sqlx::query(
        "INSERT INTO messages (session_id, role, content, metadata) VALUES
           ($1::uuid, 'user'::message_role, 'What does the enterprise plan cost per year?', '{}'::jsonb)",
    )
    .bind(OWN)
    .execute(&db)
    .await
    .unwrap();
    let state = state(&db, r#"["recall", "protection"]"#).await;
    let level = |l: i16| {
        sqlx::query("UPDATE sessions SET protection_level = $2 WHERE id = $1::uuid")
            .bind(OWN)
            .bind(l)
            .execute(&db)
    };

    // Level 1: the query goes to the embedder.
    level(1).await.unwrap();
    let mut out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    record(&db, out.turn.as_mut().unwrap()).await;
    let reached = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(reached > 0, "the embedder was never asked");

    // Level 4 (also a combined follow-up query): refused before any request;
    // the keyword rules decide alone.
    level(4).await.unwrap();
    for typed in [false, true] {
        let mut out = if typed {
            let s = Start {
                query: "Enterprise?".into(),
                ..start(OWN, Some("web"))
            };
            context_for_typed_start(&state, s, String::new()).await
        } else {
            context_for_agent_start(&state, start(OWN, Some("web"))).await
        };
        assert!(out.text.contains("4,950"), "{}", out.text);
        let hooks = record(&db, out.turn.as_mut().unwrap()).await;
        assert_eq!(
            (hooks[0]["status"].as_str(), hooks[0]["degraded"].as_str()),
            (Some("injected"), Some("embedding_failed")),
            "{hooks}"
        );
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), reached);
    endpoint.abort();
}

/// A fake `LiteLLM` proxy: answers every `/embeddings` call with one vector
/// and counts them.
async fn litellm_proxy() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                axum::Json(serde_json::json!({
                    "object": "list",
                    "data": [{"object": "embedding", "index": 0, "embedding": [1, 0, 0, 0]}],
                    "usage": {"prompt_tokens": 3, "total_tokens": 3}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, hits, task)
}

#[tokio::test]
async fn recall_embeds_through_a_litellm_proxy_set_only_in_settings() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let (url, hits, proxy) = litellm_proxy().await;
    // No LITELLM_URL in the environment: the proxy exists only as a setting.
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES
           ('litellm.proxyUrl', $1, 'string', 'litellm'),
           ('litellm.apiKey', 'sk-test', 'string', 'litellm')",
    )
    .bind(&url)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, metadata, is_enabled, topics, topic_roles)
         VALUES ('embedder', 'litellm', 'embed-model', '{}'::jsonb, true,
                 ARRAY['embedding'], '{\"embedding\": \"primary\"}')",
    )
    .execute(&db)
    .await
    .unwrap();
    passage(
        &db,
        1,
        U,
        None,
        "pricing",
        "The enterprise plan costs 4,950 EUR per year.",
    )
    .await;
    let state = state(&db, r#"["recall"]"#).await;

    let mut out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    assert!(out.text.contains("4,950"), "{}", out.text);
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks[0]["status"], "injected", "{hooks}");
    assert!(hooks[0]["degraded"].is_null(), "vector search ran: {hooks}");
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) > 0);
    proxy.abort();
}

/// Without the `recall` module only the built-in notes index runs, and its own
/// switch still turns it off.
#[tokio::test]
async fn the_notes_index_needs_no_module() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let state = state_off(&db).await;

    let mut out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    assert!(out.text.contains("Pinned: Pricing Policy"), "{}", out.text);
    let hooks = record(&db, out.turn.as_mut().unwrap()).await;
    assert_eq!(hooks.as_array().unwrap().len(), 1, "{hooks}");

    sqlx::query(
        "INSERT INTO context_hooks (user_id, builtin, name, kind, events, config, enabled)
         VALUES ($1::uuid, 'notes-index', 'Notes index', 'notes_index', '{turn_start}', '{}', false)",
    )
        .bind(U)
        .execute(&db)
        .await
        .unwrap();
    let out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    assert!(out.text.is_empty(), "{}", out.text);
}
