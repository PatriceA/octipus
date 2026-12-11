//! Installing a local speech engine from the web (Settings → Voice):
//! src/voice/install-jobs.ts with the installers of whisper.ts
//! (`installWhisper`) and provision.ts (`installFasterWhisper`,
//! `installKokoro`). The download and build run on the server; the page
//! follows the job. A finished install is registered and bound to its lane
//! when that lane is free.
//!
//! One job per engine and model at a time, kept in memory: a restart loses
//! the log, not the install (the installers skip what is already there).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::Command;

use super::local;
use super::speech::{Dir, Kind, Speech, catalog_entry};
use crate::AppState;

const WHISPER_TAG: &str = "v1.7.4";
const WHISPER_REPO: &str = "https://github.com/ggerganov/whisper.cpp";
const MODEL_FILE: &str = "ggml-base.bin";
const KOKORO_RELEASE: &str =
    "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0";
const KOKORO_FILES: [&str; 2] = ["kokoro-v1.0.onnx", "voices-v1.0.bin"];
pub(crate) use super::speech::UV_INSTALL_HINT;

/// The progress callback of an installer.
pub(crate) type Progress = Arc<dyn Fn(&str) + Send + Sync>;

/// `SpeechInstallJob`.
#[derive(Clone)]
struct Job {
    engine: &'static str,
    size: Option<String>,
    stage: &'static str,
    log: Vec<String>,
    error: Option<String>,
    model: Option<String>,
    bound: Option<String>,
    started_at: i64,
    finished_at: Option<i64>,
}

impl Job {
    /// As `JSON.stringify` writes the job: fields in the order Node sets them.
    fn json(&self) -> Value {
        let mut m = Map::new();
        m.insert("engine".into(), self.engine.into());
        if let Some(s) = &self.size {
            m.insert("size".into(), s.clone().into());
        }
        m.insert("stage".into(), self.stage.into());
        m.insert("log".into(), self.log.clone().into());
        m.insert("startedAt".into(), self.started_at.into());
        if let Some(e) = &self.error {
            m.insert("error".into(), e.clone().into());
        }
        if let Some(x) = &self.model {
            m.insert("model".into(), x.clone().into());
        }
        if let Some(b) = &self.bound {
            m.insert("bound".into(), b.clone().into());
        }
        if let Some(f) = self.finished_at {
            m.insert("finishedAt".into(), f.into());
        }
        Value::Object(m)
    }
}

type Shared = Arc<Mutex<Job>>;

/// In start order, like Node's `Map` (a restarted key keeps its place).
fn table() -> &'static Mutex<Vec<(String, Shared)>> {
    static JOBS: OnceLock<Mutex<Vec<(String, Shared)>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `speechInstallJobs()`.
pub(crate) fn jobs() -> Vec<Value> {
    lock(table()).iter().map(|(_, j)| lock(j).json()).collect()
}

/// `startSpeechInstall(engine, opts)`: the job, at once. A second request
/// for the same engine and model while it runs gets the running job.
pub(crate) fn start(
    state: &Arc<AppState>,
    engine: &'static str,
    size: Option<&str>,
    make_primary: bool,
) -> Value {
    let size = (engine == "fasterwhisper").then(|| {
        size.map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("small")
            .to_owned()
    });
    let key = size
        .as_ref()
        .map_or_else(|| engine.to_owned(), |s| format!("{engine}:{s}"));
    let job: Shared = {
        let mut t = lock(table());
        if let Some((_, running)) = t.iter().find(|(k, _)| *k == key)
            && lock(running).stage == "running"
        {
            return lock(running).json();
        }
        let job = Arc::new(Mutex::new(Job {
            engine,
            size: size.clone(),
            stage: "running",
            log: vec![],
            error: None,
            model: None,
            bound: None,
            started_at: chrono::Utc::now().timestamp_millis(),
            finished_at: None,
        }));
        match t.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = Arc::clone(&job),
            None => t.push((key, Arc::clone(&job))),
        }
        job
    };
    let shown = lock(&job).json();
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let log = Arc::clone(&job);
        let progress: Progress = Arc::new(move |line: &str| {
            let mut j = lock(&log);
            j.log
                .push(crate::routes::voice::engines::js_head(line, 500).to_owned());
            if j.log.len() > 200 {
                j.log.remove(0);
            }
        });
        let result = run(&state, engine, size.as_deref(), make_primary, progress).await;
        let mut j = lock(&job);
        match result {
            Ok((model, bound)) => {
                j.model = Some(model);
                j.bound = Some(bound);
                j.stage = "done";
            }
            Err(e) => {
                tracing::error!(err = %e, engine, "Speech engine install failed");
                j.stage = "error";
                j.error = Some(e);
            }
        }
        j.finished_at = Some(chrono::Utc::now().timestamp_millis());
    });
    shown
}

