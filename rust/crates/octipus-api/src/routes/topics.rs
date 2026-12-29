//! `/api/topics*`, dark (3j-3b-5b): src/api/routes/topics.ts.
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `topics`. Topic extras
//! live in `topics_config`, read from the table on every request where Node
//! reads the cache `loadTopicConfigs` filled at boot and `setTopicConfig`
//! keeps current. Before the cutover (c9764a53) a config write here does not
//! reach Node's cache (the agent runtime's executor and sampling overrides).
//! A model-row write deletes Node's `kv_store` model keys and publishes
//! `capabilities:changed`, the channel `notifyCapabilitiesChanged` tells
//! other processes on, so Node's capability gates refresh.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_models::registry::{
    ModelConfigRow, ModelRegistry, PLUGIN_PROVIDER, is_plugin_model_name,
};
use octipus_models::resolve::canonical_topic;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::body_object;
use super::voice::speech::{Dir, direction};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// `TOPICS`: value, label, description and kind (src/models/topics.ts).
const TOPICS: [(&str, &str, &str, &str); 12] = [
    (
        "build",
        "Build",
        "Implementation, architecture, debugging and code review — the work where a stronger model changes the QUALITY of the answer rather than whether one arrives. A weak model here does not stall, it ships junior work that looks finished, so nothing downstream catches it. Bind the best model you are willing to pay for, and put the mechanical steps on its executorModel.",
        "text",
    ),
    (
        "everyday",
        "Everyday",
        "Chat, lookups, classification, summaries, drafting, email triage — high volume, low stakes, and wrong answers are visible immediately. Bind something fast and cheap. Split out of the old `agents` lane, which served the coder and the weather question from one binding and so could never be upgraded for one without paying for both.",
        "text",
    ),
    (
        "verify",
        "Verify",
        "Review and QA — the one lane whose point is to be a DIFFERENT model from the one that did the work. A second opinion from the same model is not a second opinion: it shares the blind spot that produced the code. Cheaper or dearer than `build` is the operator's call; different is the requirement. Unbound, review falls back to whatever `build` runs.",
        "text",
    ),
    (
        "research",
        "Research",
        "Investigation and deep research — the highest-token work in the system: a researcher fans out into children that each re-send a growing context, so a single question can cost more than a day of chat. Its own lane so it can be pinned to a local or cheap model without dragging Writing down with it. Unbound = research fails loud.",
        "text",
    ),
    (
        "background",
        "Background",
        "Automated background tasks: memory extraction, knowledge-base review, LLM-as-judge evaluation, chunk summarization, tool-call translation (toolshim). Bind a cheap/local model. Unbound = these features stay off.",
        "background",
    ),
    (
        "vision",
        "Vision",
        "Only needed when the model doing the work cannot read images itself, or for a cheaper model to describe images in documents. A model that reads images (supports vision) gets them directly; one that cannot calls view_image, which asks this lane. Unbound: the default model, if it reads images; otherwise nothing here can read images.",
        "vision",
    ),
    (
        "ocr",
        "OCR",
        "Text extraction from scanned PDFs and images in the document pipeline and read_document_text. A specialist OCR model (DeepSeek-OCR, GLM-OCR, mistral-ocr) is better and cheaper on dense pages than a general vision model. Unbound: the Vision lane, then the default model if it reads images.",
        "ocr",
    ),
    (
        "image_generation",
        "Image generation",
        "Creates and edits images (generate_image). Unbound: image generation is off and the tool is not offered.",
        "image_generation",
    ),
    (
        "transcription",
        "Transcription",
        "Speech to text: voice notes, the microphone, phone calls and transcribe_audio. A local engine (whisper.cpp, faster-whisper) or a cloud model. Unbound: voice input is off.",
        "transcription",
    ),
    (
        "speech",
        "Speech",
        "Text to speech: spoken replies, phone calls and speak. A local engine (Kokoro, Piper) or a cloud model. Unbound: spoken output is off.",
        "speech",
    ),
    (
        "embedding",
        "Embedding",
        "Vector embeddings for the knowledge base, notes search and memory. Unbound: those features are off (not broken), and content saved meanwhile is indexed once a model is bound.",
        "embedding",
    ),
    (
        "decision",
        "Decision",
        "Optional System One model (e.g. TypeSafe Jev): fixed call sites ask typed questions and get calibrated probabilities instead of an LLM call. Unbound = those sites keep using their LLM path. Personal data only reaches a remote model with zero data retention or your explicit opt-in.",
        "decision",
    ),
];

