//! Pipeline run-profile and approved-call checks (baab996b (a)): the pure
//! parts of `src/security/pipeline-permissions.ts`,
//! `src/security/verification-command.ts` and `src/security/approved-calls.ts`.
//!
//! Every check here only decides whether a call that would otherwise ASK
//! may run under an approval a person already gave. A DENY never reaches
//! it, and any doubt answers "not covered" (ask), never "run".
//!
//! The database reads (`runPermissionProfile`, `isApprovedCall`) and the
//! shell-cwd resolution (`effectiveProfileCall`) belong to the caller: it
//! loads the pipeline row, checks ownership and status, and passes the
//! parsed profile, the stored grants and the effective arguments here.

use std::sync::LazyLock;

use octipus_models::js::stringify;
use regress::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::paths::{is_inside, resolve};
use crate::shell::policy::{match_destructive_command, tokenize_safe};

/// `executionScope` of a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionScope {
    /// Legacy exact-command / command-family approval.
    #[default]
    Commands,
    /// Shell work across the approved repositories.
    Run,
}

/// `pipelinePermissionProfileSchema` (strict; defaults as zod's).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // the stored schema's own flags
pub struct PermissionProfile {
    #[serde(default)]
    pub execution_scope: ExecutionScope,
    pub repo_path: String,
    #[serde(default)]
    pub repo_paths: Vec<String>,
    #[serde(default)]
    pub allow_timed_out_commands: bool,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub public_hosts: Vec<String>,
    #[serde(default)]
    pub package_managers: Vec<String>,
    #[serde(default)]
    pub docker_projects: Vec<String>,
    #[serde(default)]
    pub host_services: bool,
    #[serde(default = "yes")]
    pub remember_decisions: bool,
    #[serde(default)]
    pub overnight: bool,
    #[serde(default = "yes")]
    pub auto_approve_gates: bool,
    #[serde(default)]
    pub allow_checkpoint_replay: bool,
}

const fn yes() -> bool {
    true
}

static HOST: LazyLock<Regex> = LazyLock::new(|| re_flags(r"^[a-z0-9.-]+$", "i"));
static DOCKER_PROJECT: LazyLock<Regex> = LazyLock::new(|| re_flags(r"^[a-z0-9_-]+$", "i"));

impl PermissionProfile {
    /// `pipelinePermissionProfileSchema.safeParse(value)`; `None` on any failure.
    #[must_use]
    pub fn parse(value: &Value) -> Option<Self> {
        let p: Self = serde_json::from_value(value.clone()).ok()?;
        let nonempty = |v: &[String]| v.iter().all(|s| !s.is_empty());
        (!p.repo_path.is_empty()
            && p.repo_paths.len() <= 30
            && nonempty(&p.repo_paths)
            && p.commands.len() <= 100
            && nonempty(&p.commands)
            && p.public_hosts.len() <= 30
            && p.public_hosts.iter().all(|h| is(&HOST, h))
            && p.package_managers
                .iter()
                .all(|m| ["npm", "pnpm", "yarn", "go"].contains(&m.as_str()))
            && p.docker_projects.iter().all(|d| is(&DOCKER_PROJECT, d)))
        .then_some(p)
    }

    /// The overnight denial's `profileRevision`: the first 12 hex digits of
    /// sha256 over `JSON.stringify` of the parsed profile (schema key order,
    /// defaults filled, as zod's output).
    #[must_use]
    pub fn revision(&self) -> String {
        let body = serde_json::to_value(self).map_or_else(|_| String::new(), |v| stringify(&v));
        let mut hex = crate::cli_agent::args::hex(&Sha256::digest(body.as_bytes()));
        hex.truncate(12);
        hex
    }

    fn repositories(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.repo_path.as_str()).chain(self.repo_paths.iter().map(String::as_str))
    }

    pub(crate) const fn run(&self) -> bool {
        matches!(self.execution_scope, ExecutionScope::Run)
    }

    fn allowed_keys(&self) -> &'static [&'static str] {
        if self.run() {
            &[
                "command",
                "cwd",
                "timeout",
                "description",
                "network",
                "useShell",
                "env",
            ]
        } else {
            &[
                "command",
                "cwd",
                "timeout",
                "description",
                "network",
                "useShell",
            ]
        }
    }

    fn extra_keys(&self, args: &Map<String, Value>) -> bool {
        args.keys()
            .any(|k| !self.allowed_keys().contains(&k.as_str()))
    }
}

/// A tool call as the approval checks see it (`SpaceToolCall`).
#[derive(Debug, Clone, Default)]
pub struct Call {
    pub tool_id: String,
    pub tool_name: Option<String>,
    pub action: String,
    pub args: Option<Map<String, Value>>,
}

impl Call {
    fn command(&self) -> Option<&str> {
        self.args.as_ref()?.get("command")?.as_str()
    }

    fn is_shell_run(&self) -> bool {
        self.tool_id == "shell"
            && matches!(self.tool_name.as_deref(), Some("run" | "run_background"))
    }
}

fn re(pattern: &str) -> Regex {
    re_flags(pattern, "")
}

fn re_flags(pattern: &str, flags: &str) -> Regex {
    #[allow(clippy::expect_used)] // static patterns, checked by the tests
    Regex::with_flags(pattern, flags).expect("static regex")
}

fn is(r: &Regex, s: &str) -> bool {
    r.find(s).is_some()
}

/// Group 1 of the first match.
fn group1<'a>(r: &Regex, s: &'a str) -> Option<&'a str> {
    r.find(s)?.group(1).map(|g| &s[g])
}

/// `path.isAbsolute` (posix).
fn absolute_cwd(call: &Call) -> Option<&str> {
    call.args
        .as_ref()?
        .get("cwd")?
        .as_str()
        .filter(|c| c.starts_with('/'))
}

