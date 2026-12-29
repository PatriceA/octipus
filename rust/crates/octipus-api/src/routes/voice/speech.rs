//! Speech engines as model rows: src/voice/speech-rows.ts, speech-hints.ts,
//! overview.ts and the lane resolution of resolve.ts (`speechCandidates`,
//! `pickSpeechRow`, `speechStatus`) without the engines themselves.
//!
//! The adapters that transcribe and speak are in `engines.rs`, `local.rs`
//! and `live.rs`.

use std::path::{Path, PathBuf};

use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::Failure;

pub(crate) const LOCAL_AUDIO: &str = "local-audio";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    Stt,
    Tts,
}

impl Dir {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "stt" => Some(Self::Stt),
            "tts" => Some(Self::Tts),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Stt => "stt",
            Self::Tts => "tts",
        }
    }

    pub(crate) const fn lane(self) -> &'static str {
        match self {
            Self::Stt => "transcription",
            Self::Tts => "speech",
        }
    }

    const fn words(self) -> &'static str {
        match self {
            Self::Stt => "speech-to-text",
            Self::Tts => "text-to-speech",
        }
    }

    /// `capabilityOffText(hear|speak)`.
    pub(crate) const fn not_configured(self) -> &'static str {
        match self {
            Self::Stt => {
                "Speech to text is not configured on this install: it needs a speech-to-text engine. An admin sets it up under Settings → Voice."
            }
            Self::Tts => {
                "Text to speech is not configured on this install: it needs a text-to-speech engine. An admin sets it up under Settings → Voice."
            }
        }
    }

    pub(crate) const fn capability(self) -> &'static str {
        match self {
            Self::Stt => "hear",
            Self::Tts => "speak",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Whisper,
    FasterWhisper,
    Kokoro,
    Piper,
    Mistral,
    Openai,
    Compatible,
}

impl Kind {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "whisper" => Self::Whisper,
            "fasterwhisper" => Self::FasterWhisper,
            "kokoro" => Self::Kokoro,
            "piper" => Self::Piper,
            "mistral" => Self::Mistral,
            "openai" => Self::Openai,
            "compatible" => Self::Compatible,
            _ => return None,
        })
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Whisper => "whisper",
            Self::FasterWhisper => "fasterwhisper",
            Self::Kokoro => "kokoro",
            Self::Piper => "piper",
            Self::Mistral => "mistral",
            Self::Openai => "openai",
            Self::Compatible => "compatible",
        }
    }
}

/// `SPEECH_ENGINE_CATALOG`: kind, direction, row name, provider, model id,
/// row metadata.
struct Entry {
    kind: Kind,
    dir: Dir,
    name: &'static str,
    provider: &'static str,
    model_id: &'static str,
    speech: Option<fn() -> Value>,
}

const ALL_FORMATS: fn() -> Value = || json!({ "formats": ["mp3", "wav", "opus", "flac", "pcm"] });
const MISTRAL_LIVE_DEFAULT: &str = "voxtral-mini-transcribe-realtime-3";
const OPENAI_LIVE_DEFAULT: &str = "gpt-live-transcribe";

const CATALOG: [Entry; 8] = [
    Entry {
        kind: Kind::Whisper,
        dir: Dir::Stt,
        name: "local whisper.cpp base",
        provider: LOCAL_AUDIO,
        model_id: "whisper.cpp:base",
        speech: None,
    },
    Entry {
        kind: Kind::FasterWhisper,
        dir: Dir::Stt,
        name: "local faster-whisper small",
        provider: LOCAL_AUDIO,
        model_id: "faster-whisper:small",
        speech: None,
    },
    Entry {
        kind: Kind::Mistral,
        dir: Dir::Stt,
        name: "mistral voxtral transcribe",
        provider: "mistral",
        model_id: "voxtral-mini-transcribe-3",
        speech: None,
    },
    Entry {
        kind: Kind::Openai,
        dir: Dir::Stt,
        name: "openai gpt-transcribe",
        provider: "openai",
        model_id: "gpt-transcribe",
        speech: None,
    },
    Entry {
        kind: Kind::Kokoro,
        dir: Dir::Tts,
        name: "local kokoro",
        provider: LOCAL_AUDIO,
        model_id: "kokoro:af_sarah",
        speech: Some(|| json!({ "formats": ["wav"] })),
    },
    Entry {
        kind: Kind::Piper,
        dir: Dir::Tts,
        name: "local piper",
        provider: LOCAL_AUDIO,
        model_id: "piper:en_US-lessac-medium",
        speech: Some(|| json!({ "formats": ["wav"] })),
    },
    Entry {
        kind: Kind::Mistral,
        dir: Dir::Tts,
        name: "mistral voxtral speech",
        provider: "mistral",
        model_id: "voxtral-mini-tts-3",
        speech: Some(ALL_FORMATS),
    },
    Entry {
        kind: Kind::Openai,
        dir: Dir::Tts,
        name: "openai gpt-4o-mini-tts",
        provider: "openai",
        model_id: "gpt-4o-mini-tts",
        speech: Some(ALL_FORMATS),
    },
];

/// `LABELS` of overview.ts: label, note, installable.
fn label(kind: Kind) -> (&'static str, &'static str, bool) {
    match kind {
        Kind::FasterWhisper => (
            "faster-whisper",
            "On this machine, free, private. Any Whisper model, including large-v3-turbo. Needs uv and ffmpeg.",
            true,
        ),
        Kind::Whisper => (
            "whisper.cpp",
            "On this machine, no Python. Built from source here: needs git, cmake and a compiler.",
            true,
        ),
        Kind::Kokoro => (
            "Kokoro",
            "On this machine, natural voices in nine languages. ~340 MB model (ONNX + voices), ~1 GB RAM. Needs uv.",
            true,
        ),
        Kind::Piper => (
            "Piper",
            "On this machine, very small. You install the piper binary and a voice file yourself.",
            false,
        ),
        Kind::Mistral => (
            "Voxtral (Mistral)",
            "Cloud. Uses your Mistral key; streams live.",
            false,
        ),
        Kind::Openai | Kind::Compatible => (
            "OpenAI",
            "Cloud. Uses your OpenAI key; streams live.",
            false,
        ),
    }
}

/// `FASTER_WHISPER_MODELS`.
const FASTER_WHISPER_MODELS: [(&str, &str, &str, &str); 6] = [
    ("tiny", "~75 MB", "~1 GB", "fastest, lowest accuracy"),
    ("base", "~145 MB", "~1 GB", "fast, low accuracy"),
    (
        "small",
        "~480 MB",
        "~2 GB",
        "recommended — big accuracy jump, realtime on CPU",
    ),
    (
        "medium",
        "~1.5 GB",
        "~5 GB",
        "near-best; realtime only on a fast multi-core CPU",
    ),
    (
        "large-v3-turbo",
        "~1.6 GB",
        "~6 GB",
        "near large-v3 accuracy at several times the speed; best with a GPU",
    ),
    (
        "large",
        "~3 GB",
        "~10 GB",
        "best; needs a GPU or very fast CPU for realtime",
    ),
];

