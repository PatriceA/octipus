//! The realtime transcription sockets of the live engines: stt.ts
//! `streamRealtimeWs` with its three protocols (Mistral, `OpenAI` realtime —
//! also spoken by Speaches and NVIDIA NIM — and `NeMo-Speech.cpp`), used by a
//! dictation and a voice conversation on an engine that hears as it goes.

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

use super::engines::{Endpoint, speech_language};
use super::media::Resampler;

/// Realtime expects headerless PCM at this rate.
const REALTIME_RATE: u32 = 16_000;

/// How a provider's events read (the per-provider strings of `RealtimeWsProtocol`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    Mistral,
    OpenAi,
    OpenAiManual,
    Nemo,
}

pub(crate) enum Input {
    Audio(Vec<u8>),
    Commit(oneshot::Sender<String>),
    Discard,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Text {
    Delta(String),
    Final(String),
}

impl Protocol {
    pub(crate) fn manual_turns(&self) -> bool {
        self.wire == Wire::OpenAiManual
    }
}

/// `RealtimeWsProtocol`.
#[derive(Debug)]
pub(crate) struct Protocol {
    url: String,
    headers: Vec<(String, String)>,
    name: &'static str,
    wire: Wire,
    on_open: Option<Value>,
    /// The rate the server wants; 16 kHz input is resampled to it.
    rate: u32,
    finals: Vec<Value>,
    finish_on_input_end: bool,
}

/// `stripWavHeader`: raw PCM of a 16 kHz mono 16-bit WAV, or the bytes as
/// they are when they are not a RIFF file.
pub(crate) fn strip_wav_header(chunk: &[u8]) -> Result<&[u8], String> {
    if chunk.len() < 44 || &chunk[..4] != b"RIFF" {
        return Ok(chunk);
    }
    let channels = u16::from_le_bytes([chunk[22], chunk[23]]);
    let rate = u32::from_le_bytes([chunk[24], chunk[25], chunk[26], chunk[27]]);
    let bits = u16::from_le_bytes([chunk[34], chunk[35]]);
    if channels != 1 || rate != REALTIME_RATE || bits != 16 {
        return Err(format!(
            "Realtime transcription requires 16kHz mono 16-bit PCM; got {rate}Hz {channels}ch {bits}-bit. Resample before streaming."
        ));
    }
    Ok(&chunk[44..])
}

/// `http(s)://` → `ws(s)://`.
fn ws_of(base: &str) -> String {
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    }
}

/// `MistralSTTEngine.streamTranscribe`: defaults are 16 kHz s16le, no `session.update`.
pub(crate) fn mistral(base: &str, key: &str, model: &str) -> Protocol {
    Protocol {
        url: format!(
            "{}/v1/audio/transcriptions/realtime?model={}",
            ws_of(base),
            octipus_models::js::encode_uri_component(model)
        ),
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        name: "Mistral",
        wire: Wire::Mistral,
        on_open: None,
        rate: REALTIME_RATE,
        finals: vec![
            json!({ "type": "input_audio.flush" }),
            json!({ "type": "input_audio.end" }),
        ],
        finish_on_input_end: false,
    }
}

pub(crate) fn mistral_cloud(base: &str, key: &str, model: &str, language: &str) -> Protocol {
    let mut protocol = mistral(base, key, model);
    if model.starts_with("voxtral-mini-transcribe-realtime-3") {
        let mut session = json!({
            "audio_format": { "encoding": "pcm_s16le", "sample_rate": REALTIME_RATE }
        });
        if let Some(language) = speech_language(Some(language)) {
            session["language"] = language.into();
        }
        protocol.on_open = Some(json!({ "type": "session.update", "session": session }));
        protocol.finals = vec![json!({ "type": "input_audio.end" })];
    }
    protocol
}

/// `openAiRealtimeProtocol`: GA `session.update`, server VAD, resampled input.
fn openai(
    url: String,
    headers: Vec<(String, String)>,
    name: &'static str,
    model: &str,
    language: &str,
    rate: u32,
) -> Protocol {
    let mut transcription = json!({ "model": model });
    if let Some(l) = speech_language(Some(language)) {
        transcription["language"] = l.into();
    }
    Protocol {
        url,
        headers,
        name,
        wire: Wire::OpenAi,
        on_open: Some(json!({
            "type": "session.update",
            "session": { "type": "transcription", "audio": { "input": {
                "format": { "type": "audio/pcm", "rate": rate },
                "transcription": transcription,
                "turn_detection": { "type": "server_vad" },
            } } },
        })),
        rate,
        finals: vec![],
        finish_on_input_end: true,
    }
}

