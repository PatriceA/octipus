//! Differential tests of the streamed-call pieces: the same inputs through
//! Node's modules (media-bridge, endpointer, speech-text, reply,
//! media-wire, wav, session, assistant — run with the repo's `tsx`) and
//! through the Rust port, compared output for output.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::assistant::{AssistantDeps, PhoneAssistant, TurnEvent, spoken_answer};
use super::media::{
    EndCallFilter, EndpointEvent, Endpointer, InboundDecoder, OutboundEncoder, SentenceChunker,
    Wire, WireEvent, parse_wav, unspoken,
};
use super::reply::ReplyPiece;

/// The frozen Node reference (conformance/scripts/node-reference.sh): env
/// `OCTIPUS_NODE_REFERENCE` or `<repo>/conformance/node-reference`.
pub(super) fn node_reference() -> PathBuf {
    std::env::var_os("OCTIPUS_NODE_REFERENCE").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../conformance/node-reference"),
        PathBuf::from,
    )
}

/// Run `script` (an ES module) with Node's `tsx`, `input` on stdin; its stdout as JSON.
pub(super) fn node(script: &str, input: &Value) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("parity.mts");
    std::fs::write(&file, script).unwrap();
    let root = node_reference().canonicalize().unwrap();
    let mut child = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(&file)
        .arg(&root)
        .current_dir(&root)
        .env("LOG_LEVEL", "silent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "node failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let last = text
        .lines()
        .rev()
        .find(|l| l.starts_with('{'))
        .unwrap_or("{}");
    serde_json::from_str(last).unwrap()
}

const PIECES: &str = r"
const root = process.argv[2];
const mb = await import(`${root}/src/voice/telephony/media-bridge.ts`);
const st = await import(`${root}/src/shared/speech-text.ts`);
const rp = await import(`${root}/src/voice/telephony/reply.ts`);
const ep = await import(`${root}/src/voice/endpointer.ts`);
const mw = await import(`${root}/src/voice/telephony/media-wire.ts`);
const wav = await import(`${root}/src/voice/wav.ts`);
const se = await import(`${root}/src/voice/session.ts`);
const as = await import(`${root}/src/voice/telephony/assistant.ts`);
let raw = '';
for await (const c of process.stdin) raw += c;
const input = JSON.parse(raw);
const b64 = (u) => Buffer.from(u).toString('base64');
const from = (s) => Uint8Array.from(Buffer.from(s, 'base64'));
const sum = (u) => u.reduce((a, b) => (a + b) >>> 0, 0);
const out = {};
const dec = new mb.TelephonyInboundDecoder();
out.decoder = input.decoder.map((p) => b64(dec.push(p)));
out.encoder = input.encoder.map((c) => {
  const e = new mb.TelephonyOutboundEncoder();
  const frames = c.chunks.flatMap((x) => e.push(from(x), c.rate).map(b64));
  return { frames, flush: (() => { const f = e.flush(); return f ? b64(f) : null; })() };
});
const end = new ep.Endpointer({ silenceMs: input.endpointer.silenceMs, bargeIn: input.endpointer.bargeIn });
out.endpointer = input.endpointer.steps.map((s) => {
  if (s.speaking !== undefined) end.setSpeaking(s.speaking);
  return end.push(from(s.pcm)).map((e) => e.type === 'speech_end' ? { type: e.type, len: e.pcm.length, sum: sum(e.pcm) } : { type: e.type });
});
out.chunker = input.chunker.map((deltas) => {
  const c = new st.SentenceChunker();
  return [...deltas.flatMap((d) => c.push(d)), ...c.flush()];
});
out.endcall = input.endcall.map((deltas) => {
  const f = new rp.EndCallFilter();
  const parts = deltas.map((d) => f.push(d));
  parts.push(f.flush());
  return { parts, endCall: f.endCall };
});
out.wire = Object.fromEntries(Object.entries(input.wire).map(([p, frames]) => {
  const w = mw.mediaWireFor(p);
  return [p, { read: frames.map((f) => w.read(f)), audio: w.audio('S1', 'QUJD'), clear: w.clear('S1'), mark: w.mark('S1', 'reply-1') }];
}));
out.wav = input.wav.map((x) => { try { const r = wav.parseWav(from(x)); return { rate: r.sampleRate, pcm: b64(r.pcm) }; } catch (e) { return { error: e.message }; } });
out.unspoken = input.unspoken.map(([f, s]) => se.unspoken(f, s));
out.spoken = input.spoken.map((t) => as.spokenAnswer(t));
console.log(JSON.stringify(out));
";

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
    let n = node(PIECES, &input);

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

