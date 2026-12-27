//! `/api/plugin-packages/setup/*` (src/api/routes/plugin-setup.ts on
//! src/plugins/packages/setup.ts, setup-repositories.ts and
//! plugin-setup-repository.ts).

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use octipus_plugins::manifest::validate_record_data;
use octipus_tools::environment::path_in_environment;
use octipus_tools::permissions::{Level, Rules, Scope, check as perm_check};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::bridge::{CallError, call_tool};
use super::{
    Out, Params, admin_denied, body_object, db, effective_max_protection, find_row, invalid,
    limited, max_len, name_ok, now_iso, ok, param, protection, query_map, reply, runtime, str_list,
    tool_effect, user_id, workspace_id,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};
use crate::routes::plugin_host::HostCallKind;
use crate::routes::plugin_market::previews;

/// A refusal of a setup step: `PluginPackageError` (409) or another error (400).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SetupError {
    Package(String),
    Other(String),
}

fn fail(e: SetupError) -> axum::response::Response {
    match e {
        SetupError::Package(m) => reply(StatusCode::CONFLICT, json!({ "error": m })),
        SetupError::Other(m) => reply(StatusCode::BAD_REQUEST, json!({ "error": m })),
    }
}

// ── connections and environments ─────────────────────────────────────────

/// What setup reads of a connection profile with HTTP access.
#[derive(Debug, Clone)]
pub(super) struct Connection {
    pub(super) id: String,
    pub(super) origin: String,
    pub(super) path_prefix: String,
    pub(super) git: bool,
}

fn connection_id_ok(id: &str) -> bool {
    (1..=80).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// The operator file's profiles (`readConnectionProfiles`): owner-only, no
/// group/other write; a missing file is none.
// ponytail: checks the fields setup reads (id, owner, origin, path prefix, git),
// not the whole zod schema of src/security/credential-connections.ts; the full
// reader lands with the native credential connections (N1 all-native item).
fn file_profiles(path: &std::path::Path) -> Result<Vec<(Value, Connection)>, String> {
    let invalid =
        || "Credential connection configuration is invalid or not operator-owned".to_owned();
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(invalid()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // The process's own uid: the owner of `/proc/self` (Linux).
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
        if !meta.is_file() || meta.mode() & 0o022 != 0 || uid.is_some_and(|u| meta.uid() != u) {
            return Err(invalid());
        }
    }
    let data: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(invalid)?;
    let list = data.as_array().ok_or_else(invalid)?;
    let mut out = Vec::new();
    for p in list {
        let id = p
            .get("id")
            .and_then(Value::as_str)
            .filter(|i| connection_id_ok(i))
            .ok_or_else(invalid)?;
        if out.iter().any(|(_, c): &(Value, Connection)| c.id == id) {
            return Err(invalid());
        }
        let Some(http) = p.get("http").filter(|h| !h.is_null()) else {
            continue;
        };
        let origin = http
            .get("origin")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let u = url::Url::parse(origin).map_err(|_| invalid())?;
        let insecure_ok = http.get("allowInsecureHttp") == Some(&Value::Bool(true));
        if u.origin().ascii_serialization() != origin
            || !(u.scheme() == "https" || (u.scheme() == "http" && insecure_ok))
        {
            return Err(invalid());
        }
        out.push((
            p.clone(),
            Connection {
                id: id.to_owned(),
                origin: origin.to_owned(),
                path_prefix: http
                    .get("pathPrefix")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                git: http.get("git") == Some(&Value::Bool(true)),
            },
        ));
    }
    Ok(out)
}

/// `vault.list(userId, { workspaceId })`: the saved API connections of the
/// user's personal rows and of the workspace's own.
pub(super) async fn vault_api_connections(
    db: &sqlx::PgPool,
    user: &str,
    workspace: Option<&str>,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (metadata->'apiConnection')::text FROM vault
         WHERE user_id = $1 AND is_active AND metadata ? 'apiConnection'
           AND (scope::text = CASE WHEN $1 = 'system' THEN 'system' ELSE 'user' END
                OR ($2::text IS NOT NULL AND scope::text = 'workspace' AND workspace_id::text = $2))
         ORDER BY created_at",
    )
    .bind(user)
    .bind(workspace)
    .fetch_all(db)
    .await
}