/// `FASTER_WHISPER_MODEL`: a size, a release or `owner/name`.
fn faster_whisper_name(s: &str) -> bool {
    let part = |p: &str| {
        let mut b = p.bytes();
        b.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    };
    match s.split_once('/') {
        Some((a, b)) => part(a) && part(b),
        None => part(s),
    }
}

/// A row as the catalog registers it.
pub(crate) struct NewRow {
    pub(crate) name: String,
    provider: &'static str,
    model_id: String,
    speech: Option<Value>,
}

/// `catalogEntry(kind, direction, size)`.
pub(crate) fn catalog_entry(
    kind: Kind,
    dir: Dir,
    size: Option<&str>,
) -> Result<Option<NewRow>, String> {
    let Some(e) = CATALOG.iter().find(|e| e.kind == kind && e.dir == dir) else {
        return Ok(None);
    };
    let mut row = NewRow {
        name: e.name.to_owned(),
        provider: e.provider,
        model_id: e.model_id.to_owned(),
        speech: e.speech.map(|f| f()),
    };
    if let (Some(size), Kind::FasterWhisper) = (size.filter(|s| !s.is_empty()), kind) {
        if !faster_whisper_name(size) {
            return Err(format!(
                "\"{size}\" is not a faster-whisper model name (a size such as small, a release such as large-v3-turbo, or owner/name on Hugging Face)."
            ));
        }
        row.name = format!("local faster-whisper {}", size.replacen('/', " ", 1));
        row.model_id = format!("faster-whisper:{size}");
    }
    Ok(Some(row))
}

/// `engineKindOf(row)`.
pub(crate) fn engine_kind(row: &ModelConfigRow) -> Option<Kind> {
    let id = row.model_id.as_str();
    match row.provider.as_str() {
        LOCAL_AUDIO if id.starts_with("whisper.cpp:") => Some(Kind::Whisper),
        LOCAL_AUDIO if id.starts_with("faster-whisper:") => Some(Kind::FasterWhisper),
        LOCAL_AUDIO if id.starts_with("kokoro:") => Some(Kind::Kokoro),
        LOCAL_AUDIO if id.starts_with("piper:") => Some(Kind::Piper),
        LOCAL_AUDIO => None,
        "mistral" => Some(Kind::Mistral),
        "custom-openai" | "openai" if row.endpoint.as_deref().is_some_and(|e| !e.is_empty()) => {
            Some(Kind::Compatible)
        }
        "openai" => Some(Kind::Openai),
        _ => None,
    }
}

/// `speechHintsFor(modelId)`: first match wins.
fn hints(model_id: &str) -> Value {
    let id = model_id.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| id.contains(w));
    if id.contains("voxcpm") {
        return json!({ "direction": "tts", "instructions": "prefix", "cloning": true, "streams": true, "speed": false, "sampleRate": 48000, "formats": ["wav", "pcm"] });
    }
    if regex_match(r"breeze[-_ ]?tts", &id) {
        return json!({ "direction": "tts", "instructions": "field", "cloning": true, "streams": true, "speed": false, "sampleRate": 24000, "voice": "S0", "voices": ["S0", "S1", "S2", "S3", "S4", "S5", "S6", "S7", "S8", "S9"], "formats": ["wav", "pcm"] });
    }
    if id.contains("kokoro") {
        return json!({ "direction": "tts", "instructions": "none", "speed": true, "sampleRate": 24000 });
    }
    if id.contains("gpt-4o-mini-tts") {
        return json!({ "direction": "tts", "instructions": "field", "speed": true, "streams": true, "sampleRate": 24000 });
    }
    if regex_match(r"nemotron.*asr|parakeet|canary", &id) {
        return json!({ "direction": "stt", "upload": "wav", "realtime": { "protocol": "nemo", "sampleRate": 16000 } });
    }
    // `voxtral(?!.*tts)`: a voxtral id without "tts" after it.
    let voxtral = id.find("voxtral").is_some_and(|i| !id[i..].contains("tts"));
    if has(&["whisper", "transcri"]) || regex_match(r"[-_/](?:asr|stt)", &id) || voxtral {
        return json!({ "direction": "stt" });
    }
    if has(&["tts", "speech", "voice"]) {
        return json!({ "direction": "tts" });
    }
    json!({})
}

fn regex_match(pattern: &str, s: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|r| r.is_match(s))
}

