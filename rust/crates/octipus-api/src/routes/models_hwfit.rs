//! Hardware-fit recommendations and the tracked Ollama install workflow.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use octipus_agent::hub::NewEvent;
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::canonical_topic;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use super::{admin::INSTALL_JOBS, providers::fetch_error};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::{notes::body_object, settings};

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Value>,
}

static CATALOG: LazyLock<Result<Catalog, serde_json::Error>> =
    LazyLock::new(|| serde_json::from_str(include_str!("hwfit/catalog.json")));

fn catalog() -> Result<&'static [Value], Failure> {
    CATALOG
        .as_ref()
        .map(|cat| cat.models.as_slice())
        .map_err(|e| Failure::internal(e.to_string()))
}

fn error(status: StatusCode, error: impl Into<String>) -> Reply {
    Reply::status(status, json!({"error": error.into()}))
}

fn topics(model: &Value) -> impl Iterator<Item = &str> {
    model["topics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

#[derive(Default)]
struct Hardware {
    gpus: Vec<Value>,
    vram: u64,
    ram: u64,
    available: Option<u64>,
    free_vram: Option<u64>,
    unified: bool,
    sources: Vec<&'static str>,
}

async fn capture(program: &str, args: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(4),
        Command::new(program)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin:/opt/rocm/bin")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn sysfs() -> Vec<Value> {
    let Ok(mut cards) = tokio::fs::read_dir("/sys/class/drm").await else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut gpus = Vec::new();
    while let Ok(Some(card)) = cards.next_entry().await {
        let name = card.file_name().to_string_lossy().into_owned();
        if !name
            .strip_prefix("card")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let device = card.path().join("device");
        let device = tokio::fs::canonicalize(&device).await.unwrap_or(device);
        if !seen.insert(device.clone()) {
            continue;
        }
        let read = |file: &str| tokio::fs::read_to_string(device.join(file));
        let Some(total) = read("mem_info_vram_total")
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|n| *n >= 1_048_576)
        else {
            continue;
        };
        let free = read("mem_info_vram_used")
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|used| total.saturating_sub(used) / 1_048_576);
        let shared = read("mem_info_gtt_total")
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_default()
            / 1_048_576;
        let vendor = if read("vendor").await.is_ok_and(|s| s.trim() == "0x1002") {
            "amd"
        } else {
            "unknown"
        };
        let label = read("product_name")
            .await
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{} GPU ({name})", vendor.to_uppercase()));
        let chip = read("device")
            .await
            .ok()
            .and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok());
        let gtt_free = read("mem_info_gtt_used")
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|n| shared.saturating_sub(n / 1_048_576));
        gpus.push(
            json!({"id":name,"chip":chip,"vendor":vendor,"name":label,"vramMB":total/1_048_576,
            "freeMB":free,"sharedMemoryMB":shared,"freeSharedMB":gtt_free}),
        );
    }
    gpus
}

// GTT is also present on discrete cards. Require an explicit APU flag
// from the matching ROCm GPU agent before counting it as unified memory.
fn mark_apus(cards: &mut [Value], text: &str) {
    for agent in text.split("\nAgent ") {
        let field = |key| {
            agent.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                (name.trim() == key).then(|| value.trim())
            })
        };
        if field("Device Type") != Some("GPU") || field("Memory Properties") != Some("APU") {
            continue;
        }
        let Some(chip) =
            field("Chip ID").and_then(|s| s.split('(').next()?.trim().parse::<u64>().ok())
        else {
            continue;
        };
        for card in cards
            .iter_mut()
            .filter(|g| g["vendor"] == "amd" && g["chip"] == chip)
        {
            card["unifiedMemory"] = json!(true);
            if let Some(name) = field("Marketing Name").filter(|s| !s.is_empty()) {
                card["name"] = json!(name);
            }
        }
    }
}

