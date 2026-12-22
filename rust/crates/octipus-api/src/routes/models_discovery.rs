//! Live vendor catalog discovery and curation (src/models/providers/discovery).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use futures_util::{StreamExt, stream};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Value, json};

use super::{
    denied,
    providers::{Install, fetch_error, infer_tier},
    query_value,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

pub(super) type Vendor = (&'static str, &'static str, &'static str, &'static str);
const TTL: Duration = Duration::from_hours(6);
const RECENT_MS: i64 = 18 * 30 * 24 * 60 * 60 * 1000;

pub(super) fn vendor(provider: &str) -> Option<Vendor> {
    Some(match provider {
        "openai" => (
            "OpenAI",
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            "openai_api_key",
        ),
        "anthropic" => (
            "Anthropic",
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
            "anthropic_api_key",
        ),
        "deepseek" => (
            "DeepSeek",
            "https://api.deepseek.com/v1",
            "DEEPSEEK_API_KEY",
            "deepseek_api_key",
        ),
        "gemini" | "google" => (
            "Gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            "GEMINI_API_KEY",
            "gemini_api_key",
        ),
        "grok" => ("Grok", "https://api.x.ai/v1", "XAI_API_KEY", "xai_api_key"),
        "mistral" => (
            "Mistral",
            "https://api.mistral.ai/v1",
            "MISTRAL_API_KEY",
            "mistral_api_key",
        ),
        "zai" => (
            "z.ai",
            "https://api.z.ai/api/paas/v4",
            "ZAI_API_KEY",
            "zai_api_key",
        ),
        "moonshot" => (
            "Moonshot",
            "https://api.moonshot.ai/v1",
            "MOONSHOT_API_KEY",
            "moonshot_api_key",
        ),
        "meta" => (
            "Meta",
            "https://api.meta.ai/v1",
            "META_API_KEY",
            "meta_api_key",
        ),
        "openrouter" => (
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
            "openrouter_api_key",
        ),
        "ollama" => ("Ollama", "http://localhost:11434", "", ""),
        _ => return None,
    })
}

pub(super) fn env(state: &AppState, key: &str) -> Option<String> {
    state
        .native
        .as_ref()?
        .settings()
        .env()
        .get(key)
        .filter(|v| !v.is_empty())
        .cloned()
}

pub(super) async fn key(
    install: &Install<'_>,
    owner: &str,
    var: &str,
    entry: &str,
) -> Option<String> {
    if let Some(k) = env(install.state, var) {
        return Some(k);
    }
    if owner != "system"
        && let Some(k) = install.secret(owner, entry).await
    {
        return Some(k);
    }
    install.secret("system", entry).await
}

static SECRET: LazyLock<Option<hmac::Key>> = LazyLock::new(|| {
    let mut buffer = [0; 32];
    SystemRandom::new().fill(&mut buffer).ok()?;
    Some(hmac::Key::new(hmac::HMAC_SHA256, &buffer))
});

#[derive(Clone)]
struct Entry {
    models: Vec<Value>,
    time: Instant,
    fetched_ms: i64,
}

static CACHE: LazyLock<Mutex<HashMap<Vec<u8>, Entry>>> = LazyLock::new(Mutex::default);

fn fingerprint(provider: &str, base: &str, credential: &str) -> Option<Vec<u8>> {
    let mut mac = hmac::Context::with_key(SECRET.as_ref()?);
    mac.update(provider.as_bytes());
    mac.update(&[0]);
    mac.update(base.as_bytes());
    mac.update(&[0]);
    mac.update(credential.as_bytes());
    Some(mac.sign().as_ref().to_vec())
}

fn copy(out: &mut Value, target: &str, parent: &Value, source: &str) {
    if let Some(v) = parent.get(source) {
        out[target] = v.clone();
    }
}

fn includes(v: &Value, term: &str) -> bool {
    v.as_array().is_some_and(|a| a.iter().any(|e| e == term))
}

fn canonical(provider: &str, m: &Value) -> Option<Value> {
    let field = match provider {
        "ollama" | "gemini" => "name",
        _ => "id",
    };
    let id = m[field].as_str()?;
    let id = if provider == "gemini" {
        if !includes(&m["supportedGenerationMethods"], "generateContent") {
            return None;
        }
        id.strip_prefix("models/").unwrap_or(id)
    } else {
        id
    };
    if provider == "openrouter" && !includes(&m["supported_parameters"], "tools") {
        return None;
    }
    if provider == "meta" {
        let lower = id.to_ascii_lowercase();
        if !lower.starts_with("muse-")
            || lower.starts_with("muse-image-")
            || lower.starts_with("muse-voice-")
            || id.ends_with("-contributor")
        {
            return None;
        }
    }
    let label_field = match provider {
        "gemini" => "displayName",
        "anthropic" => "display_name",
        "openrouter" => "name",
        _ => "id",
    };
    let label = m[label_field]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let label = m["details"]["parameter_size"]
        .as_str()
        .filter(|s| !s.is_empty() && provider == "ollama")
        .map_or_else(|| label.to_owned(), |size| format!("{label} ({size})"));
    let mut out = json!({"id": id, "label": label, "provider": provider, "raw": m, "tier": infer_tier(id, Some(&label))});
    let created = if provider == "anthropic" {
        m["created_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis())
    } else {
        m["created"]
            .as_i64()
            .filter(|n| *n != 0)
            .and_then(|n| n.checked_mul(1000))
    };
    if let Some(created) = created {
        out["createdAt"] = json!(created);
    }
    match provider {
        "anthropic" => {
            out["supportsTools"] = json!(true);
            out["supportsVision"] = json!(true);
        }
        "gemini" => {
            copy(&mut out, "contextWindow", m, "inputTokenLimit");
            copy(&mut out, "maxOutputTokens", m, "outputTokenLimit");
            out["supportsTools"] = json!(true);
        }
        "openrouter" => {
            copy(&mut out, "contextWindow", m, "context_length");
            copy(
                &mut out,
                "maxOutputTokens",
                &m["top_provider"],
                "max_completion_tokens",
            );
            for (field, vendor_field) in [
                ("costPerInputToken", "prompt"),
                ("costPerOutputToken", "completion"),
            ] {
                if let Some(n) = m["pricing"][vendor_field]
                    .as_str()
                    .and_then(|v| v.parse::<f64>().ok())
                {
                    out[field] = json!((n * 1e10).round() / 1e4);
                }
            }
            out["supportsTools"] = json!(true);
            out["supportsVision"] =
                json!(includes(&m["architecture"]["input_modalities"], "image"));
        }
        _ => {}
    }
    Some(out)
}

async fn fetch(
    provider: &str,
    label: &str,
    base: &str,
    credential: &str,
) -> Result<Vec<Value>, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let suffix = if provider == "ollama" {
        "/api/tags"
    } else {
        "/models"
    };
    let timeout = Duration::from_secs(if provider == "ollama" { 5 } else { 10 });
    let request = client.get(format!("{base}{suffix}")).timeout(timeout);
    let request = match provider {
        "ollama" => request,
        "gemini" | "google" => request.header("x-goog-api-key", credential),
        "anthropic" => request
            .header("x-api-key", credential)
            .header("anthropic-version", "2023-06-01"),
        _ => request.bearer_auth(credential),
    };
    let response = request.send().await.map_err(|e| fetch_error(&e))?;
    if !response.status().is_success() {
        let code = response.status().as_u16();
        return Err(if provider == "ollama" {
            format!("Ollama unreachable at {base} ({code})")
        } else {
            format!("{label} list models returned {code}")
        });
    }
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    let rows = if matches!(provider, "ollama" | "gemini" | "google") {
        "models"
    } else {
        "data"
    };
    let canonical_provider = if provider == "google" {
        "gemini"
    } else {
        provider
    };
    let mut models: Vec<Value> = body[rows]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| canonical(canonical_provider, m))
        .collect();
    if provider == "ollama" {
        models = stream::iter(models.into_iter().map(|mut model| {
            let client = &client;
            async move {
                let id = model["id"].as_str().unwrap_or_default();
                let inputs =
                    octipus_models::detect_ollama_inputs(client, base, id, Duration::from_secs(3))
                        .await
                        .ok()
                        .flatten();
                model["supportsTools"] =
                    json!(inputs.as_ref().and_then(|i| i.tools).unwrap_or(true));
                model["supportsVision"] =
                    json!(inputs.as_ref().and_then(|i| i.image).unwrap_or(false));
                model["supportsAudioInput"] = json!(inputs.and_then(|i| i.audio).unwrap_or(false));
                model
            }
        }))
        .buffered(4)
        .collect()
        .await;
    }
    Ok(models)
}

