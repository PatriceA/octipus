//! `octipus setup`: the non-interactive path of `scripts/setup-wizard.ts`
//! (`--non-interactive`, no TTY, or `CI`), with its `OCTIPUS_SETUP_*`
//! variables, `.env` text, API calls and messages, and `--remote <url>`.
//!
//! Not here yet: the interactive TUI prompts and `--quick`, the hardware
//! model recommendation (`OCTIPUS_SETUP_RECOMMEND=1`) and the local voice
//! install (`OCTIPUS_SETUP_INSTALL_VOICE`); both say so and go on. They stay
//! with `bin/octi setup` (Node) until cutover (plan items 09aa1f3a, 2e2e9836).

use std::io::IsTerminal as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use base64::Engine as _;
use octipus_core::config::Env;
use serde_json::{Value, json};

/// `PROVIDERS` of `src/setup/providers.ts`: id, label, default model, key required.
const PROVIDERS: &[(&str, &str, &str, bool)] = &[
    ("ollama", "Ollama", "llama3.2:3b", false),
    ("litellm", "LiteLLM proxy", "openai/gpt-4o-mini", false),
    ("openrouter", "OpenRouter", "openai/gpt-4o-mini", true),
    ("openai", "OpenAI", "gpt-4o-mini", true),
    ("anthropic", "Anthropic", "claude-haiku-4-5-20251001", true),
    ("gemini", "Google Gemini", "gemini-2.0-flash", true),
    ("grok", "xAI Grok", "grok-4", true),
    ("deepseek", "DeepSeek", "deepseek-chat", true),
    ("mistral", "Mistral AI", "mistral-large-latest", true),
    ("zai", "Z.AI (GLM)", "glm-4.6", true),
    ("moonshot", "Moonshot (Kimi)", "kimi-k2-0711-preview", true),
    ("meta", "Meta (Muse)", "muse-spark-1.3", true),
    (
        "cli",
        "Claude CLI (claude-code auth)",
        "cli/claude-code",
        false,
    ),
];

/// `IMAGE_MODELS`.
const IMAGE_MODELS: &[(&str, &str)] = &[
    ("openai", "gpt-image-1"),
    ("gemini", "gemini-2.5-flash-image"),
    ("openrouter", "google/gemini-2.5-flash-image"),
];

fn gray(s: &str) {
    println!("\x1b[2m{s}\x1b[0m");
}
fn ok(s: &str) {
    println!("\x1b[32m✓ {s}\x1b[0m");
}
fn warn(s: &str) {
    println!("\x1b[33m! {s}\x1b[0m");
}

/// `ApiError`: method, path, status and body of a non-2xx answer.
#[derive(Debug)]
pub struct ApiError {
    pub method: &'static str,
    pub path: String,
    pub status: u16,
    pub body: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} → {}: {}",
            self.method, self.path, self.status, self.body
        )
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// `serverMessage`: the `{ error }` string of a JSON body, else the body.
    #[must_use]
    pub fn server_message(&self) -> String {
        serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| self.body.clone())
    }
}

/// `ApiClient`: JSON in and out, the session cookie carried over.
pub struct Api {
    base: String,
    http: reqwest::Client,
    cookie: Option<String>,
}

impl Api {
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn new(base: &str) -> anyhow::Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder().build()?,
            cookie: None,
        })
    }

    async fn request(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let m = reqwest::Method::from_bytes(method.as_bytes())?;
        let mut req = self.http.request(m, format!("{}{path}", self.base));
        if let Some(b) = body {
            req = req
                .header("Content-Type", "application/json")
                .body(b.to_string());
        }
        if let Some(c) = &self.cookie {
            req = req.header("Cookie", c);
        }
        let res = req.send().await?;
        if let Some(c) = res
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
        {
            self.cookie = c.split(';').next().map(str::to_owned);
        }
        let status = res.status().as_u16();
        let text = res.text().await?;
        if !(200..300).contains(&status) {
            return Err(ApiError {
                method,
                path: path.to_owned(),
                status,
                body: text,
            }
            .into());
        }
        Ok(serde_json::from_str(&text)?)
    }

    async fn get(&mut self, path: &str) -> anyhow::Result<Value> {
        self.request("GET", path, None).await
    }
    async fn post(&mut self, path: &str, body: &Value) -> anyhow::Result<Value> {
        self.request("POST", path, Some(body)).await
    }
    async fn put(&mut self, path: &str, body: &Value) -> anyhow::Result<Value> {
        self.request("PUT", path, Some(body)).await
    }
}

