//! `/api/me/models` (src/api/routes/me-models.ts over
//! src/services/personal-models.ts): the caller's own model rows, keys and
//! lane bindings. Bodies are checked against Node's zod schemas, with zod 4's
//! issue texts (`path: message; …`).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_agent::swarm::{canonical_topic, is_personal_bindable_topic};
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use octipus_tools::cli_agent::worker::cli_tool_for;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::vault::{Expiry, Owner};

/// `PERSONAL_MODEL_PROVIDERS`.
const PROVIDERS: [&str; 14] = [
    "anthropic",
    "openai",
    "deepseek",
    "gemini",
    "grok",
    "meta",
    "mistral",
    "moonshot",
    "openrouter",
    "zai",
    "custom-openai",
    "custom-anthropic",
    "custom-gemini",
    "cli",
];
const CUSTOM: [&str; 3] = ["custom-openai", "custom-anthropic", "custom-gemini"];
/// `PERSONAL_BINDABLE_TOPICS`: the text lanes.
const TOPICS: [&str; 4] = ["build", "everyday", "verify", "research"];
/// `PERSONAL_CLI_VENDORS`.
const CLI_VENDORS: [&str; 4] = ["anthropic", "openai", "google", "mistral"];
const DEFAULT_CONTEXT_WINDOW: i64 = 128_000;
const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 16_384;
const SLUG_MESSAGE: &str = "slug must be 1–40 characters of a-z, 0-9 and -";