async fn run(
    state: &AppState,
    engine: &str,
    size: Option<&str>,
    make_primary: bool,
    progress: Progress,
) -> Result<(String, String), String> {
    let (kind, dir) = match engine {
        "whisper" => (Kind::Whisper, Dir::Stt),
        "fasterwhisper" => (Kind::FasterWhisper, Dir::Stt),
        _ => (Kind::Kokoro, Dir::Tts),
    };
    // The name is checked before anything is downloaded under it.
    catalog_entry(kind, dir, size)?;
    match kind {
        Kind::Whisper => {
            let root = local::whisper_root()
                .ok_or("Cannot locate the Octipus installation above the working directory")?;
            install_whisper(&root, None, &progress).await?;
        }
        Kind::FasterWhisper => install_faster_whisper(size.unwrap_or("small"), &progress).await?,
        _ => install_kokoro(&local::kokoro_dir(), KOKORO_RELEASE, &progress).await?,
    }
    let sp = Speech::new(state).map_err(|e| e.to_string())?;
    let used = sp
        .use_engine(kind, dir, size, None, make_primary)
        .await
        .map_err(|e| e.to_string())??;
    Ok((
        used["row"]["name"].as_str().unwrap_or_default().to_owned(),
        used["bound"].as_str().unwrap_or_default().to_owned(),
    ))
}

fn has(bin: &str) -> bool {
    octipus_tools::shell::exec::which(bin).is_some()
}

/// `which(bin)` on `path`, or on the process's own PATH.
fn has_on(bin: &str, path: Option<&OsStr>) -> bool {
    path.map_or_else(
        || has(bin),
        |p| std::env::split_paths(p).any(|d| d.join(bin).is_file()),
    )
}

/// Each line of `stream` to `each`.
async fn lines(stream: impl AsyncRead + Unpin, each: impl Fn(&str)) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        each(&l);
    }
}

// ── whisper.cpp ─────────────────────────────────────────────────────────

/// `run(command, args)` of whisper.ts: every output line is progress.
async fn step(
    command: &str,
    args: &[&str],
    path: Option<&OsStr>,
    progress: &Progress,
) -> Result<(), String> {
    let failed = || format!("Command failed (exit null): {command} {}", args.join(" "));
    let mut cmd = Command::new(command);
    if let Some(p) = path {
        cmd.env("PATH", p);
        // The command itself is looked up on that PATH too.
        if let Some(found) = std::env::split_paths(p)
            .map(|d| d.join(command))
            .find(|f| f.is_file())
        {
            cmd = Command::new(found);
            cmd.env("PATH", p);
        }
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed())?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(failed());
    };
    let p = |l: &str| progress(l);
    tokio::join!(lines(out, p), lines(err, p));
    let status = child.wait().await.map_err(|_| failed())?;
    if status.success() {
        return Ok(());
    }
    Err(format!(
        "Command failed (exit {}): {command} {}",
        status
            .code()
            .map_or_else(|| "null".into(), |c| c.to_string()),
        args.join(" ")
    ))
}

