//! The heartbeat tick (`maybeRunHeartbeats`, src/core/heartbeat.ts) for the
//! process that owns the cron topic, called from [`crate::cron::state_tick`].
//!
//! Every due, enabled `heartbeat` hook of an active owner: claim its slot
//! (compare-and-set on `next_run_at`), take the hook lease
//! (`heartbeatInFlightUntil` / `heartbeatInFlightToken` on the database
//! clock), re-read it, run the cheap-first gate (disabled, quiet hours, the
//! per-user daily cap, then for a role the token quota and spend budget, the
//! role's ready tasks and the board-write grant; else the implicit task
//! dispatch for a role without its own hook; else the plain probe of due
//! tasks, unread notifications, failing pull requests, calendar and watched
//! mail), commit the gate's state fenced by the lease, record the decision
//! in `heartbeat_checks`, then:
//!   - plain heartbeat with findings: a `heartbeat_digest` notification in
//!     the same transaction, no agent turn;
//!   - role or dispatch: the hook's `spawn_agent` through
//!     [`schedule_fire::run_hook_with`] as a worker of that role on the
//!     agent host (`runRoleHeartbeat` / `runHeartbeatTask`), the `tasks`
//!     tool granted on top of the role's, the lease renewed while it runs.
//!
//! Users run four at a time; a user's hooks one after another so the daily
//! cap counts as it goes. The `gh` search is asked once per tick.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::StreamExt;
use octipus_agent::agent_manager::SpawnOptions;
use octipus_agent::service::compose::{CatalogTool, registered_root_tools, worker_global_tools};
use octipus_agent::service::{ToolExecutor, UsageContext, executed_tools, tool_sink};
use octipus_agent::{Agent, AgentError, LoopConfig};
use octipus_models::content::Content;
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_tools::ToolContext;
use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::permissions::{self, Level, Rules};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::agent_host::{AgentSettings, KeyedProvider, capabilities, is_lite, usable_window};
use crate::cron::DueHook;
use crate::schedule_fire::{self, ActionResult, Fire};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The external reads of the probe (`HeartbeatProbeDeps`), injectable so the
/// gate runs without `gh`, a calendar or a mailbox.
pub trait Probes: Send + Sync {
    /// `gh <args>` (10 s): its stdout.
    fn gh<'a>(&'a self, args: &'a [String]) -> BoxFut<'a, Result<String, String>>;
    /// `OAuthManager.getValidToken(user, provider, account)`.
    fn token<'a>(
        &'a self,
        user: &'a str,
        provider: &'a str,
        account: Option<&'a str>,
    ) -> BoxFut<'a, Option<String>>;
    /// A JSON `GET` (8 s for the calendar, 15 s for mail); non-2xx is an error.
    fn get_json<'a>(
        &'a self,
        url: String,
        headers: Vec<(&'static str, String)>,
    ) -> BoxFut<'a, Result<Value, String>>;
}

/// The real probes: the server's `gh`, the vault's OAuth tokens, HTTPS.
pub struct Live {
    state: Arc<AppState>,
    http: reqwest::Client,
}

impl Live {
    #[must_use]
    pub fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::clone(state),
            http: reqwest::Client::new(),
        }
    }
}

impl Probes for Live {
    fn gh<'a>(&'a self, args: &'a [String]) -> BoxFut<'a, Result<String, String>> {
        Box::pin(async move {
            // ponytail: Node's runGh also hardens the git env; the child env
            // here keeps only the GitHub tokens of the server's.
            let mut cmd = tokio::process::Command::new("gh");
            cmd.args(args)
                .env_clear()
                .envs(octipus_tools::git::child_env_keeping(&[
                    "GH_TOKEN",
                    "GITHUB_TOKEN",
                    "GH_ENTERPRISE_TOKEN",
                    "GITHUB_ENTERPRISE_TOKEN",
                ]))
                .kill_on_drop(true);
            let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
                .await
                .map_err(|_| "gh timed out".to_owned())?
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        })
    }

    fn token<'a>(
        &'a self,
        user: &'a str,
        provider: &'a str,
        account: Option<&'a str>,
    ) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let native = self.state.native.as_ref()?;
            let keys = native.vault_keys().await.ok()?;
            crate::oauth::OAuthManager::new(native.db.clone(), keys)
                .valid_token_for(user, provider, account)
                .await
                .ok()
                .flatten()
        })
    }

    fn get_json<'a>(
        &'a self,
        url: String,
        headers: Vec<(&'static str, String)>,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            let mut req = self.http.get(&url).timeout(Duration::from_secs(8));
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let res = req.send().await.map_err(|e| e.to_string())?;
            if !res.status().is_success() {
                return Err(format!("API {}", res.status().as_u16()));
            }
            res.json().await.map_err(|e| e.to_string())
        })
    }
}

/// `memoizeGhPerTick`: one CLI identity, so every admin shares the answer.
struct Memo<'a> {
    inner: &'a dyn Probes,
    gh: tokio::sync::Mutex<HashMap<String, Result<String, String>>>,
}

impl Probes for Memo<'_> {
    fn gh<'a>(&'a self, args: &'a [String]) -> BoxFut<'a, Result<String, String>> {
        Box::pin(async move {
            let key = args.join("\u{0}");
            // ponytail: the lock is held over the call, so concurrent users
            // wait for the one search rather than sharing a promise.
            let mut cache = self.gh.lock().await;
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
            let got = self.inner.gh(args).await;
            cache.insert(key, got.clone());
            got
        })
    }
    fn token<'a>(
        &'a self,
        user: &'a str,
        provider: &'a str,
        account: Option<&'a str>,
    ) -> BoxFut<'a, Option<String>> {
        self.inner.token(user, provider, account)
    }
    fn get_json<'a>(
        &'a self,
        url: String,
        headers: Vec<(&'static str, String)>,
    ) -> BoxFut<'a, Result<Value, String>> {
        self.inner.get_json(url, headers)
    }
}

// ── Configuration ──────────────────────────────────────────────────────────

/// `HeartbeatConfig` (`heartbeat.*`, schema defaults for a bad value).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // HeartbeatConfig's own switches
pub struct Config {
    pub enabled: bool,
    pub interval_minutes: i64,
    pub quiet_start: i64,
    pub quiet_end: i64,
    pub tz: String,
    pub max_runs_per_day: i64,
    pub probe_github: bool,
    pub probe_calendar: bool,
    pub lookahead_minutes: i64,
    pub probe_email: bool,
}

impl Config {
    async fn read(state: &AppState) -> Option<Self> {
        let snap = state.native.as_ref()?.settings().current().await?;
        let get = |k: &str| snap.service.get(&format!("heartbeat.{k}"));
        let flag = |k: &str, d: bool| match get(k) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) if s == "true" || s == "false" => s == "true",
            _ => d,
        };
        let int = |k: &str, d: i64, lo: i64, hi: i64| {
            get(k)
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
                .filter(|n| (lo..=hi).contains(n))
                .unwrap_or(d)
        };
        Some(Self {
            enabled: flag("enabled", false),
            interval_minutes: int("intervalMinutes", 60, 5, 1440),
            quiet_start: int("quietHoursStart", 22, 0, 23),
            quiet_end: int("quietHoursEnd", 7, 0, 23),
            tz: get("quietHoursTimezone")
                .and_then(Value::as_str)
                .unwrap_or("UTC")
                .to_owned(),
            max_runs_per_day: int("maxRunsPerDay", 24, 1, 288),
            probe_github: flag("probeGithub", true),
            probe_calendar: flag("probeCalendar", true),
            lookahead_minutes: int("calendarLookaheadMinutes", 60, 5, 1440),
            probe_email: flag("probeEmail", true),
        })
    }
}

/// The zone's UTC offset at the tick (UTC for a zone Postgres does not know,
/// as Node's `Intl` fallback).
// ponytail: one offset per tick; an event across a DST change in the
// lookahead window shows an hour off. chrono-tz if that matters.
#[derive(Debug, Clone, Copy)]
struct Clock {
    offset_s: i64,
}

impl Clock {
    async fn at(db: &PgPool, now: DateTime<Utc>, tz: &str) -> Self {
        let valid = regex_lite_zone(tz)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)",
            )
            .bind(tz)
            .fetch_one(db)
            .await
            .unwrap_or(false);
        let offset_s = if valid {
            sqlx::query_scalar::<_, i64>(
                "SELECT extract(epoch FROM ($1::timestamptz AT TIME ZONE $2) - ($1::timestamptz AT TIME ZONE 'UTC'))::bigint",
            )
            .bind(iso(now))
            .bind(tz)
            .fetch_one(db)
            .await
            .unwrap_or(0)
        } else {
            0
        };
        Self { offset_s }
    }
    fn local(self, t: DateTime<Utc>) -> DateTime<Utc> {
        t + chrono::Duration::seconds(self.offset_s)
    }
    fn hour(self, t: DateTime<Utc>) -> i64 {
        i64::from(chrono::Timelike::hour(&self.local(t)))
    }
    fn day_key(self, t: DateTime<Utc>) -> String {
        self.local(t).format("%Y-%m-%d").to_string()
    }
    fn hh_mm(self, iso: &str) -> String {
        DateTime::parse_from_rfc3339(iso).map_or_else(
            |_| iso.chars().skip(11).take(5).collect(),
            |t| {
                self.local(t.with_timezone(&Utc))
                    .format("%H:%M")
                    .to_string()
            },
        )
    }
}

/// A zone name, letters first (`isValidTimezone`): an offset string would be
/// read with the POSIX sign.
fn regex_lite_zone(tz: &str) -> bool {
    let mut chars = tz.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_/+-".contains(c))
}

/// `isWithinQuietHours`.
#[must_use]
pub fn within_quiet_hours(start: i64, end: i64, hour: i64) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

// ── SQL predicates (db/repositories/scoped.ts) ─────────────────────────────

/// `notInSharedWorkspace(col)`.
pub(crate) fn personal(col: &str) -> String {
    format!(
        "({col} IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {col} AND pw.kind = 'personal'))"
    )
}

const LEASE_FREE: &str =
    "(tasks.checked_out_by IS NULL OR tasks.checked_out_at < now() - interval '1800 seconds')";
const OCCURRENCE_STARTED: &str = "(tasks.repeat IS NULL OR tasks.due_at IS NULL OR (tasks.due_at AT TIME ZONE (CASE WHEN tasks.repeat->>'tz' ~ '^[A-Za-z][A-Za-z0-9_/+-]*$' THEN tasks.repeat->>'tz' ELSE 'UTC' END))::date <= (now() AT TIME ZONE (CASE WHEN tasks.repeat->>'tz' ~ '^[A-Za-z][A-Za-z0-9_/+-]*$' THEN tasks.repeat->>'tz' ELSE 'UTC' END))::date)";

/// `taskNotWaiting` scoped to the owner's personal tasks (`$1` = user).
fn not_waiting() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM tasks task_blocker WHERE task_blocker.id = ANY(tasks.blocked_by)
            AND task_blocker.id <> tasks.id AND task_blocker.status IN ('open', 'in_progress')
            AND task_blocker.user_id = $1::uuid AND {})
         AND NOT EXISTS (SELECT 1 FROM tasks task_child WHERE task_child.parent_id = tasks.id
            AND task_child.id <> tasks.id AND task_child.status IN ('open', 'in_progress')
            AND task_child.user_id = $1::uuid AND {})",
        personal("task_blocker.workspace_id"),
        personal("task_child.workspace_id")
    )
}

/// `ROLE_NAME`.
#[must_use]
pub fn is_role_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// `heartbeatRole`.
fn hook_role(cfg: &Value) -> Option<String> {
    cfg.get("role")
        .and_then(Value::as_str)
        .filter(|r| is_role_name(r))
        .map(str::to_owned)
}

/// A registered role (`Object.hasOwn(ROLE_CONFIGS, role)`), with its topic.
async fn role_topic(db: &PgPool, role: &str) -> Option<String> {
    crate::routes::roles::registry(db)
        .await
        .ok()?
        .into_iter()
        .find(|e| e.role == role && e.loaded())
        .map(|e| e.default_topic)
}

#[derive(Debug, Clone)]
struct RoleTask {
    id: String,
    title: String,
    /// It has sub-tasks. A ready task has no open one, so they are finished.
    split: bool,
}

/// The role that triages: a to-do assigned to it is broken down, handed to the
/// role that fits, or judged once its sub-tasks are finished.
const TRIAGE_ROLE: &str = "pm";
/// Triage tasks one heartbeat takes: each may become several.
const TRIAGE_PER_RUN: usize = 3;

/// `probeRoleWork`: the role's ready tasks (100 at most).
async fn probe_role_work(db: &PgPool, user: &str, role: &str) -> Result<Vec<RoleTask>, String> {
    let rows: Vec<(String, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT tasks.id::text, tasks.title,
                EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = tasks.id AND c.id <> tasks.id)
           FROM tasks
          WHERE tasks.user_id = $1::uuid AND {} AND tasks.assignee_kind = 'role' AND tasks.assignee_ref = $2
            AND tasks.status IN ('open', 'in_progress') AND {LEASE_FREE} AND {OCCURRENCE_STARTED} AND {}
          ORDER BY tasks.priority DESC, tasks.created_at ASC, tasks.id ASC LIMIT 100",
        personal("tasks.workspace_id"),
        not_waiting()
    )))
    .bind(user)
    .bind(role)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, title, split)| RoleTask { id, title, split })
        .collect())
}

