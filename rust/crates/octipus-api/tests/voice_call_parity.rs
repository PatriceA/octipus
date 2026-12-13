//! Telnyx calls and streamed (media-bridge) calls against Node: the same
//! database, the same fake speech/chat server and the same fake Telnyx Call
//! Control API, the same signed webhooks and carrier media frames to Node's
//! backend and to the Rust front with `voice` dark. Compared per step: the
//! webhook replies, every Call Control command, every speech/chat request,
//! the frames sent back on the media socket (audio bytes, marks, close),
//! the calls list and the cost rows.
//!
//! Node hardcodes `https://api.telnyx.com/v2`; a preload
//! (`telnyx-fetch-redirect.mjs`) sends its requests to the fake. The Rust
//! front reads `OCTIPUS_TELNYX_API_BASE`, so the test re-runs itself in a
//! child process with that variable set (no `unsafe` `set_var`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::format_push_string,
    clippy::format_collect
)]

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

const ADMIN: &str = "33333333-3333-4333-8333-333333333333";
const TOKEN: &str = "voice-call-parity";
const MASTER_KEY: &str = "test-only-master-key-0123456789abcdef0123456789abcdef";
const PUBLIC: &str = "https://octipus.example";
const TEST: &str = "telnyx_and_media_calls_answer_like_node";

type Seen = Arc<Mutex<Vec<Value>>>;

