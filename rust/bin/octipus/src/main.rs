//! `octipus`: the Octipus backend binary.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use octipus_api::cron::CronOwner;
use octipus_core::Secret;
use octipus_core::config::StorageMode;
use octipus_core::config::{
    DatabaseConfig, Env, LogConfig, LogFormat, LogLevel, load_env_file, process_env,
};
use octipus_core::{Config, Requirement};
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::{FilterExt as _, LevelFilter};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

mod embedded;
mod pglite_import;
mod plugin_cli;

#[derive(Parser)]
#[command(name = "octipus", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the public port `API_HOST:API_PORT`: the app API, `/health`,
    /// `/metrics` and the web app.
    Serve,
    /// The managed policy file.
    #[command(subcommand)]
    Policy(PolicyCommand),
    /// Apply pending migrations to `DATABASE_URL`, continuing the Drizzle
    /// journal written by the Node backend. Honours `SKIP_MIGRATIONS=true`.
    Migrate {
        /// Directory holding the SQL files and `meta/_journal.json`.
        #[arg(long, default_value = octipus_db::MIGRATIONS_DIR)]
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
    /// One-time upgrade of a Node embedded-mode `DATA_DIR` (PGlite) to the
    /// bundled Postgres of `STORAGE_MODE=embedded`: dump, restore, verify,
    /// natively (no Node). The original directory is kept as
    /// `DATA_DIR.pglite-backup-<time>`.
    ImportPglite,
    /// Run native decision and classifier evaluations.
    #[command(disable_help_flag = true)]
    Eval {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(flatten)]
    Db(octipus_cli::DbCommand),
    #[command(flatten)]
    Cli(octipus_cli::CliCommand),
    /// Author plugins of runtime `wasm`: `new`, `validate`, `pack`, `test`.
    #[command(subcommand)]
    Plugin(plugin_cli::PluginCommand),
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Check a policy file and say what it limits (docs/POLICY.md). Without a
    /// path: the file a server started here would use. Needs no database.
    Check { path: Option<PathBuf> },
}

/// Prints what the file does, or every problem with it; the exit code.
fn policy_check(path: Option<PathBuf>, env: &Env) -> i32 {
    use octipus_api::policy;
    let Some(path) = path.or_else(|| policy::locate(env)) else {
        println!(
            "No policy file: nothing is limited. Looked for {} and {}.",
            policy::SYSTEM_PATH,
            policy::PATH_VARIABLE
        );
        return 0;
    };
    match policy::read(&path) {
        Ok(found) => {
            println!("{}: ok", path.display());
            let lines = found.summary();
            if lines.is_empty() {
                println!("  limits nothing");
            }
            for line in lines {
                println!("  {line}");
            }
            // Opening for append changes nothing; it only asks for the right.
            if std::fs::OpenOptions::new().append(true).open(&path).is_ok() {
                eprintln!(
                    "warning: this user can change the file. Make it writable for an administrator only, and run this check as the user Octipus runs as."
                );
            }
            0
        }
        Err(problems) => {
            eprintln!("{}: not usable", path.display());
            for problem in problems {
                eprintln!("  {problem}");
            }
            1
        }
    }
}

