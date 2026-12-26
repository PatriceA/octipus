//! CLI model status, catalog metadata, and the shared quota view.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use serde_json::{Value, json};

use super::{admin, denied, provider_discovery, providers::Install};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::{onboarding::summary, settings};

static DEFINITIONS: LazyLock<Result<Vec<Value>, serde_json::Error>> =
    LazyLock::new(|| serde_json::from_str(include_str!("models_cli_defs.json")));

pub(crate) fn description(adapter: &str) -> String {
    let output = if adapter == "Mistral Vibe" {
        "activity reported at completion. Guidance arrives with the next Octipus tool response. Late guidance is reported with the result and needs another message."
    } else if adapter == "Copilot" {
        "streamed activity. Guidance is added to the running turn."
    } else {
        "streamed activity. Guidance arrives with the next Octipus tool response. Late guidance can use a bounded follow-up turn."
    };
    let control = if matches!(
        adapter,
        "Antigravity" | "Copilot" | "Grok Build" | "Muse Code"
    ) {
        "All actions use this session’s Octipus permissions; vendor-native tools are disabled."
    } else {
        "Octipus tool approvals use this session; vendor-native controls vary."
    };
    let refusal = match adapter {
        "Mistral Vibe" => {
            " Not available in shared spaces or on personal models: it has no mode in which its own tools stay behind Octipus's permission checks."
        }
        "Muse Code" => {
            " Not available in shared spaces or on personal models: it keeps one login and its session logs in the server account's ~/.config/muse and ~/.local/share/muse, which Octipus cannot yet separate per member or per credential."
        }
        _ => "",
    };
    format!(
        "Octipus tools via scoped MCP · visible plans and feedback · {output} {control}{refusal}"
    )
}

async fn muse_catalog() -> Option<Vec<Value>> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".local/share")))?;
    let mut files = tokio::fs::read_dir(base.join("muse/model-catalog"))
        .await
        .ok()?;
    let mut paths = Vec::new();
    while let Ok(Some(file)) = files.next_entry().await {
        if file.path().extension().is_some_and(|s| s == "json")
            && let Ok(metadata) = file.metadata().await
            && metadata.is_file()
            && metadata.len() < 2 * 1024 * 1024
            && let Ok(modified) = metadata.modified()
        {
            paths.push((modified, file.path()));
        }
    }
    paths.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    for (_, path) in paths {
        let Some(body) = tokio::fs::read(path)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        let models: Vec<Value> = body["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let id = row["model_id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && row["visibility"] == "visible")?;
                let label = row["display_label"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id);
                let mut item = json!({"id": id, "label": label});
                if row["is_default"] == true {
                    item["tier"] = json!("default");
                }
                Some(item)
            })
            .collect();
        if !models.is_empty() {
            return Some(models);
        }
    }
    None
}

async fn compat_config(install: &Install<'_>, provider: &str) -> Option<(String, String)> {
    let credential = |env, vault| provider_discovery::key(install, "system", env, vault);
    let lookup = |env, default: &str| {
        provider_discovery::env(install.state, env).unwrap_or_else(|| default.to_owned())
    };
    if provider == "zai" {
        let auth = credential("ZAI_API_KEY", "zai_api_key").await?;
        return Some((
            lookup("ZAI_ANTHROPIC_BASE_URL", "https://api.z.ai/api/anthropic"),
            auth,
        ));
    }
    if let Some(auth) = credential("KIMI_API_KEY", "kimi_api_key").await {
        return Some((
            lookup("MOONSHOT_ANTHROPIC_BASE_URL", "https://api.kimi.ai/coding"),
            auth,
        ));
    }
    let auth = credential("MOONSHOT_API_KEY", "moonshot_api_key").await?;
    Some((
        lookup(
            "MOONSHOT_ANTHROPIC_BASE_URL",
            "https://api.moonshot.ai/anthropic",
        ),
        auth,
    ))
}