/// What a heartbeat tells `role` about its `ready` tasks.
async fn work_message(db: &PgPool, role: &str, ready: &[RoleTask]) -> Result<String, String> {
    if role != TRIAGE_ROLE {
        return Ok(role_message(role, ready));
    }
    let registry = crate::routes::roles::registry(db)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let roles: Vec<String> = registry
        .iter()
        .filter(|e| e.loaded() && e.role != TRIAGE_ROLE)
        .map(|e| match e.description() {
            Some(d) => format!("- {}: {d}", e.role),
            None => format!("- {}", e.role),
        })
        .collect();
    Ok(triage_message(ready, &roles))
}

fn triage_message(ready: &[RoleTask], roles: &[String]) -> String {
    let mut lines = vec![format!(
        "Role heartbeat: you are the `{TRIAGE_ROLE}` agent. These tasks are assigned to you for triage (nothing blocks them, nobody holds them):"
    )];
    lines.extend(ready.iter().take(TRIAGE_PER_RUN).map(|t| {
        let finished = if t.split {
            " (its sub-tasks are finished)"
        } else {
            ""
        };
        format!("- {} — {}{finished}", t.id, t.title)
    }));
    if ready.len() > TRIAGE_PER_RUN {
        lines.push(format!(
            "({} more; they will come up on a later heartbeat.)",
            ready.len() - TRIAGE_PER_RUN
        ));
    }
    lines.extend(
        [
            "",
            "For each task, in order, call `checkout_task` with its id FIRST. If it refuses, skip that task. Then:",
            "- Its sub-tasks are finished: judge the result against what the task asks, from the sub-tasks and their comments. If it is met, call `complete_task` and say what was done. If not, add the missing sub-tasks as below.",
            "- It takes more than one step: create each step with `create_task` (`parentId` = this task, `assigneeKind` \"role\", `assigneeRef` = the role that fits, `blockedBy` where one must wait for another). Record the plan with `add_task_comment`, then give the task back with `checkout_task` and `release: true`. Leave it open: it returns to you when its steps are finished.",
            "- It is one step for another role: give it back with `release: true`, then hand it over with `update_task` (`assigneeKind` \"role\", `assigneeRef` = that role).",
            "- It is planning or status work of your own: do it and call `complete_task`.",
            "- It is not clear enough to plan: say what you need with `add_task_comment`, then `update_task` with `assigneeKind` \"\" so it waits for the user, unassigned.",
            "",
            "Never assign a step to yourself. The roles:",
        ]
        .map(str::to_owned),
    );
    lines.extend_from_slice(roles);
    lines.join("\n")
}

/// `renderRoleHeartbeatMessage`.
fn role_message(role: &str, ready: &[RoleTask]) -> String {
    let mut lines = vec![format!(
        "Role heartbeat: you are the `{role}` agent. These tasks are assigned to the {role} role and ready to work (nothing blocks them, nobody holds them):"
    )];
    lines.extend(
        ready
            .iter()
            .take(20)
            .map(|t| format!("- {} — {}", t.id, t.title)),
    );
    if ready.len() > 20 {
        lines.push(format!(
            "({} more; they will come up on a later heartbeat.)",
            ready.len() - 20
        ));
    }
    lines.extend(
        [
            "",
            "For each task, in order:",
            "1. Call `checkout_task` with its id FIRST. If it refuses (another agent holds it — a 409 conflict — or it is blocked), skip that task and go to the next one. Never work a task you did not check out.",
            "2. Work the task. Call `checkout_task` again on long work to renew the claim (it lapses after 30 minutes).",
            "3. Record progress with `add_task_comment` as you go, and a short summary of what you did at the end.",
            "4. When it is done, call `complete_task`. If you cannot finish it, say why in a comment and give it back with `checkout_task` and `release: true`.",
            "If every task was skipped, end the turn quietly.",
        ]
        .map(str::to_owned),
    );
    lines.join("\n")
}

/// `findStandingNote(...).body.trim()`, best-effort.
async fn standing_note(db: &PgPool, user: &str) -> String {
    let body: Option<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT body FROM notes WHERE user_id = $1::uuid AND slug = 'heartbeat' AND archived_at IS NULL AND {}
          ORDER BY workspace_id IS NULL DESC, pinned DESC, updated_at DESC LIMIT 1",
        personal("notes.workspace_id")
    )))
    .bind(user)
    .fetch_optional(db)
    .await
    .unwrap_or(None);
    js::trim(&body.flatten().unwrap_or_default()).to_owned()
}

/// `boardWritesAllowed`: may an unattended `schedule` turn write the board?
async fn board_writes_allowed(state: &AppState, db: &PgPool, user: &str) -> bool {
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    let rules = Rules::from_setting(snap.as_ref().map(|s| &s.permission_rules));
    let group = crate::routes::tasks::tool::Tasks::new(db.clone());
    let manifest = octipus_tools::ToolGroup::permissions(&group)
        .iter()
        .find(|p| p.action == "write");
    let scope = permissions::Scope {
        user_id: user.into(),
        ..Default::default()
    };
    let check = match permissions::check(
        db,
        &rules,
        &scope,
        "tasks",
        "write",
        &Map::new(),
        manifest,
        false,
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(%err, "heartbeat: tasks permission check failed (treating as not allowed)");
            return false;
        }
    };
    let caller = Caller {
        user_id: user.into(),
        attended: Some(false),
        trigger: "schedule".into(),
        role: "general".into(),
        ..Default::default()
    };
    route_approval(
        db,
        &caller,
        &ApprovalCall::bare("tasks", "write"),
        check.level,
        check.reason,
        check.source,
    )
    .await
    .is_ok_and(|r| r.route == Route::Execute)
}

/// `defaultGithubAllowed`: an admin without a stored DENY on `github/read`.
pub(crate) async fn github_allowed(state: &AppState, db: &PgPool, user: &str) -> bool {
    let admin: Option<bool> = sqlx::query_scalar("SELECT is_admin FROM users WHERE id = $1::uuid")
        .bind(user)
        .fetch_optional(db)
        .await
        .unwrap_or(None);
    if admin != Some(true) {
        return false;
    }
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    let rules = Rules::from_setting(snap.as_ref().map(|s| &s.permission_rules));
    let scope = permissions::Scope {
        user_id: user.into(),
        ..Default::default()
    };
    permissions::check(
        db,
        &rules,
        &scope,
        "github",
        "read",
        &Map::new(),
        None,
        false,
    )
    .await
    .is_ok_and(|c| c.level != Level::Deny)
}

// ── Probes (heartbeat-probes.ts, email/watch.ts) ───────────────────────────

pub const FAILING_PR_QUERY: &str = "query {
  search(query: \"is:pr is:open author:@me archived:false\", type: ISSUE, first: 30) {
    nodes {
      ... on PullRequest {
        number title url isDraft
        repository { nameWithOwner }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
    }
  }
}";

#[derive(Debug, Clone)]
struct Pr {
    repo: String,
    number: i64,
    title: String,
    url: String,
    state: String,
}

/// `parseFailingPullRequests`.
fn parse_prs(v: &Value) -> Vec<Pr> {
    let Some(nodes) = v.pointer("/data/search/nodes").and_then(Value::as_array) else {
        return Vec::new();
    };
    nodes
        .iter()
        .filter_map(|n| {
            let number = n.get("number")?.as_f64()?;
            let url = n.get("url")?.as_str()?;
            if js::truthy(n.get("isDraft").unwrap_or(&Value::Null)) {
                return None;
            }
            let state = n
                .pointer("/commits/nodes/0/commit/statusCheckRollup/state")?
                .as_str()?;
            if !matches!(state, "FAILURE" | "ERROR") {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)] // a PR number
            Some(Pr {
                repo: n
                    .pointer("/repository/nameWithOwner")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                number: number as i64,
                title: n
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                url: url.into(),
                state: state.into(),
            })
        })
        .collect()
}

/// `pullRequestKey`.
fn pr_key(p: &Pr) -> String {
    format!("{}@{}", p.url, p.state)
}

/// `probeFailingPullRequests`.
async fn failing_prs(probes: &dyn Probes) -> Result<Vec<Pr>, String> {
    let args = [
        "api".to_owned(),
        "graphql".into(),
        "-f".into(),
        format!("query={FAILING_PR_QUERY}"),
    ];
    let raw = probes.gh(&args).await?;
    serde_json::from_str(&raw)
        .map(|v| parse_prs(&v))
        .map_err(|e| e.to_string())
}

/// The failing pull requests a watched schedule compares, sorted.
pub(crate) async fn failing_pr_keys(
    state: &Arc<AppState>,
    db: &PgPool,
    user: &str,
) -> Result<Vec<String>, String> {
    if !github_allowed(state, db, user).await {
        return Err("GitHub is not readable for this user".into());
    }
    let mut keys: Vec<String> = failing_prs(&Live::new(state))
        .await?
        .iter()
        .map(pr_key)
        .collect();
    keys.sort();
    Ok(keys)
}

#[derive(Debug, Clone)]
struct Event {
    title: String,
    start: String,
    end: Option<String>,
    provider: &'static str,
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn instant(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn title_or_untitled(v: Option<&Value>) -> String {
    let t = v.and_then(Value::as_str).map(js::trim).unwrap_or_default();
    if t.is_empty() {
        "(untitled)".into()
    } else {
        t.into()
    }
}

/// `parseGoogleEvents`.
fn parse_google(v: &Value, now: DateTime<Utc>, until: DateTime<Utc>) -> Vec<Event> {
    let Some(items) = v.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|e| e.get("status").and_then(Value::as_str) != Some("cancelled"))
        .filter_map(|e| {
            let start = instant(e.pointer("/start/dateTime")?.as_str()?)?;
            (start >= now && start <= until).then(|| Event {
                title: title_or_untitled(e.get("summary")),
                start: iso(start),
                end: e
                    .pointer("/end/dateTime")
                    .and_then(Value::as_str)
                    .and_then(instant)
                    .map(iso),
                provider: "google",
            })
        })
        .collect()
}

/// `graphInstant`: a Graph `dateTimeTimeZone` as an instant (UTC only).
fn graph_instant(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let v = v?;
    let raw = v.get("dateTime")?.as_str()?;
    // Seven fractional digits down to three.
    let base = match raw.rfind('.') {
        Some(dot) if raw[dot + 1..].bytes().all(|b| b.is_ascii_digit()) && raw.len() - dot > 4 => {
            &raw[..dot + 4]
        }
        _ => raw,
    };
    let zoned = base.ends_with(['z', 'Z'])
        || base.len() > 6 && {
            let tail = &base.as_bytes()[base.len() - 6..];
            matches!(tail[0], b'+' | b'-') && tail[3] == b':'
        };
    if zoned {
        return instant(base);
    }
    if v.get("timeZone")
        .and_then(Value::as_str)
        .is_some_and(|z| !z.is_empty() && z != "UTC")
    {
        return None;
    }
    instant(&format!("{base}Z"))
}

/// `parseGraphEvents`.
fn parse_graph(v: &Value, now: DateTime<Utc>, until: DateTime<Utc>) -> Vec<Event> {
    let Some(items) = v.get("value").and_then(Value::as_array) else {
        return Vec::new();
    };
    let yes = |e: &Value, k: &str| e.get(k).is_some_and(js::truthy);
    items
        .iter()
        .filter(|e| !yes(e, "isCancelled") && !yes(e, "isAllDay"))
        .filter_map(|e| {
            let start = graph_instant(e.get("start"))?;
            (start >= now && start <= until).then(|| Event {
                title: title_or_untitled(e.get("subject")),
                start: iso(start),
                end: graph_instant(e.get("end")).map(iso),
                provider: "microsoft",
            })
        })
        .collect()
}

/// `parseCalendarKey` → `(account, id)` for `provider`.
fn calendar_key(key: &str, provider: &str) -> Option<(Option<String>, String)> {
    let (p, rest) = key.split_once(':')?;
    if p != provider {
        return None;
    }
    if let Some((account, id)) = rest.split_once(':')
        && !account.is_empty()
        && account.contains('@')
        && !id.is_empty()
    {
        return Some((Some(account.into()), id.into()));
    }
    (!rest.is_empty()).then(|| (None, rest.into()))
}

/// `probeUpcomingEvents`: events and whether a calendar could not be read.
async fn probe_calendar(
    db: &PgPool,
    probes: &dyn Probes,
    user: &str,
    now: DateTime<Utc>,
    lookahead: i64,
) -> (Vec<Event>, bool) {
    let until = now + chrono::Duration::minutes(lookahead);
    let visible: Option<Vec<String>> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT (preferences->'calendar'->'visible')::text FROM users WHERE id = $1::uuid",
    )
    .bind(user)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
    .and_then(|t| serde_json::from_str(&t).ok());
    let enc = js::encode_uri_component;
    let mut events = Vec::new();
    let mut partial = false;
    for provider in ["google", "microsoft"] {
        let targets: Vec<(Option<String>, Option<String>)> = match &visible {
            None => vec![(None, None)],
            Some(keys) => keys
                .iter()
                .filter_map(|k| calendar_key(k, provider))
                .map(|(a, id)| (a, Some(id)))
                .take(25)
                .collect(),
        };
        if targets.is_empty() {
            continue;
        }
        let Some(token) = probes.token(user, provider, None).await else {
            continue;
        };
        let mut tokens: HashMap<String, Option<String>> = HashMap::new();
        for (account, cal) in targets {
            let own = match &account {
                None => Some(token.clone()),
                Some(a) => {
                    if !tokens.contains_key(a) {
                        let t = probes.token(user, provider, Some(a)).await;
                        tokens.insert(a.clone(), t);
                    }
                    tokens.get(a).cloned().flatten()
                }
            };
            let Some(own) = own else {
                partial = true;
                continue;
            };
            let (from, to) = (enc(&iso(now)), enc(&iso(until)));
            let (url, mut headers) = if provider == "google" {
                (
                    format!(
                        "https://www.googleapis.com/calendar/v3/calendars/{}/events?timeMin={from}&timeMax={to}&singleEvents=true&orderBy=startTime&maxResults=20",
                        enc(cal.as_deref().unwrap_or("primary"))
                    ),
                    Vec::new(),
                )
            } else {
                (
                    format!(
                        "https://graph.microsoft.com/v1.0/me/{}calendarView?startDateTime={from}&endDateTime={to}&$select=subject,start,end,isAllDay,isCancelled&$orderby=start/dateTime&$top=20",
                        cal.as_deref()
                            .map(|c| format!("calendars/{}/", enc(c)))
                            .unwrap_or_default()
                    ),
                    vec![("Prefer", "outlook.timezone=\"UTC\"".to_owned())],
                )
            };
            headers.push(("Authorization", format!("Bearer {own}")));
            match probes.get_json(url, headers).await {
                Ok(v) if provider == "google" => events.extend(parse_google(&v, now, until)),
                Ok(v) => events.extend(parse_graph(&v, now, until)),
                Err(err) => {
                    tracing::debug!(%err, user, provider, "heartbeat: calendar probe failed (skipping calendar)");
                    partial = true;
                }
            }
        }
    }
    events.sort_by(|a, b| a.start.cmp(&b.start));
    (events, partial)
}

