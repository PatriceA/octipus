//! `model:complete` of src/api/routes/plugin-host.ts and
//! src/plugins/packages/host-model.ts: one tool-less completion on the
//! user's `everyday` lane, behind a per-package bucket, the per-user daily
//! plugin token cap (`plugins.hostModelDailyTokens`) and the CLI-lane
//! refusal, billed as `plugin:<name>` like the side question's
//! [`KeyedProvider`] call.
//!
//! The user's spend budgets are checked as `checkSpend` checks them; a
//! protected call (the module on, level 3-4 carried) on a remote lane is
//! refused as `assertMayLeave` refuses it.
//!
//! An approved CLI lane (`allowCliTools`) runs the CLI's one-shot completion
//! ([`octipus_tools::cli_agent::complete`]) and the answer says `cliTools`. A remote
//! lane at level 2 (3 with `protection.remoteAtLevel3`) is served
//! pseudonymized (C6c, [`crate::agent_host::Cover`]) with the session's
//! mapping, and the answer is translated back.

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use octipus_agent::ChatModel;
use octipus_models::content::Content;
use octipus_models::registry::{ModelRegistry, UsageCall};
use octipus_models::resolve::{Requester, SpaceRole, resolve_by_topic};
use octipus_models::workspace::ResolveError;
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use octipus_tools::pseudonymize::Pseudonyms;

use super::authz::{Authorized, Host, LIMITS, Out, run};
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
pub(super) const CLI_MODEL_REFUSAL: &str = "The \"everyday\" lane runs on a CLI model, an agent with its own tools (shell, files) on the host. A plugin's model calls run there only when its manifest declares model.trustedInput and an admin approved model:cli-tools; otherwise bind an API or local model to the lane";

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

/// One budget `checkSpend` evaluates, with this period's spend.
type BudgetRow = (
    String,         // id
    String,         // scope_kind
    Option<String>, // scope_ref
    String,         // period
    String,         // limit_usd
    f64,            // warn_ratio
    bool,           // paused this period
    bool,           // warned this period
    f64,            // spent
    String,         // resetsAt
    Option<String>, // user_id (the notice's recipient)
    Option<String>, // group channel label
);

/// `checkSpend({ userId, workspaceId, sessionId, funding: 'own', spaceId: null })`:
/// the `SpendBudgetExceededError` message, or None. The user's own budgets
/// that cover the call (user, the workspace's), then the session's group
/// channel's. A budget at its limit is paused (once per period) and its
/// owner told; one past `warn_ratio` warns once per period.
// ponytail: spend is summed fresh per call where Node reuses a 30 s cache.
pub(crate) async fn check_spend(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
    session: Option<&str>,
) -> Result<Option<String>, Failure> {
    check_spend_for_role(db, user, workspace, session, None).await
}