fn speech_of(row: &ModelConfigRow) -> Map<String, Value> {
    row.metadata
        .get("speech")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `speechConfigOf(row)`: the model's known defaults under the row's own.
pub(crate) fn speech_config(row: &ModelConfigRow) -> Map<String, Value> {
    let mut out = match hints(&row.model_id) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    out.extend(speech_of(row));
    out
}

pub(crate) fn streaming_model(row: &ModelConfigRow, kind: Kind) -> &str {
    row.metadata
        .get("speech")
        .and_then(|speech| speech.get("streamingModel"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or(match kind {
            Kind::Mistral if row.model_id.contains("-realtime") => &row.model_id,
            Kind::Openai
                if row.model_id.starts_with("gpt-live-transcribe")
                    || row.model_id == "gpt-realtime-whisper" =>
            {
                &row.model_id
            }
            Kind::Mistral => MISTRAL_LIVE_DEFAULT,
            Kind::Openai => OPENAI_LIVE_DEFAULT,
            _ => &row.model_id,
        })
}

pub(crate) fn openai_uses_language_list(model: &str) -> bool {
    ["gpt-live-transcribe", "gpt-transcribe"].iter().any(|id| {
        model
            .strip_prefix(id)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
    })
}

/// `speechDirectionOf(row)`.
pub(crate) fn direction(row: &ModelConfigRow) -> Option<Dir> {
    let kind = engine_kind(row)?;
    match kind {
        Kind::Whisper | Kind::FasterWhisper => return Some(Dir::Stt),
        Kind::Kokoro | Kind::Piper => return Some(Dir::Tts),
        _ => {}
    }
    if let Some(d) = speech_of(row).get("direction").and_then(Value::as_str) {
        return Dir::parse(d);
    }
    if kind == Kind::Compatible {
        return speech_config(row)
            .get("direction")
            .and_then(Value::as_str)
            .and_then(Dir::parse);
    }
    let id = row.model_id.to_lowercase();
    if id.contains("tts") || id.contains("speech") {
        Some(Dir::Tts)
    } else if ["transcri", "whisper", "voxtral"]
        .iter()
        .any(|w| id.contains(w))
    {
        Some(Dir::Stt)
    } else {
        None
    }
}

/// `isPrivateEndpoint(url)` (src/shared/local-hosting.ts).
pub(crate) fn is_private_endpoint(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let host = u
        .host_str()
        .unwrap_or_default()
        .to_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    if host == "localhost" || host == "::1" || regex_match(r"^f[cd][0-9a-f]{2}:", &host) {
        return true;
    }
    if let Some(caps) = regex::Regex::new(r"^(\d+)\.(\d+)\.\d+\.\d+$")
        .ok()
        .and_then(|r| r.captures(&host))
    {
        let n = |i| {
            caps.get(i)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0)
        };
        let (a, b) = (n(1), n(2));
        return a == 127
            || a == 10
            || (a == 192 && b == 168)
            || (a == 172 && (16..=31).contains(&b))
            || (a == 169 && b == 254);
    }
    if host.contains(':') {
        return false;
    }
    !host.contains('.') || regex_match(r"\.(local|lan|internal|home)$", &host)
}

/// `resolveDataPolicy(row).hosting === 'local'`.
fn hosted_locally(row: &ModelConfigRow) -> bool {
    if let Some(p) = row.metadata.get("dataPolicy").filter(|p| p.is_object()) {
        return p.get("hosting").and_then(Value::as_str) == Some("local");
    }
    match row.provider.as_str() {
        // ponytail: an ollama row without an endpoint falls back to the
        // install's Ollama URL in Node; speech rows are never ollama rows.
        "ollama" => row.endpoint.as_deref().is_some_and(is_private_endpoint),
        LOCAL_AUDIO | "local-engine" => true,
        _ => false,
    }
}

/// `runsLocally(row)` (src/core/protection/routing.ts) for a speech row: a
/// CLI agent never is; otherwise the row's data policy.
pub(crate) fn runs_locally(row: &ModelConfigRow) -> bool {
    // A plugin model is remote whatever its metadata says.
    !matches!(row.provider.as_str(), "cli" | "plugin") && hosted_locally(row)
}

/// `speechStaysLocal(row)`.
pub(crate) fn stays_local(row: &ModelConfigRow) -> bool {
    row.provider == LOCAL_AUDIO
        || (engine_kind(row) == Some(Kind::Compatible)
            && row.provider != "cli"
            && hosted_locally(row))
}

/// `speechFormats(row)`.
pub(crate) fn formats(row: &ModelConfigRow) -> Vec<Value> {
    if let Some(f) = speech_config(row)
        .get("formats")
        .and_then(Value::as_array)
        .filter(|f| !f.is_empty())
    {
        return f.clone();
    }
    let list: &[&str] = match engine_kind(row) {
        Some(Kind::Kokoro | Kind::Piper) => &["wav"],
        Some(Kind::Compatible) => &["wav", "mp3", "opus", "flac", "pcm"],
        _ => &["mp3", "wav", "opus", "flac", "pcm"],
    };
    list.iter().map(|&s| Value::from(s)).collect()
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn which(bin: &str) -> bool {
    octipus_tools::shell::exec::which(bin).is_some()
}

/// `probeWhisper()`: the binary runs (`--help` exits 0) and the model is there.
async fn probe_whisper() -> (Result<(), String>, bool) {
    probe_whisper_at(Some(&super::local::whisper_root())).await
}

/// [`probe_whisper`] for the whisper directory `root`.
pub(crate) async fn probe_whisper_at(root: Option<&Path>) -> (Result<(), String>, bool) {
    let Some(root) = root else {
        return (Err("whisper binary not installed".into()), false);
    };
    let model_ok = root.join("ggml-base.bin").exists();
    let bin = super::local::whisper_binary(root);
    if !bin.exists() {
        return (Err("whisper binary not installed".into()), model_ok);
    }
    let mut cmd = tokio::process::Command::new(&bin);
    super::local::whisper_env(&mut cmd, &bin);
    let out = cmd
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let ran = match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).to_lowercase();
            Err(
                if [
                    "cannot open shared object",
                    "not found",
                    "libwhisper",
                    "libggml",
                ]
                .iter()
                .any(|w| stderr.contains(w))
                {
                    "whisper binary present but its shared libraries are missing — reinstall local voice".to_owned()
                } else {
                    format!(
                        "whisper binary failed to run (exit {})",
                        o.status
                            .code()
                            .map_or_else(|| "null".into(), |c| c.to_string())
                    )
                },
            )
        }
        Err(e) => Err(format!("whisper binary could not be spawned: {e}")),
    };
    (ran, model_ok)
}

pub(crate) const UV_INSTALL_HINT: &str = "Install `uv` first: `curl -LsSf https://astral.sh/uv/install.sh | sh` (see https://astral.sh/uv).";

fn ffmpeg_missing() -> Option<String> {
    (!which("ffmpeg")).then(|| {
        "`ffmpeg` is not installed; local transcription converts recordings with it. Install ffmpeg.".to_owned()
    })
}

/// The speech services' reads: the database and the vault.
pub(crate) struct Speech<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) db: &'a PgPool,
    pub(crate) registry: ModelRegistry,
}

impl<'a> Speech<'a> {
    pub(crate) fn new(state: &'a AppState) -> Result<Self, Failure> {
        let db = state.db()?;
        Ok(Self {
            state,
            db,
            registry: ModelRegistry::new(db.clone()),
        })
    }