/// The name of a topic on the pages.
pub(crate) fn label(topic: &str) -> &str {
    TOPICS
        .iter()
        .find(|(value, ..)| *value == topic)
        .map_or(topic, |(_, label, ..)| label)
}

/// `SINGLE_MODEL_CHAT_TOPICS`: the text and background lanes.
pub(crate) const SINGLE_MODEL_CHAT_TOPICS: [&str; 5] =
    ["build", "everyday", "verify", "research", "background"];

/// The topics whose effective model `GET /api/topics` reports, with their
/// `resolveMedia` need (`MEDIA_NEED`).
const MEDIA_NEED: [(&str, Need); 5] = [
    ("vision", Need::See),
    ("ocr", Need::Ocr),
    (
        "image_generation",
        Need::Lane("image_generation", DRAW_NONE),
    ),
    ("transcription", Need::Lane("transcription", HEAR_NONE)),
    ("speech", Need::Lane("speech", SPEAK_NONE)),
];

const SEE_NONE: &str = "No model on this install can read images: the model doing the work cannot, no model is bound to the Vision lane, and the default model cannot either.";
const OCR_NONE: &str = "No model can read scanned documents: nothing is bound to the OCR or Vision lane, and the default model cannot read images.";
const DRAW_NONE: &str = "No model is bound to the Image generation lane.";
const HEAR_NONE: &str = "No model is bound to the Transcription lane.";
const SPEAK_NONE: &str = "No model is bound to the Speech lane.";

/// Providers with `embed` (`getEmbedCapableProviderNames`, router order),
/// `litellm` excluded: the router registers it only when configured.
const EMBED_PROVIDERS: [&str; 7] = [
    "ollama",
    "openai",
    "gemini",
    "mistral",
    "zai",
    "voyage",
    "local-engine",
];

#[derive(Clone, Copy)]
enum Need {
    See,
    Ocr,
    /// draw, hear, speak: one lane, and the reason when it is unbound.
    Lane(&'static str, &'static str),
}

fn admin_required() -> Reply {
    Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": "Admin access required" }),
    )
}

fn bad_request(error: &str) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": error }))
}

fn is_topic(topic: &str) -> bool {
    TOPICS.iter().any(|(value, ..)| *value == topic)
}

/// `boundTo(row, lane)`: the row carries the lane explicitly.
fn bound_to(row: &ModelConfigRow, lane: &str) -> bool {
    row.topics
        .as_ref()
        .is_some_and(|t| t.iter().any(|x| x == lane))
        || row.topic_roles.get(lane).is_some()
}

/// The row's role for `topic` in `topicRoles`.
fn role_of<'a>(row: &'a ModelConfigRow, topic: &str) -> Option<&'a str> {
    row.topic_roles.get(topic).and_then(Value::as_str)
}

/// `lane(name)`: the lane's row, only when it carries the lane.
async fn lane(registry: &ModelRegistry, name: &str) -> Result<Option<ModelConfigRow>, Failure> {
    Ok(registry
        .get_model_for_topic(name)
        .await?
        .filter(|row| bound_to(row, name)))
}

