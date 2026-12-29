//! The local speech engines: whisper.cpp (stt.ts `WhisperEngine`),
//! faster-whisper and Kokoro as resident `uv` workers (stt.ts
//! `residentFasterWhisper`, resident-worker.ts, tts.ts `KokoroEngine`) and
//! Piper (tts.ts `PiperEngine`).
//!
//! The Python workers are the same scripts Node runs, kept beside this file
//! (`workers/`); each is written to a private scratch directory for the
//! moment `uv` reads it, then removed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::AbortHandle;

use super::engines::{Scratch, js_head, speech_language, strip_non_speech};

/// A resident worker stops after this long without a request.
const IDLE: Duration = Duration::from_mins(10);

const FASTER_WHISPER_WORKER: &str = include_str!("workers/faster_whisper_worker.py");
const KOKORO_WORKER: &str = include_str!("workers/kokoro_tts_worker.py");

/// `KOKORO_DEFAULT_VOICE`.
const KOKORO_DEFAULT_VOICE: &str = "af_sarah";
/// `KOKORO_VOICES`: shown when the worker cannot be asked.
const KOKORO_VOICES: [&str; 11] = [
    "af_heart",
    "af_sarah",
    "af_bella",
    "af_nicole",
    "af_sky",
    "am_adam",
    "am_michael",
    "bf_emma",
    "bf_isabella",
    "bm_george",
    "bm_lewis",
];

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `kokoroModelDir()`.
pub(crate) fn kokoro_dir() -> PathBuf {
    std::env::var_os("KOKORO_MODEL_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| home().join(".local/share/kokoro"), PathBuf::from)
}

/// `KOKORO_LANG`: a voice names its language in its first letter.
fn kokoro_lang(voice: &str) -> &'static str {
    match voice.chars().next() {
        Some('b') => "en-gb",
        Some('e') => "es",
        Some('f') => "fr-fr",
        Some('h') => "hi",
        Some('i') => "it",
        Some('j') => "ja",
        Some('p') => "pt-br",
        Some('z') => "cmn",
        _ => "en-us",
    }
}

/// A number as `JSON.stringify` writes it: `1`, not `1.0`.
fn js_num(x: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    if x.fract() == 0.0 && x.abs() < 9e15 {
        json!(x as i64)
    } else {
        json!(x)
    }
}

/// `NVIDIA` driver installed (Linux): the CUDA wheels could be used.
fn nvidia_gpu_visible() -> bool {
    static SEEN: OnceLock<bool> = OnceLock::new();
    *SEEN.get_or_init(|| {
        !cfg!(target_os = "macos")
            && (Path::new("/dev/nvidiactl").exists()
                || octipus_tools::shell::exec::which("nvidia-smi").is_some())
    })
}

// ── resident workers (resident-worker.ts, stt.ts FasterWhisperEngine) ───

