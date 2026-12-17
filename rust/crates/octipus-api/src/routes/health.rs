//! The `health` tag (src/api/routes/health.ts): the public probes (`/`,
//! `/live`, `/ready`, `/database`, `/storage`), the signed-in `/time` and
//! `/browser-bridge`, and the admin `/features` and `/channels`.
//!
//! The storage provider of this backend is its Postgres database in both
//! storage modes (the embedded cluster is Postgres too), so `/storage` pings
//! the same pool as `/database`. The pipeline's API guard answers the 401
//! of the signed-in routes before a handler runs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use octipus_models::local_engine::manifest::local_embedding_model;
use octipus_models::registry::ModelRegistry;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

/// Provider health and loose-path aliases. The existing base and channels
/// aliases are registered alongside their canonical paths.
pub(crate) fn mount_provider_health() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let get_route = |path, group, handler| {
        (
            NativeRoute {
                method: "GET",
                path,
                group: Some(group),
            },
            handler,
        )
    };
    vec![
        get_route(
            "/api/health/detailed",
            "health:/api/health/detailed",
            get(super::health_checker::detailed),
        ),
        get_route(
            "/api/health/detailed/",
            "health:/api/health/detailed",
            get(super::health_checker::detailed),
        ),
        get_route(
            "/api/health/models",
            "health:/api/health/models",
            get(super::health_checker::models),
        ),
        get_route(
            "/api/health/models/",
            "health:/api/health/models",
            get(super::health_checker::models),
        ),
        get_route("/api/health/live/", "health:/api/health/live", get(live)),
        get_route("/api/health/ready/", "health:/api/health/ready", get(ready)),
        get_route(
            "/api/health/database/",
            "health:/api/health/database",
            get(database),
        ),
        get_route(
            "/api/health/storage/",
            "health:/api/health/storage",
            get(storage),
        ),
        get_route("/api/health/time/", "health:/api/health/time", get(time)),
        get_route(
            "/api/health/browser-bridge/",
            "health:/api/health/browser-bridge",
            get(browser_bridge),
        ),
        get_route(
            "/api/health/features/",
            "health:/api/health/features",
            get(features),
        ),
    ]
}

/// The bound on one database probe and on a public probe's wait for the
/// settings snapshot: a stalled database must not hold a probe open.
// ponytail: fixed bound, below the usual 3-5 s probe timeouts; make it a
// setting if an orchestrator needs another value.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the exact public GET probe on `path` may wait for the settings
/// snapshot before it answers from the environment's settings; `None` for
/// every other request. Liveness and the metrics scrape read no database and
/// do not wait.
pub(crate) fn probe_wait(method: &Method, path: &str) -> Option<Duration> {
    if *method != Method::GET && *method != Method::HEAD {
        return None;
    }
    match path {
        "/api/health" | "/api/health/" | "/api/health/live" | "/api/health/live/"
        | "/api/metrics" | "/api/metrics/" => Some(Duration::ZERO),
        "/api/health/ready"
        | "/api/health/ready/"
        | "/api/health/database"
        | "/api/health/storage" => Some(PROBE_TIMEOUT),
        _ => None,
    }
}

/// Route groups whose GET routes also answer HEAD natively (Hono's
/// GET-for-HEAD), never through Node (D14).
pub(crate) fn head_native(group: &str) -> bool {
    group == "metrics" || group.starts_with("health:")
}

/// Paths of the health and metrics groups: no request on them reaches Node,
/// whatever state the front is in (D14).
pub(crate) fn node_free(path: &str) -> bool {
    let rest = path
        .strip_prefix("/api/health")
        .or_else(|| path.strip_prefix("/api/metrics"));
    rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// `checkDbHealth` / `checkCacheHealth`: `Ok(latency ms)` or the error,
/// within [`PROBE_TIMEOUT`]; a front without a database is unhealthy.
pub(crate) async fn ping_state(state: &AppState) -> Result<u128, String> {
    match state.db() {
        Ok(db) => ping(db).await,
        Err(_) => Err("no database configured".to_owned()),
    }
}

async fn ping(db: &PgPool) -> Result<u128, String> {
    let start = Instant::now();
    match tokio::time::timeout(PROBE_TIMEOUT, sqlx::query("SELECT 1").execute(db)).await {
        Ok(Ok(_)) => Ok(start.elapsed().as_millis()),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("no answer within {PROBE_TIMEOUT:?}")),
    }
}

/// `{ service, status, latency }` of `/database` and `/storage`; the raw
/// error goes to the log only (public route).
async fn service(state: &AppState, name: &str) -> Reply {
    Reply::ok(match ping_state(state).await {
        Ok(latency) => json!({ "service": name, "status": "healthy", "latency": latency }),
        Err(error) => {
            tracing::warn!(%error, "{name} health check failed");
            json!({ "service": name, "status": "unhealthy" })
        }
    })
}

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `GET /api/health`.
pub(crate) async fn basic() -> Reply {
    Reply::ok(json!({ "status": "ok", "timestamp": now_iso() }))
}