/// `^(['"])(.*)\1$`: one matching pair of quotes around a word without a line break.
fn unquote(word: &str) -> &str {
    let b = word.as_bytes();
    if b.len() >= 2
        && matches!(b[0], b'\'' | b'"')
        && b[b.len() - 1] == b[0]
        && !word[1..word.len() - 1].contains(['\n', '\r', '\u{2028}', '\u{2029}'])
    {
        return &word[1..word.len() - 1];
    }
    word
}

static QUOTED: LazyLock<Regex> = LazyLock::new(|| re(r#"'[^']*'|"[^"]*""#));
static WORD: LazyLock<Regex> = LazyLock::new(|| re(r#""[^"]*"|'[^']*'|\S+"#));
static META: LazyLock<Regex> = LazyLock::new(|| re(r"[;&|`$\n<>\\]"));
static DIR_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:-C|--(?:prefix|cwd|dir|directory|project-directory|env-file|file)(?:=|$))")
});
static PM_VERB: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(install|add|ci|test|build|version|--version|mod|list|env|vet)$"));
static PM_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    re_flags(
        r"^(?:test|build|lint|typecheck|check)(?::[a-z0-9_-]+)?$",
        "i",
    )
});
static COMPOSE_WORD: LazyLock<Regex> = LazyLock::new(|| re_flags(r"^[a-z0-9][a-z0-9_.-]*$", "i"));
static COMPOSE_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:-d|--detach|--no-cache|--pull|--build|--no-deps|--quiet|--no-log-prefix|--tail=\d+)$")
});
static CURL_SHORT: LazyLock<Regex> = LazyLock::new(|| re(r"^-[sSfIL]+$"));

/// `profileAllows`: run approvals cover shell work; legacy profiles match
/// explicit command forms.
#[must_use]
pub fn profile_allows(profile: &PermissionProfile, call: &Call) -> bool {
    let shell_action = match call.action.as_str() {
        "execute" | "execute_elevated" => true,
        "execute_destructive" => profile.run(),
        _ => false,
    };
    if !(call.tool_id == "shell" && shell_action
        || call.tool_id == "cli-native:Bash" && call.action == "Bash")
    {
        return false;
    }
    let Some(args) = &call.args else { return false };
    let Some(command) = call.command().filter(|c| !c.trim().is_empty()) else {
        return false;
    };
    if profile.extra_keys(args) {
        return false;
    }
    // The shell and vendor CLIs can default to different workspaces; a
    // profile is authority for a named repo, never evidence of execution cwd.
    let Some(cwd) = absolute_cwd(call) else {
        return false;
    };
    let cwd = resolve(&[cwd]);
    if profile.run() {
        if call.tool_id == "shell" && !call.is_shell_run() {
            return false;
        }
        if call.tool_id == "cli-native:Bash" && call.tool_name.as_deref() != Some("Bash") {
            return false;
        }
        return profile.repositories().any(|repo| is_inside(repo, &cwd));
    }
    if !profile.repositories().any(|repo| cwd == resolve(&[repo]))
        || match_destructive_command(command).is_some()
    {
        return false;
    }
    if profile.commands.iter().any(|c| c == command) {
        return true;
    }
    if matching_verification_command(&profile.commands, command).is_some()
        && (!implicit_verification_command(command) || call.is_shell_run())
    {
        return true;
    }
    if is(&META, &without_quoted(command)) || command.contains(['$', '`']) {
        return false;
    }
    let words: Vec<&str> = WORD
        .find_iter(command)
        .map(|m| unquote(&command[m.range()]))
        .collect();
    command_family_allows(profile, call, &words)
}

/// `command.replace(/'[^']*'|"[^"]*"/g, '')`.
fn without_quoted(command: &str) -> String {
    let mut out = String::new();
    let mut last = 0;
    for m in QUOTED.find_iter(command) {
        out.push_str(&command[last..m.start()]);
        last = m.end();
    }
    out.push_str(&command[last..]);
    out
}

fn command_family_allows(profile: &PermissionProfile, call: &Call, words: &[&str]) -> bool {
    let word = |i: usize| words.get(i).copied().unwrap_or("");
    if words.iter().any(|w| is(&DIR_FLAG, w)) {
        return false;
    }
    let elevated = call.action == "execute_elevated";
    let manager = profile.package_managers.iter().any(|m| m == word(0));
    if !elevated && manager && is(&PM_VERB, word(1)) {
        return true;
    }
    if !elevated && manager && word(1) == "run" && is(&PM_SCRIPT, word(2)) {
        return true;
    }
    if word(0) == "docker"
        && word(1) == "compose"
        && ["-p", "--project-name"].contains(&word(2))
        && profile.docker_projects.iter().any(|p| p == word(3))
        && ["build", "up", "ps", "logs", "config", "version"].contains(&word(4))
    {
        return words
            .iter()
            .skip(5)
            .all(|w| is(&COMPOSE_WORD, w) || is(&COMPOSE_FLAG, w));
    }
    if elevated || word(0) != "curl" {
        return false;
    }
    let mut urls = 0;
    let mut i = 1;
    while i < words.len() {
        let w = unquote(words[i]);
        i += 1;
        if is(&CURL_SHORT, w)
            || ["--head", "--silent", "--show-error", "--fail", "--location"].contains(&w)
        {
            continue;
        }
        if ["-X", "--request"].contains(&w) {
            if !["GET", "HEAD"].contains(&word(i)) {
                return false;
            }
            i += 1;
            continue;
        }
        let Ok(url) = url::Url::parse(w) else {
            return false;
        };
        if !["http", "https"].contains(&url.scheme())
            || !url.username().is_empty()
            || url.password().is_some_and(|p| !p.is_empty())
            || !profile
                .public_hosts
                .iter()
                .any(|h| Some(h.as_str()) == url.host_str())
        {
            return false;
        }
        urls += 1;
    }
    urls > 0
}