/// `resolveMedia(need)` without a caller: `Ok((row name, lane))` or the
/// `none` reason. Without a session no protection level applies
/// (`carriedLevel` is level 1).
// ponytail: an install whose `protection.localOnlyFrom` is 1 refuses remote
// rows even here in Node; port `localOnlyLevel` if that setting ever exists.
async fn resolve_media(
    registry: &ModelRegistry,
    need: Need,
) -> Result<Result<(String, &'static str), &'static str>, Failure> {
    match need {
        Need::Lane(name, none) => Ok(lane(registry, name)
            .await?
            .map(|row| (row.name, name))
            .ok_or(none)),
        Need::See | Need::Ocr => {
            if matches!(need, Need::Ocr)
                && let Some(row) = lane(registry, "ocr").await?
            {
                return Ok(Ok((row.name, "ocr")));
            }
            if let Some(row) = lane(registry, "vision").await? {
                return Ok(Ok((row.name, "vision")));
            }
            let fallback = registry
                .get_default_model()
                .await?
                .filter(|row| row.supports_vision && row.provider != "cli");
            Ok(match (fallback, need) {
                (Some(row), _) => Ok((row.name, "default")),
                (None, Need::Ocr) => Err(OCR_NONE),
                (None, _) => Err(SEE_NONE),
            })
        }
    }
}

/// `resolveMedia('see')`'s off reason, or `None` when a model reads
/// images. A failed read is an error the caller treats as off, as Node's
/// `checkAvailability` catch does.
pub(crate) async fn see_none(db: &PgPool) -> Option<String> {
    match resolve_media(&ModelRegistry::new(db.clone()), Need::See).await {
        Ok(Ok(_)) => None,
        Ok(Err(reason)) => Some(reason.to_owned()),
        Err(err) => Some(err.to_string()),
    }
}

/// `resolveMedia(need)` for `see`, `ocr`, `draw`, `hear` and `speak`:
/// the serving row's name and its lane (`default` for the default-model
/// fallback), `None` when nothing serves it.
pub(crate) async fn media_row(
    db: &PgPool,
    need: &str,
) -> Result<Option<(String, &'static str)>, Failure> {
    let need = match need {
        "see" => Need::See,
        "ocr" => Need::Ocr,
        "draw" => Need::Lane("image_generation", DRAW_NONE),
        "hear" => Need::Lane("transcription", HEAR_NONE),
        "speak" => Need::Lane("speech", SPEAK_NONE),
        other => return Err(Failure::internal(format!("unknown media need {other}"))),
    };
    Ok(resolve_media(&ModelRegistry::new(db.clone()), need)
        .await?
        .ok())
}

/// The media capabilities (`see`, `ocr`, `draw`) whose resolver finds a
/// model (`mediaResolver` in src/core/capabilities/gates.ts); a failed read
/// is off.
pub(crate) async fn media_capabilities(db: &PgPool) -> Vec<&'static str> {
    let registry = ModelRegistry::new(db.clone());
    let mut on = Vec::new();
    for (cap, need) in [
        ("see", Need::See),
        ("ocr", Need::Ocr),
        ("draw", Need::Lane("image_generation", DRAW_NONE)),
    ] {
        if matches!(resolve_media(&registry, need).await, Ok(Ok(_))) {
            on.push(cap);
        }
    }
    on
}

/// The resolved extras of one topic.
#[derive(Clone, Default)]
struct Extras {
    executor_model: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<i32>,
}

impl Extras {
    fn json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("executorModel".into(), json!(self.executor_model));
        m.insert("temperature".into(), json!(self.temperature));
        m.insert("maxTokens".into(), json!(self.max_tokens));
        m
    }
}

type ExtrasRow = (String, Option<String>, Option<String>, Option<i32>);

/// `topics_config` columns; `real` as its text, which is what node-postgres parses.
const EXTRAS_COLS: &str = "topic, executor_model, temperature::text, max_tokens";

fn extras(row: ExtrasRow) -> Extras {
    Extras {
        executor_model: row.1,
        temperature: row.2.and_then(|t| t.parse().ok()),
        max_tokens: row.3,
    }
}

/// `loadTopicConfigs`: rows by canonical lane; a legacy row never shadows
/// the canonical one.
async fn topic_configs(db: &PgPool) -> Result<HashMap<String, Extras>, Failure> {
    let rows: Vec<ExtrasRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {EXTRAS_COLS} FROM topics_config"
    )))
    .fetch_all(db)
    .await?;
    let mut cache = HashMap::new();
    for row in rows {
        let key = canonical_topic(&row.0).to_owned();
        if key != row.0 && cache.contains_key(&key) {
            continue;
        }
        cache.insert(key, extras(row));
    }
    Ok(cache)
}

