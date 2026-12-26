//! The streamed-call pieces (media-bridge, endpointer, speech-text, reply,
//! media-wire, wav, session, assistant): fixed inputs, compared output for
//! output with Node's saved answers
//! (`tests/fixtures/node-answers/voice.json`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::assistant::{AssistantDeps, PhoneAssistant, TurnEvent, spoken_answer};
use super::media::{
    EndCallFilter, EndpointEvent, Endpointer, InboundDecoder, OutboundEncoder, SentenceChunker,
    Wire, WireEvent, parse_wav, unspoken,
};
use super::reply::ReplyPiece;

/// A deterministic, broadband test signal (no trigonometry in the input).
fn signal(n: usize, seed: i64, amp: i64) -> Vec<u8> {
    (0..i64::try_from(n).unwrap())
        .flat_map(|i| {
            let v = ((i * 7919 + seed * 104_729) % 20_000 - 10_000) * amp / 10_000;
            i16::try_from(v).unwrap().to_le_bytes()
        })
        .collect()
}

fn wav_file(channels: u16, rate: u32, format: u16, bits: u16, data: &[u8]) -> Vec<u8> {
    let mut w = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&format.to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * u32::from(channels) * u32::from(bits / 8)).to_le_bytes());
    w.extend_from_slice(&(channels * bits / 8).to_le_bytes());
    w.extend_from_slice(&bits.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
    w.extend_from_slice(data);
    w
}

