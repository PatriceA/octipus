//! `/api/onboarding/import`: what an administrator can take over from Claude
//! Code, Codex and Cursor on this machine, or from a pasted configuration.
//! It only lists. The MCP servers and instructions a person then picks are
//! created through their own routes. No credential is copied: environment
//! variables and headers are listed by name, and an argument or address that
//! looks like it holds a secret is replaced by [`FILL_IN`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use octipus_models::js;
use octipus_tools::cli_agent::command::redacted_command;
use octipus_tools::mcp_client::bridge;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::super::mcp::slug;
use super::super::notes::body_object;
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

const FILL_IN: &str = "FILL_IN";
/// `~/.claude.json` also holds project history and can grow large.
const MAX_FILE: u64 = 32 * 1024 * 1024;
const MAX_PASTE: usize = 1024 * 1024;
/// The limit of `PUT /api/onboarding/standing-instructions`.
const MAX_INSTRUCTIONS: usize = 20_000;

static SECRET_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)token|secret|passw|pwd|credential|bearer|auth|cookie|api.?key|access.?key|private.?key|^-{0,2}(?:key|pat)$").ok()
});

fn secret_name(name: &str) -> bool {
    SECRET_NAME.as_ref().is_none_or(|r| r.is_match(name))
}

/// A long run of mixed letters and digits, as keys are and names are not.
pub(crate) fn looks_random(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .any(|run| {
            let digits = run.bytes().filter(u8::is_ascii_digit).count();
            let hex = run.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
            let upper = run.bytes().any(|b| b.is_ascii_uppercase());
            let lower = run.bytes().any(|b| b.is_ascii_lowercase());
            run.len() >= 20 && digits > 0 && (hex || upper && lower || digits >= 6)
        })
}

/// Whether `value` holds a secret, or a `${VAR}` that Octipus does not expand.
fn is_secret(value: &str) -> bool {
    let quoted = format!("'{}'", value.replace('\'', "'\\''"));
    value.len() > 1000
        || value.contains("${")
        || looks_random(value)
        || redacted_command(&quoted).contains("[REDACTED]")
}

/// The arguments without secrets, and the positions (from 1) left to fill in.
fn safe_args(args: &[&str]) -> (Vec<String>, Vec<usize>) {
    let (mut out, mut missing) = (Vec::new(), Vec::new());
    let mut after_flag = false;
    for (i, arg) in args.iter().enumerate() {
        let flag = arg.starts_with('-') && !arg.contains(['=', ' ']);
        let pair = arg.split_once('=').filter(|(k, _)| !k.contains([' ', '/']));
        let safe = if after_flag && !flag {
            FILL_IN.to_owned()
        } else {
            match pair {
                Some((k, v)) if secret_name(k) || is_secret(v) => format!("{k}={FILL_IN}"),
                None if is_secret(arg) => FILL_IN.to_owned(),
                _ => (*arg).to_owned(),
            }
        };
        after_flag = flag && secret_name(arg);
        if safe != *arg {
            missing.push(i + 1);
        }
        out.push(safe);
    }
    (out, missing)
}

/// The address without a user, query values or path parts that look secret.
pub(crate) fn safe_url(raw: &str) -> Option<(String, bool)> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || raw.contains("${") {
        return None;
    }
    let before = url.clone();
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_fragment(None);
    let path: Vec<&str> = url
        .path()
        .split('/')
        .map(|p| if looks_random(p) { FILL_IN } else { p })
        .collect();
    let path = path.join("/");
    url.set_path(&path);
    if url.query().is_some() {
        let names: Vec<String> = url.query_pairs().map(|(k, _)| k.into_owned()).collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(names.iter().map(|k| (k, FILL_IN)));
    }
    let changed = url != before;
    Some((url.to_string(), changed))
}