fn slug_ok(s: &str) -> bool {
    (1..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// ── zod 4 ────────────────────────────────────────────────────────────────

/// zod's `parsedType` name.
fn zod_type(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

#[derive(Clone, Copy)]
enum Field {
    /// `z.string()` with `.trim()`, `.min`, `.max`, and the slug regex.
    Str {
        trim: bool,
        min: Option<usize>,
        max: usize,
        slug: bool,
    },
    Provider,
    Topics,
    Int {
        min: i64,
        max: i64,
    },
    Bool,
}

/// One zod object: its shape in order; `required` marks the non-optional keys.
struct Schema<'a>(&'a [(&'static str, Field, bool)]);

const CONTEXT_WINDOW: Field = Field::Int {
    min: 4_096,
    max: 2_000_000,
};
const MAX_TOKENS: Field = Field::Int {
    min: 256,
    max: 256_000,
};
const LABEL: Field = Field::Str {
    trim: true,
    min: None,
    max: 80,
    slug: false,
};
const ENDPOINT: Field = Field::Str {
    trim: true,
    min: None,
    max: 2048,
    slug: false,
};
const KEY: Field = Field::Str {
    trim: false,
    min: Some(1),
    max: 8192,
    slug: false,
};

/// `createPersonalModelSchema`.
const CREATE_FIELDS: &[(&str, Field, bool)] = &[
    (
        "slug",
        Field::Str {
            trim: false,
            min: None,
            max: usize::MAX,
            slug: true,
        },
        true,
    ),
    ("provider", Field::Provider, true),
    (
        "modelId",
        Field::Str {
            trim: true,
            min: Some(1),
            max: 200,
            slug: false,
        },
        true,
    ),
    ("label", LABEL, false),
    ("endpoint", ENDPOINT, false),
    ("topics", Field::Topics, false),
    ("contextWindow", CONTEXT_WINDOW, false),
    ("maxTokens", MAX_TOKENS, false),
];

fn parse_create(body: Option<&Value>) -> Result<Map<String, Value>, String> {
    let mut fields = CREATE_FIELDS.to_vec();
    // Keep the existing key requirement unless ChatGPT sign-in was explicitly chosen.
    let managed = body
        .and_then(|v| v.get("codexChatGpt"))
        .and_then(Value::as_bool)
        == Some(true);
    fields.insert(5, ("key", KEY, !managed));
    fields.push(("codexChatGpt", Field::Bool, false));
    parse(&Schema(&fields), body)
}

/// `updatePersonalModelSchema`.
const UPDATE: Schema<'static> = Schema(&[
    ("label", LABEL, false),
    ("endpoint", ENDPOINT, false),
    ("key", KEY, false),
    ("isEnabled", Field::Bool, false),
    ("topics", Field::Topics, false),
    ("contextWindow", CONTEXT_WINDOW, false),
    ("maxTokens", MAX_TOKENS, false),
]);

fn issue(issues: &mut Vec<String>, path: &str, msg: &str) {
    issues.push(format!("{path}: {msg}"));
}

/// `Number.MAX_SAFE_INTEGER`.
const SAFE: f64 = 9_007_199_254_740_991.0;

#[allow(clippy::too_many_lines)] // one arm per zod type, as the schemas
fn check_field(name: &str, f: Field, v: Option<&Value>, issues: &mut Vec<String>) -> Option<Value> {
    let type_err = |want: &str| format!("Invalid input: expected {want}, received {}", zod_type(v));
    match (f, v) {
        (
            Field::Str {
                trim,
                min,
                max,
                slug,
            },
            Some(Value::String(s)),
        ) => {
            let s = if trim { js::trim(s) } else { s.as_str() };
            let n = js::utf16_len(s);
            let before = issues.len();
            let mut push = |m: String| issues.push(format!("{name}: {m}"));
            if slug && !slug_ok(s) {
                push(SLUG_MESSAGE.into());
            }
            if min.is_some_and(|m| n < m) {
                push(format!(
                    "Too small: expected string to have >={} characters",
                    min.unwrap_or(0)
                ));
            }
            if n > max {
                push(format!(
                    "Too big: expected string to have <={max} characters"
                ));
            }
            (issues.len() == before).then(|| Value::from(s))
        }
        (Field::Str { .. }, _) => {
            issue(issues, name, &type_err("string"));
            None
        }
        (Field::Provider, Some(Value::String(s))) if PROVIDERS.contains(&s.as_str()) => {
            Some(Value::from(s.as_str()))
        }
        (Field::Provider, _) => {
            let opts: Vec<String> = PROVIDERS.iter().map(|p| format!("\"{p}\"")).collect();
            issue(
                issues,
                name,
                &format!("Invalid option: expected one of {}", opts.join("|")),
            );
            None
        }
        (Field::Bool, Some(Value::Bool(b))) => Some(Value::Bool(*b)),
        (Field::Bool, _) => {
            issue(issues, name, &type_err("boolean"));
            None
        }
        (Field::Topics, Some(Value::Array(a))) => {
            if a.len() > TOPICS.len() {
                issue(
                    issues,
                    name,
                    &format!("Too big: expected array to have <={} items", TOPICS.len()),
                );
                return None;
            }
            let before = issues.len();
            for (i, item) in a.iter().enumerate() {
                if !item.is_string() {
                    issues.push(format!(
                        "{name}.{i}: Invalid input: expected string, received {}",
                        zod_type(Some(item))
                    ));
                }
            }
            (issues.len() == before).then(|| Value::Array(a.clone()))
        }
        (Field::Topics, _) => {
            issue(issues, name, &type_err("array"));
            None
        }
        (Field::Int { min, max }, Some(Value::Number(n))) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.fract() != 0.0 {
                issue(issues, name, "Invalid input: expected int, received number");
                return None;
            }
            let before = issues.len();
            if x > SAFE {
                issue(
                    issues,
                    name,
                    "Too big: expected int to be <=9007199254740991",
                );
            } else if x < -SAFE {
                issue(
                    issues,
                    name,
                    "Too small: expected int to be >=-9007199254740991",
                );
            }
            #[allow(clippy::cast_precision_loss)] // small bounds
            if x < min as f64 {
                issue(
                    issues,
                    name,
                    &format!("Too small: expected number to be >={min}"),
                );
            }
            #[allow(clippy::cast_precision_loss)]
            if x > max as f64 {
                issue(
                    issues,
                    name,
                    &format!("Too big: expected number to be <={max}"),
                );
            }
            (issues.len() == before).then(|| js::number(x))
        }
        (Field::Int { .. }, _) => {
            issue(issues, name, &type_err("number"));
            None
        }
    }
}

/// `schema.safeParse(body)`: the parsed data (shape order, absent keys
/// left out), or the route's joined issue text.
fn parse(schema: &Schema, body: Option<&Value>) -> Result<Map<String, Value>, String> {
    let obj = match body {
        Some(Value::Object(o)) => o,
        other => {
            return Err(format!(
                "body: Invalid input: expected object, received {}",
                zod_type(other)
            ));
        }
    };
    let mut issues = Vec::new();
    let mut out = Map::new();
    for &(name, f, required) in schema.0 {
        match obj.get(name) {
            None if !required => {}
            v => {
                if let Some(parsed) = check_field(name, f, v, &mut issues) {
                    out.insert(name.into(), parsed);
                }
            }
        }
    }
    let unknown: Vec<String> = obj
        .keys()
        .filter(|k| !schema.0.iter().any(|(n, _, _)| n == k))
        .map(|k| format!("\"{k}\""))
        .collect();
    if !unknown.is_empty() {
        let s = if unknown.len() > 1 { "s" } else { "" };
        issues.push(format!("body: Unrecognized key{s}: {}", unknown.join(", ")));
    }
    if issues.is_empty() {
        Ok(out)
    } else {
        Err(issues.join("; "))
    }
}

// ── the service ──────────────────────────────────────────────────────────

/// `PersonalModelError`.
struct Refusal(StatusCode, String);

fn refuse<T>(status: u16, msg: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        msg.into(),
    ))
}