fn api_error(e: &anyhow::Error) -> Option<&ApiError> {
    e.downcast_ref::<ApiError>()
}

/// The message Node prints for a caught error: `serverMessage` of an
/// `ApiError`, else the message.
fn message(e: &anyhow::Error) -> String {
    api_error(e).map_or_else(|| e.to_string(), ApiError::server_message)
}

/// `POST /api/models`; a rerun's duplicate ("already exists") is fine.
async fn register_model(api: &mut Api, body: &Value) -> anyhow::Result<()> {
    match api.post("/api/models", body).await {
        Err(e) if !already_exists(&e) => Err(e),
        _ => Ok(()),
    }
}

fn already_exists(e: &anyhow::Error) -> bool {
    api_error(e).is_some_and(|a| a.server_message().to_lowercase().contains("already exists"))
}

/// `adminRegisterHint`.
fn admin_register_hint(e: &anyhow::Error, email: Option<&str>) -> String {
    let Some(a) = api_error(e) else {
        return format!("Admin registration failed: {e}");
    };
    let hint = match a.status {
        422 => match email {
            Some(email) => format!(
                "\"{email}\" is not a valid email address (leave it blank to skip), and the username must be 3–50 characters"
            ),
            None => "the username must be 3–50 characters".into(),
        },
        409 => {
            "that username or email is already registered — pick another or log in instead".into()
        }
        429 => "too many registration attempts — wait a few minutes, then rerun setup".into(),
        _ => a.server_message(),
    };
    format!("Admin registration failed (HTTP {}): {hint}", a.status)
}

fn setup_var<'a>(env: &'a Env, k: &str) -> Option<&'a str> {
    env.get(&format!("OCTIPUS_SETUP_{k}"))
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

async fn login_as_admin(api: &mut Api, env: &Env, user: &str, pass: &str) -> anyhow::Result<()> {
    let mut body = json!({ "username": user, "password": pass });
    if let Some(t) = setup_var(env, "TOTP") {
        body["totpCode"] = t.into();
    }
    let login = api.post("/api/auth/login", &body).await?;
    if login["user"]["isAdmin"] != Value::Bool(true) {
        bail!("Setup requires an administrator account.");
    }
    Ok(())
}

async fn admin_step(api: &mut Api, env: &Env) -> anyhow::Result<()> {
    let complete = api
        .get("/api/settings/setup-status")
        .await
        .is_ok_and(|s| s["setupComplete"] == Value::Bool(true));
    let (Some(user), Some(pass)) = (setup_var(env, "ADMIN_USER"), setup_var(env, "ADMIN_PASS"))
    else {
        bail!(
            "OCTIPUS_SETUP_ADMIN_USER and OCTIPUS_SETUP_ADMIN_PASS required in non-interactive mode"
        );
    };
    let email = setup_var(env, "ADMIN_EMAIL");
    if complete {
        println!("Logging in as \"{user}\" (setup already completed once)…");
        return login_as_admin(api, env, user, pass)
            .await
            .map_err(|e| match api_error(&e) {
                Some(a) => {
                    anyhow::anyhow!("Login failed (HTTP {}): {}", a.status, a.server_message())
                }
                None => e,
            });
    }
    println!("Registering admin \"{user}\"…");
    let mut body = json!({ "username": user, "password": pass });
    if let Some(e) = email {
        body["email"] = e.into();
    }
    // Only a server on another machine asks for it (plan E5).
    if let Some(code) = setup_var(env, "CODE") {
        body["setupCode"] = code.into();
    }
    match api.post("/api/auth/register", &body).await {
        Ok(_) => {
            println!("\x1b[32m✓ Admin registered (first-user admin grant applied)\x1b[0m");
            Ok(())
        }
        Err(e)
            if api_error(&e)
                .is_some_and(|a| a.status == 403 && a.body.contains("setup_code_required")) =>
        {
            bail!(
                "The server does not count this as its own machine (another host, a proxy, or Docker's network) and has no account yet: set OCTIPUS_SETUP_CODE to the setup code in its log (\"No account yet\"), or run setup on the server itself."
            )
        }
        Err(e) if api_error(&e).is_some_and(|a| a.status == 409 || a.status == 403) => {
            println!("Using an existing administrator account…");
            login_as_admin(api, env, user, pass).await
        }
        Err(e) => Err(anyhow::anyhow!(admin_register_hint(&e, email))),
    }
}

