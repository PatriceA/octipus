//! The `github` tool group (src/tools/github/index.ts and the `gh` runner of
//! src/utils/gh.ts): repositories, issues, pull requests, the review loop,
//! labels, milestones, releases and workflows through the GitHub CLI.
//!
//! Every argument is constrained before it reaches gh's argv
//! ([`validate_gh_args`]): positionals and values gh could read as a URL or
//! an option are integers, enums, ref names, logins or `owner/name`; free
//! text only ever goes in as the value of a flag or an API field. Under an
//! egress policy ([`EgressJudge`]) the API host a `repo` names (or gh's
//! default host) is judged before gh runs, and `repo_clone` judges the URLs
//! gh will clone from.
//!
//! gh runs with the host's environment minus credentials (GitHub tokens
//! kept) and with git's program-running settings switched off through
//! `GIT_CONFIG_COUNT`, as Node's `ghEnv` does.
//!
//! In a space (coworking §9.5) gh never uses the host's identity: it runs
//! with the space's own token and a tool home of its own for that run, or is
//! refused when the space has no GitHub connection. In a host execution
//! environment it runs in the environment's first root with its vault
//! bindings, every credential masked in the answer ([`crate::environment`]).
//! SSH and sandbox environments run through [`crate::environment`]'s runtime.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use octipus_models::js;
use octipus_models::js::{buffer_from_base64 as decode_base64, encode_uri_component};
use serde_json::{Map, Value, json};

use crate::environment::{
    Env, HOST_IDENTITY_ENV, Secret, create_space_tool_home, environment_shell_options,
    environment_tool_home, exec_in_environment, os_env, runtime_command, set_all, with_tool_home,
};
use crate::git::staged::Staged;
use crate::git::{
    EgressJudge, EgressTarget, RemoteTarget, child_env, child_env_keeping, clone_target,
    egress_denied, enforce_git_remotes, git_remote_target, js_string, place_clone, run_directory,
    run_files,
};
use crate::permissions::{Level, Permission};
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "github";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List and view GitHub repos, issues, PRs, releases, and workflow runs via gh CLI",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Create new GitHub issues, pull requests, comments, and releases via gh CLI",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "manage",
        description: "Merge pull requests, close issues, and trigger GitHub Actions workflows",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "delete",
        description: "Permanently delete GitHub repositories or releases — irreversible",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// gh's own credentials, kept in its environment (`GH_KEEP_ENV`).
const GH_KEEP_ENV: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// `HARDENED_GIT_SETTINGS`, for the git gh starts.
const HARDENED_GIT_SETTINGS: [(&str, &str); 6] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.pager", "cat"),
    ("core.editor", "true"),
    ("sequence.editor", "true"),
    ("protocol.ext.allow", "never"),
];

const REVIEW_THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100) {
        nodes {
          id isResolved isOutdated path line startLine diffSide
          comments(first: 50) { nodes { databaseId author { login } body createdAt url } }
        }
      }
    }
  }
}";

const DIFF_MAX_CHARS: usize = 200_000;
const LOG_DEFAULT_LINES: f64 = 200.0;
const LOG_MAX_LINES: f64 = 2000.0;

fn not_executed(msg: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(msg.into())
}

fn failed(msg: impl Into<String>) -> ToolError {
    ToolError::Failed(msg.into())
}

// ─── Argument checks ────────────────────────────────────────────────────────

/// `owner/name`, nothing else (`assertRepoRef`).
///
/// # Errors
/// Anything else.
pub fn assert_repo_ref(repo: &str) -> Result<(), ToolError> {
    let part = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    match repo.split_once('/') {
        Some((owner, name)) if part(owner) && part(name) => Ok(()),
        _ => Err(failed(format!(
            "Invalid repo '{repo}' — expected owner/name"
        ))),
    }
}

/// `assertNumber`: a positive safe integer, from a number or a digit string.
/// `None` is JavaScript's `undefined`.
///
/// # Errors
/// Anything else, naming `what`.
pub fn assert_number(value: Option<&Value>, what: &str) -> Result<String, ToolError> {
    const MAX_SAFE: u64 = 9_007_199_254_740_991;
    let text = match value {
        Some(Value::Number(n)) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        None | Some(Value::Null) => String::new(),
        Some(v) => js::trim(&js_string(v)).to_owned(),
    };
    let n = (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse::<u64>().ok())
        .flatten()
        .filter(|n| (1..=MAX_SAFE).contains(n));
    n.map(|n| n.to_string()).ok_or_else(|| {
        let shown = value.map_or_else(|| "undefined".to_owned(), js_string);
        failed(format!(
            "Invalid {what} '{shown}' — expected a positive integer"
        ))
    })
}

/// A GitHub login or organization name (`LOGIN`).
fn login(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty()
        && b.len() <= 39
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

/// A repository name part (`REPO_PART`).
fn repo_part(v: &str) -> bool {
    (1..=100).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `assertGhRefName`: a ref, branch or tag name — never an option, a URL or
/// a path escape.
// `.lock` is git's ref-lock suffix, not a file extension (`.lock` alone too).
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn assert_gh_ref_name(value: &str, what: &str) -> Result<(), ToolError> {
    let bad_char = |c: char| {
        js::js_space(c)
            || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\u{7f}')
            || c <= '\u{1f}'
    };
    let bad = value.is_empty()
        || value.starts_with('-')
        || value == "@"
        || ["..", "@{", "//", "/."].iter().any(|s| value.contains(s))
        || value.chars().any(bad_char)
        || value.starts_with('/')
        || value.ends_with('/')
        || value.ends_with('.')
        || value.ends_with(".lock");
    if bad {
        return Err(not_executed(format!("Invalid {what} '{value}'")));
    }
    Ok(())
}

fn one_of(v: &str, key: &str, values: &[&str]) -> Result<(), ToolError> {
    if values.contains(&v) {
        Ok(())
    } else {
        Err(not_executed(format!(
            "{key} must be one of {}",
            values.join(", ")
        )))
    }
}

/// `^[a-z][a-z0-9+.-]*://` (case-insensitive) or `^[^/]+:`: a URL or an
/// scp-style `host:path`.
fn names_a_host(v: &str) -> bool {
    let scheme_end = v
        .char_indices()
        .find(|&(i, c)| {
            !(if i == 0 {
                c.is_ascii_alphabetic()
            } else {
                c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')
            })
        })
        .map_or(v.len(), |(i, _)| i);
    (scheme_end > 0 && v[scheme_end..].starts_with("://"))
        || v.find(':').is_some_and(|c| c > 0 && !v[..c].contains('/'))
}

/// One rule of `GH_ARG_RULES`.
#[allow(clippy::too_many_lines)] // one arm per rule, as Node's table
fn check_arg(key: &str, v: &str, action: &str) -> Result<(), ToolError> {
    match key {
        "repo" => {
            if action == "repo_clone" && names_a_host(v) {
                return Ok(());
            }
            let parts: Vec<&str> = v.split('/').collect();
            let named = match parts.len() {
                2 => &parts[..],
                3 => &parts[1..],
                _ => &[][..],
            };
            let host_ok = parts.len() != 3
                || parts[0]
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                    && parts[0]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
            if named.is_empty()
                || !named.iter().all(|p| repo_part(p) && !p.starts_with('-'))
                || !host_ok
            {
                return Err(not_executed(format!(
                    "Invalid {key} '{v}' — expected owner/name or HOST/owner/name"
                )));
            }
            Ok(())
        }
        "number" | "reply_to" | "line" | "run_id" | "job_id" => {
            assert_number(Some(&Value::from(v)), key).map(|_| ())
        }
        "limit" => match js::string_to_number(v) {
            Some(n) if n.fract() == 0.0 && (1.0..=1000.0).contains(&n) => Ok(()),
            _ => Err(not_executed(format!(
                "{key} must be an integer from 1 to 1000"
            ))),
        },
        "lines" => {
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                Ok(())
            } else {
                Err(not_executed(format!("{key} must be a positive integer")))
            }
        }
        "state" => one_of(v, key, &["open", "closed", "merged", "all"]),
        "event" => one_of(v, key, &["approve", "request-changes", "comment"]),
        "method" => one_of(v, key, &["merge", "squash", "rebase"]),
        "kind" => one_of(v, key, &["issue", "pr"]),
        "reason" => one_of(v, key, &["completed", "not planned"]),
        "side" => one_of(v, key, &["RIGHT", "LEFT"]),
        "visibility" => one_of(v, key, &["public", "private", "all"]),
        "base" | "ref" | "tag" => assert_gh_ref_name(v, key),
        "head" => match v.find(':') {
            Some(colon) => {
                if !login(&v[..colon]) {
                    return Err(not_executed(format!(
                        "Invalid {key} '{v}' — expected branch or owner:branch"
                    )));
                }
                assert_gh_ref_name(&v[colon + 1..], key)
            }
            None => assert_gh_ref_name(v, key),
        },
        "org" => {
            if login(v) {
                Ok(())
            } else {
                Err(not_executed(format!("Invalid {key} '{v}'")))
            }
        }
        "name" => {
            let parts: Vec<&str> = v.split('/').collect();
            if parts.len() > 2 || !parts.iter().all(|p| repo_part(p) && !p.starts_with('-')) {
                return Err(not_executed(format!("Invalid {key} '{v}'")));
            }
            Ok(())
        }
        "workflow" => {
            let b = v.as_bytes();
            let ok = !b.is_empty()
                && b.len() <= 200
                && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
                && b.iter().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, b' ' | b'_' | b'.' | b'(' | b')' | b'-')
                });
            if ok {
                Ok(())
            } else {
                Err(not_executed(format!("Invalid {key} '{v}'")))
            }
        }
        "thread_id" => {
            if thread_id_ok(v) {
                Ok(())
            } else {
                Err(not_executed(format!("Invalid {key}")))
            }
        }
        "path" => {
            if js::trim(v).starts_with('-') || v.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}') {
                return Err(not_executed(format!(
                    "The {key} must not start with \"-\" or contain control characters"
                )));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn thread_id_ok(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'-'))
}

