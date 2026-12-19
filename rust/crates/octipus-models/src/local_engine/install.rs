//! `install.ts`: install the optional local embedding engine, only when
//! someone says yes.
//!
//! 1. the llama.cpp release asset for this platform: SHA-256 from the
//!    manifest, else GitHub's release API (`assets[].digest`);
//! 2. extracted (zip entries may not leave the target), `chmod +x`,
//!    quarantine cleared on macOS, and probed with `llama-server --version`;
//! 3. the GGUF model at its pinned revision, SHA-256 verified;
//! 4. started, and a probe text embedded: the dimension must match;
//! 5. the model row registered and bound to the embedding lane only when the
//!    lane is unbound ([`EngineRows`], the registry's owner implements it).
//!
//! Idempotent (verified files are kept); one job at a time, the same request
//! again joins the running one, any other gets [`LocalEngineError::Busy`].

use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use super::download::{DownloadOptions, download_verified, sha256_file};
use super::manifest::{
    EngineVariant, LocalEmbeddingModel, engine_asset, local_embedding_model, manifest, model_url,
    this_platform_key,
};
use super::process::{LocalEngine, engine_env, process_env};

/// `LOCAL_ENGINE_PROVIDER`.
pub const LOCAL_ENGINE_PROVIDER: &str = "local-engine";

/// `LocalEngineStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Engine,
    Model,
    Probe,
    Register,
    Done,
    Error,
}

/// `LocalEngineJob`, serialised as Node's.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEngineJob {
    pub id: String,
    pub owner_id: String,
    pub model_id: String,
    pub variant: EngineVariant,
    pub stage: Stage,
    /// Download progress of the current stage, 0–100.
    pub percent: u32,
    pub status_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// Bound to the embedding lane by this install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Epoch milliseconds.
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

/// Errors the API maps: `Busy` is 409.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LocalEngineError {
    /// `LocalEngineBusyError`.
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Invalid(String),
}

const BUSY: &str =
    "The local embedding engine is being installed or updated; try again when it finishes.";

/// The row the install registers (`registerRow`'s input).
#[derive(Debug, Clone, PartialEq)]
pub struct EngineRow {
    /// `local <model id>`.
    pub name: String,
    pub provider: &'static str,
    pub model_id: String,
    /// Merged over an existing row's metadata.
    pub metadata: Value,
}

/// The model registry writes of the install and the removal.
pub trait EngineRows: Send + Sync + 'static {
    /// Create or update the row; bind it to the `embedding` lane (as
    /// `primary`) only when no install row holds that lane. Returns whether
    /// the row holds the lane afterwards.
    fn register(&self, row: EngineRow) -> impl Future<Output = Result<bool, String>> + Send;
    /// Delete every install row of provider `local-engine`; their names.
    fn remove_all(&self) -> impl Future<Output = Result<Vec<String>, String>> + Send;
}

/// Where releases and models come from (tests point these at a fake).
#[derive(Debug, Clone)]
pub struct Sources {
    pub github_api: String,
    pub github: String,
    pub huggingface: String,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            github_api: "https://api.github.com".into(),
            github: "https://github.com".into(),
            huggingface: "https://huggingface.co".into(),
        }
    }
}

/// `rowName(model)`.
#[must_use]
pub fn row_name(model: &LocalEmbeddingModel) -> String {
    format!("local {}", model.id)
}

type OnUpdate = Arc<dyn Fn(&LocalEngineJob) + Send + Sync>;
/// Applies a patch to the current job and reports it.
type Update<'a> = &'a (dyn Fn(&dyn Fn(&mut LocalEngineJob)) + Send + Sync);

#[derive(Default)]
struct JobState {
    current: Option<LocalEngineJob>,
    running: bool,
}

