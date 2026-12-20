//! `engine-process.ts`: the supervisor of `llama-server`.
//!
//! Started lazily on the first embedding, bound to 127.0.0.1 on a free port
//! with a fresh API key per start (in the environment, never on the command
//! line), restarted on demand after a crash (not after three in five
//! minutes), stopped when idle (default 30 minutes; `None` = never) and on
//! [`LocalEngine::stop`]. The child is spawned `kill_on_drop`, so it never
//! outlives the runtime that owns it. Never started for a model or a build
//! that is not installed.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::{Notify, oneshot, watch};

use super::manifest::{LocalEmbeddingModel, local_embedding_model, manifest, this_platform_key};
use super::paths::EnginePaths;

const START_TIMEOUT: Duration = Duration::from_secs(90);
const CRASH_WINDOW: Duration = Duration::from_mins(5);
const MAX_CRASHES: usize = 3;
const EXE: &str = if cfg!(windows) { ".exe" } else { "" };

/// What the engine may see of the backend's environment: never its secrets.
fn env_allowed(k: &str) -> bool {
    const EXACT: [&str; 15] = [
        "PATH",
        "Path",
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "TMP",
        "TEMP",
        "TMPDIR",
        "LANG",
        "TZ",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "CUDA_VISIBLE_DEVICES",
    ];
    let upper_tail = |p: &str, underscore: bool| {
        k.strip_prefix(p).is_some_and(|t| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_uppercase() || (underscore && b == b'_'))
        })
    };
    EXACT.contains(&k)
        || upper_tail("LC_", false)
        || upper_tail("VK_", true)
        || upper_tail("GGML_", true)
}

/// `engineEnv(bin, extra)`: the allowed variables of `env`, the binary's
/// folder first on the library path, then `extra`.
#[must_use]
pub fn engine_env(
    bin: &Path,
    env: impl IntoIterator<Item = (String, String)>,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut base: Vec<(String, String)> = env.into_iter().filter(|(k, _)| env_allowed(k)).collect();
    let get = |base: &[(String, String)], k: &str| {
        base.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone())
    };
    let lib_var = if cfg!(target_os = "macos") {
        "DYLD_LIBRARY_PATH"
    } else if cfg!(windows) {
        if get(&base, "Path").is_some() {
            "Path"
        } else {
            "PATH"
        }
    } else {
        "LD_LIBRARY_PATH"
    };
    let dir = bin
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let joined = [Some(dir), get(&base, lib_var)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(sep);
    base.retain(|(k, _)| k != lib_var);
    base.push((lib_var.to_owned(), joined));
    for (k, v) in extra {
        base.retain(|(x, _)| x != k);
        base.push(((*k).to_owned(), (*v).to_owned()));
    }
    base
}

/// The process environment as strings (non-UTF-8 entries dropped).
pub(crate) fn process_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v): (OsString, OsString)| {
            Some((k.into_string().ok()?, v.into_string().ok()?))
        })
        .collect()
}

/// What a caller gets: where to reach the engine serving its model.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    pub port: u16,
    pub api_key: String,
    pub model: LocalEmbeddingModel,
}

/// `localEngineStatus()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEngineStatus {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Epoch milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub recent_crashes: usize,
}

struct Running {
    id: u64,
    handle: EngineHandle,
    started_at: i64,
    stopping: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
    kill: Option<oneshot::Sender<()>>,
    /// `Some(exit code text)` once the process is gone.
    exited: watch::Receiver<Option<String>>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    crashes: Vec<Instant>,
}

/// The engine supervisor; one per backend.
pub struct LocalEngine {
    paths: EnginePaths,
    idle_stop: Option<Duration>,
    state: Mutex<State>,
    /// Serialises starts (Node's shared `starting` promise).
    start_lock: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
    idle_gen: AtomicU64,
    http: reqwest::Client,
}

/// Release a request even when its future is cancelled or unwinds.
struct EngineUse {
    engine: Arc<LocalEngine>,
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl Drop for EngineUse {
    fn drop(&mut self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.drained.notify_waiters();
        }
        self.engine.arm_idle_stop();
    }
}

