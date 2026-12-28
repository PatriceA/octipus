//! KI #68 channel media on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop): a fake server plays the
//! Telegram Bot API (`getFile`, file downloads, sends) and the model
//! provider (chat, vision, transcription). Nothing reaches Node.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::IntoResponse as _;
use axum::routing::{get, post};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::registry::Channel;
use super::telegram::Telegram;
use crate::AppState;
use crate::pipeline::Native;

const USER: &str = "33333333-3333-4333-8333-333333333333";

#[derive(Default)]
struct Seen {
    /// Bot API calls: method and raw body.
    bot: Vec<(String, Vec<u8>)>,
    /// Chat completion requests.
    chat: Vec<Value>,
    /// Transcription requests.
    heard: usize,
    /// Speech synthesis requests.
    spoken: Vec<Value>,
}

type Shared = Arc<Mutex<Seen>>;

fn completion(body: &Value, content: &str) -> axum::response::Response {
    if body["stream"] != json!(true) {
        return axum::Json(json!({"id":"m","object":"chat.completion","model":"media-test","created":0,
            "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}))
        .into_response();
    }
    let first = json!({"id":"m","object":"chat.completion.chunk","model":"media-test","created":0,
        "choices":[{"index":0,"delta":{"role":"assistant","content":content},"finish_reason":null}]});
    let last = json!({"id":"m","object":"chat.completion.chunk","model":"media-test","created":0,
        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}});
    (
        [("content-type", "text/event-stream")],
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

/// The fake Bot API and model provider on one port.
async fn fake() -> (String, Shared, tokio::task::JoinHandle<()>) {
    let seen: Shared = Arc::default();
    let app = axum::Router::new()
        .route(
            "/file/{bot}/{*path}",
            get(|Path((bot, path)): Path<(String, String)>| async move {
                assert_eq!(bot, "botTOKEN");
                let body: &[u8] = match path.rsplit('.').next() {
                    Some("oga") => b"OggS-voice-note",
                    Some("pdf") => b"%PDF-1.4 fake invoice",
                    _ => b"\xff\xd8\xff\xe0JPEG-bytes",
                };
                body.to_vec()
            }),
        )
        .route(
            "/v1/chat/completions",
            post(
                |State(seen): State<Shared>, axum::Json(body): axum::Json<Value>| async move {
                    let text = body.to_string();
                    seen.lock().unwrap().chat.push(body.clone());
                    let content = if text.contains("data:image") || text.contains("image_url") {
                        "A red bicycle"
                    } else {
                        "Turn done"
                    };
                    completion(&body, content)
                },
            ),
        )
        .route(
            "/v1/audio/speech",
            post(
                |State(seen): State<Shared>, axum::Json(body): axum::Json<Value>| async move {
                    seen.lock().unwrap().spoken.push(body);
                    (
                        [("content-type", "audio/mpeg")],
                        b"ID3-spoken-reply".to_vec(),
                    )
                },
            ),
        )
        .route(
            "/v1/audio/transcriptions",
            post(|State(seen): State<Shared>| async move {
                seen.lock().unwrap().heard += 1;
                axum::Json(
                    json!({ "text": " turn on the lights ", "language": "en", "duration": 1.5 }),
                )
            }),
        )
        .route(
            "/{bot}/{method}",
            post(
                |State(seen): State<Shared>,
                 Path((_bot, method)): Path<(String, String)>,
                 body: Bytes| async move {
                    let mut s = seen.lock().unwrap();
                    s.bot.push((method.clone(), body.to_vec()));
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let result = match (method.as_str(), parsed["file_id"].as_str()) {
                        ("getFile", Some(id)) => json!({ "file_path": format!("files/{id}") }),
                        _ => json!({ "message_id": 2000 + s.bot.len() }),
                    };
                    axum::Json(json!({ "ok": true, "result": result }))
                },
            ),
        )
        .with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen, task)
}

async fn setting(db: &PgPool, key: &str, value: &str, kind: &str) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value)
    .bind(kind)
    .execute(db)
    .await
    .unwrap();
}

/// The user linked to Telegram chat 42, the chat model (vision-capable) and
/// the workspace and document folders under `dir`.
async fn seed(db: &PgPool, base: &str, dir: &std::path::Path) {
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1::uuid, 'media', 'media@example.test')",
    )
    .bind(USER)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'telegram', '42', now())",
    )
    .bind(USER)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools, supports_vision)
         VALUES ('media-test', 'custom-openai', 'media-test', $1, $2::jsonb, true, true, true, true)",
    )
    .bind(format!("{base}/v1"))
    .bind(
        json!({"customProvider":{"auth":{"type":"none"},"pathOverride":"/chat/completions"},
            "dataPolicy":{"hosting":"cloud"}})
        .to_string(),
    )
    .execute(db)
    .await
    .unwrap();
    let root = dir.join("ws").to_string_lossy().into_owned();
    let docs = dir.join("docs").to_string_lossy().into_owned();
    setting(db, "workspace.rootPath", &root, "string").await;
    setting(db, "workspace.documentsPath", &docs, "string").await;
}