fn keys(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// One entry of `mcpServers` or `mcp_servers` as the body of
/// `POST /api/mcp/servers`, switched off, and what is left to fill in.
fn server(entry: &Map<String, Value>) -> Result<(Map<String, Value>, Vec<String>), &'static str> {
    let text = |k: &str| {
        entry
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let mut body = Map::new();
    let mut needs = Vec::new();
    body.insert("isEnabled".into(), json!(false));
    if let Some(raw) = text("url") {
        let transport = match text("type") {
            Some("sse") => "sse",
            Some("http" | "streamable-http") | None => "streamable-http",
            Some(_) => return Err("this kind of connection is not supported"),
        };
        let (url, changed) = safe_url(raw).ok_or("its address is not a plain http(s) address")?;
        body.insert("transport".into(), json!(transport));
        if transport == "sse" {
            // The base address, as the form on the MCP page derives it.
            let base = url.trim_end_matches('/').trim_end_matches("/sse");
            body.insert("postUrl".into(), json!(base));
        }
        body.insert("sseUrl".into(), json!(url));
        if changed {
            needs.push("a part of the address".into());
        }
        let mut headers = keys(entry.get("headers"));
        headers.extend(keys(entry.get("http_headers")));
        headers.extend(keys(entry.get("env_http_headers")));
        if entry.contains_key("bearer_token_env_var") {
            headers.push("Authorization".into());
        }
        needs.extend(headers.into_iter().map(|h| format!("header {h}")));
        if ["headersHelper", "http_headers_helper", "oauth", "auth"]
            .iter()
            .any(|k| entry.contains_key(*k))
        {
            needs.push("its sign-in".into());
        }
        return Ok((body, needs));
    }
    let command = text("command").ok_or("it has neither a command nor an address")?;
    if is_secret(command) {
        return Err("its command holds a variable or a secret");
    }
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (args, missing) = safe_args(&args);
    needs.extend(missing.iter().map(|i| format!("argument {i}")));
    body.insert("transport".into(), json!("stdio"));
    body.insert("command".into(), json!(command));
    body.insert("args".into(), json!(args));
    if let Some(cwd) = text("cwd") {
        body.insert("cwd".into(), json!(cwd));
    }
    let mut env = keys(entry.get("env"));
    for v in entry
        .get("env_vars")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        env.extend(v.as_str().or_else(|| v["name"].as_str()).map(str::to_owned));
    }
    if !env.is_empty() {
        let empty: Map<String, Value> = env.iter().map(|k| (k.clone(), json!(""))).collect();
        body.insert("env".into(), Value::Object(empty));
        needs.extend(env.into_iter().map(|k| format!("variable {k}")));
    }
    Ok((body, needs))
}

/// What was found so far, and the server ids already taken.
#[derive(Default)]
struct Found {
    read: Vec<String>,
    servers: Vec<Value>,
    instructions: Vec<Value>,
    problems: Vec<String>,
    taken: HashSet<String>,
    seen: Vec<Value>,
}

impl Found {
    fn add_servers(&mut self, source: &str, servers: Option<&Value>) {
        for (name, entry) in servers.and_then(Value::as_object).into_iter().flatten() {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            // The same server in two places is offered once.
            let same = json!([name, entry]);
            if self.seen.contains(&same) {
                continue;
            }
            self.seen.push(same);
            match server(entry) {
                Ok((mut body, needs)) => {
                    body.insert("name".into(), json!(name));
                    let exists = !self.taken.insert(slug(name));
                    self.servers.push(json!({
                        "name": name, "source": source, "exists": exists,
                        "needs": needs, "server": body,
                    }));
                }
                Err(why) => self
                    .problems
                    .push(format!("{name} ({source}) is left out: {why}.")),
            }
        }
    }