/// `GET /api/topics`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    if !user.is_admin {
        let topics: Vec<Value> = TOPICS
            .iter()
            .map(|(value, label, description, kind)| {
                json!({ "value": value, "label": label, "description": description, "kind": kind })
            })
            .collect();
        return Ok(Reply::ok(json!({ "topics": topics })));
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    let models = registry.get_all_models_include_disabled().await?;
    let mut primary: HashMap<String, String> = HashMap::new();
    let mut backup: HashMap<String, String> = HashMap::new();
    for m in &models {
        let Some(roles) = m.topic_roles.as_object() else {
            continue;
        };
        for (topic, role) in roles {
            match role.as_str() {
                Some("primary") => primary.insert(topic.clone(), m.name.clone()),
                Some("backup") => backup.insert(topic.clone(), m.name.clone()),
                _ => None,
            };
        }
    }
    let mut effective: HashMap<&str, Value> = HashMap::new();
    let mut off_reason: HashMap<&str, &str> = HashMap::new();
    for (topic, need) in MEDIA_NEED {
        let value = match resolve_media(&registry, need).await? {
            Err(reason) => {
                off_reason.insert(topic, reason);
                Value::Null
            }
            Ok((name, "default")) => format!("{name} (default model reads images)").into(),
            Ok((name, via)) if via != topic => format!("{name} (via {via})").into(),
            Ok((name, _)) => name.into(),
        };
        effective.insert(topic, value);
    }
    let configs = topic_configs(db).await?;
    let topics: Vec<Value> = TOPICS
        .iter()
        .map(|(value, label, description, kind)| {
            let mut t = Map::new();
            if let Some(e) = effective.get(value) {
                t.insert("effectiveModel".into(), e.clone());
            }
            if let Some(r) = off_reason.get(value) {
                t.insert("offReason".into(), json!(r));
            }
            t.insert("value".into(), json!(value));
            t.insert("label".into(), json!(label));
            t.insert("description".into(), json!(description));
            t.insert("kind".into(), json!(kind));
            t.insert("primaryModel".into(), json!(primary.get(*value)));
            t.insert("backupModel".into(), json!(backup.get(*value)));
            t.extend(configs.get(*value).cloned().unwrap_or_default().json());
            Value::Object(t)
        })
        .collect();
    Ok(Reply::ok(json!({ "topics": topics })))
}

/// An optional `t.Union([t.String(), t.Null()])`: `None` when absent.
#[allow(clippy::option_option)] // absent, `null` and a value differ (PATCH semantics)
fn opt_nullable_str(b: &Map<String, Value>, key: &str) -> Result<Option<Option<String>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// An optional `t.Union([t.Number(), t.Null()])`.
#[allow(clippy::option_option)] // absent, `null` and a value differ (PATCH semantics)
fn opt_nullable_num(b: &Map<String, Value>, key: &str) -> Result<Option<Option<f64>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Number(n)) => Ok(Some(n.as_f64())),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// `PATCH /api/topics/{topic}/config`.
pub(crate) async fn set_config(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(requested): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let executor = opt_nullable_str(&b, "executorModel")?;
    let temperature = opt_nullable_num(&b, "temperature")?;
    let max_tokens = opt_nullable_num(&b, "maxTokens")?;
    if !p.is_admin() {
        return Ok(admin_required());
    }
    let topic = canonical_topic(&requested);
    if !is_topic(topic) {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown topic: {requested}") }),
        ));
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    if let Some(Some(name)) = executor
        .as_ref()
        .filter(|e| e.as_ref().is_some_and(|s| !s.is_empty()))
        && registry.is_personal_model_name(name).await?
    {
        return Ok(bad_request(&format!(
            "Model \"{name}\" is a personal model and cannot be an install topic executor"
        )));
    }
    if let Some(Some(name)) = &executor
        && is_plugin_model_name(name)
    {
        if let Some(refusal) = plugin_refusal(topic, name, false) {
            return Ok(refusal);
        }
        if registry.get_model_any_state(name).await?.is_none() {
            return Ok(bad_request(&format!(
                "Model \"{name}\" is not one an installed plugin provides"
            )));
        }
    }
    let current = topic_configs(db).await?.remove(topic).unwrap_or_default();
    let executor = executor.unwrap_or(current.executor_model);
    let temperature = temperature.unwrap_or(current.temperature);
    // node-postgres sends the number as text; an integer column refuses a
    // fraction or a value out of range, and Node's error hook answers 500.
    let max_tokens = match max_tokens.unwrap_or(current.max_tokens.map(f64::from)) {
        None => None,
        #[allow(clippy::cast_possible_truncation)] // checked: integral and in range
        Some(n) if n.fract() == 0.0 && n >= f64::from(i32::MIN) && n <= f64::from(i32::MAX) => {
            Some(n as i32)
        }
        Some(n) => {
            return Err(Failure::internal(format!(
                "max_tokens {n} is not an integer"
            )));
        }
    };
    let row: ExtrasRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO topics_config (topic, executor_model, temperature, max_tokens)
         VALUES ($1, $2, $3::float8, $4)
         ON CONFLICT (topic) DO UPDATE SET executor_model = excluded.executor_model,
           temperature = excluded.temperature, max_tokens = excluded.max_tokens, updated_at = now()
         RETURNING {EXTRAS_COLS}"
    )))
    .bind(topic)
    .bind(executor)
    .bind(temperature)
    .bind(max_tokens)
    .fetch_one(db)
    .await?;
    let mut out = Map::new();
    out.insert("topic".into(), json!(topic));
    out.extend(extras(row).json());
    Ok(Reply::ok(Value::Object(out)))
}

