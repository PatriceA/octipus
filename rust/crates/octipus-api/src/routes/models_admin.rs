//! The read side of the `models` tag (src/api/routes/models.ts over
//! src/services/model-service.ts): the model list and one model, `/v1/models`,
//! the CLI quota tracker, the provider catalog, install-job polling and the
//! organisation billing report (src/services/provider-billing.ts).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::js;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{provider_controls, supports_claude_structured_output};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{denied, query_value, signed_out};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notes::body_object;

/// `anthropicNativeMessagesEnabled(process.env.ANTHROPIC_NATIVE_MESSAGES)`.
pub(crate) fn anthropic_native() -> bool {
    std::env::var("ANTHROPIC_NATIVE_MESSAGES").map_or(true, |v| v != "0" && v != "false")
}

/// `providerControls(...)` as Node serialises it.
pub(crate) fn controls_json(provider: &str, model: &str, native: bool) -> Value {
    let c = provider_controls(provider, model, native);
    json!({
        "reasoning": c.reasoning,
        "thinkingBudget": c.thinking_budget,
        "strictTools": c.strict_tools,
        "cachePolicy": c.cache_policy,
        "cachedContent": c.cached_content,
    })
}

/// `PROVIDER_CAPABILITY_DEFAULTS` (src/models/capabilities.ts): multiturn,
/// media, audioInput, tools, streaming, systemRole, embeddings, structuredOutput.
fn provider_defaults(provider: &str) -> [bool; 8] {
    match provider {
        "ollama" => [true, false, false, true, true, true, true, false],
        "openai" | "mistral" => [true, true, false, true, true, true, true, true],
        "anthropic" | "openrouter" => [true, true, false, true, true, true, false, true],
        "gemini" => [true, true, true, true, true, false, false, true],
        "deepseek" | "moonshot" | "meta" => [true, false, false, true, true, true, false, true],
        "zai" => [true, false, false, true, true, true, true, true],
        "voyage" => [false, false, false, false, false, false, true, false],
        "cli" => [true, false, false, true, false, true, false, false],
        "litellm" => [true; 8],
        _ => [false; 8],
    }
}

const CAPABILITY_KEYS: [&str; 8] = [
    "multiturn",
    "media",
    "audioInput",
    "tools",
    "streaming",
    "systemRole",
    "embeddings",
    "structuredOutput",
];

/// `getCapabilitiesForModel(model)`.
pub(crate) fn capabilities(m: &ModelConfigRow) -> Value {
    let mut base: Map<String, Value> = CAPABILITY_KEYS
        .iter()
        .zip(provider_defaults(&m.provider))
        .map(|(k, v)| ((*k).to_owned(), Value::Bool(v)))
        .collect();
    // `{ ...providerDefaults, ...metaCapabilities }`: any key, any value.
    if let Some(meta) = m.metadata.get("capabilities").and_then(Value::as_object) {
        for (k, v) in meta {
            base.insert(k.clone(), v.clone());
        }
    }
    base.insert("tools".into(), m.supports_tools.into());
    base.insert("media".into(), m.supports_vision.into());
    base.insert("audioInput".into(), m.supports_audio_input.into());
    base.insert("streaming".into(), m.supports_streaming.into());
    if m.provider == "anthropic" {
        let s = js::truthy(&base["structuredOutput"])
            && supports_claude_structured_output(&m.model_id)
            && anthropic_native();
        // `a && b && c` keeps a falsy `a` as it was.
        if js::truthy(&base["structuredOutput"]) {
            base.insert("structuredOutput".into(), s.into());
        }
    }
    Value::Object(base)
}