#[derive(Debug, Clone)]
struct Mail {
    provider: &'static str,
    id: String,
    subject: String,
}

const GMAIL: &str = "https://gmail.googleapis.com/gmail/v1/users/me";

/// The user's first connected mailbox and its token.
async fn mailbox(probes: &dyn Probes, user: &str) -> Option<(&'static str, String)> {
    for p in ["google", "microsoft"] {
        if let Some(t) = probes.token(user, p, None).await {
            return Some((p, t));
        }
    }
    None
}

/// The inbox mail since `start`: its id, and its subject where the listing
/// has it.
async fn list_inbox(
    probes: &dyn Probes,
    provider: &str,
    token: &str,
    start: DateTime<Utc>,
) -> Result<Vec<(String, Option<String>)>, String> {
    let auth = || vec![("Authorization", format!("Bearer {token}"))];
    Ok(if provider == "google" {
        let q = format!(
            "in:inbox after:{} -category:promotions -category:social -category:forums",
            start.timestamp()
        );
        let v = probes
            .get_json(
                format!(
                    "{GMAIL}/messages?maxResults=25&q={}",
                    js::encode_uri_component(&q)
                ),
                auth(),
            )
            .await?;
        v.get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m.get("id")?.as_str()?.to_owned(), None)))
            .collect()
    } else {
        let filter = js::encode_uri_component(&format!("receivedDateTime ge {}", iso(start)));
        let v = probes
            .get_json(
                format!(
                    "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages?$top=25&$filter={filter}&$orderby=receivedDateTime desc&$select=id,conversationId,subject,from,receivedDateTime,isRead,bodyPreview"
                ),
                auth(),
            )
            .await?;
        v.get("value")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| {
                Some((
                    m.get("id")?.as_str()?.to_owned(),
                    Some(
                        m.get("subject")
                            .and_then(Value::as_str)
                            .unwrap_or("(no subject)")
                            .to_owned(),
                    ),
                ))
            })
            .collect()
    })
}

/// Whether the inbox module is on.
async fn inbox_on(state: &AppState) -> bool {
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    snap.is_some_and(|s| {
        crate::routes::tool_registry::modules_on(&s.modules_enabled).contains("inbox")
    })
}

/// The ids of the recent inbox mail a watched schedule compares, sorted: the
/// heartbeat's window and filters.
pub(crate) async fn recent_inbox_ids(
    state: &Arc<AppState>,
    user: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    if !inbox_on(state).await {
        return Err("The inbox module is off".into());
    }
    let probes = Live::new(state);
    let (provider, token) = mailbox(&probes, user).await.ok_or("No mailbox connected")?;
    let listed = list_inbox(&probes, provider, &token, now - LOOKBACK).await?;
    let mut ids: Vec<String> = listed.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    Ok(ids)
}

/// `EMAIL_LOOKBACK_MS`: three days.
const LOOKBACK: chrono::Duration = chrono::Duration::days(3);

/// `probeNewEmail`: watched inbox mail not handled and not shown recently.
#[allow(clippy::too_many_lines, clippy::single_match_else)] // list, filter, fetch: one port
async fn probe_email(
    db: &PgPool,
    probes: &dyn Probes,
    user: &str,
    now: DateTime<Utc>,
    since: Option<&str>,
) -> Result<Vec<Mail>, String> {
    let Some((provider, token)) = mailbox(probes, user).await else {
        return Ok(Vec::new());
    };
    let floor = now - LOOKBACK;
    let start = since.and_then(instant).map_or(floor, |s| s.max(floor));
    let auth = || vec![("Authorization", format!("Bearer {token}"))];
    let listed = list_inbox(probes, provider, &token, start).await?;
    if listed.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = listed.iter().map(|(id, _)| id.clone()).collect();
    // `needsAttention` in SQL: never shown, or shown, open, under the cap and
    // not within the resurface delay.
    let blocked: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT message_id FROM email_handled
          WHERE user_id = $1::uuid AND provider = $2 AND message_id = ANY($3)
            AND (status = 'handled' OR surfaced_count >= 3
                 OR (surfaced_at IS NOT NULL AND $4::timestamptz - surfaced_at < interval '3 hours'))",
    )
    .bind(user)
    .bind(provider)
    .bind(&ids)
    .bind(iso(now))
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    let mut out = Vec::new();
    for (id, subject) in listed
        .into_iter()
        .filter(|(id, _)| !blocked.contains(id))
        .take(10)
    {
        let subject = match subject {
            Some(s) => s,
            None => {
                let m = probes
                    .get_json(
                        format!(
                            "{GMAIL}/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Date",
                            js::encode_uri_component(&id)
                        ),
                        auth(),
                    )
                    .await?;
                m.pointer("/payload/headers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|h| {
                        h.get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.eq_ignore_ascii_case("subject"))
                    })
                    .and_then(|h| h.get("value").and_then(Value::as_str))
                    .unwrap_or("(no subject)")
                    .to_owned()
            }
        };
        out.push(Mail {
            provider,
            id,
            subject,
        });
    }
    Ok(out)
}

/// `markEmailsSurfaced`.
async fn mark_surfaced(db: &PgPool, user: &str, mail: &[Mail], now: DateTime<Utc>) {
    for m in mail {
        let done = sqlx::query(
            "INSERT INTO email_handled (user_id, provider, message_id, status, surfaced_count, surfaced_at)
             VALUES ($1::uuid, $2, $3, 'surfaced', 1, $4::timestamptz)
             ON CONFLICT (user_id, provider, message_id) DO UPDATE
               SET surfaced_count = email_handled.surfaced_count + 1, surfaced_at = $4::timestamptz
               WHERE email_handled.status <> 'handled'",
        )
        .bind(user)
        .bind(m.provider)
        .bind(&m.id)
        .bind(iso(now))
        .execute(db)
        .await;
        if let Err(err) = done {
            tracing::warn!(%err, user, "heartbeat: could not mark mail surfaced");
        }
    }
}

// ── The gate ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Hb {
    id: String,
    user_id: String,
    trigger_config: Value,
    next_run_at_ms: Option<i64>,
    session_id: Option<String>,
}

type HbRow = (String, String, String, Option<i64>, Option<String>);

const HB_COLUMNS: &str = "h.id::text, h.user_id::text, h.trigger_config::text,
    floor(extract(epoch FROM h.next_run_at) * 1000)::bigint, h.session_id::text";

fn hb(r: HbRow) -> Hb {
    Hb {
        trigger_config: serde_json::from_str(&r.2).unwrap_or(Value::Null),
        id: r.0,
        user_id: r.1,
        next_run_at_ms: r.3,
        session_id: r.4,
    }
}

/// `readRunCounter`.
fn runs_on(cfg: &Value, day: &str) -> i64 {
    if cfg.get("heartbeatDayKey").and_then(Value::as_str) == Some(day) {
        #[allow(clippy::cast_possible_truncation)]
        cfg.get("heartbeatRunsToday")
            .and_then(Value::as_f64)
            .map_or(0, |n| n as i64)
    } else {
        0
    }
}

fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    })
}

/// What the gate decided, and the state the tick persists.
#[derive(Debug, Default)]
struct Gate {
    /// `Ok(message)` to run, `Err(reason)` to skip.
    decision: Option<Result<String, &'static str>>,
    runs_today: i64,
    day_key: String,
    seen: Value,
    board_permission_missing: Option<bool>,
    ready_tasks: Option<i64>,
    surfaced: Vec<Mail>,
    dispatch: Option<(String, String)>,
}

impl Gate {
    fn runs(&self) -> bool {
        matches!(self.decision, Some(Ok(_)))
    }
    fn reason(&self) -> Option<&'static str> {
        match self.decision {
            Some(Err(r)) => Some(r),
            _ => None,
        }
    }
}

struct Tick<'a> {
    state: &'a Arc<AppState>,
    db: &'a PgPool,
    cfg: &'a Config,
    clock: Clock,
    now: DateTime<Utc>,
    probes: &'a dyn Probes,
    day_key: String,
}

