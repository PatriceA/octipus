//! `/api/onboarding/import`: what an administrator can take over from Claude
//! Code, Codex, Cursor and `OpenClaw` on this machine, or from a pasted
//! configuration.
//! It only lists. The MCP servers and instructions a person then picks are
//! created through their own routes. No credential is copied: environment
//! variables and headers are listed by name, and an argument or address that
//! looks like it holds a secret is replaced by [`FILL_IN`].

use std::collections::HashSet;
use std::io::Read as _;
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
/// How many of `OpenClaw`'s agents are looked at.
const MAX_AGENTS: usize = 32;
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

/// An argument or a value that is an address is cleaned as a server's is.
fn safe_value(value: &str) -> String {
    let address = value.starts_with("http://") || value.starts_with("https://");
    match address.then(|| safe_url(value)) {
        Some(Some((url, true))) => url,
        Some(None) => FILL_IN.to_owned(),
        _ if is_secret(value) => FILL_IN.to_owned(),
        _ => value.to_owned(),
    }
}

/// Lines of prose that hold what a password or key looks like.
static SECRET_LINE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(passwo?r?d|passwd|pwd|passphrase|secret|token|api[_ -]?key|access[_ -]?key|private[_ -]?key|credential)["'`*_]*\s*([:=]|\bis\b)[\s*"'`]*\S{4,}"#,
        r"|\b(gh[pousr]_|github_pat_|sk-|xox[abposr]-|AKIA|AIza)[A-Za-z0-9_-]{12,}",
        r"|\bbearer\s+[A-Za-z0-9._~+/-]{16,}",
        r"|://[^/\s:@]+:[^/\s@]+@",
    ))
    .ok()
});

const LEFT_OUT: &str = "(a line that looked like it held a password or key was left out)";

/// `text` without the lines that look like they hold a secret, and how many
/// there were. A guess, as for the arguments.
fn without_secrets(text: &str) -> (String, usize) {
    let mut left_out = 0;
    let mut in_key = false;
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            let starts = line.contains("-----BEGIN") && line.contains("PRIVATE KEY");
            let secret = in_key
                || starts
                || looks_random(line)
                || SECRET_LINE.as_ref().is_none_or(|r| r.is_match(line));
            in_key = (in_key || starts) && !line.contains("-----END");
            left_out += usize::from(secret);
            if secret { LEFT_OUT } else { line }
        })
        .collect();
    (lines.join("\n"), left_out)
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
                Some((k, _)) if secret_name(k) => format!("{k}={FILL_IN}"),
                Some((k, v)) => format!("{k}={}", safe_value(v)),
                None => safe_value(arg),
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

/// An `OpenClaw` server entry in the shape [`server`] reads.
fn openclaw_entry(entry: &Value) -> Value {
    let Some(mut e) = entry.as_object().cloned() else {
        return entry.clone();
    };
    // With both, `OpenClaw` starts the command.
    if e.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| !c.is_empty())
    {
        e.remove("url");
    }
    if e.contains_key("url") {
        // OpenClaw's kind of connection for an address is SSE unless named.
        let kind = e.get("transport").or_else(|| e.get("type")).cloned();
        e.insert("type".into(), kind.unwrap_or_else(|| json!("sse")));
    }
    if !e.contains_key("cwd")
        && let Some(dir) = e.get("workingDirectory").cloned()
    {
        e.insert("cwd".into(), dir);
    }
    Value::Object(e)
}

/// How deep arrays and objects may nest. The JSON5 parser recurses without a
/// limit, and a stack overflow ends the whole server.
const MAX_NESTING: usize = 64;

fn too_deep(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    let mut depth = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            '"' | '\'' => {
                while let Some(s) = chars.next() {
                    if s == '\\' {
                        chars.next();
                    } else if s == c {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                // Every line end of JSON5.
                for s in chars.by_ref() {
                    if matches!(s, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut star = false;
                for s in chars.by_ref() {
                    if star && s == '/' {
                        break;
                    }
                    star = s == '*';
                }
            }
            _ => {}
        }
        if depth > MAX_NESTING {
            return true;
        }
    }
    false
}

/// A JSON5 text that is safe to parse.
fn parse5(text: &str) -> Option<Value> {
    (!too_deep(text))
        .then(|| json5::from_str(text).ok())
        .flatten()
}

/// What one configuration may still include.
struct Budget {
    files: u8,
    bytes: usize,
}

impl Budget {
    fn new() -> Self {
        Self {
            files: 64,
            bytes: 8 * 1024 * 1024,
        }
    }
}

/// `OpenClaw`'s own limits for one included file and for includes in includes.
const MAX_INCLUDE: usize = 2 * 1024 * 1024;
const MAX_INCLUDE_DEPTH: u8 = 10;

fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(into), Value::Object(from)) => {
            for (k, v) in from {
                merge(into.entry(k).or_insert(Value::Null), v);
            }
        }
        (Value::Array(into), Value::Array(from)) => into.extend(from),
        (into, from) => *into = from,
    }
}