/// `profileMismatch`: why a call is outside the profile, for the prompt.
#[must_use]
pub fn profile_mismatch(profile: &PermissionProfile, call: &Call) -> String {
    if !["shell", "cli-native:Bash", "docker"].contains(&call.tool_id.as_str()) {
        return format!("tool {}.{} is not covered", call.tool_id, call.action);
    }
    let Some(cwd) = absolute_cwd(call) else {
        return "execution cwd is missing or not absolute".into();
    };
    if !profile.repositories().any(|repo| {
        if profile.run() {
            is_inside(repo, cwd)
        } else {
            resolve(&[repo]) == resolve(&[cwd])
        }
    }) {
        return format!("execution cwd {cwd} is outside approved repositories");
    }
    if call.args.as_ref().is_some_and(|a| profile.extra_keys(a)) {
        return "additional execution arguments are not covered by the profile".into();
    }
    if profile.run() {
        return "shell operation is outside the approved run scope".into();
    }
    "command or permission action does not match an approved command or command family".into()
}

/// `profileExplicitlyAllows`: a disclosed run approval includes data-flow
/// consent; legacy command families do not.
#[must_use]
pub fn profile_explicitly_allows(profile: &PermissionProfile, call: &Call) -> bool {
    profile_allows(profile, call)
        && (profile.run()
            || call.command().is_some_and(|c| {
                profile.commands.iter().any(|x| x == c)
                    || matching_verification_command(&profile.commands, c).is_some()
            }))
}

/// `profileVerificationRewrite`: the command the shell executes instead of
/// an approved verification variant (the approved file, never discovery).
#[must_use]
pub fn profile_verification_rewrite(profile: &PermissionProfile, call: &Call) -> Option<String> {
    let command = call.command()?;
    if !profile_allows(profile, call) || profile.commands.iter().any(|c| c == command) {
        return None;
    }
    rewrite_verification_command(
        matching_verification_command(&profile.commands, command)?,
        command,
    )
}

// ---- verification-command.ts ----

static FALLBACK: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:\r?\n|[ \t]+)#[ \t]*octipus-fallback:[ \t]+[^\r\n]*\S[ \t]*(?:\r?\n)?$")
});
static CONTROL: LazyLock<Regex> = LazyLock::new(|| re(r"[$`\x00-\x1f\x7f]"));
static STATIC_META: LazyLock<Regex> = LazyLock::new(|| re(r"[\\;|<>]"));
static GLOB: LazyLock<Regex> = LazyLock::new(|| re(r"[{}\[\]*?]"));
static TIMEOUT: LazyLock<Regex> = LazyLock::new(|| re(r"^[1-9][0-9]{0,2}$"));
static CONNECT_TIMEOUT: LazyLock<Regex> = LazyLock::new(|| re(r"^ConnectTimeout=[1-9][0-9]?$"));
static SSH_TARGET: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-zA-Z0-9_.-]+@[a-zA-Z0-9.-]+$"));
static EXPLICIT_COMPOSE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^docker +compose +-f +(/[a-zA-Z0-9_./-]+/compose\.yaml) +ps(?: +--format +json)?$")
});
static IMPLICIT_COMPOSE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^cd +(/[a-zA-Z0-9_./-]+) +&& +docker +compose +ps(?: +--format +json)?$")
});
static COMPOSE_FILE_FLAG: LazyLock<Regex> = LazyLock::new(|| re(r"^docker +compose +-f "));
const STATUS_FORMAT: &str = r"'\nHTTP %{http_code}\n'";

/// `withoutVerificationFallbackComment`: a trailing CLI fallback annotation
/// is a shell comment, never new executable syntax.
#[must_use]
pub fn without_verification_fallback_comment(command: &str) -> &str {
    let Some(m) = FALLBACK.find(command) else {
        return command;
    };
    let executable = &command[..m.start()];
    // Fail closed for unmatched quotes and multiple lines.
    if is(&CONTROL, executable) || tokenize_safe(executable).is_none() {
        return command;
    }
    executable
}

/// `posix.normalize` for an absolute path without `.`/`..` resolution
/// surprises: the result Node compares against.
fn posix_normalize(p: &str) -> String {
    let normalized = resolve(&[p]);
    if p.ends_with('/') && normalized != "/" {
        format!("{normalized}/")
    } else {
        normalized
    }
}

/// `verificationCommandKey`: narrow, static read-only verification identity.
#[must_use]
pub fn verification_command_key(command: &str) -> Option<String> {
    let command = without_verification_fallback_comment(command);
    if is(&CONTROL, command) {
        return None;
    }
    // Not a shell parser: consent equivalence excludes escaping and control
    // syntax; only the fixed status-output literal uses backslashes.
    if is(&STATIC_META, &command.replace(STATUS_FORMAT, "'format'")) {
        return None;
    }
    let argv = tokenize_safe(command)?;
    if argv[0] == "curl" {
        return curl_key(command, &argv);
    }
    if argv[0] != "ssh" {
        return None;
    }
    let mut i = 1;
    while argv.get(i).map(String::as_str) == Some("-o") {
        let option = argv.get(i + 1).map_or("", String::as_str);
        if option != "BatchMode=yes" && !is(&CONNECT_TIMEOUT, option) {
            return None;
        }
        i += 2;
    }
    let target = argv.get(i)?;
    let remote = argv.get(i + 1).filter(|r| !r.is_empty())?;
    if !is(&SSH_TARGET, target) || i + 2 != argv.len() {
        return None;
    }
    // The profile names the canonical default compose.yaml; custom files keep exact matching.
    let file = if let Some(f) = group1(&EXPLICIT_COMPOSE, remote) {
        f.to_owned()
    } else {
        let dir = group1(&IMPLICIT_COMPOSE, remote)?;
        if dir != posix_normalize(dir) {
            return None;
        }
        format!("{}/compose.yaml", dir.trim_end_matches('/'))
    };
    if file != posix_normalize(&file) {
        return None;
    }
    Some(stringify(&json!(["ssh-compose-status", target, file])))
}