/// Errors of a step: a refusal, or Node's thrown error (500).
enum Stop {
    Refused(Refusal),
    Failed(Failure),
}

impl From<Refusal> for Stop {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

impl From<Failure> for Stop {
    fn from(e: Failure) -> Self {
        Self::Failed(e)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        Self::Failed(e.into())
    }
}

fn name_of(user: &str, slug: &str) -> String {
    format!("u/{user}/{slug}")
}

/// `checkModelId`.
fn check_model_id(provider: &str, model_id: &str) -> Result<(), Refusal> {
    if model_id.starts_with("u/") {
        return refuse(400, "A model id cannot start with \"u/\"");
    }
    if model_id.starts_with("ext/") {
        return refuse(
            400,
            "A model id cannot start with \"ext/\" (reserved for extension-registered models)",
        );
    }
    if provider == "openrouter" && !model_id.contains('/') {
        return refuse(
            400,
            format!("OpenRouter models need the \"provider/model\" form, got \"{model_id}\""),
        );
    }
    if provider == "cli" {
        let Some(tool) = cli_tool_for(model_id) else {
            return refuse(400, format!("Unknown CLI model \"{model_id}\""));
        };
        if let Err(refusal) = octipus_tools::cli_agent::args::assert_cli_space_mode(tool.adapter) {
            // `assertCliSpaceMode`'s text carries the refusal after "space: ".
            let reason = refusal
                .split_once("shared space: ")
                .map_or(refusal.as_str(), |(_, r)| r)
                .trim_end_matches(". Pick an API model or another CLI model.");
            return refuse(
                400,
                format!("{} cannot run on a personal token: {reason}", tool.name),
            );
        }
        if !CLI_VENDORS.contains(&tool.model_provider) {
            return refuse(400, format!("{} cannot run on a personal token", tool.name));
        }
    }
    Ok(())
}

/// `checkEndpoint`: the stored endpoint (`None` for a non-custom provider).
async fn check_endpoint(provider: &str, endpoint: Option<&str>) -> Result<Option<String>, Refusal> {
    let endpoint = endpoint.filter(|e| !e.is_empty());
    if !CUSTOM.contains(&provider) {
        if endpoint.is_some() {
            return refuse(
                400,
                format!(
                    "An endpoint can only be set for a custom provider ({})",
                    CUSTOM.join(", ")
                ),
            );
        }
        return Ok(None);
    }
    let Some(endpoint) = endpoint else {
        return refuse(400, "A custom provider needs an endpoint");
    };
    if !endpoint
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return refuse(
            400,
            "Endpoint refused: a personal endpoint must use https://",
        );
    }
    if let Err(reason) =
        octipus_models::ssrf::validate_external_url(endpoint, &octipus_models::ssrf::system_resolve)
            .await
    {
        return refuse(400, format!("Endpoint refused: {reason}"));
    }
    Ok(Some(endpoint.trim_end_matches('/').to_owned()))
}

/// Claude Code and its variants answer one-shot completions without native
/// tools (`toolLessArgs`); so does Muse Code.
fn tool_less(model_id: &str) -> bool {
    cli_tool_for(model_id).is_some_and(|t| t.adapter == "Claude Code" || t.name == "Muse Code")
}