/// `validateGhArgs`: every constrained argument an action got, in the rule
/// table's order (unknown keys are free text the handler passes only as a
/// flag or field value).
///
/// # Errors
/// The first argument that breaks its rule.
pub fn validate_gh_args(action: &str, args: &Map<String, Value>) -> Result<(), ToolError> {
    const KEYS: [&str; 24] = [
        "repo",
        "number",
        "reply_to",
        "line",
        "run_id",
        "job_id",
        "limit",
        "lines",
        "state",
        "event",
        "method",
        "kind",
        "reason",
        "side",
        "visibility",
        "base",
        "head",
        "ref",
        "tag",
        "org",
        "name",
        "workflow",
        "thread_id",
        "path",
    ];
    let bare = action.strip_prefix("github__").unwrap_or(action);
    for key in KEYS {
        let value = match args.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if s.is_empty() => continue,
            Some(v @ (Value::String(_) | Value::Number(_))) => v,
            Some(_) => return Err(not_executed(format!("{key} must be a string or number"))),
        };
        check_arg(key, js::trim(&js_string(value)), bare)?;
    }
    Ok(())
}

// ─── Hosts ──────────────────────────────────────────────────────────────────

/// `ghRepoHost`: the host a `repo` argument names, or `None` for
/// `owner/name` (gh's own host).
///
/// # Errors
/// A URL or remote the egress policy cannot judge.
pub fn gh_repo_host(repo: &str) -> Result<Option<String>, ToolError> {
    let value = js::trim(repo);
    if names_a_host(value) {
        return match git_remote_target(value) {
            RemoteTarget::Network(t) => Ok(Some(t.host)),
            RemoteTarget::Local | RemoteTarget::Unjudgeable => {
                let shown: String = value.chars().take(120).collect();
                Err(not_executed(format!(
                    "Not a repository the egress policy can judge: {shown}"
                )))
            }
        };
    }
    let parts: Vec<&str> = value.split('/').collect();
    Ok((parts.len() == 3).then(|| parts[0].to_owned()))
}

/// `defaultGhHost`: `GH_HOST`, else the only host gh is logged in to (its
/// `hosts.yml`), else `github.com` — as gh itself picks it.
#[must_use]
pub fn default_gh_host() -> String {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(host) = var("GH_HOST") {
        return host;
    }
    let dir = var("GH_CONFIG_DIR").unwrap_or_else(|| {
        let config = var("XDG_CONFIG_HOME")
            .unwrap_or_else(|| format!("{}/.config", var("HOME").unwrap_or_default()));
        format!("{config}/gh")
    });
    match std::fs::read_to_string(format!("{dir}/hosts.yml")) {
        Ok(text) => {
            let hosts: Vec<&str> = text.split('\n').filter_map(hosts_yml_host).collect();
            if let [only] = hosts[..] {
                return only.to_owned();
            }
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            tracing::debug!(err = %e, "gh hosts.yml unreadable; assuming github.com");
        }
        Err(_) => {}
    }
    "github.com".into()
}

/// `^([^\s#][^:]*):\s*$` on one line of `hosts.yml`.
fn hosts_yml_host(line: &str) -> Option<&str> {
    let first = line.chars().next()?;
    if js::js_space(first) || first == '#' {
        return None;
    }
    let colon = line.find(':')?;
    line[colon + 1..]
        .chars()
        .all(js::js_space)
        .then(|| &line[..colon])
}

// ─── gh ─────────────────────────────────────────────────────────────────────

/// `runGhForCall`: gh for this call's caller — the space's identity in a
/// space, the execution environment's runtime in one, else the host's gh.
fn run_gh(ctx: &ToolContext, args: &[String], accept: &[i32]) -> Result<String, ToolError> {
    if let Some(space) = &ctx.space {
        let Some(Secret(token)) = space.github_token.as_ref().filter(|t| !t.0.is_empty()) else {
            return Err(failed(
                "This space has no GitHub connection. A space owner can add one under the space's settings → GitHub; \
                 the host's GitHub login is never used in a space.",
            ));
        };
        let seed = space.may_write.then_some(token.as_str());
        let home = create_space_tool_home(&space.workspace_id, seed, space.author.as_ref())?;
        let env = with_tool_home(os_env(child_env()), &home);
        // `home` is dropped (removed) when the run is over.
        return spawn_gh(args, accept, hardened(env), Some(token));
    }
    if ctx.in_space || ctx.own_turns_only {
        // A space turn whose space the caller did not resolve: never the host's gh.
        return Err(not_executed("GitHub is unavailable in this space turn"));
    }
    if let Some(environment) = &ctx.environment {
        let home = environment_tool_home(environment)?;
        let mut options = environment_shell_options(environment);
        options.timeout = Some(Duration::from_mins(2));
        options.env = hardened(home.as_ref().map(|h| h.env.clone()).unwrap_or_default());
        if home.is_some() {
            options.unset_env = HOST_IDENTITY_ENV.iter().map(|s| (*s).to_owned()).collect();
        }
        options.extra_read_write = environment
            .roots
            .iter()
            .cloned()
            .chain(home.as_ref().map(|h| h.dir.to_string_lossy().into_owned()))
            .collect();
        let command: Vec<String> = std::iter::once("gh".to_owned())
            .chain(args.iter().cloned())
            .collect();
        let root = environment.roots.first().map_or("", String::as_str);
        let run = exec_in_environment(
            environment,
            "github",
            &runtime_command(&command),
            root,
            options,
            ctx.account_authority,
        )?;
        let code = run.exit_code.unwrap_or(-1);
        if run.killed || (run.exit_code != Some(0) && !accept.contains(&code)) {
            return Err(failed(if run.stderr.is_empty() {
                "GitHub CLI did not complete".to_owned()
            } else {
                run.stderr
            }));
        }
        return Ok(run.stdout);
    }
    spawn_gh(
        args,
        accept,
        hardened(os_env(child_env_keeping(&GH_KEEP_ENV))),
        None,
    )
}

/// `withHardenedGitEnv`: git's program-running settings appended after the
/// `GIT_CONFIG_COUNT` pairs `env` already has, and `GIT_PAGER=cat`.
fn hardened(mut env: Env) -> Env {
    let base = env
        .iter()
        .find(|(k, _)| k == "GIT_CONFIG_COUNT")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut vars = vec![("GIT_PAGER".to_owned(), "cat".to_owned())];
    for (i, (key, value)) in HARDENED_GIT_SETTINGS.iter().enumerate() {
        vars.push((format!("GIT_CONFIG_KEY_{}", base + i), (*key).to_owned()));
        vars.push((
            format!("GIT_CONFIG_VALUE_{}", base + i),
            (*value).to_owned(),
        ));
    }
    vars.push((
        "GIT_CONFIG_COUNT".to_owned(),
        (base + HARDENED_GIT_SETTINGS.len()).to_string(),
    ));
    set_all(&mut env, vars);
    env
}