/// `redactInstallRow`.
fn redacted(m: &ModelConfigRow, native: bool) -> Map<String, Value> {
    let v = json!({
        "id": m.id,
        "name": m.name,
        "provider": m.provider,
        "modelId": m.model_id,
        "contextWindow": m.context_window,
        "supportsVision": m.supports_vision,
        "supportsTools": m.supports_tools,
        "supportsStreaming": m.supports_streaming,
        "isEnabled": m.is_enabled,
        "isDefault": m.is_default,
        "providerControls": controls_json(&m.provider, &m.model_id, native),
    });
    v.as_object().cloned().unwrap_or_default()
}

fn listed(m: &ModelConfigRow, native: bool) -> Value {
    json!({
        "id": m.id,
        "name": m.name,
        "provider": m.provider,
        "modelId": m.model_id,
        "endpoint": m.endpoint,
        "apiKeyRef": m.api_key_ref,
        "maxTokens": m.max_tokens,
        "defaultMaxTokens": m.default_max_tokens,
        "contextWindow": m.context_window,
        "supportsVision": m.supports_vision,
        "supportsTools": m.supports_tools,
        "supportsStreaming": m.supports_streaming,
        "topics": m.topics,
        "priority": m.priority,
        "costPerInputToken": m.cost_per_input_token,
        "costPerOutputToken": m.cost_per_output_token,
        "isEnabled": m.is_enabled,
        "isDefault": m.is_default,
        "metadata": m.metadata,
        "providerControls": controls_json(&m.provider, &m.model_id, native),
    })
}

/// `GET /api/models` (`listModels`).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = signed_out(&p) {
        return Ok(r);
    }
    let Some(user) = &p.user else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let reg = ModelRegistry::new(state.db()?.clone());
    let rows = if user.is_admin {
        // ponytail: no extension rows exist natively yet (`listExtensionModels` is empty).
        let mut all = reg.get_all_models_include_disabled().await?;
        all.extend(reg.get_personal_models(&user.id).await?);
        all
    } else {
        reg.get_models_for_user(&user.id).await?
    };
    let native = anthropic_native();
    let models: Vec<Value> = rows
        .iter()
        .map(|m| {
            if user.is_admin || m.owner_user_id.as_deref() == Some(user.id.as_str()) {
                listed(m, native)
            } else {
                Value::Object(redacted(m, native))
            }
        })
        .collect();
    Ok(Reply::ok(json!({ "models": models })))
}

/// A whole row as Drizzle returns it (with `createdAt` / `updatedAt`).
pub(crate) async fn full_row(
    db: &PgPool,
    m: &ModelConfigRow,
) -> Result<Map<String, Value>, Failure> {
    let mut out = serde_json::to_value(m)
        .map_err(|e| Failure::internal(e.to_string()))?
        .as_object()
        .cloned()
        .unwrap_or_default();
    let stamps: Option<(String, String)> = sqlx::query_as(
        r#"SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
                  to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
           FROM model_config WHERE id::text = $1"#,
    )
    .bind(&m.id)
    .fetch_optional(db)
    .await?;
    if let Some((c, u)) = stamps {
        out.insert("createdAt".into(), c.into());
        out.insert("updatedAt".into(), u.into());
    }
    Ok(out)
}

/// `GET /api/models/{name}` (`getModelByName`).
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let db = state.db()?;
    let reg = ModelRegistry::new(db.clone());
    let model = if user.is_admin {
        reg.get_model_any_state(&name).await?
    } else {
        reg.get_model_visible_to(&name, &user.id).await?
    };
    let not_found = || Ok(Reply::ok(json!({ "error": "Model not found" })));
    let Some(m) = model else { return not_found() };
    let own = m.owner_user_id.as_deref() == Some(user.id.as_str());
    if (m.owner_user_id.is_some() && !own) || (!user.is_admin && !m.is_enabled) {
        return not_found();
    }
    let mut out = if !user.is_admin && !own {
        redacted(&m, anthropic_native())
    } else {
        full_row(db, &m).await?
    };
    out.insert("capabilities".into(), capabilities(&m));
    Ok(Reply::ok(Value::Object(out)))
}

fn oai_error(message: &str, kind: &str) -> Value {
    json!({ "error": { "message": message, "type": kind, "param": null, "code": null } })
}