fn read_rocm(text: &str) -> Vec<Value> {
    let Ok(Value::Object(cards)) = serde_json::from_str(text) else {
        return Vec::new();
    };
    cards.iter().filter_map(|(name,card)| {
        let bytes = |key: &str| card[key].as_u64().or_else(|| card[key].as_str()?.parse::<u64>().ok());
        let total = bytes("VRAM Total Memory (B)")?;
        let free = bytes("VRAM Total Used Memory (B)").map(|n| total.saturating_sub(n)/1_048_576);
        (total >= 1_048_576).then(|| json!({"id":name,"vendor":"amd","name":format!("AMD GPU ({name})"), "vramMB":total/1_048_576,"freeMB":free}))
    }).collect()
}

async fn system_memory() -> Hardware {
    let mut hw = Hardware {
        sources: vec!["os"],
        ..Hardware::default()
    };
    if cfg!(target_os = "macos") {
        hw.ram = capture("/usr/sbin/sysctl", &["-n", "hw.memsize"])
            .await
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_default()
            / 1_048_576;
    } else if let Ok(info) = tokio::fs::read_to_string("/proc/meminfo").await {
        let read = |key| {
            info.lines().find_map(|line| {
                Some(
                    line.strip_prefix(key)?
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()?
                        / 1024,
                )
            })
        };
        hw.ram = read("MemTotal:").unwrap_or_default();
        hw.available = read("MemAvailable:");
        // Containers can see all host RAM while having a much smaller allowance.
        if let Ok(limit) = tokio::fs::read_to_string("/sys/fs/cgroup/memory.max").await
            && let Ok(limit) = limit.trim().parse::<u64>()
        {
            let limit = limit / 1_048_576;
            hw.ram = hw.ram.min(limit);
            let used = tokio::fs::read_to_string("/sys/fs/cgroup/memory.current")
                .await
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or_default()
                / 1_048_576;
            hw.available = Some(
                hw.available
                    .unwrap_or(hw.ram)
                    .min(limit.saturating_sub(used)),
            );
            hw.sources.push("cgroup");
        }
    }
    hw
}

async fn hardware() -> Hardware {
    let mut hw = system_memory().await;
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        hw.vram = hw.ram * 75 / 100;
        hw.unified = true;
        hw.gpus.push(json!({"id":"apple","vendor": "apple", "name": "Apple Silicon (unified memory)", "vramMB": hw.vram, "unifiedMemory": true}));
        hw.sources.push("apple-metal");
        return hw;
    }
    if let Some(output) = capture(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ],
    )
    .await
    {
        for line in output.lines() {
            if let Some((rest, free)) = line.rsplit_once(',')
                && let Some((name, vram)) = rest.rsplit_once(',')
                && let Ok(vram) = vram.trim().parse::<u64>()
                && !name.trim().is_empty()
                && vram > 0
            {
                let free = free.trim().parse::<u64>().ok().map(|n| n.min(vram));
                hw.gpus.push(
                    json!({"id":format!("nvidia-{}",hw.gpus.len()),"vendor": "nvidia", "name":name.trim(), "vramMB":vram, "freeMB":free}),
                );
            }
        }
        if !hw.gpus.is_empty() {
            hw.sources.push("nvidia-smi");
        }
    }
    let mut cards = sysfs().await;
    if !cards.is_empty() {
        hw.sources.push("sysfs");
        if cards.iter().any(|g| g["vendor"] == "amd")
            && let Some(info) = capture("rocminfo", &[]).await
        {
            mark_apus(&mut cards, &info);
            if info.contains("Memory Properties:")
                && info.lines().any(|line| {
                    line.trim().starts_with("Device Type:") && line.trim().ends_with("GPU")
                })
            {
                hw.sources.push("rocminfo");
            }
        }
        hw.gpus.extend(cards);
    } else if let Some(text) = capture("rocm-smi", &["--showmeminfo", "vram", "--json"]).await {
        let cards = read_rocm(&text);
        if !cards.is_empty() {
            hw.sources.push("rocm-smi");
            hw.gpus.extend(cards);
        }
    }
    hw.vram = hw.gpus.iter().filter_map(|g| g["vramMB"].as_u64()).sum();
    if !hw.gpus.is_empty() {
        hw.free_vram = hw.gpus.iter().map(|g| g["freeMB"].as_u64()).sum();
    }
    hw
}