fn lock(m: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl LocalEngine {
    /// `idle_stop`: `localEngine.idleStopMinutes` (default 30; `None` = never).
    #[must_use]
    pub fn new(paths: EnginePaths, idle_stop: Option<Duration>) -> Arc<Self> {
        Arc::new(Self {
            paths,
            idle_stop,
            state: Mutex::default(),
            start_lock: tokio::sync::Mutex::new(()),
            next_id: AtomicU64::new(1),
            idle_gen: AtomicU64::new(0),
            http: reqwest::Client::new(),
        })
    }

    #[must_use]
    pub fn paths(&self) -> &EnginePaths {
        &self.paths
    }

    /// `engineBinaryPath()`: the binary of the build recorded as active.
    #[must_use]
    pub fn engine_binary_path(&self) -> Option<PathBuf> {
        let key = this_platform_key()?;
        let active = self.paths.active_engine()?;
        Some(
            self.paths
                .engine_dir(&key, &active.tag, active.variant)
                .join(format!("{}{EXE}", manifest().engine.binary)),
        )
    }

    /// `isModelInstalled(model)`.
    #[must_use]
    pub fn is_model_installed(&self, model: &LocalEmbeddingModel) -> bool {
        self.engine_binary_path().is_some_and(|b| b.exists())
            && self.paths.model_file_path(model).exists()
    }

    /// `localEngineStatus()`.
    #[must_use]
    pub fn status(&self) -> LocalEngineStatus {
        let mut s = lock(&self.state);
        s.crashes.retain(|t| t.elapsed() < CRASH_WINDOW);
        let r = s.running.as_ref();
        LocalEngineStatus {
            running: r.is_some(),
            model: r.map(|r| r.handle.model.id.clone()),
            port: r.map(|r| r.handle.port),
            started_at: r.map(|r| r.started_at),
            recent_crashes: s.crashes.len(),
        }
    }

    fn arm_idle_stop(self: &Arc<Self>) {
        let Some(ms) = self.idle_stop else { return };
        let generation = self.idle_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(ms).await;
            let Some(this) = weak.upgrade() else { return };
            if this.idle_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            let busy = lock(&this.state)
                .running
                .as_ref()
                .is_some_and(|r| r.in_flight.load(Ordering::SeqCst) > 0);
            if busy {
                this.arm_idle_stop(); // still serving
            } else {
                tracing::info!("Local embedding engine idle: stopping");
                this.stop().await;
            }
        });
    }

    /// `ensureLocalEngine(modelId)`: the running engine for the model,
    /// started if needed. A caller for another model waits for the running
    /// one's requests (at most two minutes), then switches.
    ///
    /// # Errors
    /// Node's messages: unknown model, not installed, crash limit, start failure.
    pub async fn ensure(self: &Arc<Self>, model_id: &str) -> Result<EngineHandle, String> {
        let model = local_embedding_model(Some(model_id))
            .ok_or_else(|| format!("Unknown local embedding model \"{model_id}\""))?;
        for _ in 0..4 {
            let guard = self.start_lock.lock().await;
            let other = {
                let s = lock(&self.state);
                match &s.running {
                    Some(r) if r.handle.model.id == model.id => {
                        let h = r.handle.clone();
                        drop(s);
                        self.arm_idle_stop();
                        return Ok(h);
                    }
                    Some(r) => Some((r.id, r.in_flight.clone(), r.drained.clone())),
                    None => None,
                }
            };
            if let Some((id, in_flight, drained)) = other {
                drop(guard);
                // Another model's requests finish first, then it is switched.
                let wait = drained.notified();
                if in_flight.load(Ordering::SeqCst) > 0 {
                    let _ = tokio::time::timeout(Duration::from_mins(2), wait).await;
                }
                let still = lock(&self.state).running.as_ref().map(|r| r.id) == Some(id);
                if still {
                    self.stop().await;
                }
                continue; // someone may have started meanwhile: look again
            }
            let started = self.start(model).await?;
            let handle = started.handle.clone();
            lock(&self.state).running = Some(started);
            self.arm_idle_stop();
            return Ok(handle);
        }
        Err(format!(
            "The local embedding engine is busy switching models; try {} again.",
            model.id
        ))
    }

    /// `useLocalEngine(modelId, fn)`: while `f` runs, a switch to another
    /// model waits instead of stopping the engine under it.
    ///
    /// # Errors
    /// [`Self::ensure`]'s, or `f`'s.
    pub async fn use_engine<T, F, Fut>(self: &Arc<Self>, model_id: &str, f: F) -> Result<T, String>
    where
        F: FnOnce(EngineHandle) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let (handle, in_flight, drained) = loop {
            let handle = self.ensure(model_id).await?;
            let s = lock(&self.state);
            match &s.running {
                Some(r) if r.handle.port == handle.port => {
                    r.in_flight.fetch_add(1, Ordering::SeqCst);
                    break (handle, r.in_flight.clone(), r.drained.clone());
                }
                _ => {} // switched before we got in
            }
        };
        let _request = EngineUse {
            engine: self.clone(),
            in_flight,
            drained,
        };
        f(handle).await
    }

    /// `stopLocalEngine()`: kill the running engine and wait for its exit.
    /// A start in progress finishes first and is then stopped.
    pub async fn stop(&self) {
        self.stop_while(async {}).await;
    }

    /// Stop the engine, then run `f` before any new start can begin.
    pub async fn stop_while<T>(&self, f: impl Future<Output = T>) -> T {
        let _starts = self.start_lock.lock().await;
        self.idle_gen.fetch_add(1, Ordering::SeqCst);
        let current = lock(&self.state).running.take();
        if let Some(mut current) = current {
            current.stopping.store(true, Ordering::SeqCst);
            if let Some(kill) = current.kill.take() {
                let _ = kill.send(());
            }
            let _ = current.exited.wait_for(Option::is_some).await;
        }
        f.await
    }

    #[allow(clippy::too_many_lines)]
    async fn start(self: &Arc<Self>, model: &LocalEmbeddingModel) -> Result<Running, String> {
        let bin = self
            .engine_binary_path()
            .filter(|b| b.exists())
            .ok_or("The local embedding engine is not installed. Run `octi capabilities install local-embedding` or use the Topics page.")?;
        let gguf = self.paths.model_file_path(model);
        if !gguf.exists() {
            return Err(format!(
                "The local embedding model {} is not installed.",
                model.id
            ));
        }
        {
            let mut s = lock(&self.state);
            s.crashes.retain(|t| t.elapsed() < CRASH_WINDOW);
            if s.crashes.len() >= MAX_CRASHES {
                return Err(format!(
                    "The local embedding engine crashed {} times in 5 minutes; not restarting. See the logs.",
                    s.crashes.len()
                ));
            }
        }
        let port = free_port()?;
        let api_key = random_key();
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .div_euclid(2)
            .max(1);
        let args: Vec<String> = [
            "-m",
            &gguf.to_string_lossy(),
            "--embedding",
            "--pooling",
            &model.pooling,
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "-c",
            &model.context_length.to_string(),
            "-b",
            "2048",
            "-ub",
            "2048",
            "--parallel",
            "2",
            "-t",
            &threads.to_string(),
            "--no-slots",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let mut child = Command::new(&bin)
            .args(&args)
            .env_clear()
            // The key goes in the environment: a command line is readable by every local user.
            .envs(engine_env(
                &bin,
                process_env(),
                &[("LLAMA_API_KEY", &api_key)],
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("llama-server could not start: {e}"))?;
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(out) = child.stdout.take() {
            tokio::spawn(drain_lines(out, tail.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(drain_lines(err, tail.clone()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let stopping = Arc::new(AtomicBool::new(false));
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exited) = watch::channel::<Option<String>>(None);
        let weak = Arc::downgrade(self);
        let (stop_flag, crash_tail, model_id) = (stopping.clone(), tail.clone(), model.id.clone());
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s.ok(),
                _ = &mut kill_rx => {
                    terminate(&mut child, STOP_GRACE).await;
                    None
                }
            };
            if let Some(this) = weak.upgrade() {
                let mut s = lock(&this.state);
                if s.running.as_ref().is_some_and(|r| r.id == id) {
                    s.running = None;
                }
                let failed = status.is_some_and(|st| !st.success());
                if !stop_flag.load(Ordering::SeqCst) && failed {
                    s.crashes.push(Instant::now());
                    let output: Vec<String> = tail_last(&crash_tail, 3);
                    tracing::warn!(model = %model_id, ?status, ?output, "Local embedding engine exited; it restarts on the next embedding");
                }
            }
            let code = status
                .and_then(|s| s.code())
                .map_or_else(|| "null".to_owned(), |c| c.to_string());
            let _ = exit_tx.send(Some(code));
        });
        let mut running = Running {
            id,
            handle: EngineHandle {
                port,
                api_key: api_key.clone(),
                model: model.clone(),
            },
            started_at: now_ms(),
            stopping,
            in_flight: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            kill: Some(kill_tx),
            exited,
        };
        if let Err(e) = self
            .wait_healthy(port, &api_key, &running.exited, &tail)
            .await
        {
            running.stopping.store(true, Ordering::SeqCst);
            if let Some(kill) = running.kill.take() {
                let _ = kill.send(());
            }
            let _ = running.exited.wait_for(Option::is_some).await;
            return Err(e);
        }
        tracing::info!(model = %model.id, port, "Local embedding engine started");
        Ok(running)
    }

    async fn wait_healthy(
        &self,
        port: u16,
        api_key: &str,
        exited: &watch::Receiver<Option<String>>,
        tail: &Arc<Mutex<VecDeque<String>>>,
    ) -> Result<(), String> {
        let why = || {
            let t = tail_last(tail, 3);
            if t.is_empty() {
                String::new()
            } else {
                format!(": {}", t.join(" | "))
            }
        };
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(code) = exited.borrow().clone() {
                return Err(format!(
                    "llama-server exited (code {code}) while starting{}",
                    why()
                ));
            }
            let ok = self
                .http
                .get(format!("http://127.0.0.1:{port}/health"))
                .bearer_auth(api_key)
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if ok {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(format!(
            "llama-server did not become healthy in time{}",
            why()
        ))
    }
}

fn tail_last(tail: &Mutex<VecDeque<String>>, n: usize) -> Vec<String> {
    let t = tail.lock().unwrap_or_else(PoisonError::into_inner);
    t.iter().skip(t.len().saturating_sub(n)).cloned().collect()
}

/// Log the engine's output at debug; keep the last eight lines.
async fn drain_lines(stream: impl AsyncRead + Unpin, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        tracing::debug!(
            engine = "llama-server",
            "{}",
            &line[..crate::js::utf16_to_byte(line, 500)]
        );
        let mut t = tail.lock().unwrap_or_else(PoisonError::into_inner);
        t.push_back(line[..crate::js::utf16_to_byte(line, 300)].to_owned());
        if t.len() > 8 {
            t.pop_front();
        }
    }
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

/// `randomBytes(24).toString('hex')`.
fn random_key() -> String {
    let a = uuid::Uuid::new_v4().simple().to_string();
    let b = uuid::Uuid::new_v4().simple().to_string();
    format!("{a}{}", &b[..16])
}

/// `stopLocalEngine`'s grace: SIGTERM, then SIGKILL after 5 s.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Node's stop: SIGTERM, wait up to `grace` for the exit, then SIGKILL.
/// The signal goes through `kill(1)` (no unsafe code in this crate); where
/// it cannot be sent the engine is killed at once.
pub(crate) async fn terminate(child: &mut tokio::process::Child, grace: Duration) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let sent = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success());
        if sent && tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
    }
    let _ = child.kill().await;
}