/// `registry.updateModel(name, { topicRoles })`.
async fn set_roles(
    db: &PgPool,
    registry: &ModelRegistry,
    row: &ModelConfigRow,
    roles: &Map<String, Value>,
) -> Result<(), Failure> {
    sqlx::query(
        "UPDATE model_config SET topic_roles = $1::jsonb, updated_at = now() WHERE name = $2",
    )
    .bind(Value::Object(roles.clone()).to_string())
    .bind(&row.name)
    .execute(db)
    .await?;
    registry
        .invalidate_node_cache(&row.name, &row.model_id)
        .await?;
    Ok(())
}

/// `notifyCapabilitiesChanged`'s cross-process half: Node's gates refresh.
async fn capabilities_changed(db: &PgPool) -> Result<(), Failure> {
    let at = octipus_db::queue::now_ms();
    octipus_db::pubsub::publish(db, "capabilities:changed", &json!({ "at": at })).await?;
    Ok(())
}

fn roles_of(row: &ModelConfigRow) -> Map<String, Value> {
    row.topic_roles.as_object().cloned().unwrap_or_default()
}

/// A plugin's model is bound only as the primary model or the executor of a
/// text or background lane: a backup answers without anyone choosing it.
fn plugin_refusal(topic: &str, name: &str, backup: bool) -> Option<Reply> {
    if backup {
        Some(bad_request(&format!(
            "Model \"{name}\" is a plugin's model, which is never a backup"
        )))
    } else if SINGLE_MODEL_CHAT_TOPICS.contains(&topic) {
        None
    } else {
        Some(bad_request(&format!(
            "Model \"{name}\" is a plugin's model, which serves text and background lanes only"
        )))
    }
}

/// The embedding and speech lanes refuse a model that cannot serve them.
async fn lane_refusal(
    state: &AppState,
    topic: &str,
    wanted: &[&str],
    models: &[ModelConfigRow],
) -> Option<Reply> {
    if topic == "embedding" {
        let native = state.native.as_ref();
        let settings = match native {
            Some(n) => n.settings().current().await,
            None => None,
        };
        let litellm = settings
            .as_ref()
            .and_then(|s| s.service.get("litellm.proxyUrl"))
            .and_then(Value::as_str)
            .is_some_and(|u| !u.is_empty());
        for name in wanted {
            let Some(model) = models.iter().find(|m| m.name == **name) else {
                continue;
            };
            let can_embed = EMBED_PROVIDERS.contains(&model.provider.as_str())
                || (litellm && model.provider == "litellm");
            if !can_embed {
                let mut names: Vec<&str> = EMBED_PROVIDERS.to_vec();
                if litellm {
                    names.push("litellm");
                }
                return Some(bad_request(&format!(
                    "Model \"{name}\" cannot be bound to the embedding topic — its provider ('{}') does not implement embeddings. Use a model from a provider that does: {}.",
                    model.provider,
                    names.join(", ")
                )));
            }
        }
    }
    if topic == "transcription" || topic == "speech" {
        let (want, engine, lane) = if topic == "transcription" {
            (Dir::Stt, "speech-to-text", "Transcription")
        } else {
            (Dir::Tts, "text-to-speech", "Speech")
        };
        for name in wanted {
            let Some(model) = models.iter().find(|m| m.name == **name) else {
                continue;
            };
            if direction(model) != Some(want) {
                return Some(bad_request(&format!(
                    "Model \"{name}\" is not a {engine} engine, so it cannot serve the {lane} lane. Add a speech engine or your own speech server on the Voice page (Settings → Voice)."
                )));
            }
        }
    }
    None
}