/// Reserves a port for the child's fake Telnyx server until the parent drops
/// it. The socket is bound with `SO_REUSEPORT` and never listens: the kernel
/// hands the port to no `:0` bind and refuses any other bind without that
/// option, while the child's own `SO_REUSEPORT` listener ([`bind_reserved`])
/// can still take it. A plain free-port probe left a gap until the child bound
/// it after starting Postgres, and a parallel test won it (`AddrInUse`).
fn reserve_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseport(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

/// The child's listener on the port the parent holds with [`reserve_port`].
fn bind_reserved(port: u16) -> tokio::net::TcpListener {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseport(true).unwrap();
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .unwrap();
    socket.listen(1024).unwrap()
}

/// The size of each multipart file field.
fn file_len(content_type: &str, body: &[u8]) -> usize {
    let boundary = content_type.split("boundary=").nth(1).unwrap_or_default();
    let text = String::from_utf8_lossy(body);
    text.split(&format!("--{boundary}"))
        .filter(|p| p.contains("filename="))
        .filter_map(|p| p.split_once("\r\n\r\n").map(|(_, v)| v.len()))
        .sum()
}

/// A 24 kHz mono WAV whose samples follow from the text: the same text, the same audio.
fn wav_for(text: &str) -> Vec<u8> {
    let seed: i64 = text.bytes().map(i64::from).sum();
    let samples: Vec<u8> = (0..7200i64)
        .flat_map(|i| {
            let v = ((i * 7919 + seed * 104_729) % 20_000 - 10_000) * 8000 / 10_000;
            i16::try_from(v).unwrap().to_le_bytes()
        })
        .collect();
    let mut w = b"RIFF".to_vec();
    w.extend_from_slice(&(36 + u32::try_from(samples.len()).unwrap()).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&24_000u32.to_le_bytes());
    w.extend_from_slice(&48_000u32.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&u32::try_from(samples.len()).unwrap().to_le_bytes());
    w.extend_from_slice(&samples);
    w
}

fn sse(content: &str) -> String {
    let chunk = |delta: Value, finish: Value| {
        json!({ "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "phone-model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] })
    };
    let chars: Vec<char> = content.chars().collect();
    let mut frames: Vec<Value> = chars
        .chunks(7)
        .map(|p| {
            chunk(
                json!({ "content": p.iter().collect::<String>() }),
                Value::Null,
            )
        })
        .collect();
    frames.push(chunk(json!({}), json!("stop")));
    let mut out: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    let usage = json!({ "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "phone-model",
        "choices": [], "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 } });
    out += &format!("data: {usage}\n\ndata: [DONE]\n\n");
    out
}

/// The fake speech/chat server and the fake Telnyx Call Control API, on one port.
fn fake_server(listener: tokio::net::TcpListener) -> Seen {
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
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let path = uri.path().to_owned();
                let json_reply = |v: Value| {
                    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
                };
                let mut shown = parsed.clone();
                let res: Response = match (method.as_str(), path.as_str()) {
                    ("POST", "/v1/audio/transcriptions") => {
                        let len = file_len(&ct, &body);
                        shown = json!({ "file": len });
                        let text = if len < 50_000 { "What is the weather?" } else { "Thanks, bye" };
                        json_reply(json!({ "text": text, "language": "en", "duration": 1.0 }))
                    }
                    ("POST", "/v1/audio/speech") => {
                        let said = parsed["input"].as_str().unwrap_or_default().to_owned();
                        if parsed["response_format"] == "wav" {
                            ([(header::CONTENT_TYPE, "audio/wav")], wav_for(&said)).into_response()
                        } else {
                            ([(header::CONTENT_TYPE, "audio/mpeg")], format!("AUDIO:{said}"))
                                .into_response()
                        }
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
                            "It is **sunny** today. Anything else?"
                        };
                        shown = json!({
                            "model": parsed["model"], "stream": parsed["stream"] == Value::Bool(true),
                            "messages": parsed["messages"].as_array().map(|m| m.iter().map(|x| json!({ "role": x["role"], "content": x["content"] })).collect::<Vec<_>>()),
                        });
                        if parsed["stream"] == Value::Bool(true) {
                            ([(header::CONTENT_TYPE, "text/event-stream")], sse(content)).into_response()
                        } else {
                            json_reply(json!({
                                "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "phone-model",
                                "choices": [{ "index": 0, "finish_reason": "stop", "message": { "role": "assistant", "content": content } }],
                                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 },
                            }))
                        }
                    }
                    ("POST", p) if p.starts_with("/v2/calls/") => {
                        json_reply(json!({ "data": { "result": "ok" } }))
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                rec.lock()
                    .unwrap()
                    .push(json!({ "method": method.as_str(), "path": path, "body": shown }));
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

async fn seed(pool: &PgPool, fake: SocketAddr, streaming: bool) {
    sqlx::query("DELETE FROM settings WHERE category = 'test'")
        .execute(pool)
        .await
        .unwrap();
    for (key, value, kind) in [
        ("modules.enabled", r#"["voice"]"#, "json"),
        ("voice.telephonyProvider", "telnyx", "string"),
        ("voice.inboundPolicy", "open", "string"),
        ("voice.publicUrl", PUBLIC, "string"),
        (
            "voice.streaming",
            if streaming { "true" } else { "false" },
            "boolean",
        ),
        // Another language per run: the Rust process keeps its stock clips
        // (greeting, re-prompts) across both runs, a fresh Node does not.
        (
            "voice.language",
            if streaming { "de" } else { "en" },
            "string",
        ),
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
    if streaming {
        return; // the rest is in place from the first run
    }
    sqlx::query("INSERT INTO users (id, username, is_admin, is_active) VALUES ($1::uuid, 'voice-call-parity', true, true)")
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
        "userId": ADMIN, "username": "voice-call-parity", "isAdmin": true,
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
    sqlx::query(
        "INSERT INTO topics_config (topic, temperature, max_tokens) VALUES ('everyday', 0.2, 64)",
    )
    .execute(pool)
    .await
    .unwrap();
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
        let topic = roles.as_object().unwrap().keys().next().unwrap().clone();
        let (endpoint, key, metadata) = if speech.is_null() {
            (
                format!("http://{fake}"),
                Some("phone_model_key"),
                json!({ "customProvider": { "auth": { "type": "bearer" } } }),
            )
        } else {
            (
                format!("http://{fake}/v1"),
                None,
                json!({ "speech": speech }),
            )
        };
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, topics, topic_roles, metadata, is_enabled, api_key_ref)
             VALUES ($1, 'custom-openai', $2, $3, ARRAY[$4], $5::jsonb, $6::jsonb, true, $7)",
        )
        .bind(name)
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

async fn rust_front(pool: &PgPool, node_port: u16) -> SocketAddr {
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
    let app = router(state);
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
    addr
}

fn normalize(text: &str) -> String {
    let clip = regex::Regex::new(r"/webhook/audio/[0-9a-f]{32}").unwrap();
    let token = regex::Regex::new(r"token=[0-9a-f]{32}").unwrap();
    token
        .replace_all(
            &clip.replace_all(text, "/webhook/audio/CLIP"),
            "token=TOKEN",
        )
        .into_owned()
}

/// What one step caused upstream: Call Control commands in order, speech
/// and chat requests as a sorted set (stock lines are made concurrently).
fn upstream(seen: &Seen) -> Value {
    let all = drain(seen);
    let (telnyx, mut speech): (Vec<Value>, Vec<Value>) = all
        .into_iter()
        .map(|v| serde_json::from_str::<Value>(&normalize(&v.to_string())).unwrap())
        // Node's capability probe (`checkHealth`) runs on its own clock, and
        // the probe is not the call flow's: left out.
        .filter(|v| v["path"] != "/v2/phone_numbers")
        .partition(|v| v["path"].as_str().unwrap().starts_with("/v2/"));
    speech.sort_by_key(Value::to_string);
    json!({ "telnyx": telnyx, "speech": speech })
}

struct Signer(Ed25519KeyPair);

impl Signer {
    fn new() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        Self(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
    }

    fn public(&self) -> String {
        B64.encode(self.0.public_key().as_ref())
    }

    async fn post(&self, base: &str, body: &Value, valid: bool) -> Value {
        let raw = body.to_string();
        let ts = chrono::Utc::now().timestamp().to_string();
        let mut sig = B64.encode(self.0.sign(format!("{ts}|{raw}").as_bytes()).as_ref());
        if !valid {
            sig = B64.encode([7u8; 64]);
        }
        let res = reqwest::Client::new()
            .post(format!("{base}/api/voice/webhook/telnyx"))
            .header("content-type", "application/json")
            .header("telnyx-timestamp", ts)
            .header("telnyx-signature-ed25519", sig)
            .body(raw)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        let ct = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        json!({ "status": status, "contentType": ct, "body": res.text().await.unwrap() })
    }
}

fn webhook(kind: &str, call: &str, extra: Value) -> Value {
    let mut payload = json!({ "call_control_id": call, "from": "+49111", "to": "+4969000", "direction": "incoming" });
    for (k, v) in extra.as_object().unwrap() {
        payload[k] = v.clone();
    }
    json!({ "data": { "event_type": kind, "payload": payload } })
}

fn state(after: &str) -> String {
    B64.encode(format!("octipus:{after}"))
}

/// The turn-based Telnyx call: answer, greet, two turns, the farewell's hangup.
async fn telnyx_call(base: &str, signer: &Signer, seen: &Seen) -> Vec<Value> {
    let call = "v3:turns";
    let steps = [
        webhook("call.initiated", call, json!({})),
        webhook("call.initiated", call, json!({})),
        webhook("call.answered", call, json!({})),
        webhook(
            "call.transcription",
            call,
            json!({ "transcription_data": { "transcript": "What is the", "is_final": false } }),
        ),
        webhook(
            "call.transcription",
            call,
            json!({ "transcription_data": { "transcript": " What is the weather? ", "is_final": true } }),
        ),
        webhook(
            "call.playback.ended",
            call,
            json!({ "client_state": state("listen") }),
        ),
        webhook(
            "call.transcription",
            call,
            json!({ "transcription_data": { "transcript": "Thanks, bye", "is_final": true } }),
        ),
        webhook(
            "call.playback.ended",
            call,
            json!({ "client_state": state("hangup") }),
        ),
        webhook(
            "call.hangup",
            call,
            json!({ "hangup_cause": "normal_clearing" }),
        ),
        // A call this process does not know: hung up.
        webhook(
            "call.transcription",
            "v3:unknown",
            json!({ "transcription_data": { "transcript": "hello", "is_final": true } }),
        ),
        webhook(
            "call.initiated",
            "v3:busy",
            json!({ "direction": "outgoing" }),
        ),
    ];
    let mut out = vec![];
    for step in &steps {
        let reply = signer.post(base, step, true).await;
        out.push(json!({ "step": step["data"]["event_type"], "reply": reply, "upstream": upstream(seen) }));
    }
    // A forged signature is refused and causes nothing.
    let reply = signer.post(base, &steps[0], false).await;
    out.push(json!({ "step": "forged", "reply": reply, "upstream": upstream(seen) }));
    out
}

/// One carrier frame of 20 ms: silence, or a loud pattern the endpointer hears.
fn media(loud: bool) -> Message {
    let bytes: Vec<u8> = (0..160)
        .map(|i| match (loud, i % 2) {
            (false, _) => 0xff,
            (true, 0) => 0x10,
            (true, _) => 0x90,
        })
        .collect();
    Message::Text(
        json!({ "event": "media", "media": { "track": "inbound", "payload": B64.encode(bytes) } })
            .to_string()
            .into(),
    )
}

/// What came back on the socket, with runs of audio folded to their size and bytes.
#[derive(Default)]
struct Heard {
    frames: Vec<Value>,
    audio: Vec<u8>,
    runs: usize,
}

impl Heard {
    fn fold(&mut self) {
        if self.runs > 0 {
            let sum = self
                .audio
                .iter()
                .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(*b)));
            self.frames.push(
                json!({ "audio": { "frames": self.runs, "bytes": self.audio.len(), "hash": sum } }),
            );
            self.audio.clear();
            self.runs = 0;
        }
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Read until a mark (echoed back, as the carrier does once it played) or the close.
async fn listen(ws: &mut Ws, heard: &mut Heard) -> bool {
    loop {
        let Ok(Some(msg)) = tokio::time::timeout(Duration::from_mins(1), ws.next()).await else {
            heard.fold();
            heard.frames.push(json!({ "timeout": true }));
            return false;
        };
        match msg {
            Ok(Message::Text(t)) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["event"] == "media" {
                    heard
                        .audio
                        .extend(B64.decode(v["media"]["payload"].as_str().unwrap()).unwrap());
                    heard.runs += 1;
                    continue;
                }
                heard.fold();
                heard.frames.push(v.clone());
                if v["event"] == "mark" {
                    ws.send(Message::Text(v.to_string().into())).await.unwrap();
                    return true;
                }
            }
            Ok(Message::Close(c)) => {
                heard.fold();
                heard
                    .frames
                    .push(json!({ "close": c.map(|f| (u16::from(f.code), f.reason.to_string())) }));
                return false;
            }
            Ok(_) => {}
            Err(e) => {
                heard.fold();
                heard.frames.push(json!({ "error": e.to_string() }));
                return false;
            }
        }
    }
}

async fn say(ws: &mut Ws, speech_frames: usize) {
    for _ in 0..25 {
        ws.send(media(false)).await.unwrap();
    }
    for _ in 0..speech_frames {
        ws.send(media(true)).await.unwrap();
    }
    for _ in 0..50 {
        ws.send(media(false)).await.unwrap();
    }
}

/// The streamed Telnyx call: greeting, then the media socket with two turns.
async fn streamed_call(base: &str, signer: &Signer, seen: &Seen) -> Vec<Value> {
    let call = "v3:stream";
    let mut out = vec![];
    let mut stream_url = String::new();
    for step in [
        webhook("call.initiated", call, json!({})),
        webhook("call.answered", call, json!({})),
        webhook(
            "call.playback.ended",
            call,
            json!({ "client_state": state("stream") }),
        ),
    ] {
        let reply = signer.post(base, &step, true).await;
        let all = drain(seen);
        if let Some(url) = all.iter().find_map(|v| v["body"]["stream_url"].as_str()) {
            url.clone_into(&mut stream_url);
        }
        seen.lock().unwrap().extend(all);
        out.push(json!({ "step": step["data"]["event_type"], "reply": reply, "upstream": upstream(seen) }));
    }
    let token = stream_url.split("token=").nth(1).unwrap_or_default();
    let host = base.trim_start_matches("http://");
    // A wrong token is refused.
    let (mut bad, _) =
        tokio_tungstenite::connect_async(format!("ws://{host}/voice/media/telnyx?token=nope"))
            .await
            .unwrap();
    let mut refused = Heard::default();
    listen(&mut bad, &mut refused).await;
    out.push(json!({ "step": "bad token", "frames": refused.frames }));

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{host}/voice/media/telnyx?token={token}"))
            .await
            .unwrap();
    ws.send(Message::Text(
        json!({ "event": "connected", "version": "1.0.0" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    // Media before `start` belongs to no call.
    ws.send(media(true)).await.unwrap();
    ws.send(Message::Text(
        json!({ "event": "start", "stream_id": "st-1", "start": { "call_control_id": call } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut heard = Heard::default();
    say(&mut ws, 30).await;
    let first = listen(&mut ws, &mut heard).await;
    out.push(json!({ "step": "turn 1", "frames": std::mem::take(&mut heard.frames), "upstream": upstream(seen) }));
    assert!(first, "first reply never reached its mark: {out:#?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    say(&mut ws, 75).await;
    while listen(&mut ws, &mut heard).await {}
    out.push(json!({ "step": "turn 2", "frames": heard.frames, "upstream": upstream(seen) }));
    // The carrier reports the end of the call.
    let reply = signer
        .post(
            base,
            &webhook(
                "call.hangup",
                call,
                json!({ "hangup_cause": "normal_clearing" }),
            ),
            true,
        )
        .await;
    out.push(json!({ "step": "call.hangup", "reply": reply, "upstream": upstream(seen) }));
    out
}

/// `GET /api/voice/calls`, without the ids and times.
async fn calls(base: &str, streaming: bool) -> Value {
    let res: Value = reqwest::Client::new()
        .get(format!("{base}/api/voice/calls"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut list: Vec<Value> = res["calls"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        // The Rust process still holds the first run's call.
        .filter(|c| c["streaming"] == Value::Bool(streaming))
        .map(|c| {
            json!({ "status": c["status"], "direction": c["direction"], "provider": c["provider"],
                "streaming": c["streaming"], "turns": c["turns"], "from": c["from"], "id": c["id"].as_str().map(|i| i.split('-').next().unwrap_or_default().to_owned()) })
        })
        .collect();
    list.sort_by_key(Value::to_string);
    json!(list)
}

async fn run(fake_port: u16) {
    let listener = bind_reserved(fake_port);
    let (pg, url, pool) = common::start_pg().await;
    let fake = listener.local_addr().unwrap();
    let seen = fake_server(listener);
    let signer = Signer::new();
    let preload = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/telnyx-fetch-redirect.mjs")
        .canonicalize()
        .unwrap();
    let node_options = format!("--import={}", url::Url::from_file_path(&preload).unwrap());
    let telnyx_base = std::env::var("OCTIPUS_TELNYX_API_BASE").unwrap();
    let extra = [
        ("NODE_OPTIONS", node_options.as_str()),
        ("OCTIPUS_TELNYX_API_BASE", telnyx_base.as_str()),
    ];
    let mut diffs = vec![];
    for streaming in [false, true] {
        seed(&pool, fake, streaming).await;
        let node = common::Node::start_with(&url, None, &extra);
        let node_base = format!("http://127.0.0.1:{}", node.port);
        if !streaming {
            for (name, value) in [
                ("telnyx_api_key", "KEY-parity".to_owned()),
                ("telnyx_connection_id", "conn-parity".to_owned()),
                ("telnyx_public_key", signer.public()),
                ("phone_model_key", "sk-parity".to_owned()),
            ] {
                let r = reqwest::Client::new()
                    .post(format!("{node_base}/api/vault"))
                    .bearer_auth(TOKEN)
                    .json(&json!({ "name": name, "value": value, "credentialType": "api_key", "systemLevel": true }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
            }
        }
        let rust = format!("http://{}", rust_front(&pool, node.port).await);
        drain(&seen);
        let (n, r) = if streaming {
            let n = streamed_call(&node_base, &signer, &seen).await;
            let r = streamed_call(&rust, &signer, &seen).await;
            (n, r)
        } else {
            let n = telnyx_call(&node_base, &signer, &seen).await;
            let r = telnyx_call(&rust, &signer, &seen).await;
            (n, r)
        };
        eprintln!(
            "node (streaming {streaming}): {}",
            serde_json::to_string_pretty(&n).unwrap()
        );
        for (i, (a, b)) in n.iter().zip(&r).enumerate() {
            if a != b {
                diffs.push(format!(
                    "streaming {streaming}, step {i}\n  node: {a:#}\n  rust: {b:#}"
                ));
            }
        }
        if n.len() != r.len() {
            diffs.push(format!("step counts {} vs {}", n.len(), r.len()));
        }
        let (nc, rc) = (
            calls(&node_base, streaming).await,
            calls(&rust, streaming).await,
        );
        if nc != rc {
            diffs.push(format!("calls\n  node: {nc:#}\n  rust: {rc:#}"));
        }
        if !diffs.is_empty() {
            let log = node.log_text();
            let tail: String = log
                .lines()
                .filter(|l| l.contains("rror") || l.contains("phone") || l.contains("media"))
                .collect::<Vec<_>>()
                .join("\n");
            eprintln!("node log:\n{}", &tail[tail.len().saturating_sub(8000)..]);
        }
        drop(node);
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n\n"));
    let usage: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT request_type, model_name, count(*) FROM cost_log GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    eprintln!("cost_log: {usage:?}");
    assert!(!usage.is_empty());
    for (kind, model, n) in &usage {
        assert_eq!(
            n % 2,
            0,
            "{kind} {model}: {n} rows, not the same from both backends"
        );
    }
    pool.close().await;
    drop(pg);
}

#[test]
fn telnyx_and_media_calls_answer_like_node() {
    if std::env::var_os("OCTIPUS_TELNYX_API_BASE").is_none() {
        // Held until the child exits; see `reserve_port`.
        let (_reservation, port) = reserve_port();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(
                "OCTIPUS_TELNYX_API_BASE",
                format!("http://127.0.0.1:{port}/v2"),
            )
            .env("OCTIPUS_TELNYX_FAKE_PORT", port.to_string())
            .status()
            .unwrap();
        assert!(status.success(), "the child run failed: {status}");
        return;
    }
    let port: u16 = std::env::var("OCTIPUS_TELNYX_FAKE_PORT")
        .unwrap()
        .parse()
        .unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run(port));
}

/// While the parent holds the reservation, a competing bind of the fake's
/// port fails and the kernel never hands it out for `:0`; the child's
/// listener still binds it and serves.
#[test]
fn reserved_fake_port_refuses_competing_binds() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (reservation, port) = reserve_port();
            let err = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
            for _ in 0..2000 {
                let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                assert_ne!(other.local_addr().unwrap().port(), port);
            }
            let listener = bind_reserved(port);
            let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            accept.await.unwrap();
            drop(reservation);
        });
}

/// Neither a wildcard listener nor `SO_REUSEADDR` alone may steal the port.
#[test]
fn reserved_fake_port_refuses_wildcard_and_reuseaddr_binds() {
    let (_reservation, port) = reserve_port();
    let wildcard = std::net::TcpListener::bind(("0.0.0.0", port)).unwrap_err();
    assert_eq!(wildcard.kind(), std::io::ErrorKind::AddrInUse);

    let competitor = tokio::net::TcpSocket::new_v4().unwrap();
    competitor.set_reuseaddr(true).unwrap();
    let error = competitor
        .bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}

/// A reservation cannot accept traffic; a bound child keeps ownership after
/// the parent exits, and closing the last socket releases the port.
#[tokio::test]
async fn reserved_fake_port_is_released_only_after_last_socket_drops() {
    let (reservation, port) = reserve_port();
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(address),
    )
    .await
    .expect("connecting to a non-listening reservation must not hang")
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);

    let listener = bind_reserved(port);
    drop(reservation);
    let error = std::net::TcpListener::bind(address).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    drop(listener);

    // No accepted connections here: no TIME_WAIT to obscure socket ownership.
    let replacement = std::net::TcpListener::bind(address).unwrap();
    assert_eq!(replacement.local_addr().unwrap(), address);
}

/// The child listener carries real traffic after the parent releases its
/// non-listening socket; `SO_REUSEPORT` must not strand connections there.
#[tokio::test]
async fn reserved_fake_listener_serves_after_parent_reservation_drops() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (reservation, port) = reserve_port();
    let listener = bind_reserved(port);
    drop(reservation);

    tokio::time::timeout(Duration::from_secs(5), async {
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ping");
            stream.write_all(b"pong").await.unwrap();
        };
        let client = async {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            stream.write_all(b"ping").await.unwrap();
            let mut reply = [0; 4];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"pong");
        };
        tokio::join!(server, client);
    })
    .await
    .expect("the child listener must serve after the parent socket closes");
}
