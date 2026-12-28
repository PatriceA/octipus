//! `octipus start|stop|restart|status|logs|recovery`: the backend commands
//! of `bin/octi`, with its state files (`~/.octipus/backend.pid`,
//! `backend.log`, `web.pid`, `desktop.pid`, `supervisor.json`,
//! `recovery-token`) and its output, byte for byte where the two do the same.
//!
//! The backend `start` launches is this binary's `serve`, detached in its
//! own process group. The clients stay Node until cutover (plan §1: web/ and
//! the TUIs are unchanged): a `tui`, `web` or `desktop` target hands over to
//! `bin/octi` once the backend answers. Unix only, as `bin/octi`; Windows
//! keeps `bin/octi.cmd`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use octipus_core::config::Env;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod ssh_agent;

const RED: &str = "\x1b[0;31m";
const GREEN: &str = "\x1b[0;32m";
const YELLOW: &str = "\x1b[1;33m";
const BLUE: &str = "\x1b[0;34m";
const CYAN: &str = "\x1b[0;36m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const NC: &str = "\x1b[0m";

/// The process subcommands.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum OpsCommand {
    /// Start the backend; optionally attach a client (`tui`, `web`,
    /// `desktop`, through `bin/octi`).
    Start {
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Stop, then start again the same way.
    Restart {
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Stop all Octipus processes.
    Stop,
    /// Show running state.
    Status,
    /// Follow the backend log (`--web`: the web UI's).
    Logs {
        #[arg(long, short = 'w')]
        web: bool,
    },
    /// Recovery mode state and the recovery token.
    Recovery,
}

/// Paths and ports `bin/octi` resolves at its top.
pub struct Ctx {
    pub project: PathBuf,
    pub state: PathBuf,
    pub api_port: String,
    pub web_port: String,
    pub storage_mode: String,
    /// `OCTIPUS_INSIDE_PID`: called from a process the backend started.
    pub inside: bool,
    /// The binary that serves (`current_exe`).
    pub exe: PathBuf,
}

/// The first `KEY=` line of a `.env` text, as `grep | head -1 | cut -d= -f2-`.
fn dotenv(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .map(str::to_owned)
}

impl Ctx {
    /// `bin/octi`'s resolution: process environment, then the project's
    /// `.env`, then the defaults (3005 / 3007).
    ///
    /// # Errors
    /// No usable `HOME` or executable path.
    pub fn new(project: &Path, env: &Env) -> anyhow::Result<Self> {
        let text = fs::read_to_string(project.join(".env")).unwrap_or_default();
        let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
        let unquote = |v: String| v.replace('"', "");
        let api_port = get("API_PORT")
            .or_else(|| dotenv(&text, "API_PORT").map(unquote))
            .filter(|v| !v.is_empty())
            .or_else(|| dotenv(&text, "PORT").map(unquote))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "3005".into());
        let web_port = get("WEB_PORT")
            .or_else(|| dotenv(&text, "WEB_PORT").map(unquote))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "3007".into());
        // Only the first `STORAGE_MODE=` value up to `=`, as `cut -d= -f2`.
        let storage_mode = match dotenv(&text, "STORAGE_MODE")
            .map(|v| v.split('=').next().unwrap_or_default().to_owned())
        {
            Some(m) if !m.is_empty() => m,
            _ if dotenv(&text, "DATABASE_URL").is_some_and(|v| !v.is_empty()) => "external".into(),
            _ => "embedded".into(),
        };
        let home = get("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
        Ok(Self {
            project: project.to_owned(),
            state: Path::new(&home).join(".octipus"),
            api_port,
            web_port,
            storage_mode,
            inside: get("OCTIPUS_INSIDE_PID").is_some(),
            exe: std::env::current_exe()?,
        })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }
}

fn info(m: &str) {
    println!("  {GREEN}✓{NC} {m}");
}
fn warn(m: &str) {
    println!("  {YELLOW}!{NC} {m}");
}
fn error(m: &str) {
    println!("  {RED}✗{NC} {m}");
}
fn step(m: &str) {
    println!("  {BLUE}→{NC} {m}");
}
fn hint(m: &str) {
    println!("    {DIM}{m}{NC}");
}

fn banner() {
    println!("{CYAN}{BOLD}");
    println!("  ╔═══════════════════════════════════╗");
    println!("  ║           O C T I P U S           ║");
    println!("  ╚═══════════════════════════════════╝");
    println!("{NC}");
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A process group of its own, so the child outlives this one and its group
/// can be signalled (Windows: `CREATE_NEW_PROCESS_GROUP`).
fn detached(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, 0x0000_0200);
    cmd
}

fn read_pid(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok().map(|s| s.trim().to_owned())
}

/// `is_running`: the PID file names a live process; a stale file is removed.
fn running(file: &Path) -> Option<String> {
    let pid = read_pid(file)?;
    if !pid.is_empty() && alive(&pid) {
        return Some(pid);
    }
    let _ = fs::remove_file(file);
    None
}

/// `check_service`: something accepts TCP on `localhost:port`.
fn reachable(port: &str) -> bool {
    let Ok(addrs) = format!("localhost:{port}").to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok())
}

