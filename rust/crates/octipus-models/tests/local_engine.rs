//! The local embedding engine (`src/local_engine`) against a fake release
//! server and a fake `llama-server` (a Python script): the install job end
//! to end (release API digest, download, extract, probe, start, probe
//! embedding, register, activate, clean old builds), its busy rule, a
//! checksum mismatch, a binary that fails `--version`, removal, crashes,
//! model switches and the idle stop. No network. `node_parity` runs the same
//! pure parts, downloads and extractions through Node's module
//! (tests/local-engine-peer.ts) and compares. Every engine started is
//! stopped before the test ends (and spawned `kill_on_drop`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_models::local_engine::download::{DownloadOptions, download_verified};
use octipus_models::local_engine::manifest::{local_embedding_model, this_platform_key};
use octipus_models::local_engine::{
    EnginePaths, EngineRow, EngineRows, EngineVariant, Installer, LocalEngine, LocalEngineError,
    Sources, Stage, engine_env, extract_archive, manifest, probe_engine,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const FAKE_ENGINE: &str = r"#!/usr/bin/env python3
import sys, os, json, signal
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
if '--version' in a:
    print('version: 9999 (fake)', file=sys.stderr)
    sys.exit(0)
model = a[a.index('-m') + 1]
port = int(a[a.index('--port') + 1])
head = open(model, 'rb').read(32).split(b'\n')[0].decode()
if head.startswith('slow '):
    import time
    time.sleep(1)
    head = head[5:]
if head == 'crash':
    print('fake engine: crashing', file=sys.stderr)
    sys.exit(3)
dims = int(head.split('=')[1])
def term(*_):
    open(model + '.term', 'w').close()
    os._exit(0)
signal.signal(signal.SIGTERM, term)
key = os.environ.get('LLAMA_API_KEY')
leak = [k for k in os.environ if k.startswith('OCTIPUS_SECRET')]
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def auth(self):
        if leak or self.headers.get('authorization') != 'Bearer ' + key:
            self.send_response(401); self.end_headers(); return False
        return True
    def reply(self, obj):
        b = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def do_GET(self):
        if self.auth(): self.reply({'status': 'ok'})
    def do_POST(self):
        if not self.auth(): return
        self.rfile.read(int(self.headers.get('content-length', 0)))
        self.reply({'data': [{'embedding': [0.5] * dims}]})
HTTPServer(('127.0.0.1', port), H).serve_forever()
";

const BAD_ENGINE: &str = "#!/bin/sh\necho 'error while loading shared libraries' >&2\nexit 1\n";

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// ── A fake HTTP server (routes, Range, a first-time drop) ─────────────

#[derive(Clone)]
struct Route {
    status: u16,
    body: Vec<u8>,
    /// The first request gets only this many bytes, then the connection drops.
    drop_after: Option<usize>,
}

fn ok(body: impl Into<Vec<u8>>) -> Route {
    Route {
        status: 200,
        body: body.into(),
        drop_after: None,
    }
}

type Log = Arc<Mutex<Vec<(String, Option<String>)>>>;

async fn serve(routes: HashMap<String, Route>) -> (String, Log) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Arc::default();
    let dropped = Arc::new(Mutex::new(HashSet::new()));
    let routes = Arc::new(routes);
    let l = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (routes, log, dropped) = (routes.clone(), l.clone(), dropped.clone());
            tokio::spawn(async move {
                let mut s = BufReader::new(stream);
                let mut first = String::new();
                if s.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                let mut range = None;
                loop {
                    let mut h = String::new();
                    if s.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = Some(v.trim().trim_end_matches('-').to_owned());
                    }
                }
                log.lock().unwrap().push((path.clone(), range.clone()));
                let route = routes.get(&path).cloned().unwrap_or(Route {
                    status: 404,
                    body: b"not found".to_vec(),
                    drop_after: None,
                });
                let from: usize = range.as_deref().map_or(0, |r| r.parse().unwrap());
                let (status, body) = if from >= route.body.len() && from > 0 {
                    (416, Vec::new())
                } else if from > 0 && route.status == 200 {
                    (206, route.body[from..].to_vec())
                } else {
                    (route.status, route.body.clone())
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let w = s.get_mut();
                let _ = w.write_all(head.as_bytes()).await;
                let cut = route
                    .drop_after
                    .filter(|_| dropped.lock().unwrap().insert(path.clone()));
                let _ = w
                    .write_all(&body[..cut.unwrap_or(body.len()).min(body.len())])
                    .await;
                let _ = w.flush().await;
            });
        }
    });
    (base, log)
}

// ── Fixtures ────────────────────────────────────────────────────────

fn write_exe(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `.tar.gz` release holding `build/bin/llama-server`.
fn release_tarball(dir: &Path, script: &str) -> Vec<u8> {
    let src = dir.join("src");
    write_exe(&src.join("build/bin/llama-server"), script);
    std::fs::write(src.join("build/bin/libggml.so"), "lib").unwrap();
    let out = dir.join("release.tar.gz");
    let st = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&out)
        .arg("-C")
        .arg(&src)
        .arg("build")
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::read(out).unwrap()
}

