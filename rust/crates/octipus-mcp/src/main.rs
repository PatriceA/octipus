//! `octipus-mcp` — exposes Octipus (search, agents, sessions, models, chat,
//! tools, …) as MCP tools for CLI models. Rust port of `mcp-server/`, same
//! arguments and environment:
//!
//! ```text
//! octipus-mcp                                   # stdio transport (default)
//! octipus-mcp --transport http --port 3010      # legacy HTTP+SSE, needs MCP_API_KEY
//! octipus-mcp --toolset compact                 # 3 tools that search, describe and call the rest
//! octipus-mcp agent-bridge-client tools         # shell fallback of the agent bridge
//! octipus-mcp agent-bridge-client call <tool> '<JSON arguments>'
//! octipus-mcp practice-server --data plants.json   # invented entries to try project connections with
//! ```
//!
//! Environment: `OCTIPUS_URL` (default `http://localhost:3005`),
//! `OCTIPUS_API_KEY` or `OCTIPUS_USER` + `OCTIPUS_PASSWORD`,
//! `OCTIPUS_MCP_TOOLSET` (`--toolset` wins), `MCP_HOST`, `MCP_API_KEY`,
//! `CORS_ORIGINS`. With `OCTIPUS_AGENT_URL` / `OCTIPUS_AGENT_KEY` set, stdio
//! serves the run-scoped agent bridge instead.

mod agent_bridge;
mod auth;
mod catalog;
mod client;
mod groups;
mod http;
mod practice;
mod server;
mod tools;
mod v8_json;

use std::process::ExitCode;
use std::sync::Arc;

use rmcp::ServiceExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

use crate::agent_bridge::AgentBridge;
use crate::auth::{AuthConfig, env};
use crate::client::OctiClient;
use crate::server::{OctipusServer, parse_toolset};

/// rmcp's stdio transport, with each outgoing line passed through
/// [`v8_json::escape_lone_surrogates`]. Await the handle after the service
/// ends so the last messages reach stdout.
fn stdio() -> (
    (tokio::io::Stdin, tokio::io::DuplexStream),
    tokio::task::JoinHandle<()>,
) {
    let (writer, reader) = tokio::io::duplex(64 * 1024);
    let pump = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(reader).lines();
        let mut out = tokio::io::stdout();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    eprintln!("MCP stdio output error: {e}");
                    break;
                }
            };
            let line = v8_json::escape_lone_surrogates(&line);
            let sent = async {
                out.write_all(line.as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await
            };
            if let Err(e) = sent.await {
                eprintln!("MCP stdio output error: {e}");
                break;
            }
        }
    });
    ((tokio::io::stdin(), writer), pump)
}

/// The value after `--name`, as the Node entry read it.
fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let at = args.iter().position(|a| a == &format!("--{name}"))?;
    args.get(at + 1).map(String::as_str)
}

async fn practice(args: &[String]) -> Result<(), String> {
    let file = arg(args, "data")
        .filter(|f| !f.is_empty())
        .ok_or("practice-server needs --data <file>")?;
    let server = practice::Practice::open(std::path::Path::new(file))?;
    let (io, pump) = stdio();
    let service = server.serve(io).await.map_err(|e| e.to_string())?;
    let _ = service.waiting().await;
    let _ = pump.await;
    Ok(())
}

async fn run(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) == Some("practice-server") {
        return practice(args).await;
    }
    let toolset = parse_toolset(
        arg(args, "toolset")
            .map(str::to_owned)
            .or_else(|| std::env::var("OCTIPUS_MCP_TOOLSET").ok())
            .as_deref(),
    )?;
    let transport = arg(args, "transport")
        .filter(|t| !t.is_empty())
        .unwrap_or("stdio");
    let octi_url = env("OCTIPUS_URL").unwrap_or_else(|| "http://localhost:3005".into());
    let catalog = Arc::new(catalog::load()?);
    let client = Arc::new(OctiClient::new(&octi_url, AuthConfig::from_env()));

    match transport {
        "stdio" => {
            if env("OCTIPUS_AGENT_URL").is_some() || env("OCTIPUS_AGENT_KEY").is_some() {
                let bridge = AgentBridge::from_env()?;
                let (io, pump) = stdio();
                let service = bridge.serve(io).await.map_err(|e| e.to_string())?;
                let _ = service.waiting().await;
                let _ = pump.await;
            } else {
                let server = OctipusServer::new(catalog, client, toolset);
                let first = server.start_sync();
                let (io, pump) = stdio();
                let service = server.clone().serve(io).await.map_err(|e| e.to_string())?;
                // Runs until stdin closes.
                server.run(service, first).await;
                let _ = pump.await;
            }
            Ok(())
        }
        "http" => {
            let port = arg(args, "port")
                .filter(|p| !p.is_empty())
                .unwrap_or("3010")
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or("Invalid HTTP port")?;
            let host = arg(args, "host")
                .filter(|h| !h.is_empty())
                .map(str::to_owned)
                .or_else(|| env("MCP_HOST"))
                .unwrap_or_else(|| "127.0.0.1".into());
            let origins: Vec<String> = env("CORS_ORIGINS")
                .unwrap_or_else(|| "http://localhost:3007".into())
                .split(',')
                .map(str::to_owned)
                .collect();
            let bridge = http::Bridge::new(
                &std::env::var("MCP_API_KEY").unwrap_or_default(),
                &origins,
                Box::new(move || OctipusServer::new(catalog.clone(), client.clone(), toolset)),
            )?;
            let listener = tokio::net::TcpListener::bind((host.as_str(), port))
                .await
                .map_err(|e| e.to_string())?;
            eprintln!("Octipus MCP server (HTTP/SSE) listening on {host}:{port}");
            let stopping = bridge.clone();
            axum::serve(listener, bridge.router())
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    stopping.close();
                })
                .await
                .map_err(|e| format!("MCP HTTP listener error: {e}"))
        }
        other => Err(format!(
            "Unknown transport: {other}. Use \"stdio\" or \"http\"."
        )),
    }
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
            }
            Err(_) => {
                let _ = ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("agent-bridge-client") {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(agent_bridge::client(&args[1..])));
        return match result {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(run(&args)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Fatal error: {e}");
            ExitCode::FAILURE
        }
    }
}
