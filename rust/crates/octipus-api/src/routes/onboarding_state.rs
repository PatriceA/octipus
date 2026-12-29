//! Tenant-aware read side of the setup guide (src/core/onboarding/state.ts).

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use octipus_models::js;
use octipus_models::local_engine::manifest::{local_embedding_model, this_platform_key};
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_tools::mcp_client::bridge;
use octipus_tools::permissions::{self, Level, Rules};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::{
    capabilities, channels, health_checker, heartbeat, knowledge, modules, settings,
};

const TEXT_LANES: [&str; 5] = ["build", "everyday", "verify", "research", "background"];
const PROVIDERS: [(&str, &str); 10] = [
    ("anthropic", "anthropic_api_key"),
    ("openai", "openai_api_key"),
    ("gemini", "gemini_api_key"),
    ("openrouter", "openrouter_api_key"),
    ("mistral", "mistral_api_key"),
    ("deepseek", "deepseek_api_key"),
    ("grok", "xai_api_key"),
    ("zai", "zai_api_key"),
    ("moonshot", "moonshot_api_key"),
    ("meta", "meta_api_key"),
];

const CLI: [(&str, &str, &str, &str); 9] = [
    (
        "Claude Code",
        "cli/claude",
        "cliModels.claudeCode.binaryPath",
        "claude",
    ),
    (
        "Antigravity",
        "cli/antigravity",
        "cliModels.antigravityCli.binaryPath",
        "agy",
    ),
    (
        "Copilot",
        "cli/copilot",
        "cliModels.copilotCli.binaryPath",
        "copilot",
    ),
    (
        "Codex CLI",
        "cli/codex",
        "cliModels.codexCli.binaryPath",
        "codex",
    ),
    (
        "Mistral Vibe",
        "cli/vibe",
        "cliModels.mistralVibe.binaryPath",
        "vibe",
    ),
    (
        "Muse Code",
        "cli/muse",
        "cliModels.museCli.binaryPath",
        "muse",
    ),
    (
        "Claude Code (z.ai GLM)",
        "cli/glm",
        "cliModels.claudeCode.binaryPath",
        "claude",
    ),
    (
        "Claude Code (Moonshot Kimi)",
        "cli/kimi",
        "cliModels.claudeCode.binaryPath",
        "claude",
    ),
    (
        "Grok Build",
        "cli/grok-build",
        "cliModels.grokBuild.binaryPath",
        "grok",
    ),
];

async fn setting(ctx: &settings::Ctx<'_>, key: &str) -> Value {
    ctx.get(key).await.unwrap_or_default()
}

/// Row settings that the setup guide's connection probe does not honor.
fn has_probe_override(row: &ModelConfigRow) -> bool {
    row.api_key_ref.as_ref().is_some_and(|key| !key.is_empty())
        || (row.provider != "ollama" && row.endpoint.as_ref().is_some_and(|url| !url.is_empty()))
}

