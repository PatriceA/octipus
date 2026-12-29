//! `/api/plugin-host/*` (src/api/routes/plugin-host.ts): the host API of
//! plugin packages (P3r-c `8d3ae201`, absorbed by 292b58ab), and the host
//! API tokens a package's tool call carries (src/plugins/packages/host-api.ts).
//!
//! Tokens live in this process's memory only, as sha256 hashes: they never
//! outlive the call, so nothing is stored. The normal API never accepts them.

mod agent;
mod authz;
mod calendar;
mod collector;
mod connections;
pub(crate) mod credential_connections;
mod documents;
mod handlers;
mod mail;
pub(crate) mod model;
mod notes;
mod store;
mod tasks;
mod validate;
mod web;
pub(crate) use web::watched_page;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::routing::{MethodRouter, delete, get, post, put};
use base64::Engine as _;
use octipus_models::content::Content;
use octipus_tools::permissions::{Level, Permission, Rules, Scope};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::pipeline::{Failure, Native};
use crate::plugin_runtime::PluginRuntime;
use crate::{AppState, NativeRoute};

pub(crate) use model::{check_spend, check_spend_for_role};
pub(crate) use store::store_write_limit;

/// The prefix of a host API token.
pub(crate) const HOST_TOKEN_PREFIX: &str = "ocph_";
/// The longest a token lives, whatever the package's `requestTimeoutMs`.
pub(crate) const MAX_TOKEN_TTL_MS: i64 = 30_000;
/// Upper bound on live tokens; the oldest go first.
const MAX_LIVE_TOKENS: usize = 10_000;

/// `PLUGIN_HOST_WRITE_SCOPES`.
const WRITE_SCOPES: [&str; 8] = [
    "notes:write",
    "tasks:write",
    "documents:write",
    "notify",
    "store:write",
    "mail:draft",
    "mail:send",
    "calendar:write",
];
/// `PLUGIN_HOST_EXTERNAL_SCOPES`.
const EXTERNAL_SCOPES: [&str; 1] = ["mail:send"];

/// What started a call (`HostCallKind`): only calls a user started carry a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostCallKind {
    /// A tool call of the user's own agent in their session ([`crate::turn_tools`]).
    Agent,
    /// A plugin slash command the user typed ([`crate::plugin_runtime`]).
    Command,
    Page,
    Dashboard,
    Native,
    /// A schedule, an event or a context call: nobody started it, no token.
    Unattended,
}

/// The calling context of one tool call (`AgentContext` as `issueHostCallMeta` reads it).
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostCallContext<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) workspace_id: Option<&'a str>,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) kind: HostCallKind,
}

/// `HostTokenGrant`: what one live token may do.
#[derive(Debug)]
pub(crate) struct HostGrant {
    pub(crate) plugin: String,
    pub(crate) user_id: String,
    /// The workspace the call ran in; `None`: the user's default.
    pub(crate) workspace_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) scopes: Vec<String>,
    pub(crate) max_protection: u8,
    /// `protectionApprovalStamp` of the data approval when issued.
    pub(crate) data_approval: Option<String>,
    pub(crate) tool: String,
    /// `read`, `write` or `external`.
    pub(crate) effect: String,
    /// Epoch milliseconds.
    pub(crate) expires_at: i64,
    pub(crate) model_cli_tools: bool,
    /// The highest protection level this call has read (1: nothing above 1).
    pub(crate) read_level: AtomicU8,
    /// This call has sent a message (`mail:send`).
    pub(crate) mail_sent: AtomicBool,
}

impl HostGrant {
    /// What the package writes or asks: anything it read, and what the
    /// conversation that called it holds.
    pub(crate) fn content(&self) -> Content {
        Content::of_level(Some(i64::from(self.read_level()))).and(Content::of_session(
            self.session_id.as_deref().unwrap_or_default(),
        ))
    }

    pub(crate) fn read_level(&self) -> u8 {
        self.read_level.load(Ordering::Relaxed).max(1)
    }

    pub(crate) fn raise_read_level(&self, level: u8) {
        self.read_level.fetch_max(level, Ordering::Relaxed);
    }
}

