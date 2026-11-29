//! The network-shell guard of managed CLI agents (src/core/cli-shell-guard.ts):
//! a pre-tool-use hook that blocks shell commands talking to integrations
//! (authenticated or mutating HTTP clients, script clients, a local MCP
//! endpoint), so agents reach services through Octipus's registered tools.
//! `# octipus-fallback: <reason>` in the command lets it through.
//!
//! Node serialised [`block_reason`] into a `.cjs` script that the vendor ran
//! with `node`. The Rust install has no Node: the hook is the `octipus`
//! binary's `cli-shell-guard` subcommand, which runs [`hook_output`] on its
//! stdin. The launch wiring (Claude `--settings`, Codex `-c hooks.PreToolUse`)
//! is in [`super::args`]; the hook's command line is [`super::BuildEnv::shell_guard_hook`].

use std::sync::LazyLock;

use octipus_models::js::{stringify, trim};
use regress::Regex;
use serde_json::{Value, json};

use super::command::{group, re, replace_all};
use super::parser::truthy;

/// Tool names the Claude/Codex hook matches.
pub const SHELL_GUARD_TOOL_MATCHER: &str = "Bash|PowerShell";

/// The denial every blocked call reports, followed by ` (<reason>)`.
pub const SHELL_GUARD_MESSAGE: &str = "Blocked by Octipus: this shell API/client call may bypass registered tools. Public unauthenticated curl GET/HEAD requests and package installation are allowed. Use Octipus mcp_list_tools/mcp_call_tool for MCP servers, or list_tools/describe_tool/call_discovered_tool for integrations. If no suitable tool exists, re-run the command with the comment `# octipus-fallback: <reason>` appended.";

struct Patterns {
    fallback: Regex,
    heredoc: Regex,
    script_header: Regex,
    head_prefix: Regex,
    head_word: Regex,
    curl_dynamic: Regex,
    word: Regex,
    quoted_word: Regex,
    curl_binary: Regex,
    short_flags: Regex,
    digit_or_bracket: Regex,
    private_host: Regex,
    mcp_path: Regex,
    powershell_client: Regex,
    script_runtime: Regex,
    pip: Regex,
    inline_script: Regex,
    literals: Regex,
    network_call: Regex,
    local_mcp: Regex,
}