/// The install job owner; one per backend.
pub struct Installer<R> {
    engine: Arc<LocalEngine>,
    rows: Arc<R>,
    sources: Sources,
    http: reqwest::Client,
    state: Arc<Mutex<JobState>>,
    done: Arc<tokio::sync::Notify>,
    /// Download retry delay (tests shorten it).
    pub retry_delay: Option<Duration>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Holds the install lock; dropping it, also with a cancelled caller's
/// future, frees the lock and fails a job left unfinished.
struct RunGuard {
    state: Arc<Mutex<JobState>>,
    done: Arc<tokio::sync::Notify>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.running = false;
            if let Some(j) = s.current.as_mut().filter(|j| j.finished_at.is_none()) {
                j.stage = Stage::Error;
                j.error = Some("The install was cancelled".into());
                j.status_text = "Install failed".into();
                j.finished_at = Some(now_ms());
            }
        }
        self.done.notify_waiters();
    }
}

fn exe() -> String {
    format!(
        "{}{}",
        manifest().engine.binary,
        if cfg!(windows) { ".exe" } else { "" }
    )
}

impl<R: EngineRows> Installer<R> {
    #[must_use]
    pub fn new(engine: Arc<LocalEngine>, rows: Arc<R>, sources: Sources) -> Arc<Self> {
        Arc::new(Self {
            engine,
            rows,
            sources,
            http: reqwest::Client::new(),
            state: Arc::default(),
            done: Arc::default(),
            retry_delay: None,
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, JobState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `localEngineJob()`.
    #[must_use]
    pub fn job(&self) -> Option<LocalEngineJob> {
        self.st().current.clone()
    }

    /// `waitForLocalEngineInstall()`.
    pub async fn wait(&self) -> Option<LocalEngineJob> {
        loop {
            let notified = self.done.notified();
            {
                let s = self.st();
                if !s.running {
                    return s.current.clone();
                }
            }
            notified.await;
        }
    }

    /// Call with `running` just set.
    fn guard(&self) -> RunGuard {
        RunGuard {
            state: self.state.clone(),
            done: self.done.clone(),
        }
    }

    /// `startLocalEngineInstall(ownerId, modelId, onUpdate, { gpu })`.
    ///
    /// # Errors
    /// `Invalid` for an unknown model or a variant this platform lacks,
    /// `Busy` while another install, update or removal runs.
    #[allow(clippy::too_many_lines)] // one job, Node's order
    pub fn start(
        self: &Arc<Self>,
        owner_id: &str,
        model_id: Option<&str>,
        on_update: Option<OnUpdate>,
        gpu: Option<EngineVariant>,
    ) -> Result<LocalEngineJob, LocalEngineError> {
        let model = local_embedding_model(model_id).ok_or_else(|| {
            LocalEngineError::Invalid(format!(
                "Unknown local embedding model \"{}\". Known: {}",
                model_id.unwrap_or("undefined"),
                manifest()
                    .models
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        let key = this_platform_key();
        // A GPU build is opt-in; without one asked for, the build in use stays.
        let variant = gpu
            .or_else(|| self.engine.paths().active_engine().map(|a| a.variant))
            .unwrap_or_default();
        let job = {
            let mut s = self.st();
            if s.running {
                return match &s.current {
                    Some(c) if c.model_id == model.id && c.variant == variant => Ok(c.clone()),
                    Some(c) => Err(LocalEngineError::Busy(format!(
                        "An install of {} is running; try again when it finishes.",
                        c.model_id
                    ))),
                    None => Err(LocalEngineError::Busy(BUSY.into())),
                };
            }
            if let Some(k) = &key
                && engine_asset(manifest(), k, variant).is_none()
            {
                return Err(LocalEngineError::Invalid(format!(
                    "llama.cpp has no {} build for {k}.",
                    variant.as_str()
                )));
            }
            let job = LocalEngineJob {
                id: uuid::Uuid::new_v4().to_string(),
                owner_id: owner_id.to_owned(),
                model_id: model.id.clone(),
                variant,
                stage: Stage::Engine,
                percent: 0,
                status_text: "Starting".into(),
                model_name: None,
                bound: None,
                note: None,
                error: None,
                started_at: now_ms(),
                finished_at: None,
            };
            s.current = Some(job.clone());
            s.running = true;
            job
        };
        let this = self.clone();
        let running = self.guard();
        tokio::spawn(async move {
            let _running = running;
            let update = |f: &dyn Fn(&mut LocalEngineJob)| {
                let snapshot = {
                    let mut s = this.st();
                    let Some(j) = s.current.as_mut() else { return };
                    f(j);
                    j.clone()
                };
                if let Some(cb) = &on_update {
                    cb(&snapshot);
                }
            };
            let outcome = this
                .run_install(key.as_deref(), variant, model, &update)
                .await;
            match outcome {
                Ok(bound) => {
                    let name = row_name(model);
                    update(&|j| {
                        j.stage = Stage::Done;
                        j.percent = 100;
                        j.model_name = Some(name.clone());
                        j.bound = Some(bound);
                        j.finished_at = Some(now_ms());
                        j.status_text = if bound {
                            format!("Installed; {name} is the embedding model.")
                        } else {
                            "Installed.".into()
                        };
                        if !bound {
                            j.note = Some("Your current embedding model stays in use. To switch, bind this one on the Topics page and rebuild the vectors (docs/RAG.md → Vector indexing).".into());
                        }
                    });
                    tracing::info!(model = %model.id, bound, "Local embedding engine installed");
                }
                Err(e) => {
                    tracing::error!(err = %e, model = %model.id, "Local embedding engine install failed");
                    update(&|j| {
                        j.stage = Stage::Error;
                        j.error = Some(e.clone());
                        j.status_text = "Install failed".into();
                        j.finished_at = Some(now_ms());
                    });
                }
            }
        });
        Ok(job)
    }

    async fn run_install(
        &self,
        key: Option<&str>,
        variant: EngineVariant,
        model: &LocalEmbeddingModel,
        update: Update<'_>,
    ) -> Result<bool, String> {
        let (os, arch) = super::manifest::current_platform();
        let key = key.ok_or_else(|| format!("No llama.cpp build exists for {os}-{arch}."))?;
        let progress = |stage: Stage| {
            move |percent: u32, text: String| {
                update(&|j| {
                    j.stage = stage;
                    j.percent = percent;
                    j.status_text.clone_from(&text);
                });
            }
        };
        self.install_engine(key, variant, &progress(Stage::Engine))
            .await?;
        self.install_model(model, &progress(Stage::Model)).await?;
        update(&|j| {
            j.stage = Stage::Probe;
            j.percent = 100;
            j.status_text = "Starting the engine and embedding a probe".into();
        });
        self.probe_embedding(model).await?;
        update(&|j| {
            j.stage = Stage::Register;
            j.status_text = "Registering the model".into();
        });
        let m = &manifest().engine;
        self.rows
            .register(EngineRow {
                name: row_name(model),
                provider: LOCAL_ENGINE_PROVIDER,
                model_id: model.id.clone(),
                metadata: json!({
                    "embedPrefixes": { "query": model.prefixes.query, "document": model.prefixes.document },
                    "dims": model.dims,
                    "engine": { "name": m.name, "tag": m.tag, "modelSha256": model.sha256 },
                    "capabilitiesDetectedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }),
            })
            .await
    }

    /// `releaseAsset(key, variant)`: the download URL is built here, never
    /// taken from the API answer.
    async fn release_asset(
        &self,
        key: &str,
        variant: EngineVariant,
    ) -> Result<(String, String, String, Option<u64>), String> {
        let m = &manifest().engine;
        let pinned = engine_asset(manifest(), key, variant)
            .ok_or_else(|| format!("llama.cpp has no {} build for {key}.", variant.as_str()))?;
        let want = regex::Regex::new(&pinned.pattern).map_err(|e| e.to_string())?;
        let tag = &m.tag;
        let res = self
            .http
            .get(format!(
                "{}/repos/{}/releases/tags/{tag}",
                self.sources.github_api, m.repo
            ))
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "octipus-local-engine")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!(
                "Could not read the llama.cpp {tag} release (HTTP {}). Check the network, or copy models/engines from another install.",
                res.status().as_u16()
            ));
        }
        let release: Value = res.json().await.map_err(|e| e.to_string())?;
        let asset = release
            .get("assets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|a| {
                a.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| want.is_match(n))
            })
            .ok_or_else(|| format!("The llama.cpp {tag} release has no build for {key}."))?;
        let name = asset
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let from_api = asset
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|d| d.strip_prefix("sha256:"));
        let sha = pinned.sha256.as_deref().or(from_api).ok_or_else(|| {
            format!("No checksum is known for {name}; refusing to install an unverified binary.")
        })?;
        if pinned.sha256.is_some() && from_api.is_some_and(|a| Some(a) != pinned.sha256.as_deref())
        {
            return Err(format!(
                "The pinned checksum of {name} does not match the release's."
            ));
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!(
                "Unexpected asset name in the llama.cpp {tag} release: {name}"
            ));
        }
        let url = format!(
            "{}/{}/releases/download/{}/{}",
            self.sources.github,
            m.repo,
            crate::js::encode_uri_component(tag),
            crate::js::encode_uri_component(name)
        );
        Ok((
            url,
            name.to_owned(),
            sha.to_owned(),
            asset.get("size").and_then(Value::as_u64),
        ))
    }

    /// Record the build in use after its probe passed: a changed build
    /// stops the running engine first, then older tags and staging folders
    /// are removed (best effort).
    async fn activate(&self, variant: EngineVariant) -> Result<bool, String> {
        let tag = &manifest().engine.tag;
        let paths = self.engine.paths();
        let before = paths.active_engine();
        let changed = before
            .as_ref()
            .is_none_or(|b| &b.tag != tag || b.variant != variant);
        if changed {
            self.engine.stop().await;
        }
        let root = paths.engines_root();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| e.to_string())?;
        let body = json!({ "tag": tag, "variant": variant.as_str() }).to_string();
        tokio::fs::write(root.join("active.json"), format!("{body}\n"))
            .await
            .map_err(|e| e.to_string())?;
        if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
            while let Ok(Some(e)) = dir.next_entry().await {
                let name = e.file_name().to_string_lossy().into_owned();
                let old_tag = name.len() > 1
                    && name.starts_with('b')
                    && name[1..].bytes().all(|b| b.is_ascii_digit());
                let is_dir = e.file_type().await.is_ok_and(|t| t.is_dir());
                if is_dir
                    && (old_tag || name.starts_with(".staging-"))
                    && &name != tag
                    && let Err(err) = tokio::fs::remove_dir_all(e.path()).await
                {
                    tracing::warn!(%err, dir = %name, "Could not remove an older engine build yet");
                }
            }
        }
        Ok(changed)
    }