/// A model file of the pinned size whose first line tells the fake its
/// dimension (sparse: no real disk), marked verified as an earlier install
/// would have left it.
fn place_model(paths: &EnginePaths, id: &str, head: &str, marked: bool) {
    let model = local_embedding_model(Some(id)).unwrap();
    let file = paths.model_file_path(model);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!("{head}\n")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(model.size)
        .unwrap();
    if marked {
        std::fs::write(paths.model_dir(model).join(".verified"), &model.sha256).unwrap();
    }
}

/// The fake engine placed as the active build, without an install.
fn place_engine(paths: &EnginePaths) {
    let key = this_platform_key().unwrap();
    let tag = &manifest().engine.tag;
    write_exe(
        &paths
            .engine_dir(&key, tag, EngineVariant::Cpu)
            .join("llama-server"),
        FAKE_ENGINE,
    );
    std::fs::write(
        paths.engines_root().join("active.json"),
        format!("{{\"tag\":\"{tag}\",\"variant\":\"cpu\"}}\n"),
    )
    .unwrap();
}

#[derive(Default)]
struct FakeRows {
    registered: Mutex<Vec<EngineRow>>,
    holder: Mutex<Option<String>>,
    removed: Mutex<u32>,
    /// `remove_all` never answers (a cancelled removal).
    hang: std::sync::atomic::AtomicBool,
}

impl EngineRows for FakeRows {
    async fn register(&self, row: EngineRow) -> Result<bool, String> {
        let mut h = self.holder.lock().unwrap();
        let name = row.name.clone();
        self.registered.lock().unwrap().push(row);
        Ok(h.get_or_insert(name.clone()) == &name)
    }
    async fn remove_all(&self) -> Result<Vec<String>, String> {
        if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        *self.removed.lock().unwrap() += 1;
        let names = self
            .registered
            .lock()
            .unwrap()
            .drain(..)
            .map(|r| r.name)
            .collect();
        Ok(names)
    }
}

fn release_json(name: &str, archive: &[u8], digest: &str) -> Vec<u8> {
    json!({ "assets": [
        { "name": "llama-b12373-bin-macos-arm64.tar.gz", "browser_download_url": "https://evil.example/x", "digest": "sha256:00", "size": 1 },
        { "name": name, "browser_download_url": "https://evil.example/y", "digest": digest, "size": archive.len() },
    ]})
    .to_string()
    .into_bytes()
}

const ASSET: &str = "llama-b12373-bin-ubuntu-x64.tar.gz";

fn release_routes(archive: &[u8], digest: &str) -> HashMap<String, Route> {
    let m = &manifest().engine;
    HashMap::from([
        (
            format!("/repos/{}/releases/tags/{}", m.repo, m.tag),
            ok(release_json(ASSET, archive, digest)),
        ),
        (
            format!("/{}/releases/download/{}/{ASSET}", m.repo, m.tag),
            ok(archive.to_vec()),
        ),
    ])
}

fn sources(base: &str) -> Sources {
    Sources {
        github_api: base.into(),
        github: base.into(),
        huggingface: base.into(),
    }
}

fn supported() -> bool {
    this_platform_key().as_deref() == Some("linux-x64")
}

// ── Tests ───────────────────────────────────────────────────────────