    /// `vault.getByName('system', name)`; a failure reads as no secret.
    pub(crate) async fn system_secret(&self, name: &str) -> Option<String> {
        let native = self.state.native.as_ref()?;
        let keys = native.vault_keys().await.ok()?;
        super::super::vault::get_by_name(self.db, &keys, "system", name)
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// `resolveCustomApiKey(ref)`: `env:NAME`, else the system vault entry.
    pub(crate) async fn custom_key(&self, key_ref: &str) -> Option<String> {
        if let Some(var) = key_ref.strip_prefix("env:") {
            return std::env::var(var).ok().filter(|v| !v.is_empty());
        }
        self.system_secret(key_ref).await
    }

    /// `speechRowAvailable(row)`: `Err(reason)` when it cannot run here now.
    pub(crate) async fn available(&self, row: &ModelConfigRow) -> Result<(), String> {
        let kind = engine_kind(row);
        let model_path = row
            .metadata
            .get("modelPath")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let key_ref = row.api_key_ref.as_deref().filter(|r| !r.is_empty());
        match kind {
            Some(Kind::Whisper) => {
                let (binary, model_ok) = probe_whisper().await;
                if let Err(why) = binary {
                    return Err(format!(
                        "{why}. Install it on the Voice page (Settings → Voice), or run `octi setup`."
                    ));
                }
                if let Some(why) = ffmpeg_missing() {
                    return Err(why);
                }
                if let Some(p) = model_path {
                    if !Path::new(p).exists() {
                        return Err(format!("The whisper model file {p} is missing."));
                    }
                } else if !model_ok {
                    return Err("The whisper model file is missing. Install it on the Voice page (Settings → Voice), or run `octi setup`.".into());
                }
                Ok(())
            }
            Some(k @ (Kind::FasterWhisper | Kind::Kokoro)) => {
                if !which("uv") {
                    return Err(format!("`uv` is not installed. {UV_INSTALL_HINT}"));
                }
                if k == Kind::FasterWhisper {
                    let size = row
                        .model_id
                        .strip_prefix("faster-whisper:")
                        .unwrap_or_default();
                    if !faster_whisper_name(size) {
                        return Err(format!("\"{size}\" is not a faster-whisper model name."));
                    }
                    if let Some(why) = ffmpeg_missing() {
                        return Err(why);
                    }
                }
                if k == Kind::Kokoro {
                    let dir = std::env::var_os("KOKORO_MODEL_DIR")
                        .map_or_else(|| home().join(".local/share/kokoro"), PathBuf::from);
                    if !["kokoro-v1.0.onnx", "voices-v1.0.bin"]
                        .iter()
                        .all(|f| dir.join(f).exists())
                    {
                        return Err("Kokoro model files are missing. Install Kokoro on the Voice page (Settings → Voice), or run `octi setup`.".into());
                    }
                }
                Ok(())
            }
            Some(Kind::Piper) => match model_path {
                None => Err("Piper needs its voice model path (the row's model path).".into()),
                Some(p) if Path::new(p).exists() => Ok(()),
                Some(p) => Err(format!("Piper voice not found at {p}.")),
            },
            Some(k @ (Kind::Mistral | Kind::Openai)) => {
                if let Some(r) = key_ref {
                    return match self.custom_key(r).await {
                        Some(_) => Ok(()),
                        None => Err(format!("The model's key \"{r}\" is not set.")),
                    };
                }
                let (var, entry, who) = if k == Kind::Mistral {
                    ("MISTRAL_API_KEY", "mistral_api_key", "Mistral")
                } else {
                    ("OPENAI_API_KEY", "openai_api_key", "OpenAI")
                };
                let has = std::env::var(var).is_ok_and(|v| !v.is_empty())
                    || self.system_secret(entry).await.is_some();
                if has {
                    Ok(())
                } else {
                    Err(format!("No {who} API key is configured."))
                }
            }
            Some(Kind::Compatible) => match key_ref {
                None => Ok(()),
                Some(r) if self.custom_key(r).await.is_some() => Ok(()),
                Some(r) => Err(format!("The model's key \"{r}\" is not set.")),
            },
            None => Err(format!(
                "{}/{} is not a speech engine this install can run. Add it as a speech server (its endpoint URL and model id) on the Voice page.",
                row.provider, row.model_id
            )),
        }
    }

    /// `speechCandidates(direction, req)`: the lane's primary and backup this
    /// request may use. `Err` is the text Node throws.
    pub(crate) async fn candidates(
        &self,
        dir: Dir,
        overriding: Option<&str>,
        allow_hosted: bool,
    ) -> Result<Result<Vec<ModelConfigRow>, String>, Failure> {
        let lane = dir.lane();
        let bound = |r: &ModelConfigRow| {
            r.topics
                .as_ref()
                .is_some_and(|t| t.iter().any(|x| x == lane))
                || r.topic_roles.get(lane).is_some()
        };
        let mut rows: Vec<ModelConfigRow> = Vec::new();
        for r in [
            self.registry.get_model_for_topic(lane).await?,
            self.registry.get_backup_model_for_topic(lane).await?,
        ]
        .into_iter()
        .flatten()
        {
            if bound(&r) && !rows.iter().any(|o| o.name == r.name) {
                rows.push(r);
            }
        }
        if let Some(o) = overriding.filter(|o| !o.is_empty()) {
            let alias = match o {
                "auto" => Some("auto"),
                "local" => Some("local"),
                "whisper-cpp" | "whisper" => Some("whisper"),
                "fasterwhisper" | "faster-whisper" => Some("fasterwhisper"),
                "mistral" => Some("mistral"),
                "openai" | "whisper-1" => Some("openai"),
                "kokoro" => Some("kokoro"),
                "piper" => Some("piper"),
                _ if o.starts_with("voxtral") => Some("mistral"),
                _ => None,
            };
            if !allow_hosted && matches!(alias, Some("mistral" | "openai")) {
                return Ok(Err(format!(
                    "{o} uses the install's keys, which this account may not use; bind a local engine for it."
                )));
            }
            match alias {
                Some("local") => rows.retain(|r| r.provider == LOCAL_AUDIO),
                Some("auto") => {}
                Some(a) => rows.retain(|r| engine_kind(r).map(Kind::as_str) == Some(a)),
                None => {
                    let named = self.registry.get_model(o).await?;
                    match named {
                        Some(n)
                            if n.owner_user_id.is_none()
                                && n.is_enabled
                                && direction(&n) == Some(dir) =>
                        {
                            rows = vec![n];
                        }
                        _ => {
                            return Ok(Err(format!(
                                "\"{o}\" is not a {} engine on this install.",
                                dir.words()
                            )));
                        }
                    }
                }
            }
            if rows.is_empty() {
                return Ok(Err(format!(
                    "No {o} engine is bound to the {lane} lane. Add one under Settings → Voice."
                )));
            }
        }
        if !allow_hosted {
            rows.retain(stays_local);
        }
        Ok(Ok(rows))
    }

    /// `pickSpeechRow(direction, req)`: the first candidate that can run, or
    /// the error Node throws (`capability` set for `CapabilityNotConfiguredError`).
    // ponytail: no protection-level refusal (`assertMayLeave`): only callers
    // without a session pick here before the engine port (3j-3b-7b).
    pub(crate) async fn pick(
        &self,
        dir: Dir,
        overriding: Option<&str>,
        allow_hosted: bool,
    ) -> Result<Result<ModelConfigRow, (String, bool)>, Failure> {
        let rows = match self.candidates(dir, overriding, allow_hosted).await? {
            Ok(r) => r,
            Err(e) => return Ok(Err((e, false))),
        };
        if rows.is_empty() {
            if !allow_hosted {
                return Ok(Err(("Speech here uses the install's keys, which this account may not use; bind a local engine for it.".into(), false)));
            }
            return Ok(Err((dir.not_configured().into(), true)));
        }
        let mut reasons = Vec::new();
        for row in rows {
            match self.available(&row).await {
                Ok(()) => return Ok(Ok(row)),
                Err(why) => reasons.push(format!("{}: {why}", row.name)),
            }
        }
        Ok(Err((
            format!("No {} engine can run: {}", dir.lane(), reasons.join("; ")),
            false,
        )))
    }

    /// `speechStatus(direction, req)`.
    pub(crate) async fn status(&self, dir: Dir, allow_hosted: bool) -> Result<Value, Failure> {
        Ok(match self.pick(dir, None, allow_hosted).await? {
            Ok(row) => json!({
                "available": true, "model": row.name,
                "engine": engine_kind(&row).map(Kind::as_str), "local": stays_local(&row), "reason": null,
            }),
            Err((reason, _)) => {
                json!({ "available": false, "model": null, "engine": null, "local": false, "reason": reason })
            }
        })
    }

    /// overview.ts `describe(row, direction)`.
    async fn describe(&self, row: &ModelConfigRow, dir: Dir) -> Value {
        let lane = dir.lane();
        let available = self.available(row).await;
        let config = speech_config(row);
        let kind = engine_kind(row).unwrap_or(Kind::Compatible);
        let role = row
            .topic_roles
            .get(lane)
            .and_then(Value::as_str)
            .filter(|r| matches!(*r, "primary" | "backup"));
        let get = |k: &str| config.get(k).filter(|v| !v.is_null()).cloned();
        let realtime = config
            .get("realtime")
            .filter(|r| {
                r.get("protocol")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p != "off")
            })
            .and_then(|r| r.get("protocol").cloned())
            .or_else(|| {
                matches!(kind, Kind::Mistral | Kind::Openai).then(|| Value::from(kind.as_str()))
            });
        let mut description = json!({
            "name": row.name,
            "direction": dir.as_str(),
            "kind": kind.as_str(),
            "modelId": row.model_id,
            "endpoint": row.endpoint,
            "apiKeyRef": row.api_key_ref,
            "role": role,
            "local": stays_local(row),
            "available": available.is_ok(),
            "reason": available.err(),
            "speech": {
                "voices": get("voices").unwrap_or_else(|| json!([])),
                "instructions": get("instructions").unwrap_or_else(|| Value::from(if kind == Kind::Compatible { "field" } else { "none" })),
                "cloning": get("cloning").unwrap_or_else(|| Value::from(kind == Kind::Mistral && dir == Dir::Tts)),
                "speed": get("speed").unwrap_or_else(|| Value::from(kind != Kind::Mistral)),
                "streams": get("streams").unwrap_or_else(|| Value::from(kind == Kind::Openai && dir == Dir::Tts)),
                "sampleRate": get("sampleRate"),
                "formats": if dir == Dir::Tts { Value::Array(formats(row)) } else { json!([]) },
                "realtime": if dir == Dir::Stt { realtime } else { None },
                "upload": get("upload").unwrap_or_else(|| Value::from("any")),
                "device": (kind == Kind::FasterWhisper).then(|| get("device").unwrap_or_else(|| Value::from("auto"))),
            },
        });
        if dir == Dir::Stt && matches!(kind, Kind::Mistral | Kind::Openai) {
            description["speech"]["streamingModel"] = streaming_model(row, kind).into();
        }
        description
    }

