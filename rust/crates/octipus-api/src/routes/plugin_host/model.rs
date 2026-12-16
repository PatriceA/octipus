//! `model:complete` of src/api/routes/plugin-host.ts and
//! src/plugins/packages/host-model.ts: one tool-less completion on the
//! user's `everyday` lane, behind a per-package bucket, the per-user daily
//! plugin token cap (`plugins.hostModelDailyTokens`) and the CLI-lane
//! refusal, billed as `plugin:<name>` like the side question's
//! [`KeyedProvider`] call.
//!
//! Not native yet (the call fails as Node's `run` answers a throw, owner N1
//! 67921d0e): a user with a spend budget (`checkSpend`'s period sums are
//! not ported), an approved CLI lane (`allowCliTools`), and a remote lane
//! for a call above protection level 1 (`withContentLevel`'s pseudonymized
//! or local-only routing).

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use octipus_agent::ChatModel;
use octipus_models::registry::{ModelRegistry, UsageCall};
use octipus_models::resolve::{Requester, SpaceRole, resolve_by_topic};
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::authz::{Authorized, Host, LIMITS, Out, not_native, run};
use super::now_ms;
use super::tasks::{body_of, invalid};
use super::validate as v;
use crate::agent_host::KeyedProvider;
use crate::pipeline::{Failure, Workspace};

/// `MODEL_CALLS_PER_MINUTE`.
const MODEL_CALLS_PER_MINUTE: f64 = 6.0;
/// `TOKEN_BUDGET_DEFAULTS.pluginDaily`.
const PLUGIN_DAILY_DEFAULT: f64 = 10_000_000.0;
/// `CLI_MODEL_REFUSAL`.
const CLI_MODEL_REFUSAL: &str = "The \"everyday\" lane runs on a CLI model, an agent with its own tools (shell, files) on the host. A plugin's model calls run there only when its manifest declares model.trustedInput and an admin approved model:cli-tools; otherwise bind an API or local model to the lane";

/// `pluginTokensToday`: today's (UTC) tokens of the user's plugin model calls
/// and plugin background runs, all packages together.
async fn tokens_today(db: &PgPool, user: &str) -> Result<i64, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(sum(c.input_tokens + c.output_tokens), 0)::int8 FROM cost_log c
          WHERE c.user_id = $1::uuid
            AND c.created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
            AND (c.request_type LIKE 'plugin:%' OR c.session_id IN
                 (SELECT s.id FROM sessions s WHERE s.user_id = $1::uuid AND s.channel_type = 'plugin-run'))",
    )
    .bind(user)
    .fetch_one(db)
    .await?)
}

/// `estimateTokens`: 1 token per 3 characters (UTF-16 units) in, plus the output allowed.
fn estimate_tokens(system: Option<&str>, prompt: &str, max_tokens: Option<f64>) -> f64 {
    let chars = system.map_or(0, |s| s.encode_utf16().count()) + prompt.encode_utf16().count();
    #[allow(clippy::cast_precision_loss)]
    let input = (chars as f64 / 3.0).ceil();
    input + max_tokens.unwrap_or(1200.0)
}

/// A number from the front's settings (`getConfig()`).
async fn setting(h: &Host, key: &str) -> Option<f64> {
    h.state
        .native
        .as_ref()?
        .settings()
        .current()
        .await?
        .service
        .get(key)
        .and_then(Value::as_f64)
}

async fn protection_on(h: &Host) -> bool {
    let Some(native) = h.state.native.as_ref() else {
        return false;
    };
    let listed = native
        .settings()
        .current()
        .await
        .map(|s| s.modules_enabled.clone())
        .unwrap_or_default();
    crate::routes::tool_registry::modules_on(&listed).contains("protection")
}

/// Whether a spend budget of the user could refuse the call (personal scopes).
async fn has_spend_budget(db: &PgPool, user: &str) -> Result<bool, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM spend_budgets WHERE user_id = $1::uuid
           AND scope_kind NOT IN ('space', 'space_member'))",
    )
    .bind(user)
    .fetch_one(db)
    .await?)
}

/// `pluginModelComplete`'s checks before the lane: the bucket, the daily
/// allowance, the spend budget. The refusal, or None.
async fn admit(
    host: &Host,
    auth: &Authorized,
    body: &Map<String, Value>,
) -> Result<Option<Out>, Failure> {
    let g = &auth.grant;
    if let Err(after) = LIMITS.check(
        &format!("plugin-host-model:{}:{}", g.plugin, g.user_id),
        MODEL_CALLS_PER_MINUTE,
        MODEL_CALLS_PER_MINUTE / 60.0,
        now_ms(),
    ) {
        let mut out = Out::refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "At most 6 model calls a minute per plugin",
            "rate_limited",
        );
        out.retry_after = Some(after);
        return Ok(Some(out));
    }
    let cap = setting(host, "plugins.hostModelDailyTokens")
        .await
        .unwrap_or(PLUGIN_DAILY_DEFAULT);
    if cap <= 0.0 {
        return Ok(Some(Out::refuse(
            StatusCode::FORBIDDEN,
            "Plugin model calls are turned off on this install (plugins.hostModelDailyTokens is 0)",
            "model_off",
        )));
    }
    let system = body.get("system").and_then(Value::as_str);
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let max_tokens = body.get("maxTokens").and_then(Value::as_f64);
    let used = tokens_today(&auth.db, &g.user_id).await?;
    #[allow(clippy::cast_precision_loss)]
    if used as f64 + estimate_tokens(system, prompt, max_tokens) > cap {
        let cap = octipus_models::js::number_to_string(cap);
        return Ok(Some(Out::refuse(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Today's plugin model allowance is used up ({used} of {cap} tokens); it resets at midnight UTC. An admin can change plugins.hostModelDailyTokens in Settings → System → Advanced configuration → Security"
            ),
            "token_cap",
        )));
    }
    if has_spend_budget(&auth.db, &g.user_id).await? {
        return Err(not_native("model.complete under a spend budget"));
    }
    Ok(None)
}