struct Proc {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

/// Why a request failed: the worker refused it (and is fine), or it is gone.
enum WorkerError {
    Reply(String),
    Gone(String),
}

/// How a worker words its start and reply failures (faster-whisper has its own).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    FasterWhisper,
    Resident(&'static str),
}

/// One helper process that stays up between requests: one request in, one
/// JSON line out, one at a time (the mutex is Node's promise chain).
pub(crate) struct Resident {
    me: Weak<Self>,
    flavor: Flavor,
    /// `uv`; tests run a shell script instead.
    program: &'static str,
    file: &'static str,
    script: &'static str,
    pre: Vec<String>,
    post: Vec<String>,
    proc: Mutex<Option<Proc>>,
    idle: StdMutex<Option<AbortHandle>>,
}

impl Resident {
    fn new(
        flavor: Flavor,
        file: &'static str,
        script: &'static str,
        pre: Vec<String>,
        post: Vec<String>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            flavor,
            program: "uv",
            file,
            script,
            pre,
            post,
            proc: Mutex::new(None),
            idle: StdMutex::new(None),
        })
    }

    fn name(&self) -> &'static str {
        match self.flavor {
            Flavor::FasterWhisper => "faster-whisper",
            Flavor::Resident(n) => n,
        }
    }

    fn cancel_idle(&self) {
        if let Some(h) = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            h.abort();
        }
    }

    fn arm_idle(&self) {
        let me = self.me.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            if let Some(me) = me.upgrade() {
                let mut g = me.proc.lock().await;
                kill(g.take()).await;
            }
        })
        .abort_handle();
        if let Some(old) = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(handle)
        {
            old.abort();
        }
    }

    /// Start the worker and wait for its `ready` line.
    async fn spawn(&self) -> Result<Proc, String> {
        let scratch = Scratch::new("octipus-speech-worker-")?;
        let path = scratch.0.join(self.file);
        tokio::fs::write(&path, self.script)
            .await
            .map_err(|e| e.to_string())?;
        let spawned = Command::new(self.program)
            .args(&self.pre)
            .arg(&path)
            .args(&self.post)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Model-load and download progress goes to the server log.
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn();
        let failed = |first: Option<&str>, error: Option<&str>| {
            let why = match (self.flavor, error, first) {
                (Flavor::Resident(_), Some(e), _) => format!(": {e}"),
                (_, _, Some(f)) => format!(": {}", js_head(f, 200)),
                _ => " (is `uv` installed?)".to_owned(),
            };
            format!("{} worker failed to start{why}", self.name())
        };
        let Ok(mut child) = spawned else {
            return Err(failed(None, None));
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(failed(None, None));
        };
        let mut lines = BufReader::new(stdout).lines();
        let first = lines.next_line().await.ok().flatten();
        // The interpreter has read the script by now.
        drop(scratch);
        let ready: Value = first
            .as_deref()
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or(Value::Null);
        if ready["ready"] != Value::Bool(true) {
            let _ = child.kill().await;
            return Err(failed(first.as_deref(), ready["error"].as_str()));
        }
        tracing::info!(worker = self.name(), device = ?ready.get("device"), "speech worker ready");
        Ok(Proc {
            child,
            stdin,
            lines,
        })
    }

    /// Send `bytes`, read one reply line. The exchange runs in its own task:
    /// a caller dropped mid-request (an interrupted prefetch, a closed socket)
    /// must not leave its reply unread for the next request to take.
    async fn request(&self, bytes: &[u8]) -> Result<Value, String> {
        let me = self
            .me
            .upgrade()
            .ok_or_else(|| format!("{} worker is gone", self.name()))?;
        let bytes = bytes.to_vec();
        tokio::spawn(async move { me.request_whole(&bytes).await })
            .await
            .map_err(|e| e.to_string())?
    }

    async fn request_whole(&self, bytes: &[u8]) -> Result<Value, String> {
        self.cancel_idle();
        let mut g = self.proc.lock().await;
        let result = self.exchange(&mut g, bytes).await;
        if let Err(WorkerError::Gone(_)) = &result {
            kill(g.take()).await;
        }
        if g.is_some() {
            self.arm_idle();
        }
        drop(g);
        result.map_err(|(WorkerError::Reply(e) | WorkerError::Gone(e))| e)
    }

    async fn exchange(&self, g: &mut Option<Proc>, bytes: &[u8]) -> Result<Value, WorkerError> {
        // A worker that exited between requests is replaced before it is written to.
        if g.as_mut()
            .is_some_and(|p| !matches!(p.child.try_wait(), Ok(None)))
        {
            kill(g.take()).await;
        }
        if g.is_none() {
            *g = Some(self.spawn().await.map_err(WorkerError::Gone)?);
        }
        let Some(p) = g.as_mut() else {
            return Err(WorkerError::Gone("worker missing".into()));
        };
        let name = self.name();
        let gone = |e: std::io::Error| WorkerError::Gone(e.to_string());
        p.stdin.write_all(bytes).await.map_err(gone)?;
        p.stdin.flush().await.map_err(gone)?;
        let line = p
            .lines
            .next_line()
            .await
            .ok()
            .flatten()
            .ok_or_else(|| WorkerError::Gone(format!("{name} worker closed unexpectedly")))?;
        // ponytail: Node's resident worker throws JSON.parse's own SyntaxError
        // text for a garbled line; faster-whisper's wording is used for both.
        let reply: Value = serde_json::from_str(&line).map_err(|_| {
            WorkerError::Gone(format!(
                "{name} worker answered with something that is not JSON: {}",
                js_head(&line, 200)
            ))
        })?;
        if let Some(e) = reply
            .get("error")
            .filter(|e| !e.is_null() && *e != "" && *e != false)
        {
            let e = e.as_str().map_or_else(|| e.to_string(), str::to_owned);
            return Err(WorkerError::Reply(format!("{name}: {e}")));
        }
        Ok(reply)
    }
}

async fn kill(proc: Option<Proc>) {
    if let Some(mut p) = proc {
        // EOF on stdin ends the worker; the kill makes sure.
        drop(p.stdin);
        let _ = p.child.kill().await;
    }
}