#[allow(clippy::too_many_lines)] // checkSpend: pause, warn and their notices
pub(crate) async fn check_spend_for_role(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
    session: Option<&str>,
    role: Option<&str>,
) -> Result<Option<String>, Failure> {
    if !crate::pipeline::workspace::is_uuid(user) {
        return Ok(None);
    }
    let start = "CASE WHEN b.period = 'day' THEN date_trunc('day', now() AT TIME ZONE 'UTC')
                  ELSE date_trunc('month', now() AT TIME ZONE 'UTC') END";
    let rows: Vec<BudgetRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH b AS (SELECT b.*, {start} AS start_utc FROM spend_budgets b
            WHERE (b.user_id = $1::uuid AND (b.scope_kind = 'user'
                    OR (b.scope_kind = 'workspace' AND $2::text IS NOT NULL AND b.scope_ref = lower($2))
                    OR (b.scope_kind = 'role' AND b.scope_ref = $4::text)))
               OR (b.scope_kind = 'group_channel' AND $3::text IS NOT NULL
                   AND b.scope_ref = (SELECT s.group_channel_id::text FROM sessions s WHERE s.id::text = $3)))
         SELECT b.id::text, b.scope_kind, b.scope_ref, b.period, b.limit_usd::text, b.warn_ratio::float8,
           COALESCE(b.paused_at >= b.start_utc AT TIME ZONE 'UTC', false),
           COALESCE(b.warned_at >= b.start_utc AT TIME ZONE 'UTC', false),
           sp.total,
           to_char(b.start_utc + CASE WHEN b.period = 'day' THEN interval '1 day' ELSE interval '1 month' END,
             'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           b.user_id::text,
           (SELECT COALESCE(g.label, g.channel_id) FROM group_channels g WHERE g.id::text = b.scope_ref)
         FROM b, LATERAL (
           SELECT COALESCE(SUM(c.total_cost), 0)::float8 AS total
           FROM cost_log c
           LEFT JOIN agents a ON b.scope_kind IN ('workspace', 'role') AND a.id = c.agent_id
           LEFT JOIN sessions s ON b.scope_kind IN ('workspace', 'group_channel') AND s.id = c.session_id
           WHERE c.created_at >= b.start_utc AT TIME ZONE 'UTC'
             AND CASE b.scope_kind
               WHEN 'group_channel' THEN s.group_channel_id::text = b.scope_ref
                 AND b.scope_ref ~* '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$'
               ELSE c.user_id = b.user_id AND c.funding <> 'sponsor' AND CASE b.scope_kind
                 WHEN 'workspace' THEN COALESCE(a.workspace_id, s.workspace_id)::text = COALESCE(b.scope_ref, '')
                 WHEN 'role' THEN a.role = b.scope_ref
                 ELSE true END
             END
         ) sp
         ORDER BY b.scope_kind = 'group_channel', b.created_at, b.id"
    )))
    .bind(user)
    .bind(workspace)
    .bind(session.filter(|s| crate::pipeline::workspace::is_uuid(s)))
    .bind(role)
    .fetch_all(db)
    .await?;
    for (id, kind, scope_ref, period, limit, warn, paused, warned, spent, resets, owner, label) in
        rows
    {
        let limit = limit.parse::<f64>().unwrap_or(f64::NAN);
        let scope = if kind == "user" {
            "user".to_owned()
        } else {
            format!("{kind} {}", scope_ref.as_deref().unwrap_or("null"))
        };
        let exceeded = format!(
            "Spend budget exceeded for {scope} (per {period}): ${spent:.2}/${limit:.2}. Agents are paused until the period rolls over ({resets}). Ask an admin to raise the limit or clear the pause in Settings → System → Administration → Quotas & budgets (/admin/quotas; API: /api/admin/spend-budgets)."
        );
        if paused {
            return Ok(Some(exceeded));
        }
        let every = if period == "day" { "daily" } else { "monthly" };
        let r = scope_ref.as_deref().unwrap_or("null");
        let label = match kind.as_str() {
            "user" => format!("Your {every}"),
            "group_channel" => format!(
                "The group channel {}'s {every}",
                label.as_deref().unwrap_or(r)
            ),
            _ => format!("The {kind} \"{r}\" {every}"),
        };
        // `claim(field)`: one stamp per period, across processes.
        let claim = |column: &'static str| {
            let id = id.clone();
            async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE spend_budgets b SET {column} = now(), updated_at = now()
                      WHERE b.id = $1::uuid AND ({column} IS NULL OR {column} < {start} AT TIME ZONE 'UTC')"
                )))
                .bind(id)
                .execute(db)
                .await
                .map(|r| r.rows_affected() > 0)
            }
        };
        let notice = |kind_: &'static str, title: &'static str, body: String| {
            let owner = owner.clone();
            let meta = json!({ "budgetId": id, "scopeKind": kind, "scopeRef": scope_ref, "period": period, "spentUsd": spent, "limitUsd": limit });
            async move {
                let Some(to) = owner else {
                    tracing::warn!(
                        kind_,
                        "Spend budget notice has no recipient (no sponsor and no author)"
                    );
                    return Ok::<(), sqlx::Error>(());
                };
                // ponytail: stored only, as the host API's notify stores it;
                // live push and channel delivery come with NotificationService (N1).
                sqlx::query(
                    "INSERT INTO notifications (user_id, type, title, body, metadata)
                     VALUES ($1::uuid, $2, $3, $4, $5::jsonb)",
                )
                .bind(to)
                .bind(kind_)
                .bind(title)
                .bind(body)
                .bind(meta.to_string())
                .execute(db)
                .await
                .map(|_| ())
            }
        };
        if spent >= limit {
            if claim("paused_at").await? {
                tracing::warn!(
                    budget_id = id,
                    spent,
                    limit,
                    "Spend budget exhausted, pausing"
                );
                notice(
                    "spend_budget_paused",
                    "Spend budget reached — agents paused",
                    format!("{label} budget of ${limit:.2} is spent (${spent:.2})."),
                )
                .await?;
            }
            return Ok(Some(exceeded));
        }
        if spent >= limit * warn && !warned && claim("warned_at").await? {
            notice(
                "spend_budget_warning",
                "Spend budget almost reached",
                format!("{label} spend is ${spent:.2} of ${limit:.2}."),
            )
            .await?;
        }
    }
    Ok(None)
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
    let ws = Some(auth.principal.workspace_id());
    if let Some(message) = check_spend(&auth.db, &g.user_id, ws, g.session_id.as_deref()).await? {
        return Ok(Some(Out::refuse(
            StatusCode::TOO_MANY_REQUESTS,
            message,
            "spend_budget",
        )));
    }
    Ok(None)
}

