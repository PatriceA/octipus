//! `/api/local-engine` (src/api/routes/local-engine.ts): the optional local
//! embedding engine, admin only. The process's supervisor and install job
//! ([`engine`]) live here; [`PgEngineRows`] is the model registry side of the
//! install and the removal (`registerRow`, the `local-engine` row deletes of
//! src/capabilities/local-engine/install.ts). Paths follow
//! `OCTIPUS_MODELS_DIR` ([`EnginePaths::from_env`]).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, get, post};
use octipus_models::local_engine::manifest::this_platform_key;
use octipus_models::local_engine::{
    EnginePaths, EngineRow, EngineRows, EngineVariant, Installer, LOCAL_ENGINE_PROVIDER,
    LocalEngine, LocalEngineError, Sources, manifest, row_name,
};
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::notes::utf16_len;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

/// The model registry writes of the install (Node's `ModelRegistry`).
pub(crate) struct PgEngineRows {
    registry: ModelRegistry,
    db: PgPool,
}

/// `boundTo(row, 'embedding')`.
fn holds_embedding(row: &ModelConfigRow) -> bool {
    row.topics
        .as_ref()
        .is_some_and(|t| t.iter().any(|t| t == "embedding"))
        || row.topic_roles.get("embedding").is_some()
}

impl PgEngineRows {
    pub(crate) fn new(db: PgPool) -> Self {
        Self {
            registry: ModelRegistry::new(db.clone()),
            db,
        }
    }

    async fn register_row(&self, row: EngineRow) -> Result<bool, sqlx::Error> {
        if let Some(existing) = self.registry.get_model(&row.name).await? {
            let mut meta = existing.metadata.as_object().cloned().unwrap_or_default();
            if let Value::Object(m) = &row.metadata {
                meta.extend(m.clone());
            }
            sqlx::query(
                "UPDATE model_config SET metadata = $1::jsonb, updated_at = now() WHERE name = $2",
            )
            .bind(Value::Object(meta).to_string())
            .bind(&row.name)
            .execute(&self.db)
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO model_config (name, provider, model_id, supports_tools,
                   supports_streaming, supports_vision, metadata)
                 VALUES ($1, $2, $3, false, false, false, $4::jsonb)",
            )
            .bind(&row.name)
            .bind(row.provider)
            .bind(&row.model_id)
            .bind(row.metadata.to_string())
            .execute(&self.db)
            .await?;
        }
        self.registry
            .invalidate_node_cache(&row.name, &row.model_id)
            .await?;
        // Any row holding the lane, enabled or not.
        let rows = self.registry.get_all_models_include_disabled().await?;
        if let Some(holder) = rows.iter().find(|r| holds_embedding(r)) {
            return Ok(holder.name == row.name);
        }
        let mut roles = self
            .registry
            .get_model(&row.name)
            .await?
            .and_then(|r| r.topic_roles.as_object().cloned())
            .unwrap_or_default();
        roles.insert("embedding".into(), json!("primary"));
        sqlx::query(
            "UPDATE model_config SET topic_roles = $1::jsonb, updated_at = now() WHERE name = $2",
        )
        .bind(Value::Object(roles).to_string())
        .bind(&row.name)
        .execute(&self.db)
        .await?;
        self.registry
            .invalidate_node_cache(&row.name, &row.model_id)
            .await?;
        Ok(true)
    }

    async fn remove_rows(&self) -> Result<Vec<String>, sqlx::Error> {
        let mut removed = Vec::new();
        for row in self.registry.get_all_models_include_disabled().await? {
            if row.provider != LOCAL_ENGINE_PROVIDER {
                continue;
            }
            sqlx::query("DELETE FROM model_config WHERE name = $1")
                .bind(&row.name)
                .execute(&self.db)
                .await?;
            self.registry
                .invalidate_node_cache(&row.name, &row.model_id)
                .await?;
            removed.push(row.name);
        }
        Ok(removed)
    }
}

impl EngineRows for PgEngineRows {
    async fn register(&self, row: EngineRow) -> Result<bool, String> {
        self.register_row(row).await.map_err(|e| e.to_string())
    }

    async fn remove_all(&self) -> Result<Vec<String>, String> {
        self.remove_rows().await.map_err(|e| e.to_string())
    }
}

type Engine = (Arc<LocalEngine>, Arc<Installer<PgEngineRows>>);

static ENGINE: OnceLock<Engine> = OnceLock::new();
static SUPERVISOR: OnceLock<Arc<LocalEngine>> = OnceLock::new();

/// One process shared by embedding requests, health checks and the installer.
pub(crate) fn supervisor() -> Result<&'static Arc<LocalEngine>, Failure> {
    if let Some(engine) = SUPERVISOR.get() {
        return Ok(engine);
    }
    let paths = EnginePaths::from_env().map_err(Failure::internal)?;
    Ok(SUPERVISOR.get_or_init(|| LocalEngine::new(paths, Some(Duration::from_mins(30)))))
}

pub(crate) async fn stop() {
    if let Some(engine) = SUPERVISOR.get() {
        engine.stop().await;
    }
}