impl Tick<'_> {
    /// `evaluateHeartbeatGate` with the cron's lease held.
    async fn gate(&self, hook: &Hb, role: Option<&str>, user_runs: i64) -> Result<Gate, String> {
        let runs_today = runs_on(&hook.trigger_config, &self.day_key);
        let previous = hook
            .trigger_config
            .get("heartbeatSeen")
            .cloned()
            .unwrap_or(Value::Null);
        let prev_seen = json!({
            "prs": strings(previous.get("prs")).unwrap_or_default(),
            "events": strings(previous.get("events")).unwrap_or_default(),
        });
        let mut prev = prev_seen;
        for k in ["notificationCursor", "notifications", "tasks", "emails"] {
            let v = previous.get(k);
            let keep = if k == "notificationCursor" {
                v.is_some_and(js::truthy)
            } else {
                v.is_some_and(Value::is_array)
            };
            if keep && let Some(v) = v {
                prev[k] = v.clone();
            }
        }
        let skip = |reason: &'static str| Gate {
            decision: Some(Err(reason)),
            runs_today,
            day_key: self.day_key.clone(),
            seen: prev.clone(),
            ..Gate::default()
        };
        if !self.cfg.enabled {
            return Ok(skip("disabled"));
        }
        if within_quiet_hours(
            self.cfg.quiet_start,
            self.cfg.quiet_end,
            self.clock.hour(self.now),
        ) {
            return Ok(skip("quiet_hours"));
        }
        if user_runs >= self.cfg.max_runs_per_day {
            return Ok(skip("daily_cap"));
        }
        if let Some(role) = role {
            if self.over_quota(&hook.user_id).await {
                return Ok(skip("quota"));
            }
            if self.spend_paused(&hook.user_id).await {
                return Ok(skip("spend_budget"));
            }
            let ready = probe_role_work(self.db, &hook.user_id, role).await?;
            if ready.is_empty() {
                return Ok(Gate {
                    ready_tasks: Some(0),
                    ..skip("nothing_pending")
                });
            }
            let n = i64::try_from(ready.len()).unwrap_or(i64::MAX);
            if !board_writes_allowed(self.state, self.db, &hook.user_id).await {
                return Ok(Gate {
                    board_permission_missing: Some(true),
                    ready_tasks: Some(n),
                    ..skip("tasks_permission_required")
                });
            }
            let standing = standing_note(self.db, &hook.user_id).await;
            let message = [standing, work_message(self.db, role, &ready).await?]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            return Ok(Gate {
                decision: Some(Ok(message)),
                board_permission_missing: Some(false),
                ready_tasks: Some(n),
                ..skip("")
            });
        }
        if let Some((role, task)) = self.implicit_dispatch(&hook.user_id).await? {
            let mut work = Box::pin(self.gate(hook, Some(&role), user_runs)).await?;
            work.dispatch = Some((role, task));
            return Ok(work);
        }
        self.plain(hook, &prev, runs_today).await
    }

    /// `QuotaManager.willExceed(user, 'tokensPerDay', 0)`; fail-open.
    async fn over_quota(&self, user: &str) -> bool {
        let settings = AgentSettings::read(self.state).await;
        let row: Result<(Option<i64>, i64), _> = sqlx::query_as(
            "SELECT (SELECT max_tokens_per_day::bigint FROM user_quotas WHERE user_id = $1::uuid),
                    COALESCE(SUM(COALESCE(billable_tokens, total_tokens)), 0)::bigint
               FROM agents WHERE user_id = $1::uuid AND funding = 'own'
                AND created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'",
        )
        .bind(user)
        .fetch_one(self.db)
        .await;
        match row {
            Ok((own, spent)) => {
                let max = own.unwrap_or_else(|| match settings.token_budget {
                    0 => i64::MAX,
                    n => i64::try_from(n).unwrap_or(i64::MAX),
                });
                spent > max
            }
            Err(err) => {
                tracing::debug!(%err, "heartbeat: quota check unavailable (not blocking)");
                false
            }
        }
    }

    /// `checkSpend({ userId, funding: 'own', spaceId: null })` as a read:
    /// a user budget paused this period or at its limit.
    // ponytail: read-only; Node's check also stamps the pause and notifies
    // the owner once. That half comes with the spend-budget port.
    async fn spend_paused(&self, user: &str) -> bool {
        let start = "CASE WHEN b.period = 'day' THEN date_trunc('day', now() AT TIME ZONE 'UTC')
                      ELSE date_trunc('month', now() AT TIME ZONE 'UTC') END AT TIME ZONE 'UTC'";
        sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM spend_budgets b WHERE b.user_id = $1::uuid AND b.scope_kind = 'user'
               AND (COALESCE(b.paused_at >= {start}, false)
                    OR (SELECT COALESCE(SUM(c.total_cost), 0) FROM cost_log c
                         WHERE c.user_id = b.user_id AND c.funding <> 'sponsor' AND c.created_at >= {start}) >= b.limit_usd))"
        )))
        .bind(user)
        .fetch_one(self.db)
        .await
        .unwrap_or_else(|err| {
            tracing::debug!(%err, "heartbeat: spend budget check unavailable (not blocking)");
            false
        })
    }

    /// `implicitTaskDispatch`: the first ready task of a registered role
    /// without its own heartbeat hook, as `(role, task id)`.
    async fn implicit_dispatch(&self, user: &str) -> Result<Option<(String, String)>, String> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT tasks.id::text, tasks.assignee_ref FROM tasks
              WHERE tasks.user_id = $1::uuid AND {} AND tasks.assignee_kind = 'role'
                AND tasks.status IN ('open', 'in_progress') AND {LEASE_FREE} AND {OCCURRENCE_STARTED} AND {}
                AND NOT EXISTS (SELECT 1 FROM hooks hh WHERE hh.user_id = $1::uuid AND hh.trigger = 'heartbeat'
                      AND {} AND hh.trigger_config->>'role' = tasks.assignee_ref)
              ORDER BY tasks.priority DESC, tasks.created_at ASC, tasks.id ASC LIMIT 100",
            personal("tasks.workspace_id"),
            not_waiting(),
            personal("hh.workspace_id")
        )))
        .bind(user)
        .fetch_all(self.db)
        .await
        .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(None);
        }
        let registry = crate::routes::roles::registry(self.db)
            .await
            .map_err(|e| format!("{e:?}"))?;
        Ok(rows.into_iter().find_map(|(id, role)| {
            let role = role.filter(|r| is_role_name(r))?;
            registry
                .iter()
                .any(|e| e.role == role && e.loaded())
                .then_some((role, id))
        }))
    }

    /// The plain probe, the seen sets and the digest text.
    #[allow(clippy::too_many_lines)] // one port of the gate's plain branch
    async fn plain(&self, hook: &Hb, prev: &Value, runs_today: i64) -> Result<Gate, String> {
        let user = hook.user_id.as_str();
        let task_seen = strings(prev.get("tasks")).unwrap_or_default();
        let cursor = prev.get("notificationCursor");
        let due: Vec<(String, String, Option<String>, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT tasks.id::text, tasks.title, to_char(tasks.due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD'), tasks.id::text || '@' || tasks.updated_at::text
                   FROM tasks WHERE tasks.user_id = $1::uuid AND {} AND tasks.status = 'open'
                    AND (tasks.due_at <= $2::timestamptz OR (tasks.due_at IS NULL AND tasks.assignee_kind = 'role'))
                    AND {LEASE_FREE} AND {}
                    AND NOT (tasks.id::text || '@' || tasks.updated_at::text = ANY($3))
                  ORDER BY tasks.priority DESC, tasks.due_at ASC, tasks.id ASC LIMIT 50",
                personal("tasks.workspace_id"),
                not_waiting()
            )))
            .bind(user)
            .bind(iso(self.now))
            .bind(&task_seen)
            .fetch_all(self.db)
            .await
            .map_err(|e| e.to_string())?;
        let unread: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT id::text, coalesce(title, ''), type::text, created_at::text FROM notifications
                  WHERE user_id = $1::uuid AND {} AND read = false
                    AND type::text NOT IN ('agent_complete', 'heartbeat_digest')
                    AND ($2::text IS NULL OR (created_at, id) > ($2::timestamptz, $3::uuid))
                  ORDER BY created_at ASC, id ASC LIMIT 50",
                personal("notifications.workspace_id")
            )))
            .bind(user)
            .bind(cursor.and_then(|c| c.get("at")).and_then(Value::as_str))
            .bind(cursor.and_then(|c| c.get("id")).and_then(Value::as_str))
            .fetch_all(self.db)
            .await
            .map_err(|e| e.to_string())?;
        // `None`: the GitHub source could not be read this tick.
        let prs: Option<Vec<Pr>> =
            if self.cfg.probe_github && github_allowed(self.state, self.db, user).await {
                match failing_prs(self.probes).await {
                    Ok(prs) => Some(prs),
                    Err(err) => {
                        tracing::debug!(%err, "heartbeat: github probe unavailable (skipping)");
                        None
                    }
                }
            } else {
                Some(Vec::new())
            };
        let (events, partial) = if self.cfg.probe_calendar {
            probe_calendar(
                self.db,
                self.probes,
                user,
                self.now,
                self.cfg.lookahead_minutes,
            )
            .await
        } else {
            (Vec::new(), false)
        };
        let mail = if self.cfg.probe_email
            && hook.trigger_config.get("watchEmail") == Some(&Value::Bool(true))
            && inbox_on(self.state).await
        {
            let since = hook
                .trigger_config
                .get("watchEmailSince")
                .and_then(Value::as_str);
            probe_email(self.db, self.probes, user, self.now, since)
                .await
                .unwrap_or_else(|err| {
                    tracing::debug!(%err, user, "heartbeat: email probe unavailable (skipping)");
                    Vec::new()
                })
        } else {
            Vec::new()
        };

        // The seen sets, rebuilt from what the probe sees now; an unreadable
        // source keeps its previous set.
        let prev_prs = strings(prev.get("prs")).unwrap_or_default();
        let prev_events = strings(prev.get("events")).unwrap_or_default();
        let event_key = |e: &Event| format!("{}|{}|{}", e.provider, e.start, e.title);
        let current_events: Vec<String> = events.iter().map(event_key).collect();
        let mut seen = json!({
            "prs": prs.as_ref().map_or_else(|| prev_prs.clone(), |p| p.iter().map(pr_key).collect()),
            "events": if partial { dedup(prev_events.iter().chain(&current_events).cloned()) } else { current_events },
        });
        if let Some((id, _, _, at)) = unread.last() {
            seen["notificationCursor"] = json!({ "id": id, "at": at });
        } else if let Some(c) = cursor {
            seen["notificationCursor"] = c.clone();
        }
        if !due.is_empty() || prev.get("tasks").is_some() {
            // `new Map([...previous, ...current].map(key => [id, key]))`.
            let mut order: Vec<(String, String)> = Vec::new();
            for key in task_seen.iter().chain(due.iter().map(|d| &d.3)) {
                let id = key.split('@').next().unwrap_or_default().to_owned();
                match order.iter_mut().find(|(i, _)| *i == id) {
                    Some(slot) => slot.1.clone_from(key),
                    None => order.push((id, key.clone())),
                }
            }
            seen["tasks"] = json!(order.into_iter().map(|(_, k)| k).collect::<Vec<_>>());
        }
        let prev_emails = strings(prev.get("emails"));
        if !mail.is_empty() || prev_emails.is_some() {
            let all = dedup(
                prev_emails
                    .iter()
                    .flatten()
                    .cloned()
                    .chain(mail.iter().map(|m| format!("{}:{}", m.provider, m.id))),
            );
            let skip = all.len().saturating_sub(500);
            seen["emails"] = json!(all[skip..]);
        }
        let known_emails = prev_emails.unwrap_or_default();
        let new_mail: Vec<Mail> = mail
            .into_iter()
            .filter(|m| !known_emails.contains(&format!("{}:{}", m.provider, m.id)))
            .collect();
        let new_prs: Vec<Pr> = prs
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !prev_prs.contains(&pr_key(p)))
            .collect();
        let new_events: Vec<Event> = events
            .into_iter()
            .filter(|e| !prev_events.contains(&event_key(e)))
            .collect();
        let base = Gate {
            runs_today,
            day_key: self.day_key.clone(),
            seen,
            ..Gate::default()
        };
        if due.is_empty()
            && unread.is_empty()
            && new_prs.is_empty()
            && new_events.is_empty()
            && new_mail.is_empty()
        {
            return Ok(Gate {
                decision: Some(Err("nothing_pending")),
                ..base
            });
        }
        // `renderChecklist({ ...probe, newEmails: [] }, tz)` then the mail lines.
        let mut lines = Vec::new();
        if !new_events.is_empty() {
            lines.push(format!(
                "Starting soon ({}, times in {}):",
                new_events.len(),
                self.cfg.tz
            ));
            for e in &new_events {
                let until = e
                    .end
                    .as_deref()
                    .map(|end| format!(" (until {})", self.clock.hh_mm(end)))
                    .unwrap_or_default();
                lines.push(format!(
                    "- {} {}{until}",
                    self.clock.hh_mm(&e.start),
                    e.title
                ));
            }
        }
        if !new_prs.is_empty() {
            lines.push(format!(
                "Pull requests with failing checks ({}):",
                new_prs.len()
            ));
            for p in &new_prs {
                lines.push(format!("- {}#{} {} — {}", p.repo, p.number, p.title, p.url));
            }
        }
        if !due.is_empty() {
            let label = if due.iter().any(|d| d.2.is_none()) {
                "Pending tasks"
            } else {
                "Due tasks"
            };
            lines.push(format!("{label} ({}):", due.len()));
            for (_, title, at, _) in &due {
                let when = at
                    .as_ref()
                    .map(|d| format!(" (due {d})"))
                    .unwrap_or_default();
                lines.push(format!("- {title}{when}"));
            }
        }
        if !unread.is_empty() {
            lines.push(format!("Unread notifications ({}):", unread.len()));
            for (_, title, kind, _) in &unread {
                lines.push(format!("- [{kind}] {title}"));
            }
        }
        if !new_mail.is_empty() {
            lines.push(format!("New email ({}):", new_mail.len()));
            lines.extend(new_mail.iter().map(|m| format!("- {}", m.subject)));
        }
        Ok(Gate {
            decision: Some(Ok(lines.join("\n"))),
            surfaced: new_mail,
            ..base
        })
    }
}

fn dedup(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.filter(|i| seen.insert(i.clone())).collect()
}

// ── Leases ─────────────────────────────────────────────────────────────────

/// `LEASE_BOOT_ID`: new every process start.
fn boot_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// `leaseInstanceId`: the explicit, stable `OCTIPUS_INSTANCE_ID`, or none.
fn lease_instance_id() -> Option<String> {
    std::env::var("OCTIPUS_INSTANCE_ID")
        .ok()
        .map(|i| {
            i.trim()
                .replace('|', "_")
                .trim_start_matches('~')
                .to_owned()
        })
        .filter(|i| !i.is_empty())
}

/// `newLeaseToken`: `<instance>|<boot>|<random>`.
fn lease_token() -> String {
    let instance = lease_instance_id().unwrap_or_else(|| {
        format!(
            "~host:{}",
            std::env::var("HOSTNAME")
                .ok()
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| "unknown".into())
                .replace('|', "_")
        )
    });
    format!("{instance}|{}|{}", boot_id(), uuid::Uuid::new_v4())
}