/// `GET /v1/models` (src/api/routes/openai-compat.ts): the agent model and
/// the caller's enabled models.
pub(crate) async fn v1_models(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            oai_error("Authentication required", "authentication_error"),
        ));
    };
    let created = chrono::Utc::now().timestamp();
    let mut data = vec![
        json!({ "id": "octipus/agent", "object": "model", "created": created, "owned_by": "octipus" }),
    ];
    match ModelRegistry::new(state.db()?.clone())
        .get_models_for_user(&user.id)
        .await
    {
        Ok(rows) => data.extend(rows.iter().filter(|m| m.is_enabled).map(|m| {
            json!({ "id": m.name, "object": "model", "created": created, "owned_by": m.provider })
        })),
        Err(err) => {
            tracing::warn!(%err, "/v1/models: registry listing failed; returning the agent model only");
        }
    }
    Ok(Reply::ok(json!({ "object": "list", "data": data })))
}

// ── CLI quota tracker (src/models/quota-tracker.ts over the shared cache) ──

/// `getAllStatuses`' providers.
pub(crate) const CLI_QUOTA_PROVIDERS: [&str; 9] = [
    "claude-code",
    "antigravity",
    "copilot",
    "codex-cli",
    "mistral-vibe",
    "muse-code",
    "grok-build",
    "zai-cli",
    "moonshot-cli",
];

/// `QuotaTracker.getStatus(provider)`.
pub(crate) async fn quota_status(db: &PgPool, provider: &str) -> Result<Value, Failure> {
    let raw = octipus_db::kv::get(db, &format!("quota:{provider}")).await?;
    let Some(state) = raw.and_then(|r| serde_json::from_str::<Value>(&r).ok()) else {
        return Ok(json!({ "provider": provider, "hasQuota": true, "exhausted": false }));
    };
    let exhausted = state.get("exhausted").cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("provider".into(), provider.into());
    out.insert("hasQuota".into(), (!js::truthy(&exhausted)).into());
    if !exhausted.is_null() {
        out.insert("exhausted".into(), exhausted);
    }
    if let Some(r) = state.get("resetsAt").filter(|r| js::truthy(r)) {
        // `new Date(resetsAt)` serialised: ISO, or null for an invalid date.
        let iso = r
            .as_str()
            .and_then(js::date::parse)
            .and_then(js::date::iso_string);
        out.insert("resetsAt".into(), iso.map_or(Value::Null, Value::from));
    }
    if let Some(e) = state.get("lastError").filter(|e| !e.is_null()) {
        out.insert("lastError".into(), e.clone());
    }
    Ok(Value::Object(out))
}

/// The plan-usage windows the install's login last reported in a run
/// (`CliHost::record_plan_usage`), the tightest first. A window whose reset
/// has passed says nothing any more.
pub(super) async fn reported_usage(db: &PgPool, provider: &str) -> Result<Vec<Value>, Failure> {
    let raw = octipus_db::kv::get(db, &format!("usage:{provider}")).await?;
    let Some(Value::Object(windows)) = raw.and_then(|r| serde_json::from_str(&r).ok()) else {
        return Ok(Vec::new());
    };
    let now = chrono::Utc::now();
    let mut current: Vec<Value> = windows
        .into_iter()
        .map(|(_, w)| w)
        .filter(|w| {
            w["usedPercent"].is_number()
                && w["resetsAt"]
                    .as_str()
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                    .is_none_or(|at| at > now)
        })
        .collect();
    let used = |w: &Value| w["usedPercent"].as_f64().unwrap_or_default();
    current.sort_by(|a, b| used(b).total_cmp(&used(a)));
    Ok(current)
}

/// `getAllStatuses()`.
pub(crate) async fn quota_statuses(db: &PgPool) -> Result<Vec<Value>, Failure> {
    let mut out = Vec::with_capacity(CLI_QUOTA_PROVIDERS.len());
    for p in CLI_QUOTA_PROVIDERS {
        out.push(quota_status(db, p).await?);
    }
    Ok(out)
}

