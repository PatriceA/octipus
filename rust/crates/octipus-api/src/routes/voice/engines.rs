//! The speech engines and the lane calls that use them: the HTTP adapters of
//! src/voice/compatible.ts, stt.ts (`MistralSTTEngine`,
//! `OpenAIRealtimeSTTEngine` batch path) and tts.ts (`MistralTTSEngine`,
//! `OpenAITTSEngine`), and `transcribeWithLane` / `synthesizeWithLane` /
//! `speechVoices` / `recordSpeechUsage` / the protection refusal of
//! src/voice/resolve.ts.
//!
//! The local engines (whisper.cpp, faster-whisper, Kokoro, Piper) are in
//! `local.rs`, the realtime sockets of the live engines in `live.rs`.

use std::time::Instant;

use base64::Engine as _;
use octipus_models::registry::{ModelConfigRow, UsageCall};
use serde_json::{Map, Value, json};

use super::profiles;
use super::speech::{self, Dir, Kind, LOCAL_AUDIO, Speech};
use crate::pipeline::Failure;
use crate::routes::settings::Ctx;

/// compatible.ts `sseAudio`: the blank line between two events.
static SSE_SEP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"\r?\n\r?\n").unwrap_or_else(|_| unreachable!())
});

/// `https://api.openai.com`; `OCTIPUS_OPENAI_API_BASE` points tests at a fake.
pub(crate) fn openai_base() -> String {
    std::env::var("OCTIPUS_OPENAI_API_BASE").unwrap_or_else(|_| "https://api.openai.com".into())
}

/// `https://api.mistral.ai`; `OCTIPUS_MISTRAL_API_BASE` points tests at a fake.
pub(crate) fn mistral_base() -> String {
    std::env::var("OCTIPUS_MISTRAL_API_BASE").unwrap_or_else(|_| "https://api.mistral.ai".into())
}

fn cloud_url(base: &str, path: &str) -> Result<url::Url, String> {
    url::Url::parse(&format!("{base}{path}")).map_err(|e| e.to_string())
}

/// `SYSTEM_USAGE_USER` (src/models/providers/instrumented.ts).
const SYSTEM_USAGE_USER: &str = "00000000-0000-0000-0000-000000000000";

/// `PROTECTION_LEVEL_LABELS` (src/shared/protection.ts).
pub(crate) const LEVEL_LABELS: [&str; 4] = [
    "Public",
    "Internal",
    "Confidential",
    "Strictly confidential",
];

/// `OpenAITTSEngine.getVoices()`.
const OPENAI_VOICES: [&str; 10] = [
    "alloy", "ash", "ballad", "coral", "echo", "fable", "onyx", "nova", "sage", "shimmer",
];

/// Who asks and what for (`SpeechRequest`).
#[derive(Clone, Copy, Default)]
pub(crate) struct SpeechReq<'a> {
    pub(crate) user: Option<&'a str>,
    pub(crate) session: Option<&'a str>,
    /// A row name or an old engine name; unset = the lane's binding.
    pub(crate) overriding: Option<&'a str>,
    pub(crate) allow_hosted: bool,
}

/// Why a lane call failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LaneError {
    /// `CapabilityNotConfiguredError`: nothing bound to the lane.
    NotConfigured,
    /// The message Node throws.
    Failed(String),
}

/// A transcript (`TranscriptionResult & { model }`).
#[derive(Debug, Clone)]
pub(crate) struct Heard {
    pub(crate) text: String,
    pub(crate) language: String,
    /// The engine's processing time, seconds.
    pub(crate) duration: f64,
    pub(crate) model: String,
}

/// `SpokenAudio`.
#[derive(Debug, Clone)]
pub(crate) struct Spoken {
    pub(crate) audio: Vec<u8>,
    pub(crate) format: String,
    pub(crate) content_type: String,
    pub(crate) model: String,
}

/// How one request is spoken (`SpeechVoice` + `SpeakOptions`).
#[allow(clippy::struct_field_names)] // Node's field names
#[derive(Debug, Clone, Default)]
pub(crate) struct Voice {
    pub(crate) voice: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) ref_audio: Option<(Vec<u8>, String)>,
    pub(crate) ref_text: Option<String>,
    pub(crate) speed: Option<f64>,
}

/// `SpeakOptions` of a request.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SpeakReq<'a> {
    pub(crate) voice: Option<&'a str>,
    pub(crate) profile: Option<&'a str>,
    pub(crate) instructions: Option<&'a str>,
    pub(crate) speed: Option<f64>,
    pub(crate) format: Option<&'a str>,
    pub(crate) strict_format: bool,
}

/// `SpeechEndpoint`: where a speech server's requests go.
pub(crate) struct Endpoint {
    base: String,
    pub(crate) headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
}

impl Endpoint {
    pub(crate) fn url(&self, path: &str) -> Result<url::Url, String> {
        let mut u = url::Url::parse(&format!("{}{path}", self.base)).map_err(|e| e.to_string())?;
        for (k, v) in &self.query {
            // `searchParams.set`: replaces any value of that name.
            let kept: Vec<(String, String)> = u
                .query_pairs()
                .filter(|(n, _)| n != k)
                .map(|(n, v)| (n.into_owned(), v.into_owned()))
                .collect();
            u.query_pairs_mut()
                .clear()
                .extend_pairs(kept)
                .append_pair(k, v);
        }
        Ok(u)
    }
}

/// One engine adapter, built per call like Node's `sttEngineFor` / `ttsEngineFor`.
enum Engine {
    Compatible {
        ep: Endpoint,
        model: String,
        config: Map<String, Value>,
    },
    OpenAi {
        key: String,
        model: String,
        /// `metadata.speech.extraBody`, spread last into a TTS request.
        extra: Map<String, Value>,
    },
    Mistral {
        key: String,
        model: String,
        extra: Map<String, Value>,
    },
    /// whisper.cpp with its model file.
    Whisper {
        model_path: String,
    },
    FasterWhisper(super::local::FasterWhisper),
    /// Kokoro; the row's own voice (`kokoro:<voice>`).
    Kokoro {
        voice: Option<String>,
    },
    Piper {
        model_path: String,
    },
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

/// `String.prototype.slice(0, n)` in UTF-16 units.
pub(crate) fn js_head(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// The `cause.code` Node's fetch reports for a failed connection.
// ponytail: the common libuv codes only; any other cause is reqwest's text.
fn cause_code(err: &reqwest::Error) -> String {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind as K;
            return match io.kind() {
                K::ConnectionRefused => "ECONNREFUSED".into(),
                K::ConnectionReset => "ECONNRESET".into(),
                K::TimedOut => "ETIMEDOUT".into(),
                K::AddrNotAvailable => "EADDRNOTAVAIL".into(),
                _ => io.to_string(),
            };
        }
        if e.to_string().contains("dns error") {
            return "ENOTFOUND".into();
        }
        source = e.source();
    }
    err.to_string()
}