/// `readAvailableConnectionProfiles(caller)` with HTTP access: the operator
/// file's profiles of the caller, then the vault's API connections.
pub(super) async fn available_connections(
    state: &AppState,
    user: &str,
    workspace: Option<&str>,
) -> Result<Vec<Connection>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("plugin route without a database"))?;
    let env = native.settings().env();
    let path = match env
        .get("OCTIPUS_CONNECTIONS_FILE")
        .filter(|p| !p.is_empty())
    {
        Some(p) => std::path::PathBuf::from(p),
        None => std::path::PathBuf::from(env.get("HOME").cloned().unwrap_or_default())
            .join(".octipus/credential-connections.json"),
    };
    let mut out: Vec<Connection> = tokio::task::spawn_blocking(move || file_profiles(&path))
        .await
        .map_err(|e| Failure::internal(e.to_string()))?
        .map_err(Failure::internal)?
        .into_iter()
        .filter(|(p, _)| {
            p.get("userId").and_then(Value::as_str) == Some(user)
                && p.get("workspaceId")
                    .is_none_or(|w| w.is_null() || w.as_str() == workspace)
        })
        .map(|(_, c)| c)
        .collect();
    let rows = vault_api_connections(&native.db, user, workspace).await?;
    for c in rows
        .iter()
        .filter_map(|r| serde_json::from_str::<Value>(r).ok())
    {
        let (Some(id), Some(origin)) = (
            c.get("id").and_then(Value::as_str),
            c.get("origin").and_then(Value::as_str),
        ) else {
            continue;
        };
        out.push(Connection {
            id: id.to_owned(),
            origin: origin.to_owned(),
            path_prefix: c
                .get("pathPrefix")
                .and_then(Value::as_str)
                .unwrap_or("/")
                .to_owned(),
            git: false,
        });
    }
    let mut ids: Vec<&str> = out.iter().map(|c| c.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != out.len() {
        return Err(Failure::internal(
            "Connection name is configured more than once; choose a unique name in Secrets",
        ));
    }
    Ok(out)
}

/// The caller's enabled environments (`configuredExecutionEnvironments` filtered).
async fn environments(
    state: &AppState,
    user: &str,
    workspace: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let all = crate::routes::sessions::configured_environments(state).await?;
    Ok(all
        .into_iter()
        .filter(|e| {
            e.get("enabled") == Some(&Value::Bool(true))
                && e.get("userId").and_then(Value::as_str) == Some(user)
                && e.get("workspaceId")
                    .is_none_or(|w| w.is_null() || w.as_str() == workspace)
        })
        .collect())
}

/// `setupResources`: `{ environments, connections }`.
async fn setup_resources(
    state: &AppState,
    user: &str,
    workspace: Option<&str>,
) -> Result<Value, Failure> {
    let envs: Vec<Value> = environments(state, user, workspace)
        .await?
        .iter()
        .map(|e| json!({ "id": e.get("id"), "name": e.get("name"), "backend": e.get("backend"), "roots": e.get("roots") }))
        .collect();
    let conns: Vec<Value> = available_connections(state, user, workspace)
        .await?
        .into_iter()
        .map(|c| json!({ "id": c.id, "origin": c.origin, "pathPrefix": c.path_prefix, "git": c.git }))
        .collect();
    Ok(json!({ "environments": envs, "connections": conns }))
}

/// `GET /api/plugin-packages/setup/resources`.
pub(crate) async fn resources(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    Ok(ok(setup_resources(
        &state,
        user_id(&principal),
        workspace_id(&principal),
    )
    .await?))
}

// ── repositories ─────────────────────────────────────────────────────────

/// `repositoryRemotePath`.
pub(super) fn remote_path(remote: &str) -> Option<String> {
    let raw = if remote.contains("://") {
        url::Url::parse(remote).ok()?.path().to_owned()
    } else {
        // `^[^@/]+@[^:]+:(.+)$`
        remote
            .split_once('@')
            .filter(|(u, _)| !u.is_empty() && !u.contains('/'))
            .and_then(|(_, rest)| rest.split_once(':'))
            .filter(|(h, p)| !h.is_empty() && !p.is_empty())
            .map(|(_, p)| p.to_owned())
            .unwrap_or_default()
    };
    let trimmed = raw.trim_matches('/');
    let path = format!("/{}.git", trimmed.strip_suffix(".git").unwrap_or(trimmed));
    let seg_ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    };
    let body = path.strip_prefix('/')?.strip_suffix(".git")?;
    body.split('/').all(seg_ok).then_some(path)
}