/// `GET /api/models/cli/quota`.
pub(crate) async fn cli_quota(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(
        json!({ "quotas": quota_statuses(state.db()?).await? }),
    ))
}

/// The UTC dates of `getUsageHistory`: `setDate(getDate() - i)` in the
/// server's local calendar, then the UTC date of that instant.
fn history_days(now: chrono::DateTime<chrono::Local>, days: f64) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0_u32;
    while f64::from(i) < days && i < 36_600 {
        let day = now
            .date_naive()
            .checked_sub_days(chrono::Days::new(u64::from(i)))
            .and_then(|d| {
                d.and_time(now.time())
                    .and_local_timezone(chrono::Local)
                    .earliest()
            })
            .unwrap_or(now);
        out.push(
            day.with_timezone(&chrono::Utc)
                .format("%Y-%m-%d")
                .to_string(),
        );
        i += 1;
    }
    out
}

/// `GET /api/models/cli/quota/{provider}/history?days` (default 7).
pub(crate) async fn cli_quota_history(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(provider): Path<String>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let days = match query_value(q.as_deref(), "days").filter(|d| !d.is_empty()) {
        None => 7.0,
        // `parseInt` NaN: the loop never runs.
        Some(d) => js::parse_int(&d).unwrap_or(f64::NAN),
    };
    let db = state.db()?;
    let mut history = Vec::new();
    for day in history_days(chrono::Local::now(), days) {
        let key = format!("quota:daily:{provider}:{day}");
        let stored = octipus_db::kv::get(db, &key)
            .await?
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
            .filter(js::truthy);
        history.push(stored.unwrap_or_else(
            || json!({ "inputTokens": 0, "outputTokens": 0, "requestCount": 0, "date": day }),
        ));
    }
    Ok(Reply::ok(
        json!({ "provider": provider, "history": history }),
    ))
}

/// `POST /api/models/cli/quota/{provider}/clear`.
pub(crate) async fn cli_quota_clear(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(provider): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    octipus_db::kv::delete(state.db()?, &format!("quota:{provider}")).await?;
    tracing::info!(provider, "Provider quota exhaustion cleared");
    Ok(Reply::ok(json!({ "success": true })))
}

// ── catalog ──

/// `PUT /api/models/providers/{provider}/catalog` `{ models: any[] }`.
pub(crate) async fn put_catalog(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(provider): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let Some(user) = &p.user else {
        return Ok(Reply::ok(Value::Null));
    };
    let b = body_object(&body)?;
    let Some(models) = b.get("models").filter(|m| m.is_array()).cloned() else {
        return Err(Failure::Validation("body".into()));
    };
    let ctx = crate::routes::settings::ctx(&state).await?;
    if let Err(e) = ctx
        .set(&format!("models.catalog.{provider}"), models, &user.id)
        .await?
    {
        // `svc.set` throws: Elysia's 500.
        return Err(Failure::internal(e));
    }
    Ok(Reply::ok(json!({ "success": true })))
}

// ── hwfit install jobs (src/capabilities/hwfit/install.ts) ──

/// The in-process install jobs (`getInstallJob`), keyed by job id; each
/// value is the job's JSON with its `ownerId`.
pub(crate) static INSTALL_JOBS: LazyLock<Mutex<HashMap<String, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `GET /api/models/install/{jobId}`: the owner's (or, for an admin, any) job.
pub(crate) async fn install_job(
    Extension(p): Extension<Principal>,
    Path(job_id): Path<String>,
) -> Reply {
    let Some(user) = &p.user else {
        return Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        );
    };
    let job = INSTALL_JOBS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&job_id)
        .cloned();
    match job {
        Some(j) if user.is_admin || j["ownerId"].as_str() == Some(user.id.as_str()) => Reply::ok(j),
        _ => Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Install job not found" }),
        ),
    }
}

