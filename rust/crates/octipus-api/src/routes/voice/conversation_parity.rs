//! Differential test of the conversation socket's reply side: the same chat
//! events and client controls through Node's `VoiceSession`
//! (src/voice/session.ts, run with the repo's `tsx`) and through
//! [`Conversation`], compared frame for frame along with what each asked to
//! be spoken.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::assistant::TurnEvent;
use super::conversation::{Conversation, ConversationDeps, Ears, Options};
use super::engines::SpeechStream;
use super::media_parity::node;

const SESSION: &str = r"
const root = process.argv[2];
const { VoiceSession } = await import(`${root}/src/voice/session.ts`);
let raw = '';
for await (const c of process.stdin) raw += c;
const input = JSON.parse(raw);
const out = [];
let handler = null;
const tick = () => new Promise((r) => setTimeout(r, 40));
const deps = {
  resolveStt: async () => ({ name: 'fake', engine: { dispose: async () => {} } }),
  transcribe: async () => 'unused',
  speak: async (text) => {
    out.push({ speak: text });
    if (text.includes('FAIL')) throw new Error('synthesis refused');
    return {
      model: 'fake tts',
      sampleRate: 24000,
      chunks: (async function* () { yield Buffer.alloc(text.length * 48, text.length % 251); })(),
    };
  },
  subscribe: (h) => { handler = h; return () => { handler = null; }; },
};
const s = new VoiceSession(
  { userId: 'u1', sessionId: 's1', speak: input.speak, audio: input.audio, partials: false },
  deps,
  (msg, bin) => { out.push(msg); if (bin) out.push({ binary: bin.length, first: bin[0] ?? null }); },
);
await s.start();
for (const step of input.steps) {
  out.push({ step: step.do });
  switch (step.do) {
    case 'event': handler?.(step.event); break;
    case 'say': s.say(step.text); break;
    case 'expect': s.expectReply(); break;
    case 'interrupt': s.interrupt(); break;
    case 'played': s.playbackEnded(); break;
  }
  await tick();
}
await s.close();
console.log(JSON.stringify({ out }));
";

#[derive(Default)]
struct Fake {
    out: Arc<Mutex<Vec<Value>>>,
}

impl ConversationDeps for Fake {
    fn resolve_stt(&self) -> BoxFuture<'static, Result<Ears, String>> {
        Box::pin(async {
            Ok(Ears {
                name: "fake".into(),
                local: false,
                live: None,
            })
        })
    }

    fn may_keep_listening(&self) -> BoxFuture<'static, bool> {
        Box::pin(async { true })
    }

    fn transcribe(&self, _: Vec<u8>, _: bool) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async { Ok("unused".into()) })
    }

    fn speak(&self, text: String) -> BoxFuture<'static, Result<SpeechStream, String>> {
        self.out.lock().unwrap().push(json!({ "speak": text }));
        Box::pin(async move {
            if text.contains("FAIL") {
                return Err("synthesis refused".into());
            }
            let n = text.encode_utf16().count();
            let (tx, chunks) = tokio::sync::mpsc::channel(1);
            #[allow(clippy::cast_possible_truncation)]
            tx.send(Ok(vec![(n % 251) as u8; n * 48])).await.unwrap();
            Ok(SpeechStream {
                sample_rate: 24_000,
                chunks,
            })
        })
    }

    fn warm_up(&self) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn record_heard(&self, _: u64) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