/// `runGit` on the host, in a repository whose parts all lie in `roots`.
async fn run_git(
    roots: &[String],
    cwd: &str,
    args: &[&str],
    ok_codes: &[i32],
) -> Result<String, SetupError> {
    let out = crate::plugin_git::run(roots, cwd, args, None, Duration::from_secs(10))
        .await
        .map_err(|e| SetupError::Other(format!("git {} failed: {e}", args[0])))?;
    let code = out.status.code().unwrap_or(-1);
    if code == 0 || ok_codes.contains(&code) {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let why: String = String::from_utf8_lossy(&out.stderr)
        .trim()
        .chars()
        .take(500)
        .collect();
    Err(SetupError::Other(format!("git {} failed: {why}", args[0])))
}

async fn readable(
    state: &AppState,
    user: &str,
    workspace: Option<&str>,
    path: &str,
) -> Result<bool, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("plugin route without a database"))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let rules = Rules::from_setting(Some(&settings.permission_rules));
    let scope = Scope {
        user_id: user.to_owned(),
        session_id: String::new(),
        workspace_id: workspace.map(str::to_owned),
        ..Scope::default()
    };
    let mut args = Map::new();
    args.insert("path".into(), path.into());
    for tool in ["git", "filesystem"] {
        let c = perm_check(&native.db, &rules, &scope, tool, "read", &args, None, false)
            .await
            .map_err(Failure::Internal)?;
        if c.level == Level::Deny {
            return Ok(false);
        }
    }
    Ok(true)
}

fn real(p: &str) -> Result<String, SetupError> {
    std::fs::canonicalize(p)
        .map(|r| r.to_string_lossy().into_owned())
        .map_err(|e| SetupError::Other(format!("{e}")))
}

/// `setupRepositories`: bounded discovery in a host environment; no shell, no fetch.
#[allow(clippy::too_many_lines)] // Node's function, step by step
async fn setup_repositories(
    state: &AppState,
    user: &str,
    workspace: Option<&str>,
    environment_id: &str,
    root: &str,
    repository: Option<&str>,
) -> Result<Result<Value, SetupError>, Failure> {
    let pkg = |m: &str| Ok(Err(SetupError::Package(m.to_owned())));
    let env = environments(state, user, workspace)
        .await?
        .into_iter()
        .find(|e| e.get("id").and_then(Value::as_str) == Some(environment_id));
    let Some(env) = env.filter(|e| e.get("backend").and_then(Value::as_str) == Some("host")) else {
        return pkg(
            "Choose an available workstation environment. Repository discovery is not supported on remote or sandbox environments.",
        );
    };
    if !readable(state, user, workspace, repository.unwrap_or(root)).await? {
        return pkg("Your rules deny reads of the selected folder.");
    }
    let roots: Vec<String> = str_list(env.get("roots"))
        .into_iter()
        .filter_map(|p| real(p).ok())
        .collect();
    let folder = match real(root) {
        Ok(f) => f,
        Err(e) => return Ok(Err(e)),
    };
    if !roots.iter().any(|p| path_in_environment(p, &folder)) {
        return pkg("The folder is outside this environment.");
    }
    if !readable(state, user, workspace, &folder).await? {
        return pkg("Your rules deny reads of the selected folder.");
    }
    let Some(repository) = repository else {
        let dirs: Vec<(String, String)> = match std::fs::read_dir(&folder) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let path = e.path().to_string_lossy().into_owned();
                    (name, path)
                })
                .collect(),
            Err(e) => return Ok(Err(SetupError::Other(e.to_string()))),
        };
        let mut repos = Vec::new();
        let mut hidden = 0;
        if std::fs::metadata(std::path::Path::new(&folder).join(".git")).is_ok() {
            let base = std::path::Path::new(&folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            repos.push(json!({ "name": base, "path": folder }));
        }
        for (name, path) in dirs.iter().take(250) {
            if !readable(state, user, workspace, path).await? {
                hidden += 1;
                continue;
            }
            if std::fs::metadata(std::path::Path::new(path).join(".git")).is_ok() {
                repos.push(json!({ "name": name, "path": path }));
            }
        }
        return Ok(Ok(
            json!({ "repositories": repos, "hidden": hidden, "truncated": dirs.len() > 250 }),
        ));
    };
    let cwd = match real(repository) {
        Ok(c) => c,
        Err(e) => return Ok(Err(e)),
    };
    if !path_in_environment(&folder, &cwd) {
        return pkg("The repository is outside the selected folder.");
    }
    if !readable(state, user, workspace, &cwd).await? {
        return pkg("Your rules deny reads of the selected repository.");
    }
    let git =
        |args: &'static [&'static str], codes: &'static [i32]| run_git(&roots, &cwd, args, codes);
    let common = match git(
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &[],
    )
    .await
    {
        Ok(c) => match real(c.trim()) {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        },
        Err(e) => return Ok(Err(e)),
    };
    if !roots.iter().any(|p| path_in_environment(p, &common))
        || !readable(state, user, workspace, &common).await?
    {
        return pkg("Repository metadata is outside the approved folders.");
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
        &[],
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let refs: Vec<&str> = refs.trim().lines().filter(|r| !r.is_empty()).collect();
    let origin = match git(&["config", "--get", "remote.origin.url"], &[0, 1]).await {
        Ok(o) => o,
        Err(e) => return Ok(Err(e)),
    };
    let mut branches: Vec<String> = Vec::new();
    for r in refs
        .iter()
        .filter(|r| !r.starts_with("refs/tags/") && !r.ends_with("/HEAD"))
    {
        let b = r
            .strip_prefix("refs/heads/")
            .or_else(|| r.strip_prefix("refs/remotes/origin/"))
            .unwrap_or(r)
            .to_owned();
        if !branches.contains(&b) {
            branches.push(b);
        }
    }
    let tags: Vec<&str> = refs
        .iter()
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .take(1000)
        .collect();
    Ok(Ok(json!({
        "branches": branches, "tags": tags,
        "remotePath": remote_path(origin.trim()), "truncated": refs.len() > 1000,
    })))
}

