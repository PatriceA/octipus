//! `octipus doctor [--json]`: `scripts/doctor.ts`, same checks, names,
//! details, hints, JSON shape and exit codes (0 ok, 1 a critical check
//! failed, 2 bad arguments).
//!
//! Not carried over: `Node runtime` and `MCP server` (the Rust binary needs
//! no Node and carries the MCP server), and `Local embedding engine`, whose
//! install layout is ported with the local engine (plan item 250b0191).
//! Embedded storage is the bundled Postgres here, not PGlite.

use std::path::Path;
use std::time::Duration;

use octipus_core::config::Env;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
    pub critical: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub ok: usize,
    pub warn: usize,
    pub fail: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub ok: bool,
    pub checks: Vec<Check>,
    pub summary: Summary,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>, critical: bool) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
        critical,
        hint: None,
    }
}

impl Check {
    fn hint(mut self, h: impl Into<String>) -> Self {
        self.hint = Some(h.into());
        self
    }
}

/// `/^KEY=(.+)/m` over the `.env` text (one line, `.` stops at `\n`).
fn env_line<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        l.strip_prefix(key)?
            .strip_prefix('=')
            .filter(|v| !v.is_empty())
    })
}

fn client(timeout_ms: u64) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .build()
        .ok()
}

/// The message Node's `fetch` gives for the same failure.
fn fetch_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "The operation was aborted due to timeout".into()
    } else {
        "fetch failed".into()
    }
}

/// `httpReachable`: any answer below 500.
async fn http_reachable(url: &str, timeout_ms: u64) -> bool {
    let Some(c) = client(timeout_ms) else {
        return false;
    };
    c.get(url)
        .send()
        .await
        .is_ok_and(|r| r.status().as_u16() < 500)
}

async fn tcp_reachable(host: &str, port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(
        tokio::time::timeout(Duration::from_millis(1500), connect).await,
        Ok(Ok(_))
    )
}