/// One call's assistant, scripted the same way in both: the replies it
/// speaks, the turns it sends, the questions it answers.
const ASSISTANT: &str = r"
const root = process.argv[2];
const as = await import(`${root}/src/voice/telephony/assistant.ts`);
let raw = '';
for await (const c of process.stdin) raw += c;
const input = JSON.parse(raw);
const log = [];
let handler = null;
const tick = () => new Promise((r) => setTimeout(r, 5));
const gates = {};
const deps = {
  send: async (text) => {
    log.push(['send', text]);
    const script = input.turns[text] ?? { events: [], response: '' };
    await tick();
    for (const step of script.events) {
      if (step.waitFor) { await new Promise((r) => { gates[step.waitFor] = r; }); continue; }
      handler(step);
      await tick();
    }
    if (script.fail) throw new Error(script.fail);
    return { response: script.response };
  },
  subscribe: (h) => { handler = h; return () => { handler = () => {}; }; },
  answerPermission: async (id, allow) => { log.push(['permission', id, allow]); gates[id]?.(); },
  answerApproval: async (id, approve, said) => { log.push(['approval', id, approve, said]); gates[id]?.(); },
};
const a = new as.PhoneAssistant({ callId: 'c1', userId: 'u1', sessionId: 's1', language: input.language }, deps);
const replies = [];
for (const said of input.said) {
  a.heard(said);
  const parts = [];
  try {
    for await (const d of a.reply(new AbortController().signal)) parts.push(d);
  } catch (e) { parts.push(`FAILED:${e.message}`); }
  replies.push(parts.join(''));
  await tick();
}
await a.close();
console.log(JSON.stringify({ replies, log }));
";

#[derive(Default)]
struct FakeDeps {
    script: Value,
    log: Mutex<Vec<Value>>,
    gates: Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    assistant: OnceLock<std::sync::Weak<PhoneAssistant>>,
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
        a.heard(said.as_str().unwrap());
        let mut rx = a.reply();
        let mut parts = String::new();
        while let Some(p) = rx.recv().await {
            match p {
                ReplyPiece::Delta(d) => parts.push_str(&d),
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
    let n = node(ASSISTANT, &input);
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
const ASSISTANT_LIFECYCLE: &str = r"
const root = process.argv[2];
const { PhoneAssistant } = await import(`${root}/src/voice/telephony/assistant.ts`);
let raw = '';
for await (const c of process.stdin) raw += c;
const output = [];
for (const test of JSON.parse(raw)) {
  const log = [];
  let handler = () => {};
  const a = new PhoneAssistant({ callId: 'c1', userId: 'u1', sessionId: 's1' }, {
    send: async (text) => { log.push(['send', text]); return { response: '' }; },
    subscribe: (h) => { handler = h; return () => { handler = () => {}; }; },
    answerPermission: async (id, yes) => { log.push(['permission', id, yes]); },
    answerApproval: async (id, yes, said) => { log.push(['approval', id, yes, said]); },
  });
  const replies = [];
  for (const step of test.steps) {
    if (step.event) handler(step.event);
    if (step.heard !== undefined) a.heard(step.heard);
    if (step.reply) {
      let text = '';
      for await (const part of a.reply(new AbortController().signal)) text += part;
      replies.push(text);
    }
    if (step.close) await a.close();
  }
  await a.close();
  output.push({ log, replies });
}
console.log(JSON.stringify({ cases: output }));
";

#[tokio::test]
async fn phone_assistant_lifecycle_boundaries_match_node() {
    let permission = json!({ "type": "permission.request", "sessionId": "s1", "userId": "u1", "payload": { "requestId": "p1", "toolName": "shell__run" } });
    let approval = json!({ "type": "agent.approval_required", "sessionId": "s1", "userId": "u1", "payload": { "requestId": "a1", "question": "Proceed?" } });
    let mut cases = vec![];
    for (event, kind, id) in [
        (&permission, "permission", "p1"),
        (&approval, "approval", "a1"),
    ] {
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
        }),
        json!({
            "name": "blank utterance cannot approve",
            "steps": [{ "event": permission }, { "heard": "   ", "reply": true }],
            "expected": { "log": [["permission", "p1", false]], "replies": [""] },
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
        }),
    ]);
    let reference = node(ASSISTANT_LIFECYCLE, &json!(cases));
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
                a.heard(said);
            }
            if step["reply"] == true {
                let mut rx = a.reply();
                let mut text = String::new();
                while let Some(piece) = rx.recv().await {
                    match piece {
                        ReplyPiece::Delta(part) => text.push_str(&part),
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
        let result = json!({ "log": deps.log.lock().unwrap().clone(), "replies": replies });
        assert_eq!(
            reference["cases"][index], case["expected"],
            "Node: {}",
            case["name"]
        );
        assert_eq!(result, case["expected"], "Rust: {}", case["name"]);
    }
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
