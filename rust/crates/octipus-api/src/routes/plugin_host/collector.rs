//! Repository evidence (`host-collector.ts`, `setup-repositories.ts`): the
//! caller's environments with the folders and connections both the admin and
//! the environment's owner approved, a bounded repository/ref picker, and the
//! background runs read back and cancelled by id. A run is the evidence
//! engine ([`engine`]): fixed Git reads, paginated connection GETs, the
//! evidence budget.

use std::collections::HashSet;
use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery};
use axum::response::Response;
use octipus_tools::environment::path_in_environment;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::agent::{cancel_row, view_status};
use super::authz::{Authorized, Host, Out, run};
use super::mail::{Outcome, Refusal, denies, denies_with, invalid, limited, native, note_read};
use super::{HostGrant, data_approval, note_host_read, validate as v};
use crate::AppState;
use crate::pipeline::{Failure, Native};
use crate::routes::sessions::{configured_environments, environment_for};

mod engine;

const SETTING_ROOTS: &str = "collector_roots";
const SETTING_CONNECTIONS: &str = "collector_connections";
const SETTING_LEVEL: &str = "collector_protection_level";
const PICKER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GIT_OUTPUT: usize = 16 * 1024 * 1024;

fn space() -> Refusal {
    Refusal::new(
        409,
        "space",
        "Collector runs start in personal workspaces only",
    )
}

fn s_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// `listSetting`: newline- or comma-separated, trimmed, empties dropped.
fn list_setting(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_str).map_or_else(Vec::new, |s| {
        s.split(['\n', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// `Number(value)` of a settings value (missing: NaN).
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => match s.trim() {
            "" => 0.0,
            t => t.parse().unwrap_or(f64::NAN),
        },
        None | Some(_) => f64::NAN,
    }
}

/// `realpath`, its failure worded as Node's for a missing path.
fn real(p: &str) -> Result<String, String> {
    std::fs::canonicalize(p)
        .map(|r| r.to_string_lossy().into_owned())
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("ENOENT: no such file or directory, realpath '{p}'")
            }
            _ => e.to_string(),
        })
}

/// `realRoots`: absolute paths that resolve; the rest is ignored.
fn real_roots<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    paths
        .into_iter()
        .filter(|p| p.starts_with('/'))
        .filter_map(|p| {
            real(p)
                .inspect_err(|e| {
                    tracing::warn!(root = p, err = %e, "collector: approved folder is not reachable; ignored");
                })
                .ok()
        })
        .collect()
}