static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    fallback: re(r"#\s*octipus-fallback:[ \t]*\S", ""),
    heredoc: re(
        r#"([^\n]*?)<<-?\s*['"]?([A-Za-z_][A-Za-z0-9_]*)['"]?[^\n]*\n([\s\S]*?)\n\2(?:\n|$)"#,
        "g",
    ),
    script_header: re(r"\b(python[\d.]*|py|node|bun|deno)\b", ""),
    head_prefix: re(r"^(?:\w+=\S*\s+|(?:sudo|exec|env|time|&|\()\s*)+", "i"),
    head_word: re(r#"^["']?([^\s"']+)"#, ""),
    curl_dynamic: re(r"[$`\\]", ""),
    word: re(r#""[^"\n]*"|'[^'\n]*'|[^\s]+"#, "g"),
    quoted_word: re(r#"^(['"])(.*)\1$"#, ""),
    curl_binary: re(r"^(.+[/\\])?curl(?:\.exe)?$", "i"),
    short_flags: re(r"^-[sSfIL]+$", ""),
    digit_or_bracket: re(r"^(?:\d|\[)", ""),
    private_host: re(r"(?:^|\.)(?:localhost|local|internal|test|invalid)$", ""),
    mcp_path: re(r"(?:^|\/)mcp(?:\/|$)", "i"),
    powershell_client: re(
        r"\bInvoke-(WebRequest|RestMethod)\b|Net\.WebClient|System\.Net\.Http|Start-BitsTransfer",
        "i",
    ),
    script_runtime: re(r"^(python[\d.]*|py|node|bun|deno)$", ""),
    pip: re(r"\s-m\s+pip\b", ""),
    inline_script: re(r#"\s(?:-c|-e|--eval)\s+(["'])([\s\S]*)\1\s*$"#, ""),
    literals: re(
        r#""""[\s\S]*?"""|'''[\s\S]*?'''|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|#[^\n]*|\/\/[^\n]*"#,
        "g",
    ),
    network_call: re(
        r"\b(?:requests|httpx|aiohttp|https?|urllib(?:\.request)?)\s*\.\s*(?:get|post|put|patch|delete|request|urlopen|connect)\s*\(|\bfetch\s*\(|\b(?:XMLHttpRequest|WebSocket)\s*\(|\bsocket\s*\.\s*(?:socket|create_connection|connect)\s*\(",
        "",
    ),
    local_mcp: re(r"(localhost|127\.\d+\.\d+\.\d+|\[::1\])(:\d+)?\/mcp\b", "i"),
});

fn test(re: &Regex, text: &str) -> bool {
    re.find(text).is_some()
}

/// The first word of a shell segment, without directory, case or `.exe`.
fn head(segment: &str) -> String {
    let t = trim(segment);
    let t = match RE.head_prefix.find(t) {
        Some(m) => format!("{}{}", &t[..m.start()], &t[m.end()..]),
        None => t.to_owned(),
    };
    let first = RE
        .head_word
        .find(&t)
        .and_then(|m| group(&m, &t, 1).map(str::to_owned))
        .unwrap_or_default();
    let last = first.rsplit(['\\', '/']).next().unwrap_or_default();
    let lower = last.to_lowercase();
    match lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
    {
        Some(stem) => stem.to_owned(),
        None => lower,
    }
}

/// A plain public `curl` GET/HEAD: no auth, uploads, headers, config files,
/// dynamic arguments, private hosts or MCP paths.
fn public_curl_read(segment: &str) -> bool {
    if test(&RE.curl_dynamic, segment) {
        return false;
    }
    let mut words: Vec<String> = RE
        .word
        .find_iter(segment)
        .map(|m| {
            let w = &segment[m.range()];
            RE.quoted_word
                .find(w)
                .and_then(|q| group(&q, w, 2).map(str::to_owned))
                .unwrap_or_else(|| w.to_owned())
        })
        .collect();
    if words.is_empty() || !test(&RE.curl_binary, &words.remove(0)) {
        return false;
    }
    let mut urls = 0;
    let mut i = 0;
    while i < words.len() {
        let word = words[i].as_str();
        if [
            "-o",
            "--output",
            "--max-time",
            "--connect-timeout",
            "--retry",
        ]
        .contains(&word)
        {
            i += 1;
            match words.get(i) {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {}
                _ => return false,
            }
        } else if word == "-X" || word == "--request" {
            i += 1;
            if !words.get(i).is_some_and(|m| m == "GET" || m == "HEAD") {
                return false;
            }
        } else if !(test(&RE.short_flags, word)
            || [
                "--silent",
                "--show-error",
                "--fail",
                "--head",
                "--location",
                "--compressed",
            ]
            .contains(&word))
        {
            let Ok(url) = url::Url::parse(word) else {
                return false;
            };
            let host = url.host_str().unwrap_or_default().to_lowercase();
            if !matches!(url.scheme(), "https" | "http")
                || !url.username().is_empty()
                || url.password().is_some()
                || !host.contains('.')
                || test(&RE.digit_or_bracket, &host)
                || test(&RE.private_host, &host)
                || test(&RE.mcp_path, url.path())
            {
                return false;
            }
            urls += 1;
        }
        i += 1;
    }
    urls > 0
}

/// `shellGuardBlockReason`: why `command` is blocked, or `None` when it may run.
#[must_use]
pub fn block_reason(command: &str) -> Option<&'static str> {
    if test(&RE.fallback, command) {
        return None;
    }
    // Data heredocs leave shell matching; executable script bodies are kept.
    let mut bodies: Vec<String> = Vec::new();
    for m in RE.heredoc.find_iter(command) {
        let header = group(&m, command, 1).unwrap_or_default();
        if test(&RE.script_header, header) {
            bodies.push(group(&m, command, 3).unwrap_or_default().to_owned());
        }
    }
    let command = replace_all(&RE.heredoc, command, |m| {
        format!("{}\n", group(m, command, 1).unwrap_or_default())
    });
    // ponytail: first word per segment, not a shell parser; quoted separators split early, which only ever over-blocks.
    let mut segments: Vec<String> = Vec::new();
    let (mut segment, mut quote) = (String::new(), None::<char>);
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            segment.push(c);
            i += 1;
            segment.push(chars[i]);
        } else if let Some(q) = quote {
            segment.push(c);
            if c == q {
                quote = None;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
            segment.push(c);
        } else if matches!(c, ';' | '|' | '\n') || (c == '&' && chars.get(i + 1) == Some(&'&')) {
            // Commit messages may mention client commands without running them.
            if head(&segment) != "git" {
                segments.push(std::mem::take(&mut segment));
            }
            segment.clear();
            if c == '&' {
                i += 1;
            }
        } else {
            segment.push(c);
        }
        i += 1;
    }
    if head(&segment) != "git" {
        segments.push(segment);
    }
    // An integration-routing hint, not a network security boundary.
    let http_client = segments.iter().any(|s| {
        let h = head(s);
        if h == "curl" {
            !public_curl_read(s)
        } else {
            [
                "wget",
                "iwr",
                "irm",
                "invoke-webrequest",
                "invoke-restmethod",
            ]
            .contains(&h.as_str())
        }
    }) || segments.iter().any(|s| test(&RE.powershell_client, s));
    if http_client {
        return Some("shell HTTP client");
    }
    let mut scripts = bodies;
    for s in &segments {
        if !test(&RE.script_runtime, &head(s)) || test(&RE.pip, s) {
            continue;
        }
        if let Some(m) = RE.inline_script.find(s) {
            scripts.push(group(&m, s, 2).unwrap_or_default().to_owned());
        }
    }
    // String literals and comments are data, not network calls.
    let code = scripts
        .iter()
        .map(|s| replace_all(&RE.literals, s, |_| " ".into()))
        .collect::<Vec<_>>()
        .join("\n");
    if test(&RE.network_call, &code) {
        return Some("network call from a script");
    }
    if segments.iter().any(|s| test(&RE.local_mcp, s)) {
        return Some("local MCP endpoint");
    }
    None
}