/// `checkTopics`.
fn check_topics(
    topics: Option<&Value>,
    provider: &str,
    model_id: &str,
) -> Result<Vec<String>, Refusal> {
    let topics: Vec<&str> = topics
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if provider == "cli" && !topics.is_empty() && !tool_less(model_id) {
        let name = cli_tool_for(model_id).map_or(model_id, |t| t.name);
        return refuse(
            400,
            format!(
                "{name} cannot bind a lane: lanes also serve one-shot completions, which it cannot run without its own tools. Pick it with /model instead."
            ),
        );
    }
    let mut out: Vec<String> = Vec::new();
    for raw in topics {
        if !is_personal_bindable_topic(raw) {
            return refuse(
                400,
                format!(
                    "A personal model can bind only the text lanes ({}), not \"{raw}\"",
                    TOPICS.join(", ")
                ),
            );
        }
        let t = canonical_topic(raw).to_owned();
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(out)
}

fn check_limits(context_window: i64, max_tokens: i64) -> Result<(), Refusal> {
    if max_tokens > context_window {
        return refuse(400, "maxTokens must not exceed contextWindow");
    }
    Ok(())
}

async fn audit(db: &PgPool, user: &str, name: &str, details: Value) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'personal_model_changed'::audit_action, 'model', $2, $3::jsonb)",
    )
    .bind(user)
    .bind(name)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// `dropKey`: every active entry of the owner named `model-key:<name>`.
async fn drop_key(db: &PgPool, user: &str, name: &str) -> Result<(), Failure> {
    let ids: Vec<String> = sqlx::query_scalar(
        "UPDATE vault SET is_active = false, updated_at = now()
         WHERE user_id = $1 AND scope = 'user'::vault_scope AND name = $2 AND is_active
         RETURNING id::text",
    )
    .bind(user)
    .bind(format!("model-key:{name}"))
    .fetch_all(db)
    .await?;
    for id in ids {
        crate::routes::vault::audit(db, user, "credential_deleted", &id, None).await?;
    }
    Ok(())
}

/// `storeKey`: replace the key entry; returns its name (the row's `apiKeyRef`).
async fn store_key(
    state: &AppState,
    db: &PgPool,
    user: &str,
    name: &str,
    key: &str,
) -> Result<String, Failure> {
    drop_key(db, user, name).await?;
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let keys = native.vault_keys().await?;
    let reference = format!("model-key:{name}");
    crate::routes::vault::store(
        db,
        &keys,
        Owner {
            user,
            scope: "user",
            workspace: None,
        },
        &reference,
        key,
        "api_key",
        Some(&format!("Key for personal model {name}")),
        [None, None, None],
        Expiry::default(),
    )
    .await?
    .ok_or_else(|| Failure::internal(format!("A Login named {reference} already exists")))?;
    Ok(reference)
}