type SizeIndex = HashMap<String, (u64, Instant)>;
static SIZES: LazyLock<Mutex<SizeIndex>> = LazyLock::new(Mutex::default);

async fn size(client: &reqwest::Client, id: &str) -> Option<u64> {
    if let Some(&(mb, _)) = SIZES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(id)
        .filter(|(_, when)| when.elapsed() < Duration::from_hours(24))
    {
        return Some(mb);
    }
    let (name, tag) = id.split_once(':').unwrap_or((id, "latest"));
    let res = client
        .get(format!(
            "https://registry.ollama.ai/v2/library/{name}/manifests/{tag}"
        ))
        .header(
            "Accept",
            "application/vnd.docker.distribution.manifest.v2+json",
        )
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let body: Value = res.json().await.ok()?;
    let bytes = body["layers"]
        .as_array()?
        .iter()
        .find(|r| r["mediaType"] == "application/vnd.ollama.image.model")?["size"]
        .as_u64()?;
    if bytes == 0 {
        return None;
    }
    let mb = bytes.saturating_add(524_288) / 1_048_576;
    SIZES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.into(), (mb, Instant::now()));
    Some(mb)
}

#[derive(Clone, Copy, PartialEq)]
enum Engine {
    Ollama,
    LlamaCpp,
    Vllm,
}

// Approximate MiB of GGUF Q4_K_M and original safetensors weights,
// respectively, from the publishers' Hugging Face file listings.
// The install route deliberately accepts only Ollama catalog IDs.
fn local_catalog(engine: Engine) -> Vec<Value> {
    [
        ("Qwen3.5-2B", 2, 1222, 4338),
        ("Qwen3.5-4B", 4, 2614, 8889),
        ("Qwen3.5-9B", 9, 5418, 18412),
        ("Qwen3-14B", 14, 8585, 28169),
        ("Qwen3-32B", 32, 18847, 62489),
        ("Qwen2.5-Coder-3B-Instruct", 3, 2008, 5887),
        ("Qwen2.5-Coder-7B-Instruct", 7, 4467, 14526),
        ("Qwen2.5-Coder-14B-Instruct", 14, 8572, 28172),
    ]
    .into_iter()
    .map(|(family, billions, gguf, original)| {
        let publisher = if family.starts_with("Qwen3.5") {
            "unsloth"
        } else {
            "Qwen"
        };
        let (id, quant, mb) = if engine == Engine::LlamaCpp {
            (format!("{publisher}/{family}-GGUF"), "Q4_K_M", gguf)
        } else {
            (format!("Qwen/{family}"), "BF16", original)
        };
        let uses = if family.contains("Coder") {
            vec!["coding"]
        } else {
            vec!["general", "chat"]
        };
        json!({"id":id,"family":family,"params":billions * 1_000_000_000_u64,"quant":quant,
            "vramMB":mb,"sizeSource":"hint","topics":uses,"contextWindow":4096})
    })
    .collect()
}

fn gpu_budget(gpu: &Value, ram_limit: u64, engine: Engine) -> u64 {
    let total = gpu["vramMB"].as_u64().unwrap_or_default();
    let free = gpu["freeMB"].as_u64().unwrap_or(total);
    if gpu["unifiedMemory"] == true {
        if engine == Engine::Vllm {
            return 0;
        }
        if gpu["vendor"] == "apple" {
            return (total.saturating_mul(85) / 100).min(ram_limit);
        }
        if engine == Engine::Ollama {
            let aperture = gpu["sharedMemoryMB"].as_u64().unwrap_or_default();
            let available = gpu["freeSharedMB"]
                .as_u64()
                .unwrap_or(aperture)
                .min(ram_limit);
            // The firmware reservation has already been subtracted from MemTotal.
            return (total.saturating_add(aperture).saturating_mul(85) / 100)
                .min(free.saturating_add(available));
        }
    }
    (total.saturating_mul(85) / 100).min(free)
}