/// `curl -sf url`: a response below 400.
async fn healthy(url: &str) -> bool {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build();
    match client {
        Ok(c) => c
            .get(url)
            .send()
            .await
            .is_ok_and(|r| r.status().as_u16() < 400),
        Err(_) => false,
    }
}

/// `supervisor_mode`: the `mode` of `supervisor.json`, if any.
fn supervisor_mode(ctx: &Ctx) -> Option<String> {
    let text = fs::read_to_string(ctx.file("supervisor.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v["mode"].as_str().map(str::to_owned)
}

fn is_project_process(ctx: &Ctx, pid: &str) -> bool {
    Command::new("ps")
        .args(["-p", pid, "-o", "args="])
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout).contains(&format!("{}/", ctx.project.display()))
        })
}

fn kill(args: &[&str]) {
    let _ = Command::new("kill")
        .args(args)
        .stderr(Stdio::null())
        .status();
}

/// `kill_port_users`: this checkout's listeners on `port` (lsof → ss → fuser).
fn kill_port_users(ctx: &Ctx, port: &str) {
    let out = |cmd: &str, args: &[&str]| {
        Command::new(cmd)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let mut pids: Vec<String> = out("lsof", &["-ti", &format!(":{port}")])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if pids.is_empty() {
        let ss = out("ss", &["-tlnpH", &format!("( sport = :{port} )")]);
        pids = ss
            .split("pid=")
            .skip(1)
            .filter_map(|s| {
                let n: String = s.chars().take_while(char::is_ascii_digit).collect();
                (!n.is_empty()).then_some(n)
            })
            .collect();
        pids.sort();
        pids.dedup();
    }
    if pids.is_empty() {
        pids = out("fuser", &["-n", "tcp", port])
            .split_whitespace()
            .map(str::to_owned)
            .collect();
    }
    let ours: Vec<&String> = pids.iter().filter(|p| is_project_process(ctx, p)).collect();
    if ours.is_empty() {
        return;
    }
    for p in &ours {
        kill(&[p]);
    }
    std::thread::sleep(Duration::from_millis(500));
    for p in &ours {
        if is_project_process(ctx, p) {
            kill(&["-9", p]);
        }
    }
}

/// `kill_tracked`: TERM the process group, wait `halves` × 0.5 s, then KILL it.
fn kill_tracked(file: &Path, label: &str, halves: u32) {
    let Some(pid) = read_pid(file) else {
        return;
    };
    if !pid.is_empty() && alive(&pid) {
        step(&format!("Stopping {label} (PID {pid})..."));
        let group = format!("-{pid}");
        if Command::new("kill")
            .args(["--", &group])
            .stderr(Stdio::null())
            .status()
            .map_or(true, |s| !s.success())
        {
            kill(&[&pid]);
        }
        for _ in 0..halves {
            if !alive(&pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if Command::new("kill")
            .args(["-9", "--", &group])
            .stderr(Stdio::null())
            .status()
            .map_or(true, |s| !s.success())
        {
            kill(&["-9", &pid]);
        }
        info(&format!("{label} stopped"));
    }
    let _ = fs::remove_file(file);
}

/// `kill_all_octipus`: tracked backend and web UI, this checkout's
/// orphans, the ports, the stale state files.
fn kill_all(ctx: &Ctx) {
    kill_tracked(&ctx.file("backend.pid"), "backend", 24);
    kill_tracked(&ctx.file("web.pid"), "web UI", 10);
    let project = ctx.project.display();
    let exe = ctx.exe.display();
    for pattern in [
        format!("{exe} serve"),
        // The web UI's preview server (`bin/octi open`), a client.
        format!("node.*{project}/web/serve.mjs"),
    ] {
        let _ = Command::new("pkill")
            .args(["-f", &pattern])
            .stderr(Stdio::null())
            .status();
    }
    kill_port_users(ctx, &ctx.api_port);
    kill_port_users(ctx, &ctx.web_port);
    std::thread::sleep(Duration::from_secs(1));
    for f in ["backend.pid", "web.pid", "supervisor.json"] {
        let _ = fs::remove_file(ctx.file(f));
    }
}

/// `kill_desktop`, the tracked instance and this checkout's dev servers.
fn kill_desktop(ctx: &Ctx) {
    kill_tracked(&ctx.file("desktop.pid"), "desktop app", 10);
    let project = ctx.project.display();
    for pattern in [
        format!("{project}.*tauri dev"),
        format!("{project}.*next dev -p 3008"),
        format!("{project}/web/src-tauri/target/.*/octipus"),
        "cc.octipus.desktop".to_owned(),
    ] {
        let _ = Command::new("pkill")
            .args(["-f", &pattern])
            .stderr(Stdio::null())
            .status();
    }
    kill_port_users(ctx, "3008");
    let _ = fs::remove_file(ctx.file("desktop.pid"));
}

/// `handoff_if_inside_backend`: run `stop`/`restart` asked for from inside
/// the backend as a detached copy, which survives the backend reaping its
/// children. Returns whether it handed off.
fn handoff(ctx: &Ctx, cmd: &str, args: &[String]) -> bool {
    if !ctx.inside {
        return false;
    }
    let _ = fs::create_dir_all(&ctx.state);
    let log = ctx.file(&format!("{cmd}.log"));
    let spawned = fs::File::create(&log).and_then(|f| {
        let err = f.try_clone()?;
        detached(
            Command::new(&ctx.exe)
                .arg(cmd)
                .args(args)
                .env_remove("OCTIPUS_INSIDE_PID")
                .current_dir(&ctx.project)
                .stdin(Stdio::null())
                .stdout(f)
                .stderr(err),
        )
        .spawn()
    });
    if spawned.is_err() {
        warn(&format!("Could not detach '{cmd}' — running it here"));
        return false;
    }
    info(&format!(
        "Running inside Octipus — '{cmd}' handed off to a detached process"
    ));
    hint(&format!("Its output: {}", log.display()));
    if cmd == "restart" {
        hint("The backend goes down now and should answer again in a minute or two.");
        hint(&format!(
            "If it cannot start, it comes up in recovery mode on port {} (/api/recovery).",
            ctx.api_port
        ));
    }
    true
}

/// The client `start` attaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Backend,
    Tui,
    Web,
    Desktop,
}

/// `parse_launch_args`; `--dev` and `--rebuild` belong to the Node build
/// and are accepted and ignored, as unknown flags.
fn parse_target(args: &[String]) -> Result<(Target, bool), String> {
    let mut target = (Target::Backend, false);
    for a in args {
        target = match a.as_str() {
            "tui" | "--tui" | "-t" => (Target::Tui, true),
            "web" | "webui" | "browser" => (Target::Web, true),
            "desktop" | "app" => (Target::Desktop, true),
            "--backend-only" | "--headless" | "--no-web" => (Target::Backend, true),
            s if s.starts_with('-') => target,
            s => return Err(s.to_owned()),
        };
    }
    Ok(target)
}

fn print_ready(ctx: &Ctx) {
    let p = &ctx.api_port;
    println!();
    println!("  {GREEN}{BOLD}Octipus backend is running!{NC}");
    println!();
    println!("  API:       {CYAN}http://localhost:{p}{NC}");
    println!("  API Docs:  {CYAN}http://localhost:{p}/swagger{NC}");
    println!();
    println!("  {BOLD}Attach a client:{NC}");
    println!("    octi tui       Terminal chat, pinned to the current directory");
    println!("    octi open      Web UI this backend serves, in the browser");
    println!("    octi desktop   Desktop app");
    println!();
    println!("  octi stop      Stop everything");
    println!();
}

fn tail(file: &Path, n: usize) -> Vec<String> {
    let text = fs::read_to_string(file).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| (*l).to_owned())
        .collect()
}

/// `diagnose_backend_failure`, without the Node-only dependency check.
fn diagnose(ctx: &Ctx) {
    println!();
    error("Backend failed to start. Running diagnostics...");
    println!();
    let mut issues = 0;
    if reachable(&ctx.api_port) {
        error(&format!(
            "Port {} is already in use by another process",
            ctx.api_port
        ));
        hint(&format!("Run: lsof -i :{}", ctx.api_port));
        issues += 1;
    }
    if ctx.storage_mode != "external" {
        info("Embedded mode — skipping Postgres checks");
    }
    match fs::read_to_string(ctx.project.join(".env")) {
        Err(_) => {
            error(".env file not found");
            hint("Run: octipus setup");
            issues += 1;
        }
        Ok(text) => {
            info(".env file exists");
            if ctx.storage_mode == "external" && !text.contains("DATABASE_URL=") {
                error("DATABASE_URL not set in .env (required for external storage mode)");
                issues += 1;
            }
            if !text.contains("MASTER_KEY=") {
                error("MASTER_KEY not set in .env");
                issues += 1;
            }
        }
    }
    let log = ctx.file("backend.log");
    if log.exists() {
        println!();
        step("Last log entries (full log: octi logs):");
        println!("  {DIM}");
        for l in tail(&log, 30) {
            println!("    {l}");
        }
        println!("  {NC}");
    }
    if issues == 0 {
        warn("No obvious issues found. Check full logs with: octi logs");
    } else {
        println!();
        error(&format!("Found {issues} issue(s). Fix them and try again."));
    }
}

/// Start `octipus serve` detached, as `start_detached`.
async fn start_detached(ctx: &Ctx) -> std::io::Result<std::process::Child> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ctx.file("backend.log"))?;
    let mut backend = Command::new(&ctx.exe);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ssh_agent::configure(&mut backend, ssh_agent::Host::current()).await;
    // glibc's default of 8 arenas per core left ~170 MB of a 266 MB RSS in
    // fragmented arenas; an explicit setting wins.
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        backend.env("MALLOC_ARENA_MAX", "2");
    }
    let child = detached(
        backend
            .arg("serve")
            .current_dir(&ctx.project)
            .env("OCTIPUS_STATE_DIR", &ctx.state)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log),
    )
    .spawn()?;
    let mut f = fs::File::create(ctx.file("backend.pid"))?;
    writeln!(f, "{}", child.id())?;
    Ok(child)
}