async fn compat_models(install: &Install<'_>, provider: &str) -> Option<Vec<Value>> {
    let (base, auth) = compat_config(install, provider).await?;
    let mut url = url::Url::parse(&base).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let path = if path == "/anthropic"
        && matches!(url.host_str(), Some("api.moonshot.ai" | "api.moonshot.cn"))
    {
        "/v1/models".to_owned()
    } else {
        format!(
            "{path}{}",
            if path.ends_with("/v1") {
                "/models"
            } else {
                "/v1/models"
            }
        )
    };
    url.set_path(&path);
    let res = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?
        .get(url)
        .header("Authorization", format!("Bearer {auth}"))
        .header("x-api-key", auth)
        .header("anthropic-version", "2023-06-01")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let body: Value = res.json().await.ok()?;
    let models: Vec<Value> = body["data"]
        .as_array()?
        .iter()
        .filter_map(|row| {
            let id = row["id"].as_str().filter(|s| !s.is_empty())?;
            let label = row["display_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            Some(json!({"id":id,"label":label}))
        })
        .collect();
    (!models.is_empty()).then_some(models)
}

type Catalog =
    std::collections::HashMap<&'static str, (std::time::Instant, Result<Vec<String>, String>)>;

/// `makeAnthropicCliModelCatalog`: the account's distinct model ids.
async fn account_models(
    install: &Install<'_>,
    provider: &'static str,
    name: &str,
) -> Result<Vec<String>, String> {
    static CACHE: LazyLock<std::sync::Mutex<Catalog>> = LazyLock::new(Default::default);
    let fresh = |c: &Catalog| {
        c.get(provider)
            .filter(|(until, _)| std::time::Instant::now() < *until)
            .map(|(_, r)| r.clone())
    };
    if let Some(r) = fresh(
        &CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    ) {
        return r;
    }
    let listed = compat_models(install, provider).await;
    let (ttl, out) = match listed {
        Some(models) => {
            let mut ids: Vec<String> = Vec::new();
            for m in &models {
                let id = m["id"].as_str().unwrap_or_default().to_owned();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            (Duration::from_mins(5), Ok(ids))
        }
        None => (
            Duration::from_secs(30),
            Err(format!(
                "{name} model catalog unavailable. Check this CLI's vendor API key and Anthropic endpoint; coding-plan and pay-as-you-go credentials may differ. Retry after 30 seconds."
            )),
        ),
    };
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(provider, (std::time::Instant::now() + ttl, out.clone()));
    out
}

/// The Gemini API key of an Antigravity row that runs on one: the server's
/// variable, else the key saved on the Secrets page.
///
/// # Errors
/// No key is configured.
pub(crate) async fn gemini_env(state: &AppState) -> Result<Vec<(String, String)>, String> {
    let install = Install { state };
    let key = provider_discovery::key(&install, "system", "GEMINI_API_KEY", "gemini_api_key")
        .await
        .ok_or("Antigravity: no Gemini API key configured. Add gemini_api_key on the Secrets page or set GEMINI_API_KEY.")?;
    Ok(vec![("GEMINI_API_KEY".into(), key)])
}

/// `toolConfig.buildEnv(settings)` of the z.ai GLM / Kimi variants: the
/// Anthropic-compatible endpoint, the vendor key and the account model, as
/// env pairs for the `claude` binary.
///
/// # Errors
/// No key is configured, or no account model is chosen.
pub(crate) async fn provider_env(
    state: &AppState,
    tool: &octipus_tools::cli_agent::worker::CliTool,
    settings: &octipus_tools::cli_agent::args::CliSettings,
) -> Result<Vec<(String, String)>, String> {
    let install = Install { state };
    let provider: &'static str = tool.model_provider;
    let (key_env, vault, model_env, default_model) = if provider == "zai" {
        (
            "ZAI_API_KEY",
            "zai_api_key",
            "ZAI_CLI_MODEL",
            Some("glm-4.6"),
        )
    } else {
        ("KIMI_API_KEY", "kimi_api_key", "MOONSHOT_CLI_MODEL", None)
    };
    let Some((base, token)) = compat_config(&install, provider).await else {
        return Err(format!(
            "{}: no API key configured. Set {key_env} or store {vault} in the vault.",
            tool.name
        ));
    };
    let env = |v: &str| provider_discovery::env(state, v);
    // Kimi's legacy Moonshot key keeps its own endpoint and model.
    let legacy = provider == "moonshot"
        && provider_discovery::key(&install, "system", key_env, vault)
            .await
            .is_none();
    let legacy_model = (legacy && env("MOONSHOT_ANTHROPIC_BASE_URL").is_none())
        .then(|| "kimi-k2-0711-preview".to_owned());
    let pinned = settings.model.clone().filter(|m| !m.is_empty());
    let model = pinned
        .clone()
        .filter(|_| settings.session_model_override)
        .or_else(|| env(model_env))
        .or(pinned)
        .or_else(|| default_model.map(str::to_owned))
        .or(legacy_model);
    let model = if let Some(m) = model {
        m
    } else {
        // `listModels()`: one catalog per adapter, cached 5 min (30 s after a failure).
        let name = tool.name;
        let models = account_models(&install, provider, name).await?;
        let [only] = models.as_slice() else {
            return Err(format!(
                "{name}: select an account model in Models before running this CLI."
            ));
        };
        only.clone()
    };
    Ok(vec![
        ("ANTHROPIC_BASE_URL".into(), base),
        ("ANTHROPIC_AUTH_TOKEN".into(), token),
        ("ANTHROPIC_API_KEY".into(), String::new()),
        ("API_TIMEOUT_MS".into(), "3000000".into()),
        ("ANTHROPIC_MODEL".into(), model),
    ])
}

async fn compat_usage(install: &Install<'_>, provider: &str) -> Option<Vec<Value>> {
    let (base, auth) = compat_config(install, provider).await?;
    let mut url = url::Url::parse(&base).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    match (provider, url.host_str()) {
        ("zai", Some("api.z.ai" | "open.bigmodel.cn" | "dev.bigmodel.cn")) => {
            url.set_path("/api/monitor/usage/quota/limit");
        }
        ("moonshot", Some("api.kimi.com" | "api.kimi.ai"))
            if matches!(url.path().trim_end_matches('/'), "/coding" | "/coding/v1") =>
        {
            url.set_path("/coding/v1/usages");
        }
        _ => return None,
    }
    let auth = if provider == "zai" {
        auth
    } else {
        format!("Bearer {auth}")
    };
    let response: Value = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?
        .get(url)
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    if response["success"] == false || octipus_models::js::truthy(&response["error"]) {
        return None;
    }
    let number = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let window = |label: &str, used: f64, reset: &Value| {
        let mut row = json!({"label":label,"usedPercent":used});
        let time = reset
            .as_f64()
            .or_else(|| reset.as_str().and_then(octipus_models::js::date::parse));
        if let Some(iso) = time.and_then(octipus_models::js::date::iso_string) {
            row["resetsAt"] = json!(iso);
        }
        row
    };
    let windows: Vec<Value> = if provider == "zai" {
        response["data"]["limits"]
            .as_array()?
            .iter()
            .filter_map(|r| {
                let label = match r["type"].as_str() {
                    Some("TOKENS_LIMIT") => "Token allowance",
                    Some("TIME_LIMIT") => "MCP allowance",
                    Some(kind) => kind,
                    None => "Plan allowance",
                };
                Some(window(
                    label,
                    number(&r["percentage"])?,
                    &r["nextResetTime"],
                ))
            })
            .collect()
    } else {
        [
            ("limit_5h", "5 hours"),
            ("limit_7d", "7 days"),
            ("limit_month_total", "Monthly total"),
            ("limit_month_code", "Monthly code"),
        ]
        .into_iter()
        .filter_map(|(key, label)| {
            let r = &response["usages"][key];
            Some(window(
                label,
                number(&r["used_ratio"])? * 100.0,
                &r["reset_time"],
            ))
        })
        .collect()
    };
    (!windows.is_empty()).then_some(windows)
}

struct CatalogRuntime(Vec<std::path::PathBuf>);

impl Drop for CatalogRuntime {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Err(err) = std::fs::remove_dir_all(path) {
                tracing::debug!(%err, "could not remove isolated CLI catalog runtime");
            }
        }
    }
}