fn memory_limit(hw: &Hardware) -> u64 {
    (hw.ram.saturating_mul(80) / 100).min(hw.available.unwrap_or(hw.ram))
}

fn score(
    mut entries: Vec<Value>,
    hw: &Hardware,
    selected: Option<&Value>,
    lite: u64,
    engine: Engine,
) -> Vec<Value> {
    let ram_limit = memory_limit(hw);
    let unified = selected.is_some_and(|gpu| gpu["unifiedMemory"] == true);
    let ideal = selected.map_or_else(
        || {
            if engine == Engine::Vllm {
                0
            } else {
                (hw.ram / 2).min(6000).min(ram_limit)
            }
        },
        |gpu| gpu_budget(gpu, ram_limit, engine),
    );
    let spill = if engine == Engine::Vllm || (unified && engine == Engine::Ollama) {
        0
    } else {
        ram_limit
    };
    for entry in &mut entries {
        let weights = entry["vramMB"].as_u64().unwrap_or_default();
        // Rough runtime + short-context cache allowance. Not a benchmark.
        let reserve = if engine == Engine::Vllm { 2048 } else { 768 };
        entry["vramMB"] = json!(weights.saturating_add(reserve).saturating_add(weights / 10));
    }
    entries.sort_by_key(|e| {
        let mb = e["vramMB"].as_u64().unwrap_or_default();
        if mb <= ideal {
            (0, u64::MAX - mb)
        } else if mb <= spill {
            (1, u64::MAX - mb)
        } else {
            (2, mb)
        }
    });
    let best: HashSet<usize> = [
        "general",
        "chat",
        "coding",
        "research",
        "vision",
        "embedding",
    ]
    .iter()
    .filter_map(|topic| {
        entries.iter().position(|e| {
            e["vramMB"]
                .as_u64()
                .is_some_and(|mb| mb <= ideal || mb <= spill)
                && topics(e).any(|t| t == *topic)
        })
    })
    .collect();
    entries.into_iter().enumerate().map(|(i, entry)| {
        let mb = entry["vramMB"].as_u64().unwrap_or_default();
        let fits = mb <= ideal;
        let tier = if fits { "fits" } else if mb <= spill { "overspill" } else { "too-big" };
        let recommended = best.contains(&i);
        let margin = i64::try_from(ideal).unwrap_or(i64::MAX) - i64::try_from(mb).unwrap_or(i64::MAX);
        let mut view = json!({"entry": entry, "fits": fits, "fitTier": tier, "fitMargin": margin, "recommended": recommended});
        if recommended && !fits {
            view["note"] = if unified && engine == Engine::LlamaCpp && !hw.unified {
                json!("Above the reserved GPU budget. Placement depends on the llama.cpp backend and offload settings.")
            } else if unified || hw.vram == 0 {
                json!("Leaves less memory for other work. Try a smaller model first.")
            } else {
                json!("May use system RAM and run more slowly.")
            };
        }
        if topics(&view["entry"]).any(|t| matches!(t, "general" | "chat" | "coding" | "research")) {
            let (mode, note) = if view["entry"]["params"].as_u64().unwrap_or_default() < lite {
                ("lite", "lite mode — a trimmed prompt, a capped tool set and few iterations; one delegation per request, no parallel swarms or pipelines")
            } else {
                ("full", "full mode — the whole toolset, parallel swarms, pipelines, and multi-step planning")
            };
            view["promptTier"] = json!(mode);
            view["promptTierNote"] = json!(note);
        }
        view
    }).collect()
}