async fn get(
    url: &str,
    token: Option<&String>,
    timeout_ms: u64,
) -> Result<reqwest::Response, String> {
    let c = client(timeout_ms).ok_or_else(|| "fetch failed".to_owned())?;
    let mut req = c.get(url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.map_err(|e| fetch_error(&e))
}

fn on_path(env: &Env, bin: &str) -> bool {
    env.get("PATH")
        .is_some_and(|p| std::env::split_paths(p).any(|d| d.join(bin).is_file()))
}

fn env_file(project: &Path) -> Option<String> {
    std::fs::read_to_string(project.join(".env")).ok()
}

fn check_env_file(project: &Path) -> Check {
    let Some(text) = env_file(project) else {
        return check("Bootstrap .env", Status::Fail, ".env not found", true)
            .hint("Run `npm run setup` (or `octi init`) to generate one.");
    };
    let missing: Vec<&str> = ["MASTER_KEY", "JWT_SECRET", "SESSION_SECRET"]
        .into_iter()
        .filter(|k| env_line(&text, k).is_none())
        .collect();
    if !missing.is_empty() {
        return check(
            "Bootstrap .env",
            Status::Fail,
            format!("Missing required keys: {}", missing.join(", ")),
            true,
        )
        .hint("Re-run `npm run setup` — security keys are auto-generated.");
    }
    check(
        "Bootstrap .env",
        Status::Ok,
        "present, all required keys set",
        true,
    )
}

fn check_vault_keys(project: &Path) -> Check {
    let Some(text) = env_file(project) else {
        return check("Vault keys", Status::Warn, ".env not found", false);
    };
    let key = env_line(&text, "MASTER_KEY").map_or("", str::trim);
    let len = key.encode_utf16().count();
    if (40..=60).contains(&len) {
        return check(
            "Vault keys",
            Status::Ok,
            "MASTER_KEY present and well-formed",
            true,
        );
    }
    check("Vault keys", Status::Fail, format!("MASTER_KEY length {len} (expected ~44)"), true).hint(
        "Re-run `npm run setup` to regenerate. Existing vault entries become unrecoverable if the key is rotated.",
    )
}

fn check_shell_sandbox(project: &Path, env: &Env) -> Check {
    let text = env_file(project).unwrap_or_default();
    let mode = env_line(&text, "SHELL_SANDBOX").map_or("auto", str::trim);
    let mode = if mode.is_empty() { "auto" } else { mode };
    let runner = ["bwrap", "firejail"].into_iter().find(|r| on_path(env, r));
    if mode == "off" {
        return match runner {
            Some(r) => check("Shell sandbox", Status::Warn, format!("off — but {r} is installed, so commands could be confined"), false)
                .hint("Set SHELL_SANDBOX=auto to confine shell commands to a read-only OS and a writable workspace. Commands that need the internet must pass network:true."),
            None => check("Shell sandbox", Status::Warn, "off (no bwrap/firejail installed either)", false)
                .hint("Install bubblewrap (`bwrap`) or firejail, then set SHELL_SANDBOX=auto."),
        };
    }
    let Some(runner) = runner else {
        let required = mode == "required";
        return check(
            "Shell sandbox",
            if required { Status::Fail } else { Status::Warn },
            format!("{mode} — but no bwrap/firejail on PATH"),
            required,
        )
        .hint(if required {
            "Every shell command will be refused until a runner is installed."
        } else {
            "Commands run UNCONFINED until a runner is installed."
        });
    };
    check(
        "Shell sandbox",
        Status::Ok,
        format!("{mode}, using {runner}"),
        false,
    )
}

fn check_storage_mode(project: &Path, home: &str) -> Check {
    let Some(text) = env_file(project) else {
        return check(
            "Storage mode",
            Status::Warn,
            "unknown (.env missing)",
            false,
        );
    };
    // `/^STORAGE_MODE=(\w+)/m`
    let mode: String = env_line(&text, "STORAGE_MODE")
        .map(|v| {
            v.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .filter(|m: &String| !m.is_empty())
        .unwrap_or_else(|| "external".into());
    if mode == "embedded" {
        let dir = env_line(&text, "DATA_DIR")
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map_or_else(|| format!("{home}/.octipus/data"), str::to_owned);
        return check(
            "Storage mode",
            Status::Ok,
            format!("embedded (bundled Postgres, {dir})"),
            false,
        );
    }
    let set = env_line(&text, "DATABASE_URL").is_some_and(|v| !v.trim().is_empty());
    let c = check(
        "Storage mode",
        if set { Status::Ok } else { Status::Warn },
        format!("external (db: {})", if set { "set" } else { "unset" }),
        false,
    );
    if set {
        c
    } else {
        c.hint("External mode needs DATABASE_URL — switch to embedded or set the URL.")
    }
}

/// The base persona's `name`, `id` and `tone`.
// ponytail: checks the fields the report prints, not the whole zod Persona
// schema; a persona the loader rejects for another field reads as ok here.
fn check_base_persona(project: &Path) -> Check {
    let path = project.join("personas/octipus.yaml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return check("Base persona", Status::Fail, "personas/octipus.yaml missing", true)
            .hint("The base persona is required — restore from the repo (`git checkout personas/octipus.yaml`).");
    };
    let fail = |m: String| {
        check(
            "Base persona",
            Status::Fail,
            format!("parse error: {m}"),
            true,
        )
        .hint("Check personas/octipus.yaml for syntax errors.")
    };
    let doc = match yaml_rust2::YamlLoader::load_from_str(&text) {
        Ok(mut docs) if !docs.is_empty() => docs.swap_remove(0),
        Ok(_) => return fail("empty document".into()),
        Err(e) => return fail(e.to_string()),
    };
    let field = |k: &str| doc[k].as_str().map(str::to_owned);
    match (field("name"), field("id"), field("tone")) {
        (Some(name), Some(id), Some(tone)) => check(
            "Base persona",
            Status::Ok,
            format!("{name} ({id}, tone={tone})"),
            true,
        ),
        _ => fail(format!(
            "Invalid persona at {}: name, id and tone are required",
            path.display()
        )),
    }
}

fn check_octipus_home(home: &str) -> Check {
    let dir = format!("{home}/.octipus");
    if Path::new(&dir).exists() {
        return check("State directory", Status::Ok, dir, false);
    }
    check(
        "State directory",
        Status::Warn,
        format!("{dir} does not exist"),
        false,
    )
    .hint("Will be created on first `octi start` — no action needed.")
}

async fn check_ollama(env: &Env) -> Check {
    let url = env
        .get("OLLAMA_URL")
        .or_else(|| env.get("OLLAMA_HOST"))
        .filter(|v| !v.is_empty())
        .map_or("http://localhost:11434", String::as_str);
    let url = url.strip_suffix('/').unwrap_or(url);
    if !http_reachable(&format!("{url}/api/tags"), 2000).await {
        return check(
            "Ollama",
            Status::Warn,
            format!("not reachable at {url}"),
            false,
        )
        .hint("Optional — install from https://ollama.com if you want local models.");
    }
    let body = match get(&format!("{url}/api/tags"), None, 30_000).await {
        Ok(r) => r
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    match body {
        Err(e) => check("Ollama", Status::Warn, format!("probe failed: {e}"), false),
        Ok(v) => match v["models"].as_array().map_or(0, Vec::len) {
            0 => check(
                "Ollama",
                Status::Warn,
                format!("reachable at {url}, no models pulled"),
                false,
            )
            .hint("Run `ollama pull llama3.2:3b` for a small default model."),
            n => check(
                "Ollama",
                Status::Ok,
                format!(
                    "reachable at {url}, {n} model{}",
                    if n == 1 { "" } else { "s" }
                ),
                false,
            ),
        },
    }
}

async fn check_litellm(env: &Env) -> Check {
    let configured = ["LITELLM_URL", "LITELLM_PROXY_URL", "LITELLM_BASE_URL"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()));
    let url = configured.map_or("http://localhost:4000", String::as_str);
    let url = url.strip_suffix('/').unwrap_or(url);
    let reachable = http_reachable(&format!("{url}/health"), 2000).await;
    if configured.is_none() && !reachable {
        return check(
            "LiteLLM proxy",
            Status::Warn,
            "not configured (optional)",
            false,
        );
    }
    if reachable {
        let note = if configured.is_some() {
            ""
        } else {
            " (runtime default; Settings → LiteLLM overrides)"
        };
        return check(
            "LiteLLM proxy",
            Status::Ok,
            format!("reachable at {url}{note}"),
            false,
        );
    }
    check(
        "LiteLLM proxy",
        Status::Warn,
        format!("unreachable at {url}"),
        false,
    )
    .hint("Start the LiteLLM proxy or update LITELLM_URL.")
}

async fn check_postgres(env: &Env) -> Check {
    if env.get("STORAGE_MODE").map_or("external", String::as_str) == "embedded" {
        return check(
            "PostgreSQL",
            Status::Ok,
            "embedded mode, not required",
            false,
        );
    }
    let parsed = env
        .get("DATABASE_URL")
        .and_then(|u| url::Url::parse(u).ok());
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str().map(str::to_owned))
        .filter(|h| !h.is_empty());
    let host = host.unwrap_or_else(|| "localhost".into());
    // `new URL` keeps IPv6 hosts in brackets; the socket needs them bare.
    let bare = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = parsed.as_ref().and_then(url::Url::port).unwrap_or(5432);
    let ok = tcp_reachable(&bare, port).await;
    let c = check(
        "PostgreSQL",
        if ok { Status::Ok } else { Status::Warn },
        format!(
            "{} on {host}:{port}",
            if ok { "reachable" } else { "not reachable" }
        ),
        false,
    );
    if ok {
        c
    } else {
        c.hint("Start PostgreSQL (check DATABASE_URL) or switch to STORAGE_MODE=embedded.")
    }
}

fn api_base(env: &Env) -> String {
    let port = ["API_PORT", "PORT"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()));
    format!("http://localhost:{}", port.map_or("3005", String::as_str))
}

async fn check_model_providers(env: &Env) -> Check {
    const NAME: &str = "Model providers";
    let res = get(
        &format!("{}/api/health/models", api_base(env)),
        env.get("OCTIPUS_TOKEN"),
        5000,
    )
    .await;
    let body = match res {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
            return check(NAME, Status::Warn, "backend up; provider status needs an admin token", false)
                .hint("Set OCTIPUS_TOKEN to an admin API token (Settings → API Tokens) to check provider keys.");
        }
        Ok(r) if !r.status().is_success() => Err(format!("HTTP {}", r.status().as_u16())),
        Ok(r) => r
            .json::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    let body = match body {
        Ok(b) => b,
        Err(e) => {
            return check(
                NAME,
                Status::Warn,
                format!("backend not running ({e}) — start it to verify provider keys"),
                false,
            );
        }
    };
    let rows = body["providers"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return check(
            NAME,
            Status::Warn,
            "backend up, no models registered",
            false,
        )
        .hint("Run `octi setup` or add a model on the Models page.");
    }
    let s = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or_default().to_owned();
    let bad = rows.iter().any(|r| s(r, "status") != "healthy");
    let detail = rows
        .iter()
        .map(|r| {
            let st = s(r, "status");
            if st == "healthy" {
                s(r, "provider")
            } else {
                format!("{} ({st})", s(r, "provider"))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let c = check(
        NAME,
        if bad { Status::Warn } else { Status::Ok },
        detail,
        false,
    );
    if bad {
        c.hint("Unhealthy usually means a wrong key or an unreachable endpoint — check Settings → Secrets and the dashboard health card.")
    } else {
        c
    }
}

async fn check_backend(env: &Env) -> Check {
    let port = ["API_PORT", "PORT"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()));
    let port = port.map_or("3005", String::as_str);
    if http_reachable(&format!("{}/api/health", api_base(env)), 1500).await {
        return check("Backend", Status::Ok, format!("up on :{port}"), false);
    }
    check(
        "Backend",
        Status::Warn,
        format!("not running on :{port}"),
        false,
    )
    .hint("Run `octi start` or `npm run dev` to launch.")
}

async fn check_capabilities(env: &Env) -> Check {
    const NAME: &str = "Capabilities";
    let rows = match get(&format!("{}/api/capabilities", api_base(env)), None, 2000).await {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
            return check(NAME, Status::Warn, "backend up — capability state needs a login", false)
                .hint("See Settings → Capabilities in the web UI, or `octi capabilities` after logging in.");
        }
        Ok(r) if !r.status().is_success() => Err(format!("HTTP {}", r.status().as_u16())),
        Ok(r) => r
            .json::<Vec<serde_json::Value>>()
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            return check(
                NAME,
                Status::Warn,
                format!("backend unreachable ({e}) — cannot read capability state"),
                false,
            )
            .hint("Start the backend (`octi start`) to populate /api/capabilities.");
        }
    };
    if rows.is_empty() {
        return check(
            NAME,
            Status::Warn,
            "no rows — backend probed but registry empty?",
            false,
        );
    }
    let ids = |avail: bool| -> Vec<String> {
        rows.iter()
            .filter(|r| (r["available"].as_bool() == Some(true)) == avail)
            .map(|r| r["toolId"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let (installed, missing) = (ids(true), ids(false));
    if missing.is_empty() {
        return check(
            NAME,
            Status::Ok,
            format!("all installed: {}", installed.join(", ")),
            false,
        );
    }
    let installed = if installed.is_empty() {
        "(none)".to_owned()
    } else {
        installed.join(", ")
    };
    check(
        NAME,
        Status::Warn,
        format!("installed: {installed} · missing: {}", missing.join(", ")),
        false,
    )
    .hint(format!(
        "Install missing: {}",
        missing
            .iter()
            .map(|m| format!("octi capabilities install {m}"))
            .collect::<Vec<_>>()
            .join(" · ")
    ))
}

async fn check_browser_extension(env: &Env, home: &str) -> Check {
    let dir = format!("{home}/.octipus/browser-extension");
    let has_dir = Path::new(&dir).exists();
    // `PORT || OCTIPUS_PORT`, not API_PORT: as Node's check.
    let port = ["PORT", "OCTIPUS_PORT"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()));
    let url = format!(
        "http://localhost:{}/api/health/browser-bridge",
        port.map_or("3005", String::as_str)
    );
    let connected = match get(&url, env.get("OCTIPUS_TOKEN"), 750).await {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .is_ok_and(|v| v["connected"] == serde_json::Value::Bool(true)),
        _ => false,
    };
    if connected {
        let detail = if has_dir {
            format!("connected (dir: {dir})")
        } else {
            "connected (extension loaded from store)".into()
        };
        return check("Browser extension", Status::Ok, detail, false);
    }
    if has_dir {
        return check(
            "Browser extension",
            Status::Ok,
            format!("installed at {dir}"),
            false,
        );
    }
    check("Browser extension", Status::Warn, "not installed or not connected", false).hint(
        "Optional — `npm run setup` can copy a local copy; or load the extension from the Chrome/Firefox store. Needed only for browser-handoff tools.",
    )
}

#[allow(clippy::cast_precision_loss)]
fn check_log_sanity(home: &str) -> Check {
    let file = format!("{home}/.octipus/backend.log");
    let Ok(meta) = std::fs::metadata(&file) else {
        return check(
            "Backend logs",
            Status::Warn,
            "no log yet (backend never started?)",
            false,
        );
    };
    let mb = meta.len() as f64 / (1024.0 * 1024.0);
    if mb > 500.0 {
        return check(
            "Backend logs",
            Status::Warn,
            format!("{file} is {mb:.0}MB — consider rotation"),
            false,
        );
    }
    check("Backend logs", Status::Ok, format!("{mb:.1}MB"), false)
}

/// `statfs` free space through `df -Pk` (no libc: the workspace forbids
/// unsafe code).
#[allow(clippy::cast_precision_loss)]
fn check_disk_space(home: &str) -> Check {
    let out = std::process::Command::new("df")
        .args(["-Pk", home])
        .output();
    let avail_kb = out.ok().and_then(|o| {
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.lines()
            .nth(1)?
            .split_whitespace()
            .nth(3)?
            .parse::<u64>()
            .ok()
    });
    let Some(kb) = avail_kb else {
        return check(
            "Disk space",
            Status::Warn,
            "probe failed: df gave no answer",
            false,
        );
    };
    let gb = kb as f64 / (1024.0 * 1024.0);
    if gb < 1.0 {
        return check(
            "Disk space",
            Status::Fail,
            format!("{gb:.2}GB free in {home}"),
            false,
        )
        .hint("Free up space — embedded mode + logs can hit a wall fast under 1GB.");
    }
    if gb < 5.0 {
        return check(
            "Disk space",
            Status::Warn,
            format!("{gb:.1}GB free in {home}"),
            false,
        );
    }
    check("Disk space", Status::Ok, format!("{gb:.1}GB free"), false)
}

/// `runDoctor`: every check, in Node's order. `env` is the process
/// environment with the project's `.env` under it.
pub async fn run(project: &Path, env: &Env) -> Report {
    let home = env.get("HOME").cloned().unwrap_or_default();
    let (ollama, litellm, postgres, backend, providers, caps, browser) = tokio::join!(
        check_ollama(env),
        check_litellm(env),
        check_postgres(env),
        check_backend(env),
        check_model_providers(env),
        check_capabilities(env),
        check_browser_extension(env, &home),
    );
    let checks = vec![
        check_env_file(project),
        check_vault_keys(project),
        check_shell_sandbox(project, env),
        check_storage_mode(project, &home),
        check_base_persona(project),
        check_octipus_home(&home),
        ollama,
        litellm,
        postgres,
        backend,
        providers,
        caps,
        browser,
        check_log_sanity(&home),
        check_disk_space(&home),
    ];
    let count = |s: Status| checks.iter().filter(|c| c.status == s).count();
    let summary = Summary {
        ok: count(Status::Ok),
        warn: count(Status::Warn),
        fail: count(Status::Fail),
    };
    let ok = !checks
        .iter()
        .any(|c| c.critical && c.status == Status::Fail);
    Report {
        ok,
        checks,
        summary,
    }
}

/// `renderText`; `tty` colours as Node does on a terminal.
#[must_use]
pub fn render_text(r: &Report, tty: bool) -> String {
    let color = |s: &str, code: &str| {
        if tty {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    };
    let mut lines = vec![color("Octipus doctor", "1"), String::new()];
    for c in &r.checks {
        let (glyph, code) = match c.status {
            Status::Ok => ("✓", "32"),
            Status::Warn => ("!", "33"),
            Status::Fail => ("✗", "31"),
        };
        lines.push(format!(
            "  {} {:<20} {}",
            color(glyph, code),
            c.name,
            c.detail
        ));
        if let Some(h) = c.hint.as_ref().filter(|_| c.status != Status::Ok) {
            lines.push(format!("      {} {h}", color("hint:", "2")));
        }
    }
    lines.push(String::new());
    let s = &r.summary;
    lines.push(format!(
        "Summary: {}, {}, {}",
        color(&format!("{} ok", s.ok), "32"),
        color(&format!("{} warn", s.warn), "33"),
        color(&format!("{} fail", s.fail), "31")
    ));
    if !r.ok {
        lines.push(String::new());
        lines.push(color("One or more critical checks failed.", "31"));
    }
    lines.join("\n")
}

/// The `doctor` subcommand: arguments as Node's (`--json`, `--help`, other
/// `--flags` ignored, anything else exit 2). Returns the exit code.
pub async fn main(project: &Path, env: &Env, args: &[String]) -> i32 {
    use std::io::IsTerminal as _;
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: octi doctor [--json]");
        println!("  --json    Output machine-readable JSON instead of human-readable text.");
        return 0;
    }
    if let Some(a) = args.iter().find(|a| !a.starts_with("--")) {
        eprintln!("Unknown argument: {a}");
        return 2;
    }
    let report = run(project, env).await;
    if args.iter().any(|a| a == "--json") {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("doctor: {e}");
                return 1;
            }
        }
    } else {
        println!("{}", render_text(&report, std::io::stdout().is_terminal()));
    }
    i32::from(!report.ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_checks_read_the_dotenv_text() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(check_env_file(dir.path()).status, Status::Fail);
        std::fs::write(dir.path().join(".env"), "MASTER_KEY=short\nJWT_SECRET=x\n").unwrap();
        let c = check_env_file(dir.path());
        assert_eq!(c.detail, "Missing required keys: SESSION_SECRET");
        assert_eq!(
            check_vault_keys(dir.path()).detail,
            "MASTER_KEY length 5 (expected ~44)"
        );
        assert_eq!(
            check_storage_mode(dir.path(), "/h").detail,
            "external (db: unset)"
        );
    }
}