static PREVIEW: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)preview|-exp(?:-|$)|experimental|alpha|beta|\d{4}-\d{2}-\d{2}").ok()
});
static NON_CHAT: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)embedding|whisper|\btts\b|dall-?e|moderation|imagen|\bveo\b|\baqa\b|\bocr\b|transcribe|audio|realtime").ok()
});
static SNAPSHOT: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"^(.+?)-\d{4,8}(?:-\d{2,4})?$").ok());

fn curated(entry: Entry, include_preview: bool, include_non_chat: bool) -> (Vec<Value>, usize) {
    let total = entry.models.len();
    let now = chrono::Utc::now().timestamp_millis();
    let accepted: Vec<Value> = entry
        .models
        .into_iter()
        .filter(|m| {
            let id = m["id"].as_str().unwrap_or_default();
            let text =
                format!("{id} {}", m["label"].as_str().unwrap_or_default()).to_ascii_lowercase();
            !text.contains("deprecated")
                && !text.contains("legacy")
                && (include_preview || !PREVIEW.as_ref().is_some_and(|r| r.is_match(&text)))
                && (include_non_chat
                    || (m["tier"] != "embedding"
                        && !NON_CHAT.as_ref().is_some_and(|r| r.is_match(id))))
                && m["createdAt"]
                    .as_i64()
                    .is_none_or(|date| now.saturating_sub(date) <= RECENT_MS)
                && m["supportsTools"] != false
        })
        .collect();
    let ids: HashSet<&str> = accepted.iter().filter_map(|m| m["id"].as_str()).collect();
    let mut rows: Vec<Value> = accepted
        .iter()
        .filter(|m| {
            let id = m["id"].as_str().unwrap_or_default();
            let root = SNAPSHOT
                .as_ref()
                .and_then(|r| r.captures(id))
                .and_then(|c| c.get(1));
            root.is_none_or(|root| !ids.contains(root.as_str()))
        })
        .cloned()
        .collect();
    let order = [
        "flagship",
        "balanced",
        "reasoning",
        "cheap",
        "embedding",
        "other",
    ];
    rows.sort_by_key(|m| {
        (
            order.iter().position(|t| m["tier"] == *t),
            std::cmp::Reverse(m["createdAt"].as_i64().unwrap_or_default()),
        )
    });
    let hidden = total - rows.len();
    (rows, hidden)
}