/// `listPersonalModels`.
async fn list_views(db: &PgPool, user: &str) -> Result<Vec<Value>, Failure> {
    let rows = ModelRegistry::new(db.clone())
        .get_personal_models(user)
        .await?;
    let bindings: Vec<(String, String)> = sqlx::query_as(
        "SELECT topic, model_name FROM user_model_bindings WHERE user_id = $1::uuid",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let prefix = format!("u/{user}/");
    Ok(rows
        .iter()
        .map(|r| {
            let mut topics: Vec<&str> = bindings
                .iter()
                .filter(|(_, m)| *m == r.name)
                .map(|(t, _)| t.as_str())
                .collect();
            topics.sort_unstable();
            let mut view = json!({
                "name": r.name,
                "slug": r.name.strip_prefix(&prefix).unwrap_or(&r.name),
                "provider": r.provider,
                "modelId": r.model_id,
                "label": r.metadata.get("description").cloned().unwrap_or(Value::Null),
                "endpoint": r.endpoint,
                "isEnabled": r.is_enabled,
                "hasKey": r.api_key_ref.as_deref().is_some_and(|k| !k.is_empty()),
                "contextWindow": r.context_window,
                "maxTokens": r.max_tokens,
                "topics": topics,
            });
            if r.api_key_ref.is_none()
                && r.metadata.get("codexChatGpt").and_then(Value::as_bool) == Some(true)
            {
                view["codexChatGpt"] = json!(true);
            }
            view
        })
        .collect())
}

async fn view(db: &PgPool, user: &str, name: &str) -> Result<Value, Failure> {
    list_views(db, user)
        .await?
        .into_iter()
        .find(|m| m["name"] == name)
        .ok_or_else(|| Failure::internal(format!("Personal model {name} vanished")))
}

/// `setBindings`.
async fn set_bindings(
    db: &PgPool,
    user: &str,
    name: &str,
    topics: &[String],
) -> Result<(), Failure> {
    sqlx::query("DELETE FROM user_model_bindings WHERE user_id = $1::uuid AND model_name = $2")
        .bind(user)
        .bind(name)
        .execute(db)
        .await?;
    for t in topics {
        sqlx::query(
            "INSERT INTO user_model_bindings (user_id, topic, model_name) VALUES ($1::uuid, $2, $3)
             ON CONFLICT (user_id, topic) DO UPDATE SET model_name = EXCLUDED.model_name, created_at = now()",
        )
        .bind(user)
        .bind(t)
        .bind(name)
        .execute(db)
        .await?;
    }
    Ok(())
}

fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_f64).map(|f| {
        #[allow(clippy::cast_possible_truncation)] // schema-checked integer
        let n = f as i64;
        n
    })
}

async fn check_codex_sign_in(
    state: &AppState,
    user: &str,
    provider: &str,
    model_id: &str,
    has_key: bool,
) -> Result<(), Stop> {
    if provider != "cli"
        || cli_tool_for(model_id).is_none_or(|t| t.adapter != "Codex CLI")
        || has_key
    {
        return Err(Refusal(
            StatusCode::BAD_REQUEST,
            "ChatGPT sign-in is only available for Codex without an API key".into(),
        )
        .into());
    }
    if !super::codex_login::ready(state, user).await {
        return Err(Refusal(
            StatusCode::CONFLICT,
            "Complete your personal Codex sign-in before adding the model".into(),
        )
        .into());
    }
    Ok(())
}

async fn create(state: &AppState, user: &str, input: &Map<String, Value>) -> Result<Value, Stop> {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let provider = s("provider").unwrap_or_default();
    let model_id = s("modelId").unwrap_or_default();
    let slug = s("slug").unwrap_or_default();
    check_model_id(provider, model_id)?;
    let endpoint = check_endpoint(provider, s("endpoint")).await?;
    let topics = check_topics(input.get("topics"), provider, model_id)?;
    let context_window = int(input.get("contextWindow"));
    let max_tokens = int(input.get("maxTokens"));
    if let Some(m) = max_tokens {
        check_limits(context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW), m)?;
    }
    let db = state.db()?;
    let name = name_of(user, slug);
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM model_config WHERE name = $1)")
            .bind(&name)
            .fetch_one(db)
            .await?;
    if taken {
        return Err(Refusal(
            StatusCode::CONFLICT,
            format!("You already have a model named \"{slug}\""),
        )
        .into());
    }
    let mut metadata = Map::new();
    if let Some(l) = s("label").filter(|l| !l.is_empty()) {
        metadata.insert("description".into(), l.into());
    }
    if CUSTOM.contains(&provider) {
        metadata.insert(
            "customProvider".into(),
            json!({ "auth": { "type": "bearer" } }),
        );
    }
    let key_ref = if input.get("codexChatGpt").and_then(Value::as_bool) == Some(true) {
        check_codex_sign_in(state, user, provider, model_id, input.contains_key("key")).await?;
        metadata.insert("codexChatGpt".into(), true.into());
        None
    } else {
        Some(store_key(state, db, user, &name, s("key").unwrap_or_default()).await?)
    };
    // Family inference only: no personal provider is Ollama.
    let detection = octipus_models::detect_inputs(
        &reqwest::Client::new(),
        provider,
        model_id,
        endpoint.as_deref(),
        None,
    )
    .await;
    if detection.is_some() {
        metadata.insert(
            "capabilitiesDetectedAt".into(),
            chrono::Utc::now()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .into(),
        );
    }
    let inputs = detection.map(|d| d.inputs);
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, api_key_ref, owner_user_id,
           supports_vision, supports_audio_input, metadata, context_window, max_tokens, default_max_tokens)
         VALUES ($1, $2, $3, $4, $5, $6::uuid, $7, $8, $9::jsonb, coalesce($10, 128000),
           coalesce($11, 16384), coalesce($12, 16384))",
    )
    .bind(&name)
    .bind(provider)
    .bind(model_id)
    .bind(&endpoint)
    .bind(&key_ref)
    .bind(user)
    .bind(inputs.as_ref().is_some_and(|i| i.image == Some(true)))
    .bind(inputs.as_ref().is_some_and(|i| i.audio == Some(true)))
    .bind(Value::Object(metadata).to_string())
    .bind(context_window.and_then(|c| i32::try_from(c).ok()))
    .bind(max_tokens.and_then(|m| i32::try_from(m).ok()))
    .bind(max_tokens.and_then(|m| i32::try_from(m.min(DEFAULT_MAX_OUTPUT_TOKENS)).ok()))
    .execute(db)
    .await?;
    ModelRegistry::new(db.clone())
        .invalidate_node_cache(&name, model_id)
        .await?;
    set_bindings(db, user, &name, &topics).await?;
    audit(
        db,
        user,
        &name,
        json!({ "change": "created", "provider": provider, "modelId": model_id, "topics": topics }),
    )
    .await?;
    Ok(view(db, user, &name).await?)
}