/// `OpenAIRealtimeSTTEngine.streamTranscribe`: `OpenAI` wants 24 kHz.
pub(crate) fn openai_cloud(base: &str, key: &str, model: &str, language: &str) -> Protocol {
    let mut protocol = openai(
        format!("{}/v1/realtime?intent=transcription", ws_of(base)),
        vec![("Authorization".into(), format!("Bearer {key}"))],
        "OpenAI",
        model,
        language,
        24_000,
    );
    let language_list = super::speech::openai_uses_language_list(model);
    if model == "gpt-realtime-whisper" || language_list {
        protocol.wire = Wire::OpenAiManual;
        protocol.finish_on_input_end = false;
        if let Some(open) = &mut protocol.on_open {
            let input = &mut open["session"]["audio"]["input"];
            input["turn_detection"] = Value::Null;
            if language_list && let Some(language) = speech_language(Some(language)) {
                input["transcription"] = json!({ "model": model, "languages": [language] });
            }
        }
    }
    protocol
}

/// `nemoEndpointingMs`.
fn nemo_endpointing(silence_ms: f64) -> f64 {
    (silence_ms - 200.0).clamp(100.0, 500.0)
}

fn js_num(x: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    if x.fract() == 0.0 && x.abs() < 9e15 {
        json!(x as i64)
    } else {
        json!(x)
    }
}

/// `CompatibleSTTEngine.streamTranscribe`: the row's realtime socket, if any.
pub(crate) fn compatible(
    ep: &Endpoint,
    model: &str,
    config: &Map<String, Value>,
    language: &str,
    silence_ms: Option<f64>,
) -> Result<Option<Protocol>, String> {
    let Some(realtime) = config.get("realtime").filter(|r| r.is_object()) else {
        return Ok(None);
    };
    let own_url = realtime["url"].as_str().filter(|u| !u.is_empty());
    let ws_url = |path: &str| -> Result<String, String> {
        let mut u = ep.url(path)?;
        let scheme = if u.scheme() == "https" { "wss" } else { "ws" };
        u.set_scheme(scheme)
            .map_err(|()| format!("{u} cannot be a websocket URL"))?;
        Ok(u.to_string())
    };
    match realtime["protocol"].as_str() {
        Some("nemo") => {
            let mut session = json!({ "sample_rate": REALTIME_RATE });
            if let Some(l) = speech_language(Some(language)) {
                session["language"] = l.into();
            }
            session["endpointing_ms"] = js_num(nemo_endpointing(silence_ms.unwrap_or(700.0)));
            Ok(Some(Protocol {
                url: match own_url {
                    Some(u) => u.to_owned(),
                    None => ws_url("/audio/transcriptions/realtime")?,
                },
                headers: ep.headers.clone(),
                name: "NeMo",
                wire: Wire::Nemo,
                on_open: Some(json!({ "type": "session.update", "session": session })),
                rate: REALTIME_RATE,
                finals: vec![json!({ "type": "input_audio_buffer.commit" })],
                finish_on_input_end: false,
            }))
        }
        Some("openai") => {
            let base = match own_url {
                Some(u) => u.to_owned(),
                None => ws_url("/realtime")?,
            };
            let mut target = url::Url::parse(&base).map_err(|e| e.to_string())?;
            if !target.query_pairs().any(|(k, _)| k == "intent") {
                target
                    .query_pairs_mut()
                    .append_pair("intent", "transcription");
            }
            let streaming = config
                .get("streamingModel")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or(model);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rate = realtime["sampleRate"].as_f64().map_or(24_000, |r| r as u32);
            Ok(Some(openai(
                target.to_string(),
                ep.headers.clone(),
                "Speech server",
                streaming,
                language,
                rate,
            )))
        }
        // ponytail: a realtime block naming no known protocol (the settings
        // only write `openai`, `nemo` or `off`) is a windowed engine here.
        _ => Ok(None),
    }
}

/// JavaScript `String(value)` of a JSON value (`undefined`/`null` handled by callers).
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

fn present(v: &Value) -> Option<&Value> {
    (!v.is_null()).then_some(v)
}

/// What one server event means.
enum Event {
    Delta(String),
    Done,
    Error(String),
    Other,
}

