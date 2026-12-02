//! `octipus`: the Rust backend binary. During the port it runs as the
//! strangler front in front of the Node backend (docs/plans/rust-port-plan.md).

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use octipus_api::cron::CronOwner;
use octipus_core::config::{Env, LogConfig, LogFormat, LogLevel, load_env_file, process_env};
use octipus_core::{Config, Requirement};
use tracing_subscriber::filter::LevelFilter;

#[derive(Parser)]
#[command(name = "octipus", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the public port `API_HOST:API_PORT`: `/health`, `/metrics`,
    /// the web app, and everything else proxied to `OCTIPUS_UPSTREAM_URL`.
    Serve,
    /// Apply pending migrations to `DATABASE_URL`, continuing the Drizzle
    /// journal written by the Node backend. Honours `SKIP_MIGRATIONS=true`.
    Migrate {
        /// Directory holding the SQL files and `meta/_journal.json`.
        #[arg(long, default_value = "src/db/migrations")]
        migrations_dir: PathBuf,
    },
    /// Seed the system data Node's boot seeds (preset pipeline templates,
    /// skills, skill-topic assignments, roles) into `DATABASE_URL`, with
    /// Node's idempotent rules. Fails if any seed step failed.
    Seed,
    /// The managed CLI agents' `PreToolUse` shell guard: reads the vendor's
    /// hook payload on stdin and prints a denial for integration-bypassing
    /// shell commands. Needs no configuration; failures let the call through.
    CliShellGuard,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::CliShellGuard) {
        return cli_shell_guard();
    }
    let cwd = std::env::current_dir().context("cannot determine the working directory")?;
    let env = load_env_file(process_env(), &cwd)?;
    let required: &[Requirement] = match cli.command {
        Command::Serve => &[Requirement::Upstream],
        Command::Migrate { .. } | Command::Seed => &[Requirement::DatabaseUrl],
        Command::CliShellGuard => &[],
    };
    let config = Config::from_env_requiring(&env, required)?;
    init_tracing(&config.log)?;
    match cli.command {
        Command::Serve => serve(config, env).await,
        Command::Migrate { migrations_dir } => migrate(&config, &env, &migrations_dir).await,
        Command::Seed => seed(&config).await,
        Command::CliShellGuard => cli_shell_guard(),
    }
}

/// `octipus cli-shell-guard`: the hook a guarded Claude or Codex run calls.
fn cli_shell_guard() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    let mut raw = String::new();
    // Unreadable input fails open, as Node's hook script: a guard bug must not wedge every shell call.
    if std::io::stdin().read_to_string(&mut raw).is_ok() {
        let out = octipus_tools::cli_agent::shell_guard::hook_output(&raw);
        std::io::stdout().write_all(out.as_bytes())?;
    }
    Ok(())
}

/// The seed steps of Node's boot (src/index.ts), on their own.
async fn seed(config: &Config) -> anyhow::Result<()> {
    let url = config
        .database
        .url
        .as_ref()
        .context("DATABASE_URL is required")?;
    let pool = octipus_db::connect(url, &config.database).await?;
    let failed = octipus_db::seed::seed(&pool).await;
    pool.close().await;
    if failed.is_empty() {
        tracing::info!("System data seeded");
        return Ok(());
    }
    let steps: Vec<_> = failed
        .iter()
        .map(|(step, err)| format!("{step}: {err}"))
        .collect();
    anyhow::bail!("seed steps failed: {}", steps.join("; "))
}

/// `scripts/migrate.ts` for an external database (`src/db/migrate.ts`).
async fn migrate(config: &Config, env: &Env, dir: &Path) -> anyhow::Result<()> {
    if env.get("SKIP_MIGRATIONS").map(String::as_str) == Some("true") {
        tracing::info!("Skipping migrations (SKIP_MIGRATIONS=true)");
        return Ok(());
    }
    let migrations = octipus_db::read_migrations(dir)?;
    let url = config
        .database
        .url
        .as_ref()
        .context("DATABASE_URL is required")?;
    let pool = octipus_db::connect(url, &config.database).await?;
    let result = async {
        let mut conn = pool.acquire().await?;
        anyhow::Ok(octipus_db::migrate(&mut conn, &migrations).await?)
    }
    .await;
    pool.close().await;
    let report = result?;
    tracing::info!(
        applied = report.applied.len(),
        journal = migrations.len(),
        "migrations completed successfully"
    );
    Ok(())
}

fn init_tracing(log: &LogConfig) -> anyhow::Result<()> {
    // pino `fatal` has no tracing equivalent; it maps to the closest, `error`.
    let level = match log.level {
        LogLevel::Trace => LevelFilter::TRACE,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Error | LogLevel::Fatal => LevelFilter::ERROR,
        LogLevel::Silent => LevelFilter::OFF,
    };
    // Same rule as Node's `defaultLogFormat`: LOG_FORMAT, else pretty on a TTY.
    let format = log.format.unwrap_or(if std::io::stdout().is_terminal() {
        LogFormat::Pretty
    } else {
        LogFormat::Json
    });
    let builder = tracing_subscriber::fmt().with_max_level(level);
    match format {
        LogFormat::Pretty => builder.try_init(),
        LogFormat::Json => builder.json().try_init(),
    }
    .map_err(|err| anyhow::anyhow!("cannot install the log subscriber: {err}"))
}