/// `GET /api/plugin-packages/setup/repositories?environmentId&root&repository`.
pub(crate) async fn repositories(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let q = query_map(uri.query());
    let (Some(env), Some(root)) = (q.get("environmentId"), q.get("root")) else {
        return Err(invalid("query"));
    };
    let repo = q.get("repository");
    if !max_len(env, 100) || !max_len(root, 2000) || repo.is_some_and(|r| !max_len(r, 2000)) {
        return Err(invalid("query"));
    }
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    let user = user_id(&principal).to_owned();
    if limited(&format!("plugin-setup-repos:{user}"), 10.0, 0.5).is_err() {
        return Ok(reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "Wait a moment before browsing repositories again." }),
        ));
    }
    Ok(
        match setup_repositories(
            &state,
            &user,
            workspace_id(&principal),
            env,
            root,
            repo.map(String::as_str),
        )
        .await?
        {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        },
    )
}

// ── drafts ───────────────────────────────────────────────────────────────

fn draft_key(owner: &str, workspace: Option<&str>, name: &str) -> String {
    format!(
        "plugin-setup:{owner}:{}:{name}",
        workspace.unwrap_or("personal")
    )
}

/// The stored draft's schema (strict).
pub(super) fn draft_ok(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    o.keys().all(|k| {
        ["revision", "contentHash", "settings", "stage", "updatedAt"].contains(&k.as_str())
    }) && o
        .get("revision")
        .and_then(Value::as_f64)
        .is_some_and(|r| r.fract() == 0.0 && r >= 1.0)
        && o.get("contentHash")
            .and_then(Value::as_str)
            .is_some_and(sha256_ok)
        && o.get("settings")
            .and_then(Value::as_object)
            .is_some_and(|s| {
                s.values()
                    .all(|v| v.is_string() || v.is_number() || v.is_boolean())
            })
        && o.get("stage")
            .and_then(Value::as_str)
            .is_some_and(|s| ["configure", "review", "installed", "ready"].contains(&s))
        && o.get("updatedAt").is_some_and(Value::is_string)
}

/// `pluginSetupRepository.get`: an unexpired draft, or `None`.
pub(super) async fn draft_get(
    db: &PgPool,
    owner: &str,
    workspace: Option<&str>,
    name: &str,
) -> Result<Option<Value>, Failure> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT value FROM kv_store WHERE key = $1 AND (expires_at IS NULL OR expires_at > now()) LIMIT 1",
    )
    .bind(draft_key(owner, workspace, name))
    .fetch_optional(db)
    .await?;
    raw.map(|r| {
        serde_json::from_str::<Value>(&r)
            .ok()
            .filter(draft_ok)
            .ok_or_else(|| Failure::internal("stored plugin setup draft is invalid"))
    })
    .transpose()
}

/// `pluginSetupRepository.save`: written only at `expected` (or over an expired one).
pub(super) async fn draft_save(
    db: &PgPool,
    owner: &str,
    workspace: Option<&str>,
    name: &str,
    draft: (&Map<String, Value>, &str, &str),
    expected: i64,
) -> Result<Result<Value, SetupError>, Failure> {
    let (settings, hash, stage) = draft;
    let value = json!({
        "revision": expected + 1, "contentHash": hash, "settings": settings, "stage": stage, "updatedAt": now_iso(),
    });
    if !draft_ok(&value) {
        return Ok(Err(SetupError::Other("Invalid setup draft".into())));
    }
    let written: Option<String> = sqlx::query_scalar(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '30 days')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
         WHERE ((kv_store.value::jsonb->>'revision')::int = $3 OR kv_store.expires_at <= now())
         RETURNING key",
    )
    .bind(draft_key(owner, workspace, name))
    .bind(value.to_string())
    .bind(i32::try_from(expected).unwrap_or(i32::MAX))
    .fetch_optional(db)
    .await?;
    Ok(if written.is_some() {
        Ok(value)
    } else {
        Err(SetupError::Other(
            "Setup changed in another window. Reload before saving.".into(),
        ))
    })
}