fn curl_key(command: &str, argv: &[String]) -> Option<String> {
    if command.contains('&') {
        return None;
    }
    let (mut method, mut explicit_get, mut url) = ("GET", false, None::<String>);
    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = argv.get(i + 1).map(String::as_str);
        i += 1;
        if ["--fail", "--silent", "--show-error"].contains(&arg) || is_fs_flags(arg) {
            continue;
        }
        if ["--head", "-I"].contains(&arg) {
            if explicit_get {
                return None;
            }
            method = "HEAD";
            continue;
        }
        if ["--max-time", "--connect-timeout"].contains(&arg) {
            if !is(&TIMEOUT, next.unwrap_or("")) {
                return None;
            }
            i += 1;
            continue;
        }
        if ["--request", "-X"].contains(&arg) {
            if next != Some("GET") || method == "HEAD" {
                return None;
            }
            explicit_get = true;
            i += 1;
            continue;
        }
        if ["--write-out", "-w"].contains(&arg) {
            if !next.is_some_and(|n| ["%{http_code}", r"\nHTTP %{http_code}\n"].contains(&n)) {
                return None;
            }
            i += 1;
            continue;
        }
        if arg.starts_with('-') || url.is_some() || is(&GLOB, arg) {
            return None;
        }
        let parsed = url::Url::parse(arg).ok()?;
        if !["http", "https"].contains(&parsed.scheme())
            || !parsed.username().is_empty()
            || parsed.password().is_some_and(|p| !p.is_empty())
            || parsed.fragment().is_some_and(|f| !f.is_empty())
            || parsed.as_str() != arg
        {
            return None;
        }
        url = Some(parsed.into());
    }
    Some(stringify(&json!(["curl", method, url?])))
}

/// `/^-[fsS]+$/`.
fn is_fs_flags(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-') && arg[1..].chars().all(|c| matches!(c, 'f' | 's' | 'S'))
}

/// `matchingVerificationCommand`: only a listed verification command grants
/// its identical read target.
#[must_use]
pub fn matching_verification_command<'a>(
    commands: &'a [String],
    requested: &str,
) -> Option<&'a str> {
    let key = verification_command_key(requested)?;
    commands
        .iter()
        .find(|c| {
            verification_command_key(c).as_deref() == Some(key.as_str())
                && tokenize_safe(without_verification_fallback_comment(c)).is_some_and(|argv| {
                    argv[0] != "ssh" || argv.last().is_some_and(|l| is(&COMPOSE_FILE_FLAG, l))
                })
        })
        .map(String::as_str)
}

/// `rewriteVerificationCommand`: anchor a registered-shell shorthand to the
/// approved file; never execute remote discovery.
#[must_use]
pub fn rewrite_verification_command(approved: &str, requested: &str) -> Option<String> {
    let key = verification_command_key(requested)?;
    if verification_command_key(approved)? != key {
        return None;
    }
    let candidate = tokenize_safe(without_verification_fallback_comment(requested))?;
    let original = tokenize_safe(without_verification_fallback_comment(approved))?;
    let last = candidate.last()?;
    if candidate[0] != "ssh" || !last.starts_with("cd ") {
        let executable = without_verification_fallback_comment(requested);
        return (executable != requested).then(|| executable.to_owned());
    }
    let file = group1(&EXPLICIT_COMPOSE, original.last()?)?.to_owned();
    // All prefix words passed the SSH target/transport whitelist above.
    let format = if last.ends_with("--format json") {
        " --format json"
    } else {
        ""
    };
    Some(format!(
        "{} 'docker compose -f {file} ps{format}'",
        candidate[..candidate.len() - 1].join(" ")
    ))
}

/// `implicitVerificationCommand`: an SSH status shorthand that needs the rewrite.
#[must_use]
pub fn implicit_verification_command(command: &str) -> bool {
    let command = without_verification_fallback_comment(command);
    verification_command_key(command).is_some()
        && tokenize_safe(command).is_some_and(|argv| {
            argv[0] == "ssh" && argv.last().is_some_and(|l| l.starts_with("cd "))
        })
}

// ---- approved-calls.ts (pure part) ----

/// A stage worker's identity, from the metadata the pipeline put on its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageScope {
    pub pipeline_id: String,
    pub node_key: String,
    pub attempt_id: String,
    pub host_services: bool,
}

/// `stageScopeOf(metadata)`.
#[must_use]
pub fn stage_scope_of(metadata: Option<&Map<String, Value>>) -> Option<StageScope> {
    let m = metadata?;
    let text = |k: &str| m.get(k).and_then(Value::as_str);
    Some(StageScope {
        pipeline_id: text("pipelineId")?.to_owned(),
        node_key: text("nodeKey")?.to_owned(),
        attempt_id: text("attemptId").filter(|a| !a.is_empty())?.to_owned(),
        host_services: m.get("hostServices") == Some(&Value::Bool(true)),
    })
}

/// Only known shell operations have cosmetic labels or execution time limits.
fn cosmetic_argument(tool_id: &str, tool_name: &str, key: &str) -> bool {
    if tool_id == "cli-native:Bash" && tool_name == "Bash" {
        return key == "description" || key == "timeout";
    }
    tool_id == "shell" && tool_name == "run" && key == "timeout"
}

