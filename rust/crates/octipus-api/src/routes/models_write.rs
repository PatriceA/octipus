//! Admin writes to install-scoped model rows.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_models::registry::{
    ModelRegistry, PLUGIN_PROVIDER, is_extension_model_name, is_plugin_model_name,
};
use octipus_tools::cli_agent::{args, worker::cli_tool_for};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};

use super::{EXTENSION_ROW_REFUSAL, PERSONAL_ROW_REFUSAL, admin};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notes::body_object;

const DEFAULT_OUTPUT: i32 = 16_384;
const STRINGS: [(&str, &str); 2] = [("endpoint", "endpoint"), ("apiKeyRef", "api_key_ref")];
const INTEGERS: [(&str, &str); 4] = [
    ("maxTokens", "max_tokens"),
    ("defaultMaxTokens", "default_max_tokens"),
    ("contextWindow", "context_window"),
    ("priority", "priority"),
];
const FLAGS: [(&str, &str); 5] = [
    ("supportsVision", "supports_vision"),
    ("supportsAudioInput", "supports_audio_input"),
    ("supportsTools", "supports_tools"),
    ("supportsStreaming", "supports_streaming"),
    ("isEnabled", "is_enabled"),
];
const COSTS: [(&str, &str); 2] = [
    ("costPerInputToken", "cost_per_input_token"),
    ("costPerOutputToken", "cost_per_output_token"),
];

fn error(status: StatusCode, message: impl Into<String>) -> Reply {
    Reply::status(status, json!({"error": message.into()}))
}

fn bad(message: impl Into<String>) -> Reply {
    error(StatusCode::BAD_REQUEST, message)
}

fn parse(bytes: &Bytes, create: bool) -> Result<Value, Failure> {
    let b = Value::Object(body_object(bytes)?);
    let invalid = || Failure::Validation("body".into());
    if create
        && ["name", "provider", "modelId"]
            .iter()
            .any(|k| !b[*k].is_string())
        || STRINGS
            .iter()
            .any(|(k, _)| b.get(*k).is_some_and(|v| !v.is_string()))
        || INTEGERS
            .iter()
            .chain(COSTS.iter())
            .any(|(k, _)| b.get(*k).is_some_and(|v| !v.is_number()))
        || FLAGS.iter().any(|(k, _)| {
            (!create || *k != "isEnabled") && b.get(*k).is_some_and(|v| !v.is_boolean())
        })
        || b["defaultMaxTokens"].as_f64().is_some_and(|n| n < 1.0)
    {
        return Err(invalid());
    }
    Ok(b)
}

fn integer(v: &Value) -> Option<i32> {
    let n = v.as_f64()?;
    if n.fract() != 0.0 || n < f64::from(i32::MIN) || n > f64::from(i32::MAX) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(n as i32)
}

fn validate_numbers(b: &Value, max: i32, default: Option<i32>) -> Result<(), Reply> {
    for (key, _) in COSTS {
        if b[key].as_f64().is_some_and(|n| n < 0.0) {
            return Err(bad(format!("{key} must be a finite nonnegative number.")));
        }
    }
    for (key, fallback) in [("maxTokens", Some(max)), ("defaultMaxTokens", default)] {
        if b.get(key).map_or(fallback, integer).is_none_or(|n| n < 1) {
            return Err(bad(format!("{key} must be a positive integer.")));
        }
    }
    if b.get("defaultMaxTokens").and_then(integer).or(default)
        > b.get("maxTokens").and_then(integer).or(Some(max))
    {
        return Err(bad("defaultMaxTokens must not exceed maxTokens."));
    }
    for key in ["priority", "contextWindow"] {
        if b.get(key).is_some_and(|v| integer(v).is_none()) {
            return Err(bad(format!("{key} must be an integer.")));
        }
    }
    Ok(())
}