#[test]
fn media_pieces_match_node() {
    let silence = vec![0u8; 32_000];
    let floats: Vec<u8> = [0.5f32, -1.5, 0.25, 1.0, -0.125, 0.0]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let input = json!({
        "decoder": (0..6).map(|k| B64.encode((0..160).map(|i| u8::try_from((i * 3 + k * 41) % 256).unwrap()).collect::<Vec<_>>())).collect::<Vec<_>>(),
        "encoder": [
            { "rate": 24_000, "chunks": [B64.encode(&signal(2001, 1, 9000)[..4001]), B64.encode(signal(333, 2, 12_000)), B64.encode(signal(4801, 3, 30_000))] },
            { "rate": 16_000, "chunks": [B64.encode(signal(1600, 4, 20_000)), B64.encode(signal(77, 5, 20_000))] },
            { "rate": 8000, "chunks": [B64.encode(signal(170, 6, 32_000))] },
            { "rate": 44_100, "chunks": [B64.encode(signal(10_000, 7, 25_000))] },
        ],
        "endpointer": {
            "silenceMs": 700, "bargeIn": true,
            "steps": [
                { "pcm": B64.encode(&silence) },
                { "pcm": B64.encode(signal(16_000, 8, 3000)) },
                { "pcm": B64.encode(signal(1000, 9, 0)) },
                { "pcm": B64.encode(&silence) },
                { "pcm": B64.encode(signal(800, 10, 3000)) },
                { "pcm": B64.encode(&silence) },
                { "speaking": true, "pcm": B64.encode(signal(3000, 11, 2000)) },
                { "pcm": B64.encode(signal(12_000, 12, 9000)) },
                { "pcm": B64.encode(&silence) },
            ],
        },
        "chunker": [
            ["Hello there. This is ", "the second sentence, e.g. this one. ", "```\ncode()\n```\nAfter code.\nSources: x"],
            ["Ok.", " Number 3. item and Dr. Who are here! Done?"],
            ["Intro line.\n", "```js\nlet x = 1;\n```\n", "After code, prose goes on.\n", "Quellen: a, b"],
            ["Short. ", "Another short one. Then a much longer sentence follows here; it goes on and on, with clauses, ", "and more words – until it ends.\n\nNew **para** with [a link](http://x.y) and `code`."],
            [&"word ".repeat(90)],
            ["Grüße aus München — schön, dass Sie anrufen. Ich höre zu… ", "Was kann ich tun? 😀 Sagen Sie es mir."],
        ],
        "endcall": [["Bye! [END", "_CALL]"], ["a [E"], ["x [END_CALL] y [END_CALL]"], ["[", "E", "N", "D", "_", "C", "A", "L", "L", "]", " tail"]],
        "wire": {
            "twilio": [
                { "event": "start", "start": { "callSid": "CA1", "streamSid": "MZ1" } },
                { "event": "start", "streamSid": "MZ2", "start": { "callSid": "CA1" } },
                { "event": "media", "media": { "payload": "AAA", "track": "inbound" } },
                { "event": "media", "media": { "payload": "AAA", "track": "outbound" } },
                { "event": "media", "media": {} },
                { "event": "mark", "mark": { "name": "reply-1" } },
                { "event": "stop" }, { "event": "connected" }, "not an object",
            ],
            "telnyx": [
                { "event": "start", "stream_id": "s1", "start": { "call_control_id": "v3:1" } },
                { "event": "media", "media": { "payload": "AAA" } },
                { "event": "mark", "mark": { "name": "m" } },
                { "event": "error", "payload": { "title": "Bad", "detail": "frame" } },
                { "event": "error" }, { "event": "dtmf" }, { "event": "stop" },
            ],
            "plivo": [
                { "event": "start", "start": { "callId": "u1", "streamId": "p1" } },
                { "event": "media", "media": { "payload": "AAA", "track": "inbound" } },
                { "event": "playedStream", "name": "reply-2" },
                { "event": "mark", "mark": { "name": "x" } }, { "event": "stop" },
            ],
        },
        "wav": [
            B64.encode(wav_file(1, 24_000, 1, 16, &signal(100, 13, 8000))),
            B64.encode(wav_file(2, 22_050, 1, 16, &signal(100, 14, 30_000))),
            B64.encode(wav_file(1, 16_000, 3, 32, &floats)),
            B64.encode(wav_file(1, 16_000, 1, 8, &[1, 2, 3])),
            B64.encode(b"RIFF....WAVEfake"),
            B64.encode(b"not a wav"),
        ],
        "unspoken": [
            ["It is sunny. Also windy.", "It is sunny."],
            ["It is sunny.", ""],
            ["It is sunny.", "it is SUNNY!"],
            ["First. Second. Third.", "First. Third."],
        ],
        "spoken": ["Yes, please!", "  OK. ", "Nein danke", "don't", "yes but first", "Go ahead.", "", "klar"],
    });
    let n = crate::saved::saved("voice", "media pieces");

    let mut dec = InboundDecoder::default();
    let decoder: Vec<_> = input["decoder"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| B64.encode(dec.push(&B64.decode(p.as_str().unwrap()).unwrap())))
        .collect();
    assert_eq!(json!(decoder), n["decoder"], "decoder");

    for (i, case) in input["encoder"].as_array().unwrap().iter().enumerate() {
        let mut e = OutboundEncoder::default();
        let rate = u32::try_from(case["rate"].as_u64().unwrap()).unwrap();
        let frames: Vec<_> = case["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| e.push(&B64.decode(c.as_str().unwrap()).unwrap(), rate))
            .map(|f| B64.encode(f))
            .collect();
        let flush = e.flush().map(|f| B64.encode(f));
        assert_eq!(
            json!({ "frames": frames, "flush": flush }),
            n["encoder"][i],
            "encoder case {i} ({rate} Hz)"
        );
    }

    let mut end = Endpointer::new(700, true);
    let endpointer: Vec<Value> = input["endpointer"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            if let Some(on) = s["speaking"].as_bool() {
                end.set_speaking(on);
            }
            let events = end.push(&B64.decode(s["pcm"].as_str().unwrap()).unwrap());
            json!(
                events
                    .iter()
                    .map(|e| match e {
                        EndpointEvent::SpeechStart => json!({ "type": "speech_start" }),
                        EndpointEvent::BargeIn => json!({ "type": "barge_in" }),
                        EndpointEvent::SpeechEnd(pcm) => json!({
                            "type": "speech_end", "len": pcm.len(),
                            "sum": pcm.iter().fold(0u32, |a, b| a.wrapping_add(u32::from(*b))),
                        }),
                    })
                    .collect::<Vec<_>>()
            )
        })
        .collect();
    assert_eq!(json!(endpointer), n["endpointer"], "endpointer");
    assert!(
        n["endpointer"].to_string().contains("barge_in"),
        "the script must exercise a barge-in: {}",
        n["endpointer"]
    );

    let chunker: Vec<Vec<String>> = input["chunker"]
        .as_array()
        .unwrap()
        .iter()
        .map(|deltas| {
            let mut c = SentenceChunker::default();
            let mut out: Vec<String> = deltas
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|d| c.push(d.as_str().unwrap()))
                .collect();
            out.extend(c.flush());
            out
        })
        .collect();
    assert_eq!(json!(chunker), n["chunker"], "chunker");

    let endcall: Vec<Value> = input["endcall"]
        .as_array()
        .unwrap()
        .iter()
        .map(|deltas| {
            let mut f = EndCallFilter::default();
            let mut parts: Vec<String> = deltas
                .as_array()
                .unwrap()
                .iter()
                .map(|d| f.push(d.as_str().unwrap()))
                .collect();
            parts.push(f.flush());
            json!({ "parts": parts, "endCall": f.end_call })
        })
        .collect();
    assert_eq!(json!(endcall), n["endcall"], "endcall");

    for (provider, frames) in input["wire"].as_object().unwrap() {
        let w = Wire::for_provider(provider).unwrap();
        let read: Vec<Value> = frames
            .as_array()
            .unwrap()
            .iter()
            .map(|f| match w.read(f) {
                WireEvent::Start { call_id, stream_id } => {
                    json!({ "type": "start", "callId": call_id, "streamId": stream_id })
                }
                WireEvent::Media(p) => json!({ "type": "media", "payload": p }),
                WireEvent::Mark(name) => json!({ "type": "mark", "name": name }),
                WireEvent::Stop => json!({ "type": "stop" }),
                WireEvent::Error(d) => json!({ "type": "error", "detail": d }),
                WireEvent::Other => json!({ "type": "other" }),
            })
            .collect();
        let rust = json!({
            "read": read, "audio": w.audio("S1", "QUJD"), "clear": w.clear("S1"), "mark": w.mark("S1", "reply-1"),
        });
        // Key order too: the frames go to the carrier as serialized text.
        assert_eq!(
            rust.to_string(),
            n["wire"][provider].to_string(),
            "wire {provider}"
        );
    }

    let wav: Vec<Value> = input["wav"]
        .as_array()
        .unwrap()
        .iter()
        .map(
            |x| match parse_wav(&B64.decode(x.as_str().unwrap()).unwrap()) {
                Ok((rate, pcm)) => json!({ "rate": rate, "pcm": B64.encode(pcm) }),
                Err(e) => json!({ "error": e }),
            },
        )
        .collect();
    assert_eq!(json!(wav), n["wav"], "wav");

    let un: Vec<Vec<String>> = input["unspoken"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| unspoken(p[0].as_str().unwrap(), p[1].as_str().unwrap()))
        .collect();
    assert_eq!(json!(un), n["unspoken"], "unspoken");

    let spoken: Vec<Value> = input["spoken"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| match spoken_answer(t.as_str().unwrap()) {
            Some(true) => json!("yes"),
            Some(false) => json!("no"),
            None => Value::Null,
        })
        .collect();
    assert_eq!(json!(spoken), n["spoken"], "spokenAnswer");
}