#[tokio::test]
async fn install_job_end_to_end() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let archive = release_tarball(tmp.path(), FAKE_ENGINE);
    let (base, log) = serve(release_routes(
        &archive,
        &format!("sha256:{}", sha(&archive)),
    ))
    .await;
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_model(&paths, "embeddinggemma-2", "dims=768", true);
    // An older build and an interrupted staging folder are cleaned on activation.
    std::fs::create_dir_all(paths.engines_root().join("b1/linux-x64")).unwrap();
    std::fs::create_dir_all(paths.engines_root().join(".staging-old")).unwrap();
    let engine = LocalEngine::new(paths.clone(), None);
    let rows = Arc::new(FakeRows::default());
    let updates = Arc::new(Mutex::new(Vec::new()));
    let mut installer = Installer::new(engine.clone(), rows.clone(), sources(&base));
    Arc::get_mut(&mut installer).unwrap().retry_delay = Some(Duration::from_millis(10));
    let u = updates.clone();
    let job = installer
        .start(
            "owner-1",
            None,
            Some(Arc::new(move |j| u.lock().unwrap().push(j.stage))),
            None,
        )
        .unwrap();
    assert_eq!(job.stage, Stage::Engine);
    assert_eq!(job.model_id, "embeddinggemma-2");
    // The same request joins; another model is refused while it runs.
    assert_eq!(
        installer
            .start("owner-2", Some("embeddinggemma-2"), None, None)
            .unwrap()
            .id,
        job.id
    );
    assert_eq!(
        installer.start("owner-2", Some("qwen3-embedding-0.6b"), None, None),
        Err(LocalEngineError::Busy(
            "An install of embeddinggemma-2 is running; try again when it finishes.".into()
        ))
    );
    assert!(matches!(
        installer.remove().await,
        Err(LocalEngineError::Busy(_))
    ));
    let done = installer.wait().await.unwrap();
    assert_eq!(done.error, None, "{done:?}");
    assert_eq!(done.stage, Stage::Done);
    assert_eq!(done.bound, Some(true));
    assert_eq!(done.model_name.as_deref(), Some("local embeddinggemma-2"));
    assert_eq!(
        done.status_text,
        "Installed; local embeddinggemma-2 is the embedding model."
    );
    let stages = updates.lock().unwrap().clone();
    // No `model` stage: the model was already verified (no download).
    for s in [Stage::Engine, Stage::Probe, Stage::Register, Stage::Done] {
        assert!(stages.contains(&s), "{stages:?}");
    }
    let row = rows.registered.lock().unwrap()[0].clone();
    assert_eq!(
        (row.name.as_str(), row.provider, row.model_id.as_str()),
        ("local embeddinggemma-2", "local-engine", "embeddinggemma-2")
    );
    assert_eq!(row.metadata["dims"], 768);
    assert_eq!(row.metadata["engine"]["tag"], manifest().engine.tag);
    assert_eq!(
        std::fs::read_to_string(paths.engines_root().join("active.json")).unwrap(),
        "{\"tag\":\"b12373\",\"variant\":\"cpu\"}\n"
    );
    assert!(!paths.engines_root().join("b1").exists());
    assert!(!paths.engines_root().join(".staging-old").exists());
    assert!(
        paths
            .engine_dir("linux-x64", "b12373", EngineVariant::Cpu)
            .join("libggml.so")
            .exists()
    );
    let status = engine.status();
    assert!(status.running && status.model.as_deref() == Some("embeddinggemma-2"));
    let serialized = serde_json::to_value(&done).unwrap();
    assert_eq!(serialized["variant"], "cpu");
    assert!(serialized.get("error").is_none());

    // Again: the verified build is kept (no second download), another row
    // already holds the lane for a second model.
    place_model(&paths, "embeddinggemma-300m", "dims=768", true);
    installer
        .start("owner-1", Some("embeddinggemma-300m"), None, None)
        .unwrap();
    let again = installer.wait().await.unwrap();
    assert_eq!(
        (again.stage, again.bound),
        (Stage::Done, Some(false)),
        "{again:?}"
    );
    assert!(
        again
            .note
            .unwrap()
            .starts_with("Your current embedding model stays in use.")
    );
    let downloads = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p.contains("/releases/download/"))
        .count();
    assert_eq!(downloads, 1);

    let removed = installer.remove().await.unwrap();
    assert_eq!(
        removed,
        vec!["local embeddinggemma-2", "local embeddinggemma-300m"]
    );
    assert!(!engine.status().running);
    assert!(!paths.engines_root().exists());
    assert!(
        !paths
            .model_dir(local_embedding_model(None).unwrap())
            .exists()
    );
    assert_eq!(installer.job(), None);
}

#[tokio::test]
async fn install_refuses_a_wrong_checksum_and_a_binary_that_does_not_run() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let archive = release_tarball(tmp.path(), FAKE_ENGINE);
    let wrong = sha(b"something else");
    let (base, _) = serve(release_routes(&archive, &format!("sha256:{wrong}"))).await;
    let paths = EnginePaths::new(tmp.path().join("models"));
    let engine = LocalEngine::new(paths.clone(), None);
    let mut installer = Installer::new(
        engine.clone(),
        Arc::new(FakeRows::default()),
        sources(&base),
    );
    Arc::get_mut(&mut installer).unwrap().retry_delay = Some(Duration::from_millis(10));
    installer.start("o", None, None, None).unwrap();
    let job = installer.wait().await.unwrap();
    let m = &manifest().engine;
    assert_eq!(job.stage, Stage::Error);
    assert_eq!(
        job.error.unwrap(),
        format!(
            "Checksum mismatch for {base}/{}/releases/download/{}/{ASSET}: expected {wrong}, got {}",
            m.repo,
            m.tag,
            sha(&archive)
        )
    );
    assert_eq!(job.status_text, "Install failed");

    let bad_dir = tempfile::tempdir().unwrap();
    let bad = release_tarball(bad_dir.path(), BAD_ENGINE);
    let (base, _) = serve(release_routes(&bad, &format!("sha256:{}", sha(&bad)))).await;
    let installer = Installer::new(
        engine.clone(),
        Arc::new(FakeRows::default()),
        sources(&base),
    );
    installer.start("o", None, None, None).unwrap();
    let job = installer.wait().await.unwrap();
    assert_eq!(
        job.error.as_deref(),
        Some("The downloaded llama-server does not run on this machine (`--version` failed).")
    );
    assert!(
        !paths
            .engine_dir("linux-x64", &m.tag, EngineVariant::Cpu)
            .exists()
    );
    assert!(paths.active_engine().is_none());
    engine.stop().await;
}