/// The transcription lane: an OpenAI-compatible row on the fake.
async fn bind_transcription(db: &PgPool, base: &str) {
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, metadata, is_enabled)
         VALUES ('media stt', 'custom-openai', 'media-transcribe', $1, ARRAY['transcription'],
                 '{\"transcription\":\"primary\"}'::jsonb, '{\"speech\":{\"direction\":\"stt\"}}'::jsonb, true)",
    )
    .bind(format!("{base}/v1"))
    .execute(db)
    .await
    .unwrap();
}

/// A fresh process on `db` (settings are read once per process) and its
/// Telegram adapter on the fake Bot API.
fn app(db: &PgPool, base: &str) -> (Arc<AppState>, Arc<Telegram>) {
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["chat".into()])
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let _app = crate::router(Arc::clone(&state));
    let tg = Telegram::new(
        "TOKEN".into(),
        HashSet::default(),
        Some(base.to_owned()),
        Arc::downgrade(&state),
    );
    (state, tg)
}

fn direct(id: i64, extra: &Value) -> Value {
    let mut m = json!({
        "message_id": id,
        "chat": { "id": 42, "type": "private" },
        "from": { "id": 42, "username": "member" },
    });
    for (k, v) in extra.as_object().unwrap() {
        m[k] = v.clone();
    }
    m
}