/// `runGh`: stdout of a `gh` run with exactly `env` (plus `GH_TOKEN` =
/// `token`), or its stderr as the error. Exit codes in `accept` still
/// answer stdout.
fn spawn_gh(
    args: &[String],
    accept: &[i32],
    env: Env,
    token: Option<&str>,
) -> Result<String, ToolError> {
    let mut cmd = Command::new("gh");
    cmd.args(args).env_clear().envs(env).stdin(Stdio::null());
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        cmd.env("GH_TOKEN", token);
    }
    let out = cmd.output().map_err(|e| {
        failed(if e.kind() == std::io::ErrorKind::NotFound {
            "spawn gh ENOENT".into()
        } else {
            format!("spawn gh: {e}")
        })
    })?;
    let code = out.status.code();
    if code == Some(0) || code.is_some_and(|c| accept.contains(&c)) {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = js::trim(&stderr);
    Err(failed(if stderr.is_empty() {
        format!(
            "gh command failed with code {}",
            code.map_or_else(|| "null".into(), |c| c.to_string())
        )
    } else {
        stderr.to_owned()
    }))
}

/// `this.gh`: the trimmed stdout.
fn gh<S: AsRef<str>>(ctx: &ToolContext, args: &[S]) -> Result<String, ToolError> {
    let args: Vec<String> = args.iter().map(|a| a.as_ref().to_owned()).collect();
    run_gh(ctx, &args, &[]).map(|s| js::trim(&s).to_owned())
}

/// `JSON.parse` of gh's output, as JavaScript holds it.
fn parse(text: &str) -> Result<Value, ToolError> {
    if js::trim(text).is_empty() {
        return Err(failed("Unexpected end of JSON input"));
    }
    // ponytail: serde's message, not V8's SyntaxError text; gh prints JSON
    // whenever --json or api is asked for.
    serde_json::from_str(text)
        .map(js::normalize)
        .map_err(|e| failed(format!("gh did not answer JSON: {e}")))
}

/// `v?.[key]` for a parsed JSON value.
fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(key))
}

/// `a ?? b` for an optional JSON value.
fn or(v: Option<&Value>, fallback: Value) -> Value {
    v.filter(|x| !x.is_null()).cloned().unwrap_or(fallback)
}

/// `{ ...pairs }` dropping `undefined` (`None`), as `JSON.stringify` does.
fn object(pairs: Vec<(&str, Option<Value>)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k.to_owned(), v)))
            .collect(),
    )
}

/// `buildContentsEndpoint`: `repos/<owner>/<name>/contents/<path>[?ref=]`.
///
/// # Errors
/// A repo that is not `owner/name`, or a path with an empty, `.` or `..`
/// segment.
pub fn build_contents_endpoint(
    repo: &str,
    path: &str,
    git_ref: Option<&str>,
) -> Result<String, ToolError> {
    assert_repo_ref(repo)?;
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
        return Err(failed(format!("Invalid file path '{path}'")));
    }
    let safe: Vec<String> = segments.iter().map(|s| encode_uri_component(s)).collect();
    let query = git_ref
        .filter(|r| !r.is_empty())
        .map(|r| format!("?ref={}", encode_uri_component(r)))
        .unwrap_or_default();
    Ok(format!("repos/{repo}/contents/{}{query}", safe.join("/")))
}

/// `tailLines`: the last `lines` lines of a log.
#[must_use]
pub fn tail_lines(text: &str, lines: f64) -> Value {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut all: Vec<&str> = text.split('\n').collect();
    if all.last() == Some(&"") {
        all.pop();
    }
    // `lines` is already clamped to 1..=2000 by the caller.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let keep = lines.trunc().max(1.0) as usize;
    let truncated = all.len() > keep;
    let log = if truncated {
        all[all.len() - keep..].join("\n")
    } else {
        all.join("\n")
    };
    json!({ "log": log, "totalLines": all.len(), "truncated": truncated })
}

/// `capText`: at most `max` UTF-16 units, with a note of what was cut.
fn cap_text(text: &str, max: usize) -> (String, bool) {
    let len = js::utf16_len(text);
    if len <= max {
        return (text.to_owned(), false);
    }
    let cut = js::utf16_to_byte(text, max);
    (
        format!(
            "{}\n… [truncated: {} more characters]",
            &text[..cut],
            len - max
        ),
        true,
    )
}