/// A background agent run of a package (`agent:run`), stoppable by its tokens' revocation.
pub(crate) struct LiveRun {
    pub(crate) plugin: String,
    pub(crate) session_id: String,
    pub(crate) stop: Box<dyn Fn(&str) + Send + Sync>,
}

#[derive(Default)]
struct Live {
    /// sha256 hex of the token → (mint sequence, grant).
    tokens: HashMap<String, (u64, Arc<HostGrant>)>,
    seq: u64,
    runs: HashMap<String, LiveRun>,
}

static LIVE: LazyLock<Mutex<Live>> = LazyLock::new(Mutex::default);

fn live() -> std::sync::MutexGuard<'static, Live> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `mintHostToken`: a token for one call; `grant.expires_at` is set from `ttl_ms`.
///
/// # Errors
/// The system random source failed.
pub(crate) fn mint_host_token(
    mut grant: HostGrant,
    ttl_ms: i64,
    now: i64,
) -> Result<(String, i64), Failure> {
    let mut bytes = [0_u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| Failure::internal("no random source for a host token"))?;
    let token = format!(
        "{HOST_TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    );
    grant.expires_at = now + ttl_ms;
    let expires_at = grant.expires_at;
    let mut l = live();
    l.tokens.retain(|_, (_, g)| g.expires_at > now);
    if l.tokens.len() >= MAX_LIVE_TOKENS {
        // ponytail: O(n) scan for the oldest, only when 10 000 are live.
        if let Some(oldest) = l
            .tokens
            .iter()
            .min_by_key(|(_, (seq, _))| *seq)
            .map(|(k, _)| k.clone())
        {
            l.tokens.remove(&oldest);
        }
    }
    l.seq += 1;
    let seq = l.seq;
    l.tokens.insert(sha256_hex(&token), (seq, Arc::new(grant)));
    Ok((token, expires_at))
}

/// `verifyHostToken`: the grant of a live token bound to `plugin`, or `None`.
pub(crate) fn verify_host_token(token: &str, plugin: &str, now: i64) -> Option<Arc<HostGrant>> {
    if !token.starts_with(HOST_TOKEN_PREFIX) || token.len() > 200 {
        return None;
    }
    let key = sha256_hex(token);
    let mut l = live();
    let grant = Arc::clone(&l.tokens.get(&key)?.1);
    if grant.expires_at <= now {
        l.tokens.remove(&key);
        return None;
    }
    (grant.plugin == plugin).then_some(grant)
}

pub(crate) fn revoke_host_token(token: &str) {
    live().tokens.remove(&sha256_hex(token));
}

/// `revokePluginTokens`: every token of a package, and its background runs.
pub(crate) fn revoke_plugin_tokens(plugin: &str) {
    let mut l = live();
    l.tokens.retain(|_, (_, g)| g.plugin != plugin);
    for run in l.runs.values().filter(|r| r.plugin == plugin) {
        (run.stop)("The plugin was disabled, upgraded or removed, or its approval changed");
    }
}

pub(crate) fn track_plugin_run(job_id: &str, run: LiveRun) {
    live().runs.insert(job_id.to_owned(), run);
}

pub(crate) fn untrack_plugin_run(job_id: &str) {
    live().runs.remove(job_id);
}

/// `stopPluginRun`: false when the run does not run here.
pub(crate) fn stop_plugin_run(job_id: &str, reason: &str) -> bool {
    let l = live();
    let Some(run) = l.runs.get(job_id) else {
        return false;
    };
    (run.stop)(reason);
    true
}

/// `isPluginRunSession`.
pub(crate) fn is_plugin_run_session(session_id: Option<&str>) -> bool {
    session_id
        .filter(|s| !s.is_empty())
        .is_some_and(|s| live().runs.values().any(|r| r.session_id == s))
}

/// `grantableScopes`: declared ∩ approved, narrowed by the tool's effect.
pub(crate) fn grantable_scopes(
    declared: &[String],
    approved: &[String],
    effect: &str,
) -> Vec<String> {
    declared
        .iter()
        .filter(|s| {
            approved.contains(s)
                && (effect != "read" || !WRITE_SCOPES.contains(&s.as_str()))
                && (effect == "external" || !EXTERNAL_SCOPES.contains(&s.as_str()))
        })
        .cloned()
        .collect()
}

/// `SCOPE_TOOL_ACTION`: the built-in tool action a scope stands for.
pub(crate) fn scope_tool_action(scope: &str) -> Option<(&'static str, &'static str)> {
    Some(match scope {
        "notes:read" => ("notes", "read"),
        "notes:write" => ("notes", "write"),
        "tasks:read" => ("tasks", "read"),
        "tasks:write" => ("tasks", "write"),
        "documents:read" => ("documents", "read"),
        "documents:write" => ("documents", "export_document"),
        "web:read" => ("websearch", "fetch"),
        "connections:read" => ("connections", "read"),
        "repos:collect" => ("git", "read"),
        _ => return None,
    })
}

/// The registered tool's manifest permission for `action` (`defaultLevel`, `dangerous`).
fn manifest_permission(tool: &str, action: &str) -> Option<Permission> {
    let manifest: &'static Value = &crate::routes::tool_registry::get(tool)?.manifest;
    let p = manifest
        .get("permissions")?
        .as_array()?
        .iter()
        .find(|p| p.get("action").and_then(Value::as_str) == Some(action))?;
    let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
    Some(Permission {
        action: text("action"),
        description: text("description"),
        default_level: match p.get("defaultLevel").and_then(Value::as_str) {
            Some("ALLOW") => Level::Allow,
            Some("DENY") => Level::Deny,
            _ => Level::Ask,
        },
        dangerous: p.get("dangerous").and_then(Value::as_bool) == Some(true),
    })
}

/// `userHeldScopes`: of `scopes`, those the user holds (module on, rules do not deny).
///
/// # Errors
/// A database failure or a rule that throws.
pub(crate) async fn user_held_scopes(
    native: &Native,
    user_id: &str,
    scopes: &[String],
    session_id: Option<&str>,
    workspace_id: Option<&str>,
) -> Result<Vec<String>, Failure> {
    let settings = native.settings().current().await;
    let listed = settings
        .as_ref()
        .map(|s| s.modules_enabled.clone())
        .unwrap_or_default();
    let on: HashSet<&str> = crate::routes::tool_registry::modules_on(&listed);
    let rules = Rules::from_setting(settings.as_ref().map(|s| &s.permission_rules));
    let scope = Scope {
        user_id: user_id.to_owned(),
        session_id: session_id.unwrap_or_default().to_owned(),
        workspace_id: workspace_id.map(str::to_owned),
        email: false,
        account_authority: false,
    };
    let mut held = vec![];
    for s in scopes {
        if let Some((tool, action)) = scope_tool_action(s) {
            if !crate::routes::tool_registry::is_tool_on(tool, &on) {
                continue;
            }
            let manifest = manifest_permission(tool, action);
            let check = octipus_tools::permissions::check(
                &native.db,
                &rules,
                &scope,
                tool,
                action,
                &Map::new(),
                manifest.as_ref(),
                false,
            )
            .await
            .map_err(Failure::internal)?;
            if check.level == Level::Deny {
                continue;
            }
        }
        held.push(s.clone());
    }
    Ok(held)
}

/// `isUuidShape`.
pub(crate) fn is_uuid(s: &str) -> bool {
    crate::pipeline::workspace::is_uuid(s)
}

/// The calling session's stored level (`loadSessionLevel` + `sessionProtectionLevel`):
/// 1 without a session or a level; 4 when it cannot be read.
pub(crate) async fn session_level_of(db: &PgPool, session_id: Option<&str>) -> u8 {
    let Some(id) = session_id.filter(|s| is_uuid(s)) else {
        return 1;
    };
    match sqlx::query_scalar::<_, Option<i32>>(
        "SELECT protection_level::int FROM sessions WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    {
        Ok(stored) => stored.flatten().map_or(1, effective_level),
        Err(err) => {
            tracing::warn!(%err, session_id = id, "plugin-host: the session level could not be loaded; counted as 4");
            4
        }
    }
}

/// `effectiveProtectionLevel`: 1–4, anything else 4.
pub(crate) fn effective_level(level: i32) -> u8 {
    u8::try_from(level)
        .ok()
        .filter(|l| (1..=4).contains(l))
        .unwrap_or(4)
}

/// `raiseSessionLevel`, persisted (Rust keeps no per-process level cache).
pub(crate) async fn raise_session_level(db: &PgPool, session_id: Option<&str>, level: u8) {
    let Some(id) = session_id.filter(|s| is_uuid(s)) else {
        return;
    };
    if let Err(err) = sqlx::query(
        "UPDATE sessions SET protection_level = greatest(coalesce(protection_level, 0), $2) WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(i16::from(level))
    .execute(db)
    .await
    {
        tracing::error!(%err, session_id = id, "protection level: persisting the session level failed");
    }
}

const READ_LEVEL_PREFIX: &str = "plugin-read-level:";

/// `readLevelOf` (read-level.ts).
///
/// # Errors
/// A database failure.
pub(crate) async fn read_level_of(db: &PgPool, pkg: &str, user_id: &str) -> Result<u8, Failure> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1 LIMIT 1")
            .bind(format!("{READ_LEVEL_PREFIX}{pkg}:{user_id}"))
            .fetch_optional(db)
            .await?;
    Ok(value.map_or(1, |v| {
        crate::routes::notifications::js_parse_int(&v)
            .filter(|n| n.fract() == 0.0 && (1.0..=4.0).contains(n))
            .map_or(4, |n| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let l = n as u8;
                l
            })
    }))
}