fn residents() -> &'static StdMutex<HashMap<String, Arc<Resident>>> {
    static R: OnceLock<StdMutex<HashMap<String, Arc<Resident>>>> = OnceLock::new();
    R.get_or_init(StdMutex::default)
}

fn resident(key: String, make: impl FnOnce() -> Arc<Resident>) -> Arc<Resident> {
    Arc::clone(
        residents()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_insert_with(make),
    )
}

/// `stopResidentSpeechWorkers` + `stopKokoroWorkers` (shutdown, tests).
pub async fn stop_workers() {
    let all: Vec<Arc<Resident>> = residents()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain()
        .map(|(_, r)| r)
        .collect();
    for r in all {
        r.cancel_idle();
        kill(r.proc.lock().await.take()).await;
    }
}

// ── faster-whisper ──────────────────────────────────────────────────────

/// What a faster-whisper row asks for.
#[derive(Debug, Clone)]
pub(crate) struct FasterWhisper {
    pub(crate) model: String,
    pub(crate) device: String,
    pub(crate) compute: Option<String>,
}

/// One transcript of a local engine.
pub(crate) struct LocalHeard {
    pub(crate) text: String,
    pub(crate) language: Option<String>,
}

impl FasterWhisper {
    /// `residentFasterWhisper(options)`: one worker per model, language,
    /// device and compute type.
    // ponytail: the worker idles out ten minutes after its last request,
    // not after its last engine lease is released; the same for one caller.
    fn worker(&self, language: &str) -> Arc<Resident> {
        let lang = speech_language(Some(language)).unwrap_or_else(|| "auto".into());
        let key = json!([
            self.model,
            lang,
            self.device,
            self.compute.clone().unwrap_or_default()
        ])
        .to_string();
        let gpu = self.device == "cuda" || (self.device == "auto" && nvidia_gpu_visible());
        let mut pre: Vec<String> = ["run", "--python", "3.12", "--with", "faster-whisper"]
            .map(str::to_owned)
            .to_vec();
        if gpu {
            pre.extend(
                [
                    "--with",
                    "nvidia-cublas-cu12",
                    "--with",
                    "nvidia-cudnn-cu12",
                ]
                .map(str::to_owned),
            );
        }
        let mut post = vec![
            "--model".to_owned(),
            self.model.clone(),
            "--language".into(),
            lang,
            "--device".into(),
            self.device.clone(),
        ];
        if let Some(c) = &self.compute {
            post.extend(["--compute-type".to_owned(), c.clone()]);
        }
        resident(format!("fw:{key}"), || {
            Resident::new(
                Flavor::FasterWhisper,
                "faster_whisper_worker.py",
                FASTER_WHISPER_WORKER,
                pre,
                post,
            )
        })
    }

    /// One window of 16 kHz mono s16le PCM.
    pub(crate) async fn send(&self, language: &str, pcm: &[u8]) -> Result<LocalHeard, String> {
        let len = u32::try_from(pcm.len()).map_err(|e| e.to_string())?;
        let mut bytes = len.to_be_bytes().to_vec();
        bytes.extend_from_slice(pcm);
        let reply = self.worker(language).request(&bytes).await?;
        Ok(LocalHeard {
            text: strip_non_speech(reply["text"].as_str().unwrap_or_default())
                .trim()
                .to_owned(),
            language: reply["language"]
                .as_str()
                .filter(|l| !l.is_empty())
                .map(str::to_owned),
        })
    }
}

// ── whisper.cpp (whisper.ts, stt.ts WhisperEngine) ──────────────────────

/// Whisper beside the other local models.
pub(crate) fn whisper_root() -> PathBuf {
    let program = whisper_binary(Path::new("whisper"));
    octipus_core::install::models_dir_with(&program.to_string_lossy()).join("whisper")
}

/// `${process.platform}-${process.arch}`.
pub(crate) fn platform_dir() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        a => a,
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        o => o,
    };
    format!("{os}-{arch}")
}

/// `whisperBinaryPath()` under `root`.
pub(crate) fn whisper_binary(root: &Path) -> PathBuf {
    root.join(platform_dir()).join(if cfg!(windows) {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    })
}

/// `whisperModelPath()`.
pub(crate) fn whisper_model_path() -> String {
    let model = whisper_root().join("ggml-base.bin");
    model.to_string_lossy().into_owned()
}