fn main() -> anyhow::Result<()> {
    // Reads the code of repositories for the server. Before the runtime: the
    // stacks of its threads would count for the memory this gets.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == octipus_tools::repos::symbol_reader::SYMBOLS_ARG)
    {
        octipus_tools::repos::symbol_reader::serve();
        return Ok(());
    }
    run()
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    // The egress bridge launcher a sandboxed shell command runs under: not a
    // CLI command (its argv is the command's), so before clap.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == octipus_tools::shell::bridge::BRIDGE_ARG)
    {
        let args = std::env::args_os().skip(2).collect();
        std::process::exit(octipus_tools::shell::bridge::run(args).await);
    }
    // The slot a vendor CLI's build waits for and holds (known issue #92).
    let mut args = std::env::args().skip(1);
    if let (Some(mode), Some(shell)) = (args.next(), args.next())
        && [
            octipus_tools::heavy::WAIT_ARG,
            octipus_tools::heavy::HOLD_ARG,
        ]
        .contains(&&*mode)
    {
        std::process::exit(octipus_tools::heavy::run(&mode, &shell));
    }
    let cli = Cli::parse();
    if matches!(cli.command, Command::CliShellGuard) {
        return cli_shell_guard();
    }
    if let Command::Plugin(cmd) = cli.command {
        // Authoring needs no configuration or database.
        let code = plugin_cli::run(cmd).await;
        std::process::exit(code);
    }
    let cwd = std::env::current_dir().context("cannot determine the working directory")?;
    let env = load_env_file(process_env(), &cwd)?;
    octipus_core::install::configure(&env);
    if let Command::Policy(PolicyCommand::Check { path }) = cli.command {
        std::process::exit(policy_check(path, &env));
    }
    if let Command::Eval { args } = cli.command {
        let database_url = env.get("DATABASE_URL").map(String::as_str);
        std::process::exit(octipus_api::eval_cli(args, &cwd, database_url).await);
    }
    // Process control, doctor and setup read their own settings and print
    // their own output; a broken configuration is what doctor reports.
    if let Command::Cli(command) = &cli.command {
        std::process::exit(command.run(&cwd, &env).await);
    }
    let required: &[Requirement] = match cli.command {
        Command::Migrate { .. } | Command::Seed => &[Requirement::DatabaseUrl],
        Command::Db(ref c) if c.needs_database() => &[Requirement::DatabaseUrl],
        Command::Serve
        | Command::Db(_)
        | Command::Cli(_)
        | Command::CliShellGuard
        | Command::ImportPglite
        | Command::Eval { .. }
        | Command::Plugin(_)
        | Command::Policy(_) => &[],
    };
    let config = Config::from_env_requiring(&env, required)?;
    // Spans are exported by the server only (OTEL_* variables, off by default).
    let otel = matches!(cli.command, Command::Serve).then(|| octipus_api::telemetry::init(&env));
    init_tracing(
        &config.log,
        otel.as_ref().and_then(|o| o.telemetry.as_ref()),
    )?;
    if let Some(otel) = &otel {
        otel.log();
    }
    match cli.command {
        Command::Serve => serve(config, env, otel.and_then(|o| o.telemetry)).await,
        Command::Migrate { migrations_dir } => migrate(&config, &env, &migrations_dir).await,
        Command::Seed => seed(&config, &env).await,
        Command::CliShellGuard => cli_shell_guard(),
        Command::Plugin(_) | Command::Policy(_) | Command::Cli(_) | Command::Eval { .. } => Ok(()),
        Command::Db(command) => {
            let code = db_command(&command, &config, &env).await?;
            std::process::exit(code)
        }
        Command::ImportPglite => {
            let data_dir = data_dir(&config, &env);
            let port = match config.storage {
                StorageMode::Embedded { port } => port,
                StorageMode::External => 0,
            };
            if let Some(backup) = pglite_import::run(&data_dir, port).await? {
                tracing::info!(
                    data_dir = %data_dir.display(),
                    backup = %backup.display(),
                    "PGlite database imported; start with STORAGE_MODE=embedded. The backup can be removed once verified."
                );
            } else {
                tracing::info!(
                    data_dir = %data_dir.display(),
                    "PGlite database already imported by another process"
                );
            }
            Ok(())
        }
    }
}

fn data_dir(config: &Config, env: &Env) -> PathBuf {
    embedded::data_dir(
        &config.database.data_dir,
        env.get("HOME").map(String::as_str),
    )
}

/// The database to use: `DATABASE_URL`, or in embedded mode the bundled
/// server, started here (stop it with [`Embedded::stop`] when done).
async fn database(
    config: &Config,
    env: &Env,
) -> anyhow::Result<(Option<Secret>, Option<embedded::Embedded>)> {
    match config.storage {
        StorageMode::External => Ok((config.database.url.clone(), None)),
        StorageMode::Embedded { port } => {
            let dir = data_dir(config, env);
            pglite_import::upgrade_if_needed(&dir, port).await?;
            let db = embedded::start(&dir, port).await?;
            Ok((Some(db.app_url()), Some(db)))
        }
    }
}

async fn stop_embedded(db: Option<embedded::Embedded>) -> anyhow::Result<()> {
    match db {
        Some(db) => db.stop().await,
        None => Ok(()),
    }
}

