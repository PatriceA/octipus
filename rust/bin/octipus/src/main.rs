//! `octipus`: the Rust backend binary. During the port it runs as the
//! strangler front in front of the Node backend (docs/plans/rust-port-plan.md).

mod server;

use std::io::IsTerminal;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use octipus_core::Config;
use octipus_core::config::{LogConfig, LogFormat, LogLevel, load_env_file, process_env};
use tracing_subscriber::filter::LevelFilter;

#[derive(Parser)]
#[command(name = "octipus", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve HTTP on `API_HOST:API_PORT` (`/health`, `/metrics`).
    Serve,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cwd = std::env::current_dir().context("cannot determine the working directory")?;
    let env = load_env_file(process_env(), &cwd)?;
    let config = Config::from_env(&env)?;
    init_tracing(&config.log)?;
    match cli.command {
        Command::Serve => serve(config).await,
    }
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

async fn serve(config: Config) -> anyhow::Result<()> {
    let metrics = server::Metrics::new().context("cannot register metrics")?;
    let state = server::AppState::new(metrics, config.metrics_token, &config.upstream_url)
        .context("invalid OCTIPUS_UPSTREAM_URL")?;
    let app = server::router(Arc::new(state));

    let addr = (config.api.host.as_str(), config.api.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {}:{}", addr.0, addr.1))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        upstream = %config.upstream_url,
        "octipus front listening"
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server failed")?;
    tracing::info!("shut down");
    Ok(())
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