async fn vendor_cli_catalog(install: &Install<'_>, adapter: &str) -> Option<Vec<Value>> {
    use octipus_tools::cli_agent::args::{
        self, BuildEnv, BuildRequest, CliConnection, CliSettings, McpLaunch,
    };
    use tokio::io::AsyncReadExt;

    let ctx = settings::ctx(install.state).await.ok()?;
    let binary = summary::cli_binary(&ctx, adapter).await?;
    let built = {
        // The catalog command needs the settings file of the default launch.
        let read_env = |name: &str| {
            (name != "OCTIPUS_ANTIGRAVITY_TRANSPORT")
                .then(|| provider_discovery::env(install.state, name))
                .flatten()
        };
        let env = BuildEnv {
            tmp_dir: std::env::temp_dir(),
            home: std::env::home_dir()?,
            mcp: McpLaunch {
                command: "/bin/false".into(),
                args: Vec::new(),
            },
            shell_guard_hook: None,
            var: &read_env,
        };
        let connection = CliConnection {
            working_directory: Some("octipus-model-catalog".into()),
            max_iterations: Some(1.0),
            ..CliConnection::default()
        };
        args::build(
            &env,
            BuildRequest {
                tool_name: adapter,
                prompt: String::new(),
                settings: &CliSettings::default(),
                system_messages: &[],
                system_prompt: None,
                agent_id: None,
                connection: Some(&connection),
                resume: None,
                max_token_budget: None,
            },
        )
        .ok()?
    };
    let _runtime = CatalogRuntime(built.cleanup_paths);
    let catalog_args = if adapter == "Antigravity" {
        let settings_path = built
            .args
            .windows(2)
            .find(|a| a[0] == "--settings")?
            .get(1)?;
        vec!["--settings", settings_path.as_str(), "models"]
    } else {
        vec!["--no-leader", "models"]
    };
    let mut command = tokio::process::Command::new(binary);
    command
        .args(catalog_args)
        .env_clear()
        .envs(built.env)
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        )
        .env_remove("OCTIPUS_AGENT_URL")
        .env_remove("OCTIPUS_AGENT_KEY")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    command.current_dir(built.cwd?);
    let mut child = command.spawn().ok()?;
    let mut out = child.stdout.take()?.take(2 * 1024 * 1024 + 1);
    let text = tokio::time::timeout(Duration::from_secs(20), async {
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).await.ok()?;
        if bytes.len() > 2 * 1024 * 1024 {
            return None;
        }
        child
            .wait()
            .await
            .ok()?
            .success()
            .then(|| String::from_utf8_lossy(&bytes).into_owned())
    })
    .await
    .ok()??;
    parse_cli_catalog(adapter, &text)
}