/// `whisperSpawnEnv(binary)`: co-located shared libraries first.
pub(crate) fn whisper_env(cmd: &mut Command, binary: &Path) {
    let dir = binary.parent().map(Path::to_path_buf).unwrap_or_default();
    let var = if cfg!(target_os = "macos") {
        "DYLD_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    let value = match std::env::var_os(var).filter(|v| !v.is_empty()) {
        Some(old) => {
            let mut v = dir.into_os_string();
            v.push(":");
            v.push(old);
            v
        }
        None => dir.into_os_string(),
    };
    cmd.env(var, value);
}

/// `WhisperEngine.transcribeFile` for a clip already in whisper's own
/// format (16 kHz mono s16 WAV).
pub(crate) async fn whisper(
    model_path: &str,
    wav: &[u8],
    language: &str,
) -> Result<LocalHeard, String> {
    whisper_at(Some(&whisper_root()), model_path, wav, language).await
}

/// [`whisper`] with the install root given.
pub(crate) async fn whisper_at(
    root: Option<&Path>,
    model_path: &str,
    wav: &[u8],
    language: &str,
) -> Result<LocalHeard, String> {
    let binary = root.map(whisper_binary).filter(|b| b.exists()).ok_or(
        "Local whisper is not installed. Run `octi setup` to install it, or use a hosted STT model (voxtral-*, whisper-1).",
    )?;
    let dir = Scratch::new("whisper-")?;
    let audio = dir.0.join("audio-16k.wav");
    tokio::fs::write(&audio, wav)
        .await
        .map_err(|e| e.to_string())?;
    let lang = speech_language(Some(language)).unwrap_or_else(|| "auto".into());
    let mut cmd = Command::new(&binary);
    cmd.arg("-m")
        .arg(model_path)
        .arg("-f")
        .arg(&audio)
        .args(["-l", &lang, "--output-json"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    whisper_env(&mut cmd, &binary);
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("Whisper failed (exit null): {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "Whisper failed (exit {}): {}",
            out.status
                .code()
                .map_or_else(|| "null".into(), |c| c.to_string()),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let mut json_path = audio.into_os_string();
    json_path.push(".json");
    let raw = tokio::fs::read(&json_path)
        .await
        .map_err(|_| "Whisper did not produce JSON output".to_owned())?;
    let raw: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let joined: String = raw["transcription"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["text"].as_str())
        .collect();
    Ok(LocalHeard {
        text: strip_non_speech(&joined).trim().to_owned(),
        language: raw["result"]["language"]
            .as_str()
            .filter(|l| !l.is_empty())
            .map(str::to_owned),
    })
}

// ── Kokoro ──────────────────────────────────────────────────────────────

fn kokoro_worker() -> Arc<Resident> {
    let dir = kokoro_dir().to_string_lossy().into_owned();
    resident(format!("kokoro:{dir}"), || {
        Resident::new(
            Flavor::Resident("Kokoro"),
            "kokoro_tts_worker.py",
            KOKORO_WORKER,
            [
                "run",
                "--python",
                "3.12",
                "--with",
                "kokoro-onnx",
                "--with",
                "soundfile",
            ]
            .map(str::to_owned)
            .to_vec(),
            vec!["--model-dir".into(), dir],
        )
    })
}

fn line(v: &Value) -> Vec<u8> {
    let mut s = v.to_string();
    s.push('\n');
    s.into_bytes()
}

/// `KokoroEngine.synthesize`: a WAV.
pub(crate) async fn kokoro(
    text: &str,
    voice: Option<&str>,
    speed: Option<f64>,
) -> Result<Vec<u8>, String> {
    let voice = voice
        .filter(|v| !v.is_empty())
        .unwrap_or(KOKORO_DEFAULT_VOICE);
    let dir = Scratch::new("kokoro-")?;
    let out = dir.0.join("out.wav");
    kokoro_worker()
        .request(&line(&json!({
            "text": text, "out": out.to_string_lossy(), "voice": voice,
            "speed": js_num(speed.filter(|s| *s != 0.0).unwrap_or(1.0)), "lang": kokoro_lang(voice),
        })))
        .await?;
    tokio::fs::read(&out).await.map_err(|e| e.to_string())
}

/// `KokoroEngine.getVoices`.
pub(crate) async fn kokoro_voices() -> Vec<String> {
    match kokoro_worker()
        .request(&line(&json!({ "voices": true })))
        .await
    {
        Ok(reply) => {
            let v: Vec<String> = reply["voices"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            if v.is_empty() {
                KOKORO_VOICES.map(str::to_owned).to_vec()
            } else {
                v
            }
        }
        Err(err) => {
            tracing::debug!(%err, "Kokoro voices could not be listed; showing the built-in list");
            KOKORO_VOICES.map(str::to_owned).to_vec()
        }
    }
}

// ── Piper ───────────────────────────────────────────────────────────────

fn piper_config_path(model_path: &str) -> String {
    let Some(stem) = model_path.strip_suffix(".onnx") else {
        return model_path.to_owned();
    };
    let legacy = format!("{stem}.json");
    if Path::new(&legacy).is_file() {
        legacy
    } else {
        format!("{model_path}.json")
    }
}

/// `PiperEngine.synthesize`: a WAV.
pub(crate) async fn piper(
    model_path: &str,
    text: &str,
    speed: Option<f64>,
) -> Result<Vec<u8>, String> {
    let config = piper_config_path(model_path);
    let dir = Scratch::new("piper-")?;
    let out = dir.0.join("out.wav");
    let mut cmd = Command::new("piper");
    cmd.args(["--model", model_path, "--config", &config, "--output_file"])
        .arg(&out);
    if let Some(s) = speed.filter(|s| *s != 0.0 && (*s - 1.0).abs() > f64::EPSILON) {
        cmd.args(["--length_scale", &(1.0 / s).to_string()]);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Piper failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| format!("Piper failed: {e}"))?;
    }
    let done = child
        .wait_with_output()
        .await
        .map_err(|e| format!("Piper failed: {e}"))?;
    if !done.status.success() {
        return Err(format!(
            "Piper failed: {}",
            String::from_utf8_lossy(&done.stderr)
        ));
    }
    tokio::fs::read(&out).await.map_err(|e| e.to_string())
}

/// `PiperEngine.getVoices`: the `.onnx` files under `~/.local/share/piper/voices`.
pub(crate) fn piper_voices() -> Vec<String> {
    let dir = home().join(".local/share/piper/voices");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        // Node: `endsWith('.onnx')`, case and all.
        .filter(|f| {
            #[allow(clippy::case_sensitive_file_extension_comparisons)]
            f.ends_with(".onnx")
        })
        .map(|f| dir.join(f).to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request whose caller is dropped mid-exchange (barge-in aborting a
    /// prefetched Kokoro synthesis) still consumes its own reply line.
    #[tokio::test]
    async fn dropped_request_does_not_desync_the_worker() {
        const ECHO: &str = r#"echo '{"ready":true}'
while read l; do
  [ "$l" = slow ] && sleep 0.3
  echo "{\"got\":\"$l\"}"
done
"#;
        let worker = Arc::new_cyclic(|me| Resident {
            me: me.clone(),
            flavor: Flavor::Resident("Kokoro"),
            program: "sh",
            file: "echo.sh",
            script: ECHO,
            pre: vec![],
            post: vec![],
            proc: Mutex::new(None),
            idle: StdMutex::new(None),
        });
        let w = Arc::clone(&worker);
        let prefetch = tokio::spawn(async move { w.request(b"slow\n").await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        prefetch.abort();
        let reply = worker.request(b"fast\n").await.unwrap();
        assert_eq!(reply, json!({"got": "fast"}));
        worker.cancel_idle();
        kill(worker.proc.lock().await.take()).await;
    }

    #[test]
    fn kokoro_language_and_numbers() {
        assert_eq!(kokoro_lang("af_sarah"), "en-us");
        assert_eq!(kokoro_lang("bf_emma"), "en-gb");
        assert_eq!(kokoro_lang("zf_x"), "cmn");
        assert_eq!(js_num(1.0).to_string(), "1");
        assert_eq!(js_num(1.25).to_string(), "1.25");
    }

    #[test]
    fn piper_uses_downloaded_sidecar_and_preserves_legacy_config() {
        let dir = Scratch::new("piper-config-").unwrap();
        let model = dir.0.join("de_DE-thorsten-medium.onnx");
        let standard = model.with_extension("onnx.json");
        let legacy = model.with_extension("json");
        std::fs::write(&standard, "{}").unwrap();
        assert_eq!(
            piper_config_path(model.to_str().unwrap()),
            standard.to_str().unwrap()
        );
        std::fs::write(&legacy, "{}").unwrap();
        assert_eq!(
            piper_config_path(model.to_str().unwrap()),
            legacy.to_str().unwrap()
        );
    }
}