fn env_roots(e: &Value) -> impl Iterator<Item = &str> {
    e.get("roots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

struct Policy {
    roots: Vec<String>,
    connections: Vec<String>,
    level: u8,
    /// The environment's `pathDirectories`, for Git's PATH.
    dirs: Vec<String>,
    /// `hasAccountAuthority`: Connection Git may then work in any folder.
    account: bool,
}

/// `resolvePolicy(plugin, callerOf(grant, workspaceId, environmentId))`.
#[allow(clippy::too_many_lines)] // one port of resolvePolicy
async fn resolve_policy(
    state: &AppState,
    native: &Native,
    a: &Authorized,
    environment_id: &str,
) -> Outcome<Policy> {
    let g = &a.grant;
    let ws = a.principal.workspace_id();
    let all = configured_environments(state).await?;
    let environment = match environment_for(
        &all,
        &g.user_id,
        Some(ws),
        &json!({"executionEnvironmentId": environment_id}),
    ) {
        Err(e) => return Ok(Err(Refusal::new(403, "environment_unavailable", e))),
        Ok(Some(e))
            if s_of(e, "id") == Some(environment_id) && e.get("enabled") == Some(&json!(true)) =>
        {
            e
        }
        Ok(_) => {
            return Ok(Err(Refusal::new(
                403,
                "environment_unavailable",
                "The execution environment is not one of yours in this workspace, or it is disabled",
            )));
        }
    };
    let backend = s_of(environment, "backend").unwrap_or_default();
    if backend != "host" {
        return Ok(Err(Refusal::new(
            409,
            "environment_backend",
            format!(
                "The collector runs in host environments only (this one is {backend}); nothing was accessed"
            ),
        )));
    }
    if denies(native, &g.user_id, "", Some(ws), "git", "read").await? {
        return Ok(Err(Refusal::new(
            403,
            "git_read_denied",
            "Your rules deny git.read",
        )));
    }
    let row: Option<(bool, String, Option<String>)> = sqlx::query_as(
        "SELECT enabled, settings::text, content_hash FROM plugin_packages WHERE name = $1 LIMIT 1",
    )
    .bind(&g.plugin)
    .fetch_optional(&a.db)
    .await?;
    let Some((true, settings, content_hash)) = row else {
        return Ok(Err(Refusal::new(
            403,
            "plugin_disabled",
            "The plugin is not enabled",
        )));
    };
    let settings: Value =
        serde_json::from_str(&settings).map_err(|e| Failure::internal(e.to_string()))?;
    let mut level = js_number(settings.get(SETTING_LEVEL));
    let approval = data_approval(&a.db, &g.plugin).await?;
    if let Some(ap) = &approval {
        if s_of(ap, "contentHash") != content_hash.as_deref() {
            return Ok(Err(Refusal::new(
                403,
                "data_approval_stale",
                "Review this plugin’s data access after its update in Administration → Plugin packages → Data access",
            )));
        }
        // Math.max: a NaN setting stays NaN.
        if !level.is_nan() {
            level = level.max(ap["level"].as_f64().unwrap_or(f64::NAN));
        }
    }
    let Some(level) = [1u8, 2, 3, 4]
        .into_iter()
        .find(|l| (f64::from(*l) - level).abs() < f64::EPSILON)
    else {
        return Ok(Err(Refusal::new(
            403,
            "not_configured",
            format!(
                "An admin has not classified the collected evidence (setting {SETTING_LEVEL}: 1-4)"
            ),
        )));
    };
    let admin = real_roots(
        list_setting(settings.get(SETTING_ROOTS))
            .iter()
            .map(String::as_str),
    );
    let env = real_roots(env_roots(environment));
    // A folder counts when both the admin and the environment's owner allowed it.
    let roots = admin
        .iter()
        .filter(|a| env.iter().any(|e| path_in_environment(e, a)))
        .chain(
            env.iter()
                .filter(|e| admin.iter().any(|a| path_in_environment(a, e))),
        )
        .cloned()
        .collect();
    let approved = |id: &str| {
        approval.as_ref().is_none_or(|ap| {
            ap["level"] == json!(1)
                || ap["connections"]
                    .as_array()
                    .is_some_and(|cs| cs.iter().any(|c| c["id"] == json!(id)))
        })
    };
    let mut seen = HashSet::new();
    let connections = list_setting(settings.get(SETTING_CONNECTIONS))
        .into_iter()
        .filter(|id| approved(id) && seen.insert(id.clone()))
        .collect();
    Ok(Ok(Policy {
        roots,
        connections,
        level,
        dirs: env_dirs(environment),
        account: s_of(environment, "authority") == Some("account"),
    }))
}

/// `GET /collector/environments` (`collectorOptions`).
pub(crate) async fn collector_environments(h: Host) -> Response {
    let state = Arc::clone(&h.state);
    run(
        &h,
        "collector.options",
        Some("repos:collect"),
        false,
        |a| async move {
            Ok(match options(&state, &a).await? {
                Ok(body) => Out::ok(body),
                Err(r) => r.out(),
            })
        },
    )
    .await
}

async fn options(state: &AppState, a: &Authorized) -> Outcome<Value> {
    if a.principal.is_shared() {
        return Ok(Err(space()));
    }
    let native = native(state)?;
    let ws = a.principal.workspace_id();
    let mut environments = Vec::new();
    let mut connections = Vec::new();
    for e in configured_environments(state).await? {
        let mine = s_of(&e, "userId") == Some(&a.grant.user_id)
            && e.get("workspaceId").is_none_or(|w| w.is_null() || w == ws)
            && e.get("enabled") == Some(&json!(true))
            && s_of(&e, "backend") == Some("host");
        if !mine {
            continue;
        }
        let id = s_of(&e, "id").unwrap_or_default();
        match resolve_policy(state, native, a, id).await? {
            Ok(p) => {
                environments.push(json!({"id": id, "name": e["name"], "roots": p.roots}));
                connections = p.connections;
            }
            Err(r)
                if matches!(
                    r.code,
                    "not_configured" | "plugin_disabled" | "git_read_denied"
                ) =>
            {
                return Ok(Err(r));
            }
            Err(_) => {}
        }
    }
    Ok(Ok(
        json!({"environments": environments, "connections": connections}),
    ))
}

/// `GET /collector/repositories` (`collectorRepositories`). Its route sets no
/// audit code.
pub(crate) async fn collector_repositories(h: Host, RawQuery(q): RawQuery) -> Response {
    let state = Arc::clone(&h.state);
    run(
        &h,
        "collector.repositories",
        Some("repos:collect"),
        false,
        |a| async move {
            let mut out = match repositories(&state, &a, q.as_deref()).await? {
                Ok(body) => Out::ok(body),
                Err(r) => r.out(),
            };
            out.details.remove("code");
            Ok(out)
        },
    )
    .await
}

/// `URLSearchParams.get`: the first value of `key`.
fn param(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn discovery(error: impl Into<String>) -> Refusal {
    Refusal::new(400, "discovery_failed", error)
}

async fn repositories(state: &AppState, a: &Authorized, q: Option<&str>) -> Outcome<Value> {
    let g = &a.grant;
    if limited(
        &format!("plugin-repo-picker:{}:{}", g.plugin, g.user_id),
        10.0,
        0.5,
    )
    .is_err()
    {
        return Ok(Err(Refusal::new(
            429,
            "rate_limited",
            "Wait a moment before browsing repositories again.",
        )));
    }
    if a.principal.is_shared() {
        return Ok(Err(Refusal::new(
            409,
            "space",
            "Repository selection requires a personal workspace.",
        )));
    }
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(q.unwrap_or_default()).unwrap_or_default();
    let len = |s: &Option<String>, min: usize, max: usize| {
        s.as_ref()
            .is_some_and(|s| (min..=max).contains(&s.chars().count()))
    };
    let (env_id, root, repo) = (
        param(&pairs, "environmentId"),
        param(&pairs, "root"),
        param(&pairs, "repository"),
    );
    if !len(&env_id, 1, 100) || !len(&root, 1, 2000) || (repo.is_some() && !len(&repo, 0, 2000)) {
        return Ok(Err(Refusal::new(
            400,
            "invalid",
            "Choose an environment and approved folder.",
        )));
    }
    let (env_id, root) = (env_id.unwrap_or_default(), root.unwrap_or_default());
    let native = native(state)?;
    let policy = match resolve_policy(state, native, a, &env_id).await? {
        Ok(p) => p,
        Err(r) => return Ok(Err(r)),
    };
    let root = match real(&root) {
        Ok(r) => r,
        Err(e) => return Ok(Err(discovery(e))),
    };
    if !policy.roots.iter().any(|p| path_in_environment(p, &root)) {
        return Ok(Err(Refusal::new(
            403,
            "repo_not_approved",
            "The selected folder is not approved for this plugin.",
        )));
    }
    if policy.level > g.max_protection {
        return Ok(Err(Refusal::new(
            403,
            "protection_level",
            "This plugin cannot read evidence at the configured protection level.",
        )));
    }
    let picker = Picker {
        state,
        native,
        grant: g,
        ws: a.principal.workspace_id(),
    };
    let value = match picker
        .setup(&env_id, &root, repo.as_deref(), &policy.roots)
        .await?
    {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    note_host_read(&a.db, g, policy.level).await?;
    Ok(Ok(value))
}

static REMOTE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+\.git$").unwrap_or_else(|e| panic!("{e}"))
});
static SCP_REMOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^@/]+@[^:]+:(.+)$").unwrap_or_else(|e| panic!("{e}")));

/// `repositoryRemotePath`: the `/group/repo.git` path of an origin URL.
fn repository_remote_path(remote: &str) -> Option<String> {
    let path = if remote.contains("://") {
        url::Url::parse(remote).ok()?.path().to_owned()
    } else {
        SCP_REMOTE
            .captures(remote)
            .map_or(String::new(), |c| c[1].to_owned())
    };
    let trimmed = path.trim_matches('/');
    let path = format!("/{}.git", trimmed.strip_suffix(".git").unwrap_or(trimmed));
    REMOTE_PATH.is_match(&path).then_some(path)
}

/// `setupRepositories`: bounded discovery in an existing host environment;
/// never runs a shell or a fetch.
struct Picker<'a> {
    state: &'a AppState,
    native: &'a Native,
    grant: &'a HostGrant,
    ws: &'a str,
}