/// `recordReadLevel`: keeps the highest.
///
/// # Errors
/// A database failure.
pub(crate) async fn record_read_level(
    db: &PgPool,
    pkg: &str,
    user_id: &str,
    level: u8,
) -> Result<(), Failure> {
    if level <= 1 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, NULL)
         ON CONFLICT (key) DO UPDATE SET value = GREATEST(kv_store.value::int, $2::int)::text",
    )
    .bind(format!("{READ_LEVEL_PREFIX}{pkg}:{user_id}"))
    .bind(level.min(4).to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// `noteHostRead`.
///
/// # Errors
/// A database failure.
pub(crate) async fn note_host_read(
    db: &PgPool,
    grant: &HostGrant,
    level: u8,
) -> Result<(), Failure> {
    grant.raise_read_level(level);
    record_read_level(db, &grant.plugin, &grant.user_id, level).await
}

/// `pluginProtectionRepository.get`: the stored data approval of `name`.
///
/// # Errors
/// A database failure, or a stored approval that does not parse.
pub(crate) async fn data_approval(db: &PgPool, name: &str) -> Result<Option<Value>, Failure> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1 LIMIT 1")
            .bind(format!("plugin-protection:{name}"))
            .fetch_optional(db)
            .await?;
    raw.map(|r| serde_json::from_str::<Value>(&r).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

/// `protectionApprovalStamp`.
pub(crate) fn approval_stamp(approval: Option<&Value>) -> Option<String> {
    let a = approval?;
    let mut connections: Vec<Value> = a
        .get("connections")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .map(|c| json!([c.get("id"), c.get("origin"), c.get("pathPrefix")]))
                .collect()
        })
        .unwrap_or_default();
    // ponytail: byte order, Node uses localeCompare; ids are ASCII slugs.
    connections.sort_by(|x, y| x[0].as_str().cmp(&y[0].as_str()));
    let text = json!([
        a.get("contentHash"),
        a.get("level"),
        connections,
        a.get("approvedBy"),
        a.get("approvedAt")
    ])
    .to_string();
    Some(sha256_hex(&text))
}