fn unconfigured(error: impl Into<String>) -> Value {
    json!({"configured": false, "error": error.into()})
}

async fn static_catalog(install: &Install<'_>, provider: &str) -> Option<Value> {
    let (mut value, error) = match provider {
        "vertex" => {
            let configured = match crate::routes::health_checker::Probes::new(install.state).await {
                Ok(probes) => probes.vertex_account().await.is_some(),
                Err(_) => false,
            };
            (
                configured.then(|| json!({"source": "manual", "models": []})),
                "Vertex service account not configured. Add it on the Secrets page.",
            )
        }
        "typesafe" => {
            let configured = key(install, "system", "TYPESAFE_API_KEY", "typesafe_api_key")
                .await
                .is_some()
                || key(
                    install,
                    "system",
                    "AI_GATEWAY_API_KEY",
                    "ai_gateway_api_key",
                )
                .await
                .is_some();
            let rows = [
                ("typesafe-ai/jev", "Jev via Vercel AI Gateway (zero data retention possible)"),
                ("jev-1.13.0", "Jev 1.13.0, TypeSafe direct (input retained)"),
                ("jev-latest", "Jev latest, TypeSafe direct (input retained)"),
            ].map(|(id, label)| json!({"id":id, "label":label, "contextWindow":64000, "maxOutputTokens":1024, "costPerInputToken":0.042, "costPerOutputToken":0, "supportsTools":false, "supportsVision":false}));
            (
                configured.then(|| json!({"source": "static", "models": rows})),
                "Add typesafe_api_key (direct) or ai_gateway_api_key (Vercel AI Gateway) on the Secrets page.",
            )
        }
        "voyage" => {
            let configured = key(install, "system", "VOYAGE_API_KEY", "voyage_api_key")
                .await
                .is_some();
            let rows = [
                ("voyage-4", "Voyage 4"),
                ("voyage-4-large", "Voyage 4 Large"),
                ("voyage-4-lite", "Voyage 4 Lite"),
                ("voyage-4-nano", "Voyage 4 Nano"),
                ("voyage-code-4", "Voyage Code 4"),
                ("voyage-finance-2", "Voyage Finance 2"),
                ("voyage-law-2", "Voyage Law 2"),
                ("voyage-3.5", "Voyage 3.5 (legacy)"),
                ("voyage-3.5-lite", "Voyage 3.5 Lite (legacy)"),
                ("voyage-3-large", "Voyage 3 Large (legacy)"),
                ("voyage-3", "Voyage 3 (legacy)"),
                ("voyage-3-lite", "Voyage 3 Lite (legacy)"),
                ("voyage-code-3", "Voyage Code 3 (legacy)"),
                ("voyage-multilingual-2", "Voyage Multilingual 2 (legacy)"),
            ]
            .map(|(id, label)| json!({"id":id, "label":label}));
            (
                configured.then(|| json!({"source": "static", "models": rows})),
                "Voyage API key not configured. Add voyage_api_key on the Secrets page.",
            )
        }
        _ => return None,
    };
    if let Some(v) = &mut value {
        v["configured"] = json!(true);
    }
    Some(value.unwrap_or_else(|| json!({"configured":false, "error":error, "models":[]})))
}

