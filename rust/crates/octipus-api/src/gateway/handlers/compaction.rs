//! The summary model of session compaction (`compactionModel` in
//! src/core/agent/session-compaction.ts): the default registry row, or the
//! first local row that serves text while the session holds content at the
//! protection level that stays local (`localRowInstead(…, 'text',
//! PSEUDONYMIZED)`), with its provider.

use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use octipus_agent::session_compaction::{SessionCompactor, SummaryModel, SummaryModels};
use octipus_models::content::Content;
use octipus_models::registry::ModelConfigRow;
use octipus_models::registry::PLUGIN_PROVIDER;
use serde_json::Value;

use crate::AppState;
use crate::protection_policy as policy;
use crate::routes::voice::speech::Speech;

/// [`SummaryModels`] over the front's registry, vault and settings.
pub(crate) struct Models(pub(crate) Weak<AppState>);

/// The session compactor of the front.
pub(crate) fn compactor(state: &Arc<AppState>, db: sqlx::PgPool) -> SessionCompactor {
    SessionCompactor::new(db, Arc::new(Models(Arc::downgrade(state))))
}

pub(crate) use octipus_models::resolve::serves_text;

/// `serves(row, 'tools')`: a text row that calls tools and is no reasoner.
pub(crate) fn serves_tools(row: &ModelConfigRow) -> bool {
    serves_text(row)
        && row.supports_tools
        && !row.model_id.contains("reasoner")
        && !row.model_id.contains("thinking")
}

/// `localRowInstead(row, sessionId, tools ? 'tools' : 'text', …, PSEUDONYMIZED)`.
pub(crate) async fn local_row_instead(
    state: &AppState,
    sp: &Speech<'_>,
    row: ModelConfigRow,
    session_id: &str,
    tools: bool,
    user: Option<&str>,
) -> Result<ModelConfigRow, String> {
    local_row_for(
        state,
        sp,
        row,
        &Content::of_session(session_id),
        tools,
        user,
    )
    .await
}

/// `row`, or the local model that reads `content` instead when its level keeps
/// it from `row`.
///
/// # Errors
/// The refusal when no local model can, or the settings cannot be read.
pub(crate) async fn local_row_for(
    state: &AppState,
    sp: &Speech<'_>,
    row: ModelConfigRow,
    content: &Content,
    tools: bool,
    user: Option<&str>,
) -> Result<ModelConfigRow, String> {
    let settings = crate::routes::settings::ctx(state)
        .await
        .map_err(|e| e.to_string())?;
    let modules = settings
        .get("modules.enabled")
        .await
        .map_err(|e| e.to_string())?;
    if !modules
        .as_array()
        .is_some_and(|m| m.iter().any(|v| v.as_str() == Some(policy::MODULE)))
    {
        return Ok(row);
    }
    let level = policy::level_of(sp.db, content).await;
    let policy = policy::Policy::load(state).await?;
    if level < policy.local_from(&row) {
        return Ok(row);
    }
    // Only models the caller may use: the install's where they are for them,
    // and their own.
    let rows = policy::local_rows(&sp.registry, user).await?;
    if let Some(local) = policy.choose(&rows, tools) {
        tracing::info!(session_id = content.session(), level, from = %row.name, to = %local.name, "A local model answers instead: the content is protected");
        return Ok(local.clone());
    }
    let mut why =
        policy::missing(&policy, &rows).unwrap_or_else(|| "no local model is set up".into());
    if row.provider == PLUGIN_PROVIDER {
        // Its package's limit, not the local-only level, may be what stops it.
        why = format!(
            "{} is a plugin model, which receives at most level {}, and {why}",
            row.name,
            policy.local_from(&row) - 1
        );
    }
    Err(policy::refusal_for(content, level, &why))
}

impl SummaryModels for Models {
    fn summary_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>> {
        Box::pin(async move {
            let state = self.0.upgrade().ok_or("front shut down")?;
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let default = sp
                .registry
                .get_default_model()
                .await
                .map_err(|e| e.to_string())?
                .ok_or("No model configured for session compaction")?;
            let row = local_row_instead(&state, &sp, default, session_id, false, None).await?;
            // Through the keyed provider: a CLI row summarises too.
            let model = crate::agent_host::KeyedProvider::new(
                &state,
                row.clone(),
                Content::of_session(session_id),
            );
            Ok(SummaryModel::of(row, model))
        })
    }

    fn compact_cli<'a>(
        &'a self,
        session_id: &'a str,
        requester: &'a str,
        instructions: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let state = self.0.upgrade().ok_or("front shut down")?;
            compact_cli(&state, session_id, requester, instructions).await
        })
    }
}