#[derive(Default)]
pub(super) struct FakeDeps {
    pub(super) script: Value,
    pub(super) log: Mutex<Vec<Value>>,
    pub(super) gates: Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    pub(super) assistant: OnceLock<std::sync::Weak<PhoneAssistant>>,
    /// Each of these answers (`permission p1 true`) fails once.
    pub(super) fails: Mutex<Vec<String>>,
    /// Holds every answer back while set.
    pub(super) hold: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

impl AssistantDeps for Arc<FakeDeps> {
    fn send(&self, text: String) -> BoxFuture<'static, Result<String, String>> {
        let me = Arc::clone(self);
        Box::pin(async move {
            me.log.lock().unwrap().push(json!(["send", text]));
            let script = me.script["turns"][&text].clone();
            let tick = || tokio::time::sleep(std::time::Duration::from_millis(5));
            tick().await;
            for step in script["events"].as_array().cloned().unwrap_or_default() {
                if let Some(id) = step["waitFor"].as_str() {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    me.gates.lock().unwrap().insert(id.to_owned(), tx);
                    let _ = rx.await;
                    continue;
                }
                if let Some(a) = me.assistant.get().and_then(std::sync::Weak::upgrade) {
                    a.on_event(&TurnEvent {
                        kind: step["type"].as_str().unwrap().to_owned(),
                        session_id: step["sessionId"].as_str().map(str::to_owned),
                        user_id: step["userId"].as_str().map(str::to_owned),
                        payload: step["payload"].clone(),
                    });
                }
                tick().await;
            }
            if let Some(f) = script["fail"].as_str() {
                return Err(f.to_owned());
            }
            Ok(script["response"].as_str().unwrap_or_default().to_owned())
        })
    }

    fn answer_permission(&self, id: String, allow: bool) -> BoxFuture<'static, Result<(), String>> {
        self.log
            .lock()
            .unwrap()
            .push(json!(["permission", id, allow]));
        let mut fails = self.fails.lock().unwrap();
        if let Some(i) = fails.iter().position(|f| *f == format!("{id} {allow}")) {
            fails.remove(i);
            return Box::pin(async { Err("not saved".to_owned()) });
        }
        if let Some(hold) = self.hold.lock().unwrap().clone() {
            return Box::pin(async move {
                drop(hold.acquire().await);
                Ok(())
            });
        }
        if let Some(g) = self.gates.lock().unwrap().remove(&id) {
            let _ = g.send(());
        }
        Box::pin(async { Ok(()) })
    }

    fn answer_approval(
        &self,
        id: String,
        approve: bool,
        said: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        self.log
            .lock()
            .unwrap()
            .push(json!(["approval", id, approve, said]));
        if let Some(g) = self.gates.lock().unwrap().remove(&id) {
            let _ = g.send(());
        }
        Box::pin(async { Ok(()) })
    }
}