/// `pluginModelComplete`.
async fn complete(
    host: &Host,
    auth: &Authorized,
    body: &Map<String, Value>,
) -> Result<Out, Failure> {
    if let Some(refused) = admit(host, auth, body).await? {
        return Ok(refused);
    }
    let g = &auth.grant;
    let system = body.get("system").and_then(Value::as_str);
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let max_tokens = body.get("maxTokens").and_then(Value::as_f64);
    let space_role = match &auth.principal.workspace {
        Workspace::Shared { role, .. } => Some(SpaceRole::parse(role)),
        Workspace::Personal { .. } => None,
    };
    let who = Requester {
        user_id: Some(&g.user_id),
        in_space: space_role.is_some(),
        space_role: space_role.flatten(),
        sponsor: None,
    };
    let registry = ModelRegistry::new(auth.db.clone());
    let Some(row) = resolve_by_topic(&registry, &|_| false, who, "everyday", false, true).await?
    else {
        return Ok(Out::refuse(
            StatusCode::CONFLICT,
            "No model is bound to the \"everyday\" lane; bind one on the Topics page",
            "no_model",
        ));
    };
    if row.provider == "cli" {
        if !g.model_cli_tools {
            return Ok(Out::refuse(
                StatusCode::CONFLICT,
                CLI_MODEL_REFUSAL,
                "cli_model",
            ));
        }
        return Err(not_native("model.complete on an approved CLI lane"));
    }
    if g.read_level() > 1
        && !crate::routes::voice::speech::runs_locally(&row)
        && protection_on(host).await
    {
        return Err(not_native("model.complete above level 1 on a remote lane"));
    }
    let mut messages = vec![];
    if let Some(s) = system.filter(|s| !s.is_empty()) {
        messages.push(Message::system(s.to_owned()));
    }
    messages.push(Message::user(prompt.to_owned()));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let req = Request {
        model: row.model_id.clone(),
        messages,
        temperature: Some(
            body.get("temperature")
                .and_then(Value::as_f64)
                .unwrap_or(0.3),
        ),
        max_tokens: Some(max_tokens.map_or(1200, |m| m as u32)),
        session_id: g.session_id.clone(),
        user_id: Some(g.user_id.clone()),
        ..Request::default()
    };
    let done = KeyedProvider::new(&host.state, row.clone())
        .complete(&req)
        .await
        .map_err(|e| Failure::internal(format!("model.complete: {}", e.message)))?;
    log_usage(&registry, auth, &row, &done).await;
    let output = crate::pipeline::js_trim(&done.content).to_owned();
    Ok(Out::ok(json!({ "output": output, "model": row.name })).detail("model", row.name.clone()))
}

/// The call's `cost_log` row, tagged `plugin:<name>` (`recordProviderUsage`).
async fn log_usage(
    registry: &ModelRegistry,
    auth: &Authorized,
    row: &octipus_models::registry::ModelConfigRow,
    done: &octipus_models::Completion,
) {
    let u = &done.usage;
    let g = &auth.grant;
    let mut meta = Map::new();
    meta.insert("plugin".into(), json!(g.plugin));
    meta.insert("tool".into(), json!(g.tool));
    meta.insert("provider".into(), json!(row.provider));
    meta.insert("actualModel".into(), json!(done.model));
    meta.insert("requestId".into(), json!(done.request_id));
    meta.insert("reasoningTokens".into(), json!(u.reasoning_tokens));
    meta.insert("incomplete".into(), json!(false));
    meta.insert("unattributed".into(), json!(false));
    let logged = registry
        .log_usage_with_cost(
            &UsageCall {
                user_id: &g.user_id,
                model_name: &row.name,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                provider: Some(&row.provider),
                lookup_by_model_id: false,
            },
            octipus_models::UsageOptions {
                session_id: g.session_id.clone(),
                request_type: Some(format!("plugin:{}", g.plugin)),
                metadata: Some(meta),
                cached_input_tokens: u.cache_read_tokens,
                cache_creation_tokens: Some(u.cache_creation_tokens),
                reported_cost: u.reported_cost.map(|c| json!(c)),
                usage_available: Some(u.available),
                workspace_id: Some(auth.principal.workspace_id().to_owned()),
                funding: Some(octipus_models::Funding::Own),
                ..Default::default()
            },
        )
        .await;
    if let Err(err) = logged {
        tracing::error!(%err, "Usage persistence failed");
    }
}

/// `POST /plugin-host/model/complete`.
pub(crate) async fn model_complete(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::model_complete) else {
        return invalid();
    };
    let host = Host {
        state: std::sync::Arc::clone(&h.state),
        headers: h.headers.clone(),
        ip: h.ip.clone(),
    };
    run(
        &h,
        "model.complete",
        Some("model:complete"),
        false,
        |a| async move { complete(&host, &a, &b).await },
    )
    .await
}

#[cfg(test)]
mod unit {
    #[test]
    fn estimate_counts_utf16_units_and_the_output_allowance() {
        assert!((super::estimate_tokens(None, "abcd", None) - 1202.0).abs() < f64::EPSILON);
        assert!((super::estimate_tokens(Some("😀"), "a", Some(10.0)) - 11.0).abs() < f64::EPSILON);
    }
}