/// `value` with its `$include`s read, as `OpenClaw` reads them: from the folder
/// of the including file, never outside `root`, later files and then the
/// keys beside `$include` winning. `None` when one cannot be read.
fn included(
    value: Value,
    dir: &Path,
    root: &Path,
    depth: u8,
    budget: &mut Budget,
) -> Option<Value> {
    Some(match value {
        Value::Object(map) => {
            let mut own = Map::new();
            let mut include = None;
            for (k, v) in map {
                if k == "$include" {
                    include = Some(v);
                } else {
                    own.insert(k, included(v, dir, root, depth, budget)?);
                }
            }
            let files = match include {
                None => return Some(Value::Object(own)),
                Some(Value::Array(files)) => files,
                Some(file) => vec![file],
            };
            if depth >= MAX_INCLUDE_DEPTH {
                return None;
            }
            let mut all = Value::Null;
            for file in files {
                let path = std::fs::canonicalize(dir.join(file.as_str()?)).ok()?;
                if !path.starts_with(root) {
                    return None;
                }
                let text = read(&path).filter(|t| t.len() <= MAX_INCLUDE)?;
                budget.files = budget.files.checked_sub(1)?;
                budget.bytes = budget.bytes.checked_sub(text.len())?;
                let part = included(parse5(&text)?, path.parent()?, root, depth + 1, budget)?;
                merge(&mut all, part);
            }
            if !own.is_empty() {
                merge(&mut all, Value::Object(own));
            }
            all
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| included(v, dir, root, depth, budget))
                .collect::<Option<_>>()?,
        ),
        other => other,
    })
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

    fn add_openclaw_servers(&mut self, source: &str, config: &Value) {
        let servers = config["mcp"]["servers"].as_object().map(|servers| {
            servers
                .iter()
                .map(|(name, e)| (name.clone(), openclaw_entry(e)))
                .collect()
        });
        self.add_servers(source, servers.map(Value::Object).as_ref());
    }

    /// The file at `path` as instructions, when there is one with text. With
    /// `within`, a link must not lead out of that folder.
    fn add_instructions(&mut self, source: &str, path: &Path, within: Option<&Path>) {
        // A link may point elsewhere, to a `.env` or `/proc`; only one that
        // ends at another Markdown file is followed.
        let Ok(target) = std::fs::canonicalize(path) else {
            return;
        };
        let markdown = target
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("md"));
        let inside = within
            .is_none_or(|dir| std::fs::canonicalize(dir).is_ok_and(|dir| target.starts_with(dir)));
        if !markdown || !inside {
            self.problems.push(format!(
                "{} is a link to another place and is left out.",
                path.display()
            ));
            return;
        }
        let Some(text) = read(&target) else { return };
        let text = js::trim(&text);
        if text.is_empty() {
            return;
        }
        self.read.push(path.display().to_string());
        if js::utf16_len(text) > MAX_INSTRUCTIONS {
            self.problems.push(format!(
                "{} is longer than {MAX_INSTRUCTIONS} characters. Copy the parts you want by hand.",
                path.display()
            ));
        } else {
            let (text, left_out) = without_secrets(text);
            if left_out > 0 {
                self.problems.push(format!(
                    "Lines of {} that looked like they held a password or key are left out ({left_out}).",
                    path.display()
                ));
            }
            self.instructions
                .push(json!({ "source": source, "text": text }));
        }
    }

    /// A Claude Code or Cursor JSON file, a Codex TOML file, or an `OpenClaw`
    /// JSON5 file.
    fn add_config(&mut self, source: &str, text: &str) -> bool {
        let config = match serde_json::from_str::<Value>(text) {
            Ok(v) => v,
            Err(_) => match toml::from_str::<Value>(text).ok().or_else(|| parse5(text)) {
                Some(v) if v.is_object() => v,
                _ => return false,
            },
        };
        self.add_servers(source, config.get("mcpServers"));
        self.add_servers(source, config.get("mcp_servers"));
        self.add_openclaw_servers(source, &config);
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
    // Read to the limit: a size can be reported as 0 and not be.
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_FILE).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// Where the programs keep their files, with their own override variables.
struct Places {
    claude_json: PathBuf,
    claude_dir: PathBuf,
    codex_dir: PathBuf,
    cursor_json: PathBuf,
    home: PathBuf,
    /// The home `~` stands for in `OpenClaw`'s paths.
    openclaw_home: PathBuf,
    openclaw_dir: PathBuf,
    openclaw_json: PathBuf,
    /// `OPENCLAW_WORKSPACE_DIR`.
    openclaw_workspace: Option<PathBuf>,
}