async fn models(
    db: &PgPool,
    probes: Option<&health_checker::Probes<'_>>,
    user: &str,
    admin: bool,
) -> Result<Value, Failure> {
    let registry = ModelRegistry::new(db.clone());
    let requester = Requester {
        user_id: Some(user),
        ..Requester::default()
    };
    let (rows, chat, background, embedding_ready) = tokio::join!(
        registry.get_all_models_include_disabled(),
        resolve_by_topic(&registry, &|_| false, requester, "everyday", false, true),
        registry.get_model_for_topic("background"),
        knowledge::embedding_on(db),
    );
    let (rows, chat, background, embedding_ready) = (rows?, chat?, background?, embedding_ready?);
    let mut by_topic = Map::new();
    for row in rows.iter().filter(|row| row.is_enabled) {
        if let Some(roles) = row.topic_roles.as_object() {
            for (topic, role) in roles {
                if role == "primary" {
                    by_topic.insert(topic.clone(), json!(row.name));
                }
            }
        }
    }
    let text_ready = TEXT_LANES.iter().all(|t| by_topic.contains_key(*t));
    let verify_separate = by_topic
        .get("verify")
        .zip(by_topic.get("build"))
        .is_some_and(|(verify, build)| verify != build);
    let mut providers = Vec::new();
    if let Some(probes) = probes.filter(|_| admin) {
        for (provider, entry) in PROVIDERS {
            if probes.system_secret(entry).await.is_some() {
                providers.push(provider);
            }
        }
    }
    let names = if admin {
        rows.iter().map(|r| r.name.as_str()).collect()
    } else {
        Vec::new()
    };
    let mut view = json!({
        "chatAssigned": chat.is_some(), "backgroundAssigned": background.is_some(),
        "textReady": text_ready, "embeddingReady": embedding_ready,
        "verifySeparate": verify_separate, "names": names, "providersWithKey": providers,
        "byTopic": if admin { json!(&by_topic) } else { json!({}) }
    });
    if admin {
        view["modelConfigs"] = rows
            .iter()
            .map(|row| {
                (
                    row.name.clone(),
                    json!({"provider": row.provider, "modelId": row.model_id, "enabled": row.is_enabled,
                        "connectionOverride": has_probe_override(row)}),
                )
            })
            .collect::<Map<_, _>>()
            .into();
        view["ollamaModels"] = rows
            .iter()
            .filter(|row| row.provider == "ollama")
            .map(|row| {
                (
                    row.name.clone(),
                    json!({"modelId": row.model_id, "endpoint": row.endpoint, "enabled": row.is_enabled}),
                )
            })
            .collect::<Map<_, _>>()
            .into();
    }
    if admin
        && let Some(chat) = chat.filter(|row| row.owner_user_id.is_none())
        && !has_probe_override(&chat)
        && (matches!(chat.provider.as_str(), "cli" | "ollama" | "litellm")
            || PROVIDERS.iter().any(|(p, _)| *p == chat.provider))
    {
        let mut connection = json!({"provider": chat.provider, "modelId": chat.model_id});
        if let Some(v) = chat.endpoint.as_ref().filter(|v| !v.is_empty()) {
            connection["endpoint"] = json!(v);
        }
        view["connection"] = connection;
    }
    Ok(view)
}

pub(crate) async fn cli_binary(ctx: &settings::Ctx<'_>, name: &str) -> Option<std::path::PathBuf> {
    let (_, _, setting_key, _) = CLI.iter().find(|(row, _, _, _)| *row == name)?;
    let path = setting(ctx, "cliModels.path").await;
    let binary = setting(ctx, setting_key).await;
    cli_binary_in(name, path.as_str(), binary.as_str())
}

/// [`cli_binary`] from the two settings' values (no settings store: the
/// standalone eval run passes none, so `PATH` and the default name apply).
pub(crate) fn cli_binary_in(
    name: &str,
    path_setting: Option<&str>,
    binary_setting: Option<&str>,
) -> Option<std::path::PathBuf> {
    let (_, _, _, fallback) = CLI.iter().find(|(row, _, _, _)| *row == name)?;
    let path = path_setting
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    health_checker::resolve_executable(
        binary_setting.filter(|s| !s.is_empty()).unwrap_or(fallback),
        &path,
    )
}

pub(in crate::routes) async fn cli_tools(ctx: &settings::Ctx<'_>) -> Vec<Value> {
    let mut views = Vec::new();
    for (name, model, _, _) in CLI {
        let available = cli_binary(ctx, name).await.is_some();
        views.push(json!({"name": name, "modelId": model, "available": available}));
    }
    views
}

async fn workspaces(db: &PgPool, user: &str) -> Vec<Value> {
    let default = crate::pipeline::workspace::resolve(
        db,
        user,
        &axum::http::HeaderMap::new(),
        &axum::http::Method::GET,
        "/api/onboarding",
        None,
    )
    .await;
    if let Err(err) = default {
        tracing::debug!(%err, "onboarding default workspace unavailable");
        return Vec::new();
    }
    let personal = sqlx::query_as::<_, (String, String, String, bool)>(
        "SELECT id::text, name, slug, is_default FROM workspaces WHERE user_id = $1::uuid AND kind = 'personal'",
    ).bind(user).fetch_all(db).await.unwrap_or_default();
    let shared = sqlx::query_as::<_, (String, String, String)>(
        "SELECT w.id::text, w.name, w.slug FROM workspaces w JOIN workspace_members m ON m.workspace_id = w.id
         WHERE m.user_id = $1::uuid AND w.kind = 'shared' AND w.archived_at IS NULL ORDER BY w.created_at DESC",
    ).bind(user).fetch_all(db).await.unwrap_or_default();
    personal.into_iter().map(|(id, name, slug, default)| {
        json!({"id": id, "name": name, "slug": slug, "kind": "personal", "isDefault": default})
    }).chain(shared.into_iter().map(|(id, name, slug)| {
        json!({"id": id, "name": name, "slug": slug, "kind": "shared", "isDefault": false})
    })).collect()
}