    /// `speechOverview(req)`. `jobs` lists this process's installs.
    pub(crate) async fn overview(&self, allow_hosted: bool) -> Result<Value, Failure> {
        let mut engines = Vec::new();
        for row in self.registry.get_all_models().await? {
            if let Some(dir) = direction(&row) {
                engines.push(self.describe(&row, dir).await);
            }
        }
        let rank = |r: &Value| match r["role"].as_str() {
            Some("primary") => 0,
            Some("backup") => 1,
            _ => 2,
        };
        // Same role: by name (`localeCompare`); stable otherwise.
        engines.sort_by(|a, b| {
            if a["role"] == b["role"] {
                locale_compare(
                    a["name"].as_str().unwrap_or(""),
                    b["name"].as_str().unwrap_or(""),
                )
            } else {
                rank(a).cmp(&rank(b))
            }
        });
        let catalog: Vec<Value> = CATALOG
            .iter()
            .map(|e| {
                let (label, note, installable) = label(e.kind);
                let mut v = json!({
                    "kind": e.kind.as_str(), "direction": e.dir.as_str(), "label": label,
                    "local": e.provider == LOCAL_AUDIO, "installable": installable, "note": note,
                });
                if e.kind == Kind::FasterWhisper {
                    v["sizes"] = FASTER_WHISPER_MODELS
                        .iter()
                        .map(|(id, download, ram, note)| json!({ "id": id, "download": download, "ram": ram, "note": note }))
                        .collect();
                }
                v
            })
            .collect();
        Ok(json!({
            "hear": self.status(Dir::Stt, allow_hosted).await?,
            "speak": self.status(Dir::Tts, allow_hosted).await?,
            "engines": engines,
            "catalog": catalog,
            "jobs": super::install::jobs(),
            "host": { "uv": which("uv"), "ffmpeg": which("ffmpeg") },
        }))
    }

    // ── writes ──────────────────────────────────────────────────────────

    async fn invalidate(&self, name: &str, model_id: &str) -> Result<(), Failure> {
        self.registry.invalidate_node_cache(name, model_id).await?;
        Ok(())
    }