fn validate_metadata(model_id: &str, metadata: &Value) -> Result<(), Reply> {
    let config = &metadata["cliAgent"];
    let invalid = || {
        bad(
            "Invalid CLI metadata: metadata and cliAgent must be objects; extraArgs must be an array of strings.",
        )
    };
    if (!metadata.is_null() && !metadata.is_object())
        || metadata.get("cliAgent").is_some_and(|v| !v.is_object())
    {
        return Err(invalid());
    }
    let extra = config
        .get("extraArgs")
        .map(|v| {
            v.as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or_else(invalid))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    if let Some(tool) = cli_tool_for(model_id) {
        if let Some(sign_in) = config.get("signIn")
            && (tool.adapter != "Antigravity" || sign_in != args::GOOGLE_CLOUD_SIGN_IN)
        {
            return Err(bad(
                "signIn can only be \"google-cloud\", on an Antigravity model. Leave it out for the CLI's own login or an API key.",
            ));
        }
        if let Some(extra) = extra {
            args::validate_scoped_extra_args(tool.adapter, &extra).map_err(bad)?;
        }
        if tool.adapter == "Muse Code"
            && config["permissionMode"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        {
            return Err(bad(
                "Muse Code runs with Octipus tools only, so a CLI permission mode does not apply: Octipus's tool permissions decide every call. Clear the permission mode on this model.",
            ));
        }
    }
    Ok(())
}

fn validate_provider_settings(
    provider: &str,
    model: &str,
    metadata: &Value,
    default_max: i32,
) -> Result<(), Reply> {
    let settings = &metadata["providerSettings"];
    if metadata.get("providerSettings").is_some() && !settings.is_object() {
        return Err(bad(
            "Invalid model metadata: providerSettings: Expected an object.",
        ));
    }
    let reasoning = settings["reasoningEffort"].as_str();
    let budget = integer(&settings["thinkingBudget"]);
    let cache = settings["cachePolicy"].as_str();
    let cached = settings["cachedContent"].as_str();
    for (field, valid) in [
        (
            "reasoningEffort",
            matches!(reasoning, Some("low" | "medium" | "high")),
        ),
        ("thinkingBudget", budget.is_some_and(|n| n >= 1024)),
        ("strictTools", settings["strictTools"].is_boolean()),
        (
            "cachePolicy",
            matches!(cache, Some("default" | "off" | "session")),
        ),
        (
            "cachedContent",
            cached
                .and_then(|s| s.strip_prefix("cachedContents/"))
                .is_some_and(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                }),
        ),
    ] {
        if settings.get(field).is_some() && !valid {
            return Err(bad(format!(
                "Invalid model metadata: providerSettings.{field}: Invalid value."
            )));
        }
    }
    if let Some(fields) = settings.as_object() {
        for field in fields.keys() {
            if !matches!(
                field.as_str(),
                "reasoningEffort"
                    | "thinkingBudget"
                    | "strictTools"
                    | "cachePolicy"
                    | "cachedContent"
            ) {
                return Err(bad(format!(
                    "Invalid model metadata: providerSettings: Unrecognized key: \"{field}\""
                )));
            }
        }
    }
    let controls = octipus_models::provider_controls(provider, model, admin::anthropic_native());
    for (invalid, message) in [
        (
            reasoning.is_some() && !controls.reasoning,
            "Reasoning effort is not supported for this provider/model.",
        ),
        (
            budget.is_some_and(|n| !controls.thinking_budget || n >= default_max),
            "Manual thinking budget must be supported by this model and smaller than its default output limit.",
        ),
        (
            budget.is_some() && reasoning.is_some(),
            "Choose adaptive reasoning effort or a manual thinking budget, not both.",
        ),
        (
            settings["strictTools"] == true && !controls.strict_tools,
            "Strict tools are not supported by this provider configuration.",
        ),
        (
            cached.is_some() && !controls.cached_content,
            "Cached content references require Gemini.",
        ),
        (
            cache.is_some_and(|s| s != "default") && !controls.cache_policy,
            "Cache hints are not configurable for this provider.",
        ),
    ] {
        if invalid {
            return Err(bad(message));
        }
    }
    Ok(())
}

fn validate_hosting(provider: &str, endpoint: Option<&str>, metadata: &Value) -> Result<(), Reply> {
    if metadata["dataPolicy"]["hosting"] != "local"
        || matches!(provider, "local-audio" | "local-engine")
    {
        return Ok(());
    }
    if matches!(provider, "cli" | "litellm") {
        let kind = if provider == "cli" {
            "CLI agent"
        } else {
            "LiteLLM proxy"
        };
        return Err(bad(format!(
            "A {kind} model cannot be marked as running locally: it forwards to another service."
        )));
    }
    if !endpoint.is_some_and(crate::routes::voice::speech::is_private_endpoint) {
        return Err(bad(
            "Only a model served on this machine or your own network can be marked as running locally: its endpoint must be localhost, a private address, or a .local/.lan host.",
        ));
    }
    Ok(())
}

async fn detect_capabilities(b: &Value, ollama: Option<&str>) -> (Value, bool, bool) {
    let provider = b["provider"].as_str().unwrap_or_default();
    let model_id = b["modelId"].as_str().unwrap_or_default();
    let endpoint = b["endpoint"].as_str();
    let detection = octipus_models::detect_inputs(
        &reqwest::Client::new(),
        provider,
        model_id,
        endpoint,
        ollama,
    )
    .await;
    let mut metadata = b["metadata"].as_object().cloned().unwrap_or_default();
    if detection.is_some() {
        metadata.insert(
            "capabilitiesDetectedAt".into(),
            chrono::Utc::now()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .into(),
        );
    }
    let input_flag = |key: &str, detected: Option<bool>| {
        b[key] == true || ((provider == "ollama" || b.get(key).is_none()) && detected == Some(true))
    };
    let flags = detection.map(|d| d.inputs);
    (
        Value::Object(metadata),
        input_flag("supportsVision", flags.as_ref().and_then(|d| d.image)),
        input_flag("supportsAudioInput", flags.as_ref().and_then(|d| d.audio)),
    )
}

pub(crate) async fn register(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut b = parse(&bytes, true)?;
    if !p.is_admin() {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    if b.get("ownerUserId").is_some() {
        return Ok(bad(
            "ownerUserId cannot be set here; personal models are added under /api/me/models",
        ));
    }
    if b.get("defaultMaxTokens").is_none()
        && b["maxTokens"]
            .as_f64()
            .is_some_and(|n| n < f64::from(DEFAULT_OUTPUT))
    {
        b["defaultMaxTokens"] = b["maxTokens"].clone();
    }
    let name = b["name"].as_str().unwrap_or_default();
    let provider = b["provider"].as_str().unwrap_or_default();
    let model_id = b["modelId"].as_str().unwrap_or_default();
    let endpoint = b["endpoint"].as_str();
    if name.starts_with("u/") {
        return Ok(bad(
            "Model names starting with \"u/\" are reserved for personal models",
        ));
    }
    if is_extension_model_name(name) || is_extension_model_name(model_id) {
        return Ok(bad(
            "Model names and ids starting with \"ext/\" are reserved for extension-registered models",
        ));
    }
    if provider == PLUGIN_PROVIDER || is_plugin_model_name(name) || is_plugin_model_name(model_id) {
        return Ok(bad(
            "Plugin models come from installed plugins: names and ids starting with \"plugin/\" and the provider \"plugin\" are reserved for them",
        ));
    }
    if provider == "openrouter" && !model_id.contains('/') {
        return Ok(bad(format!(
            "OpenRouter models require \"provider/model\" format (e.g., \"minimax/minimax-01\"), got \"{model_id}\""
        )));
    }
    if let Err(r) = validate_numbers(&b, DEFAULT_OUTPUT, Some(DEFAULT_OUTPUT))
        .and_then(|()| validate_metadata(model_id, &b["metadata"]))
        .and_then(|()| {
            validate_provider_settings(
                provider,
                model_id,
                &b["metadata"],
                integer(&b["defaultMaxTokens"]).unwrap_or(DEFAULT_OUTPUT),
            )
        })
        .and_then(|()| validate_hosting(provider, endpoint, &b["metadata"]))
    {
        return Ok(r);
    }
    let db = state.db()?;
    let registry = ModelRegistry::new(db.clone());
    let duplicate = || bad(format!("A model with name \"{name}\" already exists"));
    if registry.get_model_any_state(name).await?.is_some() {
        return Ok(duplicate());
    }
    let settings = crate::routes::settings::ctx(&state).await?;
    let ollama = settings.get("ollama.url").await?;
    let (meta, vision, audio) = detect_capabilities(&b, ollama.as_str()).await;
    let insert = sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, api_key_ref,
            max_tokens, default_max_tokens, context_window, priority, supports_vision, supports_audio_input,
            supports_tools, supports_streaming, cost_per_input_token, cost_per_output_token, metadata)
         VALUES ($1,$2,$3,$4,$5, coalesce($6,16384), coalesce($7,16384), coalesce($8,128000),
            coalesce($9,0), $10,$11, coalesce($12,true), coalesce($13,true), coalesce($14,0),
            coalesce($15,0), $16::jsonb) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name).bind(provider).bind(model_id).bind(endpoint).bind(b["apiKeyRef"].as_str())
    .bind(integer(&b["maxTokens"])).bind(integer(&b["defaultMaxTokens"]))
    .bind(integer(&b["contextWindow"])).bind(integer(&b["priority"]))
    .bind(vision).bind(audio)
    .bind(b["supportsTools"].as_bool()).bind(b["supportsStreaming"].as_bool())
    .bind(b["costPerInputToken"].as_f64()).bind(b["costPerOutputToken"].as_f64())
    .bind(meta.to_string())
    .execute(db).await;
    match insert {
        Ok(done) if done.rows_affected() == 0 => return Ok(duplicate()),
        Err(err) => return Ok(bad(format!("Failed to register model: {err}"))),
        Ok(_) => {}
    }
    row_reply(db, &registry, name, false).await
}