async fn provider_step(api: &mut Api, env: &Env) -> anyhow::Result<&'static str> {
    let id = setup_var(env, "PROVIDER").unwrap_or("openai");
    let &(id, label, default_model, requires_key) = PROVIDERS
        .iter()
        .find(|p| p.0 == id)
        .with_context(|| format!("Unknown provider: {id}"))?;
    let key = env
        .get("OCTIPUS_SETUP_API_KEY")
        .cloned()
        .unwrap_or_default();
    if requires_key && key.trim().is_empty() {
        bail!("OCTIPUS_SETUP_API_KEY is required for {label}.");
    }
    let model = setup_var(env, "MODEL").unwrap_or(default_model);
    let base_url = setup_var(env, "BASE_URL").unwrap_or("");
    println!("Wiring provider \"{id}\"…");
    let mut batch = serde_json::Map::new();
    match id {
        "ollama" => {
            batch.insert("ollama.defaultModel".into(), model.into());
            batch.insert(
                "ollama.url".into(),
                (if base_url.is_empty() {
                    "http://localhost:11434"
                } else {
                    base_url
                })
                .into(),
            );
        }
        "litellm" => {
            batch.insert(
                "litellm.proxyUrl".into(),
                (if base_url.is_empty() {
                    "http://localhost:4000"
                } else {
                    base_url
                })
                .into(),
            );
            if !key.is_empty() {
                batch.insert("litellm.apiKey".into(), key.clone().into());
            }
        }
        _ if requires_key && !key.is_empty() => {
            batch.insert(format!("{id}.apiKey"), key.clone().into());
        }
        _ => {}
    }
    let saved = api
        .put("/api/settings/batch", &json!({ "settings": batch }))
        .await
        .and_then(|saved| {
            let problems: Vec<String> = match (saved["errors"].as_object(), saved["error"].as_str())
            {
                (Some(errs), _) => errs
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or_default()))
                    .collect(),
                (None, Some(e)) => vec![e.to_owned()],
                _ => vec![],
            };
            if problems.is_empty() {
                Ok(())
            } else {
                Err(anyhow::anyhow!(problems.join("; ")))
            }
        });
    if let Err(e) = saved {
        bail!("Could not save provider settings: {e}");
    }
    ok(&format!("Provider configured (default model: {model})"));
    let name = format!("{id} {model}");
    let registered = async {
        let mut body = json!({ "name": name, "provider": id, "modelId": model });
        if !base_url.is_empty() {
            body["endpoint"] = base_url.into();
        }
        register_model(api, &body).await?;
        let bound = api
            .post("/api/topics/assign-all", &json!({ "model": name }))
            .await?;
        if let Some(e) = bound["error"].as_str() {
            bail!("{e}");
        }
        Ok(bound["topics"].as_array().map_or(0, Vec::len))
    }
    .await;
    match registered {
        Ok(n) => ok(&format!(
            "Registered \"{name}\" as the default model for all {n} text topics"
        )),
        Err(e) => bail!("Could not register the default model: {}", message(&e)),
    }
    Ok(id)
}