/// The texts sent to `chat`.
fn texts(seen: &Shared, chat: i64) -> Vec<String> {
    seen.lock()
        .unwrap()
        .bot
        .iter()
        .filter(|(m, _)| m == "sendMessage")
        .filter_map(|(_, b)| serde_json::from_slice::<Value>(b).ok())
        .filter(|b| b["chat_id"] == chat)
        .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

async fn wait_for(seen: &Shared, chat: i64, needle: &str) {
    for _ in 0..200 {
        if texts(seen, chat).iter().any(|t| t.contains(needle)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{needle:?} was not sent: {:?}", texts(seen, chat));
}

/// Part 3: a voice note needs the `voice` module and a speech-to-text
/// engine (`hear`); then it is downloaded, transcribed through the
/// transcription lane, kept with the conversation, and the transcript is
/// the turn's text.
#[tokio::test]
async fn voice_notes_pass_the_module_and_hear_gates_and_become_the_turn_text() {
    let (pg, _, db) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let (base, seen, server) = fake().await;
    seed(&db, &base, dir.path()).await;
    let voice = |id| {
        direct(
            id,
            &json!({ "voice": { "file_id": "note.oga", "mime_type": "audio/ogg" } }),
        )
    };

    // Module off.
    let (_s1, tg) = app(&db, &base);
    tg.handle(voice(1)).await;
    wait_for(
        &seen,
        42,
        "Voice messages are switched off on this install.",
    )
    .await;

    // Module on, no speech-to-text engine.
    setting(&db, "modules.enabled", r#"["voice"]"#, "json").await;
    let (_s2, tg) = app(&db, &base);
    tg.handle(voice(2)).await;
    wait_for(&seen, 42, "Voice messages are not set up on this install.").await;
    assert!(seen.lock().unwrap().chat.is_empty(), "no turn ran");

    // Both: transcribed, and the transcript is what the agent reads.
    bind_transcription(&db, &base).await;
    let (_s3, tg) = app(&db, &base);
    tg.handle(voice(3)).await;
    wait_for(&seen, 42, "Turn done").await;
    let s = seen.lock().unwrap();
    assert_eq!(s.heard, 1);
    let asked = s.chat.last().unwrap().to_string();
    assert!(asked.contains("turn on the lights"), "{asked}");
    assert!(
        asked.contains("[Voice note kept at .octipus/attachments/"),
        "{asked}"
    );
    assert!(
        s.bot
            .iter()
            .any(|(m, b)| m == "getFile" && String::from_utf8_lossy(b).contains("note.oga"))
    );
    drop(s);
    let kept = walk(&dir.path().join("ws"));
    assert!(
        kept.iter().any(|p| p.ends_with("voice-note.ogg")),
        "{kept:?}"
    );
    server.abort();
    drop(pg);
}

/// Review KI-C #6 (KI #68): a voice note's reply is spoken through the
/// Speech lane and goes out as a voice note with the text; a typed message
/// gets text only.
#[tokio::test]
async fn voice_notes_get_a_spoken_reply_issue68() {
    let (pg, _, db) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let (base, seen, server) = fake().await;
    seed(&db, &base, dir.path()).await;
    setting(&db, "modules.enabled", r#"["voice"]"#, "json").await;
    bind_transcription(&db, &base).await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, metadata, is_enabled)
         VALUES ('media tts', 'custom-openai', 'media-tts', $1, ARRAY['speech'],
                 '{\"speech\":\"primary\"}'::jsonb, '{\"speech\":{\"direction\":\"tts\",\"formats\":[\"mp3\"]}}'::jsonb, true)",
    )
    .bind(format!("{base}/v1"))
    .execute(&db)
    .await
    .unwrap();
    let (_state, tg) = app(&db, &base);
    let sends = |seen: &Shared| {
        seen.lock()
            .unwrap()
            .bot
            .iter()
            .map(|(m, _)| m.clone())
            .filter(|m| m.starts_with("send"))
            .collect::<Vec<_>>()
    };

    Arc::clone(&tg)
        .handle(direct(
            5,
            &json!({ "voice": { "file_id": "note.oga", "mime_type": "audio/ogg" } }),
        ))
        .await;
    wait_for(&seen, 42, "Turn done").await;
    let mut methods = Vec::new();
    for _ in 0..100 {
        methods = sends(&seen);
        if methods.iter().any(|m| m == "sendAudio" || m == "sendVoice") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        methods.iter().any(|m| m == "sendAudio" || m == "sendVoice"),
        "{methods:?}"
    );
    let spoken = seen.lock().unwrap().spoken.clone();
    assert_eq!(spoken.len(), 1, "{spoken:?}");
    assert_eq!(spoken[0]["input"], json!("Turn done"));

    // A typed message: no speech.
    tg.handle(direct(6, &json!({ "text": "hello" }))).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(seen.lock().unwrap().spoken.len(), 1);
    server.abort();
    drop(pg);
}

fn walk(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// Part 4: an image alone is kept with the conversation and attached to the
/// turn (the model is told how to look at it); where it cannot be kept (a
/// space's session) the vision lane describes it up front.
#[tokio::test]
async fn images_are_attached_to_the_turn_or_described_by_the_vision_lane() {
    let (pg, _, db) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let (base, seen, server) = fake().await;
    seed(&db, &base, dir.path()).await;
    let (state, tg) = app(&db, &base);

    Arc::clone(&tg)
        .handle(direct(
            5,
            &json!({ "photo": [{ "file_id": "thumb.jpg" }, { "file_id": "full.jpg" }] }),
        ))
        .await;
    wait_for(&seen, 42, "Turn done").await;
    let asked = seen.lock().unwrap().chat.last().unwrap().to_string();
    assert!(
        asked.contains("The user sent an image without a message."),
        "{asked}"
    );
    assert!(
        asked.contains("--- Image attachment: .octipus/attachments/"),
        "{asked}"
    );
    let kept = walk(&dir.path().join("ws"));
    assert!(kept.iter().any(|p| p.ends_with("image.jpg")), "{kept:?}");
    let full = kept.iter().find(|p| p.ends_with("image.jpg")).unwrap();
    assert_eq!(std::fs::read(full).unwrap(), b"\xff\xd8\xff\xe0JPEG-bytes");

    // A session in a shared space: nothing is written there, the vision
    // lane reads the image instead.
    let space: String = sqlx::query_scalar(
        "INSERT INTO workspaces (slug, name, files_dir, kind) VALUES ('team', 'Team', 'team', 'shared') RETURNING id::text",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let session: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, status)
         VALUES ($1::uuid, $2::uuid, 'telegram', 'space', 't', 'active') RETURNING id::text",
    )
    .bind(USER)
    .bind(&space)
    .fetch_one(&db)
    .await
    .unwrap();
    let channel: Arc<dyn Channel> = tg.clone();
    let ctx = super::media::Ctx {
        state: &state,
        channel: &channel,
        user: USER,
        chat: "42",
        session: &session,
        reply_to: None,
        thread: None,
    };
    let image = super::media::Attachment {
        kind: "image",
        data: Some(b"\x89PNG-bytes".to_vec()),
        mime_type: "image/png".into(),
        filename: Some("bike.png".into()),
        ..super::media::Attachment::default()
    };
    // The vision lane: a model bound to it (`ollama`, on the fake).
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, is_enabled, supports_vision)
         VALUES ('media vision', 'ollama', 'llava', $1, ARRAY['vision'], '{\"vision\":\"primary\"}'::jsonb, true, true)",
    )
    .bind(&base)
    .execute(&db)
    .await
    .unwrap();
    let turn = super::media::prepare(&ctx, String::new(), vec![image])
        .await
        .unwrap();
    assert!(turn.files.is_empty());
    assert!(
        turn.text
            .starts_with("[The user sent image attachment(s). Vision model analysis")
            && turn.text.contains("**bike.png**: A red bicycle")
            && turn.text.ends_with("]\n\n(no message)"),
        "{}",
        turn.text
    );
    let vision = seen.lock().unwrap().chat.last().unwrap().to_string();
    assert!(vision.contains("data:image/png;base64,"), "{vision}");
    server.abort();
    drop(pg);
}

/// Part 5 (and part 2 for a group thread): a document goes to the document
/// worker's queue, the chat is told, and the worker's result is sent back,
/// in a group into the member's thread.
#[tokio::test]
async fn documents_are_queued_and_their_results_come_back_to_the_chat() {
    use super::group::{Dispatch, GroupInbound, Member, run_turn};
    use super::group_store::{Join, join};

    let (pg, _, db) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let (base, seen, server) = fake().await;
    seed(&db, &base, dir.path()).await;
    let (state, tg) = app(&db, &base);

    Arc::clone(&tg).handle(direct(
        7,
        &json!({ "document": { "file_id": "inv.pdf", "mime_type": "application/pdf", "file_name": "invoice.pdf" } }),
    ))
    .await;
    wait_for(
        &seen,
        42,
        "Received invoice.pdf. Processing through the document pipeline",
    )
    .await;
    assert!(
        seen.lock().unwrap().chat.is_empty(),
        "no turn for a bare document"
    );
    let (doc, path): (String, String) = sqlx::query_as(
        "SELECT id::text, storage_path FROM documents WHERE user_id::text = $1 AND original_name = 'invoice.pdf'",
    )
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-1.4 fake invoice");
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM background_jobs WHERE kind = 'document' AND status = 'queued' AND payload->>'documentId' = $1",
    )
    .bind(&doc)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    // The worker finishes it.
    sqlx::query("UPDATE documents SET status = 'completed', summary = 'An invoice over 120 EUR', category = 'invoices' WHERE id::text = $1")
        .bind(&doc)
        .execute(&db)
        .await
        .unwrap();
    wait_for(
        &seen,
        42,
        "**invoice.pdf** [invoices]\nAn invoice over 120 EUR",
    )
    .await;

    // A group thread: the attachment rides on the GroupInbound; the notice
    // and the result go into the member's thread, as replies.
    let Join::Enrolled(group) = join(&db, "telegram", "-777", None, USER).await.unwrap() else {
        panic!("group was not enrolled");
    };
    let channel: Arc<dyn Channel> = tg.clone();
    let file = super::media::Attachment {
        kind: "file",
        data: Some(b"name,amount\nx,1\n".to_vec()),
        mime_type: "text/csv".into(),
        filename: Some("ledger.csv".into()),
        ..super::media::Attachment::default()
    };
    run_turn(
        &state,
        &channel,
        Dispatch {
            member: Member {
                id: USER.to_owned(),
                username: "media".into(),
                is_active: true,
                is_admin: false,
            },
            user_name: "Member".into(),
            text: "please file this".into(),
            thread: "88".into(),
            group,
            context: String::new(),
            message: GroupInbound {
                user: "42".into(),
                channel: "-777".into(),
                message: "89".into(),
                reply_thread: "88".into(),
                mentioned: true,
                has_files: true,
                attachments: vec![file],
                ..GroupInbound::default()
            },
            may_steer: true,
            take: None,
        },
    )
    .await;
    wait_for(
        &seen,
        -777,
        "Received ledger.csv. Processing — I'll send you the results when done.",
    )
    .await;
    let notice: Value = seen
        .lock()
        .unwrap()
        .bot
        .iter()
        .filter_map(|(_, b)| serde_json::from_slice::<Value>(b).ok())
        .find(|b| b["chat_id"] == -777)
        .unwrap();
    assert_eq!(notice["message_thread_id"], 88, "{notice}");
    assert_eq!(notice["reply_to_message_id"], 89, "{notice}");
    sqlx::query("UPDATE documents SET status = 'failed', metadata = '{\"error\":\"unreadable\"}'::jsonb WHERE original_name = 'ledger.csv'")
        .execute(&db)
        .await
        .unwrap();
    wait_for(&seen, -777, "Document processing failed: unreadable").await;
    assert!(
        seen.lock().unwrap().chat.is_empty(),
        "no turn for a filed document"
    );
    server.abort();
    drop(pg);
}