/// `splitList`: `"a, b,,c"` (or an array) → `["a", "b", "c"]`.
fn split_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| js::trim(&js_string(x)).to_owned())
            .filter(|x| !x.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|x| js::trim(x).to_owned())
            .filter(|x| !x.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// `summarizeReviewThreads`: open threads only unless asked.
#[must_use]
pub fn summarize_review_threads(response: &Value, include_resolved: bool) -> Vec<Value> {
    let nodes = get(response, "data")
        .and_then(|d| get(d, "repository"))
        .and_then(|r| get(r, "pullRequest"))
        .and_then(|p| get(p, "reviewThreads"))
        .and_then(|t| get(t, "nodes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    nodes
        .iter()
        .filter(|t| include_resolved || !truthy(get(t, "isResolved")))
        .map(|t| {
            let comments: Vec<Value> = get(t, "comments")
                .and_then(|c| get(c, "nodes"))
                .and_then(Value::as_array)
                .map(|cs| {
                    cs.iter()
                        .map(|c| {
                            object(vec![
                                ("id", Some(or(get(c, "databaseId"), Value::Null))),
                                (
                                    "author",
                                    Some(or(
                                        get(c, "author").and_then(|a| get(a, "login")),
                                        Value::Null,
                                    )),
                                ),
                                ("body", get(c, "body").cloned()),
                                ("createdAt", Some(or(get(c, "createdAt"), Value::Null))),
                                ("url", Some(or(get(c, "url"), Value::Null))),
                            ])
                        })
                        .collect()
                })
                .unwrap_or_default();
            object(vec![
                ("id", get(t, "id").cloned()),
                ("path", Some(or(get(t, "path"), Value::Null))),
                ("line", Some(or(get(t, "line"), Value::Null))),
                ("startLine", Some(or(get(t, "startLine"), Value::Null))),
                ("side", Some(or(get(t, "diffSide"), Value::Null))),
                ("resolved", get(t, "isResolved").cloned()),
                ("outdated", get(t, "isOutdated").cloned()),
                ("comments", Some(Value::Array(comments))),
            ])
        })
        .collect()
}

// ─── The group ──────────────────────────────────────────────────────────────

pub struct Github {
    handlers: Vec<Handler>,
    egress: Option<Arc<dyn EgressJudge>>,
    workspace: Option<WorkspaceConfig>,
}

impl Default for Github {
    fn default() -> Self {
        Self::new()
    }
}

impl Github {
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: handlers(),
            egress: None,
            workspace: None,
        }
    }

    /// The group with an active egress policy.
    #[must_use]
    pub fn with_egress(judge: Arc<dyn EgressJudge>) -> Self {
        Self {
            handlers: handlers(),
            egress: Some(judge),
            workspace: None,
        }
    }

    /// Clones go to the folders of the workspaces that `config` names, as
    /// those of the git tool do.
    #[must_use]
    pub fn in_workspace(mut self, config: WorkspaceConfig) -> Self {
        self.workspace = Some(config);
        self
    }
}

type Param = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    Option<Value>,
);

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let repo = || -> Param { ("repo", "string", "Repository (owner/name)", true, None) };
    let num = |d: &'static str| -> Param { ("number", "number", d, true, None) };
    let h = |name, description, params: &[Param], action, enums: &[(&str, &[&str])]| {
        let mut parameters = parameter_schema(params);
        for (prop, values) in enums {
            if let Some(p) = parameters["properties"][*prop].as_object_mut() {
                p.insert("enum".into(), json!(values));
            }
        }
        Handler {
            name,
            description,
            parameters,
            permission_action: action,
        }
    };
    let state3: &[&str] = &["open", "closed", "all"];
    vec![
        h(
            "repo_list",
            "List your GitHub repositories",
            &[
                ("limit", "number", "Max results", false, Some(json!(30))),
                (
                    "visibility",
                    "string",
                    "Filter by visibility",
                    false,
                    Some(json!("all")),
                ),
            ],
            "read",
            &[("visibility", &["public", "private", "all"])],
        ),
        h(
            "repo_view",
            "View repository details",
            &[repo()],
            "read",
            &[],
        ),
        h(
            "get_file",
            "Read a file's contents from a GitHub repo at an optional ref (branch, tag, or commit SHA). Use this to review files like DESIGN.md or src/index.ts without cloning.",
            &[
                repo(),
                (
                    "path",
                    "string",
                    "File path within the repo, e.g. DESIGN.md or src/core/index.ts",
                    true,
                    None,
                ),
                (
                    "ref",
                    "string",
                    "Branch, tag, or commit SHA. Defaults to the repo default branch.",
                    false,
                    None,
                ),
            ],
            "read",
            &[],
        ),
        h(
            "repo_create",
            "Create a new GitHub repository",
            &[
                ("name", "string", "Repository name", true, None),
                (
                    "description",
                    "string",
                    "Repository description",
                    false,
                    None,
                ),
                (
                    "private",
                    "boolean",
                    "Make private",
                    false,
                    Some(json!(false)),
                ),
            ],
            "write",
            &[],
        ),
        h(
            "repo_clone",
            "Clone a GitHub repository",
            &[
                (
                    "repo",
                    "string",
                    "Repository (owner/name or URL)",
                    true,
                    None,
                ),
                ("path", "string", "Local destination path", false, None),
            ],
            "write",
            &[],
        ),
        h(
            "repo_fork",
            "Fork a GitHub repository",
            &[
                (
                    "repo",
                    "string",
                    "Repository to fork (owner/name)",
                    true,
                    None,
                ),
                ("org", "string", "Organization to fork into", false, None),
            ],
            "write",
            &[],
        ),
        h(
            "issue_list",
            "List GitHub issues",
            &[
                repo(),
                ("state", "string", "Issue state", false, Some(json!("open"))),
                ("labels", "string", "Comma-separated labels", false, None),
                ("assignee", "string", "Filter by assignee", false, None),
                ("limit", "number", "Max results", false, Some(json!(30))),
            ],
            "read",
            &[("state", state3)],
        ),
        h(
            "issue_view",
            "View issue details",
            &[repo(), num("Issue number")],
            "read",
            &[],
        ),
        h(
            "issue_create",
            "Create a GitHub issue",
            &[
                repo(),
                ("title", "string", "Issue title", true, None),
                ("body", "string", "Issue body", false, None),
                ("labels", "string", "Comma-separated labels", false, None),
                (
                    "assignees",
                    "string",
                    "Comma-separated assignees",
                    false,
                    None,
                ),
            ],
            "write",
            &[],
        ),
        h(
            "issue_comment",
            "Comment on a GitHub issue",
            &[
                repo(),
                num("Issue number"),
                ("body", "string", "Comment body", true, None),
            ],
            "write",
            &[],
        ),
        h(
            "issue_close",
            "Close a GitHub issue",
            &[
                repo(),
                num("Issue number"),
                ("reason", "string", "Close reason", false, None),
            ],
            "manage",
            &[("reason", &["completed", "not planned"])],
        ),
        h(
            "pr_list",
            "List pull requests",
            &[
                repo(),
                ("state", "string", "PR state", false, Some(json!("open"))),
                ("base", "string", "Base branch filter", false, None),
                ("head", "string", "Head branch filter", false, None),
                ("limit", "number", "Max results", false, Some(json!(30))),
            ],
            "read",
            &[("state", &["open", "closed", "merged", "all"])],
        ),
        h(
            "pr_view",
            "View pull request details",
            &[repo(), num("PR number")],
            "read",
            &[],
        ),
        h(
            "pr_create",
            "Create a pull request",
            &[
                repo(),
                ("title", "string", "PR title", true, None),
                ("body", "string", "PR description", false, None),
                ("base", "string", "Base branch", false, None),
                ("head", "string", "Head branch", false, None),
                (
                    "draft",
                    "boolean",
                    "Create as draft",
                    false,
                    Some(json!(false)),
                ),
            ],
            "write",
            &[],
        ),
        h(
            "pr_review",
            "Review a pull request",
            &[
                repo(),
                num("PR number"),
                ("event", "string", "Review type", true, None),
                ("body", "string", "Review comment", false, None),
            ],
            "write",
            &[("event", &["approve", "request-changes", "comment"])],
        ),
        h(
            "pr_merge",
            "Merge a pull request",
            &[
                repo(),
                num("PR number"),
                (
                    "method",
                    "string",
                    "Merge method",
                    false,
                    Some(json!("merge")),
                ),
            ],
            "manage",
            &[("method", &["merge", "squash", "rebase"])],
        ),
        h(
            "pr_comment",
            "Comment on a pull request",
            &[
                repo(),
                num("PR number"),
                ("body", "string", "Comment body", true, None),
            ],
            "write",
            &[],
        ),
        h(
            "pr_diff",
            "Read a pull request's diff (unified), or only the list of changed files. Capped at 200k characters — ask for files_only first on a large PR, then get_file for the ones that matter.",
            &[
                repo(),
                num("PR number"),
                (
                    "files_only",
                    "boolean",
                    "Only list changed file paths",
                    false,
                    Some(json!(false)),
                ),
            ],
            "read",
            &[],
        ),
        h(
            "pr_review_threads",
            "List the review threads on a pull request — each with its file, line, resolved state and the comments in it. Open threads only unless include_resolved is set. This is what a reviewer is waiting on; answer or fix each, then pr_resolve_thread.",
            &[
                repo(),
                num("PR number"),
                (
                    "include_resolved",
                    "boolean",
                    "Also return resolved threads",
                    false,
                    Some(json!(false)),
                ),
            ],
            "read",
            &[],
        ),
        h(
            "pr_review_comment",
            "Leave a line-level review comment on a pull request, or reply inside an existing thread (reply_to = a comment id from pr_review_threads). A new comment needs path and line; it lands on the PR's current head commit.",
            &[
                repo(),
                num("PR number"),
                ("body", "string", "Comment body", true, None),
                (
                    "path",
                    "string",
                    "File path in the diff (new comment)",
                    false,
                    None,
                ),
                (
                    "line",
                    "number",
                    "Line number in the file (new comment)",
                    false,
                    None,
                ),
                (
                    "side",
                    "string",
                    "Which side of the diff the line is on",
                    false,
                    Some(json!("RIGHT")),
                ),
                (
                    "reply_to",
                    "number",
                    "Id of the review comment to reply to (from pr_review_threads)",
                    false,
                    None,
                ),
            ],
            "write",
            &[("side", &["RIGHT", "LEFT"])],
        ),
        h(
            "pr_resolve_thread",
            "Resolve (or reopen) a review thread once it has been addressed. thread_id comes from pr_review_threads.",
            &[
                (
                    "thread_id",
                    "string",
                    "Review thread id (from pr_review_threads)",
                    true,
                    None,
                ),
                (
                    "resolve",
                    "boolean",
                    "true to resolve, false to reopen",
                    false,
                    Some(json!(true)),
                ),
            ],
            "write",
            &[],
        ),
        h(
            "pr_checks",
            "The checks on a pull request's head commit — name, state (pass/fail/pending), workflow and a link. Works while checks are still running.",
            &[repo(), num("PR number")],
            "read",
            &[],
        ),
        h(
            "job_log",
            "The log of a workflow run or one of its jobs — the LAST lines, where the failure is. Give job_id for one job (from run_view), or run_id for the failed steps of a whole run.",
            &[
                repo(),
                ("run_id", "string", "Workflow run id", false, None),
                ("job_id", "string", "Job id within a run", false, None),
                (
                    "failed_only",
                    "boolean",
                    "Only failed steps (default true for a run, false for a job)",
                    false,
                    None,
                ),
                (
                    "lines",
                    "number",
                    "How many trailing lines to return (default 200, max 2000)",
                    false,
                    None,
                ),
            ],
            "read",
            &[],
        ),
        h(
            "label_list",
            "List the labels a repository defines",
            &[repo()],
            "read",
            &[],
        ),
        h(
            "set_labels",
            "Add and/or remove labels on an issue or pull request",
            &[
                repo(),
                num("Issue or PR number"),
                (
                    "kind",
                    "string",
                    "What the number refers to",
                    false,
                    Some(json!("issue")),
                ),
                (
                    "add",
                    "string",
                    "Comma-separated labels to add",
                    false,
                    None,
                ),
                (
                    "remove",
                    "string",
                    "Comma-separated labels to remove",
                    false,
                    None,
                ),
            ],
            "write",
            &[("kind", &["issue", "pr"])],
        ),
        h(
            "milestone_list",
            "List a repository's milestones",
            &[
                repo(),
                (
                    "state",
                    "string",
                    "Milestone state",
                    false,
                    Some(json!("open")),
                ),
            ],
            "read",
            &[("state", state3)],
        ),
        h(
            "set_milestone",
            "Put an issue or pull request on a milestone (by title), or take it off one",
            &[
                repo(),
                num("Issue or PR number"),
                (
                    "kind",
                    "string",
                    "What the number refers to",
                    false,
                    Some(json!("issue")),
                ),
                (
                    "milestone",
                    "string",
                    "Milestone title; empty string removes the milestone",
                    false,
                    None,
                ),
            ],
            "write",
            &[("kind", &["issue", "pr"])],
        ),
        h(
            "release_list",
            "List releases",
            &[
                repo(),
                ("limit", "number", "Max results", false, Some(json!(10))),
            ],
            "read",
            &[],
        ),
        h(
            "release_create",
            "Create a release",
            &[
                repo(),
                ("tag", "string", "Tag name", true, None),
                ("title", "string", "Release title", false, None),
                ("notes", "string", "Release notes", false, None),
                (
                    "draft",
                    "boolean",
                    "Create as draft",
                    false,
                    Some(json!(false)),
                ),
                (
                    "prerelease",
                    "boolean",
                    "Mark as prerelease",
                    false,
                    Some(json!(false)),
                ),
            ],
            "write",
            &[],
        ),
        h("workflow_list", "List workflows", &[repo()], "read", &[]),
        h(
            "run_list",
            "List workflow runs",
            &[
                repo(),
                ("workflow", "string", "Workflow name or ID", false, None),
                ("limit", "number", "Max results", false, Some(json!(10))),
            ],
            "read",
            &[],
        ),
        h(
            "run_view",
            "View workflow run details",
            &[repo(), ("run_id", "string", "Run ID", true, None)],
            "read",
            &[],
        ),
        h(
            "workflow_run",
            "Trigger a workflow",
            &[
                repo(),
                (
                    "workflow",
                    "string",
                    "Workflow name or filename",
                    true,
                    None,
                ),
                (
                    "ref",
                    "string",
                    "Branch or tag ref",
                    false,
                    Some(json!("main")),
                ),
            ],
            "manage",
            &[],
        ),
    ]
}