#[tokio::test]
async fn supervisor_crashes_switches_and_idle_stop() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "dims=768", false);
    place_model(&paths, "qwen3-embedding-0.6b", "dims=1024", false);
    place_model(&paths, "embeddinggemma-300m", "crash", false);
    let engine = LocalEngine::new(paths.clone(), Some(Duration::from_millis(300)));

    assert_eq!(
        engine.ensure("nope").await.unwrap_err(),
        "Unknown local embedding model \"nope\""
    );
    let a = engine.ensure("embeddinggemma-2").await.unwrap();
    assert_eq!(
        engine.ensure("embeddinggemma-2").await.unwrap().port,
        a.port
    );
    // Another model switches the engine.
    let dims = engine
        .use_engine("qwen3-embedding-0.6b", |h| async move {
            let v: Value = reqwest::Client::new()
                .post(format!("http://127.0.0.1:{}/v1/embeddings", h.port))
                .bearer_auth(&h.api_key)
                .json(&json!({ "input": ["x"] }))
                .send()
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            Ok(v["data"][0]["embedding"].as_array().unwrap().len())
        })
        .await
        .unwrap();
    assert_eq!(dims, 1024);
    assert_eq!(
        engine.status().model.as_deref(),
        Some("qwen3-embedding-0.6b")
    );
    // The old engine is gone: its port no longer answers.
    assert!(
        reqwest::get(format!("http://127.0.0.1:{}/health", a.port))
            .await
            .is_err()
    );

    // Idle: stopped after the idle time.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(!engine.status().running);

    // Crashes: a failed start counts, three in five minutes stop restarts.
    for _ in 0..3 {
        let e = engine.ensure("embeddinggemma-300m").await.unwrap_err();
        assert!(
            e.starts_with("llama-server exited (code 3) while starting: fake engine: crashing"),
            "{e}"
        );
    }
    assert_eq!(engine.status().recent_crashes, 3);
    assert_eq!(
        engine.ensure("embeddinggemma-2").await.unwrap_err(),
        "The local embedding engine crashed 3 times in 5 minutes; not restarting. See the logs."
    );
    engine.stop().await;
    assert!(!engine.status().running);
}

#[tokio::test]
async fn not_installed_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = LocalEngine::new(EnginePaths::new(tmp.path()), None);
    let model = local_embedding_model(None).unwrap();
    assert!(!engine.is_model_installed(model));
    let e = engine.ensure(&model.id).await.unwrap_err();
    assert!(
        e.starts_with("The local embedding engine is not installed."),
        "{e}"
    );
}

#[tokio::test]
async fn first_start_stops_when_idle() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "dims=768", false);
    let engine = LocalEngine::new(paths, Some(Duration::from_millis(50)));
    engine.ensure("embeddinggemma-2").await.unwrap();
    let idle = tokio::time::timeout(Duration::from_secs(3), async {
        while engine.status().running {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    engine.stop().await;
    assert!(idle.is_ok(), "first start must arm idle shutdown");
}

#[tokio::test]
async fn concurrent_callers_share_one_engine_and_errors_release_requests() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "dims=768", false);
    let engine = LocalEngine::new(paths, None);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let engine = engine.clone();
        tasks.spawn(async move { engine.ensure("embeddinggemma-2").await });
    }
    let mut ports = HashSet::new();
    while let Some(result) = tasks.join_next().await {
        ports.insert(result.unwrap().unwrap().port);
    }
    let started = std::time::Instant::now();
    for _ in 0..100 {
        ports.insert(engine.ensure("embeddinggemma-2").await.unwrap().port);
    }
    eprintln!("100 warm engine lookups: {:?}", started.elapsed());
    let result = engine
        .use_engine("embeddinggemma-2", |_| async {
            Err::<(), _>("embedding refused".into())
        })
        .await;
    engine.stop().await;
    assert_eq!(ports.len(), 1, "concurrent starts must share one process");
    assert_eq!(result.unwrap_err(), "embedding refused");
    assert!(!engine.status().running);
}

#[tokio::test]
async fn cancelled_embedding_releases_its_in_flight_slot() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "dims=768", false);
    let engine = LocalEngine::new(paths, Some(Duration::from_millis(50)));
    let (entered, ready) = tokio::sync::oneshot::channel();
    let worker_engine = engine.clone();
    let worker = tokio::spawn(async move {
        worker_engine
            .use_engine("embeddinggemma-2", |_| async move {
                entered.send(()).unwrap();
                std::future::pending::<Result<(), String>>().await
            })
            .await
    });
    ready.await.unwrap();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    // Arm idle shutdown explicitly: this test isolates cancellation from
    // first-start idle scheduling.
    engine.ensure("embeddinggemma-2").await.unwrap();
    let idle = tokio::time::timeout(Duration::from_secs(3), async {
        while engine.status().running {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    engine.stop().await;
    assert!(idle.is_ok(), "cancelled request must not keep engine busy");
}

#[tokio::test]
async fn stop_during_a_pending_start_leaves_no_engine_running() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "slow dims=768", false);
    let engine = LocalEngine::new(paths, None);
    let starter = engine.clone();
    let start = tokio::spawn(async move { starter.ensure("embeddinggemma-2").await });
    // The process is spawned and not yet healthy (the fake sleeps 1 s).
    tokio::time::sleep(Duration::from_millis(300)).await;
    engine.stop().await;
    let outcome = start.await.unwrap();
    let running = engine.status().running;
    engine.stop().await;
    outcome.unwrap();
    assert!(!running, "a stop must not miss an engine that was starting");
}