/// Keys sorted as JS `Array.prototype.sort` does (UTF-16 code units).
fn canonical(value: &Value) -> Value {
    match value {
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&o[k])))
                    .collect(),
            )
        }
        v => v.clone(),
    }
}

/// `callFingerprint`: sha256 hex of every authorization-relevant argument.
#[must_use]
pub fn call_fingerprint(
    tool_id: &str,
    action: &str,
    tool_name: &str,
    args: &Map<String, Value>,
) -> String {
    let relevant: Map<String, Value> = args
        .iter()
        .filter(|(k, _)| !cosmetic_argument(tool_id, tool_name, k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let body = stringify(&canonical(&json!([tool_id, action, tool_name, relevant])));
    crate::cli_agent::args::hex(&Sha256::digest(body.as_bytes()))
}

/// `routedToolName`: a CLI-native call routes under its vendor tool name
/// (the action), not the permission row's label.
#[must_use]
pub fn routed_tool_name<'a>(
    tool_id: &str,
    action: &'a str,
    label: Option<&'a str>,
) -> Option<&'a str> {
    if tool_id.starts_with("cli-native:") {
        Some(action)
    } else {
        label
    }
}

/// `gateCommandCalls`: a gate command as both shells a stage can run it through.
#[must_use]
pub fn gate_command_calls(command: &str, node_key: &str, host_services: bool) -> Vec<Value> {
    [
        ("shell", "execute", "run"),
        ("cli-native:Bash", "Bash", "Bash"),
    ]
    .into_iter()
    .map(|(tool_id, action, tool_name)| {
        let mut args = Map::new();
        args.insert("command".into(), json!(command));
        json!({
            "toolId": tool_id, "toolName": tool_name, "action": action,
            "fingerprint": call_fingerprint(tool_id, action, tool_name, &args),
            "nodeKey": node_key, "hostServices": host_services,
        })
    })
    .collect()
}

/// The session's flow label (`getFlowLabel`), public flags only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlowLabel {
    pub secret: bool,
    pub private: bool,
    pub suspicious: bool,
}

/// What the caller established before matching grants (`isApprovedCall`):
/// the stage scope, the live label, and whether the stored profile was
/// approved by the calling user (`nodeKey: '*'` grants need it).
#[derive(Debug, Clone)]
pub struct GrantCheck<'a> {
    pub scope: &'a StageScope,
    pub label: FlowLabel,
    pub require_flow_consent: bool,
    pub profile_approved_by_caller: bool,
}