/// A reqwest error without its URL: a query-auth key (`?key=…`) must not
/// reach a reply, a socket frame or a log.
fn net_err(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// compatible.ts `request`: a failure says which server and why.
async fn send(
    req: reqwest::RequestBuilder,
    target: &url::Url,
) -> Result<reqwest::Response, String> {
    req.send().await.map_err(|e| {
        let host = match (target.host_str(), target.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        };
        format!(
            "The speech server at {host} could not be reached: {}",
            cause_code(&e.without_url())
        )
    })
}

/// compatible.ts `failure(what, response)`.
async fn failure(what: &str, res: reqwest::Response) -> String {
    let status = res.status();
    let detail = res.text().await.unwrap_or_default();
    let detail = js_head(&detail, 500);
    let detail = if detail.is_empty() {
        status.canonical_reason().unwrap_or_default()
    } else {
        detail
    };
    format!("{what} failed ({}): {detail}", status.as_u16())
}

/// A cloud engine's error: `<name> failed (status): <detail>`.
async fn cloud_failure(what: &str, res: reqwest::Response) -> String {
    let status = res.status().as_u16();
    let detail = res.text().await.unwrap_or_default();
    format!("{what} failed ({status}): {}", js_head(&detail, 500))
}

/// `multipart/form-data` as `FormData` sends it: text fields, then the file
/// in its declared place. A `Blob` without a type goes as octet-stream.
fn multipart(fields: &[(&str, MultipartValue<'_>)]) -> (String, Vec<u8>) {
    let boundary = format!("----octipus-{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();
    for (name, value) in fields {
        match value {
            MultipartValue::Text(t) => body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{t}\r\n"
                )
                .as_bytes(),
            ),
            MultipartValue::File(file, bytes) => {
                body.extend_from_slice(
                    format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{file}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
                );
                body.extend_from_slice(bytes);
                body.extend_from_slice(b"\r\n");
            }
        }
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

enum MultipartValue<'a> {
    Text(&'a str),
    File(&'a str, &'a [u8]),
}

/// `config.extraBody` of `row` (speech-rows.ts `ttsEngineFor`).
fn extra_body(row: &ModelConfigRow) -> Map<String, Value> {
    speech::speech_config(row)
        .get("extraBody")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// tts.ts `...(this.options.extraBody ?? {})`: last, so it overrides.
fn spread(body: &mut Value, extra: &Map<String, Value>) {
    if let Some(b) = body.as_object_mut() {
        b.extend(extra.clone());
    }
}

/// `speechLanguage(language)`: an ISO 639 code, or none (the engine detects it).
pub(crate) fn speech_language(language: Option<&str>) -> Option<String> {
    let lower = language.unwrap_or_default().trim().to_lowercase();
    let base = lower.split(['-', '_']).next().unwrap_or_default();
    if base.is_empty() || base == "auto" {
        return None;
    }
    (base.len() <= 3 && base.len() >= 2 && base.chars().all(|c| c.is_ascii_lowercase()))
        .then(|| base.to_owned())
}

/// `stripNonSpeech(text)`: whisper's non-speech annotations removed.
pub(crate) fn strip_non_speech(text: &str) -> String {
    static PATTERNS: std::sync::LazyLock<[regex::Regex; 3]> = std::sync::LazyLock::new(|| {
        [
            regex::Regex::new(r"(?i)\[\s*(?:BLANK_AUDIO|SILENCE|MUSIC|SOUND|NOISE|INAUDIBLE|APPLAUSE|LAUGHTER|PAUSE)[^\]]*\]")
                .unwrap_or_else(|_| unreachable!()),
            regex::Regex::new(r"(?i)\(\s*(?:silence|inaudible|no audio|blank audio|music|background noise)[^)]*\)")
                .unwrap_or_else(|_| unreachable!()),
            regex::Regex::new(r"\s{2,}").unwrap_or_else(|_| unreachable!()),
        ]
    });
    let [brackets, parens, spaces] = &*PATTERNS;
    let t = brackets.replace_all(text, " ");
    let t = parens.replace_all(&t, " ");
    spaces.replace_all(&t, " ").into_owned()
}

/// `pcm16kMonoToWav(pcm)`: a 44-byte header over 16 kHz mono s16le.
pub(crate) fn pcm16k_mono_to_wav(pcm: &[u8]) -> Vec<u8> {
    let len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// `isConformantWav`: already 16 kHz mono 16-bit PCM WAV.
fn conformant_wav(b: &[u8]) -> bool {
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    b.len() >= 44
        && &b[0..4] == b"RIFF"
        && &b[8..12] == b"WAVE"
        && u16_at(20) == 1
        && u16_at(22) == 1
        && u32::from_le_bytes([b[24], b[25], b[26], b[27]]) == 16_000
        && u16_at(34) == 16
}

/// A private temp directory removed on drop.
pub(crate) struct Scratch(pub(crate) std::path::PathBuf);

impl Scratch {
    pub(crate) fn new(prefix: &str) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
        // Owner-only: the recording is user audio.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `runFfmpegTool(tool, args)`: stdout, or the failure Node words.
pub(crate) async fn ffmpeg_tool(tool: &str, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(tool);
    if tool == "ffmpeg" {
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats"]);
    } else {
        cmd.args(["-v", "error"]);
    }
    let out = cmd
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|_| {
            format!("{tool} is required to read this recording but was not found. Install ffmpeg.")
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail = last_chars(stderr.trim(), 300);
        return Err(format!(
            "{tool} failed (exit {}): {}",
            out.status.code().unwrap_or(-1),
            if tail.is_empty() {
                "not a recording this install can read"
            } else {
                tail
            }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The last `max` chars of `s` (`.slice(-300)`), never splitting a char.
// ponytail: counts chars, Node counts UTF-16 units; differs only for astral chars.
fn last_chars(s: &str, max: usize) -> &str {
    s.char_indices()
        .rev()
        .nth(max.saturating_sub(1))
        .map_or(s, |(i, _)| &s[i..])
}

/// `toWhisperWav`: 16 kHz mono s16 WAV, through ffmpeg unless it already is.
async fn to_whisper_wav(audio: &[u8], name: &str) -> Result<Vec<u8>, String> {
    if conformant_wav(audio) {
        return Ok(audio.to_vec());
    }
    let dir = Scratch::new("octipus-stt-")?;
    let src = dir.0.join(name);
    let out = dir.0.join("out-16k.wav");
    tokio::fs::write(&src, audio)
        .await
        .map_err(|e| e.to_string())?;
    let mut args: Vec<&std::ffi::OsStr> = vec!["-y".as_ref()];
    args.extend(profiles::safe_input(&src));
    args.extend(
        ["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", "-f", "wav"]
            .iter()
            .map(|a| std::ffi::OsStr::new(*a)),
    );
    args.push(out.as_os_str());
    ffmpeg_tool("ffmpeg", &args)
        .await
        .map_err(|e| format!("Audio conversion failed: {e}"))?;
    tokio::fs::read(&out).await.map_err(|e| e.to_string())
}

/// `probeBufferSeconds(audio, format)`: the clip's length, or none.
async fn probe_seconds(audio: &[u8], format: Option<&str>) -> Option<f64> {
    let dir = Scratch::new("octipus-probe-").ok()?;
    let ext: String = format
        .unwrap_or("bin")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let file = dir.0.join(format!(
        "clip.{}",
        if ext.is_empty() { "bin" } else { &ext }
    ));
    tokio::fs::write(&file, audio).await.ok()?;
    let args: [&std::ffi::OsStr; 8] = [
        "-protocol_whitelist".as_ref(),
        "file".as_ref(),
        "-format_whitelist".as_ref(),
        profiles::MEDIA_DEMUXERS.as_ref(),
        "-show_entries".as_ref(),
        "format=duration".as_ref(),
        "-of".as_ref(),
        "csv=p=0".as_ref(),
    ];
    let mut all: Vec<&std::ffi::OsStr> = args.to_vec();
    all.push(file.as_os_str());
    let out = ffmpeg_tool("ffprobe", &all).await.ok()?;
    out.trim()
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
}

fn str_of<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// What one engine heard (`TranscriptionResult` without `model`).
struct Transcript {
    text: String,
    language: String,
    duration: f64,
}

impl Engine {
    /// compatible.ts `CompatibleSTTEngine.post`: `verbose_json`, then plain
    /// `json` once when the server does not know it.
    async fn compatible_post(
        ep: &Endpoint,
        model: &str,
        language: Option<&str>,
        bytes: &[u8],
        file_name: &str,
    ) -> Result<Value, String> {
        let target = ep.url("/audio/transcriptions")?;
        let lang = speech_language(language);
        let post = |format: &'static str| {
            let mut fields = vec![
                ("model", MultipartValue::Text(model)),
                ("file", MultipartValue::File(file_name, bytes)),
                ("response_format", MultipartValue::Text(format)),
            ];
            if let Some(l) = lang.as_deref() {
                fields.push(("language", MultipartValue::Text(l)));
            }
            let (ct, body) = multipart(&fields);
            let mut req = http()
                .post(target.clone())
                .header("content-type", ct)
                .body(body);
            for (k, v) in &ep.headers {
                req = req.header(k, v);
            }
            send(req, &target)
        };
        let mut res = post("verbose_json").await?;
        if matches!(res.status().as_u16(), 400 | 422) {
            let status = res.status().as_u16();
            let detail = res.text().await.unwrap_or_default();
            if !regex::Regex::new(r"(?i)response_format|verbose").is_ok_and(|r| r.is_match(&detail))
            {
                return Err(format!(
                    "Transcription failed ({status}): {}",
                    js_head(&detail, 500)
                ));
            }
            tracing::info!(model, "Speech server has no verbose_json; asking for json");
            res = post("json").await?;
        }
        if !res.status().is_success() {
            return Err(failure("Transcription", res).await);
        }
        res.json::<Value>().await.map_err(net_err)
    }

    /// `engine.transcribe(audio)`: `file_name` is the container's name.
    #[allow(clippy::too_many_lines)] // one arm per engine
    async fn transcribe(
        &self,
        audio: &[u8],
        file_name: &str,
        language: &str,
    ) -> Result<Transcript, String> {
        let started = Instant::now();
        let elapsed = || started.elapsed().as_secs_f64();
        match self {
            Self::Compatible { ep, model, config } => {
                let (bytes, name) = if config.get("upload").and_then(Value::as_str) == Some("wav") {
                    let wav = to_whisper_wav(audio, file_name).await?;
                    let same = wav == audio;
                    (wav, if same { file_name } else { "audio.wav" })
                } else {
                    (audio.to_vec(), file_name)
                };
                let raw = Self::compatible_post(ep, model, Some(language), &bytes, name).await?;
                let text = strip_non_speech(raw["text"].as_str().unwrap_or_default())
                    .trim()
                    .to_owned();
                let lang = raw["language"]
                    .as_str()
                    .filter(|l| !l.is_empty())
                    .unwrap_or(language)
                    .to_owned();
                Ok(Transcript {
                    text,
                    language: lang,
                    duration: elapsed(),
                })
            }
            Self::OpenAi { key, model, .. } => {
                let target = cloud_url(&openai_base(), "/v1/audio/transcriptions")?;
                let lang = speech_language(Some(language));
                let mut fields = vec![
                    ("model", MultipartValue::Text(model)),
                    ("file", MultipartValue::File(file_name, audio)),
                ];
                if let Some(l) = lang.as_deref() {
                    fields.push(("language", MultipartValue::Text(l)));
                }
                let (ct, body) = multipart(&fields);
                let res = send(
                    http()
                        .post(target.clone())
                        .bearer_auth(key)
                        .header("content-type", ct)
                        .body(body),
                    &target,
                )
                .await?;
                if !res.status().is_success() {
                    return Err(cloud_failure("OpenAI transcription", res).await);
                }
                let raw: Value = res.json().await.map_err(net_err)?;
                Ok(Transcript {
                    text: raw["text"].as_str().unwrap_or_default().trim().to_owned(),
                    language: language.to_owned(),
                    duration: elapsed(),
                })
            }
            Self::Mistral { key, model, .. } => {
                let target = cloud_url(&mistral_base(), "/v1/audio/transcriptions")?;
                let lang = speech_language(Some(language));
                let mut fields = vec![
                    ("model", MultipartValue::Text(model)),
                    ("file", MultipartValue::File(file_name, audio)),
                ];
                if let Some(l) = lang.as_deref() {
                    fields.push(("language", MultipartValue::Text(l)));
                }
                fields.push(("timestamp_granularities", MultipartValue::Text("segment")));
                let (ct, body) = multipart(&fields);
                let res = send(
                    http()
                        .post(target.clone())
                        .bearer_auth(key)
                        .header("content-type", ct)
                        .body(body),
                    &target,
                )
                .await?;
                if !res.status().is_success() {
                    return Err(cloud_failure("Mistral transcription", res).await);
                }
                let raw: Value = res.json().await.map_err(net_err)?;
                Ok(Transcript {
                    text: raw["text"].as_str().unwrap_or_default().trim().to_owned(),
                    language: raw["language"]
                        .as_str()
                        .filter(|l| !l.is_empty())
                        .unwrap_or(language)
                        .to_owned(),
                    duration: elapsed(),
                })
            }
            Self::Whisper { model_path } => {
                let wav = to_whisper_wav(audio, file_name).await?;
                let heard = super::local::whisper(model_path, &wav, language).await?;
                Ok(Transcript {
                    text: heard.text,
                    language: heard.language.unwrap_or_else(|| language.to_owned()),
                    duration: elapsed(),
                })
            }
            Self::FasterWhisper(fw) => {
                let wav = to_whisper_wav(audio, file_name).await?;
                let heard = fw
                    .send(language, super::live::strip_wav_header(&wav)?)
                    .await?;
                Ok(Transcript {
                    text: heard.text,
                    language: heard.language.unwrap_or_else(|| language.to_owned()),
                    duration: elapsed(),
                })
            }
            Self::Kokoro { .. } | Self::Piper { .. } => Err("not a speech-to-text engine".into()),
        }
    }

    /// `engine.synthesize(text)` in `format`.
    #[allow(clippy::too_many_lines)] // one arm per engine
    async fn synthesize(&self, text: &str, voice: &Voice, format: &str) -> Result<Vec<u8>, String> {
        match self {
            Self::Compatible { ep, model, config } => {
                let target = ep.url("/audio/speech")?;
                let body = speech_request_body(model, config, voice, text, format);
                let mut req = http().post(target.clone());
                for (k, v) in &ep.headers {
                    req = req.header(k, v);
                }
                let res = send(
                    req.header("content-type", "application/json")
                        .body(body.to_string()),
                    &target,
                )
                .await?;
                if !res.status().is_success() {
                    return Err(failure("Speech synthesis", res).await);
                }
                Ok(res.bytes().await.map_err(net_err)?.to_vec())
            }
            Self::OpenAi { key, model, extra } => {
                let target = cloud_url(&openai_base(), "/v1/audio/speech")?;
                let mut body = json!({
                    "model": model, "input": text,
                    "voice": voice.voice.as_deref().filter(|v| !v.is_empty()).unwrap_or("alloy"),
                    "response_format": format,
                });
                if let Some(i) = voice.instructions.as_deref().filter(|i| !i.is_empty()) {
                    body["instructions"] = i.into();
                }
                if let Some(s) = voice
                    .speed
                    .filter(|s| *s != 0.0 && (*s - 1.0).abs() > f64::EPSILON)
                {
                    body["speed"] = s.into();
                }
                spread(&mut body, extra);
                let res = send(
                    http()
                        .post(target.clone())
                        .bearer_auth(key)
                        .header("content-type", "application/json")
                        .body(body.to_string()),
                    &target,
                )
                .await?;
                if !res.status().is_success() {
                    return Err(cloud_failure("OpenAI TTS", res).await);
                }
                Ok(res.bytes().await.map_err(net_err)?.to_vec())
            }
            Self::Mistral { key, model, extra } => {
                let target = cloud_url(&mistral_base(), "/v1/audio/speech")?;
                let mut body = json!({ "model": model, "input": text, "response_format": format });
                if let Some((data, _)) = &voice.ref_audio {
                    body["ref_audio"] = base64::engine::general_purpose::STANDARD
                        .encode(data)
                        .into();
                } else {
                    body["voice_id"] = voice
                        .voice
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .unwrap_or("en_paul_neutral")
                        .into();
                }
                spread(&mut body, extra);
                let res = send(
                    http()
                        .post(target.clone())
                        .bearer_auth(key)
                        .header("content-type", "application/json")
                        .body(body.to_string()),
                    &target,
                )
                .await?;
                if !res.status().is_success() {
                    return Err(cloud_failure("Mistral TTS", res).await);
                }
                let raw: Value = res.json().await.map_err(net_err)?;
                let data = raw["audio_data"]
                    .as_str()
                    .filter(|d| !d.is_empty())
                    .ok_or("Mistral TTS returned no audio_data")?;
                Ok(super::telephony::node_base64(data).unwrap_or_default())
            }
            // The local engines write WAV whatever was asked.
            Self::Kokoro { voice: own } => {
                super::local::kokoro(
                    text,
                    voice
                        .voice
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .or(own.as_deref()),
                    voice.speed,
                )
                .await
            }
            Self::Piper { model_path } => super::local::piper(model_path, text, voice.speed).await,
            Self::Whisper { .. } | Self::FasterWhisper(_) => {
                Err("not a text-to-speech engine".into())
            }
        }
    }

    /// `engine.getVoices()`.
    async fn voices(&self) -> Result<Vec<String>, String> {
        match self {
            Self::Compatible { ep, config, .. } => {
                if let Some(v) = config
                    .get("voices")
                    .and_then(Value::as_array)
                    .filter(|v| !v.is_empty())
                {
                    return Ok(v
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect());
                }
                let Ok(target) = ep.url("/audio/voices") else {
                    return Ok(vec![]);
                };
                let mut req = http().get(target);
                for (k, v) in &ep.headers {
                    req = req.header(k, v);
                }
                let Ok(res) = req.send().await else {
                    return Ok(vec![]);
                };
                if !res.status().is_success() {
                    return Ok(vec![]);
                }
                let raw: Value = res.json().await.unwrap_or(Value::Null);
                let list = if raw.is_array() {
                    raw
                } else {
                    ["voices", "data", "items"]
                        .iter()
                        .find_map(|k| raw.get(k).filter(|v| !v.is_null()).cloned())
                        .unwrap_or_else(|| json!([]))
                };
                Ok(list
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(o) => ["id", "voice_id", "name"]
                            .iter()
                            .find_map(|k| o.get(*k).filter(|x| !x.is_null()))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        _ => None,
                    })
                    .filter(|s| !s.is_empty())
                    .collect())
            }
            Self::OpenAi { .. } => Ok(OPENAI_VOICES.iter().map(|&v| v.to_owned()).collect()),
            Self::Mistral { key, .. } => {
                let res = http()
                    .get(format!("{}/v1/audio/voices", mistral_base()))
                    .bearer_auth(key)
                    .send()
                    .await
                    .map_err(net_err)?;
                if !res.status().is_success() {
                    return Ok(vec![]);
                }
                let raw: Value = res.json().await.map_err(net_err)?;
                Ok(raw["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["id"].as_str().map(str::to_owned))
                    .collect())
            }
            Self::Kokoro { .. } => Ok(super::local::kokoro_voices().await),
            Self::Piper { .. } => Ok(super::local::piper_voices()),
            Self::Whisper { .. } | Self::FasterWhisper(_) => Ok(vec![]),
        }
    }
}

/// compatible.ts `speechRequestBody`.
fn speech_request_body(
    model: &str,
    config: &Map<String, Value>,
    voice: &Voice,
    text: &str,
    format: &str,
) -> Value {
    let describe = voice
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let mode = config
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("field");
    let input = match describe {
        Some(d) if mode == "prefix" => format!("({}){text}", d.replace(['(', ')'], " ").trim()),
        _ => text.to_owned(),
    };
    let mut body = Map::new();
    body.insert("model".into(), model.into());
    body.insert("input".into(), input.into());
    body.insert(
        "voice".into(),
        voice
            .voice
            .as_deref()
            .filter(|v| !v.is_empty())
            .or_else(|| str_of(config, "voice"))
            .unwrap_or("default")
            .into(),
    );
    body.insert("response_format".into(), format.into());
    // `...config.extraBody, ...options.extraBody`: the same object twice.
    if let Some(extra) = config.get("extraBody").and_then(Value::as_object) {
        for (k, v) in extra {
            body.insert(k.clone(), v.clone());
        }
    }
    if let Some(d) = describe.filter(|_| mode == "field") {
        body.insert("instructions".into(), d.into());
    }
    if let Some((data, mime)) = &voice.ref_audio
        && config.get("cloning") != Some(&Value::Bool(false))
    {
        let b64 = base64::engine::general_purpose::STANDARD.encode(data);
        body.insert(
            "ref_audio".into(),
            format!("data:{mime};base64,{b64}").into(),
        );
        if let Some(t) = voice.ref_text.as_deref().filter(|t| !t.is_empty()) {
            body.insert("ref_text".into(), t.into());
        }
    }
    if let Some(s) = voice
        .speed
        .filter(|s| *s != 0.0 && (*s - 1.0).abs() > f64::EPSILON)
        && config.get("speed") != Some(&Value::Bool(false))
    {
        body.insert("speed".into(), s.into());
    }
    Value::Object(body)
}

/// `CONTENT_TYPES` / `contentTypeOf`.
fn content_type(format: &str, row: &ModelConfigRow, engine: &Engine) -> String {
    match format {
        "mp3" => "audio/mpeg".into(),
        "wav" => "audio/wav".into(),
        "opus" | "ogg" => "audio/ogg".into(),
        "flac" => "audio/flac".into(),
        _ => {
            let rate = match engine {
                Engine::OpenAi { .. } => json!(24_000),
                Engine::Compatible { config, .. } => config
                    .get("sampleRate")
                    .filter(|r| !r.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!(24_000)),
                _ => speech::speech_config(row)
                    .get("sampleRate")
                    .filter(|r| !r.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!(24_000)),
            };
            format!("audio/L16;rate={rate};channels=1")
        }
    }
}

/// `speechCost(row, type, units)`; `None` is unknown.
fn speech_cost(
    row: &ModelConfigRow,
    transcription: bool,
    units: &Map<String, Value>,
) -> Option<f64> {
    let pricing = row.metadata.get("pricing");
    if row.provider == LOCAL_AUDIO
        || pricing
            .and_then(|p| p.get("free"))
            .is_some_and(|f| f.as_bool() == Some(true))
        || speech::runs_locally(row)
    {
        return Some(0.0);
    }
    let id = row.model_id.to_lowercase();
    let priced = |key: &str| pricing.and_then(|p| p.get(key)).and_then(Value::as_f64);
    if transcription {
        let per_minute = priced("perAudioMinute").or_else(|| {
            if id.contains("gpt-4o-mini-transcribe") {
                Some(0.003)
            } else if id.contains("whisper-1") || id.contains("gpt-4o-transcribe") {
                Some(0.006)
            } else if id.contains("voxtral") {
                Some(0.001)
            } else {
                None
            }
        })?;
        return units
            .get("seconds")
            .and_then(Value::as_f64)
            .map(|s| per_minute * s / 60.0);
    }
    let per_million = priced("perMillionChars").or_else(|| {
        if id.contains("tts-1-hd") {
            Some(30.0)
        } else if id.contains("tts-1") || id.contains("gpt-4o-mini-tts") {
            Some(15.0)
        } else if regex::Regex::new("voxtral.*tts").is_ok_and(|r| r.is_match(&id)) {
            Some(16.0)
        } else {
            None
        }
    })?;
    units
        .get("characters")
        .and_then(Value::as_f64)
        .map(|c| per_million * c / 1_000_000.0)
}

impl Speech<'_> {
    /// `rowApiKey(row)`, else the provider's install key.
    async fn cloud_key(&self, row: &ModelConfigRow, who: &str) -> Result<String, String> {
        if let Some(r) = row.api_key_ref.as_deref().filter(|r| !r.is_empty()) {
            return self
                .custom_key(r)
                .await
                .ok_or_else(|| format!("The key \"{r}\" of model \"{}\" is not set.", row.name));
        }
        let (var, entry, label) = if who == "mistral" {
            ("MISTRAL_API_KEY", "mistral_api_key", "Mistral")
        } else {
            ("OPENAI_API_KEY", "openai_api_key", "OpenAI")
        };
        match std::env::var(var).ok().filter(|v| !v.is_empty()) {
            Some(k) => Ok(k),
            None => self.system_secret(entry).await.ok_or_else(|| {
                format!("{label} API key not available. Set {var} or store it in the vault.")
            }),
        }
    }

    /// `speechEndpointOf(row)`.
    async fn endpoint_of(&self, row: &ModelConfigRow) -> Result<Endpoint, String> {
        let endpoint = row
            .endpoint
            .as_deref()
            .filter(|e| !e.is_empty())
            .ok_or_else(|| format!("Model \"{}\" has no endpoint URL.", row.name))?;
        let trimmed = endpoint.trim_end_matches('/');
        let versioned = regex::Regex::new(r"/v\d+$").is_ok_and(|r| r.is_match(trimmed));
        let base = if versioned {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/v1")
        };
        let custom = row.metadata.get("customProvider");
        let mut headers: Vec<(String, String)> = custom
            .and_then(|c| c.get("extraHeaders"))
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
            .collect();
        let mut query = Vec::new();
        if let Some(r) = row.api_key_ref.as_deref().filter(|r| !r.is_empty()) {
            let key = self
                .custom_key(r)
                .await
                .ok_or_else(|| format!("The key \"{r}\" of model \"{}\" is not set.", row.name))?;
            let auth = custom.and_then(|c| c.get("auth"));
            let field = |k: &str| {
                auth.and_then(|a| a.get(k))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            };
            match (
                auth.and_then(|a| a.get("type")).and_then(Value::as_str),
                field("headerName"),
                field("paramName"),
            ) {
                (Some("header"), Some(h), _) => headers.push((h.to_owned(), key)),
                (Some("query"), _, Some(p)) => query.push((p.to_owned(), key)),
                _ => headers.push(("Authorization".into(), format!("Bearer {key}"))),
            }
        }
        Ok(Endpoint {
            base,
            headers,
            query,
        })
    }

    /// `sttEngineFor` / `ttsEngineFor` for `row`.
    async fn engine_for(&self, row: &ModelConfigRow, dir: Dir) -> Result<Engine, String> {
        let model_path = row
            .metadata
            .get("modelPath")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let config = speech::speech_config(row);
        Ok(match speech::engine_kind(row) {
            Some(Kind::Whisper) if dir == Dir::Stt => Engine::Whisper {
                model_path: model_path.map_or_else(super::local::whisper_model_path, str::to_owned),
            },
            Some(Kind::FasterWhisper) if dir == Dir::Stt => {
                Engine::FasterWhisper(super::local::FasterWhisper {
                    model: row
                        .model_id
                        .strip_prefix("faster-whisper:")
                        .filter(|m| !m.is_empty())
                        .unwrap_or("small")
                        .to_owned(),
                    device: str_of(&config, "device").unwrap_or("auto").to_owned(),
                    compute: str_of(&config, "computeType").map(str::to_owned),
                })
            }
            Some(Kind::Kokoro) if dir == Dir::Tts => Engine::Kokoro {
                voice: row
                    .model_id
                    .strip_prefix("kokoro:")
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned),
            },
            Some(Kind::Piper) if dir == Dir::Tts => Engine::Piper {
                model_path: model_path.map_or_else(
                    // Node's own default, `~` and all.
                    || {
                        format!(
                            "~/.local/share/piper/voices/{}.onnx",
                            row.model_id.strip_prefix("piper:").unwrap_or_default()
                        )
                    },
                    str::to_owned,
                ),
            },
            Some(Kind::Compatible) => Engine::Compatible {
                ep: self.endpoint_of(row).await?,
                model: row.model_id.clone(),
                config: speech::speech_config(row),
            },
            Some(Kind::Openai) => Engine::OpenAi {
                key: self.cloud_key(row, "openai").await?,
                // The batch path uses the row's model; `streamingModel` is the live socket's.
                model: row.model_id.clone(),
                extra: extra_body(row),
            },
            Some(Kind::Mistral) => Engine::Mistral {
                key: self.cloud_key(row, "mistral").await?,
                model: row.model_id.clone(),
                extra: extra_body(row),
            },
            _ => {
                let what = if dir == Dir::Stt {
                    "speech-to-text"
                } else {
                    "text-to-speech"
                };
                return Err(format!(
                    "Model \"{}\" ({}/{}) is not a {what} engine this install can run.",
                    row.name, row.provider, row.model_id
                ));
            }
        })
    }

    /// `refusalFor(row, req)`: why `row` may not take this session's content.
    pub(crate) async fn refusal(
        &self,
        row: &ModelConfigRow,
        session: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        if row.provider == LOCAL_AUDIO {
            return Ok(None);
        }
        let c = crate::routes::settings::ctx(self.state).await?;
        let modules = c.get("modules.enabled").await?;
        let on = modules
            .as_array()
            .is_some_and(|m| m.iter().any(|v| v.as_str() == Some("protection")));
        if !on {
            return Ok(None);
        }
        // `carriedLevel`: no content read in a request, so the session's own;
        // a level that cannot be read counts as 4.
        let level = match session.filter(|s| !s.is_empty()) {
            None => 1,
            Some(s) if !crate::pipeline::workspace::is_uuid(s) => 4,
            Some(s) => sqlx::query_scalar::<_, Option<i16>>(
                "SELECT protection_level FROM sessions WHERE id = $1::uuid",
            )
            .bind(s)
            .fetch_optional(self.db)
            .await
            .map_or(Some(4), |l| l.flatten().map(i64::from).or(Some(1)))
            .unwrap_or(1)
            .max(1),
        };
        if level < 3 || speech::runs_locally(row) {
            return Ok(None);
        }
        let label = LEVEL_LABELS[usize::try_from(level.clamp(1, 4) - 1).unwrap_or(0)];
        Ok(Some(format!(
            "This conversation holds {} content (protection level {level}), which stays on local models, and {} is not a local model. Bind a local model (Models page) or start a new conversation for other work.",
            label.to_lowercase(),
            row.model_id
        )))
    }

    /// `recordSpeechUsage(row, type, req, units, failed)`: a `cost_log` row;
    /// a failure is logged, never raised.
    pub(crate) async fn record_usage(
        &self,
        row: &ModelConfigRow,
        transcription: bool,
        req: &SpeechReq<'_>,
        units: Map<String, Value>,
        failed: bool,
    ) {
        let cost = if failed {
            None
        } else {
            speech_cost(row, transcription, &units)
        };
        let attributed = req.user.filter(|u| crate::pipeline::workspace::is_uuid(u));
        let mut metadata = units;
        metadata.insert("provider".into(), row.provider.clone().into());
        metadata.insert("actualModel".into(), row.model_id.clone().into());
        metadata.insert("incomplete".into(), failed.into());
        metadata.insert("unattributed".into(), attributed.is_none().into());
        let request_type = if transcription {
            "transcription"
        } else {
            "speech"
        };
        let logged = self
            .registry
            .log_usage_with_cost(
                &UsageCall {
                    user_id: attributed.unwrap_or(SYSTEM_USAGE_USER),
                    model_name: &row.name,
                    input_tokens: 0,
                    output_tokens: 0,
                    provider: Some(&row.provider),
                    lookup_by_model_id: false,
                },
                octipus_models::UsageOptions {
                    session_id: req.session.map(str::to_owned),
                    request_type: Some(request_type.into()),
                    metadata: Some(metadata),
                    reported_cost: cost.map(Value::from),
                    usage_available: Some(false),
                    funding: Some(octipus_models::Funding::Own),
                    ..Default::default()
                },
            )
            .await;
        if let Err(err) = logged {
            tracing::warn!(%err, model = %row.name, "Speech usage could not be recorded");
        }
    }

    /// The lane's candidates as `transcribeWithLane` / `synthesizeWithLane`
    /// start: none bound is `NotConfigured` (or the hosted-keys refusal).
    async fn lane_rows(
        &self,
        dir: Dir,
        req: &SpeechReq<'_>,
        hosted_refusal: &str,
    ) -> Result<Result<Vec<ModelConfigRow>, LaneError>, Failure> {
        let rows = match self
            .candidates(dir, req.overriding, req.allow_hosted)
            .await?
        {
            Ok(r) => r,
            Err(e) => return Ok(Err(LaneError::Failed(e))),
        };
        if rows.is_empty() {
            if !req.allow_hosted {
                return Ok(Err(LaneError::Failed(hosted_refusal.into())));
            }
            return Ok(Err(LaneError::NotConfigured));
        }
        Ok(Ok(rows))
    }

    /// `voice.language`, else `en`.
    async fn language(&self) -> Result<String, Failure> {
        let c = crate::routes::settings::ctx(self.state).await?;
        Ok(c.get("voice.language")
            .await?
            .as_str()
            .filter(|l| !l.is_empty())
            .unwrap_or("en")
            .to_owned())
    }

    /// `transcribeWithLane(audio, req)`: primary, then backup.
    pub(crate) async fn transcribe_with_lane(
        &self,
        audio: &[u8],
        req: &SpeechReq<'_>,
        format: Option<&str>,
        interim: bool,
    ) -> Result<Result<Heard, LaneError>, Failure> {
        let rows = match self
            .lane_rows(Dir::Stt, req, "Hosted transcription uses the install's keys, which this account may not use; bind a local engine for it.")
            .await?
        {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let lang = self.language().await?;
        let mut errors: Vec<String> = Vec::new();
        for row in rows {
            if let Err(why) = self.available(&row).await {
                errors.push(format!("{}: {why}", row.name));
                continue;
            }
            if let Some(why) = self.refusal(&row, req.session).await? {
                errors.push(format!("{}: {why}", row.name));
                continue;
            }
            // `transcribeAs`: a clip of a known format goes as `audio.<format>`.
            let ext: String = format
                .unwrap_or_default()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
                .to_lowercase();
            let name = if ext.is_empty() {
                format!("stt-{}.wav", uuid::Uuid::new_v4())
            } else {
                format!("audio.{ext}")
            };
            let result = match self.engine_for(&row, Dir::Stt).await {
                Ok(engine) => engine.transcribe(audio, &name, &lang).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(t) => {
                    if !interim {
                        // Billed by the clip's length; a local engine by what it reports.
                        let seconds = if row.provider == LOCAL_AUDIO {
                            Some(t.duration)
                        } else {
                            probe_seconds(audio, format).await
                        };
                        let mut units = Map::new();
                        if let Some(s) = seconds {
                            units.insert("seconds".into(), s.round().into());
                        }
                        self.record_usage(&row, true, req, units, false).await;
                    }
                    if !errors.is_empty() {
                        tracing::warn!(using = %row.name, failed = ?errors, "Transcribed with the backup engine");
                    }
                    return Ok(Ok(Heard {
                        text: t.text,
                        language: t.language,
                        duration: t.duration,
                        model: row.name,
                    }));
                }
                Err(e) => {
                    let mut units = Map::new();
                    units.insert("seconds".into(), 0.into());
                    self.record_usage(&row, true, req, units, true).await;
                    errors.push(format!("{}: {e}", row.name));
                }
            }
        }
        Ok(Err(LaneError::Failed(format!(
            "Transcription failed: {}",
            errors.join("; ")
        ))))
    }

    /// `voiceForRow(row, index, req)`; `Err` is what Node throws.
    async fn voice_for_row(
        &self,
        c: &Ctx<'_>,
        row: &ModelConfigRow,
        index: usize,
        req: &SpeakReq<'_>,
    ) -> Result<Result<Voice, String>, Failure> {
        let overrides = |mut v: Voice| {
            if let Some(i) = req.instructions.filter(|i| !i.is_empty()) {
                v.instructions = Some(match v.instructions.as_deref().filter(|x| !x.is_empty()) {
                    Some(own) => format!("{own}. {i}"),
                    None => i.to_owned(),
                });
            }
            if let Some(s) = req.speed.filter(|s| *s != 0.0) {
                v.speed = Some(s);
            }
            v
        };
        let named = req.profile.or(req.voice).filter(|n| !n.is_empty());
        if let Some(n) = named {
            let profile = profiles::get(c, n).await?;
            if let Some(p) = req.profile.filter(|p| !p.is_empty())
                && profile.is_none()
            {
                return Ok(Err(format!("No voice profile named \"{p}\".")));
            }
            if let Some(pr) = profile {
                return Ok(Ok(overrides(
                    profile_voice_for(&pr, row).await?.unwrap_or_default(),
                )));
            }
            return Ok(Ok(overrides(if index == 0 {
                Voice {
                    voice: req.voice.map(str::to_owned),
                    ..Voice::default()
                }
            } else {
                Voice::default()
            })));
        }
        let active = profiles::active_name(c).await?;
        if !active.is_empty()
            && let Some(pr) = profiles::get(c, &active).await?
            && let Some(v) = profile_voice_for(&pr, row).await?
        {
            return Ok(Ok(overrides(v)));
        }
        let legacy = if row.topic_roles.get("speech").and_then(Value::as_str) == Some("primary") {
            c.get("voice.ttsVoice")
                .await?
                .as_str()
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        Ok(Ok(overrides(Voice {
            voice: legacy,
            ..Voice::default()
        })))
    }

    /// `synthesizeWithLane(text, req)`: primary, then backup.
    pub(crate) async fn synthesize_with_lane(
        &self,
        text: &str,
        req: &SpeechReq<'_>,
        speak: &SpeakReq<'_>,
    ) -> Result<Result<Spoken, LaneError>, Failure> {
        let rows = match self
            .lane_rows(Dir::Tts, req, "Speech synthesis here uses the install's keys, which this account may not use; bind a local engine for it.")
            .await?
        {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let c = crate::routes::settings::ctx(self.state).await?;
        let mut errors: Vec<String> = Vec::new();
        for (index, row) in rows.into_iter().enumerate() {
            if let Err(why) = self.available(&row).await {
                errors.push(format!("{}: {why}", row.name));
                continue;
            }
            let formats: Vec<String> = speech::formats(&row)
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let format = speak
                .format
                .filter(|f| formats.iter().any(|x| x == f))
                .map_or_else(
                    || formats.first().cloned().unwrap_or_default(),
                    str::to_owned,
                );
            if speak.strict_format
                && let Some(wanted) = speak.format
                && format != wanted
            {
                errors.push(format!(
                    "{}: writes {} only, not {wanted}",
                    row.name,
                    formats.join("/")
                ));
                continue;
            }
            if let Some(why) = self.refusal(&row, req.session).await? {
                errors.push(format!("{}: {why}", row.name));
                continue;
            }
            let attempt = async {
                let mut voice = self
                    .voice_for_row(&c, &row, index, speak)
                    .await?
                    .map_err(Fail::Said)?;
                if voice.voice.as_deref().is_none_or(str::is_empty) {
                    voice.voice = speech::speech_config(&row)
                        .get("voice")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                let engine = self.engine_for(&row, Dir::Tts).await.map_err(Fail::Said)?;
                let audio = engine
                    .synthesize(text, &voice, &format)
                    .await
                    .map_err(Fail::Said)?;
                Ok::<_, Fail>((audio, content_type(&format, &row, &engine)))
            };
            match attempt.await {
                Ok((audio, ct)) => {
                    let mut units = Map::new();
                    units.insert("characters".into(), text.encode_utf16().count().into());
                    self.record_usage(&row, false, req, units, false).await;
                    if !errors.is_empty() {
                        tracing::warn!(using = %row.name, failed = ?errors, "Spoke with the backup engine");
                    }
                    return Ok(Ok(Spoken {
                        audio,
                        format,
                        content_type: ct,
                        model: row.name,
                    }));
                }
                Err(Fail::Db(f)) => return Err(f),
                Err(Fail::Said(e)) => {
                    let mut units = Map::new();
                    units.insert("characters".into(), 0.into());
                    self.record_usage(&row, false, req, units, true).await;
                    errors.push(format!("{}: {e}", row.name));
                }
            }
        }
        Ok(Err(LaneError::Failed(format!(
            "Speech synthesis failed: {}",
            errors.join("; ")
        ))))
    }

    /// `speechVoices(req)`: the voices the picked Speech engine offers.
    pub(crate) async fn speech_voices(
        &self,
        req: &SpeechReq<'_>,
    ) -> Result<Result<(String, Vec<String>), String>, Failure> {
        let row = match self.pick_for(Dir::Tts, req).await? {
            Ok(r) => r,
            Err((e, _)) => return Ok(Err(e)),
        };
        let engine = match self.engine_for(&row, Dir::Tts).await {
            Ok(e) => e,
            Err(e) => return Ok(Err(e)),
        };
        Ok(engine.voices().await.map(|v| (row.name, v)))
    }

    /// `pickSpeechRow(direction, req)` with the protection refusal.
    pub(crate) async fn pick_for(
        &self,
        dir: Dir,
        req: &SpeechReq<'_>,
    ) -> Result<Result<ModelConfigRow, (String, bool)>, Failure> {
        let rows = match self
            .candidates(dir, req.overriding, req.allow_hosted)
            .await?
        {
            Ok(r) => r,
            Err(e) => return Ok(Err((e, false))),
        };
        if rows.is_empty() {
            if !req.allow_hosted {
                return Ok(Err(("Speech here uses the install's keys, which this account may not use; bind a local engine for it.".into(), false)));
            }
            return Ok(Err((dir.not_configured().into(), true)));
        }
        let mut reasons = Vec::new();
        for row in rows {
            if let Err(why) = self.available(&row).await {
                reasons.push(format!("{}: {why}", row.name));
                continue;
            }
            if let Some(why) = self.refusal(&row, req.session).await? {
                reasons.push(format!("{}: {why}", row.name));
                continue;
            }
            if !reasons.is_empty() {
                tracing::warn!(using = %row.name, skipped = ?reasons, "Using the {} backup", dir.lane());
            }
            return Ok(Ok(row));
        }
        Ok(Err((
            format!("No {} engine can run: {}", dir.lane(), reasons.join("; ")),
            false,
        )))
    }

    /// One window of a windowed stream (an engine without a realtime
    /// socket): the window's text, non-speech removed.
    pub(crate) async fn transcribe_window(
        &self,
        row: &ModelConfigRow,
        pcm: &[u8],
    ) -> Result<String, String> {
        let lang = self.language().await.map_err(|e| e.to_string())?;
        match self.engine_for(row, Dir::Stt).await? {
            Engine::Compatible { ep, model, .. } => {
                let raw = Engine::compatible_post(
                    &ep,
                    &model,
                    Some(&lang),
                    &pcm16k_mono_to_wav(pcm),
                    "audio.wav",
                )
                .await?;
                Ok(strip_non_speech(raw["text"].as_str().unwrap_or_default())
                    .trim()
                    .to_owned())
            }
            // A conformant WAV: whisper.cpp reads it without ffmpeg.
            Engine::Whisper { model_path } => {
                Ok(
                    super::local::whisper(&model_path, &pcm16k_mono_to_wav(pcm), &lang)
                        .await?
                        .text,
                )
            }
            Engine::FasterWhisper(fw) => Ok(fw.send(&lang, pcm).await?.text),
            _ => Err(format!(
                "Model \"{}\" ({}/{}) is not a speech-to-text engine this install can run.",
                row.name, row.provider, row.model_id
            )),
        }
    }

    /// `warmSpeechEngines(req)`: a quarter second of silence through a local
    /// Transcription engine, so its model is loaded before the first turn.
    /// Cloud engines and speech servers are left alone; nothing is recorded.
    pub(crate) async fn warm_up(&self, req: &SpeechReq<'_>) -> Result<(), String> {
        let Ok(Ok(row)) = self.pick_for(Dir::Stt, req).await else {
            return Ok(());
        };
        if row.provider != LOCAL_AUDIO {
            return Ok(());
        }
        let lang = self.language().await.map_err(|e| e.to_string())?;
        let engine = self.engine_for(&row, Dir::Stt).await?;
        engine
            .transcribe(&pcm16k_mono_to_wav(&[0u8; 8000]), "audio.wav", &lang)
            .await
            .map(|_| ())
    }

    /// The realtime socket of a live engine (`engine.live`), or `None` for
    /// one that transcribes fixed windows. `silence_ms`: the pause that ends
    /// a turn of the conversation (`NeMo` ends its utterances sooner).
    pub(crate) async fn live_protocol(
        &self,
        row: &ModelConfigRow,
        silence_ms: Option<f64>,
    ) -> Result<Option<super::live::Protocol>, String> {
        let lang = self.language().await.map_err(|e| e.to_string())?;
        let speech = row.metadata.get("speech");
        let streaming = speech
            .and_then(|s| s.get("streamingModel"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty());
        Ok(match self.engine_for(row, Dir::Stt).await? {
            Engine::Mistral { key, .. } => Some(super::live::mistral(
                &mistral_base(),
                &key,
                streaming.unwrap_or("voxtral-mini-transcribe-realtime-2602"),
            )),
            Engine::OpenAi { key, .. } => Some(super::live::openai_cloud(
                &openai_base(),
                &key,
                streaming.unwrap_or(&row.model_id),
                &lang,
            )),
            Engine::Compatible { ep, model, config } => {
                // Unset: `voice.endpointSilenceMs`, when it is usable.
                let silence = if let Some(s) = silence_ms {
                    Some(s)
                } else {
                    let c = crate::routes::settings::ctx(self.state)
                        .await
                        .map_err(|e| e.to_string())?;
                    let v = c
                        .get("voice.endpointSilenceMs")
                        .await
                        .map_err(|e| e.to_string())?;
                    let n = match &v {
                        Value::Number(n) => n.as_f64(),
                        Value::String(s) => s.trim().parse().ok(),
                        _ => None,
                    };
                    n.filter(|n| n.is_finite() && *n > 0.0)
                };
                super::live::compatible(&ep, &model, &config, &lang, silence)?
            }
            _ => None,
        })
    }
}

/// `SpeechStream`: mono s16le PCM as it is generated. Dropping `chunks`
/// stops the request behind it (`return()`); usage is recorded when the
/// stream ends either way.
pub(crate) struct SpeechStream {
    pub(crate) sample_rate: u32,
    pub(crate) chunks: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
}

/// Where a stream's PCM comes from.
enum Source {
    /// A response body read as it arrives: raw samples or `speech.audio.delta` events.
    Body {
        res: reqwest::Response,
        sse: bool,
        carry: Vec<u8>,
        pending: String,
        ready: std::collections::VecDeque<Vec<u8>>,
    },
    /// A whole WAV's samples, handed over in one piece.
    Once(Option<Vec<u8>>),
}

impl Source {
    fn body(res: reqwest::Response) -> Self {
        let sse = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("text/event-stream"));
        Self::Body {
            res,
            sse,
            carry: vec![],
            pending: String::new(),
            ready: std::collections::VecDeque::new(),
        }
    }

    /// The next even-length piece of PCM (`evenPcm`), or `None` at the end.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Self::Body {
            res,
            sse,
            carry,
            pending,
            ready,
        } = self
        else {
            let Self::Once(once) = self else {
                return Ok(None);
            };
            return Ok(once.take());
        };
        loop {
            if let Some(raw) = ready.pop_front() {
                let mut data = std::mem::take(carry);
                data.extend_from_slice(&raw);
                let even = data.len() & !1;
                *carry = data.split_off(even);
                if even > 0 {
                    return Ok(Some(data));
                }
                continue;
            }
            let Some(chunk) = res.chunk().await.map_err(net_err)? else {
                return Ok(None);
            };
            if chunk.is_empty() {
                continue;
            }
            if !*sse {
                ready.push_back(chunk.to_vec());
                continue;
            }
            // compatible.ts `sseAudio`.
            pending.push_str(&String::from_utf8_lossy(&chunk));
            let sep = &*SSE_SEP;
            while let Some(m) = sep.find(pending) {
                let event = pending[..m.start()].to_owned();
                pending.replace_range(..m.end(), "");
                let data: String = event
                    .split('\n')
                    .map(|l| l.trim_end_matches('\r'))
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim)
                    .collect();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(&data) else {
                    continue; // a keep-alive comment or a partial frame
                };
                if let Some(e) = parsed.get("error").filter(|e| !e.is_null()) {
                    let msg = e.as_str().map_or_else(
                        || e["message"].as_str().unwrap_or("unknown error").to_owned(),
                        str::to_owned,
                    );
                    return Err(format!("Speech synthesis failed: {msg}"));
                }
                let audio = parsed
                    .get("audio")
                    .filter(|a| !a.is_null())
                    .or_else(|| parsed.get("delta"))
                    .and_then(Value::as_str)
                    .filter(|a| !a.is_empty());
                if let Some(a) = audio {
                    ready.push_back(super::telephony::node_base64(a).unwrap_or_default());
                }
            }
        }
    }
}

impl Engine {
    /// `streamPcm` of an engine that streams, with its rate; `None` for the others.
    async fn stream_pcm(&self, text: &str, voice: &Voice) -> Option<Result<(u32, Source), String>> {
        match self {
            Self::OpenAi { key, model, extra } => Some(
                async {
                    let target = cloud_url(&openai_base(), "/v1/audio/speech")?;
                    let mut body = json!({
                        "model": model, "input": text,
                        "voice": voice.voice.as_deref().filter(|v| !v.is_empty()).unwrap_or("alloy"),
                        "response_format": "pcm",
                    });
                    if let Some(i) = voice.instructions.as_deref().filter(|i| !i.is_empty()) {
                        body["instructions"] = i.into();
                    }
                    if let Some(s) = voice
                        .speed
                        .filter(|s| *s != 0.0 && (*s - 1.0).abs() > f64::EPSILON)
                    {
                        body["speed"] = s.into();
                    }
                    spread(&mut body, extra);
                    let res = send(
                        http()
                            .post(target.clone())
                            .bearer_auth(key)
                            .header("content-type", "application/json")
                            .body(body.to_string()),
                        &target,
                    )
                    .await?;
                    if !res.status().is_success() {
                        return Err(cloud_failure("OpenAI TTS", res).await);
                    }
                    Ok((24_000, Source::body(res)))
                }
                .await,
            ),
            Self::Compatible { ep, model, config }
                if config.get("streams").is_some_and(|v| {
                    !matches!(v, Value::Null | Value::Bool(false))
                }) =>
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rate = config
                    .get("sampleRate")
                    .and_then(Value::as_f64)
                    .map_or(24_000, |r| r as u32);
                Some(
                    async {
                        let target = ep.url("/audio/speech")?;
                        let mut body = speech_request_body(model, config, voice, text, "pcm");
                        body["stream"] = true.into();
                        let mut req = http().post(target.clone());
                        for (k, v) in &ep.headers {
                            req = req.header(k, v);
                        }
                        let res = send(
                            req.header("content-type", "application/json")
                                .body(body.to_string()),
                            &target,
                        )
                        .await?;
                        if !res.status().is_success() {
                            return Err(failure("Speech synthesis", res).await);
                        }
                        Ok((rate, Source::body(res)))
                    }
                    .await,
                )
            }
            _ => None,
        }
    }
}

/// `streamSpeechWithLane(text, req)`: speech that can be played while the
/// rest is generated. An engine that fails before its first audio falls to
/// the backup; after it, the stream fails.
#[allow(clippy::too_many_lines)]
pub(crate) async fn stream_speech_with_lane(
    state: &std::sync::Arc<crate::AppState>,
    text: &str,
    req: &SpeechReq<'_>,
) -> Result<Result<SpeechStream, LaneError>, Failure> {
    let sp = Speech::new(state)?;
    let rows = match sp
        .lane_rows(Dir::Tts, req, "Speech synthesis here uses the install's keys, which this account may not use; bind a local engine for it.")
        .await?
    {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let c = crate::routes::settings::ctx(state).await?;
    let mut errors: Vec<String> = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        if let Err(why) = sp.available(&row).await {
            errors.push(format!("{}: {why}", row.name));
            continue;
        }
        if let Some(why) = sp.refusal(&row, req.session).await? {
            errors.push(format!("{}: {why}", row.name));
            continue;
        }
        let attempt = async {
            let formats: Vec<String> = speech::formats(&row)
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let mut voice = sp
                .voice_for_row(&c, &row, index, &SpeakReq::default())
                .await?
                .map_err(Fail::Said)?;
            if voice.voice.as_deref().is_none_or(str::is_empty) {
                voice.voice = speech::speech_config(&row)
                    .get("voice")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            let engine = sp.engine_for(&row, Dir::Tts).await.map_err(Fail::Said)?;
            let (rate, mut source) = if let Some(s) = engine.stream_pcm(text, &voice).await {
                s.map_err(Fail::Said)?
            } else {
                if !formats.iter().any(|f| f == "wav") {
                    return Err(Fail::Said(format!(
                        "writes {} only; a live voice needs WAV or a PCM stream",
                        formats.join("/")
                    )));
                }
                let wav = engine
                    .synthesize(text, &voice, "wav")
                    .await
                    .map_err(Fail::Said)?;
                let (rate, pcm) = super::media::parse_wav(&wav).map_err(Fail::Said)?;
                (rate, Source::Once(Some(pcm)))
            };
            // The first audio decides.
            let first = source.next().await.map_err(Fail::Said)?;
            Ok::<_, Fail>((rate, source, first))
        };
        match attempt.await {
            Ok((sample_rate, mut source, first)) => {
                if !errors.is_empty() {
                    tracing::warn!(using = %row.name, failed = ?errors, "Speaking with the backup engine");
                }
                let (tx, chunks) = tokio::sync::mpsc::channel(4);
                let state = std::sync::Arc::clone(state);
                let (user, session) = (req.user.map(str::to_owned), req.session.map(str::to_owned));
                let characters = text.encode_utf16().count();
                tokio::spawn(async move {
                    let mut next = first;
                    let failed = loop {
                        let Some(chunk) = next else { break false };
                        // Nobody reads any more (`return()`): the request stops here.
                        if tx.send(Ok(chunk)).await.is_err() {
                            break false;
                        }
                        match source.next().await {
                            Ok(n) => next = n,
                            Err(e) => {
                                let _ = tx.send(Err(e)).await;
                                break true;
                            }
                        }
                    };
                    drop(source);
                    if let Ok(sp) = Speech::new(&state) {
                        let req = SpeechReq {
                            user: user.as_deref(),
                            session: session.as_deref(),
                            ..SpeechReq::default()
                        };
                        let mut units = Map::new();
                        units.insert(
                            "characters".into(),
                            (if failed { 0 } else { characters }).into(),
                        );
                        sp.record_usage(&row, false, &req, units, failed).await;
                    }
                });
                return Ok(Ok(SpeechStream {
                    sample_rate,
                    chunks,
                }));
            }
            Err(Fail::Db(f)) => return Err(f),
            Err(Fail::Said(e)) => {
                let mut units = Map::new();
                units.insert("characters".into(), 0.into());
                sp.record_usage(&row, false, req, units, true).await;
                errors.push(format!("{}: {e}", row.name));
            }
        }
    }
    Ok(Err(LaneError::Failed(format!(
        "Speech synthesis failed: {}",
        errors.join("; ")
    ))))
}

/// A lane attempt's failure: the engine's message, or the database.
enum Fail {
    Said(String),
    Db(Failure),
}

impl From<Failure> for Fail {
    fn from(f: Failure) -> Self {
        Self::Db(f)
    }
}

/// `profileVoiceFor(profile, row)`: none when the profile is for another engine.
async fn profile_voice_for(
    p: &profiles::Profile,
    row: &ModelConfigRow,
) -> Result<Option<Voice>, Failure> {
    if let Some(m) = str_of(p, "model")
        && m != row.name
    {
        return Ok(None);
    }
    Ok(Some(Voice {
        voice: str_of(p, "voice").map(str::to_owned),
        instructions: str_of(p, "instructions").map(str::to_owned),
        ref_audio: profiles::clip(p).await?,
        ref_text: str_of(p, "refText").map(str::to_owned),
        speed: p.get("speed").and_then(Value::as_f64),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_match_node() {
        assert_eq!(speech_language(Some("en-US")).as_deref(), Some("en"));
        assert_eq!(speech_language(Some("de_DE")).as_deref(), Some("de"));
        assert_eq!(speech_language(Some("auto")), None);
        assert_eq!(speech_language(Some("english")), None);
        assert_eq!(speech_language(None), None);
        assert_eq!(
            strip_non_speech("hi [BLANK_AUDIO] there (silence) ok"),
            "hi there ok"
        );
        assert_eq!(js_head("a😀b", 2), "a");
        assert_eq!(last_chars("abcäöü", 3), "äöü");
        assert_eq!(last_chars("äö", 300), "äö");
        assert_eq!(last_chars(&"é".repeat(400), 300).chars().count(), 300);
        {
            use std::os::unix::fs::PermissionsExt;
            let scratch = Scratch::new("octipus-test-").unwrap();
            let mode = std::fs::metadata(&scratch.0).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let wav = pcm16k_mono_to_wav(&[0, 0, 1, 0]);
        assert_eq!(wav.len(), 48);
        assert!(conformant_wav(&wav));
    }

    #[test]
    fn request_body_follows_the_row() {
        let config = json!({ "instructions": "prefix", "voice": "S0", "extraBody": { "top_k": 5 }, "speed": false });
        let voice = Voice {
            instructions: Some(" warm (calm) ".into()),
            speed: Some(1.5),
            ..Voice::default()
        };
        let body = speech_request_body(
            "m",
            config.as_object().unwrap_or(&Map::new()),
            &voice,
            "Hi",
            "wav",
        );
        assert_eq!(
            body,
            json!({ "model": "m", "input": "(warm  calm)Hi", "voice": "S0", "response_format": "wav", "top_k": 5 })
        );
        assert_eq!(
            body.as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>()),
            Some(vec![
                "model".into(),
                "input".into(),
                "voice".into(),
                "response_format".into(),
                "top_k".into()
            ])
        );
    }
}

#[cfg(test)]
#[path = "engines_qa.rs"]
mod qa_tests;