/// `octipus cli-shell-guard`: the hook a guarded Claude or Codex run calls.
fn cli_shell_guard() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    let mut raw = String::new();
    // Unreadable input fails open, as Node's hook script: a guard bug must not wedge every shell call.
    if std::io::stdin().read_to_string(&mut raw).is_ok() {
        let mut out = octipus_tools::cli_agent::shell_guard::hook_output(&raw);
        if out.is_empty() {
            out = octipus_tools::heavy::hook_output(&raw);
        }
        std::io::stdout().write_all(out.as_bytes())?;
    }
    Ok(())
}

/// The seed steps of Node's boot (src/index.ts), on their own.
async fn seed(config: &Config, env: &Env) -> anyhow::Result<()> {
    let (url, db) = database(config, env).await?;
    let pool =
        octipus_db::connect(&url.context("DATABASE_URL is required")?, &config.database).await;
    let failed = match pool {
        Ok(pool) => {
            let failed = octipus_db::seed::seed(&pool).await;
            pool.close().await;
            failed
        }
        Err(err) => {
            stop_embedded(db).await?;
            return Err(err.into());
        }
    };
    stop_embedded(db).await?;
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

/// An ops subcommand ([`octipus_cli::DbCommand`]) with the database it needs.
async fn db_command(
    command: &octipus_cli::DbCommand,
    config: &Config,
    env: &Env,
) -> anyhow::Result<i32> {
    if !command.needs_database() {
        return command.run(env, None).await;
    }
    let (url, db) = database(config, env).await?;
    let result = async {
        let url = url.context("DATABASE_URL is required")?;
        let pool = octipus_db::connect(&url, &config.database).await?;
        let db = octipus_cli::Database {
            pool: &pool,
            url: url.expose(),
            embedded: matches!(config.storage, StorageMode::Embedded { .. }),
        };
        let code = command.run(env, Some(db)).await;
        pool.close().await;
        code
    }
    .await;
    stop_embedded(db).await?;
    result
}

/// `scripts/migrate.ts` for an external database (`src/db/migrate.ts`).
async fn migrate(config: &Config, env: &Env, dir: &Path) -> anyhow::Result<()> {
    if env.get("SKIP_MIGRATIONS").map(String::as_str) == Some("true") {
        tracing::info!("Skipping migrations (SKIP_MIGRATIONS=true)");
        return Ok(());
    }
    let migrations = octipus_db::read_migrations(dir)?;
    let (url, db) = database(config, env).await?;
    let result = async {
        let pool = octipus_db::connect(&url.context("DATABASE_URL is required")?, &config.database)
            .await?;
        let result = async {
            let mut conn = pool.acquire().await?;
            anyhow::Ok(octipus_db::migrate(&mut conn, &migrations).await?)
        }
        .await;
        pool.close().await;
        result
    }
    .await;
    stop_embedded(db).await?;
    let report = result?;
    tracing::info!(
        applied = report.applied.len(),
        journal = migrations.len(),
        "migrations completed successfully"
    );
    Ok(())
}

fn init_tracing(
    log: &LogConfig,
    otel: Option<&octipus_api::telemetry::Telemetry>,
) -> anyhow::Result<()> {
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
    // A second JSON writer feeds `/api/logs` (Node's in-process ring buffer).
    // The log layers never see an exported span (`octipus::otel`): logs
    // read as they did without tracing.
    let ring = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(|| octipus_api::LogSink)
        .with_filter(octipus_api::telemetry::not_exported().and(level));
    let registry = tracing_subscriber::registry()
        .with(otel.map(octipus_api::telemetry::Telemetry::layer))
        .with(ring);
    match format {
        LogFormat::Pretty => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_filter(octipus_api::telemetry::not_exported().and(level)),
            )
            .try_init(),
        LogFormat::Json => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_filter(octipus_api::telemetry::not_exported().and(level)),
            )
            .try_init(),
    }
    .map_err(|err| anyhow::anyhow!("cannot install the log subscriber: {err}"))
}