/// `GET /api/health/database`.
pub(crate) async fn database(State(state): State<Arc<AppState>>) -> Reply {
    service(&state, "database").await
}

/// `GET /api/health/storage`.
pub(crate) async fn storage(State(state): State<Arc<AppState>>) -> Reply {
    service(&state, "storage").await
}

/// Node's `new Response(JSON.stringify(body), { status })`: a text body.
fn raw(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain;charset=UTF-8"),
        )],
        body.to_string(),
    )
        .into_response()
}

/// `GET /api/health/ready`: database and storage both answer.
pub(crate) async fn ready(State(state): State<Arc<AppState>>) -> Response {
    // Both bounded and concurrent: the probe answers within one bound.
    let (database, storage) = tokio::join!(ping_state(&state), ping_state(&state));
    let (database, storage) = (database.is_ok(), storage.is_ok());
    if !database || !storage {
        return raw(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ready": false, "database": database, "storage": storage }),
        );
    }
    Reply::ok(json!({ "ready": true })).into_response()
}

/// `GET /api/health/live`: the gateway runs whenever this process answers.
pub(crate) async fn live() -> Reply {
    Reply::ok(json!({ "live": true }))
}

/// `GET /api/health/time`.
pub(crate) async fn time() -> Reply {
    let now = chrono::Local::now();
    Reply::ok(json!({
        "serverTime": now_iso(),
        "timezone": crate::gateway::server_timezone(),
        "utcOffset": now.offset().local_minus_utc() / 60,
    }))
}

/// `GET /api/health/browser-bridge`.
pub(crate) async fn browser_bridge(State(state): State<Arc<AppState>>) -> Reply {
    Reply::ok(json!({ "connected": state.browser_bridge().connected() }))
}

/// One row of `FEATURE_TOPICS`: key, name, topic, required, help, hint and
/// the media need, if any.
struct Feature {
    key: &'static str,
    name: &'static str,
    topic: &'static str,
    required: bool,
    help: &'static str,
    hint: &'static str,
    need: Option<&'static str>,
}

const fn feature(
    key: &'static str,
    name: &'static str,
    required: bool,
    help: &'static str,
    hint: &'static str,
    need: Option<&'static str>,
) -> Feature {
    Feature {
        key,
        name,
        topic: key,
        required,
        help,
        hint,
        need,
    }
}

/// `FEATURE_TOPICS` (src/api/routes/health.ts), in order.
const FEATURES: [Feature; 12] = [
    Feature {
        topic: "general",
        ..feature(
            "chat",
            "Chat",
            true,
            "The base chat brain — every message that is not delegated runs on your default model. The only thing Octipus requires.",
            "Add a model and set it as the default",
            None,
        )
    },
    feature(
        "build",
        "Build",
        false,
        "Implementation, architecture, debugging and review work. Workers on this lane fail loud while it is unbound.",
        "Assign a model to the 'build' topic",
        None,
    ),
    feature(
        "everyday",
        "Everyday",
        false,
        "Chat, lookups, summaries, drafting: high volume, low stakes.",
        "Assign a fast, cheap model to the 'everyday' topic",
        None,
    ),
    feature(
        "verify",
        "Verify",
        false,
        "Review and QA — best a different model from the one that did the work. Unbound: falls back to build.",
        "Assign a model to the 'verify' topic",
        None,
    ),
    feature(
        "research",
        "Research",
        false,
        "Investigation and deep research — the highest-token work. Research fails loud if this is unbound.",
        "Assign a (local/cheap) model to the 'research' topic",
        None,
    ),
    feature(
        "background",
        "Background tasks",
        false,
        "Memory extraction, knowledge-base review, evaluation, chunk summaries, tool-call translation. Without it these features are skipped.",
        "Assign a (cheap/local) model to the 'background' topic",
        None,
    ),
    feature(
        "embedding",
        "Search & memory (embeddings)",
        false,
        "Knowledge-base indexing, semantic search and memory. Without one these features are off (not broken); content saved meanwhile is indexed once one is added.",
        "Assign an embedding model to the 'embedding' topic",
        None,
    ),
    feature(
        "vision",
        "Reading images",
        false,
        "A model that reads images itself gets them directly. This row shows what reads images for models that cannot: the Vision lane, else the default model if it reads images.",
        "Use a default model that reads images, or assign one to the 'vision' topic",
        Some("see"),
    ),
    feature(
        "ocr",
        "Scanned documents (OCR)",
        false,
        "Extracts text from scanned PDFs and images: the OCR lane, else Vision, else the default model if it reads images.",
        "Assign an OCR model (e.g. DeepSeek-OCR, GLM-OCR) to the 'ocr' topic",
        Some("ocr"),
    ),
    feature(
        "image_generation",
        "Image generation",
        false,
        "Creates and edits images (generate_image). Without it the tool is not offered.",
        "Assign an image model to the 'image_generation' topic",
        Some("draw"),
    ),
    feature(
        "transcription",
        "Speech to text",
        false,
        "Voice notes, the microphone, phone calls and transcribe_audio. Without it voice input is off.",
        "Add a speech-to-text engine under Settings → Voice",
        Some("hear"),
    ),
    feature(
        "speech",
        "Text to speech",
        false,
        "Spoken replies, phone calls and speak. Without it spoken output is off.",
        "Add a text-to-speech engine under Settings → Voice",
        Some("speak"),
    ),
];