    /// `registerModel` of a speech row (no tools, streaming or vision).
    async fn register(
        &self,
        row: &NewRow,
        endpoint: Option<&str>,
        api_key_ref: Option<&str>,
        metadata: &Value,
    ) -> Result<ModelConfigRow, Failure> {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, api_key_ref,
               supports_tools, supports_streaming, supports_vision, metadata)
             VALUES ($1, $2, $3, $4, $5, false, false, false, $6::jsonb)",
        )
        .bind(&row.name)
        .bind(row.provider)
        .bind(&row.model_id)
        .bind(endpoint)
        .bind(api_key_ref)
        .bind(metadata.to_string())
        .execute(self.db)
        .await?;
        self.invalidate(&row.name, &row.model_id).await?;
        self.reread(&row.name).await
    }

    async fn reread(&self, name: &str) -> Result<ModelConfigRow, Failure> {
        self.registry
            .get_model_any_state(name)
            .await?
            .ok_or_else(|| Failure::internal(format!("model row {name} vanished")))
    }

    /// `updateModel(name, { metadata })`.
    pub(crate) async fn set_metadata(
        &self,
        row: &ModelConfigRow,
        metadata: &Value,
    ) -> Result<(), Failure> {
        sqlx::query(
            "UPDATE model_config SET metadata = $1::jsonb, updated_at = now() WHERE name = $2",
        )
        .bind(metadata.to_string())
        .bind(&row.name)
        .execute(self.db)
        .await?;
        self.invalidate(&row.name, &row.model_id).await
    }

    async fn set_roles(&self, row: &ModelConfigRow, roles: &Value) -> Result<(), Failure> {
        sqlx::query(
            "UPDATE model_config SET topic_roles = $1::jsonb, updated_at = now() WHERE name = $2",
        )
        .bind(roles.to_string())
        .bind(&row.name)
        .execute(self.db)
        .await?;
        self.invalidate(&row.name, &row.model_id).await
    }

    /// `deleteModel(name)`.
    pub(crate) async fn delete(&self, row: &ModelConfigRow) -> Result<(), Failure> {
        sqlx::query("DELETE FROM model_config WHERE name = $1")
            .bind(&row.name)
            .execute(self.db)
            .await?;
        self.invalidate(&row.name, &row.model_id).await
    }

    /// `bindSpeechRow(row, lane, makePrimary)`: `(row name, bound)`.
    async fn bind(
        &self,
        row: ModelConfigRow,
        dir: Dir,
        make_primary: bool,
    ) -> Result<Value, Failure> {
        let lane = dir.lane();
        let answer =
            |name: &str, bound: &str| json!({ "model": name, "lane": lane, "bound": bound });
        let current = self.registry.get_model_for_topic(lane).await?.filter(|c| {
            c.topics
                .as_ref()
                .is_some_and(|t| t.iter().any(|x| x == lane))
                || c.topic_roles.get(lane).is_some()
        });
        if current.as_ref().is_some_and(|c| c.name == row.name) {
            return Ok(answer(&row.name, "already-bound"));
        }
        if current.is_some() && !make_primary {
            return Ok(answer(&row.name, "not-bound"));
        }
        if let Some(cur) = &current {
            if let Some(backup) = self.registry.get_backup_model_for_topic(lane).await?
                && backup.name != cur.name
                && backup.name != row.name
                && backup.topic_roles.get(lane).is_some_and(js_truthy)
            {
                let mut roles = backup.topic_roles.as_object().cloned().unwrap_or_default();
                roles.remove(lane);
                self.set_roles(&backup, &Value::Object(roles)).await?;
            }
            let mut roles = cur.topic_roles.as_object().cloned().unwrap_or_default();
            roles.insert(lane.into(), "backup".into());
            self.set_roles(cur, &Value::Object(roles)).await?;
        }
        let mut roles = row.topic_roles.as_object().cloned().unwrap_or_default();
        roles.insert(lane.into(), "primary".into());
        self.set_roles(&row, &Value::Object(roles)).await?;
        Ok(answer(&row.name, "primary"))
    }

    /// `useSpeechEngine(kind, direction, opts)`. `Ok(Err(text))`: what Node throws.
    pub(crate) async fn use_engine(
        &self,
        kind: Kind,
        dir: Dir,
        size: Option<&str>,
        model_path: Option<&str>,
        make_primary: bool,
    ) -> Result<Result<Value, String>, Failure> {
        let entry = match catalog_entry(kind, dir, size) {
            Ok(Some(e)) => e,
            Ok(None) => {
                return Ok(Err(format!(
                    "No {} engine \"{}\"",
                    dir.words(),
                    kind.as_str()
                )));
            }
            Err(e) => return Ok(Err(e)),
        };
        let model_path = model_path.filter(|p| !p.is_empty());
        let mut row = self.registry.get_model(&entry.name).await?;
        if let (Some(r), Some(p)) = (&row, model_path)
            && r.metadata.get("modelPath").and_then(Value::as_str) != Some(p)
        {
            let mut m = r.metadata.as_object().cloned().unwrap_or_default();
            m.insert("modelPath".into(), p.into());
            self.set_metadata(r, &Value::Object(m)).await?;
            row = Some(self.reread(&r.name).await?);
        }
        let row = if let Some(r) = row {
            r
        } else {
            let mut m = Map::new();
            if let Some(s) = &entry.speech {
                m.insert("speech".into(), s.clone());
            }
            if let Some(p) = model_path {
                m.insert("modelPath".into(), p.into());
            }
            m.insert("capabilitiesDetectedAt".into(), now_iso().into());
            self.register(&entry, None, None, &Value::Object(m)).await?
        };
        Ok(Ok(self.bind(row, dir, make_primary).await?))
    }

    /// `useSpeechServer(input)`. `Ok(Err(text))`: what Node throws.
    #[allow(clippy::too_many_lines)] // one step per check in speechServer.ts
    pub(crate) async fn use_server(
        &self,
        input: &Map<String, Value>,
    ) -> Result<Result<Value, String>, Failure> {
        let s = |k: &str| input.get(k).and_then(Value::as_str);
        let dir = s("direction").and_then(Dir::parse).unwrap_or(Dir::Stt);
        let model_id = s("modelId").unwrap_or_default().trim();
        if model_id.is_empty() {
            return Ok(Err(
                "A model id is required (what the server serves the model as).".into(),
            ));
        }
        let raw = s("endpoint").unwrap_or_default();
        let Some(endpoint) = parse_url(raw.trim()) else {
            return Ok(Err(format!(
                "\"{raw}\" is not a URL (for example http://localhost:8000/v1)."
            )));
        };
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Ok(Err("The endpoint must be an http or https URL.".into()));
        }
        let name: String = s("name")
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map_or_else(
                || {
                    format!(
                        "{} {model_id}",
                        if dir == Dir::Stt {
                            "transcribe"
                        } else {
                            "speech"
                        }
                    )
                },
                str::to_owned,
            )
            .chars()
            .take(120)
            .collect();
        let url = endpoint.to_string().trim_end_matches('/').to_owned();
        let existing = self.registry.get_model(&name).await?;
        if let Some(e) = &existing
            && (e.owner_user_id.is_some() || direction(e) != Some(dir))
        {
            return Ok(Err(format!(
                "A model named \"{name}\" already exists and is not a {} engine. Choose another name.",
                dir.words()
            )));
        }
        let kept = existing
            .as_ref()
            .map(|e| choices_of(&speech_of(e), &e.model_id))
            .unwrap_or_default();
        let patch = input
            .get("speech")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut speech = merge_speech(&kept, &patch);
        speech.insert("direction".into(), dir.as_str().into());
        let mut previous = existing
            .as_ref()
            .and_then(|e| e.metadata.as_object().cloned())
            .unwrap_or_default();
        let previous_policy = previous.remove("dataPolicy");
        let data_policy = if is_private_endpoint(&url) {
            Some(json!({ "hosting": "local", "retention": "none", "trainsOnInput": false }))
        } else if previous_policy
            .as_ref()
            .and_then(|p| p.get("hosting"))
            .and_then(Value::as_str)
            == Some("local")
        {
            None
        } else {
            previous_policy.filter(|p| !p.is_null())
        };
        if let Some(problem) = realtime_url_problem(&speech, data_policy.as_ref()) {
            return Ok(Err(problem));
        }
        let mut metadata = previous;
        if metadata.get("customProvider").is_none_or(Value::is_null) {
            metadata.insert(
                "customProvider".into(),
                json!({ "auth": { "type": "bearer" } }),
            );
        }
        metadata.insert("speech".into(), Value::Object(speech));
        if let Some(p) = data_policy {
            metadata.insert("dataPolicy".into(), p);
        }
        metadata.insert("capabilitiesDetectedAt".into(), now_iso().into());
        let metadata = Value::Object(metadata);
        let key_ref = s("apiKeyRef").map(str::trim).filter(|k| !k.is_empty());
        let row = if let Some(e) = existing {
            sqlx::query(
                "UPDATE model_config SET endpoint = $1, model_id = $2, api_key_ref = $3, metadata = $4::jsonb, updated_at = now()
                 WHERE name = $5",
            )
            .bind(&url)
            .bind(model_id)
            .bind(key_ref)
            .bind(metadata.to_string())
            .bind(&name)
            .execute(self.db)
            .await?;
            self.invalidate(&name, model_id).await?;
            let _ = e;
            self.reread(&name).await?
        } else {
            let new = NewRow {
                name: name.clone(),
                provider: "custom-openai",
                model_id: model_id.to_owned(),
                speech: None,
            };
            self.register(&new, Some(&url), key_ref, &metadata).await?
        };
        let make_primary = input.get("makePrimary").is_some_and(js_truthy);
        Ok(Ok(self.bind(row, dir, make_primary).await?))
    }
}

/// `new URL(s)` for the schemes a speech endpoint can have.
fn parse_url(s: &str) -> Option<url::Url> {
    url::Url::parse(s).ok()
}

fn js_truthy(v: &Value) -> bool {
    crate::pipeline::settings::truthy(v)
}

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `String.prototype.localeCompare` for row names: case-insensitive first.
// ponytail: ICU collation differs for accents and punctuation; row names
// are plain words.
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