async fn capabilities_step(api: &mut Api, env: &Env) {
    let caps = match api.get("/api/capabilities").await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(e) => {
            warn(&format!("Could not list capabilities: {e}"));
            Vec::new()
        }
    };
    let installer =
        |c: &Value| matches!(c["installerKind"].as_str(), Some("node-exec" | "bun-exec"));
    let id = |c: &Value| c["toolId"].as_str().unwrap_or_default().to_owned();
    let unavailable = || caps.iter().filter(|c| c["available"] != Value::Bool(true));
    let missing: Vec<String> = unavailable().filter(|c| installer(c)).map(id).collect();
    let configurable: Vec<String> = unavailable().filter(|c| !installer(c)).map(id).collect();
    if !configurable.is_empty() {
        gray(&format!(
            "{} capabilities are configured later in the UI (no installer): {}",
            configurable.len(),
            configurable.join(", ")
        ));
    }
    let picks: Vec<String> = match setup_var(env, "INSTALL_CAPS") {
        _ if missing.is_empty() => vec![],
        None => vec![],
        Some("all") => missing.clone(),
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|s| missing.iter().any(|m| m == s))
            .map(str::to_owned)
            .collect(),
    };
    for cap in picks {
        println!("Installing capability \"{cap}\"…");
        match api
            .post(&format!("/api/capabilities/{cap}/install"), &json!({}))
            .await
        {
            Ok(r) => {
                let mark = if r["ok"] == Value::Bool(true) {
                    "\x1b[32m✓\x1b[0m"
                } else {
                    "\x1b[33m!\x1b[0m"
                };
                println!("  {mark} {}", r["detail"].as_str().unwrap_or_default());
            }
            Err(e) => println!("  \x1b[33m! install failed: {e}\x1b[0m"),
        }
    }
}

fn topic_primary(topics: &Value, value: &str) -> Option<String> {
    let list = topics.as_array().or_else(|| topics["topics"].as_array())?;
    list.iter()
        .find(|t| t["value"] == value)
        .and_then(|t| t["primaryModel"].as_str().map(str::to_owned))
}