async fn template_views(db: &PgPool, user: &str) -> Vec<Value> {
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT id::text, name FROM pipeline_templates WHERE user_id = $1::uuid OR is_preset OR user_id IS NULL",
    ).bind(user).fetch_all(db).await.unwrap_or_default();
    rows.into_iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect()
}

async fn channel_state(db: &PgPool, user: &str) -> Value {
    let linked: Vec<String> = sqlx::query_scalar(
        "SELECT channel_type FROM channel_identities WHERE user_id = $1::uuid ORDER BY created_at, id",
    ).bind(user).fetch_all(db).await.unwrap_or_default();
    let mut ordered = Vec::new();
    for kind in linked {
        if !ordered.contains(&kind) {
            ordered.push(kind);
        }
    }
    let registered = channels::registry::rows();
    let configured: Vec<&str> = [
        "telegram",
        "slack",
        "discord",
        "mattermost",
        "teams",
        "whatsapp",
    ]
    .into_iter()
    .filter(|kind| {
        registered.as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["type"] == *kind && row["connected"] == true)
        })
    })
    .collect();
    json!({"configured": configured, "linked": ordered})
}

async fn level(ctx: &settings::Ctx<'_>, user: &str, tool: &str, action: &str) -> &'static str {
    let rules = Rules::from_setting(Some(&setting(ctx, "permissions.rules").await));
    let scope = permissions::Scope {
        user_id: user.into(),
        session_id: String::new(),
        workspace_id: None,
        email: false,
        account_authority: false,
    };
    let default = permissions::Permission {
        action: "",
        description: "",
        default_level: Level::Ask,
        dangerous: false,
    };
    match permissions::check(
        ctx.db,
        &rules,
        &scope,
        tool,
        action,
        &Map::new(),
        Some(&default),
        false,
    )
    .await
    {
        Ok(check) if check.level == Level::Allow => "ALLOW",
        Ok(check) if check.level == Level::Deny => "DENY",
        _ => "ASK",
    }
}

async fn role_agents(db: &PgPool, user: &str) -> Vec<Value> {
    let rows = sqlx::query_as::<_, (String, Option<bool>, Option<String>)>(
        "WITH role_hooks AS (
            SELECT DISTINCT ON (trigger_config->>'role') trigger_config->>'role' AS role,
                is_enabled, NULLIF(trigger_config->>'pipelineTemplate', '') AS template
            FROM hooks WHERE user_id = $1::uuid AND trigger = 'heartbeat' AND trigger_config->>'role' IS NOT NULL
            ORDER BY trigger_config->>'role', is_enabled DESC, created_at, id
         ), roles AS (
            SELECT role FROM role_hooks UNION
            SELECT assignee_ref FROM tasks WHERE user_id = $1::uuid AND assignee_kind = 'role'
                AND assignee_ref <> '' AND NOT EXISTS
                  (SELECT 1 FROM workspaces WHERE id = tasks.workspace_id AND kind = 'shared')
         )
         SELECT roles.role, role_hooks.is_enabled, role_hooks.template FROM roles LEFT JOIN role_hooks USING (role)
         WHERE roles.role <> '' ORDER BY roles.role",
    ).bind(user).fetch_all(db).await.unwrap_or_default();
    let inherited = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM hooks WHERE user_id = $1::uuid AND trigger = 'heartbeat'
           AND trigger_config->>'role' IS NULL AND is_enabled)",
    )
    .bind(user)
    .fetch_one(db)
    .await
    .unwrap_or(false);
    let mut views = Vec::new();
    for (role, enabled, template) in rows {
        let enabled = match enabled {
            Some(on) => on,
            None => {
                inherited
                    && crate::routes::roles::is_registered_role(db, &role)
                        .await
                        .unwrap_or(false)
            }
        };
        views.push(json!({"role": role, "enabled": enabled, "pipelineTemplate": template}));
    }
    views
}