async fn serve(
    config: Config,
    env: Env,
    otel: Option<octipus_api::telemetry::Telemetry>,
) -> anyhow::Result<()> {
    // Before anything reads a setting or starts an adapter.
    load_policy(&env)?;
    // On Linux by a name that still works once an update replaced the file.
    let this = PathBuf::from("/proc/self/exe");
    let program = this.exists().then_some(this);
    if let Some(program) = program.or_else(|| std::env::current_exe().ok()) {
        octipus_tools::repos::symbol_reader::read_with(program);
    }
    let (url, db) = database(&config, &env).await?;
    let scratch = db.as_ref().map(embedded::Embedded::scratch_url);
    let served = serve_on(config, env, url, scratch).await;
    // After the other shutdown work, bounded: a collector that is down
    // never holds the exit up.
    if let Some(otel) = otel {
        otel.shutdown().await;
    }
    stop_embedded(db).await?;
    served
}

/// Puts the policy file in force; one that does not check out stops the start.
fn load_policy(env: &Env) -> anyhow::Result<()> {
    let Some(path) = octipus_api::policy::locate(env) else {
        return Ok(());
    };
    let policy = octipus_api::policy::read(&path).map_err(|problems| {
        anyhow::anyhow!("policy file {}: {}", path.display(), problems.join("; "))
    })?;
    tracing::info!(path = %path.display(), limits = ?policy.summary(), "Policy file in force");
    octipus_api::policy::install(policy);
    Ok(())
}

/// The application database, with the policy file's locked values written
/// before anything reads the settings.
async fn connect(url: &Secret, database: &DatabaseConfig) -> anyhow::Result<sqlx::PgPool> {
    let pool = octipus_db::connect(url, database).await?;
    octipus_api::policy::apply(&pool, octipus_api::policy::current())
        .await
        .context("cannot write the locked settings of the policy file")?;
    Ok(pool)
}

/// Clears out what modules and deleted spaces no longer need, again and again.
async fn sweep(state: Arc<octipus_api::AppState>) {
    let mut every = tokio::time::interval(std::time::Duration::from_mins(1));
    let mut hourly = tokio::time::interval(std::time::Duration::from_hours(1));
    loop {
        tokio::select! {
            _ = every.tick() => octipus_api::sweep_modules(&state).await,
            _ = hourly.tick() => octipus_api::sweep_purged_space_files(&state).await,
        }
    }
}