/// `roleTurnLeaseMs`: the turn timeout (an hour when 0) plus ten minutes.
async fn lease_ms(state: &AppState) -> i64 {
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    let turn = snap
        .as_ref()
        .and_then(|s| s.service.get("agent.defaultTimeout"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
        .unwrap_or(3_600_000);
    (if turn > 0 { turn } else { 3_600_000 }) + 600_000
}

/// `leaseRenewIntervalMs`.
#[must_use]
pub fn renew_every_ms(ttl_ms: i64) -> i64 {
    (ttl_ms / 3).clamp(60_000, 600_000)
}

/// `clearStaleRoleTurnLeases` at boot, before the cron loop can claim: the
/// role heartbeat leases left by turns that died with a previous run. `all`
/// (embedded Postgres, or `OCTIPUS_SINGLE_PROCESS=1`) clears every lease;
/// otherwise only this `OCTIPUS_INSTANCE_ID`'s leases from other boots, and
/// none without one (they lapse by TTL). Returns the number cleared.
///
/// # Errors
///
/// The update failed (Node's caller logs it; the leases lapse on their own).
pub async fn clear_stale_role_turn_leases(db: &PgPool, all: bool) -> Result<u64, sqlx::Error> {
    let instance = lease_instance_id();
    if !all && instance.is_none() {
        return Ok(0);
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "UPDATE hooks SET trigger_config = trigger_config - 'heartbeatInFlightUntil' - 'heartbeatInFlightToken'
          WHERE trigger = 'heartbeat' AND CASE WHEN $1
            THEN (trigger_config->>'heartbeatInFlightToken') IS NOT NULL OR (trigger_config->>'heartbeatInFlightUntil') IS NOT NULL
            ELSE split_part(trigger_config->>'heartbeatInFlightToken', '|', 1) = $2
             AND split_part(trigger_config->>'heartbeatInFlightToken', '|', 2) <> $3 END
         RETURNING id::text",
    )
    .bind(all)
    .bind(instance.as_deref())
    .bind(boot_id())
    .fetch_all(db)
    .await?;
    if !ids.is_empty() {
        tracing::info!(hook_ids = ?ids, all, "Cleared stale role heartbeat leases from a previous run");
    }
    Ok(ids.len() as u64)
}

async fn claim_lease(db: &PgPool, hook: &str, ttl_ms: i64) -> Result<Option<String>, sqlx::Error> {
    let token = lease_token();
    #[allow(clippy::cast_precision_loss)]
    let won: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET trigger_config = trigger_config || jsonb_build_object(
                'heartbeatInFlightUntil', to_jsonb(now() + $2::float8 * interval '1 millisecond'),
                'heartbeatInFlightToken', $3::text)
          WHERE id = $1::uuid AND ((trigger_config->>'heartbeatInFlightUntil') IS NULL
                OR (trigger_config->>'heartbeatInFlightUntil')::timestamptz <= now())
         RETURNING 1",
    )
    .bind(hook)
    .bind(ttl_ms as f64)
    .bind(&token)
    .fetch_optional(db)
    .await?;
    Ok(won.map(|_| token))
}

async fn renew_lease(
    db: &PgPool,
    hook: &str,
    token: &str,
    ttl_ms: i64,
) -> Result<bool, sqlx::Error> {
    #[allow(clippy::cast_precision_loss)]
    let held: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET trigger_config = jsonb_set(trigger_config, '{heartbeatInFlightUntil}',
                to_jsonb(now() + $3::float8 * interval '1 millisecond'))
          WHERE id = $1::uuid AND trigger_config->>'heartbeatInFlightToken' = $2 RETURNING 1",
    )
    .bind(hook)
    .bind(token)
    .bind(ttl_ms as f64)
    .fetch_optional(db)
    .await?;
    Ok(held.is_some())
}

async fn release_lease(db: &PgPool, hook: &str, token: &str) {
    let done = sqlx::query(
        "UPDATE hooks SET trigger_config = trigger_config - 'heartbeatInFlightUntil' - 'heartbeatInFlightToken'
          WHERE id = $1::uuid AND trigger_config->>'heartbeatInFlightToken' = $2",
    )
    .bind(hook)
    .bind(token)
    .execute(db)
    .await;
    if let Err(err) = done {
        tracing::warn!(%err, hook_id = hook, "Heartbeat lease release failed (it lapses on its own)");
    }
}

/// `recordHeartbeatCheck`: measurement only.
async fn record_check(db: &PgPool, hook: &Hb, now: DateTime<Utc>, gate: &Gate) {
    let done = sqlx::query(
        "INSERT INTO heartbeat_checks (hook_id, user_id, checked_at, ran, reason, ready_tasks)
         VALUES ($1::uuid, $2::uuid, $3::timestamptz, $4, $5, $6)",
    )
    .bind(&hook.id)
    .bind(&hook.user_id)
    .bind(iso(now))
    .bind(gate.runs())
    .bind(gate.reason())
    .bind(gate.ready_tasks.and_then(|n| i32::try_from(n).ok()))
    .execute(db)
    .await;
    if let Err(err) = done {
        tracing::warn!(%err, hook_id = %hook.id, "Heartbeat decision not recorded");
    }
}

/// `NotificationService.notify` as far as it writes: the stored row.
// ponytail: no live push to connected clients (`publishStored`); the gateway
// owns that (plan item 3j).
async fn notify(
    db: &PgPool,
    user: &str,
    kind: &str,
    title: &str,
    body: &str,
    meta: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, NULL, $2, $3, $4, $5::jsonb)",
    )
    .bind(user)
    .bind(kind)
    .bind(title)
    .bind(body)
    .bind(meta.to_string())
    .execute(db)
    .await?;
    Ok(())
}

// ── The tick ───────────────────────────────────────────────────────────────

/// `maybeRunHeartbeats` at `now`. The handles are the turns it handed off
/// (for tests; the tick does not wait for them).
///
/// # Errors
/// The candidate read; a failing hook is logged and the others go on.
pub async fn maybe_run(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
    probes: &dyn Probes,
) -> Result<Vec<tokio::task::JoinHandle<()>>, String> {
    let Some(native) = state.native.as_ref() else {
        return Ok(Vec::new());
    };
    let db = &native.db;
    let Some(cfg) = Config::read(state).await else {
        return Ok(Vec::new());
    };
    if !cfg.enabled {
        return Ok(Vec::new());
    }
    let rows: Vec<HbRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {HB_COLUMNS} FROM hooks h
          WHERE h.trigger = 'heartbeat' AND h.is_enabled
            AND h.user_id IN (SELECT id FROM users WHERE is_active)"
    )))
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let candidates: Vec<Hb> = rows.into_iter().map(hb).collect();
    let now_ms = now.timestamp_millis();
    let due: Vec<&Hb> = candidates
        .iter()
        .filter(|h| h.next_run_at_ms.is_none_or(|n| n <= now_ms))
        .collect();
    if due.is_empty() {
        return Ok(Vec::new());
    }
    let clock = Clock::at(db, now, &cfg.tz).await;
    let day_key = clock.day_key(now);
    let user_runs: Mutex<HashMap<String, i64>> = Mutex::new(HashMap::new());
    for h in &candidates {
        *user_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(h.user_id.clone())
            .or_default() += runs_on(&h.trigger_config, &day_key);
    }
    let mut by_user: Vec<(String, Vec<Hb>)> = Vec::new();
    for h in due {
        match by_user.iter_mut().find(|(u, _)| *u == h.user_id) {
            Some((_, list)) => list.push(h.clone()),
            None => by_user.push((h.user_id.clone(), vec![h.clone()])),
        }
    }
    let memo = Memo {
        inner: probes,
        gh: tokio::sync::Mutex::default(),
    };
    let tick = Tick {
        state,
        db,
        cfg: &cfg,
        clock,
        now,
        probes: &memo,
        day_key,
    };
    let handles: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::default();
    futures_util::stream::iter(by_user)
        .for_each_concurrent(4, |(_, hooks)| {
            let (tick, user_runs, handles) = (&tick, &user_runs, &handles);
            async move {
                for hook in hooks {
                    match tick.process(hook.clone(), user_runs).await {
                        Ok(Some(h)) => handles
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(h),
                        Ok(None) => {}
                        Err(err) => {
                            tracing::error!(%err, hook_id = %hook.id, "Heartbeat processing failed");
                        }
                    }
                }
            }
        })
        .await;
    let pruned = sqlx::query(
        "DELETE FROM heartbeat_checks WHERE checked_at < $1::timestamptz - interval '14 days'",
    )
    .bind(iso(now))
    .execute(db)
    .await;
    if let Err(err) = pruned {
        tracing::warn!(%err, "Old heartbeat decisions could not be pruned");
    }
    Ok(handles.into_inner().unwrap_or_else(PoisonError::into_inner))
}

impl Tick<'_> {
    /// `processHook`.
    #[allow(clippy::too_many_lines)] // one port of processHook
    async fn process(
        &self,
        hook: Hb,
        user_runs: &Mutex<HashMap<String, i64>>,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, String> {
        let db = self.db;
        let err = |e: sqlx::Error| e.to_string();
        let interval = hook
            .trigger_config
            .get("intervalMinutes")
            .and_then(Value::as_i64)
            .filter(|m| (5..=1440).contains(m))
            .unwrap_or(self.cfg.interval_minutes);
        let next = self.now + chrono::Duration::minutes(interval);
        let claimed: Option<i32> = sqlx::query_scalar(
            "UPDATE hooks SET next_run_at = $2::timestamptz, updated_at = $3::timestamptz
              WHERE id = $1::uuid AND CASE WHEN $4::bigint IS NULL THEN next_run_at IS NULL
                ELSE date_trunc('milliseconds', next_run_at) = timestamptz 'epoch' + $4::bigint * interval '1 millisecond' END
             RETURNING 1",
        )
        .bind(&hook.id)
        .bind(iso(next))
        .bind(iso(self.now))
        .bind(hook.next_run_at_ms)
        .fetch_optional(db)
        .await
        .map_err(err)?;
        if claimed.is_none() {
            tracing::debug!(hook_id = %hook.id, "Heartbeat slot moved since this tick read it; leaving it to the next tick");
            return Ok(None);
        }
        let ttl = lease_ms(self.state).await;
        let Some(token) = claim_lease(db, &hook.id, ttl).await.map_err(err)? else {
            let gate = Gate {
                decision: Some(Err("in_flight")),
                ..Gate::default()
            };
            record_check(db, &hook, self.now, &gate).await;
            return Ok(None);
        };
        let outcome = self.gated(hook.clone(), &token, user_runs).await;
        match outcome {
            Ok(Some(turn)) => Ok(Some(turn)),
            other => {
                release_lease(db, &hook.id, &token).await;
                other
            }
        }
    }

    /// The part of `processHook` under the lease; `Some` when a turn was
    /// handed off (it releases the lease itself).
    #[allow(clippy::too_many_lines)] // one port of processHook's commit and hand-off
    async fn gated(
        &self,
        hook: Hb,
        token: &str,
        user_runs: &Mutex<HashMap<String, i64>>,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, String> {
        let db = self.db;
        let err = |e: sqlx::Error| e.to_string();
        let fresh: Option<HbRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {HB_COLUMNS} FROM hooks h JOIN users u ON u.id = h.user_id
              WHERE h.id = $1::uuid AND u.is_active AND h.is_enabled AND h.trigger = 'heartbeat' LIMIT 1"
        )))
        .bind(&hook.id)
        .fetch_optional(db)
        .await
        .map_err(err)?;
        let Some(hook) = fresh.map(hb) else {
            return Ok(None);
        };
        let configs: Vec<String> = sqlx::query_scalar(
            "SELECT trigger_config::text FROM hooks WHERE user_id = $1::uuid AND trigger = 'heartbeat'",
        )
        .bind(&hook.user_id)
        .fetch_all(db)
        .await
        .map_err(err)?;
        let recorded: i64 = configs
            .iter()
            .filter_map(|c| serde_json::from_str::<Value>(c).ok())
            .map(|c| runs_on(&c, &self.day_key))
            .sum();
        let counted = user_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&hook.user_id)
            .copied()
            .unwrap_or(0);
        let role = hook_role(&hook.trigger_config);
        let gate = self
            .gate(&hook, role.as_deref(), counted.max(recorded))
            .await?;
        let runs_today = gate.runs_today + i64::from(gate.runs());
        if gate.runs() {
            *user_runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(hook.user_id.clone())
                .or_default() += 1;
        }
        let mut state = json!({
            "heartbeatDayKey": gate.day_key,
            "heartbeatRunsToday": runs_today,
            "heartbeatSeen": gate.seen,
        });
        let notify_permission = gate.board_permission_missing == Some(true)
            && hook.trigger_config.get("heartbeatPermissionNotified") != Some(&Value::Bool(true));
        if let Some(missing) = gate.board_permission_missing {
            state["heartbeatPermissionNotified"] = json!(missing);
        }
        let digest = match &gate.decision {
            Some(Ok(m)) if role.is_none() && gate.dispatch.is_none() => Some(m.clone()),
            _ => None,
        };
        let mut tx = db.begin().await.map_err(err)?;
        if let Some(body) = &digest {
            sqlx::query(
                "INSERT INTO notifications (user_id, type, title, body, metadata)
                 VALUES ($1::uuid, 'heartbeat_digest', 'Heartbeat update', $2, $3::jsonb)",
            )
            .bind(&hook.user_id)
            .bind(body)
            .bind(json!({ "hookId": hook.id }).to_string())
            .execute(&mut *tx)
            .await
            .map_err(err)?;
        }
        let fenced: Option<i32> = sqlx::query_scalar(
            "UPDATE hooks SET trigger_config = trigger_config || $2::jsonb, updated_at = $4::timestamptz
              WHERE id = $1::uuid AND is_enabled AND trigger_config->>'heartbeatInFlightToken' = $3
                AND (trigger_config->>'heartbeatInFlightUntil')::timestamptz > now()
             RETURNING 1",
        )
        .bind(&hook.id)
        .bind(state.to_string())
        .bind(token)
        .bind(iso(self.now))
        .fetch_optional(&mut *tx)
        .await
        .map_err(err)?;
        if fenced.is_none() {
            return Err("Heartbeat lease lost before committing findings".into());
        }
        tx.commit().await.map_err(err)?;

        if notify_permission {
            let r = role
                .clone()
                .or_else(|| gate.dispatch.as_ref().map(|d| d.0.clone()))
                .unwrap_or_else(|| "assigned".into());
            let sent = notify(
                db,
                &hook.user_id,
                "heartbeat_permission_required",
                &format!("The {r} agent has tasks ready but cannot work them"),
                &format!("Its heartbeat found tasks assigned to the {r} role, but writing to the task board (tasks → write) needs your approval, and a heartbeat runs with nobody there to approve it. Allow tasks → write in the permission settings to let it check out, comment on and complete tasks; until then it stays idle."),
                &json!({ "hookId": hook.id, "role": r }),
            )
            .await;
            if let Err(e) = sent {
                tracing::warn!(err = %e, hook_id = %hook.id, "heartbeat: could not send the permission notice");
            }
        }
        record_check(db, &hook, self.now, &gate).await;
        if gate.runs() && !gate.surfaced.is_empty() {
            mark_surfaced(db, &hook.user_id, &gate.surfaced, self.now).await;
        }
        if digest.is_some() {
            tracing::info!(hook_id = %hook.id, user_id = %hook.user_id, "Heartbeat notification recorded; no agent or chat started");
            return Ok(None);
        }
        let Some(Ok(message)) = gate.decision else {
            tracing::debug!(hook_id = %hook.id, reason = ?gate.reason(), "Heartbeat skipped");
            return Ok(None);
        };
        Ok(Some(
            self.hand_off(hook, message, gate.dispatch, token.to_owned())
                .await,
        ))
    }

    /// `triggerHook(hook.id, { type: 'heartbeat' }, context)` with the lease
    /// held and renewed until the turn ends.
    async fn hand_off(
        &self,
        hook: Hb,
        message: String,
        dispatch: Option<(String, String)>,
        token: String,
    ) -> tokio::task::JoinHandle<()> {
        let (state, db, now) = (Arc::clone(self.state), self.db.clone(), self.now);
        let ttl = lease_ms(self.state).await;
        let cancel = CancellationToken::new();
        let renew = {
            let (db, id, token, cancel) =
                (db.clone(), hook.id.clone(), token.clone(), cancel.clone());
            let every = Duration::from_millis(u64::try_from(renew_every_ms(ttl)).unwrap_or(60_000));
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(every);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    match renew_lease(&db, &id, &token, ttl).await {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::warn!(hook_id = %id, "Role heartbeat lease lost while the turn runs");
                            cancel.cancel();
                            return;
                        }
                        Err(err) => {
                            tracing::warn!(%err, hook_id = %id, "Role heartbeat lease renewal failed");
                        }
                    }
                }
            })
        };
        tracing::info!(hook_id = %hook.id, user_id = %hook.user_id, role = ?hook_role(&hook.trigger_config).or_else(|| dispatch.as_ref().map(|d| d.0.clone())), "Heartbeat task work triggered");
        tokio::spawn(async move {
            if let Err(err) = trigger(&state, &db, &hook, &message, dispatch, now, cancel).await {
                tracing::error!(%err, hook_id = %hook.id, "Heartbeat run failed");
            }
            renew.abort();
            release_lease(&db, &hook.id, &token).await;
        })
    }
}