#[tokio::test]
async fn cancelled_removal_releases_the_install_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = LocalEngine::new(EnginePaths::new(tmp.path().join("models")), None);
    let rows = Arc::new(FakeRows::default());
    rows.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let installer = Installer::new(engine, rows.clone(), Sources::default());
    let cancelled = tokio::time::timeout(Duration::from_millis(100), installer.remove()).await;
    assert!(cancelled.is_err(), "the removal hangs until cancelled");
    rows.hang.store(false, std::sync::atomic::Ordering::SeqCst);
    let removed = tokio::time::timeout(Duration::from_secs(5), installer.remove())
        .await
        .expect("a removal after a cancelled one must not wait");
    assert!(removed.is_ok(), "{removed:?}");
    assert!(installer.wait().await.is_none());
}

#[tokio::test]
async fn download_resumes_after_a_dropped_connection() {
    let body = vec![7u8; 100_000];
    let (base, log) = serve(HashMap::from([(
        "/f".to_owned(),
        Route {
            status: 200,
            body: body.clone(),
            drop_after: Some(40_000),
        },
    )]))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("sub/f.bin");
    let seen = Mutex::new(Vec::new());
    let progress = |d: u64, t: Option<u64>| seen.lock().unwrap().push((d, t));
    download_verified(
        &reqwest::Client::new(),
        &format!("{base}/f"),
        &target,
        &sha(&body),
        &DownloadOptions {
            size: Some(100_000),
            on_progress: Some(&progress),
            retry_delay: Some(Duration::from_millis(5)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), body);
    assert!(!tmp.path().join("sub/f.bin.part").exists());
    let requests = log.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1.as_deref(), Some("40000"));
    assert_eq!(seen.lock().unwrap().last(), Some(&(100_000, Some(100_000))));
}

// ── Node parity ─────────────────────────────────────────────────────

/// The Node reference (its `tsx`, `vitest` and sources).
fn root() -> PathBuf {
    node_reference()
}

fn zip_of(path: &Path, entries: &[(&str, &str)]) {
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, body) in entries {
        w.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut w, body.as_bytes()).unwrap();
    }
    w.finish().unwrap();
}