impl Picker<'_> {
    async fn readable(&self, path: &str) -> Result<bool, Failure> {
        let mut args = Map::new();
        args.insert("path".into(), path.into());
        for tool in ["git", "filesystem"] {
            if denies_with(
                self.native,
                &self.grant.user_id,
                "",
                Some(self.ws),
                tool,
                "read",
                &args,
            )
            .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_lines)] // one port of setupRepositories
    async fn setup(
        &self,
        env_id: &str,
        root: &str,
        repository: Option<&str>,
        approved: &[String],
    ) -> Outcome<Value> {
        let all = configured_environments(self.state).await?;
        let environment = all.iter().find(|e| {
            s_of(e, "id") == Some(env_id)
                && e.get("enabled") == Some(&json!(true))
                && s_of(e, "userId") == Some(&self.grant.user_id)
                && e.get("workspaceId")
                    .is_none_or(|w| w.is_null() || w == self.ws)
        });
        let Some(environment) = environment.filter(|e| s_of(e, "backend") == Some("host")) else {
            return Ok(Err(discovery(
                "Choose an available workstation environment. Repository discovery is not supported on remote or sandbox environments.",
            )));
        };
        let denied_folder = || {
            Ok(Err(discovery(
                "Your rules deny reads of the selected folder.",
            )))
        };
        if !self.readable(repository.unwrap_or(root)).await? {
            return denied_folder();
        }
        // ponytail: every unreadable root is skipped; Node rethrows all but ENOENT/EACCES.
        let roots: Vec<String> = env_roots(environment)
            .filter_map(|p| real(p).ok())
            .collect();
        let inside = |p: &str| {
            roots.iter().any(|r| path_in_environment(r, p))
                && approved.iter().any(|r| path_in_environment(r, p))
        };
        let folder = match real(root) {
            Ok(f) => f,
            Err(e) => return Ok(Err(discovery(e))),
        };
        if !inside(&folder) {
            return Ok(Err(discovery("The folder is outside this environment.")));
        }
        if !self.readable(&folder).await? {
            return denied_folder();
        }
        let Some(repository) = repository else {
            return self.list(&folder).await;
        };
        let cwd = match real(repository) {
            Ok(c) => c,
            Err(e) => return Ok(Err(discovery(e))),
        };
        if !path_in_environment(&folder, &cwd) {
            return Ok(Err(discovery(
                "The repository is outside the selected folder.",
            )));
        }
        if !self.readable(&cwd).await? {
            return Ok(Err(discovery(
                "Your rules deny reads of the selected repository.",
            )));
        }
        let dirs = env_dirs(environment);
        let git =
            |args: &'static [&'static str], ok: &'static [i32]| run_git(&dirs, &cwd, args, ok);
        let common = match git(
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            &[0],
        )
        .await
        {
            Ok((_, out)) => real(out.trim()),
            Err(r) => return Ok(Err(r)),
        };
        let common_ok = match &common {
            Ok(c) => inside(c) && self.readable(c).await?,
            Err(_) => false,
        };
        if let Err(e) = common {
            return Ok(Err(discovery(e)));
        }
        if !common_ok {
            return Ok(Err(discovery(
                "Repository metadata is outside the approved folders.",
            )));
        }
        let refs = match git(
            &[
                "for-each-ref",
                "--count=1001",
                "--sort=-creatordate",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes/origin",
                "refs/tags",
            ],
            &[0],
        )
        .await
        {
            Ok((_, out)) => out,
            Err(r) => return Ok(Err(r)),
        };
        let refs: Vec<&str> = refs.trim().lines().filter(|s| !s.is_empty()).collect();
        let origin = match git(&["config", "--get", "remote.origin.url"], &[0, 1]).await {
            Ok((_, out)) => out,
            Err(r) => return Ok(Err(r)),
        };
        let mut seen = HashSet::new();
        let branches: Vec<&str> = refs
            .iter()
            .filter(|r| !r.starts_with("refs/tags/") && !r.ends_with("/HEAD"))
            .map(|r| {
                r.strip_prefix("refs/heads/")
                    .or_else(|| r.strip_prefix("refs/remotes/origin/"))
                    .unwrap_or(r)
            })
            .filter(|b| seen.insert(*b))
            .collect();
        let tags: Vec<&str> = refs
            .iter()
            .filter_map(|r| r.strip_prefix("refs/tags/"))
            .take(1000)
            .collect();
        Ok(Ok(json!({
            "branches": branches, "tags": tags,
            "remotePath": repository_remote_path(origin.trim()), "truncated": refs.len() > 1000,
        })))
    }

    /// The repositories directly in `folder` (and `folder` itself), 250 directories at most.
    async fn list(&self, folder: &str) -> Outcome<Value> {
        let dirs: Vec<(String, String)> = match std::fs::read_dir(folder) {
            Ok(items) => items
                .filter_map(Result::ok)
                .filter(|i| i.file_type().is_ok_and(|t| t.is_dir()))
                .map(|i| {
                    (
                        i.file_name().to_string_lossy().into_owned(),
                        i.path().to_string_lossy().into_owned(),
                    )
                })
                .collect(),
            Err(e) => return Ok(Err(discovery(e.to_string()))),
        };
        let mut repos = Vec::new();
        let mut hidden = 0;
        if FsPath::new(folder).join(".git").exists() {
            let name = FsPath::new(folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            repos.push(json!({"name": name, "path": folder}));
        }
        for (name, path) in dirs.iter().take(250) {
            if !self.readable(path).await? {
                hidden += 1;
                continue;
            }
            match std::fs::metadata(FsPath::new(path).join(".git")) {
                Ok(_) => repos.push(json!({"name": name, "path": path})),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Ok(Err(discovery(e.to_string()))),
            }
        }
        Ok(Ok(
            json!({"repositories": repos, "hidden": hidden, "truncated": dirs.len() > 250}),
        ))
    }
}