/// `triggerHook` → `runHook` → `executeSpawnAgent` for a gated heartbeat.
async fn trigger(
    state: &Arc<AppState>,
    db: &PgPool,
    gated: &Hb,
    message: &str,
    dispatch: Option<(String, String)>,
    now: DateTime<Utc>,
    cancel: CancellationToken,
) -> Result<(), String> {
    let Some((hook, trigger)) = schedule_fire::enabled_hook(db, &gated.id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if trigger != "heartbeat" {
        return Ok(());
    }
    let ctx = json!({
        "message": {
            "id": format!("heartbeat-{}-{}", hook.id, now.timestamp_millis()),
            "channelType": "api",
            "channelId": hook.user_id,
            "userId": hook.user_id,
            "content": message,
            "timestamp": iso(now),
        },
    });
    let fire = Fire {
        trigger_type: "heartbeat",
        manual_test: false,
    };
    let Some(native) = state.native.as_ref() else {
        return Ok(());
    };
    let env = native.settings().env();
    schedule_fire::run_hook_with(db, &hook, fire, &ctx, || async {
        if hook.action != "spawn_agent" {
            return schedule_fire::execute_action(
                db,
                env,
                &hook.action,
                &hook.action_config,
                &ctx,
                now,
            )
            .await;
        }
        Box::pin(spawn_agent(
            state,
            db,
            &hook,
            gated.session_id.as_deref(),
            &ctx,
            dispatch,
            now,
            cancel,
        ))
        .await
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn refused(error: impl Into<String>) -> ActionResult {
    ActionResult {
        success: false,
        data: None,
        error: Some(error.into()),
    }
}

fn skipped(why: &str) -> ActionResult {
    ActionResult {
        success: true,
        data: Some(json!({ "skipped": why })),
        error: None,
    }
}

/// `executeSpawnAgent`'s heartbeat branch.
#[allow(clippy::too_many_arguments)]
async fn spawn_agent(
    state: &Arc<AppState>,
    db: &PgPool,
    hook: &DueHook,
    session: Option<&str>,
    ctx: &Value,
    dispatch: Option<(String, String)>,
    now: DateTime<Utc>,
    cancel: CancellationToken,
) -> ActionResult {
    crate::schedule_actions::stops(&cancel);
    let own_role = hook_role(&hook.trigger_config);
    let message = ctx
        .pointer("/message/content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some((role, task)) = dispatch {
        if own_role.is_some() {
            return refused("Heartbeat role configuration changed before dispatch");
        }
        return Box::pin(run_task(state, db, &hook.user_id, &role, &task, cancel)).await;
    }
    let Some(role) = own_role else {
        return refused(
            "Personal heartbeat checks run in the background, not as chat or General turns",
        );
    };
    if role_topic(db, &role).await.is_none() {
        return refused(format!("Unknown role \"{role}\" on heartbeat hook"));
    }
    let session = match hook_session(db, hook, session, &role).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return refused(format!(
                "Hook {} was deleted before its first run started",
                hook.id
            ));
        }
        Err(e) => return refused(e),
    };
    // A role set to work its tasks through a pipeline template runs one task
    // per turn as a pipeline run (core/tasks/role-pipelines.ts).
    if let Some(template) = hook
        .trigger_config
        .get("pipelineTemplate")
        .and_then(Value::as_str)
        .filter(|t| !js::trim(t).is_empty())
    {
        return run_role_pipeline(state, db, hook, &role, template, &session, cancel).await;
    }
    let workspace: Option<String> =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id = $1::uuid")
            .bind(&session)
            .fetch_optional(db)
            .await
            .unwrap_or(None)
            .flatten();
    let prompt = schedule_fire::interpolate(
        hook.action_config
            .get("agentPrompt")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        ctx,
        now,
    );
    let task = [prompt.as_str(), message]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let topic = hook
        .action_config
        .get("agentTopic")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    run_worker(
        state,
        db,
        &role,
        &session,
        &hook.user_id,
        workspace,
        &task,
        topic,
        cancel,
    )
    .await
}

/// `resolveOwnedHookSessionId` + `persistHookSessionId` for a heartbeat: the
/// hook's own session when the owner holds it, else a new automation session
/// saved on the hook (a concurrent first run's wins).
async fn hook_session(
    db: &PgPool,
    hook: &DueHook,
    stored: Option<&str>,
    role: &str,
) -> Result<Option<String>, String> {
    let err = |e: sqlx::Error| e.to_string();
    if let Some(id) = stored {
        let own: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid)",
        )
        .bind(id)
        .bind(&hook.user_id)
        .fetch_one(db)
        .await
        .map_err(err)?;
        if own {
            return Ok(Some(id.to_owned()));
        }
    }
    let minted = create_session(db, &hook.user_id, None, &format!("{role} task worker")).await?;
    let saved: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET session_id = $2::uuid WHERE id = $1::uuid AND (session_id IS NULL OR session_id IS NOT DISTINCT FROM $3::uuid) RETURNING 1",
    )
    .bind(&hook.id)
    .bind(&minted)
    .bind(stored)
    .fetch_optional(db)
    .await
    .map_err(err)?;
    if saved.is_some() {
        return Ok(Some(minted));
    }
    let _ = sqlx::query("DELETE FROM sessions WHERE id = $1::uuid")
        .bind(&minted)
        .execute(db)
        .await;
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT session_id::text FROM hooks WHERE id = $1::uuid",
    )
    .bind(&hook.id)
    .fetch_optional(db)
    .await
    .map(Option::flatten)
    .map_err(err)
}

/// `sessionRepository.createAutomation` on the `heartbeat` channel.
async fn create_session(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
    title: &str,
) -> Result<String, String> {
    sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, kind, room_visibility)
         VALUES ($1::uuid, $2::uuid, 'heartbeat', $1, $3, 'automation', NULL) RETURNING id::text",
    )
    .bind(user)
    .bind(workspace)
    .bind(title)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())
}

/// `runRoleHeartbeat` / `spawnWorker(role, ...)` with `extraToolIds: ['tasks']`,
/// unattended, on the agent host: the role's registered tools plus `tasks`
/// and the worker globals, the role's prompt, its topic's model.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_worker(
    state: &Arc<AppState>,
    db: &PgPool,
    role: &str,
    session: &str,
    user: &str,
    workspace: Option<String>,
    task: &str,
    topic: Option<String>,
    cancel: CancellationToken,
) -> ActionResult {
    let Some(host) = state.agents.get() else {
        return refused("agent runtime not ready");
    };
    let Some(default_topic) = role_topic(db, role).await else {
        return refused(format!("Unknown role \"{role}\" on heartbeat hook"));
    };
    let role_row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT tool_ids::text, system_prompt_template FROM roles WHERE role = $1")
            .bind(role)
            .fetch_optional(db)
            .await
            .unwrap_or(None);
    let (tool_ids, system): (Vec<String>, String) = role_row.map_or_else(
        || (Vec::new(), String::new()),
        |(ids, sys)| {
            (
                serde_json::from_str(&ids).unwrap_or_default(),
                sys.unwrap_or_default(),
            )
        },
    );
    let system = match crate::workspace_project::instructions(db, session).await {
        Ok(instructions) => system + &instructions,
        Err(e) => return refused(e),
    };
    let system = match crate::selected_skills::block(state, user, session, &[]).await {
        Ok(skills) => system + &skills,
        Err(e) => return refused(e),
    };
    // ponytail: Node lists the role's registered tool ids from ROLE_CONFIGS
    // and composes persona, critical rules and skills into the prompt; here
    // the `roles` row's ids and template.
    let registry_ids = crate::routes::roles::registry(db)
        .await
        .ok()
        .and_then(|r| r.into_iter().find(|e| e.role == role).map(|e| e.tool_ids))
        .unwrap_or_default();
    let mut allowed_ids: HashSet<String> = tool_ids.into_iter().chain(registry_ids).collect();
    allowed_ids.insert("tasks".into());
    let topic = topic.unwrap_or(default_topic);
    let registry = ModelRegistry::new(db.clone());
    let who = Requester {
        user_id: Some(user),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace: workspace.as_deref(),
        role: Some(role),
    };
    let row = match resolve_by_topic(&registry, &|_| false, who, &topic, false, true).await {
        Ok(Some(r)) => r,
        Ok(None) => return refused(format!("No model bound to topic '{topic}'")),
        Err(e) => return refused(e.to_string()),
    };
    // The hook runs its owner's task: the context hooks run against it as
    // for any agent start (channel `heartbeat`), before the model is
    // settled; a passage that raises the session to a local-only level puts
    // the worker on a local model or refuses with the reason.
    let hooks = crate::context_turns::context_for_agent_start(
        state,
        crate::context_turns::Start {
            event: "worker_start",
            user_id: user.into(),
            workspace_id: workspace.clone(),
            session_id: session.into(),
            query: task.into(),
            role: Some(role.into()),
            channel: Some("heartbeat".into()),
            access_on_start: true,
        },
    )
    .await;
    let pending = crate::context_turns::Pending::new(db, hooks.turn);
    let row = match crate::routes::voice::speech::Speech::new(state) {
        Ok(sp) => {
            crate::gateway::handlers::compaction::local_row_instead(
                state,
                &sp,
                row,
                session,
                true,
                Some(user),
            )
            .await
        }
        Err(e) => Err(e.to_string()),
    };
    let row = match row {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    let task = if hooks.text.is_empty() {
        task.to_owned()
    } else {
        format!("{}\n\n{task}", hooks.text.trim())
    };
    let settings = AgentSettings::read(state).await;
    let caps = capabilities(state, db).await;
    let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
    let modules: Vec<&str> = settings.modules_on.iter().map(String::as_str).collect();
    let mut specs: Vec<octipus_models::ToolSpec> =
        registered_root_tools(is_lite(&row, &settings), &modules)
            .into_iter()
            .filter(|t| t.requires.iter().all(|r| caps.contains(&r.as_str())))
            .filter(|t| {
                t.tool_id
                    .as_ref()
                    .is_some_and(|id| allowed_ids.contains(id))
            })
            .map(|t| CatalogTool::spec(&t))
            .collect();
    specs.extend(worker_global_tools(&caps).iter().map(CatalogTool::spec));
    let handle = match host
        .spawn(SpawnOptions {
            session_id: session.into(),
            user_id: user.into(),
            workspace_id: workspace.clone(),
            funding: Some("own".into()),
            topic: topic.clone(),
            model: row.model_id.clone(),
            role: role.into(),
            model_name: Some(row.name.clone()),
            model_from_workspace: row.from_workspace,
            origin: Some(octipus_agent::persistence::resolve_agent_origin(
                None,
                "heartbeat",
                Some("heartbeat"),
                &crate::schedule_actions::origin(),
            )),
            ..SpawnOptions::default()
        })
        .await
    {
        Ok(h) => h,
        Err(e) => return refused(e.to_string()),
    };
    let inner = crate::agent_host::tools(
        state,
        crate::turn_tools::Turn {
            agent: crate::turn_tools::AgentRef::Fixed(handle.id()),
            user_id: user.into(),
            session_id: session.into(),
            workspace_id: workspace.clone(),
            role: role.into(),
            root: false,
            topic: Some(topic),
            model_name: Some(row.name.clone()),
            funding: Some("own".into()),
            trigger: "schedule".into(),
            asked: crate::turn_tools::Asked::Nobody,
            companion_revision: None,
        },
    )
    .await;
    // Only the declared tools run, whatever name the model sends.
    let names: HashSet<String> = specs.iter().map(|s| s.name.clone()).collect();
    let executor: Option<ToolExecutor> = inner.map(|inner| {
        Arc::new(move |name: &str, args: Value| {
            if names.contains(name) {
                inner(name, args)
            } else {
                None
            }
        }) as ToolExecutor
    });
    let tools = executed_tools(&specs, executor.as_ref());
    let config = LoopConfig {
        model: row.model_id.clone(),
        max_iterations: settings.max_iterations,
        context_window: usable_window(&row, settings.context_window),
        max_token_budget: settings.token_budget,
        tool_output_soft_cap: octipus_agent::DEFAULT_TOOL_OUTPUT_SOFT_CAP,
        retry_backoff: Duration::from_secs(2),
    };
    let usage = UsageContext {
        hidden: false,
        user_id: user.into(),
        session_id: session.into(),
        agent_id: handle.id(),
        workspace_id: workspace,
        model_name: row.name.clone(),
        provider: row.provider.clone(),
    };
    let store = Arc::clone(&host.store);
    let sink = tool_sink(Arc::clone(&store), usage.clone());
    let mut agent = Agent::new(
        KeyedProvider::new(state, row.clone(), Content::of_session(session)),
        config,
        system,
        tools,
    )
    .with_handle(Arc::clone(&handle))
    .with_tool_sink(sink)
    .with_usage_sink(Arc::new(move |call| {
        let (store, usage) = (Arc::clone(&store), usage.clone());
        Box::pin(async move {
            if let Err(err) = store.log_usage(&usage, &call).await {
                tracing::error!(%err, "Usage persistence failed");
            }
        })
    }));
    pending.bind(&handle.id());
    handle.start();
    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AgentError::Stopped),
        r = agent.run(&task) => r,
    };
    match &outcome {
        Ok(out) => pending.finish(Some(handle.id()), Some(out.text.clone()), "success"),
        Err(_) => pending.finish(Some(handle.id()), None, "error"),
    }
    match outcome {
        Ok(out) => {
            handle.complete(&out.text);
            ActionResult {
                success: true,
                data: Some(json!({ "role": role, "response": out.text })),
                error: None,
            }
        }
        Err(AgentError::Stopped) => {
            handle.stop("heartbeat_lease_lost");
            refused("Heartbeat lease lost")
        }
        Err(e) => {
            handle.fail(&e.to_string());
            refused(e.to_string())
        }
    }
}