impl ToolGroup for Github {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        // The wrapper every handler is registered with: argument rules, then
        // the host a `repo` names, judged before gh says anything to it.
        validate_gh_args(name, args)?;
        let call = Call {
            args,
            ctx,
            egress: self.egress.as_deref(),
            workspace: self.workspace.as_ref(),
        };
        // Without a string `repo` (repo_list, repo_create, pr_resolve_thread)
        // gh still calls its default host, so that host is judged. Node only
        // judges a string `repo` — a recorded security deviation.
        if let Some(judge) = call.egress {
            let repo = args.get("repo").and_then(Value::as_str).unwrap_or("");
            call.judge_repo_host(judge, repo)?;
        }
        call.dispatch(name)
    }
}

struct Call<'a> {
    args: &'a Map<String, Value>,
    ctx: &'a ToolContext,
    egress: Option<&'a dyn EgressJudge>,
    workspace: Option<&'a WorkspaceConfig>,
}

impl Call<'_> {
    /// `String(args[key])`: a required argument as gh receives it.
    fn s(&self, key: &str) -> String {
        self.args
            .get(key)
            .map_or_else(|| "undefined".into(), js_string)
    }

    /// `args[key]` when truthy, as a string.
    fn opt(&self, key: &str) -> Option<String> {
        truthy(self.args.get(key)).then(|| js_string(&self.args[key]))
    }

    fn truthy(&self, key: &str) -> bool {
        truthy(self.args.get(key))
    }

    /// `String(args[key] || fallback)`.
    fn or_default(&self, key: &str, fallback: &str) -> String {
        self.opt(key).unwrap_or_else(|| fallback.to_owned())
    }

    fn number(&self, key: &str, what: &str) -> Result<String, ToolError> {
        assert_number(self.args.get(key), what)
    }

    /// Where a clone of `repo` is made and the folders it may go to, by the
    /// rules of the git tool; `None` where gh runs behind an execution
    /// environment's own boundary, or without a workspace.
    fn clone_place(&self, repo: &str) -> Result<Option<(WorkspaceFs, Staged)>, ToolError> {
        if self.workspace.is_none() && self.ctx.environment.is_none() {
            return Ok(None);
        }
        let Some(fs) = run_files(self.workspace, self.ctx)? else {
            return Ok(None);
        };
        let cwd = run_directory(self.workspace, None, self.ctx)?;
        // gh names the folder after the repository.
        let name = repo.trim_end_matches('/').rsplit(['/', ':']).next();
        let name = name.map(|n| n.strip_suffix(".git").unwrap_or(n).to_owned());
        let path = self.opt("path").or(name).unwrap_or_default();
        let target = clone_target(&fs, cwd.as_deref(), &path)?;
        let data_root = self.workspace.map(|w| w.root_path.as_str());
        let staged = Staged::new(&fs, data_root, &target).map_err(failed)?;
        Ok(Some((fs, staged)))
    }

    /// `judgeGhRepoHost`, by name (the judge owns address resolution).
    fn judge_repo_host(&self, judge: &dyn EgressJudge, repo: &str) -> Result<(), ToolError> {
        let host = gh_repo_host(repo)?.unwrap_or_else(|| {
            // A space's run has its own tool home: no GH_HOST, the space's token is github.com's.
            if self.ctx.space.is_some() {
                "github.com".into()
            } else {
                default_gh_host()
            }
        });
        let target = EgressTarget {
            host,
            port: 443,
            scheme: "https",
        };
        match judge.refuses(self.ctx, &target) {
            Some(d) => Err(egress_denied(
                judge,
                self.ctx,
                ID,
                &d.host,
                target.port,
                target.scheme,
                &d.rule,
            )),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per handler, as Node's registry
    fn dispatch(&self, name: &str) -> Result<Value, ToolError> {
        let repo = self.s("repo");
        let output = |args: Vec<String>| -> Result<Value, ToolError> {
            Ok(json!({ "output": gh(self.ctx, &args)? }))
        };
        let json_of =
            |args: Vec<String>| -> Result<Value, ToolError> { parse(&gh(self.ctx, &args)?) };
        let push_opt = |v: &mut Vec<String>, flag: &str, key: &str| {
            if let Some(x) = self.opt(key) {
                v.push(flag.into());
                v.push(x);
            }
        };
        let push_flag = |v: &mut Vec<String>, flag: &str, key: &str| {
            if self.truthy(key) {
                v.push(flag.into());
            }
        };
        let sv = |a: &[&str]| -> Vec<String> { a.iter().map(|x| (*x).to_owned()).collect() };
        match name {
            "repo_list" => {
                let mut a = sv(&["repo", "list", "--json", "name,owner,description,visibility,updatedAt,url", "--limit"]);
                a.push(self.or_default("limit", "30"));
                let vis = self.args.get("visibility");
                if vis.is_some_and(|v| !matches!(v.as_str(), Some("public" | "private" | "all"))) {
                    return Err(not_executed("visibility must be public, private or all"));
                }
                if let Some(v) = self.opt("visibility").filter(|v| v != "all") {
                    a.push(format!("--{v}"));
                }
                json_of(a)
            }
            "repo_view" => json_of(vec![
                "repo".into(),
                "view".into(),
                repo,
                "--json".into(),
                "name,owner,description,url,defaultBranchRef,stargazerCount,forkCount,issues,pullRequests".into(),
            ]),
            "get_file" => self.get_file(&repo),
            "repo_create" => {
                let mut a = vec!["repo".into(), "create".into(), self.s("name"), "--confirm".into()];
                push_opt(&mut a, "--description", "description");
                a.push(if self.truthy("private") { "--private" } else { "--public" }.into());
                output(a)
            }
            "repo_clone" => {
                let place = self.clone_place(&repo)?;
                if let Some(judge) = self.egress {
                    let urls = clone_urls(self.ctx, &repo)?;
                    enforce_git_remotes(judge, self.ctx, ID, &urls)?;
                }
                if let Some((fs, staged)) = place {
                    let made = staged.path();
                    let run = gh(
                        self.ctx,
                        &["repo", "clone", &repo, &made, "--", "--no-checkout", "--quiet"],
                    );
                    let out = run.map_err(|e| match e {
                        ToolError::Failed(m) => failed(staged.shown(&m)),
                        ToolError::NotExecuted(m) => not_executed(m),
                    })?;
                    let out = staged.shown(&out);
                    place_clone(self.ctx, &fs, staged, self.egress)?;
                    return Ok(json!({ "output": out }));
                }
                let mut a = vec!["repo".into(), "clone".into(), repo];
                if let Some(p) = self.opt("path") {
                    a.push(p);
                }
                output(a)
            }
            "repo_fork" => {
                let mut a = vec!["repo".into(), "fork".into(), repo, "--clone=false".into()];
                push_opt(&mut a, "--org", "org");
                output(a)
            }
            "issue_list" => {
                let mut a = vec!["issue".into(), "list".into(), "-R".into(), repo, "--json".into(),
                    "number,title,state,author,labels,assignees,createdAt,updatedAt".into()];
                push_opt(&mut a, "--state", "state");
                push_opt(&mut a, "--label", "labels");
                push_opt(&mut a, "--assignee", "assignee");
                a.push("--limit".into());
                a.push(self.or_default("limit", "30"));
                json_of(a)
            }
            "issue_view" => json_of(vec![
                "issue".into(), "view".into(), self.number("number", "number")?, "-R".into(), repo, "--json".into(),
                "number,title,state,body,author,labels,assignees,comments,createdAt,updatedAt".into(),
            ]),
            "issue_create" => {
                let mut a = vec!["issue".into(), "create".into(), "-R".into(), repo, "--title".into(), self.s("title")];
                push_opt(&mut a, "--body", "body");
                push_opt(&mut a, "--label", "labels");
                push_opt(&mut a, "--assignee", "assignees");
                output(a)
            }
            "issue_comment" | "pr_comment" => {
                let kind = if name == "pr_comment" { "pr" } else { "issue" };
                output(vec![kind.into(), "comment".into(), self.number("number", "number")?, "-R".into(), repo,
                    "--body".into(), self.s("body")])
            }
            "issue_close" => {
                let mut a = vec!["issue".into(), "close".into(), self.number("number", "number")?, "-R".into(), repo];
                push_opt(&mut a, "--reason", "reason");
                output(a)
            }
            "pr_list" => {
                let mut a = vec!["pr".into(), "list".into(), "-R".into(), repo, "--json".into(),
                    "number,title,state,author,baseRefName,headRefName,createdAt,updatedAt,mergeable".into()];
                push_opt(&mut a, "--state", "state");
                push_opt(&mut a, "--base", "base");
                push_opt(&mut a, "--head", "head");
                a.push("--limit".into());
                a.push(self.or_default("limit", "30"));
                json_of(a)
            }
            "pr_view" => json_of(vec![
                "pr".into(), "view".into(), self.number("number", "number")?, "-R".into(), repo, "--json".into(),
                "number,title,state,body,author,baseRefName,headRefName,reviews,comments,commits,files,additions,deletions,createdAt,updatedAt,mergeable,mergeStateStatus".into(),
            ]),
            "pr_create" => {
                let mut a = vec!["pr".into(), "create".into(), "-R".into(), repo, "--title".into(), self.s("title")];
                push_opt(&mut a, "--body", "body");
                push_opt(&mut a, "--base", "base");
                push_opt(&mut a, "--head", "head");
                push_flag(&mut a, "--draft", "draft");
                output(a)
            }
            "pr_review" => {
                let mut a = vec!["pr".into(), "review".into(), self.number("number", "number")?, "-R".into(), repo,
                    format!("--{}", self.s("event"))];
                push_opt(&mut a, "--body", "body");
                output(a)
            }
            "pr_merge" => output(vec!["pr".into(), "merge".into(), self.number("number", "number")?, "-R".into(), repo,
                format!("--{}", self.or_default("method", "merge"))]),
            "pr_diff" => {
                let mut a = vec!["pr".into(), "diff".into(), self.number("number", "PR number")?, "-R".into(), repo];
                let files_only = self.truthy("files_only");
                if files_only {
                    a.push("--name-only".into());
                }
                let out = gh(self.ctx, &a)?;
                if files_only {
                    let files: Vec<&str> = out.split('\n').filter(|l| !l.is_empty()).collect();
                    return Ok(json!({ "files": files }));
                }
                let (diff, truncated) = cap_text(&out, DIFF_MAX_CHARS);
                Ok(json!({ "diff": diff, "truncated": truncated }))
            }
            "pr_review_threads" => {
                assert_repo_ref(&repo)?;
                let (owner, rname) = repo.split_once('/').unwrap_or_default();
                let number = self.number("number", "PR number")?;
                let raw = gh(self.ctx, &[
                    "api".into(), "graphql".into(), "-f".into(), format!("query={REVIEW_THREADS_QUERY}"),
                    "-F".into(), format!("owner={owner}"), "-F".into(), format!("name={rname}"),
                    "-F".into(), format!("number={number}"),
                ])?;
                let threads = summarize_review_threads(&parse(&raw)?, self.truthy("include_resolved"));
                Ok(json!({ "count": threads.len(), "threads": threads }))
            }
            "pr_review_comment" => self.pr_review_comment(&repo),
            "pr_resolve_thread" => {
                let id = self.args.get("thread_id").filter(|v| !v.is_null()).map(js_string).unwrap_or_default();
                let thread_id = js::trim(&id);
                if !thread_id_ok(thread_id) {
                    return Err(failed("Invalid thread_id"));
                }
                let resolve = self.args.get("resolve") != Some(&Value::Bool(false));
                let (key, mutation) = if resolve {
                    ("resolveReviewThread", "mutation($id: ID!) { resolveReviewThread(input: { threadId: $id }) { thread { id isResolved } } }")
                } else {
                    ("unresolveReviewThread", "mutation($id: ID!) { unresolveReviewThread(input: { threadId: $id }) { thread { id isResolved } } }")
                };
                let data = parse(&gh(self.ctx, &["api".into(), "graphql".into(), "-f".into(), format!("query={mutation}"),
                    "-F".into(), format!("id={thread_id}")])?)?;
                let resolved = get(&data, "data").and_then(|d| get(d, key)).and_then(|t| get(t, "thread"))
                    .and_then(|t| get(t, "isResolved"));
                Ok(json!({ "threadId": thread_id, "resolved": or(resolved, Value::Bool(resolve)) }))
            }
            "pr_checks" => {
                // Exit 8 = checks pending, 1 = a check failed; both still print the JSON.
                let raw = run_gh(self.ctx, &[
                    "pr".into(), "checks".into(), self.number("number", "PR number")?, "-R".into(), repo,
                    "--json".into(), "name,state,bucket,workflow,link,description,startedAt,completedAt".into(),
                ], &[1, 8])?;
                let trimmed = js::trim(&raw);
                let checks = parse(if trimmed.is_empty() { "[]" } else { trimmed })?;
                let mut counts = Map::new();
                let mut tally = |bucket: String| {
                    let n = counts.get(&bucket).and_then(Value::as_u64).unwrap_or(0);
                    counts.insert(bucket, json!(n + 1));
                };
                // Node's `for (const c of checks)`: arrays and strings iterate,
                // anything else throws, and so does a null entry's `.bucket`.
                match &checks {
                    Value::Array(list) => {
                        for c in list {
                            if c.is_null() {
                                return Err(failed("Cannot read properties of null (reading 'bucket')"));
                            }
                            tally(get(c, "bucket").filter(|b| !b.is_null()).map_or_else(|| "unknown".into(), js_string));
                        }
                    }
                    Value::String(s) => s.chars().for_each(|_| tally("unknown".into())),
                    _ => return Err(failed("checks is not iterable")),
                }
                Ok(json!({ "counts": js::normalize(Value::Object(counts)), "checks": checks }))
            }
            "job_log" => {
                let requested = match self.args.get("lines") {
                    Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                    Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
                    _ => f64::NAN,
                };
                let requested = if requested.is_nan() || requested == 0.0 { LOG_DEFAULT_LINES } else { requested };
                let lines = requested.trunc().clamp(1.0, LOG_MAX_LINES);
                let mut a = sv(&["run", "view"]);
                let failed_only = if self.truthy("job_id") {
                    a.push("--job".into());
                    a.push(self.number("job_id", "job id")?);
                    self.args.get("failed_only") == Some(&Value::Bool(true))
                } else if self.truthy("run_id") {
                    a.push(self.number("run_id", "run id")?);
                    self.args.get("failed_only") != Some(&Value::Bool(false))
                } else {
                    return Err(failed("Give run_id or job_id"));
                };
                a.extend(["-R".into(), repo, if failed_only { "--log-failed" } else { "--log" }.into()]);
                let mut out = Map::new();
                out.insert("failedOnly".into(), Value::Bool(failed_only));
                if let Value::Object(tail) = tail_lines(&gh(self.ctx, &a)?, lines) {
                    out.extend(tail);
                }
                Ok(Value::Object(out))
            }
            "label_list" => json_of(vec!["label".into(), "list".into(), "-R".into(), repo, "--json".into(),
                "name,color,description".into(), "--limit".into(), "100".into()]),
            "set_labels" => {
                let add = split_list(self.args.get("add"));
                let remove = split_list(self.args.get("remove"));
                if add.is_empty() && remove.is_empty() {
                    return Err(failed("Nothing to change — give add and/or remove"));
                }
                let mut a = vec![self.kind(), "edit".into(), self.number("number", "number")?, "-R".into(), repo];
                for l in &add {
                    a.extend(["--add-label".into(), l.clone()]);
                }
                for l in &remove {
                    a.extend(["--remove-label".into(), l.clone()]);
                }
                Ok(json!({ "output": gh(self.ctx, &a)?, "added": add, "removed": remove }))
            }
            "milestone_list" => {
                assert_repo_ref(&repo)?;
                let state = self.s("state");
                let state = if ["open", "closed", "all"].contains(&state.as_str()) { state } else { "open".into() };
                let raw = parse(&gh(self.ctx, &["api".into(), format!("repos/{repo}/milestones?state={state}&per_page=100")])?)?;
                let list: Vec<Value> = raw.as_array().into_iter().flatten().map(|m| object(vec![
                    ("number", get(m, "number").cloned()),
                    ("title", get(m, "title").cloned()),
                    ("state", get(m, "state").cloned()),
                    ("description", Some(or(get(m, "description"), Value::Null))),
                    ("dueOn", Some(or(get(m, "due_on"), Value::Null))),
                    ("openIssues", Some(or(get(m, "open_issues"), json!(0)))),
                    ("closedIssues", Some(or(get(m, "closed_issues"), json!(0)))),
                ])).collect();
                Ok(Value::Array(list))
            }
            "set_milestone" => {
                let title = self.args.get("milestone").filter(|v| !v.is_null()).map(js_string).unwrap_or_default();
                let title = js::trim(&title).to_owned();
                let mut a = vec![self.kind(), "edit".into(), self.number("number", "number")?, "-R".into(), repo];
                if title.is_empty() {
                    a.push("--remove-milestone".into());
                } else {
                    a.extend(["--milestone".into(), title.clone()]);
                }
                let milestone = if title.is_empty() { Value::Null } else { Value::String(title) };
                Ok(json!({ "output": gh(self.ctx, &a)?, "milestone": milestone }))
            }
            "release_list" => json_of(vec!["release".into(), "list".into(), "-R".into(), repo, "--json".into(),
                "tagName,name,isDraft,isPrerelease,publishedAt".into(), "--limit".into(), self.or_default("limit", "10")]),
            "release_create" => {
                let mut a = vec!["release".into(), "create".into(), self.s("tag"), "-R".into(), repo];
                push_opt(&mut a, "--title", "title");
                push_opt(&mut a, "--notes", "notes");
                push_flag(&mut a, "--draft", "draft");
                push_flag(&mut a, "--prerelease", "prerelease");
                output(a)
            }
            "workflow_list" => json_of(vec!["workflow".into(), "list".into(), "-R".into(), repo, "--json".into(), "id,name,state".into()]),
            "run_list" => {
                let mut a = vec!["run".into(), "list".into(), "-R".into(), repo, "--json".into(),
                    "databaseId,workflowName,status,conclusion,headBranch,event,createdAt".into()];
                push_opt(&mut a, "--workflow", "workflow");
                a.push("--limit".into());
                a.push(self.or_default("limit", "10"));
                json_of(a)
            }
            "run_view" => json_of(vec!["run".into(), "view".into(), self.number("run_id", "run id")?, "-R".into(), repo,
                "--json".into(), "databaseId,workflowName,status,conclusion,headBranch,event,jobs,createdAt,updatedAt".into()]),
            "workflow_run" => output(vec!["workflow".into(), "run".into(), self.s("workflow"), "-R".into(), repo,
                "--ref".into(), self.or_default("ref", "main")]),
            _ => Err(failed(format!("unknown github handler {name}"))),
        }
    }

    /// `args.kind === 'pr' ? 'pr' : 'issue'`.
    fn kind(&self) -> String {
        if self.args.get("kind").and_then(Value::as_str) == Some("pr") {
            "pr"
        } else {
            "issue"
        }
        .into()
    }

    fn get_file(&self, repo: &str) -> Result<Value, ToolError> {
        let path = self.s("path");
        let raw_path = path.trim_start_matches('/');
        let git_ref = self.args.get("ref").filter(|v| !v.is_null());
        let ref_text = git_ref.filter(|v| truthy(Some(v))).map(js_string);
        let endpoint = build_contents_endpoint(repo, &path, ref_text.as_deref())?;
        let data = parse(&gh(self.ctx, &["api", endpoint.as_str()])?)?;
        if let Some(kind) = get(&data, "type").filter(|t| truthy(Some(t))) {
            let kind = js_string(kind);
            if kind != "file" {
                return Err(failed(format!("'{raw_path}' is a {kind}, not a file")));
            }
        }
        let content = match (get(&data, "content"), get(&data, "encoding")) {
            (Some(c), Some(Value::String(e))) if truthy(Some(c)) && e == "base64" => {
                String::from_utf8_lossy(&decode_base64(&js_string(c))).into_owned()
            }
            _ if truthy(get(&data, "download_url")) => {
                // Files over ~1MB omit inline content: the same relative
                // contents endpoint, asked for the raw blob — never the
                // absolute download_url, a host the response names.
                gh(
                    self.ctx,
                    &[
                        "api",
                        "-H",
                        "Accept: application/vnd.github.raw",
                        endpoint.as_str(),
                    ],
                )?
            }
            _ => {
                return Err(failed(format!(
                    "No readable content returned for '{raw_path}'"
                )));
            }
        };
        let size = or(get(&data, "size"), json!(js::utf16_len(&content)));
        Ok(json!({
            "repo": repo,
            "path": raw_path,
            "ref": git_ref.cloned().unwrap_or(Value::Null),
            "size": size,
            "content": content,
        }))
    }

    fn pr_review_comment(&self, repo: &str) -> Result<Value, ToolError> {
        assert_repo_ref(repo)?;
        let number = self.number("number", "PR number")?;
        let body = self
            .args
            .get("body")
            .filter(|v| !v.is_null())
            .map(js_string)
            .unwrap_or_default();
        if js::trim(&body).is_empty() {
            return Err(failed("Comment body is empty"));
        }
        let created = |raw: &str, flag: &str| -> Result<Value, ToolError> {
            let c = parse(raw)?;
            let mut out = Map::new();
            out.insert(flag.into(), Value::Bool(true));
            out.insert("id".into(), or(get(&c, "id"), Value::Null));
            out.insert("url".into(), or(get(&c, "html_url"), Value::Null));
            Ok(Value::Object(out))
        };
        if self
            .args
            .get("reply_to")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let reply_to = self.number("reply_to", "reply_to comment id")?;
            let raw = gh(
                self.ctx,
                &[
                    "api".into(),
                    format!("repos/{repo}/pulls/{number}/comments/{reply_to}/replies"),
                    "-f".into(),
                    format!("body={body}"),
                ],
            )?;
            return created(&raw, "replied");
        }
        let path = self
            .args
            .get("path")
            .filter(|v| !v.is_null())
            .map(js_string)
            .unwrap_or_default();
        let path = path.trim_start_matches('/');
        if path.is_empty() {
            return Err(failed(
                "A new review comment needs a path (or reply_to to answer a thread)",
            ));
        }
        let line = self.number("line", "line")?;
        let head = parse(&gh(
            self.ctx,
            &[
                "pr",
                "view",
                number.as_str(),
                "-R",
                repo,
                "--json",
                "headRefOid",
            ],
        )?)?;
        let Some(head_oid) = get(&head, "headRefOid")
            .filter(|h| truthy(Some(h)))
            .map(js_string)
        else {
            return Err(failed("Could not resolve the PR head commit"));
        };
        let side = if self.args.get("side").and_then(Value::as_str) == Some("LEFT") {
            "LEFT"
        } else {
            "RIGHT"
        };
        let raw = gh(
            self.ctx,
            &[
                "api".into(),
                format!("repos/{repo}/pulls/{number}/comments"),
                "-f".into(),
                format!("body={body}"),
                "-f".into(),
                format!("path={path}"),
                "-F".into(),
                format!("line={line}"),
                "-f".into(),
                format!("side={side}"),
                "-f".into(),
                format!("commit_id={head_oid}"),
            ],
        )?;
        created(&raw, "created")
    }
}