async fn rust_assistant(input: &Value) -> Value {
    let deps = Arc::new(FakeDeps {
        script: input.clone(),
        ..FakeDeps::default()
    });
    let a = PhoneAssistant::new(
        "c1".into(),
        "u1".into(),
        "s1".into(),
        input["language"].as_str().map(str::to_owned),
        Arc::new(Arc::clone(&deps)),
    );
    deps.assistant.set(Arc::downgrade(&a)).ok();
    let mut replies = vec![];
    for said in input["said"].as_array().unwrap() {
        a.heard(said.as_str().unwrap(), a.answers(Instant::now()));
        let mut rx = a.reply();
        let mut parts = String::new();
        while let Some(p) = rx.recv().await {
            match p {
                ReplyPiece::Delta(d) => parts.push_str(&d),
                ReplyPiece::Question { id, what, how } => {
                    parts.extend([what.as_str(), " ", how]);
                    a.told(&id, Instant::now());
                    a.finished(&id);
                }
                ReplyPiece::Done { .. } => break,
                ReplyPiece::Failed(e) => {
                    parts.push_str("FAILED:");
                    parts.push_str(&e);
                    break;
                }
            }
        }
        replies.push(parts);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    a.close().await;
    let log = deps.log.lock().unwrap().clone();
    json!({ "replies": replies, "log": log })
}

fn delta(agent: &str, iteration: u32, text: &str, spoken: bool) -> Value {
    json!({ "type": "chat.delta", "sessionId": "s1", "userId": "u1",
        "payload": { "agentId": agent, "iteration": iteration, "delta": text, "spoken": spoken } })
}

#[tokio::test]
async fn phone_assistant_matches_node() {
    let input = json!({
        "language": "en",
        "said": [
            "What's the weather?",
            "Delete the old files",
            "yes please",
            "Book a table",
            "maybe later, first tell me the time",
            "And the date?",
            "Ship it",
        ],
        "turns": {
            "What's the weather?": {
                "events": [
                    delta("root", 0, "It is ", true),
                    delta("worker", 0, "worker noise", true),
                    delta("root", 0, "sunny.", true),
                    delta("root", 0, "not spoken", false),
                    { "type": "chat.delta", "sessionId": "other", "payload": { "delta": "other session", "spoken": true } },
                    delta("root", 1, "Anything else?", true),
                ],
                "response": "It is sunny. Anything else? Also windy today.",
            },
            "Delete the old files": {
                "events": [
                    delta("root", 0, "Let me check.", true),
                    { "type": "permission.request", "sessionId": "s1", "userId": "u1", "payload": { "requestId": "p1", "toolName": "delete__old-files" } },
                    { "waitFor": "p1" },
                    delta("root", 1, "Deleted them.", true),
                ],
                "response": "Let me check. Deleted them.",
            },
            "Book a table": {
                "events": [
                    { "type": "agent.approval_required", "sessionId": "s1", "payload": { "requestId": "a1", "summary": "Book for two at eight?" } },
                    { "waitFor": "a1" },
                ],
                "response": "Booking cancelled.",
            },
            "maybe later, first tell me the time": { "events": [delta("root", 0, "It is noon.", true)], "response": "It is noon." },
            "And the date?": { "events": [], "response": "It is the eleventh." },
            "Ship it": {
                "events": [
                    { "type": "permission.request", "sessionId": "s1", "payload": { "requestId": "p2", "action": "deploy" } },
                    { "type": "permission.resolved", "sessionId": "s1", "payload": { "requestId": "p9" } },
                ],
                "fail": "agent crashed",
            },
        },
    });
    let n = crate::saved::saved("voice", "phone assistant");
    let r = rust_assistant(&input).await;
    assert_eq!(r, n, "\nrust: {r:#}\nnode: {n:#}");
    // The script reached every branch: a refused approval, an open
    // question refused at close, a failed turn.
    let log = n["log"].to_string();
    assert!(
        log.contains(r#"["approval","a1",false,"maybe later, first tell me the time"]"#),
        "{log}"
    );
    assert!(log.contains(r#"["permission","p2",false]"#), "{log}");
}

/// Exercise lifecycle transitions without concurrent event delivery:
/// each injected event finishes before the next utterance or close.
///
/// Eight cases have an answer of Rust's own (`rust`): Node took what the
/// caller said as the answer to a question that was raised but never read out
/// to them. Here only a question that was read out can be answered; until
/// then a yes or no sends nothing, and the question is asked.
#[tokio::test]
async fn phone_assistant_lifecycle_boundaries_match_node() {
    let permission = json!({ "type": "permission.request", "sessionId": "s1", "userId": "u1", "payload": { "requestId": "p1", "toolName": "shell__run" } });
    let approval = json!({ "type": "agent.approval_required", "sessionId": "s1", "userId": "u1", "payload": { "requestId": "a1", "question": "Proceed?" } });
    let mut cases = vec![];
    for (event, kind, id) in [
        (&permission, "permission", "p1"),
        (&approval, "approval", "a1"),
    ] {
        let line = if kind == "permission" {
            "I need your permission to use shell run. Say yes to allow it, or no."
        } else {
            "Proceed? Say yes or no."
        };
        let refused = if kind == "permission" {
            json!([kind, id, false])
        } else {
            json!([kind, id, false, ""])
        };
        for (said, yes, fresh) in [
            ("YES, please!", true, false),
            ("Nein danke.", false, false),
            ("yes but check first", false, true),
        ] {
            let answer = if kind == "permission" {
                json!([kind, id, yes])
            } else {
                json!([kind, id, yes, said])
            };
            let mut log = vec![answer];
            if fresh {
                log.push(json!(["send", said]));
            }
            cases.push(json!({
                "name": format!("{kind}: {said}"),
                "steps": [{ "event": event }, { "heard": said, "reply": true }],
                "expected": { "log": log, "replies": [""] },
                "rust": {
                    "log": if fresh { json!([["send", said], refused]) } else { json!([refused]) },
                    "replies": [line],
                },
            }));
        }
        let answer = if kind == "permission" {
            json!([kind, id, false])
        } else {
            json!([kind, id, false, ""])
        };
        cases.push(json!({
            "name": format!("{kind}: close twice refuses once"),
            "steps": [{ "event": event }, { "close": true }, { "close": true }],
            "expected": { "log": [answer], "replies": [] },
        }));
        let resolved = if kind == "permission" {
            "permission.resolved"
        } else {
            "approval.resolved"
        };
        cases.push(json!({
            "name": format!("{kind}: resolved elsewhere"),
            "steps": [
                { "event": event },
                { "event": { "type": resolved, "sessionId": "s1", "payload": { "requestId": id } } },
                { "heard": "yes", "reply": true },
            ],
            "expected": { "log": [["send", "yes"]], "replies": [""] },
        }));
    }
    for (field, foreign) in [("sessionId", "s2"), ("userId", "u2")] {
        let mut event = permission.clone();
        event[field] = json!(foreign);
        cases.push(json!({
            "name": format!("ignore foreign {field}"),
            "steps": [{ "event": event }, { "heard": "yes", "reply": true }],
            "expected": { "log": [["send", "yes"]], "replies": [""] },
        }));
    }
    cases.extend([
        json!({
            "name": "missing request id cannot open question",
            "steps": [
                { "event": { "type": "permission.request", "sessionId": "s1", "payload": {} } },
                { "heard": "yes", "reply": true },
            ],
            "expected": { "log": [["send", "yes"]], "replies": [""] },
        }),
        json!({
            "name": "wrong resolution id leaves question open",
            "steps": [
                { "event": permission },
                { "event": { "type": "permission.resolved", "sessionId": "s1", "payload": { "requestId": "p2" } } },
                { "heard": "yes", "reply": true },
            ],
            "expected": { "log": [["permission", "p1", true]], "replies": [""] },
            "rust": {
                "log": [["permission", "p1", false]],
                "replies": ["I need your permission to use shell run. Say yes to allow it, or no."],
            },
        }),
        json!({
            "name": "blank utterance cannot approve",
            "steps": [{ "event": permission }, { "heard": "   ", "reply": true }],
            "expected": { "log": [["permission", "p1", false]], "replies": [""] },
            // Never approved either way; Rust asks what was not asked yet.
            "rust": {
                "log": [["permission", "p1", false]],
                "replies": ["I need your permission to use shell run. Say yes to allow it, or no."],
            },
        }),
        json!({
            "name": "utterances coalesce before reply",
            "steps": [{ "heard": "Hello" }, { "heard": "world", "reply": true }],
            "expected": { "log": [["send", "Hello world"]], "replies": [""] },
        }),
        json!({
            "name": "closed assistant ignores questions and utterances",
            "steps": [
                { "close": true }, { "event": permission },
                { "heard": "yes", "reply": true }, { "close": true },
            ],
            "expected": { "log": [], "replies": [""] },
            // Node left the turn waiting for ever; nobody can answer it now.
            "rust": { "log": [["permission", "p1", false]], "replies": [""] },
        }),
    ]);
    let reference = crate::saved::saved("voice", "phone assistant lifecycle");
    for (index, case) in cases.iter().enumerate() {
        let deps = Arc::new(FakeDeps::default());
        let a = PhoneAssistant::new(
            "c1".into(),
            "u1".into(),
            "s1".into(),
            None,
            Arc::new(Arc::clone(&deps)),
        );
        let mut replies = vec![];
        for step in case["steps"].as_array().unwrap() {
            if let Some(event) = step.get("event") {
                a.on_event(&TurnEvent {
                    kind: event["type"].as_str().unwrap().into(),
                    session_id: event["sessionId"].as_str().map(str::to_owned),
                    user_id: event["userId"].as_str().map(str::to_owned),
                    payload: event["payload"].clone(),
                });
            }
            if let Some(said) = step["heard"].as_str() {
                a.heard(said, a.answers(Instant::now()));
            }
            if step["reply"] == true {
                let mut rx = a.reply();
                let mut text = String::new();
                while let Some(piece) = rx.recv().await {
                    match piece {
                        ReplyPiece::Delta(part) => text.push_str(&part),
                        ReplyPiece::Question { what, how, .. } => {
                            text.extend([what.as_str(), " ", how]);
                        }
                        ReplyPiece::Done { end_call } => {
                            assert!(!end_call);
                            break;
                        }
                        ReplyPiece::Failed(error) => panic!("{}: {error}", case["name"]),
                    }
                }
                replies.push(text);
            }
            if step["close"] == true {
                a.close().await;
            }
        }
        a.close().await;
        let expected = case.get("rust").unwrap_or(&case["expected"]);
        logged(&deps, expected["log"].as_array().unwrap().len()).await;
        let result = json!({ "log": deps.log.lock().unwrap().clone(), "replies": replies });
        assert_eq!(
            reference["cases"][index], case["expected"],
            "Node: {}",
            case["name"]
        );
        assert_eq!(&result, expected, "Rust: {}", case["name"]);
    }
}

/// Waits until the assistant asked its host for `n` things.
pub(super) async fn logged(deps: &FakeDeps, n: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while deps.log.lock().unwrap().len() < n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the assistant did not get there");
}

async fn said(a: &Arc<PhoneAssistant>, words: &str) -> String {
    a.heard(words, a.answers(Instant::now()));
    heard(a, a.reply()).await
}

/// The reply, played to its end.
async fn heard(
    a: &PhoneAssistant,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ReplyPiece>,
) -> String {
    let mut text = String::new();
    while let Some(piece) = rx.recv().await {
        match piece {
            ReplyPiece::Delta(part) => text.push_str(&part),
            ReplyPiece::Question { id, what, how } => {
                text.extend([what.as_str(), " ", how]);
                a.told(&id, Instant::now());
                a.finished(&id);
            }
            ReplyPiece::Done { .. } => break,
            ReplyPiece::Failed(error) => panic!("{error}"),
        }
    }
    text
}

/// Two questions at once: each is put to the caller, one after the other, and
/// each answer goes to the one that was asked. After the call every open one
/// and every later one is refused.
#[tokio::test]
async fn the_caller_answers_one_question_after_the_other() {
    let deps = Arc::new(FakeDeps {
        script: json!({ "turns": { "Tidy up": { "events": [{ "waitFor": "end" }], "response": "Tidied." } } }),
        ..FakeDeps::default()
    });
    let a = PhoneAssistant::new(
        "c1".into(),
        "u1".into(),
        "s1".into(),
        Some("en".into()),
        Arc::new(Arc::clone(&deps)),
    );
    let event = |kind: &str, payload: Value| {
        a.on_event(&TurnEvent {
            kind: kind.into(),
            session_id: Some("s1".into()),
            user_id: Some("u1".into()),
            payload,
        });
    };
    let asks = |id: &str, tool: &str| {
        event(
            "permission.request",
            json!({ "requestId": id, "toolName": tool }),
        );
    };
    a.heard("Tidy up", None);
    let first = a.reply();
    logged(&deps, 1).await;
    asks("p1", "delete");
    asks("p2", "archive");
    asks("p3", "compress");
    let first = heard(&a, first).await;
    assert!(
        first.contains("delete") && !first.contains("archive"),
        "{first}"
    );
    let second = said(&a, "yes").await;
    assert!(second.contains("archive"), "{second}");
    // Answered in the app meanwhile: not asked any more.
    event("permission.resolved", json!({ "requestId": "p3" }));
    asks("p4", "upload");
    let third = said(&a, "no").await;
    assert!(third.contains("upload"), "{third}");
    a.close().await;
    asks("p5", "publish");
    event(
        "agent.approval_required",
        json!({ "requestId": "a1", "question": "Go on?" }),
    );
    logged(&deps, 6).await;
    let mut log = deps.log.lock().unwrap().clone();
    log[4..].sort_by_key(ToString::to_string);
    assert_eq!(
        json!(log),
        json!([
            ["send", "Tidy up"],
            ["permission", "p1", true],
            ["permission", "p2", false],
            ["permission", "p4", false],
            ["approval", "a1", false, ""],
            ["permission", "p5", false],
        ])
    );
}

/// One assistant on the line, its host and a way to raise permission questions.
struct Line {
    a: Arc<PhoneAssistant>,
    deps: Arc<FakeDeps>,
}

impl Line {
    fn new(script: Value) -> Self {
        let deps = Arc::new(FakeDeps {
            script,
            ..FakeDeps::default()
        });
        let a = PhoneAssistant::new(
            "c1".into(),
            "u1".into(),
            "s1".into(),
            Some("en".into()),
            Arc::new(Arc::clone(&deps)),
        );
        deps.assistant.set(Arc::downgrade(&a)).ok();
        Self { a, deps }
    }

    fn event(&self, kind: &str, payload: Value) {
        self.a.on_event(&TurnEvent {
            kind: kind.into(),
            session_id: Some("s1".into()),
            user_id: Some("u1".into()),
            payload,
        });
    }

    fn asks(&self, id: &str) {
        self.event(
            "permission.request",
            json!({ "requestId": id, "toolName": id }),
        );
    }

    fn log(&self) -> Value {
        json!(self.deps.log.lock().unwrap().clone())
    }
}

/// An utterance that began before the caller was told what is asked is not its
/// answer, nor is one that was meant for another question.
#[tokio::test(start_paused = true)]
async fn only_what_is_said_after_a_question_was_told_answers_it() {
    let line = Line::new(json!({}));
    let before = Instant::now();
    line.asks("p1");
    assert_eq!(line.a.answers(before), None);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    line.a.told("p1", Instant::now());
    assert_eq!(line.a.answers(before), None);
    line.a.heard("yes", line.a.answers(before));
    assert!(heard(&line.a, line.a.reply()).await.contains("p1"));
    assert_eq!(line.log(), json!([]));
    // Said to p1, which is answered in the app before it is understood.
    let answers = line.a.answers(Instant::now());
    assert_eq!(answers.as_deref(), Some("p1"));
    line.asks("p3");
    line.event("permission.resolved", json!({ "requestId": "p1" }));
    line.a.heard("yes", answers);
    assert!(heard(&line.a, line.a.reply()).await.contains("p3"));
    assert_eq!(line.log(), json!([]));
    said(&line.a, "yes").await;
    assert_eq!(line.log(), json!([["permission", "p3", true]]));
}

/// A line that was cut off is read out again; only that reading counts then.
#[tokio::test(start_paused = true)]
async fn a_question_cut_off_before_it_is_out_was_not_asked() {
    let line = Line::new(json!({}));
    line.asks("p1");
    let soon = Instant::now() + std::time::Duration::from_millis(80);
    line.a.told("p1", soon);
    line.a.cut_off();
    assert_eq!(line.a.answers(soon), None);
    line.a.told("p1", Instant::now());
    assert_eq!(line.a.answers(soon).as_deref(), Some("p1"));
    line.a.cut_off();
    assert_eq!(line.a.answers(soon), None);
    // Played to its end, it stays asked.
    line.a.told("p1", Instant::now());
    line.a.finished("p1");
    line.a.cut_off();
    assert_eq!(line.a.answers(soon).as_deref(), Some("p1"));
}

/// A question that is asked again waits for its new reading.
#[tokio::test]
async fn a_question_asked_again_is_not_answered_before_it_is_out() {
    let line = Line::new(json!({}));
    // Its first reading broke off halfway: the rest could not be spoken.
    line.asks("p1");
    line.a.told("p1", Instant::now());
    let mut again = line.a.reply();
    while !matches!(again.recv().await, Some(ReplyPiece::Question { .. })) {}
    assert_eq!(line.a.answers(Instant::now()), None);
    // Read out, but the caller had spoken before that.
    said_early(&line, "p1").await;
    assert_eq!(line.a.answers(Instant::now()), None);
    assert_eq!(line.log(), json!([]));
}

/// "yes", begun before the finished line of `id`, up to its next reading.
async fn said_early(line: &Line, id: &str) {
    line.a.told(id, Instant::now());
    line.a.finished(id);
    line.a.heard("yes", None);
    let mut rx = line.a.reply();
    while !matches!(rx.recv().await, Some(ReplyPiece::Question { .. })) {}
}

/// The caller answers into the line and goes on before that is understood.
#[tokio::test]
async fn an_answer_in_two_parts_is_one_answer() {
    let line = Line::new(json!({}));
    line.asks("p1");
    line.a.told("p1", Instant::now());
    line.a.heard("yes", line.a.answers(Instant::now()));
    line.a.cut_off();
    line.a.heard("please", line.a.answers(Instant::now()));
    heard(&line.a, line.a.reply()).await;
    assert_eq!(line.log(), json!([["permission", "p1", true]]));
}

/// A yes to a question that was answered in the app meanwhile is no message.
#[tokio::test]
async fn a_yes_to_a_question_that_is_over_sends_nothing() {
    let line = Line::new(json!({}));
    line.asks("p1");
    heard(&line.a, line.a.reply()).await;
    let answers = line.a.answers(Instant::now());
    line.event("permission.resolved", json!({ "requestId": "p1" }));
    line.a.heard("yes", answers.clone());
    heard(&line.a, line.a.reply()).await;
    assert_eq!(line.log(), json!([]));
    // More than that is one, and so is a yes to the agent's own words.
    line.a.heard("yes and tell me the time", answers);
    heard(&line.a, line.a.reply()).await;
    said(&line.a, "yes").await;
    assert_eq!(
        line.log(),
        json!([["send", "yes and tell me the time"], ["send", "yes"]])
    );
}

/// A yes that cannot be saved refuses the question and says so. A refusal
/// that cannot be saved either is tried again.
#[tokio::test]
async fn an_answer_that_cannot_be_saved_does_not_leave_the_turn_waiting() {
    let line = Line::new(json!({}));
    line.deps.fails.lock().unwrap().extend([
        "p1 true".to_owned(),
        "p2 true".into(),
        "p2 false".into(),
    ]);
    line.asks("p1");
    said(&line.a, "hello").await;
    let told = said(&line.a, "yes").await;
    assert!(told.contains("couldn't save your answer"), "{told}");
    line.asks("p2");
    heard(&line.a, line.a.reply()).await;
    said(&line.a, "yes").await;
    line.a.close().await;
    assert_eq!(
        line.log(),
        json!([
            ["send", "hello"],
            ["permission", "p1", true],
            ["permission", "p1", false],
            ["permission", "p2", true],
            ["permission", "p2", false],
            ["permission", "p2", false],
        ])
    );
}

/// A secret and a form need more than a yes or no: refused at once, never put
/// as a yes-or-no question, and the caller is told.
#[tokio::test]
async fn what_a_voice_cannot_answer_is_refused_and_told() {
    let line = Line::new(json!({}));
    line.event(
        "agent.approval_required",
        json!({ "requestId": "a1", "question": "Which key?", "secret": { "name": "KEY" } }),
    );
    line.event(
        "permission.request",
        json!({ "requestId": "p1", "toolName": "AskUserQuestion", "toolId": "cli-native:AskUserQuestion" }),
    );
    assert!(line.a.owes());
    let told = heard(&line.a, line.a.reply()).await;
    assert!(told.contains("can't take on the phone"), "{told}");
    assert!(
        !told.contains("yes") && !told.contains("Which key"),
        "{told}"
    );
    logged(&line.deps, 2).await;
    assert_eq!(
        line.log(),
        json!([["approval", "a1", false, ""], ["permission", "p1", false]])
    );
    assert!(!line.a.owes());
}

/// The summary is part of what is approved, so the caller hears it first.
#[tokio::test]
async fn an_approval_is_read_out_with_its_summary() {
    let line = Line::new(json!({}));
    line.event(
        "agent.approval_required",
        json!({ "requestId": "a1", "summary": "Mail Tom the offer", "question": "Shall I go ahead?",
            "options": ["Yes", "No"], "kind": "gate" }),
    );
    let told = heard(&line.a, line.a.reply()).await;
    let (summary, question) = (
        told.find("Mail Tom the offer."),
        told.find("Shall I go ahead?"),
    );
    assert!(summary.is_some() && summary < question, "{told}");
    assert_eq!(line.log(), json!([]));
}

/// A question that is not read out in full is not put to the caller at all.
#[tokio::test]
async fn an_approval_that_does_not_fit_a_call_is_refused_and_told() {
    for mut asked in [
        json!({ "question": "```sh\nrm -r build\n```" }),
        json!({ "question": "Run this?\n```sh\nrm -r build\n```" }),
        json!({ "question": "Run it?", "summary": "`rm -r build/*`" }),
        json!({ "question": "Run the plan?", "summary": "Clean up. ".repeat(80) }),
        json!({ "question": "Go on?", "options": ["Rework", "Abort", "Continue"] }),
        json!({ "question": "Which one?", "options": ["Left", "Right"] }),
        json!({ "question": "What is it called?", "kind": "question" }),
    ] {
        asked["requestId"] = json!("a1");
        let line = Line::new(json!({}));
        line.event("agent.approval_required", asked);
        let told = heard(&line.a, line.a.reply()).await;
        assert!(told.contains("can't take on the phone"), "{told}");
        assert!(!told.contains("yes"), "{told}");
        logged(&line.deps, 1).await;
        assert_eq!(line.log(), json!([["approval", "a1", false, ""]]));
    }
}

/// The caller hangs up while their answer is being saved: what they said
/// starts no new turn.
#[tokio::test]
async fn nothing_starts_after_the_call_ended() {
    let line = Line::new(json!({}));
    line.asks("p1");
    heard(&line.a, line.a.reply()).await;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *line.deps.hold.lock().unwrap() = Some(Arc::clone(&hold));
    line.a
        .heard("first tell me the time", line.a.answers(Instant::now()));
    let reply = line.a.reply();
    logged(&line.deps, 1).await;
    line.a.close().await;
    hold.add_permits(1);
    assert_eq!(heard(&line.a, reply).await, "");
    assert_eq!(line.log(), json!([["permission", "p1", false]]));
}

/// Report codec work for a fixed 30-second call without a wall-clock assertion:
/// scheduling load must not turn a correctness gate into a flaky benchmark.
#[test]
fn benchmark_voice_media_encoder_thirty_seconds() {
    let pcm = signal(24_000 * 30, 42, 9000);
    let started = std::time::Instant::now();
    let mut encoder = OutboundEncoder::default();
    let mut frames = vec![];
    for chunk in pcm.chunks(960) {
        frames.extend(encoder.push(chunk, 24_000));
    }
    frames.extend(encoder.flush());
    let elapsed = started.elapsed();
    assert_eq!(frames.len(), 1500, "30 seconds of 20 ms frames");
    assert!(frames.iter().all(|frame| frame.len() == 160));
    assert!(encoder.flush().is_none(), "flush cannot duplicate audio");
    eprintln!("voice media encoder: 30s PCM, 1500 frames, elapsed={elapsed:?}");
    std::hint::black_box(frames);
}