// ── provider billing (src/services/provider-billing.ts) ──

struct BillingError(u16, String);

fn billing_err(status: u16, msg: impl Into<String>) -> BillingError {
    BillingError(status, msg.into())
}

/// `process.env[env] || vault.getByName('system', name)`.
async fn billing_key(
    state: &AppState,
    env: &str,
    vault_name: &str,
) -> Result<Option<String>, BillingError> {
    if let Some(k) = std::env::var(env).ok().filter(|k| !k.is_empty()) {
        return Ok(Some(k));
    }
    // A vault failure throws in Node: not a ProviderBillingError, so 502.
    let fail = |e: Failure| billing_err(502, format!("{e:?}"));
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| billing_err(502, "native route without a database"))?;
    let keys = native.vault_keys().await.map_err(fail)?;
    Ok(
        crate::routes::vault::get_by_name(&native.db, &keys, "system", vault_name)
            .await
            .map_err(fail)?
            .filter(|k| !k.is_empty()),
    )
}

#[allow(clippy::too_many_lines)] // `getProviderBillingReport`, kept whole
async fn billing_report(
    state: &AppState,
    provider: &str,
    start: &str,
    end: &str,
) -> Result<Value, BillingError> {
    let interval = || billing_err(400, "Choose a valid billing interval of at most 31 days.");
    let from = js::date::parse(start)
        .filter(|f| f.is_finite())
        .ok_or_else(interval)?;
    let to = js::date::parse(end)
        .filter(|t| t.is_finite())
        .ok_or_else(interval)?;
    if to <= from || to - from > 31.0 * 86_400_000.0 {
        return Err(interval());
    }
    let (env, vault_name) = if provider == "openai" {
        ("OPENAI_ADMIN_KEY", "openai_admin_key")
    } else {
        ("ANTHROPIC_ADMIN_KEY", "anthropic_admin_key")
    };
    let key = billing_key(state, env, vault_name).await?.ok_or_else(|| {
        billing_err(
            400,
            format!("Configure {env} or the {vault_name} system vault entry to read organization billing."),
        )
    })?;
    let from_iso = js::date::iso_string(from).unwrap_or_default();
    let to_iso = js::date::iso_string(to).unwrap_or_default();
    let base = if provider == "openai" {
        "https://api.openai.com/v1/organization/costs"
    } else {
        "https://api.anthropic.com/v1/organizations/cost_report"
    };
    let mut params: Vec<(&str, String)> = if provider == "openai" {
        #[allow(clippy::cast_possible_truncation)] // a finite date in seconds
        let secs = |ms: f64| ((ms / 1000.0).floor() as i64).to_string();
        vec![
            ("start_time", secs(from)),
            ("end_time", secs(to)),
            ("bucket_width", "1d".into()),
        ]
    } else {
        vec![
            ("starting_at", from_iso.clone()),
            ("ending_at", to_iso.clone()),
        ]
    };
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| billing_err(502, "Provider billing API request failed."))?;
    let mut buckets: Vec<Value> = Vec::new();
    let mut pages: HashSet<String> = HashSet::new();
    for _ in 0..50 {
        let mut req = http.get(base).query(&params);
        req = if provider == "openai" {
            req.header("authorization", format!("Bearer {key}"))
        } else {
            req.header("x-api-key", &key)
                .header("anthropic-version", "2023-06-01")
        };
        let res = req.send().await.map_err(|e| {
            if e.is_timeout() {
                billing_err(504, "Provider billing API request timed out.")
            } else {
                billing_err(502, "Provider billing API request failed.")
            }
        })?;
        let status = res.status();
        // `redirect: 'error'`: a 3xx is a fetch failure.
        if status.is_redirection() {
            return Err(billing_err(502, "Provider billing API request failed."));
        }
        if !status.is_success() {
            let code = status.as_u16();
            return Err(billing_err(
                if code == 504 { 504 } else { 502 },
                format!("Provider billing API returned HTTP {code}"),
            ));
        }
        let data: Value = res
            .json()
            .await
            .map_err(|_| billing_err(502, "Provider billing API returned invalid JSON."))?;
        let Some(rows) = data.get("data").and_then(Value::as_array) else {
            return Err(billing_err(502, "Unexpected provider billing response."));
        };
        buckets.extend(rows.iter().cloned());
        if !data.get("has_more").is_some_and(js::truthy) {
            return Ok(json!({
                "provider": provider, "start": from_iso, "end": to_iso, "scope": "organization",
                "amountUnit": if provider == "anthropic" { "USD cents (decimal strings)" } else { "amount.value in amount.currency" },
                "note": "Organization billing may include other applications and may be delayed. Compare matching scopes; do not assign this total to a session. Anthropic Priority Tier costs are excluded by its cost API.",
                "buckets": buckets,
            }));
        }
        let next = data.get("next_page").and_then(Value::as_str);
        let Some(next) = next.filter(|n| !pages.contains(*n)) else {
            return Err(billing_err(
                502,
                "Invalid billing pagination; no partial report returned.",
            ));
        };
        pages.insert(next.to_owned());
        params.retain(|(k, _)| *k != "page");
        params.push(("page", next.to_owned()));
    }
    Err(billing_err(
        502,
        "Billing report exceeded the page limit; narrow the interval.",
    ))
}