impl Protocol {
    fn read(&self, e: &Value, first: &mut bool) -> Event {
        let kind = e["type"].as_str().unwrap_or_default();
        if kind == "error" {
            let msg = match self.wire {
                Wire::Mistral => e["error"]["message"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map_or_else(|| "unknown error".into(), str::to_owned),
                Wire::OpenAi | Wire::OpenAiManual => e["error"]["message"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map_or_else(
                        || present(&e["message"]).map_or_else(|| "unknown error".into(), js_string),
                        str::to_owned,
                    ),
                Wire::Nemo => present(&e["message"])
                    .or_else(|| present(&e["error"]["message"]))
                    .map_or_else(|| "unknown error".into(), js_string),
            };
            return Event::Error(msg);
        }
        match (self.wire, kind) {
            (Wire::Mistral, "transcription.text.delta") => {
                Event::Delta(present(&e["text"]).map(js_string).unwrap_or_default())
            }
            (Wire::Mistral, "transcription.done")
            | (Wire::Nemo, "input_audio_buffer.committed") => Event::Done,
            (
                Wire::OpenAi | Wire::OpenAiManual,
                "conversation.item.input_audio_transcription.delta",
            ) => Event::Delta(present(&e["delta"]).map(js_string).unwrap_or_default()),
            (Wire::Nemo, "conversation.item.input_audio_transcription.completed") => {
                let text = present(&e["transcript"])
                    .or_else(|| present(&e["text"]))
                    .map(js_string)
                    .unwrap_or_default();
                let text = text.trim();
                if text.is_empty() {
                    return Event::Delta(String::new());
                }
                let piece = if *first {
                    text.to_owned()
                } else {
                    format!(" {text}")
                };
                *first = false;
                Event::Delta(piece)
            }
            _ => Event::Other,
        }
    }
}

/// `pcm16leResample`: a dangling odd byte is dropped.
fn resample(pcm: &[u8], r: &mut Resampler) -> Vec<u8> {
    let samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect();
    if samples.is_empty() {
        return vec![];
    }
    r.push(&samples)
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect()
}

/// `streamRealtimeWs(protocol, stream)`: PCM from `pcm` goes up while the
/// text pieces come back on the returned channel; an `Err` ends it. The
/// input ends when every sender of `pcm` is dropped.
pub(crate) fn open(
    proto: Protocol,
    pcm: mpsc::UnboundedReceiver<Input>,
) -> mpsc::UnboundedReceiver<Result<Text, String>> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        if let Err(e) = run(proto, pcm, &tx).await {
            let _ = tx.send(Err(e));
        }
    });
    rx
}

async fn wait_for_session_event(
    proto: &Protocol,
    events: &mut (
             impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
             + Unpin
         ),
    expected: &str,
) -> Result<(), String> {
    let name = proto.name;
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while let Some(Ok(message)) = events.next().await {
            if message.is_close() {
                break;
            }
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if event["type"] == expected {
                return Ok(());
            }
            if let Event::Error(error) = proto.read(&event, &mut true) {
                return Err(format!("{name} realtime transcription error: {error}"));
            }
        }
        Err(format!("{name} closed before {expected}"))
    })
    .await
    .map_err(|_| format!("{name} timed out waiting for {expected}"))?
}