async fn serve(config: Config, env: Env) -> anyhow::Result<()> {
    let upstream = config.require_upstream()?.clone();
    let web_dist = web_dist_dir(config.web_dist_dir)?;
    let mut state = octipus_api::AppState::new(config.metrics_token, &upstream, web_dist.clone())?;
    let cron_owner = CronOwner::parse(env.get("OCTIPUS_CRON_OWNER").map(String::as_str))
        .map_err(anyhow::Error::msg)?;
    let mut cron_pool = None;
    // Native route groups need the database; without one, everything is proxied.
    if let Some(url) = &config.database.url {
        let pool = octipus_db::connect(url, &config.database).await?;
        if cron_owner == CronOwner::Rust {
            check_cron(&pool).await?;
            cron_pool = Some((pool.clone(), std::sync::Arc::new(env.clone())));
        }
        state = state.with_native(octipus_api::pipeline::Native::new(pool, env));
    } else {
        anyhow::ensure!(
            cron_owner == CronOwner::Node,
            "OCTIPUS_CRON_OWNER=rust needs DATABASE_URL"
        );
        tracing::warn!("DATABASE_URL unset: native route groups are proxied to Node");
    }
    let app = octipus_api::router(Arc::new(state));

    let addr = (config.api.host.as_str(), config.api.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {}:{}", addr.0, addr.1))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        upstream = %upstream,
        web_dist = ?web_dist,
        "octipus front listening"
    );
    // Only after the bind succeeded: a failed start must not consume due slots.
    let cron = cron_pool.map(start_cron);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    // Reap when the signal arrives: the graceful drain waits for in-flight
    // requests, and a foreground shell request runs until its group dies.
    .with_graceful_shutdown(async {
        shutdown_signal().await;
        octipus_tools::shell::exec::reap_live_groups();
    })
    .await
    .context("server failed")?;
    // Again for a command a still-open connection started during the drain.
    octipus_tools::shell::exec::reap_live_groups();
    if let Some(tasks) = cron {
        for task in tasks {
            task.abort();
        }
    }
    tracing::info!("shut down");
    Ok(())
}

/// Preflight for the cron topic (`OCTIPUS_CRON_OWNER=rust`, plan item 3d-2),
/// run before binding. Refuses while an enabled schedule hook needs an action
/// Rust cannot run yet: with Node's workers off, nobody would run it.
async fn check_cron(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let blocked = octipus_api::cron::non_native_hooks(pool).await?;
    if !blocked.is_empty() {
        let list: Vec<String> = blocked
            .iter()
            .map(|(id, a)| format!("{id} ({a})"))
            .collect();
        anyhow::bail!(
            "OCTIPUS_CRON_OWNER=rust: {} enabled schedule hook(s) use an action the Rust backend cannot run yet: {}. \
             Unset OCTIPUS_CRON_OWNER and run Node with its background workers on.",
            blocked.len(),
            list.join(", ")
        );
    }
    Ok(())
}

/// Take the cron topic and the role-heartbeat side of task wakeups (Node's
/// `OCTIPUS_BACKGROUND_WORKERS=off` stops both there); call only once the
/// listener is bound. No `tasks:queue` consumer starts: none of Node's task
/// types has a Rust handler yet, and those tasks stay queued.
fn start_cron(
    (pool, env): (sqlx::PgPool, std::sync::Arc<Env>),
) -> [tokio::task::JoinHandle<()>; 2] {
    tracing::warn!(
        not_run = ?octipus_api::cron::TASK_TYPES_NOT_RUN,
        "OCTIPUS_CRON_OWNER=rust: this process runs the schedule hooks and marks role heartbeats for relayed task wakeups; the Node backend must run with OCTIPUS_BACKGROUND_WORKERS=off"
    );
    [
        tokio::spawn(octipus_api::task_wakeups::run_listener(pool.clone())),
        tokio::spawn(octipus_api::cron::run_loop(
            pool,
            env,
            std::time::Duration::from_mins(1),
        )),
    ]
}

/// `WEB_DIST_DIR` must be a directory when set; unset means `web/dist` if it
/// exists (relative to the working directory), else no static serving.
fn web_dist_dir(configured: Option<PathBuf>) -> anyhow::Result<Option<PathBuf>> {
    match configured {
        Some(dir) if dir.is_dir() => Ok(Some(dir)),
        Some(dir) => anyhow::bail!("WEB_DIST_DIR {} is not a directory", dir.display()),
        None => {
            let default = PathBuf::from("web/dist");
            Ok(default.is_dir().then_some(default))
        }
    }
}

/// Resolves on SIGINT or SIGTERM; in-flight requests then drain.
async fn shutdown_signal() {
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::error!(%err, "cannot listen for SIGTERM; only SIGINT stops the server");
                std::future::pending::<()>().await;
            }
        }
    };
    let interrupt = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(%err, "cannot listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = terminate => {},
        () = interrupt => {},
    }
    tracing::info!("shutdown signal received, draining connections");
}