/// `ownRow`: `(name, provider, model_id, context_window, max_tokens, default_max_tokens, metadata)`.
type OwnRow = (
    String,
    String,
    String,
    i32,
    i32,
    Option<i32>,
    Option<String>,
);

async fn own_row(db: &PgPool, user: &str, slug: &str) -> Result<OwnRow, Stop> {
    if !slug_ok(slug) {
        return Err(Refusal(StatusCode::NOT_FOUND, "Model not found".into()).into());
    }
    let row: Option<OwnRow> = sqlx::query_as(
        "SELECT name, provider, model_id, context_window, max_tokens, default_max_tokens, metadata::text
         FROM model_config WHERE name = $1 AND owner_user_id = $2::uuid LIMIT 1",
    )
    .bind(name_of(user, slug))
    .bind(user)
    .fetch_optional(db)
    .await?;
    row.ok_or_else(|| Refusal(StatusCode::NOT_FOUND, "Model not found".into()).into())
}

async fn update(
    state: &AppState,
    user: &str,
    slug: &str,
    input: &Map<String, Value>,
) -> Result<Value, Stop> {
    let db = state.db()?;
    let (name, provider, model_id, cw, mt, dmt, meta) = own_row(db, user, slug).await?;
    let mut sets: Vec<(&str, Value)> = Vec::new();
    if let Some(e) = input.get("endpoint").and_then(Value::as_str) {
        sets.push((
            "endpoint",
            check_endpoint(&provider, Some(e))
                .await?
                .map_or(Value::Null, Value::from),
        ));
    }
    if let Some(l) = input.get("label").and_then(Value::as_str) {
        let mut m: Map<String, Value> = meta
            .as_deref()
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default();
        if l.is_empty() {
            // `description: undefined` drops the key in JSON.
            m = m.into_iter().filter(|(k, _)| k != "description").collect();
        } else {
            m.insert("description".into(), l.into());
        }
        sets.push(("metadata", Value::Object(m)));
    }
    if let Some(b) = input.get("isEnabled") {
        sets.push(("isEnabled", b.clone()));
    }
    let new_cw = int(input.get("contextWindow"));
    let new_mt = int(input.get("maxTokens"));
    if new_cw.is_some() || new_mt.is_some() {
        let context_window = new_cw.unwrap_or_else(|| i64::from(cw));
        let max_tokens = new_mt.unwrap_or_else(|| i64::from(mt));
        check_limits(context_window, max_tokens)?;
        if new_cw.is_some() {
            sets.push(("contextWindow", json!(context_window)));
        }
        if new_mt.is_some() {
            sets.push(("maxTokens", json!(max_tokens)));
            let d = dmt
                .map_or(DEFAULT_MAX_OUTPUT_TOKENS, i64::from)
                .min(max_tokens);
            sets.push(("defaultMaxTokens", json!(d)));
        }
    }
    let topics = match input.get("topics") {
        Some(t) => Some(check_topics(Some(t), &provider, &model_id)?),
        None => None,
    };
    if let Some(k) = input.get("key").and_then(Value::as_str) {
        let r = store_key(state, db, user, &name, k).await?;
        sets.push(("apiKeyRef", r.into()));
    }
    if !sets.is_empty() {
        let patch: Map<String, Value> = sets.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        sqlx::query(
            "UPDATE model_config SET
               endpoint = CASE WHEN $2::jsonb ? 'endpoint' THEN $2::jsonb->>'endpoint' ELSE endpoint END,
               metadata = CASE WHEN $2::jsonb ? 'metadata' THEN $2::jsonb->'metadata' ELSE metadata END,
               is_enabled = coalesce(($2::jsonb->>'isEnabled')::boolean, is_enabled),
               context_window = coalesce(($2::jsonb->>'contextWindow')::int, context_window),
               max_tokens = coalesce(($2::jsonb->>'maxTokens')::int, max_tokens),
               default_max_tokens = CASE WHEN $2::jsonb ? 'defaultMaxTokens'
                 THEN ($2::jsonb->>'defaultMaxTokens')::int ELSE default_max_tokens END,
               api_key_ref = coalesce($2::jsonb->>'apiKeyRef', api_key_ref),
               updated_at = now()
             WHERE name = $1",
        )
        .bind(&name)
        .bind(Value::Object(patch).to_string())
        .execute(db)
        .await?;
        ModelRegistry::new(db.clone())
            .invalidate_node_cache(&name, &model_id)
            .await?;
    }
    if let Some(t) = &topics {
        set_bindings(db, user, &name, t).await?;
    }
    let mut fields: Vec<&str> = input
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "key")
        .collect();
    if input
        .get("key")
        .and_then(Value::as_str)
        .is_some_and(|k| !k.is_empty())
    {
        fields.push("key");
    }
    audit(
        db,
        user,
        &name,
        json!({ "change": "updated", "fields": fields }),
    )
    .await?;
    Ok(view(db, user, &name).await?)
}