/// `PUT /api/topics/{topic}/binding`.
pub(crate) async fn set_binding(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(requested): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let primary = opt_nullable_str(&b, "primaryModel")?;
    let backup = opt_nullable_str(&b, "backupModel")?;
    if !p.is_admin() {
        return Ok(admin_required());
    }
    let topic = canonical_topic(&requested);
    if !is_topic(topic) {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown topic: {requested}") }),
        ));
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    let models = registry.get_all_models_include_disabled().await?;
    let by_name = |name: &str| models.iter().find(|m| m.name == name);
    // Only truthy names are bound; `null` or "" clears.
    let wanted: Vec<&str> = [&primary, &backup]
        .into_iter()
        .filter_map(|n| n.as_ref().and_then(Option::as_deref))
        .filter(|n| !n.is_empty())
        .collect();
    for name in &wanted {
        if by_name(name).is_none() {
            if registry.is_personal_model_name(name).await? {
                return Ok(Reply::status(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("Model \"{name}\" is a personal model and cannot be an install topic binding") }),
                ));
            }
            return Ok(bad_request(&format!("Unknown model: {name}")));
        }
    }
    let primary_name = primary.clone().flatten().filter(|n| !n.is_empty());
    let backup_name = backup.clone().flatten().filter(|n| !n.is_empty());
    if primary_name.is_some() && primary_name == backup_name {
        return Ok(bad_request("primaryModel and backupModel must differ"));
    }
    if let Some(refusal) = lane_refusal(&state, topic, &wanted, &models).await {
        return Ok(refusal);
    }
    let is_plugin = |name: &str| by_name(name).is_some_and(|m| m.provider == PLUGIN_PROVIDER);
    for (name, backup) in [(&primary_name, false), (&backup_name, true)] {
        if let Some(name) = name.as_deref().filter(|n| is_plugin(n))
            && let Some(refusal) = plugin_refusal(topic, name, backup)
        {
            return Ok(refusal);
        }
    }
    let embedding_was_on = topic == "embedding" && super::knowledge::embedding_on(db).await?;
    let mut changed = false;
    for m in &models {
        let mut roles = roles_of(m);
        let current = role_of(m, topic).map(str::to_owned);
        let mut want = current.clone();
        if let Some(p) = &primary {
            if p.as_deref() == Some(m.name.as_str()) {
                want = Some("primary".into());
            } else if want.as_deref() == Some("primary") {
                want = None;
            }
        }
        if let Some(b) = &backup {
            if b.as_deref() == Some(m.name.as_str()) {
                want = Some("backup".into());
            } else if want.as_deref() == Some("backup") {
                want = None;
            }
        }
        if want == current {
            continue;
        }
        match want {
            None => {
                roles.remove(topic);
            }
            Some(w) => {
                roles.insert(topic.to_owned(), w.into());
            }
        }
        set_roles(db, &registry, m, &roles).await?;
        changed = true;
    }
    if changed {
        capabilities_changed(db).await?;
        if topic == "embedding" {
            super::knowledge::self_check_if_embedding_turned_on(&state, embedding_was_on).await;
        }
    }
    Ok(Reply::ok(json!({
        "topic": topic,
        "primaryModel": primary.flatten(),
        "backupModel": backup.flatten(),
    })))
}

/// `POST /api/topics/assign-all`.
pub(crate) async fn assign_all(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let Some(Value::String(model)) = b.get("model") else {
        return Err(Failure::Validation("body".into()));
    };
    if !p.is_admin() {
        return Ok(admin_required());
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    let models = registry.get_all_models_include_disabled().await?;
    let Some(target) = models.iter().find(|m| &m.name == model) else {
        return Ok(bad_request(&format!("Unknown model: {model}")));
    };
    if target.provider == PLUGIN_PROVIDER {
        return Ok(bad_request(&format!(
            "Model \"{model}\" is a plugin's model: bind it to single lanes; it is never the default"
        )));
    }
    if !target.is_enabled {
        return Ok(bad_request(&format!(
            "Model \"{model}\" is disabled — enable it before assigning it to all topics"
        )));
    }
    for m in &models {
        let mut roles = roles_of(m);
        let mut changed = false;
        for topic in SINGLE_MODEL_CHAT_TOPICS {
            let role = role_of(m, topic);
            if m.name == target.name {
                if role != Some("primary") {
                    roles.insert(topic.to_owned(), "primary".into());
                    changed = true;
                }
            } else if role == Some("primary") {
                roles.remove(topic);
                changed = true;
            }
        }
        if changed {
            set_roles(db, &registry, m, &roles).await?;
        }
    }
    // `setDefaultModel`: an install row (checked above), so never the personal refusal.
    sqlx::query("UPDATE model_config SET is_default = false WHERE is_default = true")
        .execute(db)
        .await?;
    sqlx::query("UPDATE model_config SET is_default = true, updated_at = now() WHERE name = $1")
        .bind(&target.name)
        .execute(db)
        .await?;
    octipus_db::kv::delete(db, "model:default").await?;
    capabilities_changed(db).await?;
    Ok(Reply::ok(json!({
        "model": target.name,
        "topics": SINGLE_MODEL_CHAT_TOPICS,
        "note": "Bound as primary for all text topics and set as default. embedding/ocr/vision stay unbound — add an embedding model for RAG + memory, and a vision model for document/image features.",
    })))
}