async fn rust_session(input: &Value) -> Value {
    let out: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink_out = Arc::clone(&out);
    let c = Conversation::new(
        Options {
            user_id: "u1".into(),
            session_id: "s1".into(),
            speak: input["speak"].as_bool().unwrap(),
            wav: input["audio"] == "wav",
            silence_ms: 700,
            barge_in: true,
            partials: false,
        },
        Arc::new(Fake {
            out: Arc::clone(&out),
        }),
        Box::new(move |msg, bin| {
            let mut o = sink_out.lock().unwrap();
            o.push(msg);
            if let Some(b) = bin {
                o.push(json!({ "binary": b.len(), "first": b.first() }));
            }
        }),
    );
    c.start().await.unwrap();
    for step in input["steps"].as_array().unwrap() {
        out.lock().unwrap().push(json!({ "step": step["do"] }));
        match step["do"].as_str().unwrap() {
            "event" => {
                let e = &step["event"];
                c.on_event(&TurnEvent {
                    kind: e["type"].as_str().unwrap().to_owned(),
                    session_id: e["sessionId"].as_str().map(str::to_owned),
                    user_id: e["userId"].as_str().map(str::to_owned),
                    payload: e["payload"].clone(),
                });
            }
            "say" => c.say(step["text"].as_str().unwrap()),
            "expect" => c.expect_reply(),
            "interrupt" => c.interrupt(),
            "played" => c.playback_ended(),
            other => panic!("unknown step {other}"),
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    c.close().await;
    let o = out.lock().unwrap().clone();
    json!(o)
}

fn ev(kind: &str, payload: &Value) -> Value {
    json!({ "do": "event", "event": { "type": kind, "sessionId": "s1", "userId": "u1", "payload": payload } })
}

fn delta(agent: &str, iteration: u32, text: &str, spoken: bool) -> Value {
    ev(
        "chat.delta",
        &json!({ "agentId": agent, "iteration": iteration, "delta": text, "spoken": spoken }),
    )
}

fn response(agent: &str, text: &str, spoken: bool) -> Value {
    ev(
        "chat.response",
        &json!({ "response": { "agentId": agent, "response": text, "spoken": spoken } }),
    )
}

fn steps() -> Vec<Value> {
    let played = json!({ "do": "played" });
    vec![
        // A spoken turn streamed over two model calls; the final adds a sentence.
        delta("a1", 0, "Let me look. ", true),
        delta("a1", 0, "Checking the", true),
        delta("a1", 1, " calendar now. You are free", true),
        response(
            "a1",
            "Let me look. Checking the calendar now. You are free. Anything else?",
            true,
        ),
        played.clone(),
        // Not spoken, another chat, another user: silent.
        delta("a2", 0, "Typed reply.", false),
        response("a2", "Typed reply.", false),
        json!({ "do": "event", "event": { "type": "chat.delta", "sessionId": "other", "userId": "u1", "payload": { "agentId": "x", "delta": "Elsewhere.", "spoken": true } } }),
        json!({ "do": "event", "event": { "type": "chat.delta", "sessionId": "s1", "userId": "u2", "payload": { "agentId": "x", "delta": "Someone else.", "spoken": true } } }),
        // expect_reply: the next turn is read although not sent as spoken.
        json!({ "do": "expect" }),
        response("a3", "Answered directly. Second line.", false),
        played.clone(),
        // A narration fills silence; one during a streamed answer is dropped.
        ev("voice.speak", &json!({ "text": "On it." })),
        played.clone(),
        delta("a4", 0, "Working on", true),
        ev("voice.speak", &json!({ "text": "Still on it." })),
        // Interrupted: the rest of this model call is muted, the next one heard.
        json!({ "do": "interrupt" }),
        delta("a4", 0, " it, more words here.", true),
        delta("a4", 1, "New call after the interruption.", true),
        response(
            "a4",
            "Working on it, more words here. New call after the interruption.",
            true,
        ),
        played.clone(),
        // A message steered into an unspoken turn: its next model call is spoken.
        delta("a5", 0, "Silent planning.", false),
        ev("chat.message", &json!({ "injected": true, "spoken": true })),
        delta("a5", 0, " still silent.", false),
        delta("a5", 1, "Now heard.", false),
        response("a5", "Silent planning. still silent. Now heard.", false),
        played.clone(),
        // A turn that fails ends what it said so far.
        delta("a6", 0, "Half a sen", true),
        ev("chat.error", &json!({ "error": "boom" })),
        played.clone(),
        // Synthesis fails: the error, and the rest of that reply dropped.
        json!({ "do": "say", "text": "This will FAIL. And this is dropped." }),
        played.clone(),
        json!({ "do": "say", "text": "Back again." }),
        played,
    ]
}

#[tokio::test]
async fn conversation_replies_match_node() {
    for (speak, audio) in [(true, "pcm"), (true, "wav"), (false, "pcm")] {
        let input = json!({ "speak": speak, "audio": audio, "steps": steps() });
        let n = node(SESSION, &input)["out"].clone();
        let r = rust_session(&input).await;
        // The client's frames in order, and the synthesis requests in order;
        // when a prefetch starts relative to a frame is scheduling.
        let split = |v: &Value| {
            let all = v.as_array().unwrap();
            let (asked, frames): (Vec<_>, Vec<_>) =
                all.iter().cloned().partition(|x| x.get("speak").is_some());
            json!({ "frames": frames, "asked": asked })
        };
        let (n, r) = (split(&n), split(&r));
        assert_eq!(
            r, n,
            "speak {speak}, audio {audio}\nrust: {r:#}\nnode: {n:#}"
        );
        if speak {
            let said = n["frames"].to_string();
            for heard in [
                "Anything else?",
                "Second line.",
                "On it.",
                "Now heard.",
                "synthesis refused",
                "Back again.",
            ] {
                assert!(said.contains(heard), "{heard} missing: {said}");
            }
        }
    }
}