fn tree(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(
                    e.path()
                        .strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn node_parity() {
    if !supported() || !root().join("node_modules/.bin/tsx").exists() {
        eprintln!("skipped: needs linux-x64 and the repository's node_modules");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let body = b"the release".to_vec();
    let (base, _) = serve(HashMap::from([
        ("/ok".to_owned(), ok(body.clone())),
        ("/big".to_owned(), ok(vec![b'x'; 5000])),
    ]))
    .await;

    // Manifests: the real one (null) and broken copies.
    let real: Value =
        serde_json::from_str(include_str!("../src/local_engine/manifest.json")).unwrap();
    let mut broken = real.clone();
    broken["engine"]["tag"] = json!("main");
    broken["engine"]["assets"]["linux-x64"]["pattern"] = json!("([");
    broken["engine"]["assets"]["win32-x64"]["sha256"] = json!("XYZ");
    broken["engine"]["gpu"]["vulkan"]["linux-x64"]["sha256"] = json!("abc");
    broken["models"][1] = broken["models"][0].clone();
    broken["models"][2]["revision"] = json!("main");
    broken["models"][2]["sha256"] = json!("00");
    broken["models"][2]["file"] = json!("x.bin");
    broken["models"][2]["size"] = json!(0);
    broken["defaultModel"] = json!("gone");

    let ok_bin = t.join("probe/ok/llama-server");
    write_exe(&ok_bin, FAKE_ENGINE);
    let bad_bin = t.join("probe/bad/llama-server");
    write_exe(&bad_bin, BAD_ENGINE);
    let noversion = t.join("probe/nov/llama-server");
    write_exe(&noversion, "#!/bin/sh\necho 'llama 1'\n");
    std::fs::create_dir_all(t.join("probe/dir/llama-server")).unwrap();

    zip_of(
        &t.join("good.zip"),
        &[("bin/llama-server", "x"), ("bin/lib/a.so", "y")],
    );
    zip_of(
        &t.join("slip.zip"),
        &[("ok.txt", "x"), ("../evil.txt", "y")],
    );
    let tar_src = t.join("tarsrc/build/bin");
    std::fs::create_dir_all(&tar_src).unwrap();
    std::fs::write(tar_src.join("llama-server"), "z").unwrap();
    assert!(
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(t.join("r.tar.gz"))
            .arg("-C")
            .arg(t.join("tarsrc"))
            .arg("build")
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(t.join("broken.tar.gz"), "not gzip").unwrap();

    let envs = vec![
        json!({ "PATH": "/usr/bin", "HOME": "/h", "OCTIPUS_SECRET": "s", "ANTHROPIC_API_KEY": "k", "LC_ALL": "C", "LC_x": "no", "VK_ICD_FILENAMES": "/v", "GGML_X_Y": "1", "LD_LIBRARY_PATH": "/opt/lib" }),
        json!({ "PATH": "/bin", "LLAMA_API_KEY": "old", "TZ": "UTC", "DATABASE_URL": "postgres://x" }),
    ];
    let platforms = [
        ["linux", "x64"],
        ["linux", "arm64"],
        ["darwin", "arm64"],
        ["win32", "arm64"],
        ["freebsd", "x64"],
        ["linux", "ia32"],
    ];
    let actives: Vec<Value> = vec![
        json!("{\"tag\":\"b12\",\"variant\":\"vulkan\"}"),
        json!("{\"tag\":\"b12\",\"variant\":\"metal\"}"),
        json!("{\"tag\":\"main\"}"),
        json!("{\"tag\":\"b\"}"),
        json!("[1]"),
        json!("null"),
        Value::Null,
    ];
    let mut archives = Vec::new();
    for (i, a) in ["good.zip", "slip.zip", "r.tar.gz", "broken.tar.gz"]
        .iter()
        .enumerate()
    {
        for side in ["node", "rust"] {
            archives.push((side, t.join(a), t.join(format!("x-{side}-{i}"))));
        }
    }
    let downloads = |side: &str| {
        vec![
            json!({ "url": format!("{base}/ok"), "target": t.join(format!("dl-{side}/a")), "sha256": sha(&body) }),
            json!({ "url": format!("{base}/ok"), "target": t.join(format!("dl-{side}/b")), "sha256": sha(b"other") }),
            json!({ "url": format!("{base}/big"), "target": t.join(format!("dl-{side}/c")), "sha256": sha(b"x"), "size": 100 }),
        ]
    };
    let models_dir = t.join("models-node");
    let fixture = json!({
        "modelsDir": models_dir,
        "platforms": platforms,
        "manifests": [Value::Null, broken],
        "active": actives,
        "envs": envs,
        "bin": "/opt/engine/llama-server",
        "probes": [ok_bin, bad_bin, noversion, t.join("probe/dir/llama-server"), t.join("missing")],
        "archives": archives.iter().filter(|(s, ..)| *s == "node").map(|(_, a, i)| json!([a, i])).collect::<Vec<_>>(),
        "downloads": downloads("node"),
    });
    let fx_path = t.join("fixture.json");
    std::fs::write(&fx_path, fixture.to_string()).unwrap();
    let out = tokio::process::Command::new(root().join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/local-engine-peer.ts"),
        ))
        .arg(&fx_path)
        .env("TSX_TSCONFIG_PATH", root().join("tsconfig.json"))
        .env("LOG_LEVEL", "silent")
        .current_dir(root())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();

    // The Rust side of every case.
    let m = manifest();
    let paths = EnginePaths::new(&models_dir);
    let parsed: octipus_models::local_engine::manifest::LocalEngineManifest =
        serde_json::from_value(fixture["manifests"][1].clone()).unwrap();
    let mut rust = serde_json::Map::new();
    rust.insert(
        "platformKey".into(),
        json!(
            platforms
                .iter()
                .map(|[p, a]| octipus_models::local_engine::platform_key(p, a))
                .collect::<Vec<_>>()
        ),
    );
    rust.insert(
        "problems".into(),
        json!([
            octipus_models::local_engine::manifest::manifest_problems(m),
            octipus_models::local_engine::manifest::manifest_problems(&parsed),
        ]),
    );
    rust.insert(
        "modelUrl".into(),
        json!(
            m.models
                .iter()
                .map(|x| octipus_models::local_engine::manifest::model_url(
                    "https://huggingface.co",
                    x
                ))
                .collect::<Vec<_>>()
        ),
    );
    rust.insert(
        "rowName".into(),
        json!(
            m.models
                .iter()
                .map(octipus_models::local_engine::row_name)
                .collect::<Vec<_>>()
        ),
    );
    rust.insert(
        "engineDir".into(),
        json!([
            paths.engine_dir("linux-x64", "b1", EngineVariant::Cpu),
            paths.engine_dir("win32-x64", "b2", EngineVariant::Vulkan)
        ]),
    );
    rust.insert(
        "modelFile".into(),
        json!(
            m.models
                .iter()
                .map(|x| paths.model_file_path(x))
                .collect::<Vec<_>>()
        ),
    );
    let rust_paths = EnginePaths::new(t.join("models-rust"));
    std::fs::create_dir_all(rust_paths.engines_root()).unwrap();
    let active: Vec<Value> = actives
        .iter()
        .map(|raw| {
            std::fs::write(
                rust_paths.engines_root().join("active.json"),
                raw.as_str().unwrap_or(""),
            )
            .unwrap();
            json!(rust_paths.active_engine())
        })
        .collect();
    rust.insert("active".into(), json!(active));
    let env: Vec<Value> = envs
        .iter()
        .map(|e| {
            let pairs = e
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()));
            let mut out = engine_env(
                Path::new("/opt/engine/llama-server"),
                pairs,
                &[("LLAMA_API_KEY", "k")],
            );
            out.sort();
            json!(out)
        })
        .collect();
    rust.insert("env".into(), json!(env));
    let mut probes = Vec::new();
    for p in fixture["probes"].as_array().unwrap() {
        probes.push(probe_engine(Path::new(p.as_str().unwrap())).await);
    }
    rust.insert("probe".into(), json!(probes));
    let mut extract = Vec::new();
    for (_, archive, into) in archives.iter().filter(|(s, ..)| *s == "rust") {
        extract.push(match extract_archive(archive, into).await {
            Ok(()) => json!({ "ok": tree(into) }),
            Err(e) => json!({ "error": e.replace("x-rust-", "x-node-") }),
        });
    }
    rust.insert("extract".into(), json!(extract));
    let mut dl = Vec::new();
    for c in downloads("rust") {
        let target = PathBuf::from(c["target"].as_str().unwrap());
        let r = download_verified(
            &reqwest::Client::new(),
            c["url"].as_str().unwrap(),
            &target,
            c["sha256"].as_str().unwrap(),
            &DownloadOptions {
                size: c["size"].as_u64(),
                ..Default::default()
            },
        )
        .await;
        dl.push(match r {
            Ok(()) => json!({ "ok": std::fs::read_to_string(&target).unwrap() }),
            Err(e) => json!({ "error": e }),
        });
    }
    rust.insert("download".into(), json!(dl));
    let mut rust = Value::Object(rust);
    // The tar error names the archive and the system tar's message, alike on both sides.
    let normalise = |v: &mut Value| {
        if let Some(e) = v.pointer_mut("/extract/3/error") {
            *e = json!(e.as_str().unwrap().split(':').next().unwrap());
        }
    };
    let mut node = node;
    normalise(&mut node);
    normalise(&mut rust);
    for key in rust.as_object().unwrap().keys() {
        assert_eq!(rust[key], node[key], "{key}");
    }
}

#[test]
fn manifest_copy_matches_node() {
    let node = root().join("src/capabilities/local-engine/manifest.json");
    let Ok(raw) = std::fs::read_to_string(&node) else {
        return; // src/ is gone after phase 6: the copy is the manifest then.
    };
    let ours: Value =
        serde_json::from_str(include_str!("../src/local_engine/manifest.json")).unwrap();
    assert_eq!(ours, serde_json::from_str::<Value>(&raw).unwrap());
}

#[tokio::test]
async fn cancelled_upgrade_marks_job_failed_and_wakes_waiters() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    std::fs::create_dir_all(paths.engines_root()).unwrap();
    std::fs::write(
        paths.engines_root().join("active.json"),
        r#"{"tag":"b1","variant":"cpu"}"#,
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requested, request_seen) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        requested.send(line).unwrap();
        // Hold the response until the caller is cancelled.
        std::future::pending::<()>().await;
    });
    let engine = LocalEngine::new(paths, None);
    let installer = Installer::new(engine, Arc::new(FakeRows::default()), sources(&base));
    let updating = installer.clone();
    let upgrade = tokio::spawn(async move { updating.upgrade_if_needed().await });
    let request = tokio::time::timeout(Duration::from_secs(10), request_seen).await;
    // Always reap both tasks before asserting, including handshake failure.
    if request.is_err() {
        upgrade.abort();
        server.abort();
        let _ = upgrade.await;
        let _ = server.await;
        panic!("upgrade did not request the release");
    }
    let request = request.unwrap().unwrap();
    let job = installer.job().unwrap();
    let mut waiter = Box::pin(installer.wait());
    let pending = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(waiter.as_mut(), cx).is_pending())
    })
    .await;
    upgrade.abort();
    let cancelled = upgrade.await.unwrap_err().is_cancelled();
    server.abort();
    let _ = server.await;
    let finished = tokio::time::timeout(Duration::from_secs(5), waiter).await;
    let removed = installer.remove().await;
    assert!(request.contains("/releases/tags/"));
    assert!(pending, "wait must stay pending during the upgrade");
    assert!(cancelled);
    let failed = finished.expect("cancel must wake install waiters").unwrap();
    assert_eq!(failed.id, job.id);
    assert_eq!(failed.stage, Stage::Error);
    assert_eq!(failed.error.as_deref(), Some("The install was cancelled"));
    assert_eq!(failed.status_text, "Install failed");
    assert!(failed.finished_at.is_some());
    assert!(
        removed.is_ok(),
        "cancel must free the install lock: {removed:?}"
    );
    assert!(installer.job().is_none());
}