/// One call of the `tasks` tool as the worker `role@session`.
async fn board(
    db: &PgPool,
    user: &str,
    session: &str,
    role: &str,
    name: &'static str,
    args: Value,
) -> Result<Value, String> {
    let ctx = ToolContext {
        user_id: user.into(),
        session_id: session.into(),
        role: role.into(),
        ..ToolContext::default()
    };
    let db = db.clone();
    tokio::task::spawn_blocking(move || {
        let group = crate::routes::tasks::tool::Tasks::new(db);
        let args = args.as_object().cloned().unwrap_or_default();
        octipus_tools::call(&group, name, &args, &ctx).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `(workspace, title, notes, assignee kind, assignee)` of a task.
type TaskRow = (
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
/// `(status, assignee kind, assignee, holder)` of a task.
type HeldRow = (String, Option<String>, Option<String>, Option<String>);

/// `runHeartbeatTask`: claim the task first, give it to a fresh worker
/// session, and hand back what is left unfinished.
#[allow(clippy::too_many_lines, clippy::single_match_else)] // one port of runHeartbeatTask
async fn run_task(
    state: &Arc<AppState>,
    db: &PgPool,
    user: &str,
    role: &str,
    task_id: &str,
    cancel: CancellationToken,
) -> ActionResult {
    if !board_writes_allowed(state, db, user).await {
        return refused("Task board write permission is no longer allowed");
    }
    let configured: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE user_id = $1::uuid AND trigger = 'heartbeat' AND {}
            AND trigger_config->>'role' = $2)",
        personal("hooks.workspace_id")
    )))
    .bind(user)
    .bind(role)
    .fetch_one(db)
    .await
    .unwrap_or(false);
    if configured {
        return skipped("role_configured");
    }
    let split = match probe_role_work(db, user, role).await {
        Ok(ready) => match ready.iter().find(|t| t.id == task_id) {
            Some(task) => task.split,
            None => return skipped("task_changed"),
        },
        Err(e) => return refused(e),
    };
    let row: Option<TaskRow> = sqlx::query_as(
        "SELECT workspace_id::text, title, notes, assignee_kind, assignee_ref FROM tasks
              WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(task_id)
    .bind(user)
    .fetch_optional(db)
    .await
    .unwrap_or(None);
    let Some((workspace, title, notes, kind, assignee)) = row else {
        return skipped("task_deleted");
    };
    let session = uuid::Uuid::new_v4().to_string();
    let actor = format!("{role}@{session}");
    let claim = board(
        db,
        user,
        &session,
        role,
        "checkout_task",
        json!({ "id": task_id }),
    )
    .await;
    if !matches!(&claim, Ok(v) if v.get("error").is_none()) {
        return skipped("task_not_claimed");
    }
    let lost = cancel.child_token();
    let renew = {
        let (db, user, session, role, id, lost) = (
            db.clone(),
            user.to_owned(),
            session.clone(),
            role.to_owned(),
            task_id.to_owned(),
            lost.clone(),
        );
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_mins(10));
            tick.tick().await;
            loop {
                tick.tick().await;
                let r = board(
                    &db,
                    &user,
                    &session,
                    &role,
                    "checkout_task",
                    json!({ "id": id }),
                )
                .await;
                if !matches!(&r, Ok(v) if v.get("error").is_none()) {
                    tracing::error!(task_id = %id, "Heartbeat task checkout lost");
                    lost.cancel();
                    return;
                }
            }
        })
    };
    let mut created = false;
    let result = if kind.as_deref() != Some("role") || assignee.as_deref() != Some(role) {
        skipped("task_reassigned")
    } else {
        let short: String = title.chars().take(100).collect();
        match sqlx::query(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, kind, room_visibility)
             VALUES ($1::uuid, $2::uuid, $3::uuid, 'heartbeat', $2, $4, 'automation', NULL)",
        )
        .bind(&session)
        .bind(user)
        .bind(&workspace)
        .bind(&short)
        .execute(db)
        .await
        {
            Err(e) => refused(e.to_string()),
            Ok(_) => {
                created = true;
                if let Err(e) = persist_task_provenance(db, user, &session, task_id).await {
                    refused(e)
                } else {
                let standing = standing_note(db, user).await;
                let ready = [RoleTask { id: task_id.into(), title, split }];
                let message = [
                    standing,
                    work_message(db, role, &ready).await.unwrap_or_else(|_| role_message(role, &ready)),
                    notes.unwrap_or_default(),
                ]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
                let r = run_worker(state, db, role, &session, user, workspace, &message, None, lost.clone()).await;
                let response = r
                    .data
                    .as_ref()
                    .and_then(|d| d.get("response"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = if r.success {
                    let cut: String = response.chars().take(8000).collect();
                    if cut.is_empty() {
                        "Heartbeat worker finished. See its task comments for the outcome.".to_owned()
                    } else {
                        cut
                    }
                } else {
                    format!(
                        "Heartbeat worker stopped: {}",
                        r.error.as_deref().unwrap_or("unknown error")
                    )
                };
                let _ = board(db, user, &session, role, "add_task_comment", json!({ "id": task_id, "body": body })).await;
                r
                }
            }
        }
    };
    renew.abort();
    let _ = renew.await;
    // Work left in progress goes back to the owner, not round again. A task
    // split into steps that are still open is waiting, not left over.
    let current: Option<HeldRow> = sqlx::query_as(
        "SELECT status::text, assignee_kind, assignee_ref, checked_out_by FROM tasks
          WHERE id = $1::uuid AND NOT EXISTS (SELECT 1 FROM tasks c
              WHERE c.parent_id = tasks.id AND c.status IN ('open', 'in_progress'))",
    )
    .bind(task_id)
    .fetch_optional(db)
    .await
    .unwrap_or(None);
    if let Some((status, kind, assignee, holder)) = current
        && matches!(status.as_str(), "open" | "in_progress")
        && kind.as_deref() == Some("role")
        && assignee.as_deref() == Some(role)
        && holder.as_deref().is_none_or(|h| h == actor)
    {
        let _ = board(db, user, &session, role, "add_task_comment", json!({ "id": task_id,
            "body": "Work remains unfinished. Returned to your list so heartbeat does not repeat it automatically. Assign it to the role again when ready." })).await;
        let _ = board(
            db,
            user,
            &session,
            role,
            "update_task",
            json!({ "id": task_id, "assigneeKind": "user", "assigneeRef": user }),
        )
        .await;
    }
    let _ = board(
        db,
        user,
        &session,
        role,
        "checkout_task",
        json!({ "id": task_id, "release": true }),
    )
    .await;
    if created {
        let _ =
            sqlx::query("UPDATE sessions SET status = $2, updated_at = now() WHERE id = $1::uuid")
                .bind(&session)
                .bind(if result.success {
                    "completed"
                } else {
                    "failed"
                })
                .execute(db)
                .await;
    }
    result
}