/// `mergeSpeechSettings(stored, patch)`: `null` removes, `realtime` merges.
pub(crate) fn merge_speech(
    stored: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = stored.clone();
    for (k, v) in patch {
        if v.is_null() {
            out.remove(k);
        } else if let (true, Some(Value::Object(old)), Value::Object(new)) =
            (k == "realtime", stored.get("realtime"), v)
        {
            let mut m = old.clone();
            m.extend(new.clone());
            out.insert(k.clone(), Value::Object(m));
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// `choicesOf(stored, modelId)`: the stored settings that are not just the
/// model's known defaults (and never `direction`).
fn choices_of(stored: &Map<String, Value>, model_id: &str) -> Map<String, Value> {
    let defaults = hints(model_id);
    stored
        .iter()
        .filter(|(k, v)| *k != "direction" && defaults.get(k.as_str()) != Some(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// `realtimeUrlProblem(speech, dataPolicy)`.
pub(crate) fn realtime_url_problem(
    speech: &Map<String, Value>,
    policy: Option<&Value>,
) -> Option<String> {
    let target = speech
        .get("realtime")?
        .get("url")?
        .as_str()
        .filter(|t| !t.is_empty())?;
    let Some(parsed) = parse_url(target) else {
        return Some(format!(
            "\"{target}\" is not a URL (for example ws://localhost:8000/v1/realtime)."
        ));
    };
    if !matches!(parsed.scheme(), "ws" | "wss" | "http" | "https") {
        return Some("The live transcription URL must be a ws:// or wss:// URL.".into());
    }
    let local = policy
        .and_then(|p| p.get("hosting"))
        .and_then(Value::as_str)
        == Some("local");
    if local && !is_private_endpoint(target) {
        let host = match (parsed.host_str(), parsed.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        };
        return Some(format!(
            "This engine counts as running locally (its endpoint is on your own network), so its live transcription socket must be too, and {host} is a public host. Use the server's private address, or move the endpoint to the public host as well."
        ));
    }
    None
}

/// `resolveDataPolicy(row)` as `realtimeUrlProblem` reads it.
pub(crate) fn data_policy(row: &ModelConfigRow) -> Value {
    json!({ "hosting": if hosted_locally(row) { "local" } else { "remote" } })
}

/// `VOICE_LANES_MIGRATION_KEY`.
const VOICE_LANES_MIGRATED: &str = "_system.voiceLanesMigrated";

/// One `migrate-to-lanes.ts` candidate: a catalog row, explicit when the
/// retired setting named it.
struct Candidate {
    row: NewRow,
    model_path: Option<String>,
    explicit: bool,
}

/// An unsaved row, for `speechRowAvailable` before `ensureRow`.
fn unsaved(c: &Candidate) -> ModelConfigRow {
    let mut metadata = Map::new();
    if let Some(s) = &c.row.speech {
        metadata.insert("speech".into(), s.clone());
    }
    if let Some(p) = &c.model_path {
        metadata.insert("modelPath".into(), p.clone().into());
    }
    ModelConfigRow {
        id: String::new(),
        name: c.row.name.clone(),
        provider: c.row.provider.to_owned(),
        model_id: c.row.model_id.clone(),
        endpoint: None,
        api_key_ref: None,
        org_id: None,
        owner_user_id: None,
        max_tokens: 0,
        context_window: 0,
        supports_vision: false,
        supports_audio_input: false,
        supports_tools: false,
        supports_streaming: false,
        default_temperature: None,
        default_top_p: None,
        default_max_tokens: None,
        topics: None,
        priority: 0,
        topic_roles: json!({}),
        cost_per_input_token: 0.0,
        cost_per_output_token: 0.0,
        is_enabled: true,
        is_default: false,
        metadata: Value::Object(metadata),
        from_workspace: false,
    }
}

/// The retired `voice.*` engine settings (`voiceConfigSchema`, `.catch` to
/// the default).
struct Retired {
    stt: &'static str,
    faster: &'static str,
    whisper_path: Option<String>,
    tts: &'static str,
    piper_path: Option<String>,
}

impl Speech<'_> {
    async fn retired(&self) -> Result<Retired, Failure> {
        let ctx = super::super::settings::ctx(self.state).await?;
        let text = |v: Value| v.as_str().map(str::to_owned);
        let pick = |v: Option<String>, allowed: &[&'static str], default: &'static str| {
            v.and_then(|v| allowed.iter().copied().find(|a| *a == v))
                .unwrap_or(default)
        };
        Ok(Retired {
            stt: pick(
                text(ctx.get("voice.sttProvider").await?),
                &["auto", "whisper", "fasterwhisper", "mistral", "openai"],
                "auto",
            ),
            faster: pick(
                text(ctx.get("voice.fasterWhisperModel").await?),
                &["tiny", "base", "small", "medium", "large"],
                "small",
            ),
            whisper_path: text(ctx.get("voice.whisperModelPath").await?),
            tts: pick(
                text(ctx.get("voice.ttsProvider").await?),
                &["mistral", "openai", "kokoro", "piper"],
                "mistral",
            ),
            piper_path: text(ctx.get("voice.piperModelPath").await?),
        })
    }

    /// `candidatesFor(direction)`: in the order the old settings meant.
    fn candidates_for(v: &Retired, dir: Dir) -> Vec<Candidate> {
        // `chosenModelPath`: a path the install never chose says nothing.
        let chosen_path = |p: &Option<String>, fallback: Option<&str>| {
            p.clone()
                .filter(|p| !p.is_empty() && Some(p.as_str()) != fallback)
        };
        let make = |kind: Kind, d: Dir, size: Option<&str>, path: Option<String>| {
            catalog_entry(kind, d, size)
                .ok()
                .flatten()
                .map(|row| (kind, row, path))
        };
        let whisper = || {
            make(
                Kind::Whisper,
                Dir::Stt,
                None,
                chosen_path(&v.whisper_path, Some("./models/whisper/ggml-base.bin")),
            )
        };
        let cloud = |kind: Kind| make(kind, dir, None, None);
        let build = |list: Vec<Option<(Kind, NewRow, Option<String>)>>, chosen: Option<Kind>| {
            let mut out: Vec<Candidate> = Vec::new();
            let mut rest = Vec::new();
            for (kind, row, model_path) in list.into_iter().flatten() {
                if Some(kind) == chosen {
                    out.push(Candidate {
                        row,
                        model_path,
                        explicit: true,
                    });
                } else {
                    rest.push(Candidate {
                        row,
                        model_path,
                        explicit: false,
                    });
                }
            }
            out.extend(rest);
            out
        };
        match dir {
            Dir::Stt => {
                // faster-whisper was never part of `auto`: only by name.
                let auto = || vec![whisper(), cloud(Kind::Mistral), cloud(Kind::Openai)];
                match Kind::parse(v.stt).filter(|_| v.stt != "auto") {
                    Some(Kind::FasterWhisper) => {
                        let mut list =
                            vec![make(Kind::FasterWhisper, Dir::Stt, Some(v.faster), None)];
                        list.extend(auto());
                        build(list, Some(Kind::FasterWhisper))
                    }
                    Some(k) => build(auto(), Some(k)),
                    None => build(auto(), None),
                }
            }
            Dir::Tts => {
                let kokoro = || make(Kind::Kokoro, Dir::Tts, None, None);
                let piper = || {
                    make(
                        Kind::Piper,
                        Dir::Tts,
                        None,
                        chosen_path(&v.piper_path, None),
                    )
                };
                // `mistral` is the setting's default, not necessarily a choice.
                if v.tts == "mistral" {
                    return build(vec![cloud(Kind::Mistral), kokoro(), piper()], None);
                }
                let auto = vec![kokoro(), piper(), cloud(Kind::Mistral), cloud(Kind::Openai)];
                build(auto, Kind::parse(v.tts))
            }
        }
    }

    /// `migrateDirection`: a lane already bound is left as is; else the
    /// explicit choice, else (stt) the first local engine, else the first that
    /// can run becomes `primary`, and the first runnable of the other kind
    /// (local ↔ cloud) `backup`.
    async fn migrate_direction(&self, v: &Retired, dir: Dir) -> Result<String, Failure> {
        let lane = dir.lane();
        if self.registry.get_model_for_topic(lane).await?.is_some() {
            return Ok(format!("{lane}: already bound, left as is"));
        }
        let mut runnable: Vec<(Candidate, bool)> = Vec::new();
        for c in Self::candidates_for(v, dir) {
            let ok = self.available(&unsaved(&c)).await.is_ok();
            if ok || c.explicit {
                let local = c.row.provider == LOCAL_AUDIO;
                runnable.push((c, local));
            }
        }
        let primary = runnable
            .iter()
            .position(|(c, _)| c.explicit)
            .or_else(|| {
                (dir == Dir::Stt)
                    .then(|| runnable.iter().position(|(_, l)| *l))
                    .flatten()
            })
            .or_else(|| (!runnable.is_empty()).then_some(0));
        let Some(primary) = primary else {
            return Ok(format!("{lane}: nothing configured, left unbound"));
        };
        let local = runnable[primary].1;
        let backup = runnable
            .iter()
            .enumerate()
            .find(|(i, (_, l))| *i != primary && *l != local)
            .map(|(i, _)| i);
        let name = runnable[primary].0.row.name.clone();
        let backup_name = backup.map(|i| runnable[i].0.row.name.clone());
        for (i, role) in std::iter::once((primary, "primary")).chain(backup.map(|b| (b, "backup")))
        {
            let c = &runnable[i].0;
            let row = if let Some(r) = self.registry.get_model(&c.row.name).await? {
                r
            } else {
                let mut m = unsaved(c).metadata.as_object().cloned().unwrap_or_default();
                m.insert("capabilitiesDetectedAt".into(), now_iso().into());
                self.register(&c.row, None, None, &Value::Object(m)).await?
            };
            let mut roles = row.topic_roles.as_object().cloned().unwrap_or_default();
            roles.insert(lane.into(), role.into());
            self.set_roles(&row, &Value::Object(roles)).await?;
        }
        Ok(match backup_name {
            Some(b) => format!("{lane}: {name} (backup {b})"),
            None => format!("{lane}: {name}"),
        })
    }

    /// `migrateVoiceSettingsToLanes`: once per install (a stored marker), the
    /// retired `voice.*` engines become the Transcription and Speech lanes.
    pub(crate) async fn migrate_to_lanes(&self) -> Result<Option<Vec<String>>, Failure> {
        let ctx = super::super::settings::ctx(self.state).await?;
        if octipus_models::js::truthy(&ctx.get(VOICE_LANES_MIGRATED).await?) {
            return Ok(None);
        }
        let v = self.retired().await?;
        let done = vec![
            self.migrate_direction(&v, Dir::Stt).await?,
            self.migrate_direction(&v, Dir::Tts).await?,
        ];
        ctx.set(VOICE_LANES_MIGRATED, Value::from(now_iso()), "system")
            .await?
            .map_err(Failure::internal)?;
        tracing::info!(result = ?done, "Voice engines moved to the Transcription and Speech lanes");
        Ok(Some(done))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::routes::voice) fn row(
        provider: &str,
        model_id: &str,
        endpoint: Option<&str>,
        metadata: Value,
    ) -> ModelConfigRow {
        ModelConfigRow {
            id: String::new(),
            name: "r".into(),
            provider: provider.into(),
            model_id: model_id.into(),
            endpoint: endpoint.map(Into::into),
            api_key_ref: None,
            org_id: None,
            owner_user_id: None,
            max_tokens: 0,
            context_window: 0,
            supports_vision: false,
            supports_audio_input: false,
            supports_tools: false,
            supports_streaming: false,
            default_temperature: None,
            default_top_p: None,
            default_max_tokens: None,
            topics: None,
            priority: 0,
            topic_roles: json!({}),
            cost_per_input_token: 0.0,
            cost_per_output_token: 0.0,
            is_enabled: true,
            is_default: false,
            metadata,
            from_workspace: false,
        }
    }

    #[test]
    fn rows_are_known_by_kind_and_direction() {
        assert_eq!(
            direction(&row(LOCAL_AUDIO, "kokoro:x", None, json!({}))),
            Some(Dir::Tts)
        );
        assert_eq!(
            direction(&row(
                "custom-openai",
                "openbmb/VoxCPM2",
                Some("http://h"),
                json!({})
            )),
            Some(Dir::Tts)
        );
        assert_eq!(
            direction(&row(
                "custom-openai",
                "fixture",
                Some("http://h"),
                json!({ "speech": { "direction": "tts" } })
            )),
            Some(Dir::Tts)
        );
        assert_eq!(
            direction(&row(
                "custom-openai",
                "fixture",
                Some("http://h"),
                json!({})
            )),
            None
        );
        assert_eq!(
            direction(&row("mistral", "voxtral-mini-tts-2603", None, json!({}))),
            Some(Dir::Tts)
        );
        assert_eq!(
            direction(&row("mistral", "mistral-large", None, json!({}))),
            None
        );
        assert_eq!(direction(&row("openai", "gpt-4o", None, json!({}))), None);
    }

    #[test]
    fn private_endpoints_match_node() {
        for (url, private) in [
            ("http://127.0.0.1:9/v1", true),
            ("http://localhost/x", true),
            ("http://[::1]:8/", true),
            ("http://10.1.2.3", true),
            ("http://172.20.0.1", true),
            ("http://172.40.0.1", false),
            ("http://box", true),
            ("http://box.lan", true),
            ("https://api.openai.com", false),
            ("nope", false),
        ] {
            assert_eq!(is_private_endpoint(url), private, "{url}");
        }
    }

    #[test]
    fn catalog_names_and_refusals() {
        assert!(catalog_entry(Kind::Kokoro, Dir::Stt, None).is_ok_and(|e| e.is_none()));
        let e = catalog_entry(Kind::FasterWhisper, Dir::Stt, Some("Systran/large"))
            .ok()
            .flatten();
        assert_eq!(
            e.map(|e| (e.name, e.model_id)),
            Some((
                "local faster-whisper Systran large".into(),
                "faster-whisper:Systran/large".into()
            ))
        );
        assert!(catalog_entry(Kind::FasterWhisper, Dir::Stt, Some("../x")).is_err());
    }

    #[test]
    fn merge_and_realtime_rules() {
        let stored =
            json!({ "realtime": { "protocol": "openai", "url": "ws://10.0.0.1" }, "voice": "a" });
        let patch = json!({ "voice": null, "realtime": { "protocol": "off" } });
        let merged = merge_speech(
            stored.as_object().unwrap_or(&Map::new()),
            patch.as_object().unwrap_or(&Map::new()),
        );
        assert_eq!(
            Value::Object(merged),
            json!({ "realtime": { "protocol": "off", "url": "ws://10.0.0.1" } })
        );
        let public =
            json!({ "realtime": { "protocol": "openai", "url": "wss://x.example.com:8443/rt" } });
        let local = json!({ "hosting": "local" });
        assert!(
            realtime_url_problem(public.as_object().unwrap_or(&Map::new()), Some(&local))
                .is_some_and(|p| p.contains("x.example.com:8443 is a public host"))
        );
        assert_eq!(
            realtime_url_problem(public.as_object().unwrap_or(&Map::new()), None),
            None
        );
    }
}