#[tokio::test]
async fn cancelled_stop_while_releases_start_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = LocalEngine::new(EnginePaths::new(tmp.path().join("models")), None);
    let stopping = engine.clone();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let stop = tokio::spawn(async move {
        stopping
            .stop_while(async move {
                entered.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .await;
    });
    ready.await.unwrap();
    let mut start = Box::pin(engine.ensure("embeddinggemma-2"));
    let pending = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(start.as_mut(), cx).is_pending())
    })
    .await;
    // Invalid input is refused even while a valid start waits on removal.
    let invalid = engine.ensure("missing-model").await;
    stop.abort();
    let cancelled = stop.await.unwrap_err().is_cancelled();
    let resumed = if pending {
        Some(tokio::time::timeout(Duration::from_secs(5), start).await)
    } else {
        None
    };
    engine.stop().await;
    assert!(pending, "start must wait until stop_while finishes");
    assert!(cancelled);
    assert_eq!(
        invalid.unwrap_err(),
        "Unknown local embedding model \"missing-model\""
    );
    let error = resumed
        .unwrap()
        .expect("cancel must release start lock")
        .unwrap_err();
    assert!(
        error.starts_with("The local embedding engine is not installed."),
        "{error}"
    );
    assert!(!engine.status().running);
}

/// KI #73: the engine is stopped as Node stops it, SIGTERM first (the fake
/// records it beside its model and exits cleanly), SIGKILL only after the
/// grace; the exit is not counted as a crash.
#[tokio::test]
async fn stop_sends_sigterm_before_sigkill() {
    if !supported() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = EnginePaths::new(tmp.path().join("models"));
    place_engine(&paths);
    place_model(&paths, "embeddinggemma-2", "dims=768", false);
    let engine = LocalEngine::new(paths.clone(), None);
    engine.ensure("embeddinggemma-2").await.unwrap();
    let model = local_embedding_model(Some("embeddinggemma-2")).unwrap();
    let marker = PathBuf::from(format!("{}.term", paths.model_file_path(model).display()));
    let started = std::time::Instant::now();
    engine.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(
        marker.exists(),
        "no SIGTERM reached the engine ({})",
        marker.display()
    );
    assert!(!engine.status().running);
    assert_eq!(engine.status().recent_crashes, 0);
}

