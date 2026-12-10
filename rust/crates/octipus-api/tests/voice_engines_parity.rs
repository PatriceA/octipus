//! Dark voice engines against Node: the same database, the same fake
//! OpenAI-compatible speech and chat server, the same requests to Node's
//! backend and to the Rust front with `voice` dark. Compared: the HTTP
//! replies of transcribe/speak/voices, what each sends to the speech server,
//! the `/voice` dictation frames, and a Twilio call (greeting, phone reply,
//! farewell) with its engine-spoken lines.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

const ADMIN: &str = "22222222-2222-4222-8222-222222222222";
const TOKEN: &str = "voice-engines-parity";
const MASTER_KEY: &str = "test-only-master-key-0123456789abcdef0123456789abcdef";
const AUTH_TOKEN: &str = "twilio-test-token";
const PUBLIC: &str = "https://octipus.example";

type Seen = Arc<Mutex<Vec<Value>>>;

/// `multipart/form-data` fields: text values, files as `<name>:<bytes>`.
fn form_fields(content_type: &str, body: &[u8]) -> Value {
    let boundary = content_type.split("boundary=").nth(1).unwrap_or_default();
    let text = String::from_utf8_lossy(body);
    let mut out = serde_json::Map::new();
    for part in text.split(&format!("--{boundary}")) {
        let Some((head, value)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let value = value.strip_suffix("\r\n").unwrap_or(value);
        let field = |k: &str| {
            head.split(&format!("{k}=\""))
                .nth(1)
                .and_then(|r| r.split('"').next())
        };
        let Some(name) = field("name") else { continue };
        let shown = match field("filename") {
            Some(file) => format!("{file}:{}", value.len()),
            None => value.to_owned(),
        };
        out.insert(name.to_owned(), shown.into());
    }
    Value::Object(out)
}

async fn fake_server() -> (SocketAddr, Seen) {
    let seen: Seen = Arc::default();
    let rec = Arc::clone(&seen);
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let rec = Arc::clone(&rec);
            async move {
                let ct = headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let parsed = if ct.starts_with("multipart/") {
                    form_fields(&ct, &body)
                } else {
                    serde_json::from_slice(&body).unwrap_or(Value::Null)
                };
                let path = uri.path().to_owned();
                let json_reply = |v: Value| {
                    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
                };
                let res: Response = match (method.as_str(), path.as_str()) {
                    ("POST", "/v1/audio/transcriptions") => json_reply(json!({
                        "text": " hello [BLANK_AUDIO] world ", "language": "en", "duration": 1.0,
                        "segments": [{ "start": 0, "end": 1, "text": "hello world" }],
                    })),
                    ("POST", "/v1/audio/speech") => {
                        let said = parsed["input"].as_str().unwrap_or_default().to_owned();
                        ([(header::CONTENT_TYPE, "audio/mpeg")], format!("AUDIO:{said}")).into_response()
                    }
                    ("GET", "/v1/audio/voices") => {
                        json_reply(json!({ "voices": [{ "id": "alpha" }, { "name": "beta" }, "gamma"] }))
                    }
                    ("POST", "/v1/chat/completions") => {
                        let last = parsed["messages"]
                            .as_array()
                            .and_then(|m| m.last())
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or_default()
                            .to_lowercase();
                        let content = if last.contains("bye") {
                            "Goodbye! [END_CALL]"
                        } else {
                            "It is **sunny** today."
                        };
                        json_reply(json!({
                            "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "phone-model",
                            "choices": [{ "index": 0, "finish_reason": "stop", "message": { "role": "assistant", "content": content } }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 },
                        }))
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                // What decides the reply, not transport details.
                let shown = if path == "/v1/chat/completions" {
                    json!({
                        "model": parsed["model"], "temperature": parsed["temperature"],
                        "max_tokens": parsed["max_tokens"].as_u64().or_else(|| parsed["max_completion_tokens"].as_u64()),
                        "messages": parsed["messages"].as_array().map(|m| m.iter().map(|x| json!({ "role": x["role"], "content": x["content"] })).collect::<Vec<_>>()),
                    })
                } else {
                    parsed
                };
                rec.lock().unwrap().push(json!({ "method": method.as_str(), "path": path, "body": shown }));
                res
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen)
}

/// Node `reprompt()` uses `Promise.all` for these two independent stock clips.
/// Normalize only that pair; greeting and every subsequent turn stay ordered.
fn phone_requests(seen: &Seen) -> Vec<Value> {
    let mut requests = drain(seen);
    assert!(requests.len() >= 3, "{requests:?}");
    let pair = &mut requests[1..3];
    for request in pair.iter() {
        assert_eq!(request["path"], "/v1/audio/speech");
    }
    pair.sort_by_key(Value::to_string);
    let mut inputs: Vec<_> = pair
        .iter()
        .map(|r| r["body"]["input"].as_str().unwrap())
        .collect();
    inputs.sort_unstable();
    assert_eq!(
        inputs,
        [
            "Go ahead, I'm listening.",
            "I didn't catch that. Are you still there?"
        ]
    );
    requests
}

fn drain(seen: &Seen) -> Vec<Value> {
    std::mem::take(&mut *seen.lock().unwrap())
}

async fn seed(pool: &PgPool, fake: SocketAddr) {
    for (key, value, kind) in [
        ("modules.enabled", r#"["voice"]"#, "json"),
        ("voice.telephonyProvider", "twilio", "string"),
        ("voice.inboundPolicy", "open", "string"),
        ("voice.publicUrl", PUBLIC, "string"),
    ] {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')",
        )
        .bind(key)
        .bind(value)
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO users (id, username, is_admin, is_active) VALUES ($1::uuid, 'voice-parity', true, true)")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000002', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ADMIN, "username": "voice-parity", "isAdmin": true,
        "createdAt": iso(now), "lastActivityAt": iso(now), "expiresAt": iso(now + chrono::Duration::hours(2)),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    // The phone reply reads the canonical topic row (`voice` → `everyday`);
    // 0.2 as `real` also checks the temperature is not widened to 0.2000000029.
    sqlx::query(
        "INSERT INTO topics_config (topic, temperature, max_tokens) VALUES ('everyday', 0.2, 64)",
    )
    .execute(pool)
    .await
    .unwrap();
    let endpoint = format!("http://{fake}/v1");
    for (name, model_id, roles, speech) in [
        (
            "parity stt",
            "parity-transcribe",
            json!({ "transcription": "primary" }),
            json!({ "direction": "stt" }),
        ),
        (
            "parity tts",
            "parity-speech",
            json!({ "speech": "primary" }),
            json!({ "direction": "tts", "formats": ["mp3", "wav"] }),
        ),
        (
            "parity phone",
            "phone-model",
            json!({ "everyday": "primary" }),
            Value::Null,
        ),
    ] {
        let provider = "custom-openai";
        let topic = roles.as_object().unwrap().keys().next().unwrap().clone();
        let metadata = if speech.is_null() {
            // Node's custom provider refuses a chat row without this object.
            json!({ "customProvider": { "auth": { "type": "bearer" } } })
        } else {
            json!({ "speech": speech })
        };
        // A chat row names its key and its base: Node adds `/v1/chat/completions`.
        let (endpoint, key) = if speech.is_null() {
            (format!("http://{fake}"), Some("phone_model_key"))
        } else {
            (endpoint.clone(), None)
        };
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, metadata, is_enabled, api_key_ref)
             VALUES ($1, $2, $3, $4, ARRAY[$5], $6::jsonb, $7::jsonb, true, $8)",
        )
        .bind(name)
        .bind(provider)
        .bind(model_id)
        .bind(&endpoint)
        .bind(topic)
        .bind(roles.to_string())
        .bind(metadata.to_string())
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// The Rust front with `voice` and `gateway` dark, on a real socket.
async fn rust_front(pool: &PgPool, node_port: u16) -> (SocketAddr, Arc<AppState>) {
    let mut env = Env::new();
    env.insert("MASTER_KEY".into(), MASTER_KEY.into());
    let state = Arc::new(
        AppState::new(
            None,
            &format!("http://127.0.0.1:{node_port}").parse().unwrap(),
            None,
        )
        .unwrap()
        .with_dark_groups(vec!["voice".into(), "gateway".into()])
        .with_native(Native::new(pool.clone(), env)),
    );
    let app = router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, state)
}

/// Status, the headers that describe the body, and the body.
async fn call(base: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let client = reqwest::Client::new();
    let mut req = client
        .request(method.parse().unwrap(), format!("{base}{path}"))
        .bearer_auth(TOKEN);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let h = |n: &str| {
        res.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let ct = h("content-type");
    let model = h("x-speech-model");
    let bytes = res.bytes().await.unwrap();
    let mut body = serde_json::from_slice::<Value>(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    // Processing time differs from run to run.
    if body.get("duration").is_some_and(Value::is_number) {
        body["duration"] = json!("<seconds>");
    }
    json!({ "status": status, "contentType": ct, "speechModel": model, "body": body })
}

fn twilio_signature(url: &str, fields: &[(&str, &str)]) -> String {
    let mut sorted: Vec<_> = fields.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut data = url.to_owned();
    for (k, v) in sorted {
        data.push_str(k);
        data.push_str(v);
    }
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(AUTH_TOKEN.as_bytes()).unwrap();
    mac.update(data.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// One Twilio call: each webhook's XML, and every spoken clip it links.
async fn twilio_call(base: &str) -> Vec<Value> {
    let url = format!("{PUBLIC}/api/voice/webhook/twilio");
    let steps: [&[(&str, &str)]; 4] = [
        &[
            ("CallSid", "CA-parity"),
            ("CallStatus", "ringing"),
            ("Direction", "inbound"),
            ("From", "+49111"),
            ("To", "+4969000"),
        ],
        &[
            ("CallSid", "CA-parity"),
            ("CallStatus", "in-progress"),
            ("SpeechResult", "What is the weather?"),
            ("To", "+4969000"),
        ],
        &[
            ("CallSid", "CA-parity"),
            ("CallStatus", "in-progress"),
            ("SpeechResult", "Thanks, bye"),
            ("To", "+4969000"),
        ],
        &[
            ("CallSid", "CA-parity"),
            ("CallStatus", "completed"),
            ("To", "+4969000"),
        ],
    ];
    let clip = regex::Regex::new(r"/webhook/audio/([0-9a-f]{32})").unwrap();
    let client = reqwest::Client::new();
    let mut out = vec![];
    for fields in steps {
        let res = client
            .post(format!("{base}/api/voice/webhook/twilio"))
            .header("x-twilio-signature", twilio_signature(&url, fields))
            .form(fields)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        let xml = res.text().await.unwrap();
        let mut clips = vec![];
        for id in clip.captures_iter(&xml).map(|c| c[1].to_owned()) {
            let r = client
                .get(format!("{base}/api/voice/webhook/audio/{id}"))
                .send()
                .await
                .unwrap();
            let ct = r
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            clips.push(json!({ "status": r.status().as_u16(), "contentType": ct, "body": r.text().await.unwrap() }));
        }
        out.push(json!({ "status": status, "xml": clip.replace_all(&xml, "/webhook/audio/CLIP"), "clips": clips }));
    }
    out
}

/// `/voice` dictation: zero, partial or multiple windows, then `stop`.
async fn dictation(host: &str, chunks: usize) -> Vec<Value> {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{host}/voice?token={TOKEN}"))
        .await
        .unwrap();
    // Node drops PCM that arrives before its async `open` is done: wait for `ready`.
    let mut frames = vec![];
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
        if let Message::Text(t) = msg {
            frames.push(serde_json::from_str::<Value>(&t).unwrap());
            break;
        }
    }
    for _ in 0..chunks {
        ws.send(Message::Binary(vec![1u8; 10_000].into()))
            .await
            .unwrap();
    }
    ws.send(Message::Text(json!({ "type": "stop" }).to_string().into()))
        .await
        .unwrap();
    while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
        match msg {
            Ok(Message::Text(t)) => frames.push(serde_json::from_str::<Value>(&t).unwrap()),
            Ok(Message::Close(c)) => {
                frames
                    .push(json!({ "close": c.map(|f| (u16::from(f.code), f.reason.to_string())) }));
                break;
            }
            Ok(_) => {}
            Err(e) => {
                frames.push(json!({ "error": e.to_string() }));
                break;
            }
        }
    }
    frames
}

#[tokio::test]
async fn dark_voice_engines_answer_like_node() {
    let (pg, url, pool) = common::start_pg().await;
    let (fake, seen) = fake_server().await;
    seed(&pool, fake).await;
    let node = common::Node::start(&url, None);
    let node_base = format!("http://127.0.0.1:{}", node.port);
    // Carrier credentials in the system vault, written by Node, read by both.
    for (name, value) in [
        ("twilio_account_sid", "AC-parity"),
        ("twilio_auth_token", AUTH_TOKEN),
        ("phone_model_key", "sk-parity"),
    ] {
        let r = call(&node_base, "POST", "/api/vault", Some(json!({ "name": name, "value": value, "credentialType": "api_key", "systemLevel": true }))).await;
        assert_eq!(r["status"], 200, "{r}");
    }
    let (rust, _) = rust_front(&pool, node.port).await;
    let rust_base = format!("http://{rust}");
    let wav = base64::engine::general_purpose::STANDARD.encode(b"RIFF....WAVEfake-clip");

    let requests: Vec<(&str, &str, Option<Value>)> = vec![
        (
            "POST",
            "/api/voice/transcribe",
            Some(json!({ "audio": wav, "format": "wav" })),
        ),
        (
            "POST",
            "/api/voice/transcribe",
            Some(json!({ "audio": wav, "model": "no such engine" })),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(json!({ "text": "Hello **there**, see `x`." })),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(
                json!({ "text": "Plain words", "format": "wav", "voice": "alpha", "speed": 1.25, "instructions": "warm" }),
            ),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(json!({ "text": "Strict", "format": "flac" })),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(json!({ "text": "No profile", "profile": "missing" })),
        ),
        ("POST", "/api/voice/speak", Some(json!({}))),
        ("POST", "/api/voice/speak", Some(json!({ "text": "" }))),
        ("POST", "/api/voice/speak", Some(json!({ "text": 42 }))),
        ("POST", "/api/voice/transcribe", Some(json!({}))),
        (
            "POST",
            "/api/voice/transcribe",
            Some(json!({ "audio": "" })),
        ),
        (
            "POST",
            "/api/voice/transcribe",
            Some(json!({ "audio": 42 })),
        ),
        ("GET", "/api/voice/voices", None),
    ];
    let mut diffs = vec![];
    for (method, path, body) in &requests {
        let n = call(&node_base, method, path, body.clone()).await;
        let n_up = drain(&seen);
        let r = call(&rust_base, method, path, body.clone()).await;
        let r_up = drain(&seen);
        if n != r {
            diffs.push(format!(
                "{method} {path} {body:?}\n  node: {n}\n  rust: {r}"
            ));
        }
        if n_up != r_up {
            diffs.push(format!(
                "{method} {path} upstream\n  node: {n_up:?}\n  rust: {r_up:?}"
            ));
        }
        eprintln!("{method} {path}: {n}");
    }

    for chunks in [0, 1, 8] {
        let n = dictation(&format!("127.0.0.1:{}", node.port), chunks).await;
        let n_up = drain(&seen);
        let r = dictation(&rust.to_string(), chunks).await;
        let r_up = drain(&seen);
        eprintln!("dictation {chunks} chunks: {n:?}");
        assert_eq!(n.last().unwrap()["close"], json!([1000, "done"]), "{n:?}");
        assert_eq!(r.last().unwrap()["close"], json!([1000, "done"]), "{r:?}");
        if n != r {
            diffs.push(format!(
                "/voice dictation {chunks} chunks\n  node: {n:?}\n  rust: {r:?}"
            ));
        }
        if n_up != r_up {
            diffs.push(format!(
                "/voice dictation {chunks} chunks upstream\n  node: {n_up:?}\n  rust: {r_up:?}"
            ));
        }
    }

    let n = twilio_call(&node_base).await;
    let n_up = phone_requests(&seen);
    let r = twilio_call(&rust_base).await;
    let r_up = phone_requests(&seen);
    eprintln!("twilio: {}", serde_json::to_string_pretty(&n).unwrap());
    if n != r {
        diffs.push(format!(
            "twilio call\n  node: {}\n  rust: {}",
            serde_json::to_string_pretty(&n).unwrap(),
            serde_json::to_string_pretty(&r).unwrap()
        ));
    }
    if n_up != r_up {
        diffs.push(format!(
            "twilio call upstream\n  node: {n_up:#?}\n  rust: {r_up:#?}"
        ));
    }
    if !diffs.is_empty() {
        let log = node.log_text();
        let tail: String = log
            .lines()
            .filter(|l| l.contains("rror") || l.contains("reply") || l.contains("voice"))
            .collect::<Vec<_>>()
            .join("\n");
        eprintln!(
            "node log (errors):\n{}",
            &tail[tail.len().saturating_sub(6000)..]
        );
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n\n"));
    // The phone reply was spoken, not the trouble line.
    let reply = n[1]["xml"].as_str().unwrap_or_default();
    assert!(
        reply.contains("/webhook/audio/CLIP") || reply.contains("It is sunny today."),
        "{reply}"
    );
    assert_eq!(
        r[1]["clips"][0]["body"], "AUDIO:It is sunny today.",
        "{r:?}"
    );

    // Usage rows: the same per backend (transcription, speech, chat).
    let usage: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT request_type, model_name, count(*) FROM cost_log GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    eprintln!("cost_log: {usage:?}");
    for (kind, model, n) in &usage {
        assert_eq!(
            n % 2,
            0,
            "{kind} {model}: {n} rows, not the same count from both backends"
        );
    }
    drop(node);
    pool.close().await;
    drop(pg);
}

/// user-sockets.ts: a deactivation (`closeUserSockets`) closes an open
/// dictation instead of letting it stream on.
#[tokio::test]
async fn deactivation_closes_an_open_dictation() {
    let (pg, _url, pool) = common::start_pg().await;
    let (fake, _seen) = fake_server().await;
    seed(&pool, fake).await;
    // No Node: `/voice` is dark, so nothing is proxied.
    let (rust, state) = rust_front(&pool, 9).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{rust}/voice?token={TOKEN}"))
        .await
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(30), ws.next())
        .await
        .unwrap();
    assert!(
        matches!(&ready, Some(Ok(Message::Text(t))) if t.contains("\"ready\"")),
        "{ready:?}"
    );
    assert_eq!(
        state
            .browser_bridge()
            .close_user_sockets(ADMIN, 4001, "Account deactivated"),
        1
    );
    let mut close = None;
    while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
        if let Ok(Message::Close(c)) = msg {
            close = c.map(|f| (u16::from(f.code), f.reason.to_string()));
            break;
        }
    }
    assert_eq!(close, Some((4001, "Account deactivated".into())));
    // Untracked once closed: a second sweep finds nothing.
    assert_eq!(
        state.browser_bridge().close_user_sockets(ADMIN, 4001, "x"),
        0
    );
    pool.close().await;
    drop(pg);
}