/// Revokes the call's token when dropped (`release`).
#[derive(Debug, Default)]
pub(crate) struct HostTokenRelease(Option<String>);

impl Drop for HostTokenRelease {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            revoke_host_token(&token);
        }
    }
}

/// `issueHostCallMeta`: the `host` grant for `PluginServers::call`
/// (`{token, expiresAt, scopes}`) and its release, or `None` when the call
/// gets no token.
pub(crate) async fn issue_host_call_meta(
    state: &Arc<AppState>,
    rt: &PluginRuntime,
    package: &str,
    tool: &str,
    ctx: &HostCallContext<'_>,
) -> Result<Option<(Map<String, Value>, HostTokenRelease)>, Failure> {
    // Only a call the user started: never a schedule, an event or a context call.
    if ctx.user_id.is_empty()
        || ctx.kind == HostCallKind::Unattended
        || is_plugin_run_session(ctx.session_id)
    {
        return Ok(None);
    }
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("plugin call without a database"))?;
    let err = |e: octipus_plugins::service::PluginPackageError| Failure::internal(e.to_string());
    let Some(row) = rt.svc.find_row(package).await.map_err(err)? else {
        return Ok(None);
    };
    let Some(spec) = rt.svc.server_spec(&row).await.map_err(err)? else {
        return Ok(None);
    };
    if spec.host_scopes.is_empty() {
        return Ok(None);
    }
    let Some(effect) = spec
        .tools
        .iter()
        .find(|(n, _)| n == tool)
        .map(|(_, e)| e.clone())
    else {
        return Ok(None);
    };
    let dashboard = ctx.kind == HostCallKind::Dashboard;
    let candidates: Vec<String> = grantable_scopes(&spec.host_scopes, &spec.host_scopes, &effect)
        .into_iter()
        .filter(|s| !dashboard || s == "store:read")
        .collect();
    let scopes = user_held_scopes(
        native,
        ctx.user_id,
        &candidates,
        ctx.session_id,
        ctx.workspace_id,
    )
    .await?;
    if scopes.is_empty() {
        return Ok(None);
    }
    let db = &native.db;
    let carried = if protection_on(native).await {
        session_level_of(db, ctx.session_id).await
    } else {
        1
    };
    let initial = carried.max(if ctx.kind == HostCallKind::Native {
        spec.max_protection
    } else {
        1
    });
    record_read_level(db, package, ctx.user_id, initial).await?;
    let timeout = spec
        .manifest
        .pointer("/server/requestTimeoutMs")
        .and_then(Value::as_i64)
        .unwrap_or(MAX_TOKEN_TTL_MS);
    let stamp = approval_stamp(data_approval(db, package).await?.as_ref());
    let model_cli_tools = spec.model_cli_tools && scopes.iter().any(|s| s == "model:complete");
    let (token, expires_at) = mint_host_token(
        HostGrant {
            plugin: package.to_owned(),
            user_id: ctx.user_id.to_owned(),
            workspace_id: ctx.workspace_id.map(str::to_owned),
            session_id: ctx.session_id.filter(|s| !s.is_empty()).map(str::to_owned),
            scopes: scopes.clone(),
            max_protection: spec.max_protection,
            data_approval: stamp,
            tool: tool.to_owned(),
            effect,
            expires_at: 0,
            model_cli_tools,
            read_level: AtomicU8::new(initial),
            mail_sent: AtomicBool::new(false),
        },
        timeout.min(MAX_TOKEN_TTL_MS),
        now_ms(),
    )?;
    tracing::debug!(
        pkg = package,
        tool,
        ?scopes,
        "Plugin host API token issued for a call"
    );
    let mut meta = Map::new();
    meta.insert("token".into(), Value::String(token.clone()));
    meta.insert("expiresAt".into(), Value::String(iso(expires_at)));
    meta.insert("scopes".into(), json!(scopes));
    Ok(Some((meta, HostTokenRelease(Some(token)))))
}