/// `start_backend`: 0 ready, 1 failed.
async fn start_backend(ctx: &Ctx) -> i32 {
    step("Starting backend...");
    let _ = fs::remove_file(ctx.file("supervisor.json"));
    let _ = fs::write(ctx.file("backend.log"), "");
    // Ours until this command exits: `try_wait` reaps it, where `kill -0`
    // would take an unreaped exit for a live backend.
    let mut child = match start_detached(ctx).await {
        Ok(child) => child,
        Err(e) => {
            error(&format!("Could not start the backend: {e}"));
            return 1;
        }
    };
    step("Waiting for backend to be ready...");
    let url = format!("http://localhost:{}/api/health", ctx.api_port);
    // 90 s, as bin/octi: a slow first boot (migrations, embedded Postgres) fits.
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if healthy(&url).await {
            info(&format!("Backend is ready on port {}", ctx.api_port));
            return 0;
        }
        if !matches!(child.try_wait(), Ok(None)) {
            kill_tracked(&ctx.file("backend.pid"), "backend", 24);
            diagnose(ctx);
            return 1;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    warn(&format!(
        "Backend is not answering yet on port {}.",
        ctx.api_port
    ));
    hint("Follow it with: octi status · octi logs");
    1
}

/// Hand a client target over to `bin/octi` (the clients stay Node).
fn launch(ctx: &Ctx, target: Target) -> i32 {
    let cmd = match target {
        Target::Backend => {
            print_ready(ctx);
            return 0;
        }
        Target::Tui => "tui",
        Target::Web => "open",
        Target::Desktop => "desktop",
    };
    if target == Target::Desktop {
        print_ready(ctx);
    }
    Command::new("bash")
        .arg(ctx.project.join("bin/octi"))
        .arg(cmd)
        .env("API_PORT", &ctx.api_port)
        .env("WEB_PORT", &ctx.web_port)
        .status()
        .map_or(1, |s| s.code().unwrap_or(1))
}

/// `preflight_checks` without the Node and MCP build steps (the Rust binary
/// carries the MCP server).
fn preflight(ctx: &Ctx) {
    step("Checking dependencies...");
    if ctx.storage_mode == "external" {
        info("External storage (backend will verify DATABASE_URL)");
    } else {
        info("Embedded mode (bundled Postgres)");
    }
}

impl OpsCommand {
    /// Run the command; returns the exit code.
    pub async fn run(&self, ctx: &Ctx) -> i32 {
        match self {
            Self::Start { args } => start(ctx, args, false).await,
            Self::Restart { args } => start(ctx, args, true).await,
            Self::Stop => {
                if handoff(ctx, "stop", &[]) {
                    return 0;
                }
                stop(ctx);
                0
            }
            Self::Status => status(ctx).await,
            Self::Logs { web } => logs(ctx, *web),
            Self::Recovery => {
                recovery(ctx, std::env::var("OCTIPUS_RECOVERY_TOKEN").ok());
                0
            }
        }
    }
}

fn stop(ctx: &Ctx) {
    let _ = fs::create_dir_all(&ctx.state);
    banner();
    let had = ["backend.pid", "web.pid", "desktop.pid"]
        .iter()
        .any(|f| running(&ctx.file(f)).is_some());
    kill_desktop(ctx);
    kill_all(ctx);
    if had {
        println!();
        info("Octipus stopped");
    } else {
        info("No Octipus processes were running");
    }
}

async fn start(ctx: &Ctx, args: &[String], restart: bool) -> i32 {
    let (mut target, explicit) = match parse_target(args) {
        Ok(t) => t,
        Err(arg) => {
            error(&format!("Unknown target: {arg}"));
            hint("Expected one of: tui, web, desktop");
            return 1;
        }
    };
    if restart && handoff(ctx, "restart", args) {
        return 0;
    }
    let _ = fs::create_dir_all(&ctx.state);
    banner();
    if restart {
        // "Start again the same way": a web UI that was up comes back up.
        if !explicit && running(&ctx.file("web.pid")).is_some() {
            target = Target::Web;
        }
        step("Stopping all processes...");
        kill_all(ctx);
        std::thread::sleep(Duration::from_secs(1));
    } else {
        if running(&ctx.file("backend.pid")).is_some() || running(&ctx.file("web.pid")).is_some() {
            step("Stopping existing processes...");
            kill_all(ctx);
            std::thread::sleep(Duration::from_secs(1));
        }
        if reachable(&ctx.api_port) {
            warn(&format!(
                "Port {} in use, killing occupant...",
                ctx.api_port
            ));
            kill_port_users(ctx, &ctx.api_port);
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    preflight(ctx);
    match start_backend(ctx).await {
        0 => launch(ctx, target),
        code => code,
    }
}

async fn status(ctx: &Ctx) -> i32 {
    let _ = fs::create_dir_all(&ctx.state);
    banner();
    let (api, web) = (&ctx.api_port, &ctx.web_port);
    println!("  {BOLD}Process Status{NC}");
    println!();
    if let Some(pid) = running(&ctx.file("backend.pid")) {
        match supervisor_mode(ctx).as_deref() {
            Some("recovery") => error(&format!(
                "Backend:  RECOVERY MODE (supervisor PID {pid}) on port {api} — see: octi recovery"
            )),
            Some("starting") => warn(&format!(
                "Backend:  starting (supervisor PID {pid}) on port {api}"
            )),
            _ => info(&format!("Backend:  running (PID {pid}) on port {api}")),
        }
    } else {
        error("Backend:  not running");
    }
    match running(&ctx.file("web.pid")) {
        Some(pid) => info(&format!("Web UI:   running (PID {pid}) on port {web}")),
        None => error("Web UI:   not running"),
    }
    if let Some(pid) = running(&ctx.file("desktop.pid")) {
        info(&format!("Desktop:  running (PID {pid})"));
    }
    println!();
    println!(
        "  {BOLD}Service Status{NC}  {DIM}({} mode){NC}",
        ctx.storage_mode
    );
    println!();
    if ctx.storage_mode == "external" {
        info("PostgreSQL: checked by backend readiness (DATABASE_URL)");
    } else {
        info("PGlite:     embedded database");
        info("Cache:      in-process");
    }
    if reachable("11434") {
        info("Ollama:     reachable (port 11434)");
    } else {
        warn("Ollama:     not reachable (optional)");
    }
    if reachable("4000") {
        info("LiteLLM:    reachable (port 4000)");
    } else {
        warn("LiteLLM:    not reachable (optional)");
    }
    println!();
    if healthy(&format!("http://localhost:{api}/api/health")).await {
        info("API Health: healthy");
    } else {
        error("API Health: unreachable");
    }
    println!();
    println!("  {BOLD}URLs{NC}");
    println!("  Web UI:    {CYAN}http://localhost:{web}{NC}");
    println!("  API:       {CYAN}http://localhost:{api}{NC}");
    println!("  API Docs:  {CYAN}http://localhost:{api}/swagger{NC}");
    println!();
    0
}

/// `cmd_logs`: follow the log with `tail -f`. The Rust backend logs plain
/// or JSON lines already (`LOG_FORMAT`), so nothing is piped through
/// pino-pretty.
fn logs(ctx: &Ctx, web: bool) -> i32 {
    let _ = fs::create_dir_all(&ctx.state);
    let file = ctx.file(if web { "web.log" } else { "backend.log" });
    if !file.exists() {
        error(&format!("No log file found at {}", file.display()));
        error("Start Octipus first: octi start");
        return 0;
    }
    Command::new("tail")
        .arg("-f")
        .arg(&file)
        .status()
        .map_or(1, |s| s.code().unwrap_or(0))
}

/// `cmd_recovery`. `token`: `OCTIPUS_RECOVERY_TOKEN`.
pub fn recovery(ctx: &Ctx, token: Option<String>) {
    let _ = fs::create_dir_all(&ctx.state);
    banner();
    match supervisor_mode(ctx).as_deref() {
        Some("recovery") => error("Recovery mode is ACTIVE — the backend could not start"),
        Some("running") => info("Backend is running under the supervisor"),
        Some("starting") => warn("Backend is starting"),
        _ => warn("No supervisor is running (start the backend with: octi start)"),
    }
    let state = ctx.file("supervisor.json");
    if state.exists() {
        hint(&format!("State: {}", state.display()));
    }
    let (api, web) = (&ctx.api_port, &ctx.web_port);
    println!();
    println!("  {BOLD}When the backend cannot start{NC}, the supervisor serves recovery mode on");
    println!("  port {api} (and {web} when the web UI is down): open");
    println!("  {CYAN}http(s)://<your host>/api/recovery{NC} for status, logs, retry, rebuild,");
    println!("  and starting the last good build. The API takes the token as a bearer token:");
    println!(
        "    {DIM}curl -H \"Authorization: Bearer <token>\" https://<host>/api/recovery/status{NC}"
    );
    println!();
    let file = ctx.file("recovery-token");
    if token.is_some_and(|t| !t.is_empty()) {
        info("Token: set by OCTIPUS_RECOVERY_TOKEN");
    } else if let Ok(t) = fs::read_to_string(&file) {
        info(&format!("Token: {}", t.trim_end_matches('\n')));
        hint("Keep it somewhere you can reach away from this machine (a password manager).");
    } else {
        warn("No token yet — it is created the first time the backend starts (octi start).");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_as_bin_octi() {
        let a = |v: &[&str]| parse_target(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(a(&[]), Ok((Target::Backend, false)));
        assert_eq!(a(&["web", "--dev"]), Ok((Target::Web, true)));
        assert_eq!(a(&["-t"]), Ok((Target::Tui, true)));
        assert_eq!(a(&["--headless"]), Ok((Target::Backend, true)));
        assert_eq!(a(&["bogus"]), Err("bogus".into()));
    }

    #[test]
    fn dotenv_first_line_wins() {
        let text = "PORT=1\nAPI_PORT=\"3010\"\nAPI_PORT=4\nSTORAGE_MODE=external=x\n";
        assert_eq!(dotenv(text, "API_PORT").as_deref(), Some("\"3010\""));
        assert_eq!(dotenv(text, "PORT").as_deref(), Some("1"));
        assert_eq!(dotenv(text, "MISSING"), None);
    }
}