/// `persistHeartbeatTaskProvenance(taskProvenance(user, [task]))`: the task's
/// source protection level and flow label (its `sourceRef`, raised by the
/// owner's session it names) go onto the session the run uses, so work born
/// of a protected conversation stays protected.
// ponytail: stored only; Node also raises the running session's in-memory
// level and flow taint, which this runtime does not keep.
async fn persist_task_provenance(
    db: &PgPool,
    user: &str,
    session: &str,
    task_id: &str,
) -> Result<(), String> {
    const FLAGS: [&str; 3] = ["private", "secret", "suspicious"];
    let source: Option<String> = sqlx::query_scalar(
        "SELECT source_ref::text FROM tasks WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(task_id)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?
    .flatten();
    let Some(Value::Object(r)) = source.and_then(|s| serde_json::from_str(&s).ok()) else {
        return Ok(());
    };
    let mut level = r
        .get("protectionLevel")
        .and_then(Value::as_i64)
        .filter(|l| (1..=4).contains(l))
        .unwrap_or(1);
    let mut label = serde_json::Map::new();
    for flag in FLAGS {
        if let Some(v) = r
            .get("flowLabel")
            .and_then(|f| f.get(flag))
            .filter(|v| js::truthy(v))
        {
            label.insert(
                flag.into(),
                Value::String(v.as_str().map_or_else(|| v.to_string(), str::to_owned)),
            );
        }
    }
    if let Some(sid) = r
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
    {
        let row: Option<(Option<i16>, Option<String>)> = sqlx::query_as(
            "SELECT protection_level, flow_label::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid",
        )
        .bind(sid)
        .bind(user)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        if let Some((l, flow)) = row {
            level = level.max(i64::from(l.unwrap_or(1)));
            if let Some(Value::Object(f)) = flow.and_then(|f| serde_json::from_str(&f).ok()) {
                label.extend(f);
            }
        }
    }
    if level == 1 && label.is_empty() {
        return Ok(());
    }
    let stored = sqlx::query(
        "UPDATE sessions SET protection_level = greatest(coalesce(protection_level, 1), $3::int),
                flow_label = coalesce(flow_label, '{}'::jsonb) || $4::jsonb
          WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(session)
    .bind(user)
    .bind(i32::try_from(level).unwrap_or(1))
    .bind(Value::Object(label).to_string())
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    if stored.rows_affected() == 0 {
        return Err("Heartbeat source protection could not be persisted".into());
    }
    Ok(())
}

/// `taskPipelineDescription`: the task as its owner wrote it.
fn task_pipeline_description(id: &str, title: &str, notes: Option<&str>) -> String {
    let mut parts = vec![title.trim().to_owned()];
    if let Some(n) = notes.map(str::trim).filter(|n| !n.is_empty()) {
        parts.extend([String::new(), n.to_owned()]);
    }
    parts.extend([
        String::new(),
        format!("(Work-board task {id}. Its owner reads the result in the task's comments.)"),
    ]);
    parts.join("\n")
}

/// The session a role's pipeline for a task runs in. The role's own `session`
/// works the lists of every workspace, so a task of one workspace gets a
/// session there: the run belongs to it and its stages see nothing else.
async fn run_session(
    db: &PgPool,
    user: &str,
    session: &str,
    workspace: Option<&str>,
    title: &str,
) -> Result<String, String> {
    if workspace.is_none() {
        return Ok(session.to_owned());
    }
    let title: String = title.chars().take(100).collect();
    create_session(db, user, workspace, &title).await
}

/// The session [`run_session`] made for a run that did not start goes again.
async fn drop_run_session(db: &PgPool, role_session: &str, run_session: &str) {
    if run_session == role_session {
        return;
    }
    if let Err(err) = sqlx::query("DELETE FROM sessions WHERE id = $1::uuid")
        .bind(run_session)
        .execute(db)
        .await
    {
        tracing::warn!(%err, session_id = run_session, "role pipeline: the unused session was not removed");
    }
}

/// `runRoleTaskPipeline`: one heartbeat turn of a pipeline role agent. The
/// first ready task it can claim runs through the template as an unattended
/// pipeline run; the run's outcome closes the task (done), or hands it back
/// to its owner. Awaited by the heartbeat, which keeps the hook's lease.
#[allow(clippy::too_many_lines)] // one port of runRoleTaskPipeline
async fn run_role_pipeline(
    state: &Arc<AppState>,
    db: &PgPool,
    hook: &DueHook,
    role: &str,
    template_ref: &str,
    session: &str,
    cancel: CancellationToken,
) -> ActionResult {
    /// Title, notes and workspace.
    type Task = (String, Option<String>, Option<String>);
    let user = hook.user_id.as_str();
    let template_id = match crate::routes::tasks::resolve_template(db, user, template_ref).await {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => return refused(e),
        Err(_) => return refused("pipeline template unreadable"),
    };
    let template: String =
        sqlx::query_scalar("SELECT name FROM pipeline_templates WHERE id = $1::uuid")
            .bind(&template_id)
            .fetch_one(db)
            .await
            .unwrap_or_else(|_| template_ref.to_owned());
    // Nothing is claimed that the run cannot start.
    let specs =
        match crate::routes::pipelines::unattended_specs(state, user, (&template_id, &template))
            .await
        {
            Ok(s) => s,
            Err(e) => return refused(e),
        };
    let ready = match probe_role_work(db, user, role).await {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    // The first ready task this agent can claim; a refused checkout moves on.
    let mut claimed = None;
    for t in ready {
        let r = board(
            db,
            user,
            session,
            role,
            "checkout_task",
            json!({ "id": t.id }),
        )
        .await;
        if matches!(&r, Ok(v) if v.get("error").is_none()) {
            claimed = Some(t.id);
            break;
        }
    }
    let Some(task_id) = claimed else {
        return ActionResult {
            success: true,
            data: Some(json!({ "role": role })),
            error: None,
        };
    };
    let row: Result<Option<Task>, _> =
        sqlx::query_as("SELECT title, notes, workspace_id::text FROM tasks WHERE id = $1::uuid")
            .bind(&task_id)
            .fetch_optional(db)
            .await;
    // Unread or gone, the run would not know its workspace: it does not start.
    let unread = match &row {
        Ok(Some(_)) => None,
        Ok(None) => Some("the task was deleted".to_owned()),
        Err(e) => Some(e.to_string()),
    };
    let (title, notes, workspace) = row.ok().flatten().unwrap_or_default();
    let comment = |body: String| {
        let (db, user, session, role, id) = (
            db.clone(),
            user.to_owned(),
            session.to_owned(),
            role.to_owned(),
            task_id.clone(),
        );
        async move {
            if let Err(e) = board(
                &db,
                &user,
                &session,
                &role,
                "add_task_comment",
                json!({ "id": id, "body": body }),
            )
            .await
            {
                tracing::warn!(task_id = %id, err = %e, "role pipeline: could not comment on the task");
            }
        }
    };
    // The claim is renewed while the run lasts (the lease lasts 30 minutes).
    let lost = cancel.child_token();
    let renew = {
        let (db, user, session, role, id, lost) = (
            db.clone(),
            user.to_owned(),
            session.to_owned(),
            role.to_owned(),
            task_id.clone(),
            lost.clone(),
        );
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_mins(10));
            tick.tick().await;
            loop {
                tick.tick().await;
                let r = board(
                    &db,
                    &user,
                    &session,
                    &role,
                    "checkout_task",
                    json!({ "id": id }),
                )
                .await;
                match r {
                    Ok(v) if v.get("error").is_some() => {
                        tracing::error!(task_id = %id, "Role pipeline task checkout lost");
                        lost.cancel();
                        return;
                    }
                    // A failed call is not a lost claim: try again next tick.
                    Err(err) => {
                        tracing::warn!(task_id = %id, %err, "role pipeline: checkout renewal failed");
                    }
                    Ok(_) => {}
                }
            }
        })
    };
    // A lost lease or a cancelled turn stops the run.
    let pipeline_id: Arc<OnceLock<String>> = Arc::default();
    let watch = {
        let (state, lost, id) = (Arc::clone(state), lost.clone(), Arc::clone(&pipeline_id));
        tokio::spawn(async move {
            lost.cancelled().await;
            if let (Some(id), Some(host)) = (id.get(), state.agents.get())
                && let Err(err) = host.pipelines.stop(id, None).await
            {
                tracing::error!(%err, pipeline_id = %id, "Heartbeat could not stop pipeline after losing its lease");
            }
        })
    };
    let description = task_pipeline_description(&task_id, &title, notes.as_deref());
    let started = {
        let (pid, lost, template, comment_text) = (
            Arc::clone(&pipeline_id),
            lost.clone(),
            template.clone(),
            comment,
        );
        move |id: &str| {
            let _ = pid.set(id.to_owned());
            // Lost before the id was known: the watcher saw no run to stop.
            if lost.is_cancelled() {
                let (state, id) = (Arc::clone(state), id.to_owned());
                tokio::spawn(async move {
                    if let Some(host) = state.agents.get() {
                        let _ = host.pipelines.stop(&id, None).await;
                    }
                });
            }
            let text = format!(
                "Started pipeline \"{template}\" (run {id}) for this task. You can follow it on the Pipelines page."
            );
            tokio::spawn(comment_text(text));
        }
    };
    let own = match unread {
        Some(e) => Err(e),
        None => run_session(db, user, session, workspace.as_deref(), &title).await,
    };
    let prepared = match own {
        Err(e) => Err(e),
        Ok(s) => match persist_task_provenance(db, user, &s, &task_id).await {
            Ok(()) => Ok(s),
            Err(e) => {
                drop_run_session(db, session, &s).await;
                Err(e)
            }
        },
    };
    let ran = match prepared {
        Err(e) => Err(e),
        Ok(run_session) => {
            let ran = crate::routes::pipelines::run_unattended(
                state,
                (user, &run_session),
                (&template, &specs),
                (&title, &description),
                started,
            )
            .await;
            if ran.is_err() && pipeline_id.get().is_none() {
                drop_run_session(db, session, &run_session).await;
            }
            ran
        }
    };
    // Awaited: a renewal in flight cannot re-claim the task after release.
    renew.abort();
    let _ = renew.await;
    watch.abort();
    let (mut status, mut summary) = ("failed".to_owned(), String::new());
    match ran {
        Ok(id) => {
            let row: Option<(String, Option<String>)> =
                sqlx::query_as("SELECT status::text, summary FROM pipelines WHERE id = $1::uuid")
                    .bind(&id)
                    .fetch_optional(db)
                    .await
                    .unwrap_or(None);
            if let Some((s, m)) = row {
                status = s;
                summary = m.unwrap_or_default();
            }
        }
        Err(e) => summary = e,
    }
    let summary = summary.trim().to_owned();
    let pid = pipeline_id.get().cloned();
    if status == "completed" {
        let cut: String = summary.chars().take(4000).collect();
        let tail = if cut.is_empty() {
            String::new()
        } else {
            format!("\n\n{cut}")
        };
        comment(format!("Pipeline \"{template}\" finished.{tail}")).await;
        let done = board(
            db,
            user,
            session,
            role,
            "update_task",
            json!({ "id": task_id, "status": "done" }),
        )
        .await;
        if !matches!(&done, Ok(v) if v.get("error").is_none()) {
            tracing::warn!(%task_id, "role pipeline: the task could not be closed (taken over meanwhile)");
        }
    } else {
        // Where it stopped, the claim given back and the task handed to its
        // owner, so the role agent does not start it over.
        let wher = match status.as_str() {
            "paused" => "paused",
            "stopped" => "was stopped",
            _ => "did not finish",
        };
        let run = pid
            .as_ref()
            .map(|p| format!(" (run {p})"))
            .unwrap_or_default();
        let detail = if summary.is_empty() {
            ".".to_owned()
        } else {
            format!(": {}", summary.chars().take(2000).collect::<String>())
        };
        comment(format!("Pipeline \"{template}\"{run} {wher}{detail}\n\nHanded back to you: resume the run on the Pipelines page, or assign the task to the role again to start over.")).await;
        let _ = board(
            db,
            user,
            session,
            role,
            "checkout_task",
            json!({ "id": task_id, "release": true }),
        )
        .await;
        let _ = board(
            db,
            user,
            session,
            role,
            "update_task",
            json!({ "id": task_id, "assigneeKind": "user", "assigneeRef": user }),
        )
        .await;
        let meta = match &pid {
            Some(p) => json!({ "taskId": task_id, "pipelineId": p }),
            None => json!({ "taskId": task_id }),
        };
        let short: String = title.chars().take(120).collect();
        if let Err(err) = notify(
            db,
            user,
            "task_needs_you",
            &format!("Task needs you: {short}"),
            &format!("The {template} pipeline {wher}. The task is back on your list."),
            &meta,
        )
        .await
        {
            tracing::warn!(%err, "role pipeline: owner not notified");
        }
    }
    // More ready tasks: due now, so the next tick takes the next one.
    if probe_role_work(db, user, role)
        .await
        .is_ok_and(|r| !r.is_empty())
        && let Err(err) = sqlx::query(
            "UPDATE hooks SET next_run_at = now(), updated_at = now() WHERE id = $1::uuid",
        )
        .bind(&hook.id)
        .execute(db)
        .await
    {
        tracing::warn!(%err, hook_id = %hook.id, "role pipeline: could not mark the hook due for the next task");
    }
    ActionResult {
        success: true,
        data: Some(json!({ "role": role, "taskId": task_id, "pipelineId": pid, "status": status })),
        error: None,
    }
}

#[cfg(test)]
mod protected_run_tests {
    use super::*;
    use crate::run_protection_tests::{USER, WORKSPACE, rig};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_heartbeat_run_that_reads_protected_data_stops_sending_it() {
        let rig = rig(true).await;
        let session = rig.session(1).await;
        let done = run_worker(
            &rig.state,
            &rig.db,
            "research",
            &session,
            USER,
            Some(WORKSPACE.into()),
            "look",
            None,
            CancellationToken::new(),
        )
        .await;
        rig.assert_stopped(&done.error.unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_task_pipeline_describes_the_task_for_its_owner() {
        assert_eq!(
            task_pipeline_description("t1", " Ship it ", Some(" notes ")),
            "Ship it\n\nnotes\n\n(Work-board task t1. Its owner reads the result in the task's comments.)"
        );
        assert!(
            task_pipeline_description("t1", "A", None).starts_with("A\n\n(Work-board task t1.")
        );
    }

    #[test]
    fn quiet_hours_wrap_midnight_and_equal_bounds_disable() {
        assert!(within_quiet_hours(22, 7, 23));
        assert!(within_quiet_hours(22, 7, 3));
        assert!(!within_quiet_hours(22, 7, 7));
        assert!(within_quiet_hours(1, 5, 1));
        assert!(!within_quiet_hours(1, 5, 5));
        assert!(!within_quiet_hours(9, 9, 9));
    }

    #[test]
    fn role_names_and_lease_renewal_match_node() {
        assert!(is_role_name("coder"));
        assert!(is_role_name("a-b_9"));
        assert!(!is_role_name("Coder"));
        assert!(!is_role_name("9x"));
        assert!(!is_role_name(&"a".repeat(65)));
        assert_eq!(renew_every_ms(4_200_000), 600_000);
        assert_eq!(renew_every_ms(90_000), 60_000);
        assert_eq!(renew_every_ms(900_000), 300_000);
    }

    #[test]
    fn probes_parse_like_node() {
        let prs = parse_prs(&json!({"data": {"search": {"nodes": [
            {"number": 1, "title": "a", "url": "u1", "isDraft": false, "repository": {"nameWithOwner": "o/r"},
             "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]}},
            {"number": 2, "title": "b", "url": "u2", "isDraft": true,
             "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]}},
            {"number": 3, "title": "c", "url": "u3",
             "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS"}}}]}},
        ]}}}));
        assert_eq!(prs.len(), 1);
        assert_eq!((prs[0].repo.as_str(), prs[0].number), ("o/r", 1));
        let now = instant("2026-12-17T10:00:00Z").unwrap();
        let until = now + chrono::Duration::hours(1);
        let g = parse_graph(
            &json!({"value": [
                {"subject": " Standup ", "start": {"dateTime": "2026-12-17T10:30:00.0000000", "timeZone": "UTC"},
                 "end": {"dateTime": "2026-12-17T10:45:00.0000000", "timeZone": "UTC"}},
                {"subject": "x", "isAllDay": true, "start": {"dateTime": "2026-12-17T10:30:00"}},
                {"subject": "late", "start": {"dateTime": "2026-12-17T12:30:00Z"}},
            ]}),
            now,
            until,
        );
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].title, "Standup");
        assert_eq!(g[0].start, "2026-12-17T10:30:00.000Z");
        assert_eq!(
            calendar_key("google:me@x.io:cal1", "google"),
            Some((Some("me@x.io".into()), "cal1".into()))
        );
        assert_eq!(
            calendar_key("google:primary", "google"),
            Some((None, "primary".into()))
        );
        assert_eq!(calendar_key("microsoft:primary", "google"), None);
    }
}