/// `pluginModelComplete`.
#[allow(clippy::too_many_lines)] // the lane, protection, then the CLI or API call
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
    let (space_role, workspace) = match &auth.principal.workspace {
        Workspace::Shared { role, .. } => (Some(SpaceRole::parse(role)), None),
        Workspace::Personal { id } => (None, Some(id.as_str())),
    };
    let who = Requester {
        user_id: Some(&g.user_id),
        in_space: space_role.is_some(),
        space_role: space_role.flatten(),
        sponsor: None,
        workspace,
        role: None,
    };
    let registry = ModelRegistry::new(auth.db.clone());
    let found = match resolve_by_topic(&registry, &|_| false, who, "everyday", false, true).await {
        Ok(found) => found,
        Err(ResolveError::Workspace(why)) => {
            return Ok(Out::refuse(StatusCode::CONFLICT, &why, "no_model"));
        }
        Err(e) => return Err(Failure::internal(e.to_string())),
    };
    let Some(row) = found else {
        return Ok(Out::refuse(
            StatusCode::CONFLICT,
            "No model is bound to the \"everyday\" lane; bind one on the Topics page",
            "no_model",
        ));
    };
    if row.provider == "cli" && !g.model_cli_tools {
        return Ok(Out::refuse(
            StatusCode::CONFLICT,
            CLI_MODEL_REFUSAL,
            "cli_model",
        ));
    }
    // `pseudonymsFor`: level 2-3 leaves a remote lane pseudonymized.
    let mut pseudonyms = None;
    if protection_on(host).await && !crate::routes::voice::speech::runs_locally(&row) {
        // `carriedLevel`: what the package read, or the session holds.
        let cover = crate::agent_host::Cover::at(
            &host.state,
            &auth.db,
            &row,
            &g.content(),
            Some(&g.user_id),
        )
        .await;
        let cover = match cover {
            Ok(Some(cover)) => {
                let texts: Vec<&str> = system.into_iter().chain([prompt]).collect();
                cover
                    .read(&host.state, &texts)
                    .await
                    .map(|()| Some(cover.names))
            }
            other => other.map(|_| None),
        };
        match cover {
            Ok(names) => pseudonyms = names,
            Err(why) => {
                let mut out = Out::refuse(StatusCode::CONFLICT, why, "protection_level");
                // `details.model` was set before the call: it comes first.
                let code = out.details.remove("code");
                out = out.detail("model", row.name.clone());
                out.details.extend(code.map(|c| ("code".to_owned(), c)));
                return Ok(out);
            }
        }
    }
    let out = |t: &str| {
        pseudonyms
            .as_ref()
            .map_or_else(|| t.to_owned(), |p| lock(p).pseudonymize(t))
    };
    let mut messages = vec![];
    if let Some(s) = system.filter(|s| !s.is_empty()) {
        messages.push(Message::system(out(s)));
    }
    messages.push(Message::user(out(prompt)));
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
    let cli = row.provider == "cli";
    let done = if cli {
        cli_complete(
            host,
            &row,
            &g.user_id,
            system.map(out).as_deref(),
            &out(prompt),
        )
        .await?
    } else {
        // What the package read is covered above, the session's own content
        // once more by the request's session.
        KeyedProvider::new(&host.state, row.clone(), Content::unprotected())
            .complete(&req)
            .await
            .map_err(|e| Failure::internal(format!("model.complete: {}", e.message)))?
    };
    log_usage(&registry, auth, &row, &done, cli).await;
    let content = pseudonyms
        .as_ref()
        .map_or_else(|| done.content.clone(), |p| lock(p).restore(&done.content));
    let output = crate::pipeline::js_trim(&content).to_owned();
    if cli {
        return Ok(
            Out::ok(json!({ "output": output, "model": row.name, "cliTools": true }))
                .detail("model", row.name.clone())
                .detail("cliTools", true),
        );
    }
    Ok(Out::ok(json!({ "output": output, "model": row.name })).detail("model", row.name.clone()))
}

