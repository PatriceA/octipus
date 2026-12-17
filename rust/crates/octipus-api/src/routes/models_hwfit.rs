//! Hardware-fit recommendations and the tracked Ollama install workflow.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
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

static CATALOG: LazyLock<Result<Catalog, serde_json::Error>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../../src/capabilities/hwfit/catalog.json"
    ))
});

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
    shared: u64,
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

async fn sysfs() -> (u64, u64) {
    let Ok(mut cards) = tokio::fs::read_dir("/sys/class/drm").await else {
        return (0, 0);
    };
    let mut seen = HashSet::new();
    let mut vram = 0_u64;
    let mut shared = 0_u64;
    while let Ok(Some(card)) = cards.next_entry().await {
        let name = card.file_name();
        if !name
            .to_str()
            .and_then(|n| n.strip_prefix("card"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let device = card.path().join("device");
        let device = tokio::fs::canonicalize(&device).await.unwrap_or(device);
        if !seen.insert(device.clone()) {
            continue;
        }
        let bytes = |s: Option<String>| {
            s.and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or_default()
        };
        let card_bytes = bytes(
            tokio::fs::read_to_string(device.join("mem_info_vram_total"))
                .await
                .ok(),
        );
        if card_bytes > 0 {
            vram = vram.saturating_add(card_bytes);
            shared = shared.saturating_add(bytes(
                tokio::fs::read_to_string(device.join("mem_info_gtt_total"))
                    .await
                    .ok(),
            ));
        }
    }
    (vram / 1_048_576, shared / 1_048_576)
}

async fn hardware() -> Hardware {
    let ram = if cfg!(target_os = "macos") {
        capture("sysctl", &["-n", "hw.memsize"])
            .await
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_default()
            / 1_048_576
    } else {
        tokio::fs::read_to_string("/proc/meminfo")
            .await
            .ok()
            .and_then(|s| {
                s.lines().find_map(|line| {
                    line.strip_prefix("MemTotal:")?
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()
                })
            })
            .unwrap_or_default()
            / 1024
    };
    let mut hw = Hardware {
        ram,
        sources: vec!["os"],
        ..Hardware::default()
    };
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        hw.vram = ram * 75 / 100;
        hw.unified = true;
        hw.gpus.push(json!({"vendor": "apple", "name": "Apple Silicon (unified memory)", "vramMB": hw.vram, "unifiedMemory": true}));
        hw.sources.push("apple-metal");
        return hw;
    }
    if let Some(output) = capture(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ],
    )
    .await
    {
        for line in output.lines() {
            if let Some((name, vram)) = line.rsplit_once(',')
                && let Ok(vram) = vram.trim().parse::<u64>()
                && !name.trim().is_empty()
                && vram > 0
            {
                hw.vram = hw.vram.saturating_add(vram);
                hw.gpus
                    .push(json!({"vendor": "nvidia", "name":name.trim(), "vramMB":vram}));
            }
        }
        if !hw.gpus.is_empty() {
            hw.sources.push("nvidia-smi");
            return hw;
        }
    }
    let (reported, (vram, shared)) = tokio::join!(
        capture("rocm-smi", &["--showmeminfo", "vram", "--json"]),
        sysfs()
    );
    let rocm = reported
        .as_deref()
        .and_then(|o| serde_json::from_str::<Value>(o).ok());
    if let Some(cards) = rocm.as_ref().and_then(Value::as_object) {
        hw.vram = cards
            .values()
            .filter_map(|v| {
                let b = &v["VRAM Total Memory (B)"];
                b.as_u64().or_else(|| b.as_str()?.parse().ok())
            })
            .fold(0_u64, u64::saturating_add)
            / 1_048_576;
    }
    if reported.is_some() {
        hw.sources.push("rocm-smi");
    }
    if hw.vram == 0 {
        hw.vram = vram;
    }
    if shared > 0 || (vram > 0 && !hw.sources.contains(&"rocm-smi")) {
        hw.sources.push("sysfs");
    }
    if hw.sources.len() > 1 {
        hw.shared = shared;
        let mut gpu = json!({"vendor": "amd", "name": "AMD GPU (ROCm)", "vramMB":hw.vram});
        if shared > 0 {
            gpu["sharedMemoryMB"] = json!(shared);
        }
        hw.gpus.push(gpu);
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

fn score(mut entries: Vec<Value>, hw: &Hardware, force_unified: bool, lite: u64) -> Vec<Value> {
    let unified = (hw.unified || force_unified) && hw.vram > 0;
    let ram_limit = hw.ram.saturating_mul(80) / 100;
    let card = hw.vram.saturating_mul(85) / 100;
    let ideal = if unified {
        (hw.vram.saturating_add(hw.shared).saturating_mul(85) / 100)
            .min(ram_limit)
            .max(card)
    } else if hw.vram > 0 {
        card
    } else {
        (hw.ram / 2).min(6000)
    };
    let spill = if hw.vram == 0 {
        ram_limit.max(ideal)
    } else {
        ram_limit
    };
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
        let smallest = best.is_empty() && i == 0;
        let recommended = smallest || best.contains(&i);
        let margin = i64::try_from(ideal).unwrap_or(i64::MAX) - i64::try_from(mb).unwrap_or(i64::MAX);
        let mut view = json!({"entry": entry, "fits": fits, "fitTier": tier, "fitMargin": margin, "recommended": recommended});
        if smallest {
            view["note"] = json!(format!("Exceeds this machine's ~{spill} MB memory budget; may not run."));
        } else if recommended && !fits {
            view["note"] = if unified {
                json!("Bigger than this machine can hold comfortably; runnable but leaves little headroom.")
            } else {
                json!("Bigger than VRAM — Ollama will spill into RAM; runnable but slower.")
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
) -> Result<Reply, Failure> {
    if !p.is_admin() {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    let c = settings::ctx(&state).await?;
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
    let (hw, entries) = tokio::join!(hardware(), futures_util::future::join_all(hydrate));
    let scored = score(
        entries,
        &hw,
        c.get("ollama.unifiedMemory").await? == true,
        c.get("agent.liteModelMaxParams")
            .await?
            .as_u64()
            .unwrap_or(30_000_000_000),
    );
    let (platform, arch) = octipus_models::local_engine::manifest::current_platform();
    Ok(Reply::ok(json!({
        "hardware": {
            "gpus": hw.gpus, "totalVramMB": hw.vram, "ramMB": hw.ram, "platform": platform,
            "cpu": {"cores": std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get), "arch": arch},
            "source": hw.sources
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