pub(super) async fn recommend(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    if !p.is_admin() {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    let c = settings::ctx(&state).await?;
    let engine = match super::query_value(query.as_deref(), "engine").as_deref() {
        None | Some("ollama") => Engine::Ollama,
        Some("llama.cpp") => Engine::LlamaCpp,
        Some("vllm") => Engine::Vllm,
        _ => return Ok(error(StatusCode::BAD_REQUEST, "Unknown local engine")),
    };
    let client = reqwest::Client::new();
    let hydrate = catalog()?.iter().cloned().map(|mut entry| {
        let client = &client;
        async move {
            let mb = size(client, entry["id"].as_str().unwrap_or_default()).await;
            entry["vramMB"] = mb.map_or_else(|| entry["vramHintMB"].clone(), |mb| json!(mb));
            entry["sizeSource"] = json!(if mb.is_some() { "live" } else { "hint" });
            entry
        }
    });
    let (mut hw, entries) = if engine == Engine::Ollama {
        tokio::join!(hardware(), futures_util::future::join_all(hydrate))
    } else {
        (hardware().await, local_catalog(engine))
    };
    let requested = super::query_value(query.as_deref(), "gpu");
    let force = engine == Engine::Ollama && c.get("ollama.unifiedMemory").await? == true;
    let ram_limit = memory_limit(&hw);
    let single = hw.gpus.len() == 1;
    for gpu in &mut hw.gpus {
        // A host-wide switch must never turn every card on a mixed host into an APU.
        if force && single && !hw.sources.contains(&"rocminfo") && gpu["vendor"] == "amd" {
            gpu["unifiedMemory"] = json!(true);
        }
        gpu["budgetMB"] = json!(gpu_budget(gpu, ram_limit, engine));
    }
    let selected = if let Some(id) = requested {
        let Some(gpu) = hw.gpus.iter().find(|g| g["id"] == id) else {
            return Ok(error(
                StatusCode::BAD_REQUEST,
                "GPU unavailable. Scan again to refresh the device list.",
            ));
        };
        Some(gpu)
    } else {
        hw.gpus.iter().max_by_key(|g| g["budgetMB"].as_u64())
    };
    let scored = score(
        entries,
        &hw,
        selected,
        c.get("agent.liteModelMaxParams")
            .await?
            .as_u64()
            .unwrap_or(30_000_000_000),
        engine,
    );
    let (platform, arch) = octipus_models::local_engine::manifest::current_platform();
    Ok(Reply::ok(json!({
        "hardware": {
            "gpus": hw.gpus, "totalVramMB": hw.vram, "ramMB": hw.ram, "platform": platform,
            "cpu": {"cores": std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get), "arch": arch},
            "availableRamMB": hw.available, "freeVramMB": hw.free_vram, "selectedGpu":selected.map(|g| &g["id"]), "unified":selected.is_some_and(|g| g["unifiedMemory"] == true), "source": hw.sources
        },
        "scored": scored,
    })))
}

fn publish(state: &AppState, job: &Value) {
    if let Some(gw) = state.gateway() {
        gw.hub().publish_event(NewEvent::new(
            "model.install_progress",
            "hwfit",
            job["ownerId"].as_str(),
            None,
            json!({"job":job}),
        ));
    }
}

fn update_job(state: &AppState, id: &str, patch: impl FnOnce(&mut Value)) {
    let job = {
        let mut jobs = INSTALL_JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.get_mut(id).map(|job| {
            patch(job);
            job.clone()
        })
    };
    if let Some(job) = job {
        publish(state, &job);
    }
}

fn progress(state: &AppState, job: &str, id: &str, line: &[u8]) -> Result<(), String> {
    let Ok(row) = serde_json::from_slice::<Value>(line) else {
        return Ok(());
    };
    if let Some(error) = row["error"].as_str() {
        return Err(format!("Ollama pull failed for \"{id}\": {error}"));
    }
    if let Some(status) = row["status"].as_str() {
        update_job(state, job, |j| {
            j["statusText"] = json!(status);
            if let Some((total, completed)) = row["total"]
                .as_f64()
                .filter(|n| *n > 0.0)
                .zip(row["completed"].as_f64())
            {
                j["percent"] = json!(((completed / total) * 100.0).round().min(100.0));
            }
        });
    }
    Ok(())
}