/// The `grants.some(...)` of `isApprovedCall` over a live pipeline's
/// `metadata.approvedCalls`. `scoped_args` are `effectiveProfileCall`'s.
///
/// ponytail: a `fileMetadataScope` grant matches by fingerprint only here
/// (`matchesSshFileMetadata` is not ported); it asks instead of running.
#[must_use]
pub fn grants_allow(
    grants: &[Value],
    call: &Call,
    scoped_args: &Map<String, Value>,
    check: &GrantCheck<'_>,
) -> bool {
    let (Some(args), Some(tool_name)) = (&call.args, call.tool_name.as_deref()) else {
        return false;
    };
    let fingerprint = call_fingerprint(&call.tool_id, &call.action, tool_name, args);
    let scoped = call_fingerprint(&call.tool_id, &call.action, tool_name, scoped_args);
    let label = check.label;
    grants.iter().any(|g| {
        let text = |k: &str| g.get(k).and_then(Value::as_str);
        let consent_ok = !check.require_flow_consent
            || g.get("flowConsent").is_some_and(|c| {
                let flag = |k: &str| c.get(k).and_then(Value::as_bool);
                let (Some(s), Some(p), Some(x)) =
                    (flag("secret"), flag("private"), flag("suspicious"))
                else {
                    return false;
                };
                (!label.secret || s) && (!label.private || p) && (!label.suspicious || x)
            });
        let node_key = text("nodeKey");
        let wildcard = node_key == Some("*");
        consent_ok
            && text("toolId") == Some(call.tool_id.as_str())
            && text("toolName") == Some(tool_name)
            && text("action") == Some(call.action.as_str())
            && text("fingerprint")
                == Some(if wildcard {
                    scoped.as_str()
                } else {
                    fingerprint.as_str()
                })
            && (node_key == Some(check.scope.node_key.as_str())
                || wildcard && check.profile_approved_by_caller)
            && g.get("attemptId")
                .is_none_or(|a| a.as_str() == Some(check.scope.attempt_id.as_str()))
            && g.get("hostServices").and_then(Value::as_bool) == Some(check.scope.host_services)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(v: &Value) -> PermissionProfile {
        PermissionProfile::parse(v).expect("valid profile")
    }

    fn call(command: &str, cwd: &str) -> Call {
        Call {
            tool_id: "shell".into(),
            tool_name: Some("run".into()),
            action: "execute".into(),
            args: Some(
                json!({ "command": command, "cwd": cwd })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
        }
    }

    fn legacy() -> PermissionProfile {
        profile(
            &json!({ "repoPath": "/repo", "publicHosts": ["go.dev", "proxy.golang.org"],
            "packageManagers": ["pnpm", "go"], "dockerProjects": ["project-test"], "commands": ["pnpm exec vitest run"] }),
        )
    }

    #[test]
    fn schema_defaults_and_strictness_follow_zod() {
        let p = profile(&json!({ "repoPath": "/repo" }));
        assert_eq!(p.execution_scope, ExecutionScope::Commands);
        assert!(p.remember_decisions && p.auto_approve_gates && !p.allow_timed_out_commands);
        for bad in [
            json!({ "repoPath": "" }),
            json!({ "repoPath": "/r", "extra": 1 }),
            json!({ "repoPath": "/r", "packageManagers": ["cargo"] }),
            json!({ "repoPath": "/r", "publicHosts": ["a b"] }),
            json!({ "repoPath": "/r", "executionScope": "all" }),
            json!({ "repoPath": "/r", "commands": [""] }),
        ] {
            assert!(PermissionProfile::parse(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn legacy_profile_covers_listed_families_only() {
        let p = legacy();
        for ok in [
            "curl --head 'https://go.dev/dl/?mode=json&include=all'",
            "curl -s https://proxy.golang.org/list",
            "pnpm install",
            "go version",
            "docker compose -p project-test build",
            "pnpm exec vitest run",
        ] {
            assert!(profile_allows(&p, &call(ok, "/repo")), "{ok}");
        }
        for no in [
            "curl -H Authorization:secret https://go.dev",
            "curl https://unapproved.example",
            "curl https://user:secret@go.dev",
            "pnpm install; rm -rf /repo",
            "pnpm -C /other install",
            "docker compose -p other build",
            "go run ./unapproved.go",
            "rm -rf /repo",
        ] {
            assert!(!profile_allows(&p, &call(no, "/repo")), "{no}");
        }
        assert!(!profile_allows(&p, &call("pnpm install", "/other")));
        let destructive = Call {
            action: "execute_destructive".into(),
            ..call("pnpm install", "/repo")
        };
        assert!(!profile_allows(&p, &destructive));
    }

    #[test]
    fn second_repo_is_covered_and_others_are_not() {
        let p = profile(
            &json!({ "repoPath": "/work/moco-rebuild", "repoPaths": ["/work/shared"], "packageManagers": ["pnpm"] }),
        );
        assert!(profile_allows(&p, &call("pnpm test", "/work/moco-rebuild")));
        assert!(profile_allows(&p, &call("pnpm test", "/work/shared")));
        assert!(!profile_allows(&p, &call("pnpm test", "/work/octipus")));
    }

    #[test]
    fn an_unknown_cwd_is_never_replaced_by_the_repo() {
        let p = profile(&json!({ "repoPath": "/repo", "commands": ["pnpm test"] }));
        for cwd in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!(".")),
            Some(json!("./repo")),
        ] {
            let mut c = call("pnpm test", "/repo");
            let args = c.args.as_mut().expect("args");
            match cwd {
                None => {
                    args.remove("cwd");
                }
                Some(v) => {
                    args.insert("cwd".into(), v);
                }
            }
            assert!(!profile_allows(&p, &c));
            assert_eq!(
                profile_mismatch(&p, &c),
                "execution cwd is missing or not absolute"
            );
        }
    }

    #[test]
    fn run_scope_covers_new_shell_work_in_the_repositories() {
        let p = profile(
            &json!({ "executionScope": "run", "repoPath": "/repo", "repoPaths": ["/worktree"] }),
        );
        for command in [
            r#"ssh root@tower "docker compose exec -T backend node -e 'db.query(sql)'""#,
            "curl --fail --max-time 20 http://tower/api/health",
            "python3 deploy.py --backup && python3 deploy.py --verify",
            "rm -rf ./temporary-test-stack",
        ] {
            for cwd in ["/repo", "/repo/backend", "/worktree/qa"] {
                assert!(profile_explicitly_allows(&p, &call(command, cwd)));
                assert!(profile_allows(
                    &p,
                    &Call {
                        action: "execute_destructive".into(),
                        ..call(command, cwd)
                    }
                ));
                assert!(profile_allows(
                    &p,
                    &Call {
                        tool_name: Some("run_background".into()),
                        ..call(command, cwd)
                    }
                ));
                let bash = Call {
                    tool_id: "cli-native:Bash".into(),
                    tool_name: Some("Bash".into()),
                    action: "Bash".into(),
                    ..call(command, cwd)
                };
                assert!(profile_allows(&p, &bash));
            }
            assert!(!profile_allows(&p, &call(command, "/repo-foreign")));
            let mut extra = call(command, "/repo");
            extra
                .args
                .as_mut()
                .expect("args")
                .insert("dangerouslyDisableSandbox".into(), json!(true));
            assert!(!profile_allows(&p, &extra));
            assert_eq!(
                profile_mismatch(&p, &extra),
                "additional execution arguments are not covered by the profile"
            );
            assert!(!profile_allows(
                &p,
                &Call {
                    tool_id: "unrelated".into(),
                    ..call(command, "/repo")
                }
            ));
            assert!(!profile_allows(
                &p,
                &Call {
                    tool_name: Some("unknown".into()),
                    ..call(command, "/repo")
                }
            ));
        }
    }

    const SSH: &str = r#"ssh root@192.168.1.156 "docker compose -f /opt/stacks/solar-system-map/compose.yaml ps --format json""#;
    const HEALTH: &str =
        "curl --fail --silent --show-error --max-time 20 http://192.168.1.156:3002/api/health";

    fn verification() -> PermissionProfile {
        profile(&json!({ "repoPath": "/repo", "commands": [SSH, HEALTH], "overnight": true }))
    }

    fn allows(command: &str) -> bool {
        profile_explicitly_allows(&verification(), &call(command, "/repo"))
    }

    #[test]
    fn read_only_verification_variants_keep_their_approval() {
        for ok in [
            "curl --fail --silent --show-error http://192.168.1.156:3002/api/health",
            r"curl --fail --silent --show-error --write-out '\nHTTP %{http_code}\n' http://192.168.1.156:3002/api/health",
            "ssh -o BatchMode=yes -o ConnectTimeout=10 root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "ssh root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
        ] {
            assert!(allows(ok), "{ok}");
        }
    }

    #[test]
    fn changed_targets_credential_flags_and_extra_effects_are_refused() {
        for no in [
            "curl -H X-Token:private http://192.168.1.156:3002/api/health",
            "curl --data secret http://192.168.1.156:3002/api/health",
            "curl --upload-file /repo/.env http://192.168.1.156:3002/api/health",
            "curl -L http://192.168.1.156:3002/api/health",
            "curl --write-out @/repo/.env http://192.168.1.156:3002/api/health",
            "curl --write-out %{header_json} http://192.168.1.156:3002/api/health",
            "curl http://192.168.1.156:3002/api/health?secret=private",
            "curl http://192.168.1.157:3002/api/health",
            "curl -I -X GET http://192.168.1.156:3002/api/health",
            "ssh -o SendEnv=SECRET root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "ssh -o ProxyCommand=evil root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "ssh -A root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "ssh root@192.168.1.157 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "ssh root@192.168.1.156 'cd /opt/stacks/other && docker compose ps'",
            "ssh root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose up'",
            "ssh root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps; cat .env'",
            "ssh root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps $(cat .env)'",
        ] {
            assert!(!allows(no), "{no}");
        }
        assert!(
            verification_command_key(&SSH.replace("compose.yaml", "private-override.yaml"))
                .is_none()
        );
    }

    #[test]
    fn injection_and_lexical_paths_are_not_normalised() {
        assert!(verification_command_key(r#"curl "http://example.test/x\"y";echo SYNTHETIC_EXTRA_EFFECT;\"/../../../../health"#).is_none());
        assert!(verification_command_key("curl http://example.test/x/../health").is_none());
        for dir in [
            "/opt/stacks/link/../solar-system-map",
            "/opt//stacks/solar-system-map",
            "//opt/stacks/solar-system-map",
        ] {
            assert!(
                verification_command_key(&format!(
                    "ssh root@192.168.1.156 'docker compose -f {dir}/compose.yaml ps'"
                ))
                .is_none(),
                "{dir}"
            );
        }
    }

    #[test]
    fn shorthand_is_anchored_to_the_approved_file_and_native_bash_cannot_claim_it() {
        let p = verification();
        let c = call(
            "ssh -o BatchMode=yes -o ConnectTimeout=10 root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'",
            "/repo",
        );
        let executed = profile_verification_rewrite(&p, &c).expect("rewrite");
        assert_eq!(
            executed,
            "ssh -o BatchMode=yes -o ConnectTimeout=10 root@192.168.1.156 'docker compose -f /opt/stacks/solar-system-map/compose.yaml ps'"
        );
        let bash = Call {
            tool_id: "cli-native:Bash".into(),
            tool_name: Some("Bash".into()),
            action: "Bash".into(),
            ..c
        };
        assert!(!profile_allows(&p, &bash));
    }

    #[test]
    fn fallback_comments_keep_the_target_and_hide_nothing() {
        for comment in [
            "\n# octipus-fallback: approved public health GET",
            " # octipus-fallback: no registered HTTP tool",
            "\r\n# octipus-fallback: approved health GET\r\n",
        ] {
            assert!(allows(&format!("{HEALTH}{comment}")), "{comment:?}");
            assert!(!allows(&format!(
                "{}{comment}",
                HEALTH.replace("/api/health", "/other")
            )));
            assert!(!allows(&format!(
                "curl --data secret http://192.168.1.156:3002/api/health{comment}"
            )));
        }
        for no in [
            format!("{HEALTH}\n# octipus-fallback: health GET\ncurl http://other.test/"),
            format!("{HEALTH}; echo secret\n# octipus-fallback: health GET"),
            format!("{HEALTH}\\\n# octipus-fallback: health GET"),
            r#"curl "http://192.168.1.156:3002/api/health # octipus-fallback: quoted data""#
                .to_owned(),
            "curl http://192.168.1.156:3002/api/health # ordinary comment".to_owned(),
        ] {
            assert!(!allows(&no), "{no:?}");
        }
        let ssh = "ssh root@192.168.1.156 'cd /opt/stacks/solar-system-map && docker compose ps'\n# octipus-fallback: approved status";
        assert!(allows(ssh));
        let rewritten =
            profile_verification_rewrite(&verification(), &call(ssh, "/repo")).expect("rewrite");
        assert!(
            rewritten.contains("docker compose -f /opt/stacks/solar-system-map/compose.yaml ps")
        );
        assert!(allows(&format!(
            r"curl --write-out '\nHTTP %{{http_code}}\n' http://192.168.1.156:3002/api/health{}",
            "\n# octipus-fallback: health status"
        )));
        let commented = call(
            &format!("{HEALTH}\n# octipus-fallback: approved GET"),
            "/repo",
        );
        assert_eq!(
            profile_verification_rewrite(&verification(), &commented).as_deref(),
            Some(HEALTH)
        );
        let bash = Call {
            tool_id: "cli-native:Bash".into(),
            tool_name: Some("Bash".into()),
            action: "Bash".into(),
            ..commented
        };
        assert!(profile_allows(&verification(), &bash));
    }

    #[test]
    fn fingerprint_ignores_cosmetic_arguments_and_key_order() {
        let a = json!({ "command": "npm test", "timeout": 5 });
        let b = json!({ "timeout": 9, "command": "npm test" });
        let fp = |v: &Value, id: &str, name: &str| {
            call_fingerprint(id, "execute", name, v.as_object().expect("object"))
        };
        assert_eq!(fp(&a, "shell", "run"), fp(&b, "shell", "run"));
        assert_ne!(
            fp(&a, "shell", "run_background"),
            fp(&b, "shell", "run_background")
        );
        assert_eq!(
            routed_tool_name("cli-native:Bash", "Bash", Some("CLI: Bash")),
            Some("Bash")
        );
        assert_eq!(
            routed_tool_name("shell", "execute", Some("run")),
            Some("run")
        );
    }

    /// A grant for one call holds for that number, however a whole one is
    /// written, and not for the next one.
    #[test]
    fn a_grant_is_for_the_number_it_was_given_for() {
        let of = |id: &str| {
            let args: Map<String, Value> =
                serde_json::from_str(&format!(r#"{{"id":{id}}}"#)).unwrap();
            (
                call_fingerprint("mcp", "execute", "get", &args),
                crate::recovery::argument_hash(&args),
            )
        };
        let (a, b) = (of("9007199254740992"), of("9007199254740993"));
        assert!(a.0 != b.0 && a.1 != b.1);
        assert_eq!(of("1.0"), of("1"));
    }

    /// Pinned from Node's `callFingerprint` (src/security/approved-calls.ts,
    /// run with tsx): grants stored by Node must match Rust calls.
    #[test]
    fn fingerprint_equals_nodes() {
        let fp = |id: &str, action: &str, name: &str, v: Value| {
            call_fingerprint(id, action, name, v.as_object().expect("object"))
        };
        assert_eq!(
            fp(
                "shell",
                "execute",
                "run",
                json!({ "timeout": 5, "command": "npm test", "cwd": "/repo", "env": { "B": "1", "A": "é" }, "n": [1.5, 2, null] })
            ),
            "0523ecaeb5923091b65931d4c5b130365bdf356d8dd98f741a6770bc8c4fbe3f"
        );
        assert_eq!(
            fp(
                "cli-native:Bash",
                "Bash",
                "Bash",
                json!({ "command": "ls", "description": "x", "timeout": 3 })
            ),
            "b177e5abb5f63e613348c3f1f8dfd9ad3efc6149941045f54622b03052ccacae"
        );
        assert_eq!(
            fp(
                "github",
                "write",
                "repo_create",
                json!({ "name": "r", "description": "Approved", "private": true, "10": "a", "2": "b" })
            ),
            "973031c0400da50811b265912ffcd91e073f7baf51f0796c4d8015b6504e8f0b"
        );
    }

    #[test]
    fn grants_bind_stage_attempt_host_services_and_flow_consent() {
        let scope = StageScope {
            pipeline_id: "p".into(),
            node_key: "implement".into(),
            attempt_id: "a1".into(),
            host_services: false,
        };
        let c = call("npm test", "/repo");
        let args = c.args.clone().expect("args");
        let fp = call_fingerprint("shell", "execute", "run", &args);
        let grant = |extra: Value| {
            let mut g = json!({ "toolId": "shell", "toolName": "run", "action": "execute", "fingerprint": fp,
                "nodeKey": "implement", "attemptId": "a1", "hostServices": false });
            g.as_object_mut()
                .expect("grant")
                .extend(extra.as_object().cloned().unwrap_or_default());
            g
        };
        let check = GrantCheck {
            scope: &scope,
            label: FlowLabel::default(),
            require_flow_consent: false,
            profile_approved_by_caller: false,
        };
        assert!(grants_allow(&[grant(json!({}))], &c, &args, &check));
        for no in [
            json!({ "attemptId": "a2" }),
            json!({ "nodeKey": "review" }),
            json!({ "hostServices": true }),
            json!({ "toolName": "run_background" }),
        ] {
            assert!(
                !grants_allow(&[grant(no.clone())], &c, &args, &check),
                "{no}"
            );
        }
        assert!(!grants_allow(
            &[grant(json!({ "attemptId": null }))],
            &c,
            &args,
            &check
        ));
        let mut gate = grant(json!({}));
        gate.as_object_mut().expect("grant").remove("attemptId");
        assert!(grants_allow(std::slice::from_ref(&gate), &c, &args, &check));
        // A run-wide '*' grant needs the caller's own profile approval.
        let wildcard = grant(json!({ "nodeKey": "*" }));
        assert!(!grants_allow(
            std::slice::from_ref(&wildcard),
            &c,
            &args,
            &check
        ));
        assert!(grants_allow(
            &[wildcard],
            &c,
            &args,
            &GrantCheck {
                profile_approved_by_caller: true,
                ..check.clone()
            }
        ));
        // Flow consent: a secret session needs a grant that consented to secret data.
        let tainted = GrantCheck {
            label: FlowLabel {
                secret: true,
                ..FlowLabel::default()
            },
            require_flow_consent: true,
            ..check.clone()
        };
        assert!(!grants_allow(&[grant(json!({}))], &c, &args, &tainted));
        let partial = grant(
            json!({ "flowConsent": { "secret": false, "private": false, "suspicious": false } }),
        );
        assert!(!grants_allow(&[partial], &c, &args, &tainted));
        let consented = grant(
            json!({ "flowConsent": { "secret": true, "private": false, "suspicious": false } }),
        );
        assert!(grants_allow(&[consented], &c, &args, &tainted));
        assert_eq!(
            gate_command_calls("npm test", "implement", false)[0]["fingerprint"],
            json!(call_fingerprint(
                "shell",
                "execute",
                "run",
                json!({"command": "npm test"}).as_object().expect("obj")
            ))
        );
        assert_eq!(
            stage_scope_of(
                json!({ "pipelineId": "p", "nodeKey": "implement", "attemptId": "a1" }).as_object()
            ),
            Some(scope)
        );
        assert_eq!(
            stage_scope_of(
                json!({ "pipelineId": "p", "nodeKey": "implement", "attemptId": "" }).as_object()
            ),
            None
        );
    }
}