fn modules_state(listed: &Value, protection: &Value) -> Value {
    let listed: Vec<String> = listed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let effective = modules::effective(&listed);
    let mut enabled = Vec::new();
    for id in &listed {
        if effective.contains(id.as_str()) && !enabled.contains(&id) {
            enabled.push(id);
        }
    }
    let mut by_use_case: Map<String, Value> = Map::new();
    let mut available = Vec::new();
    for module in modules::modules() {
        for profile in &module.profiles {
            let entries = by_use_case
                .entry(profile.clone())
                .or_insert_with(|| json!([]));
            if let Some(entries) = entries.as_array_mut() {
                entries.push(json!({"id": module.id, "title": module.title}));
            }
        }
        let mut entry =
            json!({"id": module.id, "title": module.title, "description": module.description});
        if module.id == crate::protection_policy::MODULE && protection["missing"].is_string() {
            entry["blocked"] = protection["missing"].clone();
        }
        available.push(entry);
    }
    json!({"enabled": enabled, "byUseCase": by_use_case, "available": available})
}

pub(super) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match super::user(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    let admin = p.is_admin();
    let ctx = settings::ctx(&state).await?;
    let probes = health_checker::Probes::new(&state).await.ok();
    let ollama = setting(&ctx, "ollama.url").await;
    let url = ollama
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("http://localhost:11434");
    let (
        models,
        cli,
        reachable,
        workspaces,
        chats,
        heartbeat,
        tasks,
        messaging,
        roles,
        templates,
        progress,
    ) = tokio::join!(
        models(ctx.db, probes.as_ref(), user, admin),
        async {
            if admin {
                cli_tools(&ctx).await
            } else {
                Vec::new()
            }
        },
        async {
            admin
                && capabilities::http_reachable(&format!("{url}/api/tags"), Duration::from_secs(2))
                    .await
                    .is_ok()
        },
        workspaces(ctx.db, user),
        channel_state(ctx.db, user),
        heartbeat::get_me(State(Arc::clone(&state)), Extension(p.clone())),
        level(&ctx, user, "tasks", "write"),
        level(&ctx, user, "messaging", "send"),
        role_agents(ctx.db, user),
        template_views(ctx.db, user),
        super::read_progress(ctx.db, user),
    );
    let heart = heartbeat.as_ref().map_or(&Value::Null, Reply::body);
    let mcp_servers: Vec<String> = if admin {
        bridge()
            .server_configs()
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_owned))
            .collect()
    } else {
        Vec::new()
    };
    let (google, microsoft) = if let Some(p) = probes {
        tokio::join!(
            p.system_secret("google_oauth_client_id"),
            p.system_secret("microsoft_oauth_client_id")
        )
    } else {
        (None, None)
    };
    let timezone = setting(&ctx, "heartbeat.quietHoursTimezone").await;
    let mut view = json!({
        "isAdmin": admin,
        "setupComplete": js::truthy(&setting(&ctx, "_system.setupComplete").await),
        "models": models?, "cliTools": cli,
        "ollama": {"url": url, "reachable": reachable},
        "workspaces": workspaces,
        "mailbox": heart["mailbox"],
        "oauthClients": {"google": google.is_some(), "microsoft": microsoft.is_some()},
        "channels": chats,
        "heartbeat": {
            "serverEnabled": js::truthy(&setting(&ctx, "heartbeat.enabled").await),
            "enabled": heart["enabled"] == true, "watchEmail": heart["watchEmail"] == true,
            "intervalMinutes": heart["intervalMinutes"], "timezone": timezone.as_str().unwrap_or("UTC")
        },
        "permissions": {"tasksWrite": tasks, "messagingSend": messaging},
        "standingInstructions": heart["standingInstructions"] == true,
        "roleAgents": roles,
        "pipelineTemplates": templates,
        "mcpServers": mcp_servers,
        "workspaceRoot": if admin { setting(&ctx, "workspace.rootPath").await } else { Value::Null },
        "modules": modules_state(
            &setting(&ctx, modules::MODULES_SETTING).await,
            &modules::protection_status(&state, ctx.db, user).await,
        ),
        "progress": progress.unwrap_or_else(|_| json!({})),
    });
    if admin && let Some(model) = local_embedding_model(None) {
        view["localEmbedding"] = json!({"supported": this_platform_key().is_some(), "label": model.label, "sizeMb": (model.size + 500_000) / 1_000_000});
    }
    Ok(Reply::ok(view))
}