fn env_dirs(e: &Value) -> Vec<String> {
    e.get("pathDirectories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// `runGit`: one fixed Git read with no hooks, no system or global config and
/// no prompts; exit codes in `ok` are answers, anything else is `git_failed`.
async fn run_git(
    dirs: &[String],
    cwd: &str,
    args: &[&str],
    ok: &[i32],
) -> Result<(i32, String), Refusal> {
    run_git_within(dirs, cwd, args, ok, PICKER_TIMEOUT).await
}

/// [`run_git`] with its own deadline (`COLLECTOR_GIT_OP_TIMEOUT_MS` for a run).
async fn run_git_within(
    dirs: &[String],
    cwd: &str,
    args: &[&str],
    ok: &[i32],
    timeout: Duration,
) -> Result<(i32, String), Refusal> {
    let fail =
        |why: &str| Refusal::new(502, "git_failed", format!("git {} failed: {why}", args[0]));
    let path = dirs
        .iter()
        .cloned()
        .chain(std::env::var("PATH").ok())
        .collect::<Vec<_>>()
        .join(":");
    let child = tokio::process::Command::new("git")
        .args([
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
        ])
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_NO_LAZY_FETCH", "1"),
            ("PATH", path.as_str()),
        ])
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(timeout, child).await {
        Err(_) => return Err(fail("cancelled or timed out")),
        Ok(Err(e)) => return Err(fail(&e.to_string())),
        Ok(Ok(out)) => out,
    };
    if out.stdout.len() > MAX_GIT_OUTPUT {
        return Err(fail("output exceeded the collector bound"));
    }
    let code = out.status.code().unwrap_or(-1);
    if out.status.success() || ok.contains(&code) {
        return Ok((code, String::from_utf8_lossy(&out.stdout).into_owned()));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(fail(&stderr.trim().chars().take(500).collect::<String>()))
}

/// `POST /collector/runs` (`startCollectorRun`): the refusals, then a
/// background run of the evidence engine ([`engine`]).
pub(crate) async fn collector_start(h: Host, bytes: Bytes) -> Response {
    let state = Arc::clone(&h.state);
    run(&h, "collector.start", Some("repos:collect"), false, |a| async move {
        let g = &a.grant;
        if g.effect != "write" && g.effect != "external" {
            return Ok(Refusal::new(
                403,
                "read_tool",
                "A read tool may read a collector run; starting one needs a tool whose effect is write or external",
            )
            .out());
        }
        if a.principal.is_shared() {
            return Ok(space().out());
        }
        Ok(match engine::start(&state, a, &bytes).await? {
            Ok(v) => Out::ok(v),
            Err(r) => r.out(),
        })
    })
    .await
}

/// `runRow`: a collector run of this package, for this user, in this workspace.
async fn run_row(db: &PgPool, a: &Authorized, id: &str) -> Result<Option<Value>, Failure> {
    if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(
        r#"SELECT json_build_object('id', id, 'status', status, 'title', title, 'stage', stage,
             'payload', payload, 'result', result, 'error', error,
             'startedAt', to_char(coalesce(started_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
             'finishedAt', to_char(finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
           FROM background_jobs WHERE id = $1::uuid AND kind = 'collector' AND user_id::text = $2
             AND payload->>'plugin' = $3 AND payload->>'workspaceId' IS NOT DISTINCT FROM $4"#,
    )
    .bind(id)
    .bind(&a.grant.user_id)
    .bind(&a.grant.plugin)
    .bind(a.principal.workspace_id())
    .fetch_optional(db)
    .await?;
    row.map(|r| serde_json::from_str(&r).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

fn not_found() -> Refusal {
    Refusal::new(404, "not_found", "Run not found")
}

/// `readCollectorRun`'s view.
async fn read_view(a: &Authorized, row: &Value) -> Result<Value, Failure> {
    let status = view_status(row["status"].as_str().unwrap_or_default());
    let result = &row["result"];
    let mut evidence = Value::Null;
    let mut withheld = None;
    if status == "done" {
        let level = if result["protectionLevel"].is_number() {
            result["protectionLevel"].clone()
        } else {
            json!(4)
        };
        let n = level.as_f64().unwrap_or(4.0);
        if n > f64::from(a.grant.max_protection) {
            withheld = Some(json!({"protectionLevel": level}));
        } else {
            evidence = result.get("evidence").cloned().unwrap_or(Value::Null);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            note_read(a, n.clamp(1.0, 4.0) as u8).await?;
        }
    }
    let mut v = json!({
        "id": row["id"], "status": status, "title": row["title"], "stage": row["stage"], "evidence": evidence,
    });
    if let Some(w) = withheld {
        v["withheld"] = w;
    }
    v["error"] = row["error"].clone();
    v["startedAt"] = row["startedAt"].clone();
    v["finishedAt"] = row["finishedAt"].clone();
    Ok(v)
}

/// `GET /collector/runs/:id`.
pub(crate) async fn collector_read(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    run(
        &h,
        "collector.read",
        Some("repos:collect"),
        false,
        |a| async move {
            let out = match run_row(&a.db, &a, &id).await? {
                None => not_found().out(),
                Some(row) => Out::ok(read_view(&a, &row).await?),
            };
            Ok(out.detail("runId", id))
        },
    )
    .await
}

/// `DELETE /collector/runs/:id`.
pub(crate) async fn collector_cancel(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    run(
        &h,
        "collector.cancel",
        Some("repos:collect"),
        false,
        |a| async move {
            let out = match run_row(&a.db, &a, &id).await? {
                None => not_found().out(),
                Some(row) => {
                    cancel_row(&a.db, &row, &format!("Cancelled by {}", a.grant.plugin)).await?
                }
            };
            Ok(out.detail("runId", id))
        },
    )
    .await
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn remote_paths_follow_repository_remote_path() {
        let p = |s| repository_remote_path(s);
        assert_eq!(
            p("git@gitlab.example:group/repo.git").as_deref(),
            Some("/group/repo.git")
        );
        assert_eq!(p("https://h.example/a/b/").as_deref(), Some("/a/b.git"));
        assert_eq!(p("http://h/a b.git"), None);
        assert_eq!(p("nonsense"), None);
    }

    #[test]
    fn settings_parse_as_node_does() {
        assert_eq!(list_setting(Some(&json!(" /a,\n/b ,,"))), ["/a", "/b"]);
        assert!(js_number(None).is_nan());
        assert!((js_number(Some(&json!("3"))) - 3.0).abs() < f64::EPSILON);
        assert!(js_number(Some(&json!("x"))).is_nan());
    }
}