async fn embedding_step(api: &mut Api, env: &Env) {
    let engine = api.get("/api/local-engine").await.ok();
    let topics = api.get("/api/topics").await.ok();
    let (Some(engine), Some(topics)) = (engine, topics) else {
        gray(
            "Search & memory: skipped (could not check the embedding lane). Set it later on the Topics page.",
        );
        return;
    };
    if engine["embeddingBound"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
        || topic_primary(&topics, "embedding").is_some_and(|s| !s.is_empty())
    {
        return;
    }
    // Node asks whether Ollama is reachable to offer it in the prompt.
    let _ = api.get("/api/onboarding").await;
    let choice = setup_var(env, "EMBEDDING").map_or("skip", str::trim);
    let choice = if choice.is_empty() { "skip" } else { choice };
    if choice == "skip" {
        return;
    }
    let result: anyhow::Result<()> = async {
        if choice == "local" {
            if engine["platform"].is_null() {
                warn("Search: no local engine build exists for this machine; skipped.");
                return Ok(());
            }
            api.post("/api/local-engine/install", &json!({})).await?;
            let mut last = String::new();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let state = api.get("/api/local-engine").await?;
                let job = &state["job"];
                if job.is_null() {
                    return Ok(());
                }
                let job_stage = job["stage"].as_str().unwrap_or_default();
                let text = job["statusText"].as_str().unwrap_or_default();
                let line = if matches!(job_stage, "engine" | "model") { format!("{text} {}%", job["percent"]) } else { text.to_owned() };
                if line != last {
                    gray(&format!("  {line}"));
                    last = line;
                }
                if job_stage == "error" {
                    bail!("{}", job["error"].as_str().unwrap_or("install failed"));
                }
                if job_stage == "done" {
                    ok(&format!("Search: {text}"));
                    if let Some(n) = job["note"].as_str() {
                        gray(&format!("  {n}"));
                    }
                    return Ok(());
                }
            }
        }
        let (p, model) = match choice {
            "openai" => ("openai", "text-embedding-3-small"),
            "ollama" => ("ollama", "nomic-embed-text"),
            _ => {
                warn(&format!("Search: unknown choice \"{choice}\" (local, ollama or openai); skipped."));
                return Ok(());
            }
        };
        let name = format!("{p} {model}");
        let body = json!({ "name": name, "provider": p, "modelId": model, "supportsTools": false, "supportsStreaming": false });
        register_model(api, &body).await?;
        api.put("/api/topics/embedding/binding", &json!({ "primaryModel": name })).await?;
        ok(&format!("Search: \"{name}\" is the embedding model."));
        if p == "ollama" {
            gray("  → Run `ollama pull nomic-embed-text` on your Ollama server if it is not there yet.");
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        warn(&format!("Search not set up: {}", message(&e)));
    }
}

async fn image_step(api: &mut Api, env: &Env, provider: &str) {
    let Some(model) = setup_var(env, "IMAGE_MODEL")
        .map(str::trim)
        .filter(|m| !m.is_empty())
    else {
        return;
    };
    if !IMAGE_MODELS.iter().any(|(p, _)| *p == provider) {
        warn(&format!(
            "Image generation: {provider} has no image models here; skipped (bind one on the Topics page)."
        ));
        return;
    }
    let name = format!("{provider} {model}");
    let result: anyhow::Result<()> = async {
        let previous = match api.get("/api/topics").await {
            Ok(t) => topic_primary(&t, "image_generation"),
            Err(_) => None,
        };
        let body = json!({ "name": name, "provider": provider, "modelId": model, "supportsTools": false, "supportsStreaming": false });
        register_model(api, &body).await?;
        let mut binding = json!({ "primaryModel": name });
        if let Some(prev) = previous.filter(|p| *p != name) {
            binding["backupModel"] = prev.into();
        }
        api.put("/api/topics/image_generation/binding", &binding).await?;
        ok(&format!("Image generation: \"{name}\" bound."));
        Ok(())
    }
    .await;
    if let Err(e) = result {
        warn(&format!("Image generation not set up: {}", message(&e)));
    }
}

/// `runApiPhase`, non-interactive.
///
/// # Errors
/// What Node's wizard throws on: admin, provider, model or completion.
pub async fn api_phase(base: &str, env: &Env) -> anyhow::Result<()> {
    let mut api = Api::new(base)?;
    admin_step(&mut api, env).await?;
    let provider = provider_step(&mut api, env).await?;
    if env.get("OCTIPUS_SETUP_RECOMMEND").map(String::as_str) == Some("1") {
        warn(
            "Hardware model recommendation is not in the Rust setup yet: open the web Models page.",
        );
    } else {
        println!(
            "\x1b[90m· Tip: open the web Models page for \"Recommended for your hardware\" to install a local model.\x1b[0m"
        );
    }
    capabilities_step(&mut api, env).await;
    embedding_step(&mut api, env).await;
    if matches!(
        env.get("OCTIPUS_SETUP_INSTALL_VOICE").map(String::as_str),
        Some("1" | "true")
    ) {
        warn(
            "Voice: the local voice install is not in the Rust setup yet; run `octi setup` (Node) or set it in Settings → Voice.",
        );
    }
    image_step(&mut api, env, provider).await;
    let done = api.post("/api/settings/setup-complete", &json!({})).await?;
    if done["success"] != Value::Bool(true) {
        bail!(
            "{}",
            done["error"]
                .as_str()
                .unwrap_or("Could not mark setup complete")
        );
    }
    Ok(())
}

/// What `buildEnv` writes.
#[derive(Debug, Clone)]
pub struct Bootstrap {
    pub storage_mode: String,
    pub database_url: String,
    pub data_dir: String,
    pub api_host: String,
    pub api_port: String,
}

/// `{ masterKey, jwtSecret, sessionSecret }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Secrets {
    pub master_key: String,
    pub jwt_secret: String,
    pub session_secret: String,
}

/// `buildEnv` (no bootstrap provider: the wizard never sets one).
#[must_use]
pub fn build_env(cfg: &Bootstrap, s: &Secrets, now_iso: &str) -> String {
    let mut lines = vec![
        "# Octipus bootstrap — secrets and pre-DB targets only.".to_owned(),
        "# Everything else lives in the DB after first boot.".to_owned(),
        format!("# Generated by `octi setup` on {now_iso}."),
        String::new(),
        format!("MASTER_KEY={}", s.master_key),
        format!("JWT_SECRET={}", s.jwt_secret),
        format!("SESSION_SECRET={}", s.session_secret),
        String::new(),
        format!("STORAGE_MODE={}", cfg.storage_mode),
    ];
    if cfg.storage_mode == "external" {
        lines.push(format!("DATABASE_URL={}", cfg.database_url));
    } else {
        lines.push(format!("DATA_DIR={}", cfg.data_dir));
    }
    lines.extend([
        String::new(),
        format!("API_HOST={}", cfg.api_host),
        format!("API_PORT={}", cfg.api_port),
        String::new(),
    ]);
    lines.join("\n")
}