#[allow(clippy::too_many_lines)] // connect, pump and read as streamRealtimeWs
async fn run(
    proto: Protocol,
    mut pcm: mpsc::UnboundedReceiver<Input>,
    out: &mpsc::UnboundedSender<Result<Text, String>>,
) -> Result<(), String> {
    enum Upstream {
        Frame(Message),
        Commit(Option<oneshot::Sender<String>>),
    }

    let name = proto.name;
    let refused = || format!("{name} realtime websocket failed to connect");
    let mut req = proto
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| refused())?;
    for (k, v) in &proto.headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req.headers_mut().insert(k, v);
        }
    }
    let (socket, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|_| refused())?;
    let (mut sink, mut events) = socket.split();
    let mistral_settings = proto.wire == Wire::Mistral && proto.on_open.is_some();
    if mistral_settings {
        wait_for_session_event(&proto, &mut events, "session.created").await?;
    }
    if let Some(open) = &proto.on_open {
        sink.send(Message::Text(open.to_string().into()))
            .await
            .map_err(|_| format!("{name} realtime websocket error"))?;
    }
    if proto.manual_turns() || mistral_settings {
        wait_for_session_event(&proto, &mut events, "session.updated").await?;
    }
    // Pump audio up while events are read down.
    let (pump_done_tx, mut pump_done) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let wire = proto.wire;
    let manual = proto.manual_turns();
    let finals = proto.finals.clone();
    let rate = proto.rate;
    let (up_tx, mut up_rx) = mpsc::unbounded_channel::<Upstream>();
    let pump = tokio::spawn(async move {
        let mut resampler = (rate != REALTIME_RATE).then(|| Resampler::new(REALTIME_RATE, rate));
        let mut send = |bytes: &[u8]| -> Result<usize, String> {
            let out = match &mut resampler {
                Some(r) => resample(bytes, r),
                None => bytes.to_vec(),
            };
            if out.is_empty() {
                return Ok(0);
            }
            let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &out);
            let frame = match wire {
                Wire::Mistral => json!({ "type": "input_audio.append", "audio": b64 }),
                Wire::OpenAi | Wire::OpenAiManual | Wire::Nemo => {
                    json!({ "type": "input_audio_buffer.append", "audio": b64 })
                }
            };
            up_tx
                .send(Upstream::Frame(Message::Text(frame.to_string().into())))
                .map_err(|_| format!("{name} realtime websocket error"))?;
            Ok(out.len())
        };
        // A WAV header spans the first 44 bytes, which may arrive split.
        let mut preamble: Option<Vec<u8>> = Some(vec![]);
        let result = async {
            let mut audio_bytes = 0;
            while let Some(input) = pcm.recv().await {
                let chunk = match input {
                    Input::Audio(chunk) => chunk,
                    Input::Discard => {
                        if manual && audio_bytes > 0 {
                            let frame = json!({"type": "input_audio_buffer.clear"});
                            let _ = up_tx
                                .send(Upstream::Frame(Message::Text(frame.to_string().into())));
                            audio_bytes = 0;
                        }
                        continue;
                    }
                    Input::Commit(reply) => {
                        if manual && audio_bytes >= rate as usize / 5 {
                            let _ = up_tx.send(Upstream::Commit(Some(reply)));
                            audio_bytes = 0;
                        }
                        continue;
                    }
                };
                if let Some(mut pre) = preamble.take() {
                    pre.extend_from_slice(&chunk);
                    if pre.len() < 44 {
                        preamble = Some(pre);
                        continue;
                    }
                    audio_bytes += send(strip_wav_header(&pre)?)?;
                } else {
                    audio_bytes += send(&chunk)?;
                }
            }
            if let Some(pre) = preamble.take() {
                audio_bytes += send(strip_wav_header(&pre)?)?;
            }
            if manual && audio_bytes >= rate as usize / 5 {
                let _ = up_tx.send(Upstream::Commit(None));
            }
            for f in finals {
                let _ = up_tx.send(Upstream::Frame(Message::Text(f.to_string().into())));
            }
            Ok(())
        }
        .await;
        let _ = pump_done_tx.send(result);
    });
    let mut first = true;
    let mut pump_error: Option<String> = None;
    let mut socket_error: Option<String> = None;
    let mut pump_open = true;
    let mut up_open = true;
    let mut commits = std::collections::VecDeque::new();
    let mut committed = std::collections::HashMap::new();
    let mut completed = std::collections::HashMap::new();
    let mut deadline = None;
    let result = loop {
        if manual && !pump_open && !up_open && commits.is_empty() && committed.is_empty() {
            break Ok(());
        }
        tokio::select! {
            () = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                }
            }, if deadline.is_some() => break Err(format!("{name} did not finish transcription")),
            m = up_rx.recv(), if up_open => match m {
                Some(upstream) => {
                    let m = match upstream {
                        Upstream::Frame(m) => m,
                        Upstream::Commit(reply) => {
                            commits.push_back(reply);
                            deadline.get_or_insert_with(|| tokio::time::Instant::now() + std::time::Duration::from_secs(8));
                            Message::Text(json!({"type": "input_audio_buffer.commit"}).to_string().into())
                        }
                    };
                    if sink.send(m).await.is_err() {
                        socket_error = Some(format!("{name} realtime websocket error"));
                        break Ok(());
                    }
                }
                None => up_open = false,
            },
            r = &mut pump_done, if pump_open => {
                pump_open = false;
                match r {
                    Ok(Ok(())) if proto.finish_on_input_end => {
                        // No session-end event: the input's end is the end.
                        // Frames the pump queued last still go up first.
                        while let Ok(Upstream::Frame(m)) = up_rx.try_recv() {
                            let _ = sink.send(m).await;
                        }
                        break Ok(());
                    }
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => { pump_error = Some(e); break Ok(()); }
                    Err(_) => { pump_error = Some(format!("{name} realtime websocket error")); break Ok(()); }
                }
            },
            ev = events.next() => match ev {
                None | Some(Ok(Message::Close(_))) => break Ok(()),
                Some(Err(_)) => { socket_error = Some(format!("{name} realtime websocket error")); break Ok(()); }
                Some(Ok(msg)) => {
                    let text = match &msg {
                        Message::Text(t) => t.to_string(),
                        Message::Binary(b) => String::from_utf8_lossy(b).into_owned(),
                        _ => continue,
                    };
                    // An unknown frame: the protocol is forward-compatible.
                    let Ok(event) = serde_json::from_str::<Value>(&text) else { continue };
                    if manual {
                        let kind = event["type"].as_str().unwrap_or_default();
                        let item = event["item_id"].as_str().unwrap_or_default();
                        let final_text = match kind {
                            "input_audio_buffer.committed" => {
                                if let Some(reply) = commits.pop_front() {
                                    committed.insert(item.to_owned(), reply);
                                }
                                completed.remove(item)
                            }
                            "conversation.item.input_audio_transcription.completed" => {
                                Some(event["transcript"].as_str().unwrap_or_default().to_owned())
                            }
                            "conversation.item.input_audio_transcription.failed" => {
                                break Err(format!("{name} failed to transcribe a committed turn"));
                            }
                            _ => None,
                        };
                        if let Some(text) = final_text {
                            match committed.remove(item) {
                                Some(Some(reply)) => { let _ = reply.send(text); }
                                Some(None) => { let _ = out.send(Ok(Text::Final(text))); }
                                None if !commits.is_empty() => { completed.insert(item.to_owned(), text); }
                                None => {}
                            }
                        }
                        if commits.is_empty() && committed.is_empty() {
                            deadline = None;
                        }
                    }
                    match proto.read(&event, &mut first) {
                        Event::Error(m) => break Err(format!("{name} realtime transcription error: {m}")),
                        Event::Delta(d) => {
                            if out.send(Ok(Text::Delta(d))).is_err() {
                                break Ok(()); // nobody listens any more
                            }
                        }
                        Event::Done => break Ok(()),
                        Event::Other => {}
                    }
                }
            },
        }
    };
    let _ = sink.send(Message::Close(None)).await;
    pump.abort();
    result?;
    if let Some(e) = pump_error {
        return Err(e);
    }
    if let Some(e) = socket_error {
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
#[path = "live_qa.rs"]
mod qa_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_headers_and_endpointing() {
        let mut wav = super::super::engines::pcm16k_mono_to_wav(&[1, 2, 3, 4]);
        assert_eq!(strip_wav_header(&wav).unwrap(), &[1, 2, 3, 4]);
        wav[24..28].copy_from_slice(&8000u32.to_le_bytes());
        assert_eq!(
            strip_wav_header(&wav).unwrap_err(),
            "Realtime transcription requires 16kHz mono 16-bit PCM; got 8000Hz 1ch 16-bit. Resample before streaming."
        );
        assert_eq!(strip_wav_header(b"RIFF").unwrap(), b"RIFF");
        assert!((nemo_endpointing(700.0) - 500.0).abs() < f64::EPSILON);
        assert!((nemo_endpointing(250.0) - 100.0).abs() < f64::EPSILON);
        assert!((nemo_endpointing(600.0) - 400.0).abs() < f64::EPSILON);
    }

    #[test]
    fn events_read_as_node() {
        let p = mistral("https://api.mistral.ai", "k", "voxtral rt");
        assert_eq!(
            p.url,
            "wss://api.mistral.ai/v1/audio/transcriptions/realtime?model=voxtral%20rt"
        );
        let mut first = true;
        assert!(
            matches!(p.read(&json!({ "type": "transcription.text.delta", "text": 5 }), &mut first), Event::Delta(d) if d == "5")
        );
        assert!(
            matches!(p.read(&json!({ "type": "error" }), &mut first), Event::Error(m) if m == "unknown error")
        );
        let o = openai_cloud(
            "https://api.openai.com",
            "k",
            "gpt-realtime-whisper",
            "en-US",
        );
        assert_eq!(
            o.url,
            "wss://api.openai.com/v1/realtime?intent=transcription"
        );
        assert_eq!(
            o.on_open.as_ref().unwrap()["session"]["audio"]["input"]["transcription"]["language"],
            "en"
        );
        assert!(
            matches!(o.read(&json!({ "type": "error", "message": 7 }), &mut first), Event::Error(m) if m == "7")
        );
        let n = Protocol {
            wire: Wire::Nemo,
            ..mistral("http://x", "k", "m")
        };
        let ev = |t: &str| json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": t });
        assert!(matches!(n.read(&ev(" hi "), &mut first), Event::Delta(d) if d == "hi"));
        assert!(matches!(n.read(&ev("there"), &mut first), Event::Delta(d) if d == " there"));
        assert!(matches!(n.read(&ev(" "), &mut first), Event::Delta(d) if d.is_empty()));
        assert!(matches!(
            n.read(
                &json!({ "type": "input_audio_buffer.committed" }),
                &mut first
            ),
            Event::Done
        ));
    }
}