/// `^sha256:[0-9a-f]{64}$`.
fn sha256_ok(h: &str) -> bool {
    protection::hash_ok(h)
}

fn name_param(p: &Params) -> Result<&str, Failure> {
    let n = param(p, "name");
    if name_ok(n) {
        Ok(n)
    } else {
        Err(invalid("params"))
    }
}

/// `GET /api/plugin-packages/setup/{name}/draft`.
pub(crate) async fn get_draft(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    let name = name_param(&p)?;
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    let draft = draft_get(
        &db(&state)?,
        user_id(&principal),
        workspace_id(&principal),
        name,
    )
    .await?;
    Ok(ok(json!({ "draft": draft })))
}

/// The common body of a draft and a preflight.
struct SetupBody {
    preview_id: Option<String>,
    hash: String,
    settings: Map<String, Value>,
}

fn setup_body(b: &Map<String, Value>) -> Result<SetupBody, Failure> {
    let bad = || invalid("body");
    let preview_id = match b.get("previewId") {
        None => None,
        Some(Value::String(s)) if max_len(s, 36) => Some(s.clone()),
        Some(_) => return Err(bad()),
    };
    let hash = b
        .get("contentHash")
        .and_then(Value::as_str)
        .filter(|h| sha256_ok(h))
        .ok_or_else(bad)?;
    let settings = b
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(bad)?;
    Ok(SetupBody {
        preview_id,
        hash: hash.to_owned(),
        settings,
    })
}

/// The manifest setup works on, if it is `name` at `hash`: the caller's live
/// install preview's, else the installed row's.
async fn setup_manifest(
    state: &Arc<AppState>,
    name: &str,
    body: &SetupBody,
    user: &str,
) -> Result<Option<Value>, Failure> {
    let preview = body
        .preview_id
        .as_deref()
        .and_then(|id| previews().manifest(id, user));
    let found = if preview.is_some() {
        preview
    } else {
        let row = find_row(&*runtime(state).await?, name).await?;
        row.and_then(|r| Some((r.manifest, r.content_hash?)))
    };
    Ok(found
        .filter(|(m, hash)| {
            m.get("name").and_then(Value::as_str) == Some(name) && *hash == body.hash
        })
        .map(|(m, _)| m))
}