/// `compactCliConversation`, called under the conversation lock. Never
/// replaces or clears a vendor id. The pass runs on the row the vendor
/// conversation ran on (an install row, or the requester's own personal one),
/// never on another member's subscription.
#[allow(clippy::too_many_lines)] // one pass, in Node's order
async fn compact_cli(
    state: &Arc<AppState>,
    session_id: &str,
    requester: &str,
    instructions: &str,
) -> Result<String, String> {
    use octipus_tools::cli_agent::{
        compaction as vendor,
        worker::{CredentialOwner, cli_env_for, cli_tool_for, discover_codex_mcp_servers},
    };
    let db = state.db().map_err(|e| e.to_string())?.clone();
    let (user, workspace, context): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, context::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(session_id)
    .fetch_one(&db)
    .await
    .map_err(|e| e.to_string())?;
    let context: Value = context
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    // `rootCliConversation`: the latest root agent's own vendor conversation.
    let generation = octipus_tools::cli_agent::session_store::session_generation(&context);
    let cleared = context["clearedAt"].as_str().filter(|c| !c.is_empty());
    let latest: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM agents
          WHERE session_id = $1::uuid AND user_id = $2 AND parent_agent_id IS NULL
            AND coalesce(metadata->>'companionBriefing', 'false') <> 'true'
            AND (metadata->>'root' = 'true'
                 OR (NOT (coalesce(metadata, '{}'::jsonb) ? 'root') AND role IN ('general', 'orchestrator')))
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(&user)
    .fetch_optional(&db)
    .await
    .map_err(|e| e.to_string())?;
    let (key, record) = context["cliSessions"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| !k.contains("::"))
        .filter(|(_, r)| r["generation"].as_str() == Some(generation.as_str()))
        .filter(|(_, r)| cleared.is_none_or(|c| r["lastUsedAt"].as_str().is_some_and(|u| u > c)))
        .find(|(_, r)| latest.is_some() && r["ownerAgentId"].as_str() == latest.as_deref())
        .ok_or("CLI session has no owning agent; cannot safely resolve its provider.")?;
    let adapter = key.split("@@").next().unwrap_or_default();
    let owner_agent = latest.unwrap_or_default();
    let model_id: Option<String> = sqlx::query_scalar(
        "SELECT model FROM agents WHERE id = $1 AND session_id = $2::uuid AND user_id = $3",
    )
    .bind(&owner_agent)
    .bind(session_id)
    .bind(&user)
    .fetch_optional(&db)
    .await
    .map_err(|e| e.to_string())?;
    let model_id = model_id.ok_or("CLI session owner is unavailable.")?;
    let tool = cli_tool_for(&model_id)
        .filter(|t| t.adapter == adapter)
        .ok_or("CLI session adapter no longer matches its model.")?;
    // The row the vendor session ran on: its credentials own the conversation.
    let registry = octipus_models::registry::ModelRegistry::new(db.clone());
    let named = match record["modelName"].as_str() {
        Some(n) => registry
            .get_model_any_state(n)
            .await
            .map_err(|e| e.to_string())?,
        None => None,
    };
    let row = match named {
        Some(r) => Some(r),
        None => registry
            .get_model_by_model_id(&model_id, Some(&user))
            .await
            .map_err(|e| e.to_string())?,
    }
    .filter(|r| r.provider == "cli");
    if row
        .as_ref()
        .and_then(|r| r.owner_user_id.as_deref())
        .is_some_and(|o| o != requester)
    {
        return Err("This CLI conversation runs on another member's personal model; only they can compact it.".into());
    }
    let owner: Option<CredentialOwner> = match &row {
        Some(r) => crate::cli_host::credential_owner(state, r, Some(requester)).await?,
        None => None,
    };
    if owner.as_ref().map(|o| o.user_id.as_str()) != record["credentialOwner"].as_str()
        || owner
            .as_ref()
            .and_then(CredentialOwner::chatgpt_scope)
            .as_deref()
            != record["credentialScope"].as_str()
    {
        return Err("CLI session credentials no longer match its model.".into());
    }
    let settings = row
        .as_ref()
        .and_then(|r| {
            serde_json::from_value::<octipus_tools::cli_agent::args::CliSettings>(
                r.metadata["cliAgent"].clone(),
            )
            .ok()
        })
        .unwrap_or_default();
    let provider_env = crate::cli_host::provider_env(state, tool, &settings).await?;
    // The vendor's failure text can echo the credentials it ran with.
    let secrets: Vec<String> = owner
        .iter()
        .filter_map(|o| o.token.clone())
        .chain(provider_env.iter().map(|(_, v)| v.clone()))
        .filter(|v| !v.is_empty())
        .chain(
            crate::routes::agents_views::vault_values(state, &user, workspace.as_deref())
                .await
                .unwrap_or_default(),
        )
        .collect();
    let mask = |e: String| octipus_tools::cli_agent::complete::mask_secrets(e, &secrets);
    let agent = crate::agent_host::AgentSettings::read(state).await;
    let process: Vec<(String, String)> = std::env::vars().collect();
    let env = cli_env_for(
        owner.as_ref(),
        tool,
        &provider_env,
        settings.inherit_api_keys == Some(true),
        &process,
        &crate::agent_host::install_root(&agent.root),
    )?;
    // The vendor files its conversations by the folder the turns ran in.
    let cwd = crate::project_folder::turn_root(
        state,
        &db,
        &agent.root,
        &user,
        workspace.as_deref(),
        session_id,
    )
    .await?;
    let ctx = crate::routes::settings::ctx(state)
        .await
        .map_err(|e| e.to_string())?;
    let binary = crate::routes::onboarding::summary::cli_binary(&ctx, tool.name)
        .await
        .ok_or_else(|| format!("CLI tool \"{}\" is not installed on this system", tool.name))?;
    let id = octipus_tools::cli_agent::session_store::vendor_id(record)
        .ok_or("The stored CLI session has no valid id; send a message to start a new one.")?;
    let mut noop = None;
    let _slot = octipus_tools::cli_agent::complete::acquire_cli_slot().await;
    let (usage, done) = match adapter {
        "Claude Code" => {
            let model = std::env::var("CLAUDE_MODEL").ok().filter(|m| !m.is_empty()).or(settings.model.clone());
            vendor::compact_claude(&binary, &env, &cwd, id, model.as_deref(), owner.is_some(), instructions).await
        }
        "Codex CLI" if !instructions.is_empty() => (
            vendor::CompactUsage::default(),
            Err("Codex native compaction does not accept focus instructions; use /compact without arguments.".into()),
        ),
        "Codex CLI" => {
            let servers = match discover_codex_mcp_servers(&cwd, &env).await {
                Ok(s) => s.into_iter().map(|s| s.name).collect::<Vec<_>>(),
                Err(e) => return Err(mask(e)),
            };
            vendor::compact_codex(&binary, &env, &cwd, id, &servers).await
        }
        "Muse Code" if !instructions.is_empty() => (
            vendor::CompactUsage::default(),
            Err("Muse Code native compaction does not accept focus instructions; use /compact without arguments.".into()),
        ),
        "Muse Code" => {
            // A config home with no tools: compaction calls none.
            let home_dir = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
            let tmp = std::env::temp_dir();
            let mcp = octipus_tools::cli_agent::args::McpLaunch { command: String::new(), args: Vec::new() };
            let bin = binary.to_string_lossy().into_owned();
            let setup = octipus_tools::cli_agent::vendors::MuseSetup { tmp_dir: &tmp, home: &home_dir, binary: &bin, env: &env, mcp: &mcp };
            let workspace = octipus_tools::cli_agent::vendors::muse_workspace_for(&tmp, &cwd.to_string_lossy())?;
            let home = octipus_tools::cli_agent::vendors::prepare_muse_home(&setup, &workspace, &[]).await?;
            let mut muse_env = env.clone();
            muse_env.retain(|(k, _)| k != "XDG_CONFIG_HOME");
            muse_env.push(("XDG_CONFIG_HOME".into(), home.to_string_lossy().into_owned()));
            let out = vendor::compact_muse(&binary, &muse_env, &cwd, id).await;
            octipus_tools::cli_agent::vendors::dispose_muse_home(&home, &env, &home_dir);
            match out {
                Ok(n) => {
                    noop = n;
                    (vendor::CompactUsage::default(), Ok(()))
                }
                Err(e) => (vendor::CompactUsage::default(), Err(e)),
            }
        }
        other => (
            vendor::CompactUsage::default(),
            Err(format!("Native compaction is not supported for {other}; the existing session was retained.")),
        ),
    };
    // `recordProviderUsage(…, 'compaction', …)`, whether or not the pass completed.
    if let Some(r) = &row {
        let mut meta = serde_json::Map::new();
        meta.insert("purpose".into(), "cli_compaction".into());
        meta.insert("incomplete".into(), done.is_err().into());
        let logged = registry
            .log_usage_with_cost(
                &octipus_models::registry::UsageCall {
                    user_id: requester,
                    model_name: &r.name,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    provider: Some(&r.provider),
                    lookup_by_model_id: false,
                },
                octipus_models::UsageOptions {
                    session_id: Some(session_id.to_owned()),
                    request_type: Some("compaction".into()),
                    metadata: Some(meta),
                    cached_input_tokens: usage.cache_read_tokens,
                    cache_creation_tokens: usage.cache_creation_tokens,
                    usage_available: Some(usage.available),
                    workspace_id: workspace.clone(),
                    ..Default::default()
                },
            )
            .await;
        if let Err(err) = logged {
            tracing::warn!(?err, "CLI compaction usage not logged");
        }
    }
    done.map_err(mask)?;
    Ok(match noop {
        Some(reason) => format!(
            "Muse Code had nothing to compact ({reason}). Continuing with the same CLI session."
        ),
        None => format!("{adapter} conversation compacted. Continuing with the same CLI session."),
    })
}