async fn row_reply(
    db: &sqlx::PgPool,
    registry: &ModelRegistry,
    name: &str,
    capabilities: bool,
) -> Result<Reply, Failure> {
    let Some(row) = registry.get_model_any_state(name).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "Model not found"));
    };
    if row.is_personal() {
        return Ok(error(StatusCode::FORBIDDEN, PERSONAL_ROW_REFUSAL));
    }
    let mut out = admin::full_row(db, &row).await?;
    if capabilities {
        out.insert("capabilities".into(), admin::capabilities(&row));
    }
    Ok(Reply::ok(Value::Object(out)))
}

fn update_query(name: &str, b: &Value) -> QueryBuilder<Postgres> {
    let mut q =
        QueryBuilder::<Postgres>::new("UPDATE model_config SET updated_at = clock_timestamp()");
    for (key, column) in STRINGS {
        if let Some(v) = b[key].as_str() {
            q.push(", ").push(column).push(" = ").push_bind(v);
        }
    }
    for (key, column) in INTEGERS {
        if let Some(v) = integer(&b[key]) {
            q.push(", ").push(column).push(" = ").push_bind(v);
        }
    }
    for (key, column) in FLAGS {
        if let Some(v) = b[key].as_bool() {
            q.push(", ").push(column).push(" = ").push_bind(v);
        }
    }
    for (key, column) in COSTS {
        if let Some(v) = b[key].as_f64() {
            q.push(", ").push(column).push(" = ").push_bind(v);
        }
    }
    if let Some(meta) = b.get("metadata") {
        q.push(", metadata = ")
            .push_bind(meta.to_string())
            .push("::jsonb");
    }
    q.push(" WHERE name = ").push_bind(name);
    q
}

pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = parse(&bytes, false)?;
    if !p.is_admin() {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    if is_extension_model_name(&name) {
        return Ok(error(StatusCode::FORBIDDEN, EXTENSION_ROW_REFUSAL));
    }
    let db = state.db()?;
    let mut tx = db.begin().await?;
    let Some((provider, model_id, endpoint, owner, max, default, meta)) = sqlx::query_as::<
        _,
        (
            String,
            String,
            Option<String>,
            Option<String>,
            i32,
            Option<i32>,
            Option<String>,
        ),
    >(
        "SELECT provider, model_id, endpoint, owner_user_id::text, max_tokens, default_max_tokens,
                metadata::text FROM model_config WHERE name = $1 FOR UPDATE",
    )
    .bind(&name)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(error(StatusCode::NOT_FOUND, "Model not found"));
    };
    if owner.is_some() {
        return Ok(error(StatusCode::FORBIDDEN, PERSONAL_ROW_REFUSAL));
    }
    if b.get("ownerUserId").is_some() {
        return Ok(bad("ownerUserId cannot be changed"));
    }
    // The manifest says the rest of a plugin's model.
    let own = [
        "isEnabled",
        "priority",
        "costPerInputToken",
        "costPerOutputToken",
    ];
    if provider == PLUGIN_PROVIDER
        && let Some(key) = b
            .as_object()
            .and_then(|o| o.keys().find(|k| !own.contains(&k.as_str())))
    {
        return Ok(error(
            StatusCode::FORBIDDEN,
            format!(
                "{key} of a plugin's model comes from its package; only isEnabled, priority and the costs can be set"
            ),
        ));
    }
    let existing = meta
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_default();
    let metadata = b.get("metadata").unwrap_or(&existing);
    if let Err(r) = validate_metadata(&model_id, metadata)
        .and_then(|()| validate_numbers(&b, max, default))
        .and_then(|()| {
            validate_provider_settings(
                &provider,
                &model_id,
                metadata,
                integer(&b["defaultMaxTokens"])
                    .or(default)
                    .unwrap_or(DEFAULT_OUTPUT),
            )
        })
    {
        return Ok(r);
    }
    if (b.get("metadata").is_some() || b.get("endpoint").is_some())
        && let Err(r) = validate_hosting(
            &provider,
            b["endpoint"].as_str().or(endpoint.as_deref()),
            metadata,
        )
    {
        return Ok(r);
    }
    let mut q = update_query(&name, &b);
    if let Err(err) = q.build().execute(&mut *tx).await {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "Failed to update model", "details": err.to_string()
            }),
        ));
    }
    tx.commit().await?;
    row_reply(db, &ModelRegistry::new(db.clone()), &name, true).await
}
