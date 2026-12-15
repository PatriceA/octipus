//! Live dictation (OpenAI and Mistral realtime), the local engines
//! (faster-whisper and Kokoro behind a fake `uv`), the install jobs and the
//! conversation socket against Node: the same database, the same fake
//! providers, the same client frames to Node's backend and to the Rust front
//! with `voice` dark. Compared per step: the frames each side sends back,
//! every request and realtime frame the providers see, the `uv` command
//! lines, the install jobs and the rows they leave.
//!
//! Node hardcodes the OpenAI and Mistral hosts; a preload
//! (`speech-cloud-redirect.mjs`) sends its requests and sockets to the fake.
//! The Rust front reads `OCTIPUS_OPENAI_API_BASE` / `OCTIPUS_MISTRAL_API_BASE`
//! and finds `uv` on `PATH`, so the test re-runs itself in a child process
//! with those set (no `unsafe` `set_var`).
//!
//! Node drops dictation PCM that arrives before its realtime socket is open
//! (voice-ws.ts, a known issue Rust does not copy): every dictation here
//! waits for `ready` first.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::doc_markdown,
    clippy::type_complexity,
    clippy::unused_async
)]

mod common;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message as AxMessage, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

const ADMIN: &str = "33333333-3333-4333-8333-333333333333";
const TOKEN: &str = "voice-live-parity";
const MASTER_KEY: &str = "test-only-master-key-0123456789abcdef0123456789abcdef";
const TEST: &str = "live_local_and_conversation_voice_answer_like_node";
const SESSION: &str = "44444444-4444-4444-8444-444444444444";

type Seen = Arc<Mutex<Vec<Value>>>;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Audio as its size and byte sum: equal audio, without the base64.
fn audio_digest(bytes: &[u8]) -> Value {
    json!({ "len": bytes.len(), "sum": bytes.iter().map(|b| u64::from(*b)).sum::<u64>() })
}

/// What a realtime provider answers to one client frame.
fn realtime_reply(path: &str, frame: &Value, appended: &mut u32) -> Vec<Value> {
    let kind = frame["type"].as_str().unwrap_or_default();
    let openai = path.ends_with("/v1/realtime");
    match kind {
        "input_audio_buffer.append" | "input_audio.append" => {
            *appended += 1;
            let piece = format!("part{appended} ");
            if openai {
                vec![
                    json!({ "type": "conversation.item.input_audio_transcription.delta", "delta": piece }),
                ]
            } else {
                vec![json!({ "type": "transcription.text.delta", "text": piece })]
            }
        }
        "input_audio.end" => vec![json!({ "type": "transcription.done" })],
        _ => vec![],
    }
}