/// The hook body: the vendor's `PreToolUse` payload in, the denial (or nothing) out.
///
/// Claude and Codex send `tool_input.command` and read `hookSpecificOutput`;
/// Antigravity sends `toolCall.args.CommandLine` and reads `{decision, reason}`.
/// Unparseable input fails open: a guard bug must not wedge every shell call.
#[must_use]
pub fn hook_output(raw: &str) -> String {
    let Ok(input) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    let agy = truthy(input.get("toolCall"));
    let command = if agy {
        input
            .get("toolCall")
            .and_then(|t| t.get("args"))
            .filter(|a| truthy(Some(a)))
            .and_then(|a| a.get("CommandLine"))
    } else {
        input
            .get("tool_input")
            .and_then(|t| truthy(Some(t)).then(|| t.get("command")).flatten())
    };
    let Some(reason) = command.and_then(Value::as_str).and_then(block_reason) else {
        return String::new();
    };
    let message = format!("{SHELL_GUARD_MESSAGE} ({reason})");
    stringify(&if agy {
        json!({ "decision": "deny", "reason": message })
    } else {
        json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse",
            "permissionDecision": "deny", "permissionDecisionReason": message } })
    })
}

/// The hook command line for the `octipus` executable at `exe`
/// ([`super::BuildEnv::shell_guard_hook`]).
#[must_use]
pub fn hook_command(exe: &std::path::Path) -> String {
    format!("\"{}\" cli-shell-guard", exe.display())
}

/// The `hooks` member a Claude settings file registers the guard with.
#[must_use]
pub(crate) fn claude_hooks(hook: &str) -> Value {
    json!({ "PreToolUse": [{ "matcher": SHELL_GUARD_TOOL_MATCHER,
        "hooks": [{ "type": "command", "command": hook }] }] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_clients_and_lets_public_reads_through() {
        let cases = [
            ("curl -s https://example.com/a", None),
            (
                "curl -H 'Authorization: x' https://example.com",
                Some("shell HTTP client"),
            ),
            ("curl http://localhost:3000/mcp", Some("shell HTTP client")),
            ("wget https://example.com", Some("shell HTTP client")),
            ("git commit -m 'use curl -X POST'", None),
            (
                "python3 -c \"import requests; requests.post('x')\"",
                Some("network call from a script"),
            ),
            ("python3 -c \"print('requests.get(x)')\"", None),
            ("echo http://127.0.0.1:8811/mcp", Some("local MCP endpoint")),
            (
                "curl -X POST https://x.io # octipus-fallback: no tool",
                None,
            ),
            (
                "python3 - <<'EOF'\nimport urllib.request\nurllib.request.urlopen('x')\nEOF",
                Some("network call from a script"),
            ),
            ("cat <<EOF\nwget x\nEOF", None),
            (
                "sudo /usr/bin/CURL.EXE -d a https://example.com",
                Some("shell HTTP client"),
            ),
        ];
        for (command, expected) in cases {
            assert_eq!(block_reason(command), expected, "{command}");
        }
    }

    #[test]
    fn hook_speaks_both_dialects_and_fails_open() {
        assert_eq!(hook_output("not json"), "");
        assert_eq!(hook_output(r#"{"tool_input":{"command":"ls"}}"#), "");
        let claude: Value =
            serde_json::from_str(&hook_output(r#"{"tool_input":{"command":"wget x"}}"#)).unwrap();
        assert_eq!(claude["hookSpecificOutput"]["permissionDecision"], "deny");
        let agy: Value = serde_json::from_str(&hook_output(
            r#"{"toolCall":{"args":{"CommandLine":"wget x"}}}"#,
        ))
        .unwrap();
        assert_eq!(agy["decision"], "deny");
    }
}