/// An approved CLI lane (`allowCliTools` with `plugin:<name>`): the CLI's
/// one-shot completion ([`octipus_tools::cli_agent::complete`]), tool-less
/// where the CLI can be, else in a fresh empty directory.
async fn cli_complete(
    host: &Host,
    row: &octipus_models::registry::ModelConfigRow,
    user: &str,
    system: Option<&str>,
    prompt: &str,
) -> Result<octipus_models::Completion, Failure> {
    use octipus_tools::cli_agent::{complete as one_shot, worker::cli_tool_for};
    let Some(tool) = cli_tool_for(&row.model_id) else {
        return Err(Failure::internal(format!(
            "model.complete: No CLI tool found for model \"{}\"",
            row.model_id
        )));
    };
    let owner = crate::cli_host::credential_owner(&host.state, row, Some(user))
        .await
        .map_err(|e| Failure::internal(format!("model.complete: {e}")))?;
    let ctx = crate::routes::settings::ctx(&host.state).await?;
    let Some(binary) = crate::routes::onboarding::summary::cli_binary(&ctx, tool.name).await else {
        return Err(Failure::internal(format!(
            "model.complete: CLI tool \"{}\" is not installed on this system",
            tool.name
        )));
    };
    let process: Vec<(String, String)> = std::env::vars().collect();
    let tmp = std::env::temp_dir();
    let settings = row
        .metadata
        .get("cliAgent")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let provider_env = crate::cli_host::provider_env(&host.state, tool, &settings)
        .await
        .map_err(|e| Failure::internal(format!("model.complete: {e}")))?;
    let started = std::time::Instant::now();
    let answer = one_shot::complete(one_shot::OneShot {
        tool,
        binary: &binary,
        prompt: one_shot::build_prompt(system, prompt),
        allow_cli_tools: true,
        inherit_api_keys: row
            .metadata
            .pointer("/cliAgent/inheritApiKeys")
            .and_then(Value::as_bool)
            == Some(true),
        owner: owner.as_ref(),
        provider_env,
        process_env: &process,
        tmp_dir: &tmp,
        workspace_root: &crate::agent_host::install_root(
            &crate::agent_host::AgentSettings::read(&host.state)
                .await
                .root,
        ),
        timeout: one_shot::COMPLETION_TIMEOUT,
    })
    .await
    .map_err(|e| Failure::internal(format!("model.complete: {e}")))?;
    Ok(octipus_models::Completion {
        content: answer.content,
        tool_calls: vec![],
        finish_reason: "stop".into(),
        usage: octipus_models::Usage {
            input_tokens: answer.input_tokens,
            output_tokens: answer.output_tokens,
            total_tokens: answer.input_tokens + answer.output_tokens,
            available: answer.usage_available,
            ..Default::default()
        },
        model: answer.model.into(),
        request_id: None,
        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        reasoning_content: None,
        provider_raw: None,
    })
}

/// One session's pseudonym mapping, also after a panic elsewhere.
fn lock(p: &std::sync::Mutex<Pseudonyms>) -> std::sync::MutexGuard<'_, Pseudonyms> {
    p.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The call's `cost_log` row, tagged `plugin:<name>` (`recordProviderUsage`).
async fn log_usage(
    registry: &ModelRegistry,
    auth: &Authorized,
    row: &octipus_models::registry::ModelConfigRow,
    done: &octipus_models::Completion,
    cli: bool,
) {
    let u = &done.usage;
    let g = &auth.grant;
    let mut meta = Map::new();
    meta.insert("plugin".into(), json!(g.plugin));
    meta.insert("tool".into(), json!(g.tool));
    if cli {
        meta.insert("cliTools".into(), json!(true));
    }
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
