//! One-shot CLI completions (`CLIProvider.complete`,
//! src/models/providers/cli-provider.ts): the prompt goes to the vendor CLI
//! on stdin, never in argv; the child gets the allowlisted environment of the
//! agent worker ([`super::worker::cli_env_for`]), never the server's.
//!
//! Every completion runs tool-less where the CLI has a tool-less mode (Claude
//! Code: `--tools=` with an empty MCP config and locked settings, in an empty
//! directory). The one exception is `allow_cli_tools`, set only by an
//! approved plugin `model:complete` (`plugin:<name>` request type): a CLI
//! with no tool-less mode (Codex, Vibe) then runs with its normal arguments
//! in a fresh empty directory of its own, removed afterwards.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt as _;

use super::args::{io_error, write_private};
use super::worker::{CliTool, CredentialOwner, cli_env_for, discover_codex_mcp_servers};

type Env = Vec<(String, String)>;

/// `acquireCliSlot`: at most `OCTIPUS_CLI_MAX_CONCURRENT` (default 2) one-shot
/// completions and compaction passes run at once; the rest queue.
#[allow(clippy::expect_used, clippy::missing_panics_doc)] // the semaphore is never closed
pub async fn acquire_cli_slot() -> tokio::sync::OwnedSemaphorePermit {
    static SLOTS: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| {
            let max = std::env::var("OCTIPUS_CLI_MAX_CONCURRENT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map_or(2, |n| n.max(1));
            std::sync::Arc::new(tokio::sync::Semaphore::new(max))
        });
    // The semaphore is never closed.
    std::sync::Arc::clone(&SLOTS)
        .acquire_owned()
        .await
        .expect("CLI slot semaphore is never closed")
}

/// How long one completion may run (`execCli`'s default timeout).
pub const COMPLETION_TIMEOUT: Duration = Duration::from_mins(5);

/// One completion request.
pub struct OneShot<'a> {
    pub tool: &'static CliTool,
    /// The resolved binary (`configuredCliBinary`).
    pub binary: &'a Path,
    /// `buildPrompt(messages)`: `[System] …`, user and `[Octipus] …` parts.
    pub prompt: String,
    /// An approved plugin call (`allowCliTools` with a `plugin:` request type).
    pub allow_cli_tools: bool,
    /// The row's `cliAgent.inheritApiKeys`.
    pub inherit_api_keys: bool,
    pub owner: Option<&'a CredentialOwner>,
    /// `toolConfig.buildEnv(settings)`: the z.ai GLM / Kimi account and model.
    pub provider_env: Env,
    /// The server's environment.
    pub process_env: &'a Env,
    /// `os.tmpdir()`.
    pub tmp_dir: &'a Path,
    pub workspace_root: &'a Path,
    pub timeout: Duration,
}

/// What the CLI answered (`CompletionResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneShotAnswer {
    pub content: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The CLI reported usage.
    pub usage_available: bool,
    pub model: &'static str,
}

/// `buildPrompt`: system parts as `[System] …`, assistant parts as `[Octipus] …`.
#[must_use]
pub fn build_prompt(system: Option<&str>, prompt: &str) -> String {
    let mut parts = vec![];
    if let Some(s) = system.filter(|s| !s.is_empty()) {
        parts.push(format!("[System] {s}"));
    }
    parts.push(prompt.to_owned());
    parts.join("\n\n")
}

/// A completion directory, removed on drop (`freshCompletionDir().remove`).
struct Fresh(PathBuf);