    /// The engine at the manifest's tag, beside any older build, verified,
    /// probed, then made active.
    async fn install_engine(
        &self,
        key: &str,
        variant: EngineVariant,
        progress: &(dyn Fn(u32, String) + Send + Sync),
    ) -> Result<bool, String> {
        let exe = exe();
        let paths = self.engine.paths();
        let dir = paths.engine_dir(key, &manifest().engine.tag, variant);
        let bin = dir.join(&exe);
        if probe_engine(&bin).await {
            return self.activate(variant).await;
        }
        let (url, name, sha, size) = self.release_asset(key, variant).await?;
        // Staged beside its destination (same file system), renamed into place.
        let root = paths.engines_root();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| e.to_string())?;
        let work = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&work)
            .await
            .map_err(|e| e.to_string())?;
        let staged = async {
            // A fixed local name: nothing from the API answer becomes a path.
            #[allow(clippy::case_sensitive_file_extension_comparisons)] // as Node
            let archive = work.join(if name.ends_with(".zip") {
                "engine.zip"
            } else {
                "engine.tar.gz"
            });
            let on_progress = |done: u64, total: Option<u64>| {
                let pct = total.filter(|&t| t > 0).map_or(0, |t| percent(done, t));
                progress(
                    pct,
                    format!("Downloading the engine ({} MB)", round_mb(done)),
                );
            };
            download_verified(
                &self.http,
                &url,
                &archive,
                &sha,
                &DownloadOptions {
                    size,
                    on_progress: Some(&on_progress),
                    retry_delay: self.retry_delay,
                    ..Default::default()
                },
            )
            .await?;
            progress(100, "Extracting the engine".into());
            let unpacked = work.join("x");
            extract_archive(&archive, &unpacked).await?;
            let from = find_binary_dir(&unpacked, &exe, 4)
                .ok_or_else(|| format!("{name} has no {exe}"))?;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            if let Some(parent) = dir.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            move_dir(&from, &dir).await?;
            make_executable(&dir, &exe);
            #[cfg(target_os = "macos")]
            let _ = tokio::process::Command::new("xattr")
                .args(["-dr", "com.apple.quarantine"])
                .arg(&dir)
                .status()
                .await;
            Ok::<(), String>(())
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&work).await;
        staged?;
        if !probe_engine(&bin).await {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let v = if variant == EngineVariant::Cpu {
                String::new()
            } else {
                format!(" ({})", variant.as_str())
            };
            return Err(format!(
                "The downloaded llama-server{v} does not run on this machine (`--version` failed)."
            ));
        }
        self.activate(variant).await
    }

    /// The GGUF at its pinned revision; a `.verified` marker spares hashing it again.
    async fn install_model(
        &self,
        model: &LocalEmbeddingModel,
        progress: &(dyn Fn(u32, String) + Send + Sync),
    ) -> Result<(), String> {
        let paths = self.engine.paths();
        let file = paths.model_file_path(model);
        let marker = paths.model_dir(model).join(".verified");
        let size = tokio::fs::metadata(&file).await.ok().map(|m| m.len());
        if size == Some(model.size) {
            let mark = tokio::fs::read_to_string(&marker).await.unwrap_or_default();
            if mark.trim() == model.sha256 {
                return Ok(());
            }
            if sha256_file(&file).await.is_ok_and(|s| s == model.sha256) {
                return tokio::fs::write(&marker, &model.sha256)
                    .await
                    .map_err(|e| e.to_string());
            }
        }
        let on_progress = |done: u64, _: Option<u64>| {
            progress(
                percent(done, model.size),
                format!(
                    "Downloading {} ({} of {} MB)",
                    model.label,
                    round_mb(done),
                    round_mb(model.size)
                ),
            );
        };
        download_verified(
            &self.http,
            &model_url(&self.sources.huggingface, model),
            &file,
            &model.sha256,
            &DownloadOptions {
                size: Some(model.size),
                on_progress: Some(&on_progress),
                retry_delay: self.retry_delay,
                ..Default::default()
            },
        )
        .await?;
        tokio::fs::write(&marker, &model.sha256)
            .await
            .map_err(|e| e.to_string())
    }

    /// Embed a probe text; the dimension must match the manifest.
    async fn probe_embedding(&self, model: &LocalEmbeddingModel) -> Result<(), String> {
        let http = self.http.clone();
        let input = format!("{}hello world", model.prefixes.document);
        let id = model.id.clone();
        let json: Value = self
            .engine
            .use_engine(&model.id, |e| async move {
                let res = http
                    .post(format!("http://127.0.0.1:{}/v1/embeddings", e.port))
                    .bearer_auth(&e.api_key)
                    .json(&json!({ "input": [input], "model": id }))
                    .timeout(Duration::from_mins(1))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !res.status().is_success() {
                    return Err(format!(
                        "The engine did not embed the probe text (HTTP {}).",
                        res.status().as_u16()
                    ));
                }
                res.json().await.map_err(|e| e.to_string())
            })
            .await?;
        let dims = json
            .pointer("/data/0/embedding")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if dims != model.dims {
            return Err(format!(
                "The engine returned {dims}-dimensional vectors; {} should give {}.",
                model.id, model.dims
            ));
        }
        Ok(())
    }

    /// `fetchLocalEngineFiles(modelId, progress)`: download and verify the
    /// engine and the model only (no database, no engine start).
    ///
    /// # Errors
    /// Unknown model, no build for this platform, a failed download.
    pub async fn fetch_files(
        &self,
        model_id: Option<&str>,
        progress: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<&'static LocalEmbeddingModel, String> {
        let model = local_embedding_model(model_id).ok_or_else(|| {
            format!(
                "Unknown local embedding model \"{}\". Known: {}",
                model_id.unwrap_or("undefined"),
                manifest()
                    .models
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let (os, arch) = super::manifest::current_platform();
        let key = this_platform_key()
            .ok_or_else(|| format!("No llama.cpp build exists for {os}-{arch}."))?;
        let last = Mutex::new(String::new());
        let report = |_: u32, text: String| {
            let mut l = last.lock().unwrap_or_else(PoisonError::into_inner);
            if *l != text {
                progress(&text);
                *l = text;
            }
        };
        let variant = self
            .engine
            .paths()
            .active_engine()
            .map(|a| a.variant)
            .unwrap_or_default();
        self.install_engine(&key, variant, &report).await?;
        self.install_model(model, &report).await?;
        Ok(model)
    }

    /// `upgradeLocalEngineIfNeeded()`: after an update brought a new engine
    /// tag, install it beside the build in use and switch once it probes.
    /// Holds the install lock and shows as a job.
    ///
    /// # Errors
    /// The engine install's error (the old build stays in use).
    pub async fn upgrade_if_needed(&self) -> Result<bool, String> {
        let paths = self.engine.paths();
        let (Some(active), Some(key)) = (paths.active_engine(), this_platform_key()) else {
            return Ok(false);
        };
        let tag = &manifest().engine.tag;
        let Some(model) = local_embedding_model(None) else {
            return Ok(false);
        };
        {
            let mut s = self.st();
            if &active.tag == tag || s.running {
                return Ok(false);
            }
            s.running = true;
            s.current = Some(LocalEngineJob {
                id: uuid::Uuid::new_v4().to_string(),
                owner_id: "system".into(),
                model_id: model.id.clone(),
                variant: active.variant,
                stage: Stage::Engine,
                percent: 0,
                status_text: format!("Updating the engine to llama.cpp {tag}"),
                model_name: None,
                bound: None,
                note: None,
                error: None,
                started_at: now_ms(),
                finished_at: None,
            });
        }
        let _running = self.guard();
        let set = |f: &dyn Fn(&mut LocalEngineJob)| {
            if let Some(j) = self.st().current.as_mut() {
                f(j);
            }
        };
        let outcome = self
            .install_engine(&key, active.variant, &|percent, text| {
                set(&|j| {
                    j.percent = percent;
                    j.status_text.clone_from(&text);
                });
            })
            .await;
        match &outcome {
            Ok(_) => {
                set(&|j| {
                    j.stage = Stage::Done;
                    j.percent = 100;
                    j.status_text = format!("Engine updated to llama.cpp {tag}.");
                    j.finished_at = Some(now_ms());
                });
                tracing::info!(from = %active.tag, to = %tag, "Local embedding engine updated");
            }
            Err(e) => set(&|j| {
                j.stage = Stage::Error;
                j.error = Some(e.clone());
                j.status_text = "Engine update failed; the installed build stays in use".into();
                j.finished_at = Some(now_ms());
            }),
        }
        outcome.map(|_| true)
    }

    /// `removeLocalEngine()`: stop the engine, delete the `local-engine`
    /// rows (RAG then reports no embedding model: fail loud) and the files.
    ///
    /// # Errors
    /// `Busy` while an install or update runs; `Invalid` for a failed
    /// registry write.
    pub async fn remove(&self) -> Result<Vec<String>, LocalEngineError> {
        {
            let mut s = self.st();
            if s.running {
                return Err(LocalEngineError::Busy("The local embedding engine is being installed or updated; remove it when that finishes.".into()));
            }
            s.running = true;
        }
        let _running = self.guard();
        // No engine start can begin until the rows and files are gone.
        let work = self
            .engine
            .stop_while(async {
                let removed = self.rows.remove_all().await?;
                let paths = self.engine.paths();
                let _ = tokio::fs::remove_dir_all(paths.engines_root()).await;
                for m in &manifest().models {
                    let _ = tokio::fs::remove_dir_all(paths.model_dir(m)).await;
                }
                Ok::<_, String>(removed)
            })
            .await;
        if work.is_ok() {
            self.st().current = None;
        }
        work.map_err(LocalEngineError::Invalid)
    }
}

/// `Math.round(done / total * 100)`.
fn percent(done: u64, total: u64) -> u32 {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let p = ((done as f64 / total as f64) * 100.0).round() as u32;
    p
}

/// `Math.round(bytes / 1e6)`.
fn round_mb(bytes: u64) -> u64 {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let mb = (bytes as f64 / 1e6).round() as u64;
    mb
}

#[cfg(unix)]
#[allow(clippy::case_sensitive_file_extension_comparisons)] // Node compares case-sensitively
fn make_executable(dir: &Path, exe: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == exe
            || name.starts_with("llama-")
            || name.ends_with(".so")
            || name.ends_with(".dylib")
        {
            let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(0o755));
        }
    }
}