/// KI #73: an extracted engine is moved into place across file systems by
/// copy (Node's `cp` fallback): `/dev/shm` against the temp dir when they
/// are distinct mounts, else a plain rename.
#[tokio::test]
async fn move_dir_crosses_file_systems_by_copy() {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let to_root = tempfile::tempdir().unwrap();
    let from_root = std::path::Path::new("/dev/shm")
        .is_dir()
        .then(|| tempfile::tempdir_in("/dev/shm").ok())
        .flatten()
        .unwrap_or_else(|| tempfile::tempdir().unwrap());
    let crosses = std::fs::metadata(from_root.path()).unwrap().dev()
        != std::fs::metadata(to_root.path()).unwrap().dev();
    let from = from_root.path().join("build");
    write_exe(&from.join("bin/llama-server"), BAD_ENGINE);
    std::fs::write(from.join("bin/libggml.so"), "lib").unwrap();
    std::os::unix::fs::symlink("libggml.so", from.join("bin/libggml.so.1")).unwrap();
    let to = to_root.path().join("engines/b1/cpu");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    octipus_models::local_engine::install::move_dir(&from, &to)
        .await
        .unwrap();
    assert!(!from.exists());
    assert_eq!(
        std::fs::read_to_string(to.join("bin/libggml.so")).unwrap(),
        "lib"
    );
    assert_eq!(
        std::fs::read_link(to.join("bin/libggml.so.1")).unwrap(),
        PathBuf::from("libggml.so")
    );
    let mode = std::fs::metadata(to.join("bin/llama-server"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
    println!("crossed file systems: {crosses}");
}

/// KI #73, accepted disposition: transport failures carry reqwest's text
/// (Node: undici's `fetch failed`), and manifest patterns compile with the
/// `regex` crate, so JavaScript-only syntax (lookaround, backreferences) is
/// reported as not a regular expression where `new RegExp` would accept it.
/// The shipped manifest uses neither (`manifest_problems` is empty).
#[tokio::test]
async fn transport_errors_and_patterns_follow_rust_semantics() {
    use octipus_models::local_engine::manifest::manifest_problems;
    let tmp = tempfile::tempdir().unwrap();
    let err = download_verified(
        &reqwest::Client::new(),
        "http://127.0.0.1:1/engine.tar.gz",
        &tmp.path().join("engine.tar.gz"),
        &"0".repeat(64),
        &DownloadOptions {
            retry_delay: Some(Duration::from_millis(1)),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.starts_with("error sending request for url (http://127.0.0.1:1/engine.tar.gz)"),
        "{err}"
    );
    assert!(!err.contains("fetch failed"), "{err}");

    assert!(manifest_problems(manifest()).is_empty());
    for (pattern, rust_ok) in [
        (r"llama-b\d+-bin-ubuntu-x64\.tar\.gz", true),
        (r"llama-(?=b)b\d+", false),
        (r"(a)\1", false),
        ("([", false),
    ] {
        let mut m = manifest().clone();
        m.engine.assets[0].1.pattern = pattern.into();
        let refused = manifest_problems(&m)
            .iter()
            .any(|p| p.ends_with("pattern is not a regular expression"));
        assert_eq!(refused, !rust_ok, "{pattern}");
    }
}