impl Drop for Fresh {
    fn drop(&mut self) {
        // ponytail: best effort, as Node's `rmSync(..., { force: true })` in a try.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fresh_dir(tmp_dir: &Path) -> Result<Fresh, String> {
    let parent = tmp_dir.join("octipus-cli");
    std::fs::create_dir_all(&parent).map_err(io_error("Cannot create the CLI config directory"))?;
    let dir = tempfile::Builder::new()
        .prefix("completion-tools-")
        .tempdir_in(&parent)
        .map_err(io_error("Cannot create the completion directory"))?;
    Ok(Fresh(dir.keep()))
}

/// `emptyCompletionDir`: the shared empty cwd of an install row's tool-less call.
fn empty_dir(tmp_dir: &Path) -> Result<PathBuf, String> {
    let dir = tmp_dir.join("octipus-cli").join("completion-cwd");
    std::fs::create_dir_all(&dir).map_err(io_error("Cannot create the completion directory"))?;
    Ok(dir)
}

/// `getEmptyMcpConfigPath` and `getClaudeSpaceSettingsPath(false)`.
fn claude_files(tmp_dir: &Path) -> Result<(String, String), String> {
    let dir = tmp_dir.join("octipus-cli");
    std::fs::create_dir_all(&dir).map_err(io_error("Cannot create the CLI config directory"))?;
    let mcp = dir.join("mcp-config-empty.json");
    write_private(&mcp, r#"{"mcpServers":{}}"#)
        .map_err(io_error("Cannot write the CLI MCP config"))?;
    let settings = dir.join("claude-space.json");
    write_private(
        &settings,
        r#"{"permissions":{"allow":[],"defaultMode":"default","disableBypassPermissionsMode":"disable"},"enableAllProjectMcpServers":false,"hooks":{}}"#,
    )
    .map_err(io_error("Cannot write the Claude space settings"))?;
    Ok((
        mcp.to_string_lossy().into_owned(),
        settings.to_string_lossy().into_owned(),
    ))
}

fn no_oneshot(tool: &CliTool) -> String {
    format!(
        "{} does not answer one-shot completions yet; bind another CLI or an API model to the lane.",
        tool.name
    )
}

fn no_toolless(tool: &CliTool) -> String {
    format!(
        "{} cannot answer one-shot completions: it has no mode without its own tools. Use it as an agent model (/model) instead of binding it to a lane.",
        tool.name
    )
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn num(v: Option<&Value>, key: &str) -> Option<u64> {
    v.and_then(|v| v.get(key)).and_then(Value::as_u64)
}

/// `parseClaudeStyleOutput`: `{ result, usage }`, else the trimmed stdout.
fn parse_claude(stdout: &str, model: &'static str) -> OneShotAnswer {
    let Ok(data) = serde_json::from_str::<Value>(stdout) else {
        return plain(stdout, model);
    };
    let content = match &data {
        Value::String(s) => s.clone(),
        _ => str_of(&data, "result")
            .or_else(|| str_of(&data, "content"))
            .unwrap_or_else(|| data.to_string()),
    };
    let usage = data.get("usage");
    let top_in = num(Some(&data), "input_tokens");
    let input = top_in.or_else(|| num(usage, "input_tokens")).unwrap_or(0)
        + num(usage, "cache_read_input_tokens").unwrap_or(0)
        + num(usage, "cache_creation_input_tokens").unwrap_or(0);
    OneShotAnswer {
        content,
        input_tokens: input,
        output_tokens: num(Some(&data), "output_tokens")
            .or_else(|| num(usage, "output_tokens"))
            .unwrap_or(0),
        usage_available: top_in.is_some() || num(usage, "input_tokens").is_some(),
        model,
    }
}

/// Codex's `parseOutput`: the last `agent_message`, usage from `turn.completed`.
fn parse_codex(stdout: &str) -> OneShotAnswer {
    let mut out = OneShotAnswer {
        model: "cli/codex-cli",
        ..OneShotAnswer::default()
    };
    let lines: Vec<&str> = stdout.trim().lines().filter(|l| !l.is_empty()).collect();
    for line in &lines {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = e.get("type").and_then(Value::as_str);
        let item = e.get("item");
        if kind == Some("item.completed")
            && item.and_then(|i| i.get("type")).and_then(Value::as_str) == Some("agent_message")
            && let Some(t) = item.and_then(|i| str_of(i, "text"))
        {
            out.content = t;
        } else if let (Some("message"), Some(t)) = (kind, str_of(&e, "content")) {
            out.content = t;
        } else if let (Some("result"), Some(t)) = (kind, str_of(&e, "text")) {
            out.content = t;
        } else if kind == Some("turn.completed") && e.get("usage").is_some() {
            out.usage_available = true;
            out.input_tokens = num(e.get("usage"), "input_tokens").unwrap_or(out.input_tokens);
            out.output_tokens = num(e.get("usage"), "output_tokens").unwrap_or(out.output_tokens);
        }
    }
    if out.content.is_empty() && !lines.is_empty() {
        out.content = serde_json::from_str::<Value>(stdout)
            .ok()
            .and_then(|d| {
                str_of(&d, "result")
                    .or_else(|| str_of(&d, "content"))
                    .or_else(|| str_of(&d, "text"))
            })
            .unwrap_or_else(|| stdout.trim().to_owned());
    }
    out
}

fn plain(stdout: &str, model: &'static str) -> OneShotAnswer {
    OneShotAnswer {
        content: octipus_models::js::trim(stdout).to_owned(),
        model,
        ..OneShotAnswer::default()
    }
}

/// Codex's `buildArgsAsync`: every MCP server it would load disabled by
/// name, else `--ignore-user-config`; the prompt on stdin (`-`).
async fn codex_args(cwd: &Path, env: &Env) -> Vec<String> {
    let mut args = vec!["exec".to_owned(), "--json".to_owned()];
    match discover_codex_mcp_servers(cwd, env).await {
        Ok(servers) if !servers.is_empty() => {
            let off: Vec<String> = servers
                .iter()
                .map(|s| format!("{}={{enabled=false}}", Value::from(s.name.clone())))
                .collect();
            args.extend([
                "-c".to_owned(),
                format!("mcp_servers={{{}}}", off.join(",")),
            ]);
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(%err, "Codex MCP discovery failed for one-shot completion — falling back to --ignore-user-config");
            args.push("--ignore-user-config".to_owned());
        }
    }
    args.push("-".to_owned());
    args
}

/// Claude Code's `toolLessArgs`: no tool, no MCP server, locked settings, in
/// an empty directory (a personal row's: its owner's work directory).
fn claude_launch(req: &OneShot<'_>) -> Result<(PathBuf, Vec<String>), String> {
    let (mcp, settings) = claude_files(req.tmp_dir)?;
    let cwd = if let Some(o) = req.owner {
        req.workspace_root
            .join("users")
            .join(&o.user_id)
            .join("cli-workdir")
    } else {
        empty_dir(req.tmp_dir)?
    };
    std::fs::create_dir_all(&cwd).map_err(io_error("Cannot create the completion directory"))?;
    let args = [
        "-p",
        "--output-format",
        "json",
        "--strict-mcp-config",
        "--mcp-config",
        &mcp,
        "--tools=",
        "--setting-sources=",
        "--settings",
        &settings,
    ];
    Ok((cwd, args.map(str::to_owned).to_vec()))
}

/// `text` with every secret (and its encodings) masked.
#[must_use]
pub fn mask_secrets(text: String, secrets: &[String]) -> String {
    match crate::credential_redaction::redact_credential_data(&Value::String(text), secrets) {
        Value::String(s) => s,
        _ => String::new(),
    }
}

/// `CLIProvider.complete` for one CLI: launch, stdin prompt, parsed answer.
///
/// # Errors
/// Node's refusals (no tool-less mode without the approval, an argv-only
/// CLI), a launch failure, a timeout, or a non-zero exit with its stderr.
pub async fn complete(req: OneShot<'_>) -> Result<OneShotAnswer, String> {
    let tool = req.tool;
    let mut tool_env: Env = req.provider_env.clone();
    let mut fresh = None;
    let (cwd, args, label): (PathBuf, Vec<String>, &'static str) = match tool.adapter {
        // `toolLessArgs`, prompt on stdin. Its variants (z.ai GLM, Kimi) run
        // the same arguments against the account `buildEnv` resolved.
        "Claude Code" if tool.name == "Claude Code" || !req.provider_env.is_empty() => {
            let (cwd, args) = claude_launch(&req)?;
            let label = match tool.model_provider {
                "zai" => "cli/glm",
                "moonshot" => "cli/kimi",
                _ => "cli/claude-code",
            };
            (cwd, args, label)
        }
        "Claude Code" => {
            return Err(format!(
                "{}: no account is configured for this CLI.",
                tool.name
            ));
        }
        // These run with tools no cap reaches, so a capped server has none.
        _ if !req.allow_cli_tools || super::cap::current().is_some() => {
            return Err(no_toolless(tool));
        }
        "Codex CLI" => {
            let dir = fresh_dir(req.tmp_dir)?;
            let cwd = dir.0.clone();
            fresh = Some(dir);
            let env = cli_env_for(
                req.owner,
                tool,
                &tool_env,
                req.inherit_api_keys,
                req.process_env,
                req.workspace_root,
            )?;
            let args = codex_args(&cwd, &env).await;
            (cwd, args, "cli/codex-cli")
        }
        "Mistral Vibe" => {
            let dir = fresh_dir(req.tmp_dir)?;
            let cwd = dir.0.clone();
            // `getEmptyVibeHome`: a VIBE_HOME with no MCP server.
            let home = cwd.join(".vibe-home");
            std::fs::create_dir_all(&home).map_err(io_error("Cannot create the Vibe home"))?;
            write_private(&home.join("config.toml"), "mcp_servers = []\n")
                .map_err(io_error("Cannot write the Vibe config"))?;
            tool_env.push(("VIBE_HOME".into(), home.to_string_lossy().into_owned()));
            fresh = Some(dir);
            let args = ["-p", "--output", "json", "--trust", "--auto-approve"];
            (cwd, args.map(str::to_owned).to_vec(), "cli/vibe")
        }
        "Copilot" => return Err(no_oneshot(tool)),
        _ => {
            return Err(format!(
                "{} takes its prompt only as a command-line argument, so it cannot receive this prompt safely; bind another CLI or an API model to the lane.",
                tool.name
            ));
        }
    };
    if req.allow_cli_tools && tool.name != "Claude Code" {
        tracing::info!(
            tool = tool.name,
            "CLI completion with the CLI's own tools (an approved plugin call)"
        );
    }
    let env = cli_env_for(
        req.owner,
        tool,
        &tool_env,
        req.inherit_api_keys,
        req.process_env,
        req.workspace_root,
    )?;
    let slot = acquire_cli_slot().await;
    let stdout = exec(req.binary, &args, &env, &cwd, &req.prompt, req.timeout).await;
    drop(slot);
    drop(fresh);
    let stdout = stdout.map_err(|e| {
        // The CLI's stderr can echo the account token it was launched with.
        let secrets: Vec<String> = req
            .owner
            .and_then(|o| o.token.clone())
            .into_iter()
            .chain(req.provider_env.iter().map(|(_, v)| v.clone()))
            .filter(|v| !v.is_empty())
            .collect();
        let e = mask_secrets(e, &secrets);
        if tool.is_quota_error(&e) {
            format!("Quota exhausted for {}: {e}", tool.name)
        } else {
            e
        }
    })?;
    Ok(match tool.adapter {
        "Codex CLI" => parse_codex(&stdout),
        "Mistral Vibe" => OneShotAnswer {
            content: super::vendors::vibe_answer(&stdout),
            ..plain("", label)
        },
        _ => parse_claude(&stdout, label),
    })
}

/// `execCli`: spawn with the given env only, prompt on stdin, killed on timeout.
pub(super) async fn exec(
    binary: &Path,
    args: &[String],
    env: &Env,
    cwd: &Path,
    stdin: &str,
    timeout: Duration,
) -> Result<String, String> {
    let shown = binary.display();
    let mut child = tokio::process::Command::new(binary)
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Failed to spawn {shown}: {e}"))?;
    if let Some(mut pipe) = child.stdin.take() {
        // A CLI that exits before reading its stdin is judged by its exit below.
        let _ = pipe.write_all(stdin.as_bytes()).await;
    }
    // ponytail: output is buffered whole; Node caps it at execCli's maxBuffer.
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("{shown} timed out after {}ms", timeout.as_millis()))?
        .map_err(|e| format!("{shown} failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        return Err(format!(
            "{shown} exited with code {}: {}",
            out.status
                .code()
                .map_or_else(|| "null".into(), |c| c.to_string()),
            detail.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_output_reads_result_and_usage_else_plain_text() {
        let a = parse_claude(
            r#"{"result":"hi","usage":{"input_tokens":3,"cache_read_input_tokens":2,"output_tokens":4}}"#,
            "cli/claude-code",
        );
        assert_eq!(
            (
                a.content.as_str(),
                a.input_tokens,
                a.output_tokens,
                a.usage_available
            ),
            ("hi", 5, 4, true)
        );
        assert_eq!(parse_claude(" plain \n", "m").content, "plain");
    }

    #[test]
    fn codex_output_takes_the_last_agent_message() {
        let out = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"one\"}}\nnoise\n{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":2}}\n";
        let a = parse_codex(out);
        assert_eq!(
            (a.content.as_str(), a.input_tokens, a.output_tokens),
            ("one", 7, 2)
        );
    }

    #[tokio::test]
    async fn a_tool_less_call_on_a_vendor_without_that_mode_errors() {
        let tool = super::super::worker::cli_tool_for("cli/codex").unwrap();
        let none = Vec::new();
        let err = complete(OneShot {
            tool,
            binary: Path::new("/nonexistent"),
            prompt: "hi".into(),
            allow_cli_tools: false,
            inherit_api_keys: false,
            owner: None,
            provider_env: Vec::new(),
            process_env: &none,
            tmp_dir: Path::new("/tmp"),
            workspace_root: Path::new("/tmp"),
            timeout: Duration::from_secs(1),
        })
        .await
        .unwrap_err();
        assert!(err.contains("no mode without its own tools"), "{err}");
    }

    #[test]
    fn secrets_are_masked_out_of_error_text() {
        let m = mask_secrets(
            "401 for token sk-secret-123 here".into(),
            &["sk-secret-123".into()],
        );
        assert!(!m.contains("sk-secret-123"), "{m}");
    }

    #[test]
    fn prompt_marks_the_system_part() {
        assert_eq!(
            build_prompt(Some("be brief"), "hi"),
            "[System] be brief\n\nhi"
        );
        assert_eq!(build_prompt(Some(""), "hi"), "hi");
    }
}