/// `node:util.parseEnv`, as far as `.env` files written here go:
/// `KEY=value`, optional quotes, `#` comments.
fn parse_env(text: &str) -> std::collections::HashMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let l = l
                .trim_start()
                .strip_prefix("export ")
                .unwrap_or(l.trim_start());
            if l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = if v.len() >= 2
                && (v.starts_with('"') && v.ends_with('"')
                    || v.starts_with('\'') && v.ends_with('\''))
            {
                &v[1..v.len() - 1]
            } else {
                v.split(" #").next().unwrap_or(v).trim_end()
            };
            Some((k.trim().to_owned(), v.to_owned()))
        })
        .collect()
}

/// `readExistingSecrets`.
#[must_use]
pub fn existing_secrets(text: &str) -> Option<Secrets> {
    let env = parse_env(text);
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
    Some(Secrets {
        master_key: get("MASTER_KEY")?,
        jwt_secret: get("JWT_SECRET")?,
        session_secret: get("SESSION_SECRET")?,
    })
}

/// `generateSecureKey`: 32 random bytes, base64.
///
/// # Errors
/// No randomness from the OS.
pub fn secure_key() -> anyhow::Result<String> {
    let bytes = octipus_security::crypto::random_bytes::<32>()?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn write_env(path: &Path, text: Option<&str>) -> std::io::Result<()> {
    if let Some(text) = text {
        std::fs::write(path, text)?;
    }
    // ponytail: Windows keeps the profile directory's ACL (owner-only by
    // default); set an explicit ACL if .env ever lives elsewhere.
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

/// The `setup` subcommand. Returns the exit code.
pub async fn main(project: &Path, env: &Env, args: &[String]) -> i32 {
    match run(project, env, args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn run(project: &Path, env: &Env, args: &[String]) -> anyhow::Result<i32> {
    let remote = args
        .iter()
        .position(|a| a == "--remote")
        .map(|i| args.get(i + 1).cloned());
    let non_interactive = args.iter().any(|a| a == "--non-interactive")
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || env.get("CI").is_some_and(|v| !v.is_empty());
    match remote {
        Some(None) => bail!("--remote requires an http(s) URL."),
        Some(Some(url)) => {
            println!("octi setup --remote {url}");
            println!("(local .env unchanged; configuring remote backend)\n");
            api_phase(&url, env).await?;
            return Ok(0);
        }
        None => {}
    }
    if !non_interactive {
        eprintln!(
            "The interactive setup wizard is not in the Rust build yet: run `octi setup`, or `octipus setup --non-interactive` with OCTIPUS_SETUP_* variables (docs in scripts/setup-wizard.ts)."
        );
        return Ok(1);
    }
    let env_path = project.join(".env");
    let existing_text = std::fs::read_to_string(&env_path).ok();
    let existing = existing_text.as_deref().and_then(existing_secrets);
    if existing_text.is_some() && existing.is_none() {
        eprintln!(
            ".env exists but is missing MASTER_KEY/JWT_SECRET/SESSION_SECRET. Back it up and delete it before rerunning so fresh secrets can be generated."
        );
        return Ok(1);
    }
    let home = env.get("HOME").cloned().unwrap_or_default();
    let default_data = format!("{home}/.octipus/data");
    let (cfg, secrets) = if let (Some(text), Some(secrets)) = (&existing_text, &existing) {
        println!("\x1b[2m(reusing existing secrets from .env)\x1b[0m");
        let saved = parse_env(text);
        let get = |k: &str| saved.get(k).filter(|v| !v.is_empty()).cloned();
        let cfg = Bootstrap {
            storage_mode: if get("STORAGE_MODE").as_deref() == Some("external") {
                "external".into()
            } else {
                "embedded".into()
            },
            database_url: get("DATABASE_URL").unwrap_or_default(),
            data_dir: get("DATA_DIR").unwrap_or(default_data),
            api_host: get("API_HOST")
                .or_else(|| get("HOST"))
                .unwrap_or_else(|| "127.0.0.1".into()),
            api_port: get("API_PORT")
                .or_else(|| get("PORT"))
                .unwrap_or_else(|| "3005".into()),
        };
        println!(
            "Reusing existing storage and server configuration. Edit .env explicitly to change it."
        );
        (cfg, secrets.clone())
    } else {
        fresh_config(env, default_data)?
    };
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let text = build_env(&cfg, &secrets, &now);
    write_env(&env_path, existing.is_none().then_some(text.as_str()))?;
    println!("\n\x1b[32m✓ Wrote .env (secrets only — everything else lives in the DB)\x1b[0m");
    println!("Booting backend (runs migrations + seeds — may take ~30s on first boot)…");
    let backend = boot_backend(project, &cfg, &secrets).await?;
    let url = format!("http://{}:{}", cfg.api_host, cfg.api_port);
    println!("\x1b[32m✓ Backend healthy at {url}\x1b[0m");
    let result = api_phase(&url, env).await;
    println!("Shutting down setup backend…");
    shutdown(backend);
    result?;
    println!("\n\x1b[1;32mSetup complete.\x1b[0m");
    println!(
        "  Open the web app: the setup guide on the home page sets Octipus up for what you do"
    );
    println!("  (coding agents, your mailbox, a chat, separate areas of work).");
    println!(
        "  octi start web     # backend, then the web app it serves (localhost:3005 by default)"
    );
    println!("  octi tui           # terminal chat");
    println!("  octi capabilities  # install optional tools (browser, MCP, …)\n");
    Ok(0)
}

/// Embedded where the binary carries the Postgres bundle (`bin/octipus`
/// `build.rs` pins Linux `x86_64` only), else an external server.
// ponytail: mirrors build.rs PINS; extend both together.
const DEFAULT_STORAGE: &str = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "embedded"
} else {
    "external"
};

/// `runPreBackend` without prompts: `OCTIPUS_SETUP_*` and fresh secrets.
fn fresh_config(env: &Env, default_data: String) -> anyhow::Result<(Bootstrap, Secrets)> {
    let storage_mode = setup_var(env, "STORAGE")
        .unwrap_or(DEFAULT_STORAGE)
        .to_owned();
    // Before anything is written: an empty bundle would fail only at migrate.
    if let Some(msg) = unsupported_storage(&storage_mode, DEFAULT_STORAGE == "embedded") {
        bail!(msg);
    }
    let cfg = Bootstrap {
        database_url: if storage_mode == "external" {
            setup_var(env, "DATABASE_URL")
                .unwrap_or("postgresql://octipus:octipus@localhost:5432/octipus")
                .into()
        } else {
            String::new()
        },
        data_dir: setup_var(env, "DATA_DIR").map_or(default_data, str::to_owned),
        api_port: setup_var(env, "API_PORT").unwrap_or("3005").into(),
        api_host: setup_var(env, "API_HOST").unwrap_or("127.0.0.1").into(),
        storage_mode,
    };
    let secrets = Secrets {
        master_key: secure_key()?,
        jwt_secret: secure_key()?,
        session_secret: secure_key()?,
    };
    Ok((cfg, secrets))
}

/// Why `mode` cannot run on this build, if it cannot (`embedded_ok`: the
/// binary carries the Postgres bundle).
fn unsupported_storage(mode: &str, embedded_ok: bool) -> Option<String> {
    (mode == "embedded" && !embedded_ok).then(|| {
        format!(
            "Embedded storage is not available on {} {}: this build carries no Postgres bundle. \
             Set OCTIPUS_SETUP_STORAGE=external and OCTIPUS_SETUP_DATABASE_URL to a PostgreSQL with pgvector.",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

/// The setup inputs (`OCTIPUS_SETUP_*`: admin account, provider API key,
/// database URL) stay with setup; `migrate`, `seed` and `serve` get only the
/// settings passed explicitly.
fn strip_setup_env(c: &mut std::process::Command, keys: impl Iterator<Item = std::ffi::OsString>) {
    for k in keys {
        if k.to_string_lossy().starts_with("OCTIPUS_SETUP_") {
            c.env_remove(k);
        }
    }
}

/// `bootBackend`: this binary's `migrate` and `seed` (Node's boot did both;
/// `serve` does neither), then `serve` with the new settings, until
/// `/api/health` answers.
async fn boot_backend(
    project: &Path,
    cfg: &Bootstrap,
    s: &Secrets,
) -> anyhow::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    let command = |sub: &str| {
        let mut c = std::process::Command::new(&exe);
        c.arg(sub)
            .current_dir(project)
            .envs([
                ("API_HOST", cfg.api_host.as_str()),
                ("API_PORT", cfg.api_port.as_str()),
                ("STORAGE_MODE", cfg.storage_mode.as_str()),
                ("DATA_DIR", cfg.data_dir.as_str()),
                ("DATABASE_URL", cfg.database_url.as_str()),
                ("MASTER_KEY", s.master_key.as_str()),
                ("JWT_SECRET", s.jwt_secret.as_str()),
                ("SESSION_SECRET", s.session_secret.as_str()),
            ])
            .stdin(std::process::Stdio::null());
        strip_setup_env(&mut c, std::env::vars_os().map(|(k, _)| k));
        c
    };
    for sub in ["migrate", "seed"] {
        let status = command(sub).status()?;
        if !status.success() {
            bail!("octipus {sub} failed ({status})");
        }
    }
    let mut child = command("serve").spawn()?;
    let url = format!("http://{}:{}/api/health", cfg.api_host, cfg.api_port);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let deadline = Instant::now() + Duration::from_mins(2);
    while Instant::now() < deadline {
        if http
            .get(&url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Ok(child);
        }
        if let Some(status) = child.try_wait()? {
            bail!("Backend exited before it was healthy ({status})");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    shutdown(child);
    bail!("Backend did not become healthy at {url} within 120s")
}

/// SIGTERM, so the backend stops its embedded Postgres; Windows has no
/// SIGTERM, there the process is terminated.
fn shutdown(mut child: std::process::Child) {
    #[cfg(unix)]
    let _ = std::process::Command::new("kill")
        .arg(child.id().to_string())
        .status();
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_round_trips_its_secrets() {
        let s = Secrets {
            master_key: "m".into(),
            jwt_secret: "j".into(),
            session_secret: "s".into(),
        };
        let cfg = Bootstrap {
            storage_mode: "external".into(),
            database_url: "postgres://x".into(),
            data_dir: String::new(),
            api_host: "127.0.0.1".into(),
            api_port: "3005".into(),
        };
        let text = build_env(&cfg, &s, "T");
        assert_eq!(existing_secrets(&text), Some(s));
        assert!(text.ends_with("API_PORT=3005\n"));
        assert_eq!(existing_secrets("MASTER_KEY=a\nJWT_SECRET=b\n"), None);
    }

    #[test]
    fn embedded_storage_is_refused_without_a_bundle() {
        assert!(
            unsupported_storage("embedded", false)
                .is_some_and(|m| m.contains("OCTIPUS_SETUP_STORAGE=external"))
        );
        assert_eq!(unsupported_storage("embedded", true), None);
        assert_eq!(unsupported_storage("external", false), None);
    }

    #[test]
    fn backend_children_do_not_inherit_setup_secrets() {
        let mut c = std::process::Command::new("true");
        let keys = [
            "OCTIPUS_SETUP_ADMIN_PASS",
            "OCTIPUS_SETUP_API_KEY",
            "OCTIPUS_SETUP_DATABASE_URL",
            "PATH",
        ];
        strip_setup_env(&mut c, keys.iter().map(std::ffi::OsString::from));
        let removed: Vec<_> = c
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_owned())
            .collect();
        assert_eq!(removed, &keys[..3]);
    }
}