async fn serve_on(
    config: Config,
    env: Env,
    url: Option<Secret>,
    scratch: Option<Secret>,
) -> anyhow::Result<()> {
    let web_dist = web_dist_dir(config.web_dist_dir)?;
    let mut state =
        octipus_api::AppState::new(config.metrics_token, web_dist.clone())?.with_env(env.clone());
    // Node's `clearStaleRoleTurnLeases` clears every lease when one process
    // owns the database by nature (embedded) or by declaration.
    let all_leases =
        scratch.is_some() || env.get("OCTIPUS_SINGLE_PROCESS").map(String::as_str) == Some("1");
    let mcp_token = mcp_token_path(&env);
    if let Some(scratch) = scratch {
        state = state.with_scratch_dsn(scratch);
    }
    let cron_owner = CronOwner::parse(env.get("OCTIPUS_CRON_OWNER").map(String::as_str))
        .map_err(anyhow::Error::msg)?;
    let mut cron_pool = None;
    // Route groups need the database; without one, only `/health`, `/metrics`
    // and the web app answer.
    if let Some(url) = &url {
        // Backups dump the database boot connected to (review B1).
        octipus_api::cron::set_application_dsn(url.clone());
        let pool = connect(url, &config.database).await?;
        if cron_owner != CronOwner::Off {
            check_cron(&pool).await?;
            cron_pool = Some((pool.clone(), std::sync::Arc::new(env.clone())));
        }
        state = state.with_native(octipus_api::pipeline::Native::new(pool, env));
    } else {
        anyhow::ensure!(
            cron_owner != CronOwner::Rust,
            "OCTIPUS_CRON_OWNER=rust needs DATABASE_URL"
        );
        tracing::warn!("DATABASE_URL unset: route groups are not served");
    }
    let state = Arc::new(state);
    let app = octipus_api::router(Arc::clone(&state));
    octipus_api::resolve_gateway_limits(&state)
        .await
        .map_err(anyhow::Error::msg)?;

    let addr = (config.api.host.as_str(), config.api.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {}:{}", addr.0, addr.1))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        web_dist = ?web_dist,
        "octipus front listening"
    );
    octipus_api::first_account::announce(&state, listener.local_addr()?).await;
    // `security.shellSandbox=auto` checks once whether its runner starts here.
    octipus_tools::shell::sandbox::warm_up().await;
    octipus_api::settle_previous(&state).await;
    // Only after the bind succeeded: a failed start must not consume due slots.
    let queue_pool = cron_pool.as_ref().map(|(pool, _)| pool.clone());
    // Node's boot one-shots, before the cron loop, documents and channels.
    if cron_pool.is_some() {
        octipus_api::boot_workers::boot(&state, all_leases, &mcp_token).await;
    }
    let cron = cron_pool.map(start_cron);
    let sweep = cron
        .as_ref()
        .map(|_| tokio::spawn(sweep(Arc::clone(&state))));
    octipus_api::start_background(&state);
    let owned = if cron.is_some() {
        octipus_api::boot_workers::start(&state)
    } else {
        Vec::new()
    };
    let queue = queue_pool.map(|pool| start_task_queue(&state, pool));
    axum::serve(
        listener,
        axum::ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<SocketAddr>(
            octipus_api::trailing_slash_lenient(app),
        ),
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
    if let Some(task) = sweep {
        task.abort();
    }
    if let Some(task) = queue {
        task.abort();
    }
    for task in owned {
        task.abort();
    }
    octipus_api::stop_background().await;
    // What members typed into open space notes is saved before exit.
    octipus_api::flush_documents(&state).await;
    octipus_api::stop_speech_workers().await;
    tracing::info!("shut down");
    Ok(())
}

/// `~/.octipus/mcp-token` (`ensureMcpBootstrapToken`).
fn mcp_token_path(env: &Env) -> PathBuf {
    env.get("HOME")
        .map_or_else(PathBuf::new, PathBuf::from)
        .join(".octipus")
        .join("mcp-token")
}

/// Preflight for the cron topic, run before binding. Every action Node's `executeAction` knows runs
/// natively; refuses only while an enabled schedule hook names an action no
/// backend knows (Node fails it as `Unknown action type`), so the stored
/// rows get fixed before the switch.
/// Node's boot also seeds the system data first, before the role registry
/// loads; a failed step is logged and the boot goes on.
async fn check_cron(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    for (step, err) in octipus_db::seed::seed(pool).await {
        tracing::error!(step, %err, "System-data seed failed — continuing boot");
    }
    let blocked = octipus_api::cron::non_native_hooks(pool).await?;
    if !blocked.is_empty() {
        let list: Vec<String> = blocked
            .iter()
            .map(|(id, a)| format!("{id} ({a})"))
            .collect();
        anyhow::bail!(
            "cron: {} enabled schedule hook(s) use an unknown action type: {}. \
             Fix or disable these hooks.",
            blocked.len(),
            list.join(", ")
        );
    }
    Ok(())
}

/// Take the cron topic and the role-heartbeat side of task wakeups; call
/// only once the listener is bound. The `tasks:queue` consumer starts with the state
/// ([`start_task_queue`]).
fn start_cron(
    (pool, env): (sqlx::PgPool, std::sync::Arc<Env>),
) -> [tokio::task::JoinHandle<()>; 2] {
    tracing::info!("this process runs the schedule hooks and task-wakeup heartbeats");
    [
        tokio::spawn(octipus_api::task_wakeups::run_listener(pool.clone())),
        tokio::spawn(octipus_api::cron::run_loop(
            pool,
            env,
            std::time::Duration::from_mins(1),
        )),
    ]
}

/// Node's `getScheduler().start()` (5 worker loops) for the `tasks:queue`
/// types Rust handles, after the artifact chains are re-armed
/// (`bootstrap_artifact_tasks`).
fn start_task_queue(
    state: &Arc<octipus_api::AppState>,
    db: sqlx::PgPool,
) -> tokio::task::JoinHandle<()> {
    let handlers = octipus_api::task_queue::native_handlers(state);
    tokio::spawn(async move {
        if let Err(err) = octipus_api::task_queue::bootstrap_artifact_tasks(&db).await {
            tracing::warn!(%err, "Artifact task bootstrap failed");
        }
        octipus_api::task_queue::Consumer::new(db, handlers)
            .run(5)
            .await;
    })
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