/// `assertToolchain()`.
fn assert_toolchain(path: Option<&OsStr>) -> Result<(), String> {
    let mut missing = vec![];
    if !has_on("git", path) {
        missing.push("git");
    }
    if !has_on("cmake", path) {
        missing.push("cmake");
    }
    if !["cc", "gcc", "clang", "cl"].iter().any(|c| has_on(c, path)) {
        missing.push("a C/C++ compiler");
    }
    if missing.is_empty() {
        return Ok(());
    }
    let remedy = if cfg!(target_os = "macos") {
        "macOS: `xcode-select --install` then `brew install cmake`."
    } else if cfg!(windows) {
        "Windows: install Visual Studio Build Tools (C++), plus `winget install Kitware.CMake Git.Git`."
    } else {
        "Linux: install your distro build tools + cmake (e.g. `sudo pacman -S base-devel cmake git` or `sudo apt install build-essential cmake git`)."
    };
    Err(format!(
        "Missing build tools: {}. {remedy}",
        missing.join(", ")
    ))
}

/// The `whisper-cli` binary and every shared library under `dir`.
fn artifacts(dir: &Path, binary: &mut Option<PathBuf>, libs: &mut Vec<PathBuf>) {
    let lib = regex::Regex::new(if cfg!(target_os = "macos") {
        r"\.dylib$"
    } else if cfg!(windows) {
        r"\.dll$"
    } else {
        r"\.so(\.\d+)*$"
    })
    .ok();
    let name = local::whisper_binary(Path::new(""))
        .file_name()
        .map(ToOwned::to_owned);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.filter_map(Result::ok) {
        let path = e.path();
        let file = e.file_name();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            artifacts(&path, binary, libs);
        } else if Some(&file) == name.as_ref() && binary.is_none() {
            *binary = Some(path);
        } else if lib
            .as_ref()
            .is_some_and(|r| r.is_match(&file.to_string_lossy()))
        {
            libs.push(path);
        }
    }
}

/// Stream `url` into `dest`.
async fn download(url: &str, dest: &Path, failed: impl Fn(String) -> String) -> Result<(), String> {
    use tokio::io::AsyncWriteExt as _;
    let mut res = reqwest::get(url).await.map_err(|e| failed(e.to_string()))?;
    if !res.status().is_success() {
        return Err(failed(res.status().as_u16().to_string()));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| e.to_string())?;
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
    }
    file.flush().await.map_err(|e| e.to_string())
}

/// `installWhisper(onProgress)` into `root` (`<install>/models/whisper`):
/// build whisper.cpp, stage the binary and its libraries, fetch the model,
/// prove the binary runs. Concurrent calls wait for one build.
/// `path`: where the toolchain is looked up (tests); unset, the process's PATH.
pub(crate) async fn install_whisper(
    root: &Path,
    path: Option<&OsStr>,
    progress: &Progress,
) -> Result<(), String> {
    static BUILD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = if let Ok(g) = BUILD.try_lock() {
        g
    } else {
        progress("A whisper build is already in progress; waiting for it…");
        BUILD.lock().await
    };
    assert_toolchain(path)?;
    let parent = root.join(".build");
    let src = parent.join("whisper.cpp");
    let build = src.join("build");
    let (s, b) = (src.to_string_lossy(), build.to_string_lossy());
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&src);
    progress(&format!("Cloning whisper.cpp {WHISPER_TAG}…"));
    step(
        "git",
        &[
            "clone",
            "--depth",
            "1",
            "--branch",
            WHISPER_TAG,
            WHISPER_REPO,
            &s,
        ],
        path,
        progress,
    )
    .await?;
    progress("Configuring (cmake)…");
    step(
        "cmake",
        &[
            "-S",
            &s,
            "-B",
            &b,
            "-DBUILD_SHARED_LIBS=ON",
            "-DCMAKE_BUILD_TYPE=Release",
            "-DWHISPER_BUILD_EXAMPLES=ON",
        ],
        path,
        progress,
    )
    .await?;
    progress("Building (this can take a few minutes)…");
    step(
        "cmake",
        &["--build", &b, "--config", "Release", "-j"],
        path,
        progress,
    )
    .await?;
    progress("Staging binary + libraries…");
    let target = local::whisper_binary(root);
    let dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (mut binary, mut libs) = (None, vec![]);
    artifacts(&build, &mut binary, &mut libs);
    let binary = binary.ok_or("Build finished but no whisper-cli binary was produced.")?;
    // `fs.copy` follows the soname symlinks: real bytes, so the staged dir
    // survives deleting the build tree.
    std::fs::copy(&binary, &target).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&target)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode | 0o111))
            .map_err(|e| e.to_string())?;
    }
    for lib in libs {
        if let Some(name) = lib.file_name() {
            std::fs::copy(&lib, dir.join(name)).map_err(|e| e.to_string())?;
        }
    }
    let model = root.join(MODEL_FILE);
    if !model.exists() {
        progress(&format!("Downloading {MODEL_FILE}…"));
        download(
            &format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{MODEL_FILE}"),
            &model,
            |s| format!("Model download failed ({s})"),
        )
        .await?;
    }
    if let Err(why) = super::speech::probe_whisper_at(Some(root)).await.0 {
        return Err(format!("Whisper built but still won't run: {why}"));
    }
    let _ = std::fs::remove_dir_all(&parent);
    progress("Local voice installed and verified.");
    tracing::info!(dir = %dir.display(), tag = WHISPER_TAG, "whisper.cpp built + staged");
    Ok(())
}