async fn pull(state: &AppState, base: Option<&str>, job: &str, id: &str) -> Result<(), String> {
    let base = base.ok_or("Ollama URL not configured")?;
    let mut response = reqwest::Client::new()
        .post(format!("{}/api/pull", base.trim_end_matches('/')))
        .timeout(Duration::from_mins(30))
        .json(&json!({"name":id, "stream":true}))
        .send()
        .await
        .map_err(|e| fetch_error(&e))?;
    if !response.status().is_success() {
        return Err(format!(
            "Ollama pull failed for \"{id}\": HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut pending = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(|e| fetch_error(&e))? {
        for (i, line) in bytes.split(|b| *b == b'\n').enumerate() {
            if i > 0 {
                progress(state, job, id, &pending)?;
                pending.clear();
            }
            pending.extend_from_slice(line);
            if pending.len() > 1024 * 1024 {
                return Err("Ollama progress line exceeded its size limit".into());
            }
        }
    }
    progress(state, job, id, &pending)
}

async fn register(
    state: &AppState,
    model: &Value,
    id: &str,
    selected: &[String],
) -> Result<(), Failure> {
    let mut lanes = Vec::new();
    for topic in selected {
        let lane = canonical_topic(topic);
        if !lanes.contains(&lane) {
            lanes.push(lane);
        }
    }
    let roles: Map<String, Value> = lanes
        .iter()
        .map(|&topic| (topic.to_owned(), json!("primary")))
        .collect();
    let db = state.db()?;
    let mut tx = db.begin().await?;
    sqlx::query("LOCK TABLE model_config IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, context_window, topics, topic_roles, supports_vision, metadata, is_default)
         VALUES ($1,'ollama',$1,$2,$3,$4::jsonb,$5,$6::jsonb,
                 NOT EXISTS(SELECT 1 FROM model_config WHERE owner_user_id IS NULL AND is_enabled AND is_default))",
    ).bind(id)
        .bind(model["contextWindow"].as_i64().and_then(|n| i32::try_from(n).ok()).unwrap_or(128_000))
        .bind(&lanes).bind(Value::Object(roles).to_string()).bind(topics(model).any(|t| t == "vision"))
        .bind(json!({"paramCount":model["params"]}).to_string()).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE model_config SET topic_roles = (
            SELECT coalesce(jsonb_object_agg(key, value), '{}'::jsonb) FROM jsonb_each(topic_roles)
            WHERE NOT (key = ANY($2) AND value = '\"primary\"'::jsonb)
         ), updated_at = clock_timestamp()
         WHERE name <> $1 AND owner_user_id IS NULL AND jsonb_typeof(topic_roles) = 'object'
           AND EXISTS (SELECT 1 FROM unnest($2::text[]) lane WHERE topic_roles->>lane = 'primary')",
    )
    .bind(id)
    .bind(&lanes)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let invalid = || Failure::Validation("body".into());
    let id = b.get("id").and_then(Value::as_str).ok_or_else(invalid)?;
    let requested = b
        .get("bindTopics")
        .map(|v| {
            v.as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(|v| v.as_str().ok_or_else(invalid))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    let Some(user) = p.user.as_ref().filter(|u| u.is_admin) else {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    };
    let Some(model) = catalog()?.iter().find(|m| m["id"] == id).cloned() else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            format!("Unknown catalog model \"{id}\""),
        ));
    };
    if ModelRegistry::new(state.db()?.clone())
        .get_model_any_state(id)
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            format!("Model \"{id}\" is already registered"),
        ));
    }
    let selected: Vec<String> = topics(&model)
        .filter(|t| requested.is_empty() || requested.contains(t))
        .map(str::to_owned)
        .collect();
    if selected.is_empty() {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            format!("None of the requested topics are served by \"{id}\""),
        ));
    }
    let url = settings::ctx(&state).await?.get("ollama.url").await?;
    let base = url.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let id = id.to_owned();
    let job_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp_millis();
    let job = json!({"id":job_id, "ownerId":user.id, "modelId":id, "bindTopics":selected, "status":"pulling",
        "percent":0, "statusText":"starting", "startedAt":now});
    {
        let mut jobs = INSTALL_JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.retain(|_, j| {
            j["startedAt"]
                .as_i64()
                .is_some_and(|t| t >= now - 1_800_000)
        });
        jobs.insert(job_id.clone(), job.clone());
    }
    publish(&state, &job);
    let reply = Reply::ok(json!({"jobId":job_id, "status":"pulling", "bindTopics":selected}));
    tokio::spawn(async move {
        let result = async {
            pull(&state, base.as_deref(), &job_id, &id).await?;
            update_job(&state, &job_id, |j| j["status"] = json!("registering"));
            register(&state, &model, &id, &selected)
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        update_job(&state, &job_id, |job| match result {
            Ok(()) => {
                job["status"] = json!("done");
                job["percent"] = json!(100);
                job["modelName"] = json!(id);
            }
            Err(e) => {
                job["status"] = json!("error");
                job["error"] = json!(e);
            }
        });
    });
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apu_uses_gtt_and_only_with_ollama() {
        let mut cards = [
            json!({"vendor":"amd","chip":1,"vramMB":32768,"sharedMemoryMB":40000}),
            json!({"vendor":"amd","chip":2,"vramMB":16384,"sharedMemoryMB":40000}),
        ];
        mark_apus(
            &mut cards,
            "Agent 1\n Device Type: GPU\n Chip ID: 1(0x1)\n Memory Properties: \nAgent 2\n Device Type: GPU\n Chip ID: 2(0x2)\n Memory Properties: APU\n Marketing Name: Integrated",
        );
        assert_eq!(cards[1]["name"], "Integrated");
        assert_eq!(
            gpu_budget(&cards[0], 64000, Engine::Ollama),
            32768 * 85 / 100
        );
        assert_eq!(
            gpu_budget(&cards[1], 64000, Engine::Ollama),
            56384 * 85 / 100
        );
        assert_eq!(gpu_budget(&cards[1], 1000, Engine::Ollama), 17384);
        assert_eq!(
            gpu_budget(&cards[1], 64000, Engine::LlamaCpp),
            16384 * 85 / 100
        );
        assert_eq!(gpu_budget(&cards[1], 64000, Engine::Vllm), 0);
    }

    #[test]
    fn separate_amd_devices_have_independent_memory_budgets() {
        let cards = read_rocm(
            r#"{"card0":{"VRAM Total Memory (B)":"8589934592","VRAM Total Used Memory (B)":1073741824},"card1":{"VRAM Total Memory (B)":4294967296}}"#,
        );
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0]["freeMB"], 7168);
        assert_eq!(cards[1]["vramMB"], 4096);
    }

    #[test]
    fn memory_pressure_never_recommends_an_oversized_model() {
        let hw = Hardware {
            ram: 32_768,
            available: Some(512),
            ..Hardware::default()
        };
        for engine in [Engine::LlamaCpp, Engine::Vllm] {
            let rows = score(local_catalog(engine), &hw, None, 0, engine);
            assert!(
                rows.iter()
                    .all(|r| r["recommended"] == false && r["fitTier"] == "too-big")
            );
        }
    }

    #[test]
    fn vllm_uses_single_gpu_free_memory_and_native_weights() {
        let gpu = json!({"vendor":"nvidia","vramMB":24576,"freeMB":9000});
        let hw = Hardware {
            ram: 65536,
            vram: 49152,
            gpus: vec![gpu.clone(), gpu],
            ..Hardware::default()
        };
        let rows = score(
            local_catalog(Engine::Vllm),
            &hw,
            hw.gpus.first(),
            0,
            Engine::Vllm,
        );
        assert!(rows.iter().any(|r| r["recommended"] == true));
        for row in rows {
            assert_eq!(
                row["fits"],
                row["entry"]["vramMB"].as_u64().unwrap() <= 9000
            );
            assert_ne!(row["fitTier"], "overspill");
            assert_eq!(row["entry"]["quant"], "BF16");
        }
    }
}