#[cfg(not(unix))]
fn make_executable(_: &Path, _: &str) {}

/// `findBinaryDir`: the directory holding `name` inside an extracted release.
fn find_binary_dir(root: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(root).ok()?.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    if entries
        .iter()
        .any(|e| e.file_name() == name && e.file_type().is_ok_and(|t| t.is_file()))
    {
        return Some(root.to_path_buf());
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .find_map(|e| find_binary_dir(&e.path(), name, depth - 1))
}

/// `probeEngine(bin)`: `--version` must exit 0 and print llama.cpp's
/// `version: <build>` line, with the library path the engine starts with.
pub async fn probe_engine(bin: &Path) -> bool {
    if !tokio::fs::metadata(bin).await.is_ok_and(|m| m.is_file()) {
        return false;
    }
    let child = tokio::process::Command::new(bin)
        .arg("--version")
        .env_clear()
        .envs(engine_env(bin, process_env(), &[]))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(30), child).await else {
        return false;
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out.status.success()
        && text.lines().any(|l| {
            l.strip_prefix("version: ")
                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        })
}

/// `extractArchive`: a zip whose entries may not leave `into`, or a
/// `.tar.gz` through the system `tar` (as Node).
///
/// # Errors
/// `Unsafe path in the release archive: <name>`, or an extraction failure.
pub async fn extract_archive(archive: &Path, into: &Path) -> Result<(), String> {
    tokio::fs::create_dir_all(into)
        .await
        .map_err(|e| e.to_string())?;
    if archive.extension().is_some_and(|e| e == "zip") {
        let (archive, into) = (archive.to_path_buf(), into.to_path_buf());
        return tokio::task::spawn_blocking(move || extract_zip(&archive, &into))
            .await
            .map_err(|e| e.to_string())?;
    }
    let out = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .arg("--no-same-owner")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_mins(5), out)
        .await
        .map_err(|_| format!("Could not extract {}: timed out", archive.display()))?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = text.trim();
    let cut = text.char_indices().rev().nth(299).map_or(0, |(i, _)| i);
    Err(format!(
        "Could not extract {}: {}",
        archive.display(),
        &text[cut..]
    ))
}

fn extract_zip(archive: &Path, into: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let stored = entry.name().map_err(|e| e.to_string())?.into_owned();
        // Zip-slip: every entry stays inside the target directory.
        let rel = Path::new(&stored);
        let unsafe_path = stored.split(['/', '\\']).any(|p| p == "..")
            || rel.is_absolute()
            || stored.starts_with(['/', '\\'])
            || rel
                .components()
                .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir));
        if unsafe_path {
            return Err(format!("Unsafe path in the release archive: {stored}"));
        }
        let target = into.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Moves `from` to `to`: a rename, or, across file systems (`EXDEV`), a
/// recursive copy and the source removed, as Node falls back to `cp`.
///
/// # Errors
/// The rename's or the copy's io error text.
pub async fn move_dir(from: &Path, to: &Path) -> Result<(), String> {
    match tokio::fs::rename(from, to).await {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            let (f, t) = (from.to_owned(), to.to_owned());
            tokio::task::spawn_blocking(move || copy_tree(&f, &t))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            tokio::fs::remove_dir_all(from)
                .await
                .map_err(|e| e.to_string())
        }
        other => other.map_err(|e| e.to_string()),
    }
}

/// A directory tree copied with its permissions; symlinks are recreated.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}