/// `~` and `~/…` under `home`.
fn expand(path: PathBuf, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_path_buf(),
        Ok(rest) => home.join(rest),
        Err(_) => path,
    }
}

impl Places {
    fn new(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let text = |k: &str| var(k).filter(|v| !v.is_empty());
        let var = |k: &str| text(k).map(PathBuf::from);
        let home = var("HOME")?;
        let claude = var("CLAUDE_CONFIG_DIR");
        let openclaw_home = var("OPENCLAW_HOME").map_or_else(|| home.clone(), |p| expand(p, &home));
        let openclaw_var = |k: &str| var(k).map(|p| expand(p, &openclaw_home));
        let openclaw_dir = openclaw_var("OPENCLAW_STATE_DIR").unwrap_or_else(|| {
            if let Some(profile) = text("OPENCLAW_PROFILE").filter(|p| p != "default") {
                return openclaw_home.join(format!(".openclaw-{profile}"));
            }
            // Its earlier name, used while there is no `.openclaw`.
            let dir = openclaw_home.join(".openclaw");
            let old = openclaw_home.join(".clawdbot");
            if !dir.exists() && old.is_dir() {
                old
            } else {
                dir
            }
        });
        Some(Self {
            claude_json: claude.as_ref().unwrap_or(&home).join(".claude.json"),
            claude_dir: claude.unwrap_or_else(|| home.join(".claude")),
            codex_dir: var("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            cursor_json: home.join(".cursor").join("mcp.json"),
            openclaw_json: openclaw_var("OPENCLAW_CONFIG_PATH").unwrap_or_else(|| {
                let file = openclaw_dir.join("openclaw.json");
                let old = openclaw_dir.join("clawdbot.json");
                if !file.exists() && old.is_file() {
                    old
                } else {
                    file
                }
            }),
            openclaw_workspace: openclaw_var("OPENCLAW_WORKSPACE_DIR"),
            openclaw_home,
            openclaw_dir,
            home,
        })
    }

    /// The workspaces of `OpenClaw`'s agents, each with a label.
    fn openclaw_workspaces(&self, config: &Value) -> Vec<(String, PathBuf)> {
        let path = |v: &Value| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(|s| expand(PathBuf::from(s), &self.openclaw_home))
                .map(|p| self.openclaw_dir.join(p))
        };
        let agents = &config["agents"];
        let shared = path(&agents["defaults"]["workspace"]);
        // The default agent's folder, unless it names its own.
        let main = shared
            .clone()
            .or_else(|| self.openclaw_workspace.clone())
            .unwrap_or_else(|| self.openclaw_dir.join("workspace"));
        // `agents.entries` by id, and the older `agents.list`.
        let entries = agents["entries"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, a)| (id.as_str(), a));
        let list = agents["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| Some((a["id"].as_str()?, a)));
        // An id is a folder name in the two paths derived from it.
        let all: Vec<(&str, &Value)> = entries
            .chain(list)
            .filter(|(id, _)| !id.contains(['/', '\\']) && !id.starts_with('.'))
            .take(MAX_AGENTS)
            .collect();
        let default = all
            .iter()
            .find(|(_, a)| a["default"] == true)
            .or_else(|| all.first())
            .map(|(id, _)| *id);
        if default.is_none() {
            return vec![("OpenClaw".to_owned(), main)];
        }
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for (id, agent) in all {
            let is_default = Some(id) == default;
            let dir = path(&agent["workspace"]).unwrap_or_else(|| {
                if is_default {
                    main.clone()
                } else {
                    shared.as_ref().map_or_else(
                        || self.openclaw_dir.join(format!("workspace-{id}")),
                        |s| s.join(id),
                    )
                }
            });
            // One folder spelled two ways is one folder.
            let real = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if seen.insert(real) {
                let label = if is_default {
                    "OpenClaw".to_owned()
                } else {
                    format!("OpenClaw agent {id}")
                };
                found.push((label, dir));
            }
        }
        found
    }

