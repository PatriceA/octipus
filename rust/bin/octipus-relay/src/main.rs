//! `octipus-relay`: serves the relay, or runs one admin command against its
//! database (`docker compose exec relay octipus-relay invite`).

use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use octipus_relay::Relay;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEFAULT_LISTEN: &str = "0.0.0.0:8100";

#[derive(Parser)]
#[command(
    name = "octipus-relay",
    version,
    about = "Optional hosted relay for Octipus instances"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the relay (the default).
    Serve,
    /// Print a new single-use invite code.
    Invite {
        /// Validity: a number with s, m, h or d.
        #[arg(long, default_value = "7d", value_parser = parse_duration)]
        expires: Duration,
    },
    /// Refuse an instance's calls with 403 and stop queueing for it.
    Disable { id: String },
    /// Undo `disable`.
    Enable { id: String },
    /// Remove an instance with everything queued for it (when its own Leave
    /// could not reach the relay).
    Delete { id: String },
    /// List instances: id, name, created, last poll, disabled, queued.
    List,
    /// Exit 0 when the relay on the port of `RELAY_LISTEN` answers `/healthz`.
    Health,
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    let at = s.char_indices().last().map_or(0, |(i, _)| i);
    let (n, unit) = s.split_at(at);
    let n: u64 = n.parse().map_err(|_| format!("not a duration: {s}"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86_400,
        _ => return Err(format!("not a duration: {s} (use s, m, h or d)")),
    };
    Ok(Duration::from_secs(secs))
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

async fn relay() -> anyhow::Result<Relay> {
    let url = env("DATABASE_URL").context("DATABASE_URL is not set")?;
    let public = env("RELAY_PUBLIC_URL").unwrap_or_else(|| "https://relay.octipus.cc".into());
    let mut relay = Relay::connect(&url, public).await?;
    relay.behind_cloudflare = env("RELAY_BEHIND_CLOUDFLARE").is_some_and(|v| v.trim() == "1");
    // The file is read only when the variable is absent.
    let telegram = match env("TELEGRAM_BOT_TOKEN") {
        Some(t) => Some(t),
        None => file("TELEGRAM_BOT_TOKEN_FILE")?,
    };
    let relay = match telegram {
        Some(token) => relay.with_telegram(token.trim().to_owned(), "https://api.telegram.org"),
        None => relay,
    };
    Ok(match slack_app()? {
        Some(app) => relay.with_slack(app),
        None => relay,
    })
}

/// The trimmed content of the file the variable `name` names.
fn file(name: &str) -> anyhow::Result<Option<String>> {
    let Some(path) = env(name) else {
        return Ok(None);
    };
    let t =
        std::fs::read_to_string(&path).with_context(|| format!("{name}: cannot read {path}"))?;
    Ok(Some(t.trim().to_owned()).filter(|t| !t.is_empty()))
}

/// The shared Slack app: all four settings, or none (Slack off).
fn slack_app() -> anyhow::Result<Option<octipus_relay::slack::App>> {
    use base64::Engine;
    let parts = (
        env("SLACK_CLIENT_ID"),
        file("SLACK_CLIENT_SECRET_FILE")?,
        file("SLACK_SIGNING_SECRET_FILE")?,
        file("SLACK_TOKEN_KEY_FILE")?,
    );
    let (Some(id), Some(secret), Some(signing), Some(key)) = parts else {
        if parts != (None, None, None, None) {
            bail!(
                "Slack needs all of SLACK_CLIENT_ID, SLACK_CLIENT_SECRET_FILE, SLACK_SIGNING_SECRET_FILE and SLACK_TOKEN_KEY_FILE"
            );
        }
        return Ok(None);
    };
    let key = base64::engine::general_purpose::STANDARD
        .decode(key)
        .context("SLACK_TOKEN_KEY_FILE: not base64 (openssl rand -base64 32)")?;
    octipus_relay::slack::App::new(
        id.trim().to_owned(),
        secret,
        &signing,
        &key,
        "https://slack.com",
        "https://files.slack.com",
    )
    .map(Some)
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn health(listen: &str) -> anyhow::Result<()> {
    let port = listen.rsplit(':').next().unwrap_or("8100");
    let mut s = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")),
    )
    .await??;
    s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut out = String::new();
    tokio::time::timeout(Duration::from_secs(3), s.read_to_string(&mut out)).await??;
    if out.split_whitespace().nth(1) != Some("200") {
        bail!("unhealthy: {}", out.lines().next().unwrap_or_default());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let listen = env("RELAY_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
    match cli.cmd.unwrap_or(Cmd::Serve) {
        Cmd::Serve => {
            // Plain lines in `docker logs`, colours on a terminal.
            tracing_subscriber::fmt()
                .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
                .init();
            let mut relay = relay().await?;
            if let Some(path) = env("FCM_SERVICE_ACCOUNT_FILE") {
                let push = octipus_relay::push::Push::from_file(&path)
                    .with_context(|| format!("FCM_SERVICE_ACCOUNT_FILE {path}"))?;
                relay.push = Some(std::sync::Arc::new(push));
            }
            let listener = tokio::net::TcpListener::bind(&listen)
                .await
                .with_context(|| format!("cannot listen on {listen}"))?;
            tracing::info!(%listen, public_url = %relay.public_url, push = relay.push.is_some(), telegram = relay.telegram.is_some(), slack = relay.slack.is_some(), "relay listening");
            octipus_relay::serve(relay, listener, shutdown()).await?;
        }
        Cmd::Invite { expires } => {
            let relay = relay().await?;
            let code = octipus_relay::create_invite(&relay.db, expires, "cli").await?;
            println!("{code}");
            eprintln!(
                "Single use, valid for {} h. Enroll at {} from Settings → Relay.",
                expires.as_secs() / 3600,
                relay.public_url
            );
        }
        Cmd::Disable { id } => {
            let relay = relay().await?;
            if !octipus_relay::set_disabled(&relay.db, &id, true).await? {
                bail!("no instance {id}");
            }
            println!("disabled {id}");
        }
        Cmd::Enable { id } => {
            let relay = relay().await?;
            if !octipus_relay::set_disabled(&relay.db, &id, false).await? {
                bail!("no instance {id}");
            }
            println!("enabled {id}");
        }
        Cmd::Delete { id } => {
            let relay = relay().await?;
            if !octipus_relay::delete_instance(&relay.db, &id).await? {
                bail!("no instance {id}");
            }
            println!("deleted {id}");
        }
        Cmd::List => {
            let relay = relay().await?;
            for line in octipus_relay::list(&relay.db).await? {
                println!("{line}");
            }
        }
        Cmd::Health => health(&listen).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_or_are_refused() {
        assert_eq!(parse_duration("7d"), Ok(Duration::from_hours(168)));
        assert_eq!(parse_duration("30m"), Ok(Duration::from_mins(30)));
        assert!(parse_duration("7").is_err());
        assert!(parse_duration("d").is_err());
        assert!(parse_duration("1w").is_err());
        assert!(parse_duration("7é").is_err());
    }
}