fn parse_cli_catalog(adapter: &str, text: &str) -> Option<Vec<Value>> {
    let mut models = Vec::new();
    if adapter == "Antigravity" {
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let (id, label) = line.split_once('\t')?;
            let label = label.replace('\t', " ");
            if id.trim().is_empty() || label.trim().is_empty() {
                return None;
            }
            models.push(json!({"id":id.trim(), "label":label.trim()}));
        }
    } else {
        let ansi = regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").ok()?;
        let text = ansi.replace_all(text, "");
        let model_line =
            regex::Regex::new(r"^\s+(?:[*-]\s+)?([\w][\w.:/-]*)(\s+\(default\))?\s*$").ok()?;
        let mut ids = std::collections::HashSet::new();
        let mut lines = text.lines();
        lines.find(|line| line.trim() == "Available models:")?;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            let captured = model_line.captures(line)?;
            let id = captured.get(1)?.as_str();
            let label = if captured.get(2).is_some() {
                format!("{id} (default)")
            } else {
                id.to_owned()
            };
            if ids.insert(id) {
                models.push(json!({"id":id,"label":label}));
            }
        }
    }
    (!models.is_empty()).then_some(models)
}

async fn enrich(install: &Install<'_>, tool: &mut Value) {
    let adapter = tool["adapter"].as_str().unwrap_or_default();
    tool["capabilities"] = json!(description(adapter));
    if tool["available"] != true {
        return;
    }
    let provider = tool["modelProvider"].as_str().unwrap_or_default();
    let (models, error, usage) = match provider {
        "zai" | "moonshot" => {
            let (models, windows) = tokio::join!(compat_models(install, provider), compat_usage(install, provider));
            let usage = match windows {
                Some(windows) => json!({"windows":windows}),
                None => json!({"windows":[],"error":"Plan usage unavailable. Check this CLI’s coding-plan key and endpoint; no remaining allowance was inferred."}),
            };
            (models, Some(format!("{} model catalog unavailable. Check this CLI's vendor API key and Anthropic endpoint; coding-plan and pay-as-you-go credentials may differ. Retry after 30 seconds.", tool["name"].as_str().unwrap_or_default())), Some(usage))
        }
        "google" => (vendor_cli_catalog(install, "Antigravity").await, Some("Antigravity model catalog unavailable. Check that agy models works as the Octipus OS account, then retry after 30 seconds.".into()), None),
        "grok" => (vendor_cli_catalog(install, "Grok Build").await, Some("Grok Build model catalog unavailable. Run grok login and grok models as the Octipus OS account, then retry after 30 seconds.".into()),
            Some(json!({"windows":[],"error":"Grok plan usage is unavailable in this managed headless runtime. Check /usage inside Grok; local token totals are not your remaining plan allowance."}))),
        "meta" => (muse_catalog().await, Some("Muse Code model catalog not cached yet. Run \x60muse exec\x60 or the muse TUI once as the Octipus OS account, then retry.".into()), None),
        _ => (None, None, None),
    };
    if let Some(models) = models {
        tool["models"] = json!(models);
    } else if let Some(error) = error {
        tool["modelCatalogError"] = json!(error);
    }
    if let Some(mut usage) = usage {
        usage["checkedAt"] =
            json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        tool["planUsage"] = usage;
    }
}