async fn remove(state: &AppState, user: &str, slug: &str) -> Result<(), Stop> {
    let db = state.db()?;
    let (name, ..) = own_row(db, user, slug).await?;
    let gone: Option<String> =
        sqlx::query_scalar("DELETE FROM model_config WHERE name = $1 RETURNING model_id")
            .bind(&name)
            .fetch_optional(db)
            .await?;
    if let Some(model_id) = gone {
        ModelRegistry::new(db.clone())
            .invalidate_node_cache(&name, &model_id)
            .await?;
    }
    drop_key(db, user, &name).await?;
    audit(db, user, &name, json!({ "change": "deleted" })).await?;
    Ok(())
}

// ── routes ───────────────────────────────────────────────────────────────

fn caller(p: &Principal) -> Result<&str, Reply> {
    p.user.as_ref().map(|u| u.id.as_str()).ok_or_else(|| {
        Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )
    })
}

/// `t.Any()`: an empty body is `undefined`.
fn any_body(bytes: &Bytes) -> Result<Option<Value>, Failure> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(bytes)
        .map(|v| Some(js::normalize(v)))
        .map_err(|_| Failure::Validation("body".into()))
}

fn bad(msg: &str) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": msg }))
}

fn finish(r: Result<Value, Stop>, ok: impl FnOnce(Value) -> Reply) -> Result<Reply, Failure> {
    match r {
        Ok(v) => Ok(ok(v)),
        Err(Stop::Refused(Refusal(s, m))) => Ok(Reply::status(s, json!({ "error": m }))),
        Err(Stop::Failed(f)) => Err(f),
    }
}

/// `GET /api/me/models`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    Ok(Reply::ok(json!({
        "models": list_views(state.db()?, user).await?,
        "providers": PROVIDERS,
        "topics": TOPICS,
    })))
}

/// `POST /api/me/models`.
pub(crate) async fn post(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let input = match parse_create(any_body(&body)?.as_ref()) {
        Ok(i) => i,
        Err(e) => return Ok(bad(&e)),
    };
    finish(create(&state, user, &input).await, |m| {
        Reply::status(StatusCode::CREATED, json!({ "model": m }))
    })
}