fn fields_of(m: &Value) -> Vec<Value> {
    m.get("settings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// `PUT /api/plugin-packages/setup/{name}/draft`.
pub(crate) async fn put_draft(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let name = name_param(&p)?;
    let b = body_object(&bytes)?;
    let body = setup_body(&b)?;
    let revision = b
        .get("revision")
        .and_then(Value::as_f64)
        .filter(|r| r.fract() == 0.0 && *r >= 0.0)
        .ok_or_else(|| invalid("body"))?;
    let draft_stage = b
        .get("stage")
        .and_then(Value::as_str)
        .filter(|s| *s == "configure" || *s == "review")
        .ok_or_else(|| invalid("body"))?;
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:admin").await? {
        return Ok(r);
    }
    let Some(manifest) = setup_manifest(&state, name, &body, user_id(&principal)).await? else {
        return Ok(fail(SetupError::Package(
            "The package changed or the preview expired. Reload setup before saving.".into(),
        )));
    };
    // Incomplete fields can be parked; execution checks required values later.
    let fields: Vec<Value> = fields_of(&manifest)
        .into_iter()
        .map(|mut f| {
            if let Some(o) = f.as_object_mut() {
                o.insert("required".into(), false.into());
            }
            f
        })
        .collect();
    let settings = match validate_record_data(&fields, &Value::Object(body.settings.clone())) {
        Ok(s) => s,
        Err(problems) => return Ok(fail(SetupError::Other(problems.join("; ")))),
    };
    #[allow(clippy::cast_possible_truncation)] // a revision counter
    let revision = revision as i64;
    Ok(
        match draft_save(
            &db(&state)?,
            user_id(&principal),
            workspace_id(&principal),
            name,
            (&settings, &body.hash, draft_stage),
            revision,
        )
        .await?
        {
            Ok(d) => ok(json!({ "draft": d })),
            Err(e) => fail(e),
        },
    )
}

#[allow(clippy::too_many_lines)] // validateSetupSettings, resource by resource
/// `validateSetupSettings`: the values, with each selected resource checked again.
async fn validate_setup_settings(
    state: &Arc<AppState>,
    m: &Value,
    input: &Map<String, Value>,
    user: &str,
    workspace: Option<&str>,
) -> Result<Result<(), SetupError>, Failure> {
    let values = match validate_record_data(&fields_of(m), &Value::Object(input.clone())) {
        Ok(v) => v,
        Err(p) => return Ok(Err(SetupError::Other(p.join("; ")))),
    };
    let resources = m
        .get("setup")
        .and_then(|s| s.get("resources"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if resources.is_empty() {
        return Ok(Ok(()));
    }
    let name = m.get("name").and_then(Value::as_str).unwrap_or_default();
    let installed = find_row(&*runtime(state).await?, name).await?;
    let cap = match installed.filter(|r| r.manifest == *m) {
        Some(row) => protection::package_level(&db(state)?, &row).await?,
        // Not installed yet: what it may show once everything it asks for is agreed.
        None => effective_max_protection(
            m,
            &str_list(m.get("host"))
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        ),
    };
    let mut envs = environments(state, user, workspace).await?;
    if str_list(m.get("host")).contains(&"repos:collect") {
        envs.retain(|e| e.get("backend").and_then(Value::as_str) == Some("host"));
    }
    let conns = available_connections(state, user, workspace).await?;
    let pkg = |msg: &str| Ok(Err(SetupError::Package(msg.to_owned())));
    for r in &resources {
        let Some(setting) = r.get("setting").and_then(Value::as_str) else {
            continue;
        };
        let raw = values.get(setting);
        let chosen: Vec<String> = match raw {
            Some(Value::String(s)) => s
                .split(['\n', ','])
                .map(|x| x.trim().to_owned())
                .filter(|x| !x.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        if chosen.is_empty() {
            continue;
        }
        match r.get("kind").and_then(Value::as_str) {
            Some("environment")
                if chosen.iter().any(|id| {
                    !envs
                        .iter()
                        .any(|e| e.get("id").and_then(Value::as_str) == Some(id))
                }) =>
            {
                return pkg("The selected environment is no longer available. Choose it again.");
            }
            Some("folder")
                if chosen.iter().any(|path| {
                    !envs.iter().any(|e| {
                        str_list(e.get("roots"))
                            .iter()
                            .any(|root| path_in_environment(root, path))
                    })
                }) =>
            {
                return pkg(
                    "The selected folder is outside your environments. Open Environments & Access to add it.",
                );
            }
            Some("connection") => {
                let git = r.get("connectionKind").and_then(Value::as_str) == Some("git");
                if chosen
                    .iter()
                    .any(|id| !conns.iter().any(|c| c.id == *id && (!git || c.git)))
                {
                    return pkg(
                        "A selected connection is no longer available. Choose an existing connection or connect it in Secrets & Credentials.",
                    );
                }
            }
            Some("protection")
                if chosen.iter().any(|l| {
                    !(l.len() == 1 && (b'1'..=b'4').contains(&l.as_bytes()[0]))
                        || l.as_bytes()[0] - b'0' > cap
                }) =>
            {
                return pkg(
                    "This plugin cannot display evidence at the chosen protection level. Keep that classification and choose a compatible plugin or interface.",
                );
            }
            Some("http-grants") => {
                let Ok(Value::Object(grants)) =
                    serde_json::from_str::<Value>(raw.and_then(Value::as_str).unwrap_or(""))
                else {
                    return pkg("Choose a connection and the paths it may read.");
                };
                let required = fields_of(m).iter().any(|f| {
                    f.get("key").and_then(Value::as_str) == Some(setting)
                        && f.get("required") == Some(&Value::Bool(true))
                });
                if grants.is_empty() && required {
                    return pkg("Select at least one connection and its allowed paths.");
                }
                for (id, paths) in &grants {
                    let Some(c) = conns.iter().find(|c| c.id == *id) else {
                        return pkg("The selected connection is unavailable.");
                    };
                    let Some(list) = paths.as_array().filter(|a| {
                        !a.is_empty() && a.len() <= 100 && a.iter().all(Value::is_string)
                    }) else {
                        return pkg("A connection or its selected paths are invalid.");
                    };
                    for path in list.iter().filter_map(Value::as_str) {
                        if let Err(e) = connection_url(c, path) {
                            return Ok(Err(SetupError::Other(e.into())));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Ok(()))
}

/// `connectionUrl`: an origin-relative path inside the connection's prefix.
pub(super) fn connection_url(c: &Connection, path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains(['\\', '\r', '\n', '\0']) {
        return Err("Use an origin-relative request path");
    }
    let outside = "Request is outside the configured connection path";
    let base = url::Url::parse(&c.origin).map_err(|_| outside)?;
    let u = base.join(path).map_err(|_| outside)?;
    let decoded = super::decode_uri_component(u.path()).ok_or("Invalid request path")?;
    let prefix = c.path_prefix.strip_suffix('/').unwrap_or(&c.path_prefix);
    let lower = decoded.to_ascii_lowercase();
    if u.origin() != base.origin()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
        || decoded.contains(['\\', '\0'])
        || decoded.split('/').any(|p| p == ".." || p == ".")
        || ["%2e", "%2f", "%5c", "%25"]
            .iter()
            .any(|x| lower.contains(x))
        || (!prefix.is_empty() && decoded != prefix && !decoded.starts_with(&format!("{prefix}/")))
    {
        return Err(outside);
    }
    Ok(())
}

/// `POST /api/plugin-packages/setup/{name}/preflight`.
pub(crate) async fn preflight(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let name = name_param(&p)?;
    let body = setup_body(&body_object(&bytes)?)?;
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:admin").await? {
        return Ok(r);
    }
    let Some(manifest) = setup_manifest(&state, name, &body, user_id(&principal)).await? else {
        return Ok(fail(SetupError::Package(
            "The package changed or the preview expired. Reload setup.".into(),
        )));
    };
    Ok(
        match validate_setup_settings(
            &state,
            &manifest,
            &body.settings,
            user_id(&principal),
            workspace_id(&principal),
        )
        .await?
        {
            Ok(()) => ok(json!({
                "ok": true,
                "message": "Configuration and selected resources are compatible. No connection was contacted.",
            })),
            Err(e) => fail(e),
        },
    )
}

/// The readiness answer of a check tool's result.
pub(super) fn check_outcome(result: &Value) -> (bool, String) {
    let is_error = result.get("isError") == Some(&Value::Bool(true));
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .find(|x| x.get("type").and_then(Value::as_str) == Some("text"))
        })
        .and_then(|x| x.get("text"))
        .and_then(Value::as_str);
    let mut data = result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null);
    if data.is_null()
        && let Some(t) = text.filter(|t| !t.is_empty() && !is_error)
    {
        data = serde_json::from_str(t).unwrap_or(Value::Null);
    }
    let okay = !is_error && data.get("ok") == Some(&Value::Bool(true));
    let cut = |s: &str| s.encode_utf16().take(1000).collect::<Vec<u16>>();
    let message = match (data.get("message").and_then(Value::as_str), text) {
        (Some(m), _) => String::from_utf16_lossy(&cut(m)),
        (None, Some(t)) if is_error && !t.is_empty() => String::from_utf16_lossy(&cut(t)),
        _ => "The plugin did not confirm a successful connection.".to_owned(),
    };
    (okay, message)
}

/// `POST /api/plugin-packages/setup/{name}/check`: the declared read-only connection test.
pub(crate) async fn check_route(
    state: Arc<AppState>,
    principal: Principal,
    name: &str,
    hash: &str,
) -> Out {
    let user = user_id(&principal).to_owned();
    if limited(&format!("plugin-setup-check:{user}"), 5.0, 0.1).is_err() {
        return Ok(reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "Wait a moment before checking readiness again." }),
        ));
    }
    let rt = runtime(&state).await?;
    let Some(row) = find_row(&rt, name)
        .await?
        .filter(|r| r.enabled && r.content_hash.as_deref() == Some(hash))
    else {
        return Ok(fail(SetupError::Package(
            "Enable the reviewed package before testing its connection.".into(),
        )));
    };
    let check_decl = row
        .manifest
        .get("setup")
        .and_then(|s| s.get("check"))
        .filter(|c| !c.is_null())
        .cloned();
    let tool = check_decl
        .as_ref()
        .and_then(|c| c.get("tool"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(tool) = tool.filter(|t| tool_effect(&row.manifest, t) == Some("read")) else {
        return Ok(fail(SetupError::Package(
            "This plugin does not declare a read-only connection test.".into(),
        )));
    };
    let input = check_decl
        .as_ref()
        .and_then(|c| c.get("input"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match call_tool(
        &state,
        &rt,
        &row,
        &tool,
        &input,
        &user,
        workspace_id(&principal),
        HostCallKind::Native,
        None,
        None,
    )
    .await
    {
        Ok(result) => {
            let (okay, message) = check_outcome(&result);
            Ok(ok(
                json!({ "ok": okay, "message": message, "checkedAt": now_iso() }),
            ))
        }
        Err(CallError::Approval(m) | CallError::Other(m)) => {
            tracing::warn!(plugin = name, "Plugin setup check failed");
            Ok(fail(SetupError::Other(m)))
        }
    }
}

/// `POST /api/plugin-packages/setup/{name}/check`.
pub(crate) async fn check(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let name = name_param(&p)?.to_owned();
    let b = body_object(&bytes)?;
    let hash = b
        .get("contentHash")
        .and_then(Value::as_str)
        .filter(|h| sha256_ok(h))
        .ok_or_else(|| invalid("body"))?
        .to_owned();
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:admin").await? {
        return Ok(r);
    }
    check_route(state, principal, &name, &hash).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repo: &std::path::Path, args: &[&str]) {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(repo)
            .status();
        assert!(done.unwrap().success(), "git {args:?}");
    }

    /// The picker lists the refs and remote of a repository in the
    /// environment, starts nothing its configuration names, and refuses one
    /// that takes objects from elsewhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_picked_repository_lies_in_its_environment() {
        const ALICE: &str = "11111111-1111-4111-8111-111111111111";
        let (_pg, db) = crate::routes::plugin_host::tests::start_pg_as("setup-picker").await;
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (root, other) = (base.join("env"), base.join("other"));
        let repo = root.join("app");
        for at in [&repo, &other] {
            std::fs::create_dir_all(at).unwrap();
            git(at, &["init", "-q", "-b", "main"]);
            git(at, &["commit", "-q", "--allow-empty", "-m", "one"]);
        }
        let marker = base.join("ran");
        let monitor = format!("touch '{}'; false", marker.display());
        git(&repo, &["config", "core.fsmonitor", &monitor]);
        git(
            &repo,
            &["remote", "add", "origin", "https://h.example/org/app"],
        );
        let environments = json!([{"id": "here", "name": "Here", "userId": ALICE, "backend": "host", "enabled": true, "roots": [root]}]);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '{environments}', 'json', 'test');"
        )))
        .execute(&db)
        .await
        .unwrap();
        let native = crate::pipeline::Native::new(db, octipus_core::config::Env::default());
        let state = AppState::new(None, None).unwrap().with_native(native);
        let pick = async || {
            let (folder, repo) = (root.to_str().unwrap(), repo.to_str());
            match setup_repositories(&state, ALICE, None, "here", folder, repo).await {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(SetupError::Package(why) | SetupError::Other(why))) => Err(why),
                Err(e) => panic!("{e}"),
            }
        };
        let picked = pick().await.unwrap().to_string();
        assert!(picked.contains("\"main\""), "{picked}");
        assert!(picked.contains("/org/app.git"), "{picked}");
        assert!(!marker.exists());

        let objects = format!("{}\n", other.join(".git/objects").display());
        std::fs::write(repo.join(".git/objects/info/alternates"), objects).unwrap();
        let why = pick().await.unwrap_err();
        assert!(why.contains("outside the folders"), "{why}");
    }

    #[test]
    fn remote_paths() {
        assert_eq!(
            remote_path("git@github.com:org/repo.git").as_deref(),
            Some("/org/repo.git")
        );
        assert_eq!(
            remote_path("https://h.example/org/repo").as_deref(),
            Some("/org/repo.git")
        );
        assert_eq!(
            remote_path("http://192.168.200.243/a/b/c.git/").as_deref(),
            Some("/a/b/c.git")
        );
        assert_eq!(remote_path(""), None);
        assert_eq!(remote_path("https://h/a b/c"), None);
    }

    #[test]
    fn drafts_and_outcomes() {
        let h = format!("sha256:{}", "0".repeat(64));
        let d = json!({"revision": 1, "contentHash": h, "settings": {"a": "x", "n": 1}, "stage": "configure", "updatedAt": "t"});
        assert!(draft_ok(&d));
        let mut bad = d.clone();
        bad["settings"]["o"] = json!({});
        assert!(!draft_ok(&bad));
        let mut bad = d.clone();
        bad["revision"] = json!(0);
        assert!(!draft_ok(&bad));
        assert_eq!(draft_key("u", None, "p"), "plugin-setup:u:personal:p");
        let ok_r =
            json!({"content": [{"type": "text", "text": "{\"ok\":true,\"message\":\"fine\"}"}]});
        assert_eq!(check_outcome(&ok_r), (true, "fine".into()));
        let err = json!({"isError": true, "content": [{"type": "text", "text": "nope"}]});
        assert_eq!(check_outcome(&err), (false, "nope".into()));
        assert_eq!(
            check_outcome(&json!({})).1,
            "The plugin did not confirm a successful connection."
        );
        let b = setup_body(
            json!({"contentHash": h, "settings": {}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert!(b.preview_id.is_none());
        assert!(
            setup_body(
                json!({"contentHash": "sha256:x", "settings": {}})
                    .as_object()
                    .unwrap()
            )
            .is_err()
        );
        assert!(setup_body(json!({"contentHash": h}).as_object().unwrap()).is_err());
    }

    #[test]
    fn connection_paths() {
        let c = Connection {
            id: "c".into(),
            origin: "https://api.example".into(),
            path_prefix: "/v1/".into(),
            git: false,
        };
        assert!(connection_url(&c, "/v1/items").is_ok());
        assert!(connection_url(&c, "/v1").is_ok());
        assert!(connection_url(&c, "/v2/items").is_err());
        assert!(connection_url(&c, "//evil/v1").is_err());
        assert!(connection_url(&c, "/v1/%2e%2e/x").is_err());
        assert!(connection_url(&c, "v1").is_err());
    }
}