async fn catalog(
    state: &AppState,
    user: &str,
    provider: &str,
    query: Option<&str>,
) -> Result<Value, Failure> {
    let install = Install { state };
    let Some((label, default, var, vault)) = vendor(provider) else {
        return Ok(static_catalog(&install, provider).await.unwrap_or_else(|| {
            unconfigured(format!("Discovery not supported for provider: {provider}"))
        }));
    };
    let (base, credential) = if provider == "ollama" {
        let base = match query_value(query, "endpoint").filter(|s| !s.is_empty()) {
            Some(url) => url,
            None => install
                .setting("ollama.url")
                .await?
                .unwrap_or_else(|| default.into()),
        };
        (base, String::new())
    } else {
        let Some(credential) = key(&install, user, var, vault).await else {
            return Ok(unconfigured(format!(
                "{provider} not configured (missing API key)"
            )));
        };
        let base = match provider {
            "zai" => env(state, "ZAI_BASE_URL"),
            "moonshot" => env(state, "MOONSHOT_BASE_URL"),
            "meta" => env(state, "META_BASE_URL"),
            _ => None,
        }
        .unwrap_or_else(|| default.into());
        (base, credential)
    };
    let base = base.trim_end_matches('/');
    let fingerprint = fingerprint(provider, base, &credential);
    let cached = fingerprint.as_ref().and_then(|key| {
        CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .filter(|e| e.time.elapsed() < TTL)
            .cloned()
    });
    let yes = |name| query_value(query, name).as_deref() == Some("true");
    let (entry, source, error) = if let Some(hit) = cached.clone().filter(|_| !yes("refresh")) {
        (hit, "cache", None)
    } else {
        match fetch(provider, label, base, &credential).await {
            Ok(models) => {
                let entry = Entry {
                    models,
                    time: Instant::now(),
                    fetched_ms: chrono::Utc::now().timestamp_millis(),
                };
                if let Some(fp) = fingerprint {
                    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
                    cache.retain(|_, entry| entry.time.elapsed() < TTL);
                    cache.insert(fp, entry.clone());
                }
                (entry, "live", None)
            }
            Err(error) => match cached {
                Some(hit) => (hit, "cache", Some(error)),
                None => return Ok(unconfigured(error)),
            },
        }
    };
    let time = entry.fetched_ms;
    let (models, hidden) = curated(
        entry,
        yes("preview"),
        yes("embeddings") || provider == "ollama",
    );
    let mut view = json!({"configured":true, "models":models, "hiddenCount":hidden, "lastFetched":time, "source":source});
    if let Some(error) = error {
        view["error"] = json!(error);
    }
    Ok(view)
}

pub(super) async fn known(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(provider): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(reply) = denied(&p) {
        return Ok(reply);
    }
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({"models": []})));
    };
    let rows = if vendor(&provider).is_some() {
        catalog(&state, &user.id, &provider, None).await?
    } else {
        Value::Null
    };
    let models: Vec<&Value> = rows["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("id"))
        .collect();
    Ok(Reply::ok(json!({"models": models})))
}

pub(super) async fn available(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(provider): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(reply) = denied(&p) {
        return Ok(reply);
    }
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(unconfigured("Not authenticated")));
    };
    Ok(Reply::ok(
        catalog(&state, &user.id, &provider, query.as_deref()).await?,
    ))
}