/// `GET /api/models/billing/report?provider&start&end` (admin).
pub(crate) async fn billing(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if !p.user.as_ref().is_some_and(|u| u.is_admin) {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required" }),
        ));
    }
    let q = q.as_deref();
    let provider = query_value(q, "provider").filter(|p| p == "openai" || p == "anthropic");
    let (Some(provider), Some(start), Some(end)) =
        (provider, query_value(q, "start"), query_value(q, "end"))
    else {
        return Err(Failure::Validation("query".into()));
    };
    match billing_report(&state, &provider, &start, &end).await {
        Ok(v) => Ok(Reply::ok(v)),
        Err(BillingError(status, msg)) => Ok(Reply::status(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            json!({ "error": msg }),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(provider: &str, model: &str) -> ModelConfigRow {
        ModelConfigRow {
            id: "i".into(),
            name: "n".into(),
            provider: provider.into(),
            model_id: model.into(),
            endpoint: None,
            api_key_ref: None,
            org_id: None,
            owner_user_id: None,
            max_tokens: 1,
            context_window: 1,
            supports_vision: false,
            supports_audio_input: false,
            supports_tools: true,
            supports_streaming: true,
            default_temperature: None,
            default_top_p: None,
            default_max_tokens: None,
            topics: None,
            priority: 0,
            topic_roles: json!({}),
            cost_per_input_token: 0.0,
            cost_per_output_token: 0.0,
            is_enabled: true,
            is_default: false,
            metadata: json!({"capabilities": {"embeddings": true, "extra": 1}}),
            from_workspace: false,
        }
    }

    #[test]
    fn capabilities_follow_node() {
        let c = capabilities(&row("gemini", "gemini-2.5-pro"));
        assert_eq!(
            c,
            json!({"multiturn":true,"media":false,"audioInput":false,"tools":true,"streaming":true,
                   "systemRole":false,"embeddings":true,"structuredOutput":true,"extra":1})
        );
        let c = capabilities(&row("anthropic", "claude-3-opus"));
        assert_eq!(c["structuredOutput"], false);
        assert_eq!(capabilities(&row("nope", "x"))["multiturn"], false);
    }

    #[test]
    fn history_days_count_and_nan() {
        let now = chrono::Local::now();
        assert_eq!(history_days(now, 3.0).len(), 3);
        assert!(history_days(now, f64::NAN).is_empty());
        assert!(history_days(now, -2.0).is_empty());
    }
}