/// `ghCloneUrls`: the URLs `gh repo clone` will fetch — the repository's URL
/// over the protocol gh is configured to use for its host, and a fork's
/// parent, which gh adds as `upstream`.
fn clone_urls(ctx: &ToolContext, repo: &str) -> Result<Vec<String>, ToolError> {
    let view = parse(&gh(
        ctx,
        &["repo", "view", repo, "--json", "url,sshUrl,parent"],
    )?)?;
    let url = get(&view, "url").map_or_else(|| "undefined".into(), js_string);
    let parsed = url::Url::parse(&url).map_err(|_| failed("Invalid URL"))?;
    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        (None, _) => String::new(),
    };
    // A failing `gh config get` means "not configured": https.
    let protocol =
        gh(ctx, &["config", "get", "git_protocol", "-h", host.as_str()]).unwrap_or_default();
    let ssh = protocol == "ssh";
    let mut urls = vec![if ssh {
        get(&view, "sshUrl").map_or_else(|| "undefined".into(), js_string)
    } else {
        format!("{url}.git")
    }];
    let parent = get(&view, "parent");
    let owner = parent
        .and_then(|p| get(p, "owner"))
        .and_then(|o| get(o, "login"))
        .filter(|v| truthy(Some(v)));
    let name = parent
        .and_then(|p| get(p, "name"))
        .filter(|v| truthy(Some(v)));
    if let (Some(owner), Some(name)) = (owner, name) {
        let (owner, name) = (js_string(owner), js_string(name));
        urls.push(if ssh {
            format!("git@{host}:{owner}/{name}.git")
        } else {
            format!("https://{host}/{owner}/{name}.git")
        });
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contents_endpoint_encodes_and_refuses_escapes() {
        assert_eq!(
            build_contents_endpoint("o/r", "/docs/a b#.md", Some("feat/x")).unwrap(),
            "repos/o/r/contents/docs/a%20b%23.md?ref=feat%2Fx"
        );
        for path in ["a/../b", "a//b", "./a", "a/"] {
            assert!(
                build_contents_endpoint("o/r", path, None).is_err(),
                "{path}"
            );
        }
        assert!(build_contents_endpoint("o/r/x", "a", None).is_err());
    }

    #[test]
    fn numbers_are_whole_positive_safe_integers() {
        let n = |v: Value| assert_number(Some(&v), "number");
        assert_eq!(n(json!(7)).unwrap(), "7");
        assert_eq!(n(json!(" 007 ")).unwrap(), "7");
        assert_eq!(
            n(json!(9_007_199_254_740_991_u64)).unwrap(),
            "9007199254740991"
        );
        for bad in [
            json!(0),
            json!(3.5),
            json!("7; rm"),
            json!("9007199254740992"),
            json!(-1),
        ] {
            assert!(n(bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(
            assert_number(None, "line").unwrap_err().message(),
            "Invalid line 'undefined' — expected a positive integer"
        );
    }

    #[test]
    fn base64_is_decoded_leniently_as_node_does() {
        assert_eq!(decode_base64("aGVs\nbG8=\n"), b"hello");
        assert_eq!(decode_base64("aGVsbG8"), b"hello");
        assert_eq!(decode_base64("_-8="), [0xff, 0xef]);
    }

    #[test]
    fn hosts_yml_lines() {
        assert_eq!(hosts_yml_host("github.com:"), Some("github.com"));
        assert_eq!(hosts_yml_host("ghe.example:  "), Some("ghe.example"));
        assert_eq!(hosts_yml_host("    user: me"), None);
        assert_eq!(hosts_yml_host("# c:"), None);
        assert_eq!(hosts_yml_host("a: b"), None);
    }

    #[test]
    fn tail_and_cap() {
        assert_eq!(
            tail_lines("a\r\nb\rc\n", 2.0),
            json!({ "log": "b\nc", "totalLines": 3, "truncated": true })
        );
        assert_eq!(
            cap_text("abcdef", 4),
            ("abcd\n… [truncated: 2 more characters]".into(), true)
        );
    }

    #[test]
    fn argument_rules_enforce_inclusive_boundaries() {
        for limit in ["1", "1000", "1e3", "0x3e8"] {
            assert!(check_arg("limit", limit, "repo_list").is_ok(), "{limit}");
        }
        for limit in ["0", "1001", "1.5", "1e309", "9007199254740991"] {
            assert!(check_arg("limit", limit, "repo_list").is_err(), "{limit}");
        }
        for (key, max) in [("org", 39), ("name", 100), ("workflow", 200)] {
            assert!(check_arg(key, &"a".repeat(max), "repo_list").is_ok());
            assert!(check_arg(key, &"a".repeat(max + 1), "repo_list").is_err());
        }
        assert!(assert_number(Some(&json!(9_007_199_254_740_992_u64)), "number").is_err());
    }

    #[test]
    fn constrained_arguments_reject_non_scalar_inputs() {
        for key in [
            "repo",
            "number",
            "reply_to",
            "line",
            "run_id",
            "job_id",
            "limit",
            "lines",
            "state",
            "event",
            "method",
            "kind",
            "reason",
            "side",
            "visibility",
            "base",
            "head",
            "ref",
            "tag",
            "org",
            "name",
            "workflow",
            "thread_id",
            "path",
        ] {
            for value in [json!(true), json!([]), json!({})] {
                let args = Map::from_iter([(key.into(), value)]);
                assert_eq!(
                    validate_gh_args("github__repo_list", &args)
                        .unwrap_err()
                        .message(),
                    format!("{key} must be a string or number"),
                );
            }
        }
    }

    #[test]
    fn unicode_contents_and_output_bounds_preserve_text() {
        assert_eq!(
            build_contents_endpoint("o/r", "/文档/🦞 #?.md", Some("分支/é")).unwrap(),
            "repos/o/r/contents/%E6%96%87%E6%A1%A3/%F0%9F%A6%9E%20%23%3F.md?ref=%E5%88%86%E6%94%AF%2F%C3%A9",
        );
        assert_eq!(cap_text("é🦞文", 4), ("é🦞文".into(), false));
        assert_eq!(
            cap_text("é🦞文x", 4),
            ("é🦞文\n… [truncated: 1 more characters]".into(), true),
        );
        assert_eq!(
            tail_lines("é\r\n🦞\r文\n", 2.0),
            json!({ "log": "🦞\n文", "totalLines": 3, "truncated": true }),
        );
    }
}