/// The process's engine supervisor and install job (Node's module state).
// ponytail: `localEngine.idleStopMinutes` read as its default 30; read the
// setting once a deployment changes it.
pub(crate) fn engine(db: &PgPool) -> Result<&'static Engine, Failure> {
    if let Some(e) = ENGINE.get() {
        return Ok(e);
    }
    let engine = Arc::clone(supervisor()?);
    let installer = Installer::new(
        Arc::clone(&engine),
        Arc::new(PgEngineRows::new(db.clone())),
        Sources::default(),
    );
    Ok(ENGINE.get_or_init(|| (engine, installer)))
}

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(s, b)| Reply::status(s, b))
}

/// The `local-engine` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("local-engine"),
    };
    vec![
        (r("GET", "/api/local-engine"), get(status)),
        (r("DELETE", "/api/local-engine"), delete(remove)),
        (r("POST", "/api/local-engine/install"), post(install)),
    ]
}

/// `GET /api/local-engine`.
pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let db = state.db()?;
    let (engine, installer) = engine(db)?;
    let embedding = ModelRegistry::new(db.clone())
        .get_model_for_topic("embedding")
        .await?;
    let m = manifest();
    let key = this_platform_key();
    let bin = engine.engine_binary_path();
    let models: Vec<Value> = m
        .models
        .iter()
        .map(|x| {
            json!({
                "id": x.id, "label": x.label, "sizeBytes": x.size, "dims": x.dims,
                "license": x.license, "default": x.id == m.default_model,
                "installed": engine.is_model_installed(x),
                "bound": embedding.as_ref().is_some_and(|e| e.name == row_name(x)),
            })
        })
        .collect();
    let gpu: Vec<&str> = if m
        .engine
        .gpu
        .vulkan
        .iter()
        .any(|(k, _)| Some(k.as_str()) == key.as_deref())
    {
        vec!["vulkan"]
    } else {
        vec![]
    };
    Ok(Reply::ok(json!({
        "platform": key,
        "engine": {
            "tag": m.engine.tag,
            "installed": bin.is_some_and(|b| b.exists()),
            "active": engine.paths().active_engine(),
            "gpu": gpu,
        },
        "models": models,
        "embeddingBound": embedding.map(|e| e.name),
        "process": engine.status(),
        "job": installer.job(),
    })))
}

/// `body: t.Optional(t.Object({ model?: maxLength 64, gpu?: 'cpu'|'vulkan' }))`.
fn install_body(body: &Bytes) -> Result<(Option<String>, Option<EngineVariant>), Failure> {
    let invalid = || Failure::Validation("body".into());
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok((None, None));
    }
    let b = super::notes::body_object(body)?;
    let model = match b.get("model") {
        None => None,
        Some(Value::String(s)) if utf16_len(s) <= 64 => Some(s.clone()),
        Some(_) => return Err(invalid()),
    };
    let gpu = match b.get("gpu").map(|v| v.as_str()) {
        None => None,
        Some(Some("cpu")) => Some(EngineVariant::Cpu),
        Some(Some("vulkan")) => Some(EngineVariant::Vulkan),
        Some(_) => return Err(invalid()),
    };
    Ok((model, gpu))
}

/// `POST /api/local-engine/install`: 202 `{ job }`.
pub(crate) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (model, gpu) = install_body(&body)?;
    let (_, installer) = engine(state.db()?)?;
    let owner = p.user.as_ref().map(|u| u.id.as_str()).unwrap_or_default();
    Ok(match installer.start(owner, model.as_deref(), None, gpu) {
        Ok(job) => Reply::status(StatusCode::ACCEPTED, json!({ "job": job })),
        Err(e) => {
            let status = if matches!(e, LocalEngineError::Busy(_)) {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            Reply::status(status, json!({ "error": e.to_string() }))
        }
    })
}

/// `DELETE /api/local-engine`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (_, installer) = engine(state.db()?)?;
    match installer.remove().await {
        Ok(removed) => Ok(Reply::ok(json!({ "ok": true, "removedRows": removed }))),
        Err(LocalEngineError::Busy(e)) => {
            Ok(Reply::status(StatusCode::CONFLICT, json!({ "error": e })))
        }
        Err(LocalEngineError::Invalid(e)) => Err(Failure::Internal(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_body_schema() {
        assert_eq!(install_body(&Bytes::new()).unwrap(), (None, None));
        assert_eq!(
            install_body(&Bytes::from_static(br#"{"model":"m","gpu":"vulkan"}"#)).unwrap(),
            (Some("m".into()), Some(EngineVariant::Vulkan))
        );
        assert!(install_body(&Bytes::from_static(br#"{"gpu":"cuda"}"#)).is_err());
        assert!(install_body(&Bytes::from_static(b"[]")).is_err());
        let long = format!(r#"{{"model":"{}"}}"#, "x".repeat(65));
        assert!(install_body(&Bytes::from(long)).is_err());
        assert!(octipus_models::local_engine::manifest::local_embedding_model(None).is_some());
    }
}