    /// A Claude Code or Cursor JSON file, or a Codex TOML file.
    fn add_config(&mut self, source: &str, text: &str) -> bool {
        let config = match serde_json::from_str::<Value>(text) {
            Ok(v) => v,
            Err(_) => match toml::from_str::<Value>(text) {
                Ok(v) => v,
                Err(_) => return false,
            },
        };
        self.add_servers(source, config.get("mcpServers"));
        self.add_servers(source, config.get("mcp_servers"));
        for (path, project) in config
            .get("projects")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            self.add_servers(&format!("{source}, {path}"), project.get("mcpServers"));
        }
        true
    }

    fn json(self) -> Value {
        json!({
            "read": self.read, "servers": self.servers,
            "instructions": self.instructions, "problems": self.problems,
        })
    }
}

fn read(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Where the programs keep their files, with their own override variables.
struct Places {
    claude_json: PathBuf,
    claude_dir: PathBuf,
    codex_dir: PathBuf,
    cursor_json: PathBuf,
}

impl Places {
    fn new(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let var = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("HOME")?;
        let claude = var("CLAUDE_CONFIG_DIR");
        Some(Self {
            claude_json: claude.as_ref().unwrap_or(&home).join(".claude.json"),
            claude_dir: claude.unwrap_or_else(|| home.join(".claude")),
            codex_dir: var("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            cursor_json: home.join(".cursor").join("mcp.json"),
        })
    }

    fn find(&self, found: &mut Found) {
        for (source, path) in [
            ("Claude Code", self.claude_json.clone()),
            ("Codex", self.codex_dir.join("config.toml")),
            ("Cursor", self.cursor_json.clone()),
        ] {
            if let Some(text) = read(&path) {
                found.read.push(path.display().to_string());
                if !found.add_config(source, &text) {
                    found
                        .problems
                        .push(format!("{} could not be read.", path.display()));
                }
            }
        }
        for (source, path) in [
            ("Claude Code", self.claude_dir.join("CLAUDE.md")),
            ("Codex", self.codex_dir.join("AGENTS.md")),
        ] {
            let Some(text) = read(&path) else { continue };
            let text = js::trim(&text);
            if text.is_empty() {
                continue;
            }
            found.read.push(path.display().to_string());
            if js::utf16_len(text) > MAX_INSTRUCTIONS {
                found.problems.push(format!(
                    "{} is longer than {MAX_INSTRUCTIONS} characters. Copy the parts you want by hand.",
                    path.display()
                ));
            } else {
                found
                    .instructions
                    .push(json!({ "source": source, "text": text }));
            }
        }
    }
}

fn configured() -> Found {
    Found {
        taken: bridge()
            .server_configs()
            .iter()
            .filter_map(|s| s["id"].as_str().map(str::to_owned))
            .collect(),
        ..Found::default()
    }
}

/// `GET /api/onboarding/import`: the files of the account Octipus runs as.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let places = state
        .native
        .as_ref()
        .and_then(|n| Places::new(|k| n.settings().env().get(k).cloned()));
    let mut found = configured();
    let found = tokio::task::spawn_blocking(move || {
        if let Some(places) = places {
            places.find(&mut found);
        }
        found
    })
    .await
    .map_err(|e| Failure::Internal(e.to_string()))?;
    Ok(Reply::ok(found.json()))
}

/// `POST /api/onboarding/import`: a pasted configuration file.
pub(crate) async fn pasted(
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .filter(|t| t.len() <= MAX_PASTE)
        .ok_or_else(super::invalid)?;
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let mut found = configured();
    if !found.add_config("Pasted", text) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "This is neither JSON nor TOML. Paste the whole file." }),
        ));
    }
    Ok(Reply::ok(found.json()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "Zx81Qw7RtY55uIoPLkJh93";

    fn one(entry: &Value) -> (Map<String, Value>, Vec<String>) {
        server(entry.as_object().unwrap()).unwrap()
    }

    #[test]
    fn no_secret_of_a_command_is_copied() {
        for args in [
            json!(["--api-key", "hunter2"]),
            json!(["--api-key=hunter2"]),
            json!(["-e", "GITHUB_TOKEN=hunter2"]),
            json!(["--header", "Authorization: Bearer hunter2"]),
            json!(["postgres://me:hunter2@db/app"]),
            json!([format!("hunter2-{KEY}")]),
            json!(["https://mcp.example.com/mcp?apiKey=hunter2"]),
        ] {
            let (body, needs) = one(&json!({"command": "npx", "args": args}));
            let text = json!(body).to_string();
            assert!(!text.contains("hunter2"), "{text}");
            assert!(needs.iter().any(|n| n.starts_with("argument")), "{args}");
        }
        let plain = json!([
            "-y",
            "@modelcontextprotocol/server-filesystem@2025.8.21",
            "/home/me/My files",
            "--port=8080",
            "--allow-write"
        ]);
        let (body, needs) = one(&json!({"command": "npx", "args": plain}));
        assert_eq!((&body["args"], needs.len()), (&plain, 0));
    }

    #[test]
    fn variables_and_headers_are_listed_by_name() {
        let (body, needs) = one(&json!({"command": "srv", "env": {"MY_ID": "hunter2"},
            "env_vars": ["A", {"name": "B"}]}));
        assert_eq!(body["env"], json!({"MY_ID": "", "A": "", "B": ""}));
        assert_eq!(needs, ["variable MY_ID", "variable A", "variable B"]);
        assert_eq!(body["isEnabled"], false);

        let url = format!("https://u:hunter2@mcp.example.com/s/{KEY}/mcp?k=hunter2");
        let (body, needs) = one(&json!({"type": "http", "url": url,
            "headers": {"X-Team": "hunter2"}, "bearer_token_env_var": "T"}));
        assert_eq!(
            body["sseUrl"],
            "https://mcp.example.com/s/FILL_IN/mcp?k=FILL_IN"
        );
        assert_eq!(
            needs,
            [
                "a part of the address",
                "header X-Team",
                "header Authorization"
            ]
        );
        let (body, _) = one(&json!({"type": "sse", "url": "https://h.example/sse"}));
        assert_eq!(body["postUrl"], "https://h.example");
        for bad in [json!({"type": "ws", "url": "wss://h"}), json!({})] {
            assert!(server(bad.as_object().unwrap()).is_err());
        }
    }

    #[test]
    fn the_files_of_all_three_programs_are_found() {
        let home = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            ".claude.json",
            r#"{"mcpServers":{"Git Hub":{"command":"gh-mcp"}},
                "projects":{"/work":{"mcpServers":{"Git Hub":{"command":"gh-mcp"},"db":{"command":"db-mcp"}}}}}"#,
        );
        write(".claude/CLAUDE.md", "Answer briefly.\n");
        write(
            ".codex/config.toml",
            "model = \"x\"\n[mcp_servers.db]\ncommand = \"other-db\"\n[mcp_servers.docs]\nurl = \"https://d.example/mcp\"\n",
        );
        write(".codex/AGENTS.md", &"x".repeat(20_001));
        write(".cursor/mcp.json", "{broken");
        let home_dir = home.path().display().to_string();
        let places = Places::new(|k| (k == "HOME").then(|| home_dir.clone())).unwrap();
        let mut found = Found::default();
        found.taken.insert("git-hub".into());
        places.find(&mut found);
        let v = found.json();
        let rows: Vec<String> = v["servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| format!("{}|{}|{}", s["name"], s["source"], s["exists"]).replace('"', ""))
            .collect();
        assert_eq!(
            rows,
            [
                "Git Hub|Claude Code|true",
                "db|Claude Code, /work|false",
                "db|Codex|true",
                "docs|Codex|false",
            ]
        );
        assert_eq!(
            v["instructions"],
            json!([{"source": "Claude Code", "text": "Answer briefly."}])
        );
        assert_eq!(v["problems"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(v["read"].as_array().unwrap().len(), 5);
    }
}