// ── faster-whisper, Kokoro (provision.ts) ───────────────────────────────

/// `installFasterWhisper(model)`: resolve the uv env and download the model.
pub(crate) async fn install_faster_whisper(model: &str, progress: &Progress) -> Result<(), String> {
    if !has("uv") {
        return Err(format!("faster-whisper needs uv. {UV_INSTALL_HINT}"));
    }
    progress(&format!("Downloading faster-whisper \"{model}\" …"));
    let failed = |code: String| {
        format!(
            "faster-whisper could not load \"{model}\" (exit {code}); check the model name and that uv can reach the network."
        )
    };
    let mut child = Command::new("uv")
        .args([
            "run",
            "--python",
            "3.12",
            "--with",
            "faster-whisper",
            // The model name is an argument, never part of the program text.
            "python",
            "-c",
            "import sys; from faster_whisper import WhisperModel; WhisperModel(sys.argv[1], device=\"cpu\", compute_type=\"int8\"); print(\"ok\")",
            model,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed("null".into()))?;
    if let Some(err) = child.stderr.take() {
        lines(err, |l| {
            let t = l.trim();
            if !t.is_empty() {
                progress(t);
            }
        })
        .await;
    }
    let status = child.wait().await.map_err(|_| failed("null".into()))?;
    if !status.success() {
        return Err(failed(
            status
                .code()
                .map_or_else(|| "null".into(), |c| c.to_string()),
        ));
    }
    progress(&format!("faster-whisper \"{model}\" ready."));
    Ok(())
}

/// `installKokoro()` into `dir`, the files from `release`: skips what is there.
pub(crate) async fn install_kokoro(
    dir: &Path,
    release: &str,
    progress: &Progress,
) -> Result<(), String> {
    if !has("uv") {
        return Err(format!("Kokoro needs uv. {UV_INSTALL_HINT}"));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for name in KOKORO_FILES {
        let dest = dir.join(name);
        if dest.exists() {
            progress(&format!("{name} already present."));
            continue;
        }
        progress(&format!("Downloading {name} …"));
        download(&format!("{release}/{name}"), &dest, |s| {
            format!("Kokoro model download failed for {name} ({s}).")
        })
        .await?;
    }
    progress("Kokoro ready.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn script(dir: &Path, name: &str, body: &str) {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn collect() -> (Progress, Arc<Mutex<Vec<String>>>) {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s = Arc::clone(&seen);
        (Arc::new(move |l: &str| lock(&s).push(l.to_owned())), seen)
    }

    /// The whole whisper.cpp install against fake `git`, `cmake` and `cc`
    /// on a PATH of their own: the steps and their words as whisper.ts, the
    /// staged binary and libraries, the probe that runs it, the build tree
    /// removed.
    #[tokio::test]
    async fn whisper_install_stages_and_proves_the_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // `git clone … <dir>` makes the source dir; `cmake --build <b>` the artifacts.
        script(
            &bin,
            "git",
            "for a; do d=$a; done; /bin/mkdir -p \"$d\"; echo cloned",
        );
        script(
            &bin,
            "cmake",
            "if [ \"$1\" = --build ]; then /bin/mkdir -p \"$2/bin\" \"$2/src\"; printf '#!/bin/sh\\nexit 0\\n' > \"$2/bin/whisper-cli\"; echo lib > \"$2/src/libwhisper.so.1\"; echo stale > \"$2/src/libx.so.bak\"; fi; echo cmake $1",
        );
        script(&bin, "cc", "exit 0");
        let root = tmp.path().join("models/whisper");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(MODEL_FILE), b"model").unwrap();
        let (progress, seen) = collect();
        install_whisper(&root, Some(bin.as_os_str()), &progress)
            .await
            .unwrap();
        let staged = local::whisper_binary(&root);
        assert!(staged.exists());
        let dir = staged.parent().unwrap();
        assert!(dir.join("libwhisper.so.1").exists());
        assert!(!dir.join("libx.so.bak").exists());
        assert!(!root.join(".build").exists());
        let log = lock(&seen).clone();
        let src = root.join(".build/whisper.cpp");
        let build = src.join("build");
        assert_eq!(
            log,
            [
                format!("Cloning whisper.cpp {WHISPER_TAG}…"),
                "cloned".into(),
                "Configuring (cmake)…".into(),
                "cmake -S".into(),
                "Building (this can take a few minutes)…".into(),
                "cmake --build".into(),
                "Staging binary + libraries…".into(),
                "Local voice installed and verified.".into(),
            ]
        );
        let _ = (src, build);

        // No toolchain at all: the remedy, before anything is touched.
        let empty = tmp.path().join("none");
        std::fs::create_dir(&empty).unwrap();
        let err = install_whisper(&root, Some(empty.as_os_str()), &progress)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "Missing build tools: git, cmake, a C/C++ compiler. Linux: install your distro build tools + cmake (e.g. `sudo pacman -S base-devel cmake git` or `sudo apt install build-essential cmake git`)."
        );
        // A failing step names its command.
        script(&bin, "git", "echo nope >&2; exit 3");
        let err = install_whisper(&root, Some(bin.as_os_str()), &progress)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            format!(
                "Command failed (exit 3): git clone --depth 1 --branch {WHISPER_TAG} {WHISPER_REPO} {}",
                root.join(".build/whisper.cpp").display()
            )
        );
    }

    #[tokio::test]
    async fn kokoro_install_skips_present_files_and_reports_failed_downloads() {
        if !has("uv") {
            let (progress, _) = collect();
            let tmp = tempfile::tempdir().unwrap();
            let err = install_kokoro(tmp.path(), "http://127.0.0.1:9", &progress)
                .await
                .unwrap_err();
            assert_eq!(err, format!("Kokoro needs uv. {UV_INSTALL_HINT}"));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("kokoro-v1.0.onnx"), b"x").unwrap();
        // A release that answers 404 for the missing file.
        let app = axum::Router::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (progress, seen) = collect();
        let err = install_kokoro(tmp.path(), &format!("http://{addr}"), &progress)
            .await
            .unwrap_err();
        server.abort();
        assert_eq!(
            err,
            "Kokoro model download failed for voices-v1.0.bin (404)."
        );
        assert_eq!(
            *lock(&seen),
            [
                "kokoro-v1.0.onnx already present.",
                "Downloading voices-v1.0.bin …"
            ]
        );
    }
}