/// `PATCH /api/me/models/{slug}`.
pub(crate) async fn patch(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(slug): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let input = match parse(&UPDATE, any_body(&body)?.as_ref()) {
        Ok(i) => i,
        Err(e) => return Ok(bad(&e)),
    };
    finish(update(&state, user, &slug, &input).await, |m| {
        Reply::ok(json!({ "model": m }))
    })
}

/// `DELETE /api/me/models/{slug}`.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(slug): Path<String>,
) -> Result<Reply, Failure> {
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    finish(
        remove(&state, user, &slug).await.map(|()| Value::Null),
        |_| Reply::ok(json!({ "deleted": true })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issues(schema: &Schema, body: &Value) -> String {
        parse(schema, Some(body)).err().unwrap_or_default()
    }

    /// Texts recorded from zod 4.6.7 (`safeParse` of the same bodies).
    #[test]
    fn zod_messages_match_node() {
        assert_eq!(
            parse_create(None).unwrap_err(),
            "body: Invalid input: expected object, received undefined"
        );
        assert_eq!(
            parse_create(Some(&json!([]))).unwrap_err(),
            "body: Invalid input: expected object, received array"
        );
        let all = PROVIDERS
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(
            parse_create(Some(&json!({}))).unwrap_err(),
            format!(
                "slug: Invalid input: expected string, received undefined; provider: Invalid option: expected one of {all}; modelId: Invalid input: expected string, received undefined; key: Invalid input: expected string, received undefined"
            )
        );
        assert_eq!(
            parse_create(Some(
                &json!({"slug":"A","provider":"cli","modelId":"  ","key":"","extra":1,"other":2})
            ))
            .unwrap_err(),
            "slug: slug must be 1–40 characters of a-z, 0-9 and -; modelId: Too small: expected string to have >=1 characters; key: Too small: expected string to have >=1 characters; body: Unrecognized keys: \"extra\", \"other\""
        );
        assert_eq!(
            issues(
                &UPDATE,
                &json!({"topics":["a",1,"b","c","d"],"contextWindow":1.5,"label":null})
            ),
            "label: Invalid input: expected string, received null; topics: Too big: expected array to have <=4 items; contextWindow: Invalid input: expected int, received number"
        );
        assert_eq!(
            issues(
                &UPDATE,
                &json!({"topics":[null,{}],"maxTokens":1,"isEnabled":"x","z":0})
            ),
            "isEnabled: Invalid input: expected boolean, received string; topics.0: Invalid input: expected string, received null; topics.1: Invalid input: expected string, received object; maxTokens: Too small: expected number to be >=256; body: Unrecognized key: \"z\""
        );
        assert_eq!(
            issues(&UPDATE, &json!({"contextWindow": 1e20})),
            "contextWindow: Too big: expected int to be <=9007199254740991; contextWindow: Too big: expected number to be <=2000000"
        );
        let ok = parse_create(Some(
            &json!({"slug":"a-1","provider":"openai","modelId":" gpt ","key":"k"}),
        ))
        .unwrap();
        assert_eq!(ok["modelId"], "gpt");
    }

    #[test]
    fn cli_rows_follow_node() {
        assert!(check_model_id("cli", "cli/claude").is_ok());
        assert!(check_model_id("cli", "cli/codex").is_ok());
        let Err(Refusal(_, m)) = check_model_id("cli", "cli/vibe") else {
            panic!()
        };
        assert_eq!(
            m,
            "Mistral Vibe cannot run on a personal token: it has no mode in which its own tools stay behind Octipus's permission checks"
        );
        let Err(Refusal(_, m)) = check_model_id("cli", "cli/glm") else {
            panic!()
        };
        assert_eq!(m, "Claude Code (z.ai GLM) cannot run on a personal token");
        assert!(check_topics(Some(&json!(["build"])), "cli", "cli/codex").is_err());
        assert_eq!(
            check_topics(
                Some(&json!(["coding", "build", "chat"])),
                "cli",
                "cli/claude"
            )
            .ok(),
            Some(vec!["build".to_owned(), "everyday".to_owned()])
        );
    }
}