    fn find_openclaw(&self, found: &mut Found) {
        let mut config = Value::Null;
        if let Some(text) = read(&self.openclaw_json) {
            let file = self.openclaw_json.display().to_string();
            found.read.push(file.clone());
            let root = self
                .openclaw_json
                .parent()
                .and_then(|d| std::fs::canonicalize(d).ok());
            match parse5(&text)
                .zip(root)
                .and_then(|(v, root)| included(v, &root, &root, 0, &mut Budget::new()))
            {
                Some(v) => config = v,
                None => found
                    .problems
                    .push(format!("{file} or a file it includes could not be read.")),
            }
        }
        found.add_openclaw_servers("OpenClaw", &config);
        // The Skills page reads these two by itself.
        let mounted = [".openclaw/skills", ".openclaw/workspace/skills"].map(|p| self.home.join(p));
        let mut skills = vec![self.openclaw_dir.join("skills")];
        for (label, dir) in self.openclaw_workspaces(&config) {
            for file in [
                "AGENTS.md",
                "SOUL.md",
                "IDENTITY.md",
                "USER.md",
                "TOOLS.md",
                "MEMORY.md",
            ] {
                found.add_instructions(&format!("{label} {file}"), &dir.join(file), Some(&dir));
            }
            let daily = std::fs::read_dir(dir.join("memory"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
                .count();
            if daily > 0 {
                found.problems.push(format!(
                    "The {daily} memory notes in {} are not imported.",
                    dir.join("memory").display()
                ));
            }
            skills.push(dir.join("skills"));
        }
        let extra = config["skills"]["load"]["extraDirs"].as_array();
        skills.extend(
            extra
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|s| expand(PathBuf::from(s), &self.openclaw_home)),
        );
        for dir in skills {
            if !mounted.contains(&dir) && dir.is_dir() {
                found.problems.push(format!(
                    "The skills in {} are not on the Skills page: add the folder to the setting skills.externalDirectories to use them.",
                    dir.display()
                ));
            }
        }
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
        found.add_instructions("Claude Code", &self.claude_dir.join("CLAUDE.md"), None);
        found.add_instructions("Codex", &self.codex_dir.join("AGENTS.md"), None);
        self.find_openclaw(found);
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
    let pasted = text.to_owned();
    let (read, mut found) = tokio::task::spawn_blocking(move || {
        let read = found.add_config("Pasted", &pasted);
        (read, found)
    })
    .await
    .map_err(|e| Failure::Internal(e.to_string()))?;
    if !read {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "This is neither JSON nor TOML. Paste the whole file." }),
        ));
    }
    if text.contains("$include") {
        found
            .problems
            .push("The files this one includes ($include) are not part of the text.".into());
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

    /// What `OpenClaw` 2026.12 writes: JSON5 with `$include`, `mcp.servers`,
    /// per-agent workspaces and their files.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn an_openclaw_setup_is_found() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            ".openclaw/openclaw.json",
            r#"{
              // comments and trailing commas are allowed
              mcp: { $include: "./mcp.json5" },
              agents: {
                entries: { main: {}, work: { workspace: "~/work-ws" }, "../up": {} },
              },
              skills: { load: { extraDirs: ["~/more-skills"] } },
            }"#,
        );
        write(
            ".openclaw/mcp.json5",
            &format!(
                "{{ servers: {{ docs: {{ url: 'https://d.example/mcp', headers: {{ Authorization: 'Bearer {KEY}' }} }},
                   git: {{ command: 'gh-mcp', args: ['--token', '{KEY}'], env: {{ GITHUB_TOKEN: {{ source: 'env', id: 'T' }} }},
                          workingDirectory: '/srv' }} }} }}"
            ),
        );
        write(".openclaw/workspace/AGENTS.md", "Be brief.");
        write(".openclaw/workspace/SOUL.md", "Kind.");
        write(".openclaw/workspace/MEMORY.md", "");
        write(".openclaw/workspace/memory/2026-01-01.md", "x");
        write(".openclaw/workspace/skills/a/SKILL.md", "x");
        write("work-ws/USER.md", "Sam.");
        write("work-ws/skills/b/SKILL.md", "x");
        write("more-skills/c/SKILL.md", "x");
        let home_dir = home.path().display().to_string();
        let places = |extra: &'static str, value: String| {
            let home_dir = home_dir.clone();
            Places::new(move |k| match k {
                "HOME" => Some(home_dir.clone()),
                k if k == extra => Some(value.clone()),
                _ => None,
            })
            .unwrap()
        };
        let mut found = Found::default();
        places("", String::new()).find(&mut found);
        let v = found.json();
        assert_eq!(
            v["servers"],
            json!([
                {"name": "docs", "source": "OpenClaw", "exists": false,
                 "needs": ["header Authorization"],
                 "server": {"name": "docs", "isEnabled": false, "transport": "sse",
                            "sseUrl": "https://d.example/mcp", "postUrl": "https://d.example/mcp"}},
                {"name": "git", "source": "OpenClaw", "exists": false,
                 "needs": ["argument 2", "variable GITHUB_TOKEN"],
                 "server": {"name": "git", "isEnabled": false, "transport": "stdio",
                            "command": "gh-mcp", "args": ["--token", FILL_IN], "cwd": "/srv",
                            "env": {"GITHUB_TOKEN": ""}}},
            ])
        );
        assert!(!v.to_string().contains(KEY), "{v}");
        assert_eq!(
            v["instructions"],
            json!([
                {"source": "OpenClaw AGENTS.md", "text": "Be brief."},
                {"source": "OpenClaw SOUL.md", "text": "Kind."},
                {"source": "OpenClaw agent work USER.md", "text": "Sam."},
            ])
        );
        let problems = v["problems"].to_string();
        assert!(problems.contains("The 1 memory notes"), "{problems}");
        assert!(problems.contains("work-ws/skills"), "{problems}");
        assert!(problems.contains("more-skills"), "{problems}");
        // The Skills page reads the main workspace's skills by itself.
        assert_eq!(v["problems"].as_array().unwrap().len(), 3, "{problems}");

        // An include outside the config's folder is not read.
        let stray = outside.path().join("stray.json5");
        std::fs::write(&stray, "{ servers: { x: { command: 'x' } } }").unwrap();
        let config = outside.path().join("sub/openclaw.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "{ mcp: { $include: '../stray.json5' } }").unwrap();
        let mut found = Found::default();
        places("OPENCLAW_CONFIG_PATH", config.display().to_string()).find(&mut found);
        assert!(found.servers.is_empty());
        assert!(
            found
                .problems
                .iter()
                .any(|p| p.contains("could not be read")),
            "{:?}",
            found.problems
        );

        // The earlier name, and a named profile.
        write(".clawdbot/clawdbot.json", "{}");
        assert!(
            places("", String::new())
                .openclaw_json
                .ends_with(".openclaw/openclaw.json")
        );
        std::fs::remove_dir_all(home.path().join(".openclaw")).unwrap();
        assert!(
            places("", String::new())
                .openclaw_json
                .ends_with(".clawdbot/clawdbot.json")
        );
        assert!(
            places("OPENCLAW_PROFILE", "lab".into())
                .openclaw_json
                .ends_with(".openclaw-lab/openclaw.json")
        );
    }

    #[test]
    fn a_pasted_openclaw_file_is_read() {
        let mut found = Found::default();
        assert!(found.add_config(
            "Pasted",
            "{ mcp: { servers: { web: { url: 'https://w.example/mcp', transport: 'streamable-http', }, }, }, }"
        ));
        assert_eq!(found.servers[0]["server"]["transport"], "streamable-http");
        assert!(!Found::default().add_config("Pasted", "just words"));
    }

    #[test]
    fn an_address_as_an_argument_keeps_no_secret() {
        let (args, missing) = safe_args(&[
            "mcp-remote",
            "https://x.example/mcp?key=abc123secret",
            "--url=https://u:hunter22@x.example/mcp",
            "https://x.example/mcp",
        ]);
        assert_eq!(
            args,
            [
                "mcp-remote",
                "https://x.example/mcp?key=FILL_IN",
                "--url=https://x.example/mcp",
                "https://x.example/mcp",
            ]
        );
        assert_eq!(missing, [2, 3]);
    }

    #[test]
    fn instruction_files_are_read_without_secrets() {
        let (text, left_out) = without_secrets(&format!(
            "Be brief.\n**Password**: hunter22\nthe token is abcd1234\nuse {KEY}\n\
             -----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n\
             Token budget: keep it small. Secrets stay in the vault."
        ));
        assert_eq!(left_out, 6, "{text}");
        for gone in ["hunter22", "abcd1234", KEY, "AAAA"] {
            assert!(!text.contains(gone), "{gone}: {text}");
        }
        assert!(text.starts_with("Be brief.\n"));
        assert!(text.ends_with("Token budget: keep it small. Secrets stay in the vault."));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_something_else_is_not_an_instruction_file() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        std::fs::write(dir.join(".env"), "A=1").unwrap();
        std::fs::write(dir.join("dotfiles.md"), "Be brief.").unwrap();
        std::os::unix::fs::symlink(dir.join(".env"), dir.join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink(dir.join("dotfiles.md"), dir.join("AGENTS.md")).unwrap();
        let mut found = Found::default();
        for name in ["CLAUDE.md", "AGENTS.md"] {
            found.add_instructions(name, &dir.join(name), None);
        }
        assert_eq!(
            found.instructions,
            [json!({"source": "AGENTS.md", "text": "Be brief."})]
        );
        assert_eq!(found.problems.len(), 1, "{:?}", found.problems);
    }

    #[test]
    fn a_deeply_nested_file_is_refused_not_parsed() {
        for text in [
            "[".repeat(200_000),
            format!("// a\u{2028}{}", "{a:".repeat(200_000)),
            format!("/* [ */ 'a\\'[' {}", "[".repeat(65)),
        ] {
            assert!(too_deep(&text));
            assert!(!Found::default().add_config("Pasted", &text));
        }
        assert!(!too_deep(&format!(
            "{{a: '{}', // {0}\n}}",
            "[".repeat(100)
        )));
    }

    #[test]
    fn openclaw_files_are_read_as_openclaw_reads_them() {
        let home = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // Arrays of two includes join; a command wins over an address.
        write(
            ".openclaw/openclaw.json",
            "{ agents: { $include: ['a.json5', 'b.json5'] },
               mcp: { servers: { both: { command: 'x', url: 'https://x.example' } } } }",
        );
        write(
            ".openclaw/a.json5",
            "{ list: [{ id: 'one', workspace: '~/one' }] }",
        );
        write(".openclaw/b.json5", "{ list: [{ id: 'two' }] }");
        write("one/SOUL.md", "One.");
        write(
            ".openclaw/workspace/SOUL.md",
            "Unused: the default agent has its own.",
        );
        write(".openclaw/workspace-two/SOUL.md", "Two.");
        write("elsewhere/notes.md", "Out.");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            home.path().join("elsewhere/notes.md"),
            home.path().join("one/USER.md"),
        )
        .unwrap();
        let home_dir = home.path().display().to_string();
        let places = Places::new(|k| (k == "HOME").then(|| home_dir.clone())).unwrap();
        let mut found = Found::default();
        places.find(&mut found);
        assert_eq!(found.servers[0]["server"]["transport"], "stdio");
        assert_eq!(
            json!(found.instructions),
            json!([
                {"source": "OpenClaw SOUL.md", "text": "One."},
                {"source": "OpenClaw agent two SOUL.md", "text": "Two."},
            ])
        );
        #[cfg(unix)]
        assert!(
            found.problems.iter().any(|p| p.contains("another place")),
            "{:?}",
            found.problems
        );

        // Includes in includes stop at ten.
        write(
            ".openclaw/openclaw.json",
            "{ a: { $include: 'loop.json5' } }",
        );
        write(".openclaw/loop.json5", "{ b: { $include: 'loop.json5' } }");
        let mut found = Found::default();
        places.find(&mut found);
        assert!(
            found
                .problems
                .iter()
                .any(|p| p.contains("could not be read")),
            "{:?}",
            found.problems
        );
    }
}