pub(super) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let ctx = settings::ctx(&state).await?;
    let (tools, quotas) = tokio::join!(summary::cli_tools(&ctx), admin::quota_statuses(ctx.db));
    let quotas = quotas?;
    let mut definitions = DEFINITIONS
        .as_ref()
        .map_err(|e| Failure::internal(e.to_string()))?
        .clone();
    for tool in &mut definitions {
        tool["available"] = json!(
            tools
                .iter()
                .any(|entry| entry["name"] == tool["name"] && entry["available"] == true)
        );
        tool["quota"] = quotas
            .iter()
            .find(|quota| quota["provider"] == tool["quotaProvider"])
            .cloned()
            .unwrap_or_default();
    }
    let install = Install { state: &state };
    futures_util::future::join_all(definitions.iter_mut().map(|tool| enrich(&install, tool))).await;
    // Claude Code and Codex answer no usage request; they report it in runs.
    for tool in &mut definitions {
        let provider = tool["quotaProvider"].as_str().unwrap_or_default();
        if tool["available"] == true && tool.get("planUsage").is_none() {
            let windows = admin::reported_usage(ctx.db, provider).await?;
            if !windows.is_empty() {
                tool["planUsage"] = json!({ "windows": windows, "checkedAt":
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) });
            }
        }
    }
    Ok(Reply::ok(json!({"tools":definitions})))
}