/// The fake speech provider: OpenAI-compatible HTTP and both realtime sockets.
async fn fake_server(listener: tokio::net::TcpListener) -> Seen {
    let seen: Seen = Arc::default();
    let rec = Arc::clone(&seen);
    let ws_rec = Arc::clone(&seen);
    let socket = move |uri: Uri, headers: HeaderMap, ws: WebSocketUpgrade| {
        let rec = Arc::clone(&ws_rec);
        async move {
            let path = uri.path().to_owned();
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            rec.lock()
                .unwrap()
                .push(json!({ "socket": path, "query": uri.query(), "auth": auth }));
            ws.on_upgrade(move |mut socket| async move {
                let mut appended = 0;
                while let Some(Ok(msg)) = socket.recv().await {
                    let AxMessage::Text(t) = msg else { continue };
                    let mut frame: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    let replies = realtime_reply(&path, &frame, &mut appended);
                    if let Some(a) = frame["audio"].as_str() {
                        frame["audio"] = audio_digest(&B64.decode(a).unwrap());
                    }
                    rec.lock().unwrap().push(json!({ "frame": frame }));
                    for r in replies {
                        if socket
                            .send(AxMessage::Text(r.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            })
        }
    };
    let app = axum::Router::new()
        .route("/v1/realtime", axum::routing::get(socket.clone()))
        .route(
            "/v1/audio/transcriptions/realtime",
            axum::routing::get(socket),
        )
        .fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let rec = Arc::clone(&rec);
                async move {
                    let path = uri.path().to_owned();
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let res: Response = match (method.as_str(), path.as_str()) {
                        ("POST", "/v1/audio/transcriptions") => (
                            [(header::CONTENT_TYPE, "application/json")],
                            json!({ "text": "turn on the lights" }).to_string(),
                        )
                            .into_response(),
                        ("POST", "/v1/audio/speech") => {
                            // 20 ms of 24 kHz PCM per character, a ramp.
                            let n =
                                parsed["input"].as_str().unwrap_or_default().chars().count() * 960;
                            let pcm: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
                            ([(header::CONTENT_TYPE, "audio/pcm")], pcm).into_response()
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    };
                    let shown = if path == "/v1/audio/transcriptions" {
                        json!({ "multipart": true })
                    } else {
                        parsed
                    };
                    rec.lock().unwrap().push(
                    json!({ "method": method.as_str(), "path": path, "auth": auth, "body": shown }),
                );
                    res
                }
            },
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    seen
}

fn drain(seen: &Seen) -> Vec<Value> {
    std::mem::take(&mut *seen.lock().unwrap())
}

/// A stand-in for `uv`: it logs its command line and answers as the
/// faster-whisper and Kokoro workers (and the install probe) do.
const FAKE_UV: &str = r#"#!/usr/bin/env python3
import json, os, struct, sys, wave
args = sys.argv[1:]
with open(os.environ["FAKE_UV_LOG"], "a") as log:
    log.write(json.dumps([os.path.basename(a) if a.endswith(".py") else a for a in args]) + "\n")
def emit(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()
script = next((a for a in args if a.endswith(".py")), "")
if "-c" in args:
    sys.stderr.write("Resolved 3 packages\nInstalled 3 packages\n")
    print("ok")
elif "faster_whisper" in script:
    emit({"ready": True, "device": "cpu"})
    i = 0
    while True:
        head = sys.stdin.buffer.read(4)
        if len(head) < 4:
            break
        n = struct.unpack(">I", head)[0]
        sys.stdin.buffer.read(n)
        i += 1
        emit({"text": f" window {i} of {n} bytes ", "segments": [], "language": "en"})
elif "kokoro" in script:
    emit({"ready": True})
    for line in sys.stdin:
        req = json.loads(line)
        if req.get("voices"):
            emit({"voices": ["af_heart", "bf_emma"]})
            continue
        with wave.open(req["out"], "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(24000)
            w.writeframes(bytes(i % 251 for i in range(len(req["text"]) * 100)))
        emit({"ok": True, "sampleRate": 24000, "seen": [req.get("voice"), req.get("speed"), req.get("lang")]})
"#;

async fn seed(pool: &PgPool, fake: SocketAddr) {
    for (key, value, kind) in [("modules.enabled", r#"["voice"]"#, "json")] {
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
    sqlx::query("INSERT INTO users (id, username, is_admin, is_active) VALUES ($1::uuid, 'voice-live', true, true)")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000003', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ADMIN, "username": "voice-live", "isAdmin": true,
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
    let endpoint = format!("http://{fake}/v1");
    let rows: [(&str, &str, &str, Option<&str>, &str, Value, Value); 6] = [
        (
            "parity stt",
            "custom-openai",
            "parity-transcribe",
            Some(&endpoint),
            "transcription",
            json!({ "transcription": "primary" }),
            json!({ "direction": "stt" }),
        ),
        (
            "parity tts",
            "custom-openai",
            "parity-speech",
            Some(&endpoint),
            "speech",
            json!({ "speech": "primary" }),
            json!({ "direction": "tts", "streams": true, "sampleRate": 24000, "formats": ["pcm", "wav"] }),
        ),
        (
            "live openai",
            "openai",
            "gpt-4o-transcribe",
            None,
            "transcription",
            json!({}),
            json!({ "direction": "stt" }),
        ),
        (
            "live mistral",
            "mistral",
            "voxtral-mini-2507",
            None,
            "transcription",
            json!({}),
            json!({ "direction": "stt" }),
        ),
        (
            "local fw",
            "local-audio",
            "faster-whisper:small",
            None,
            "transcription",
            json!({}),
            json!({ "direction": "stt", "device": "cpu" }),
        ),
        (
            "local kokoro",
            "local-audio",
            "kokoro:af_heart",
            None,
            "speech",
            json!({}),
            json!({ "direction": "tts" }),
        ),
    ];
    for (name, provider, model_id, endpoint, topic, roles, speech) in rows {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, metadata, is_enabled)
             VALUES ($1, $2, $3, $4, ARRAY[$5], $6::jsonb, $7::jsonb, true)",
        )
        .bind(name)
        .bind(provider)
        .bind(model_id)
        .bind(endpoint)
        .bind(topic)
        .bind(roles.to_string())
        .bind(json!({ "speech": speech }).to_string())
        .execute(pool)
        .await
        .unwrap();
    }
}

/// The Rust front with `voice` dark, on a real socket.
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

/// Status and body; times and durations that differ per run are masked.
async fn call(base: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let mut req = reqwest::Client::new()
        .request(method.parse().unwrap(), format!("{base}{path}"))
        .bearer_auth(TOKEN);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let ct = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let model = res
        .headers()
        .get("x-speech-model")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = res.bytes().await.unwrap();
    let mut body = serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| audio_digest(&bytes));
    if body.get("duration").is_some_and(Value::is_number) {
        body["duration"] = json!("<seconds>");
    }
    json!({ "status": status, "contentType": ct, "speechModel": model, "body": body })
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Frames until `quiet` passes without one (or the socket closes).
async fn frames_until_quiet(ws: &mut Ws, quiet: Duration, out: &mut Vec<Value>) -> bool {
    while let Ok(next) = tokio::time::timeout(quiet, ws.next()).await {
        match next {
            Some(Ok(Message::Text(t))) => out.push(serde_json::from_str(&t).unwrap()),
            Some(Ok(Message::Binary(b))) => out.push(json!({ "binary": audio_digest(&b) })),
            Some(Ok(Message::Close(c))) => {
                out.push(json!({ "close": c.map(|f| (u16::from(f.code), f.reason.to_string())) }));
                return false;
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                out.push(json!({ "error": e.to_string() }));
                return false;
            }
            None => return false,
        }
    }
    true
}

/// The first text frame (`ready` or the refusal). False once the socket
/// closed, failed or stayed silent for 30 s: each of those is recorded.
async fn first_frame(ws: &mut Ws, out: &mut Vec<Value>) -> bool {
    loop {
        match tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                out.push(serde_json::from_str(&t).unwrap());
                return true;
            }
            Ok(Some(Ok(Message::Close(c)))) => {
                out.push(json!({ "close": c.map(|f| (u16::from(f.code), f.reason.to_string())) }));
                return false;
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => {
                out.push(json!({ "error": e.to_string() }));
                return false;
            }
            Ok(None) => return false,
            Err(_) => {
                out.push(json!({ "timeout": "no first frame in 30 s" }));
                return false;
            }
        }
    }
}

async fn connect(host: &str, query: &str) -> Ws {
    Box::pin(tokio_tungstenite::connect_async(format!(
        "ws://{host}/voice?token={TOKEN}{query}"
    )))
    .await
    .unwrap()
    .0
}

/// A dictation: `ready`, then each chunk and the frames it brings, then `stop`.
async fn dictation(host: &str, query: &str, chunks: &[Vec<u8>]) -> Vec<Value> {
    let mut ws = connect(host, query).await;
    let mut frames = vec![];
    // A peer that closed early is a result, not a harness panic: stop
    // sending (tungstenite refuses with SendAfterClosing) and let the
    // recorded close reach the Node/Rust comparison.
    let mut open = first_frame(&mut ws, &mut frames).await;
    for c in chunks {
        if !open {
            return frames;
        }
        ws.send(Message::Binary(c.clone().into())).await.unwrap();
        open = frames_until_quiet(&mut ws, Duration::from_millis(800), &mut frames).await;
    }
    if open {
        ws.send(Message::Text(json!({ "type": "stop" }).to_string().into()))
            .await
            .unwrap();
        frames_until_quiet(&mut ws, Duration::from_secs(10), &mut frames).await;
    }
    frames
}

/// 16 kHz s16le: `ms` of a loud square wave, or of silence.
fn pcm(ms: usize, loud: bool) -> Vec<u8> {
    (0..ms * 16)
        .flat_map(|i| {
            let s: i16 = if loud && (i / 20) % 2 == 0 {
                9000
            } else if loud {
                -9000
            } else {
                0
            };
            s.to_le_bytes()
        })
        .collect()
}

/// Sends `msg` and records what follows. False once the peer closed: the
/// caller stops there instead of sending after the close.
async fn step(
    ws: &mut Ws,
    frames: &mut Vec<Value>,
    label: &str,
    msg: Message,
    quiet_ms: u64,
) -> bool {
    frames.push(json!({ "step": label }));
    ws.send(msg).await.unwrap();
    frames_until_quiet(ws, Duration::from_millis(quiet_ms), frames).await
}

/// A conversation: `ready`, a `say`, playback ended, a spoken turn, an
/// interrupt, then `stop`. An early close ends the trace without the later
/// steps, which `conversation_done` rejects.
async fn conversation(host: &str, query: &str) -> Vec<Value> {
    let mut ws = connect(host, query).await;
    let mut frames = vec![];
    if !first_frame(&mut ws, &mut frames).await {
        return frames;
    }
    if frames.first().is_some_and(|f| f["type"] != "ready") {
        frames_until_quiet(&mut ws, Duration::from_secs(5), &mut frames).await;
        return frames;
    }
    let text = |v: Value| Message::Text(v.to_string().into());
    let mut open = step(
        &mut ws,
        &mut frames,
        "say",
        text(json!({ "type": "say", "text": "Hello there. How are you?" })),
        1500,
    )
    .await;
    // A speaking engine ends the `say` with `speaking: false`. Under
    // full-gate load its audio frames can come more than the quiet window
    // apart, which put the next step marker inside the `say`; wait for the
    // end frame instead (both sides send it, so it is no extra assertion).
    if open && frames[0]["speak"] == true {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while open
            && !frames
                .iter()
                .any(|f| f["type"] == "speaking" && f["on"] == false)
            && tokio::time::Instant::now() < deadline
        {
            open = frames_until_quiet(&mut ws, Duration::from_millis(500), &mut frames).await;
        }
    }
    if !open {
        return frames;
    }
    if !step(
        &mut ws,
        &mut frames,
        "playback ended",
        text(json!({ "type": "playback", "state": "ended" })),
        500,
    )
    .await
    {
        return frames;
    }
    // Speech in 40 ms frames, then silence until the turn ends.
    for (i, chunk) in pcm(1200, true)
        .chunks(1280)
        .chain(pcm(1500, false).chunks(1280))
        .enumerate()
    {
        ws.send(Message::Binary(chunk.to_vec().into()))
            .await
            .unwrap();
        if i % 5 == 4 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    if !step(
        &mut ws,
        &mut frames,
        "spoken turn",
        text(json!({ "type": "expect_reply" })),
        2500,
    )
    .await
        || !step(
            &mut ws,
            &mut frames,
            "interrupt",
            text(json!({ "type": "interrupt" })),
            500,
        )
        .await
    {
        return frames;
    }
    step(
        &mut ws,
        &mut frames,
        "stop",
        text(json!({ "type": "stop" })),
        5000,
    )
    .await;
    frames
}

/// Install jobs, once each finished: timestamps masked.
async fn install(base: &str, body: Value) -> Value {
    let started = call(base, "POST", "/api/voice/engines/install", Some(body)).await;
    let mut jobs = Value::Null;
    for _ in 0..300 {
        let engines = call(base, "GET", "/api/voice/engines", None).await;
        jobs = engines["body"]["jobs"].clone();
        if jobs
            .as_array()
            .is_some_and(|j| j.iter().all(|x| x.get("finishedAt").is_some()))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut out = json!({ "started": started, "jobs": jobs });
    for key in ["startedAt", "finishedAt"] {
        if out["started"]["body"]["job"].get(key).is_some() {
            out["started"]["body"]["job"][key] = json!("<t>");
        }
        for j in out["jobs"].as_array_mut().into_iter().flatten() {
            if j.get(key).is_some() {
                j[key] = json!("<t>");
            }
        }
    }
    out
}

/// The rows an install left, then removed so the other backend starts the same.
async fn take_new_rows(pool: &PgPool) -> Vec<Value> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "DELETE FROM model_config WHERE name NOT IN ('parity stt','parity tts','live openai','live mistral','local fw','local kokoro')
         RETURNING name, provider, model_id, topic_roles::text, metadata::text",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out: Vec<Value> = rows
        .into_iter()
        .map(|(n, p, m, r, md)| {
            let j = |t: &str| serde_json::from_str::<Value>(t).unwrap();
            let mut md = j(&md);
            if md.get("capabilitiesDetectedAt").is_some() {
                md["capabilitiesDetectedAt"] = json!("<t>");
            }
            json!([n, p, m, j(&r), md])
        })
        .collect();
    out.sort_by_key(Value::to_string);
    out
}

/// The next sentence is synthesised while one is sent, so two speech
/// requests reach the provider in either order: those are compared as a
/// set, the realtime socket's frames in order.
fn prefetch_unordered(seen: Vec<Value>) -> Vec<Value> {
    let (mut http, socket): (Vec<_>, Vec<_>) =
        seen.into_iter().partition(|x| x.get("method").is_some());
    http.sort_by_key(Value::to_string);
    vec![json!({ "http": http, "socket": socket })]
}

fn uv_log(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    std::fs::write(path, "").unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

async fn run(fake_port: u16) {
    let (pg, url, pool) = common::start_pg().await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", fake_port))
        .await
        .unwrap();
    let fake = listener.local_addr().unwrap();
    let seen = fake_server(listener).await;
    seed(&pool, fake).await;
    let kokoro_dir = std::env::var("KOKORO_MODEL_DIR").unwrap();
    for f in ["kokoro-v1.0.onnx", "voices-v1.0.bin"] {
        std::fs::write(Path::new(&kokoro_dir).join(f), b"fake").unwrap();
    }
    let rust_log = std::path::PathBuf::from(std::env::var("FAKE_UV_LOG").unwrap());
    let node_log = rust_log.with_extension("node");
    let preload = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/speech-cloud-redirect.mjs")
        .canonicalize()
        .unwrap();
    let node_options = format!("--import={}", url::Url::from_file_path(&preload).unwrap());
    let env = |k: &str| std::env::var(k).unwrap();
    let (openai, mistral, kd) = (
        env("OCTIPUS_OPENAI_API_BASE"),
        env("OCTIPUS_MISTRAL_API_BASE"),
        kokoro_dir.clone(),
    );
    let (ok, mk, nl) = (
        env("OPENAI_API_KEY"),
        env("MISTRAL_API_KEY"),
        node_log.to_string_lossy().into_owned(),
    );
    let extra = [
        ("NODE_OPTIONS", node_options.as_str()),
        ("OCTIPUS_OPENAI_API_BASE", openai.as_str()),
        ("OCTIPUS_MISTRAL_API_BASE", mistral.as_str()),
        ("OPENAI_API_KEY", ok.as_str()),
        ("MISTRAL_API_KEY", mk.as_str()),
        ("KOKORO_MODEL_DIR", kd.as_str()),
        ("FAKE_UV_LOG", nl.as_str()),
    ];
    let node = common::Node::start_with(&url, None, &extra);
    let node_host = format!("127.0.0.1:{}", node.port);
    let (rust, _state) = rust_front(&pool, node.port).await;
    let rust_host = rust.to_string();
    drain(&seen);
    let mut diffs = vec![];
    let mut compare = |label: String, n: Value, r: Value, n_up: Vec<Value>, r_up: Vec<Value>| {
        eprintln!("{label}: {}", serde_json::to_string(&n).unwrap());
        if n != r {
            diffs.push(format!("{label}\n  node: {n:#}\n  rust: {r:#}"));
        } else if label.starts_with("dictation ") && !dictation_done(&n)
            || label.starts_with("conversation ") && !conversation_done(&n)
        {
            // Equal is not enough: both sides closing early, failing or
            // staying silent is a failure too.
            diffs.push(format!("{label} ended early on both sides\n  {n:#}"));
        }
        if n_up != r_up {
            diffs.push(format!(
                "{label} upstream\n  node: {n_up:#?}\n  rust: {r_up:#?}"
            ));
        }
    };

    // Live dictation: a WAV header first (split), PCM pieces, then stop.
    let mut wav = vec![];
    wav.extend_from_slice(b"RIFF\x24\x7d\x00\x00WAVEfmt ");
    wav.extend_from_slice(&[
        16, 0, 0, 0, 1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0, 0x7d, 0, 0, 2, 0, 16, 0,
    ]);
    wav.extend_from_slice(b"data\x00\x7d\x00\x00");
    let first = wav[..30].to_vec();
    let mut second = wav[30..].to_vec();
    second.extend(pcm(100, true));
    let chunks = [first, second, pcm(200, true), pcm(60, false)];
    for engine in ["live openai", "live mistral", "local fw"] {
        let q = format!("&engine={}&language=de", urlencode(engine));
        let n = dictation(&node_host, &q, &chunks).await;
        let n_up = drain(&seen);
        let r = dictation(&rust_host, &q, &chunks).await;
        let r_up = drain(&seen);
        compare(
            format!("dictation {engine}"),
            json!(n),
            json!(r),
            n_up,
            r_up,
        );
    }
    // Node drops PCM sent before its realtime socket is open (voice-ws.ts
    // `st.push` is set only after the async open); Rust keeps it. Rust only:
    // Node's result depends on that race.
    {
        let mut ws = connect(&rust_host, "&engine=live%20mistral").await;
        for c in &chunks {
            ws.send(Message::Binary(c.clone().into())).await.unwrap();
        }
        ws.send(Message::Text(json!({ "type": "stop" }).to_string().into()))
            .await
            .unwrap();
        let mut frames = vec![];
        frames_until_quiet(&mut ws, Duration::from_secs(10), &mut frames).await;
        let up = drain(&seen);
        let appended = up
            .iter()
            .filter(|f| f["frame"]["type"] == "input_audio.append")
            .count();
        assert_eq!(appended, 3, "{up:?}");
        assert!(
            frames.contains(
                &json!({ "type": "transcript", "text": "part1 part2 part3 ", "final": true })
            ),
            "{frames:?}"
        );
    }
    // A windowed local engine fills whole windows.
    let windows_in = [pcm(2500, true), pcm(1700, false)];
    let n = dictation(&node_host, "&engine=local%20fw", &windows_in).await;
    let r = dictation(&rust_host, "&engine=local%20fw", &windows_in).await;
    compare(
        "dictation local fw windows".into(),
        json!(n),
        json!(r),
        vec![],
        vec![],
    );
    compare(
        "uv command lines (dictation)".into(),
        json!(uv_log(&node_log)),
        json!(uv_log(&rust_log)),
        vec![],
        vec![],
    );

    // Local engines over HTTP.
    let wav16 = {
        let mut w = wav.clone();
        w.extend(pcm(500, true));
        B64.encode(w)
    };
    let requests: Vec<(&str, &str, Option<Value>)> = vec![
        (
            "POST",
            "/api/voice/transcribe",
            Some(json!({ "audio": wav16, "format": "wav", "model": "local fw" })),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(
                json!({ "text": "Guten Tag", "model": "local kokoro", "format": "wav", "speed": 1.25 }),
            ),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(
                json!({ "text": "Hi", "model": "local kokoro", "format": "wav", "voice": "bf_emma" }),
            ),
        ),
        (
            "POST",
            "/api/voice/speak",
            Some(json!({ "text": "Hi", "model": "local kokoro", "format": "mp3" })),
        ),
        ("GET", "/api/voice/voices?model=local%20kokoro", None),
        (
            "POST",
            "/api/voice/speak",
            Some(json!({ "text": "Stream me", "format": "pcm" })),
        ),
    ];
    for (method, path, body) in &requests {
        let n = call(&format!("http://{node_host}"), method, path, body.clone()).await;
        let n_up = drain(&seen);
        let r = call(&format!("http://{rust_host}"), method, path, body.clone()).await;
        let r_up = drain(&seen);
        compare(
            format!(
                "{method} {path} {}",
                body.as_ref()
                    .map_or(String::new(), |b| b["model"].to_string())
            ),
            n,
            r,
            n_up,
            r_up,
        );
    }
    compare(
        "uv command lines (http)".into(),
        json!(uv_log(&node_log)),
        json!(uv_log(&rust_log)),
        vec![],
        vec![],
    );

    // Conversations: the default (windowed) ears, live ears, no speech, refusals.
    for q in [
        format!("&mode=conversation&session={SESSION}&partials=0&silence=400"),
        format!("&mode=conversation&session={SESSION}&partials=0&engine=live%20openai"),
        format!("&mode=conversation&session={SESSION}&speak=0&partials=0&silence=400&audio=wav"),
        "&mode=conversation".to_owned(),
        "&mode=conversation&session=not-a-uuid".to_owned(),
    ] {
        let n = conversation(&node_host, &q).await;
        let n_up = drain(&seen);
        let r = conversation(&rust_host, &q).await;
        let r_up = drain(&seen);
        compare(
            format!("conversation {q}"),
            json!(n),
            json!(r),
            prefetch_unordered(n_up),
            prefetch_unordered(r_up),
        );
    }

    // Install jobs: Node's, its rows taken away, then Rust's.
    for body in [
        json!({ "engine": "fasterwhisper", "size": "base" }),
        json!({ "engine": "kokoro", "makePrimary": false }),
    ] {
        let n = install(&format!("http://{node_host}"), body.clone()).await;
        let n_rows = take_new_rows(&pool).await;
        let r = install(&format!("http://{rust_host}"), body.clone()).await;
        let r_rows = take_new_rows(&pool).await;
        compare(format!("install {body}"), n, r, vec![], vec![]);
        compare(
            format!("install {body} rows"),
            json!(n_rows),
            json!(r_rows),
            vec![],
            vec![],
        );
    }
    compare(
        "uv command lines (install)".into(),
        json!(uv_log(&node_log)),
        json!(uv_log(&rust_log)),
        vec![],
        vec![],
    );

    if !diffs.is_empty() {
        let node_text = node.log_text();
        let tail: String = node_text
            .lines()
            .filter(|l| l.contains("rror") || l.contains("voice") || l.contains("speech"))
            .collect::<Vec<_>>()
            .join("\n");
        eprintln!("node log:\n{}", &tail[tail.len().saturating_sub(8000)..]);
    }
    drop(node);
    octipus_api::stop_speech_workers().await;
    assert!(diffs.is_empty(), "{}", diffs.join("\n\n"));
    let usage: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT request_type, model_name, count(*) FROM cost_log GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    eprintln!("cost_log: {usage:?}");
    for (kind, model, n) in &usage {
        // The Rust-only early-PCM dictation adds one row.
        let extra = i64::from(kind == "transcription" && model == "live mistral");
        assert_eq!(
            (n - extra) % 2,
            0,
            "{kind} {model}: {n} rows, not the same from both backends"
        );
    }
    pool.close().await;
    drop(pg);
}

/// A dictation that ran to its end: a final transcript, then close 1000.
fn dictation_done(frames: &Value) -> bool {
    let frames = frames.as_array().map_or(&[][..], Vec::as_slice);
    frames.iter().any(|f| f["final"] == true)
        && frames.last() == Some(&json!({ "close": [1000, "done"] }))
}

/// A conversation that got an answer: a first typed frame (`ready` or the
/// refusal), and after `ready` the `stop` step was reached. A silent,
/// failed or early-closed socket yields neither.
fn conversation_done(frames: &Value) -> bool {
    let frames = frames.as_array().map_or(&[][..], Vec::as_slice);
    match frames.first().and_then(|f| f.get("type")) {
        Some(t) if t == "ready" => frames.contains(&json!({ "step": "stop" })),
        Some(_) => true,
        None => false,
    }
}

/// A `/voice` peer that accepts the socket and never sends; it holds the
/// socket until the client goes away.
async fn silent_peer() -> String {
    let app = axum::Router::new().route(
        "/voice",
        axum::routing::get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|mut socket| async move { while socket.recv().await.is_some() {} })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    host
}

/// A `/voice` peer that sends `ready`, reads `after` binary chunks, then
/// closes 1011 (`after == 0` closes instead of `ready`).
async fn closing_peer(after: usize) -> String {
    use axum::extract::ws::CloseFrame;
    let app = axum::Router::new().route(
        "/voice",
        axum::routing::get(move |ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                if after > 0 {
                    let ready = json!({ "type": "ready", "engine": "openai" }).to_string();
                    let _ = socket.send(AxMessage::Text(ready.into())).await;
                    let mut heard = 0;
                    while heard < after {
                        match socket.recv().await {
                            Some(Ok(AxMessage::Binary(_))) => heard += 1,
                            Some(Ok(_)) => {}
                            _ => return,
                        }
                    }
                }
                let _ = socket
                    .send(AxMessage::Close(Some(CloseFrame {
                        code: 1011,
                        reason: "upstream gone".into(),
                    })))
                    .await;
                // Answer the client's close reply, then drop.
                while let Some(Ok(m)) = socket.recv().await {
                    if matches!(m, AxMessage::Close(_)) {
                        break;
                    }
                }
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    host
}

/// Regression (a7a1ea88): a peer that closes before the dictation's last
/// chunk once failed the full gate with `SendAfterClosing` on the next
/// chunk. The close is now a recorded frame for the Node/Rust comparison.
#[tokio::test]
async fn dictation_records_an_early_close_instead_of_sending_after_it() {
    let chunks = [pcm(40, true), pcm(40, true), pcm(40, false)];
    let close = json!({ "close": [1011, "upstream gone"] });
    let ready = json!({ "type": "ready", "engine": "openai" });
    // Closed after the first chunk: no second chunk, no `stop`.
    let host = closing_peer(1).await;
    assert_eq!(
        dictation(&host, "", &chunks).await,
        vec![ready, close.clone()]
    );
    // Closed before `ready`: no chunk at all.
    let host = closing_peer(0).await;
    assert_eq!(dictation(&host, "", &chunks).await, vec![close]);
}

/// A close after the last chunk must also prevent the trailing `stop` send.
#[tokio::test]
async fn dictation_records_close_at_last_chunk_and_with_no_chunks() {
    let chunks = [pcm(40, true)];
    let close = json!({ "close": [1011, "upstream gone"] });
    let host = closing_peer(chunks.len()).await;
    let frames = tokio::time::timeout(Duration::from_secs(5), dictation(&host, "", &chunks))
        .await
        .unwrap();
    assert_eq!(
        frames,
        vec![
            json!({ "type": "ready", "engine": "openai" }),
            close.clone()
        ]
    );
    assert!(!dictation_done(&json!(frames)));

    let host = closing_peer(0).await;
    let frames = tokio::time::timeout(Duration::from_secs(5), dictation(&host, "", &[]))
        .await
        .unwrap();
    assert_eq!(frames, vec![close]);
    assert!(!dictation_done(&json!(frames)));
}

#[tokio::test]
async fn conversation_records_close_before_ready_without_sending_say() {
    let host = closing_peer(0).await;
    let frames = tokio::time::timeout(Duration::from_secs(5), conversation(&host, ""))
        .await
        .unwrap();
    assert_eq!(frames, vec![json!({ "close": [1011, "upstream gone"] })]);
}

/// Review finding (a7a1ea88): a silent peer gave `[{timeout}]` on both
/// sides, which compared equal and passed. Paused time makes the 30 s wait
/// instant; the trace must now fail `conversation_done`.
#[tokio::test(start_paused = true)]
async fn conversation_with_a_silent_peer_records_timeout_and_is_not_done() {
    let host = silent_peer().await;
    let frames = conversation(&host, "").await;
    assert_eq!(frames, vec![json!({ "timeout": "no first frame in 30 s" })]);
    assert!(!conversation_done(&json!(frames)));
}

/// A peer closing mid-conversation stops the steps there (no send after
/// the close) and the trace is not a finished conversation.
#[tokio::test]
async fn conversation_stops_at_an_early_close_after_ready() {
    // `closing_peer` closes on its first binary chunk: the spoken turn.
    let host = closing_peer(1).await;
    let frames = tokio::time::timeout(Duration::from_secs(30), conversation(&host, ""))
        .await
        .unwrap();
    assert_eq!(
        frames.last(),
        Some(&json!({ "close": [1011, "upstream gone"] }))
    );
    assert!(!frames.contains(&json!({ "step": "stop" })));
    assert!(!conversation_done(&json!(frames)));
}

#[test]
fn conversation_completion_needs_an_answer_and_after_ready_the_stop_step() {
    let ready = json!({ "type": "ready", "engine": "openai" });
    let stop = json!({ "step": "stop" });
    assert!(conversation_done(&json!([ready.clone(), stop.clone()])));
    assert!(conversation_done(
        &json!([{ "type": "error", "message": "no session" }])
    ));
    for incomplete in [
        Value::Null,
        json!([]),
        json!([{ "timeout": "no first frame in 30 s" }]),
        json!([{ "close": [1011, "upstream gone"] }]),
        json!([{ "error": "connection reset" }]),
        json!([ready.clone()]),
        json!([ready, { "step": "say" }, { "close": [1011, "upstream gone"] }]),
        json!([stop]),
    ] {
        assert!(
            !conversation_done(&incomplete),
            "accepted incomplete conversation: {incomplete}"
        );
    }
}

/// Matching early-close frames from both backends must not count as success.
#[test]
fn dictation_completion_rejects_missing_final_and_abnormal_or_missing_close() {
    let transcript = json!({ "type": "transcript", "text": "hello", "final": true });
    let done = json!({ "close": [1000, "done"] });
    assert!(dictation_done(&json!([transcript.clone(), done.clone()])));
    // Empty final text is valid: silence is still a completed dictation.
    assert!(dictation_done(&json!([
        { "type": "transcript", "text": "", "final": true },
        done.clone()
    ])));
    for incomplete in [
        Value::Null,
        json!({}),
        json!([]),
        json!([done.clone()]),
        json!([{ "type": "transcript", "text": "hello", "final": false }, done.clone()]),
        json!([transcript.clone()]),
        json!([transcript.clone(), { "close": [1011, "upstream gone"] }]),
        json!([transcript.clone(), { "close": [1000, ""] }]),
        json!([transcript.clone(), { "close": null }]),
        json!([done, transcript]),
    ] {
        assert!(
            !dictation_done(&incomplete),
            "accepted incomplete dictation: {incomplete}"
        );
    }
}

fn urlencode(s: &str) -> String {
    s.replace(' ', "%20")
}

#[test]
fn live_local_and_conversation_voice_answer_like_node() {
    if std::env::var_os("OCTIPUS_OPENAI_API_BASE").is_none() {
        let port = free_port();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let kokoro = dir.path().join("kokoro");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&kokoro).unwrap();
        let uv = bin.join("uv");
        std::fs::write(&uv, FAKE_UV).unwrap();
        std::fs::set_permissions(&uv, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let mut path = std::ffi::OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let base = format!("http://127.0.0.1:{port}");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("PATH", path)
            .env("OCTIPUS_OPENAI_API_BASE", &base)
            .env("OCTIPUS_MISTRAL_API_BASE", &base)
            .env("OPENAI_API_KEY", "sk-openai-parity")
            .env("MISTRAL_API_KEY", "mistral-parity")
            .env("KOKORO_MODEL_DIR", &kokoro)
            .env("FAKE_UV_LOG", dir.path().join("uv.log"))
            .env("OCTIPUS_LIVE_FAKE_PORT", port.to_string())
            .status()
            .unwrap();
        assert!(status.success(), "the child run failed: {status}");
        return;
    }
    let port: u16 = std::env::var("OCTIPUS_LIVE_FAKE_PORT")
        .unwrap()
        .parse()
        .unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run(port));
}