/// `isModuleOn('protection')`.
async fn protection_on(native: &Native) -> bool {
    let listed = native
        .settings()
        .current()
        .await
        .map(|s| s.modules_enabled.clone())
        .unwrap_or_default();
    crate::routes::tool_registry::modules_on(&listed).contains("protection")
}

/// `new Date(ms).toISOString()`.
pub(crate) fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// The 35 routes of the host API (`PLUGIN_HOST_ENDPOINTS`), at their contract paths.
// One entry per route, like `native_routes`.
#[allow(clippy::too_many_lines)]
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    use handlers as h;
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("plugin-host"),
    };
    vec![
        (
            r("GET", "/api/plugin-host/connections"),
            get(h::connections),
        ),
        (
            r("POST", "/api/plugin-host/connections/get"),
            post(h::connections_get),
        ),
        (r("GET", "/api/plugin-host/whoami"), get(h::whoami)),
        (r("GET", "/api/plugin-host/notes"), get(h::notes_list)),
        (r("POST", "/api/plugin-host/notes"), post(h::notes_create)),
        (r("GET", "/api/plugin-host/tasks"), get(h::tasks_list)),
        (r("POST", "/api/plugin-host/tasks"), post(h::tasks_create)),
        (
            r("GET", "/api/plugin-host/documents/{id}"),
            get(h::documents_read),
        ),
        (
            r("POST", "/api/plugin-host/documents"),
            post(h::documents_create),
        ),
        (
            r("PUT", "/api/plugin-host/documents/{id}"),
            put(h::documents_update),
        ),
        (r("POST", "/api/plugin-host/notify"), post(h::notify)),
        (r("POST", "/api/plugin-host/web/read"), post(h::web_read)),
        (
            r("POST", "/api/plugin-host/model/complete"),
            post(h::model_complete),
        ),
        (
            r("POST", "/api/plugin-host/agent/runs"),
            post(h::agent_start),
        ),
        (
            r("GET", "/api/plugin-host/agent/runs/{id}"),
            get(h::agent_read),
        ),
        (
            r("DELETE", "/api/plugin-host/agent/runs/{id}"),
            delete(h::agent_cancel),
        ),
        (r("GET", "/api/plugin-host/store"), get(h::store_list)),
        (r("GET", "/api/plugin-host/store/{*}"), get(h::store_get)),
        (r("PUT", "/api/plugin-host/store/{*}"), put(h::store_put)),
        (
            r("DELETE", "/api/plugin-host/store/{*}"),
            delete(h::store_delete),
        ),
        (
            r("GET", "/api/plugin-host/mail/accounts"),
            get(h::mail_accounts),
        ),
        (
            r("GET", "/api/plugin-host/mail/messages"),
            get(h::mail_list),
        ),
        (
            r("GET", "/api/plugin-host/mail/messages/{id}"),
            get(h::mail_read),
        ),
        (
            r("POST", "/api/plugin-host/mail/drafts"),
            post(h::mail_draft),
        ),
        (
            r("PUT", "/api/plugin-host/mail/drafts/{id}"),
            put(h::mail_draft_update),
        ),
        (
            r("POST", "/api/plugin-host/mail/drafts/{id}/send"),
            post(h::mail_draft_send),
        ),
        (r("POST", "/api/plugin-host/mail/send"), post(h::mail_send)),
        (
            r("GET", "/api/plugin-host/calendar/events"),
            get(h::calendar_list),
        ),
        (
            r("POST", "/api/plugin-host/calendar/events"),
            post(h::calendar_create),
        ),
        (
            r("PUT", "/api/plugin-host/calendar/events/{id}"),
            put(h::calendar_update),
        ),
        (
            r("GET", "/api/plugin-host/collector/environments"),
            get(h::collector_environments),
        ),
        (
            r("GET", "/api/plugin-host/collector/repositories"),
            get(h::collector_repositories),
        ),
        (
            r("POST", "/api/plugin-host/collector/runs"),
            post(h::collector_start),
        ),
        (
            r("GET", "/api/plugin-host/collector/runs/{id}"),
            get(h::collector_read),
        ),
        (
            r("DELETE", "/api/plugin-host/collector/runs/{id}"),
            delete(h::collector_cancel),
        ),
    ]
}

/// For `crate::hostile`.
#[cfg(test)]
pub(crate) fn hostile_page(html: &str) {
    web::hostile_input(html);
}

#[cfg(test)]
mod collector_tests;
#[cfg(test)]
mod families_tests;
#[cfg(test)]
mod inbox_tests;
#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod rc_tests;
#[cfg(test)]
pub(crate) mod tests;