/// The local embedding engine's state for a `local-engine` row: Node's
/// `{ ...localEngineStatus(), installed }` from the process's live supervisor.
fn local_engine(model_id: &str) -> Result<Value, Failure> {
    let engine = super::local_engine::supervisor()?;
    let installed =
        local_embedding_model(Some(model_id)).is_some_and(|m| engine.is_model_installed(m));
    let mut status =
        serde_json::to_value(engine.status()).map_err(|e| Failure::internal(e.to_string()))?;
    status["installed"] = json!(installed);
    Ok(status)
}

/// One feature row; `Err` is the row Node's `catch` answers.
async fn feature_row(
    db: &PgPool,
    registry: &ModelRegistry,
    default: Option<&str>,
    f: &Feature,
) -> Result<Map<String, Value>, Failure> {
    let mut row = Map::new();
    row.insert("key".into(), json!(f.key));
    row.insert("name".into(), json!(f.name));
    row.insert("topic".into(), json!(f.topic));
    row.insert("required".into(), json!(f.required));
    row.insert("help".into(), json!(f.help));
    let model = if f.topic == "general" {
        default.map(str::to_owned)
    } else if let Some(need) = f.need {
        crate::routes::topics::media_row(db, need)
            .await?
            .map(|(name, lane)| {
                if lane == "default" {
                    format!("{name} (default model)")
                } else {
                    name
                }
            })
    } else {
        let model = registry.get_model_for_topic(f.topic).await?;
        if let Some(m) = model.as_ref().filter(|m| m.provider == "local-engine") {
            row.insert("localEngine".into(), local_engine(&m.model_id)?);
        }
        model.map(|m| m.name)
    };
    row.insert("configured".into(), json!(model.is_some()));
    // Media rows carry no hint once configured, and every unconfigured row does.
    if model.is_none() {
        row.insert("hint".into(), json!(f.hint));
    }
    row.insert("model".into(), json!(model));
    Ok(row)
}

/// `GET /api/health/channels`: the registered channel adapters (admin).
pub(crate) async fn channels(Extension(principal): Extension<Principal>) -> Reply {
    if let Some((status, body)) = admin_denied(&principal) {
        return Reply::status(status, body);
    }
    Reply::ok(json!({ "channels": crate::routes::gateway_routes::channel_rows() }))
}

/// `GET /api/health/features`.
pub(crate) async fn features(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&principal) {
        return Ok(Reply::status(status, body));
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    // Node reads the default model outside the per-row `catch`.
    let default = registry.get_default_model().await?.map(|m| m.name);
    let mut out = Vec::with_capacity(FEATURES.len());
    for f in &FEATURES {
        let row = match feature_row(db, &registry, default.as_deref(), f).await {
            Ok(row) => Value::Object(row),
            Err(error) => {
                tracing::debug!(?error, key = f.key, "feature status failed");
                json!({
                    "key": f.key, "name": f.name, "topic": f.topic, "required": f.required,
                    "help": f.help, "configured": false, "model": null, "hint": f.hint,
                })
            }
        };
        out.push(row);
    }
    Ok(Reply::ok(json!({ "features": out })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_public_get_probes_can_run_without_settings() {
        assert_eq!(
            probe_wait(&Method::GET, "/api/health/ready"),
            Some(PROBE_TIMEOUT)
        );
        assert_eq!(
            probe_wait(&Method::GET, "/api/health/live"),
            Some(Duration::ZERO)
        );
        assert_eq!(probe_wait(&Method::POST, "/api/health/ready"), None);
        assert_eq!(probe_wait(&Method::GET, "/api/health/ready-extra"), None);
        for name in [
            "features",
            "time",
            "browser-bridge",
            "detailed",
            "channels",
            "models",
        ] {
            assert_eq!(
                probe_wait(&Method::GET, &format!("/api/health/{name}")),
                None
            );
        }
    }

    #[test]
    fn only_metrics_get_paths_can_scrape_without_settings() {
        for path in ["/api/metrics", "/api/metrics/"] {
            assert_eq!(probe_wait(&Method::GET, path), Some(Duration::ZERO));
            assert_eq!(probe_wait(&Method::POST, path), None);
        }
        assert_eq!(probe_wait(&Method::GET, "/api/metrics/extra"), None);
        assert_eq!(probe_wait(&Method::GET, "/api/health/channels/"), None);
    }

    #[tokio::test]
    async fn bridge_health_tracks_the_extension_connection() {
        let state =
            Arc::new(AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        state.browser_bridge().register(1, tx, Map::new());

        assert!(bridge_connected(&state).await);
        state.browser_bridge().disconnect();
        assert!(!bridge_connected(&state).await);
    }

    async fn bridge_connected(state: &Arc<AppState>) -> bool {
        let response = browser_bridge(State(state.clone())).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 128)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["connected"]
            .as_bool()
            .unwrap()
    }
}
