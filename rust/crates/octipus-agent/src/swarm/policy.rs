//! Spawn policy around [`super::spawn_child`]: runtime role rules and limits
//! (`spawnRefusal`, `clampToRoleLimits` in `role-registry.ts`), the global
//! running-agent cap (`checkConcurrency` against
//! `agent.maxConcurrentAgents`), the per-user fan-out rate adapter
//! (`fan-out-budget.ts`), the result-cache seam (`spawn-cache.ts`), and the
//! child's tool scope: parent ∩ role (`resolveChildTools`), the plan-mode
//! strip (`stripMutatingTools`) and the space filters
//! (`withoutPersonalOnlyTools`, `writesWithheld`, `security/space-tools.ts`).

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use regex::Regex;

use super::{ChildKind, ChildResult, ChildStatus};

// ── Role rules ─────────────────────────────────────────────────────────

/// What a role's config says about spawning (`RoleConfig.spawns`,
/// `.spawnedBy`, `.limits`). Built-in roles carry none of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleRule {
    /// Roles this one may spawn; `Some([])` = none.
    pub spawns: Option<Vec<String>>,
    /// Roles allowed to spawn this one.
    pub spawned_by: Option<Vec<String>>,
    pub max_tokens: Option<u64>,
    pub max_wall_clock_ms: Option<u64>,
}

/// The live role registry (`ROLE_CONFIGS`): every registered role id. A role
/// absent here is unknown (removed, or its plugin disabled).
pub type RoleRegistry = HashMap<String, RoleRule>;

/// `UnknownRoleError.message`.
#[must_use]
pub fn unknown_role_message(role: &str) -> String {
    format!(
        "Role '{role}' is not registered. It may have been removed, or the plugin package that \
         contributed it disabled or uninstalled; nothing was run as another role in its place."
    )
}

/// `spawnRefusal`: why `parent` may not spawn `child`, or `None`.
#[must_use]
pub fn spawn_refusal(roles: &RoleRegistry, parent: &str, child: &str) -> Option<String> {
    let Some(child_rule) = roles.get(child) else {
        return Some(unknown_role_message(child));
    };
    if let Some(spawns) = roles.get(parent).and_then(|p| p.spawns.as_ref())
        && !spawns.iter().any(|s| s == child)
    {
        return Some(if spawns.is_empty() {
            format!("role '{parent}' may not spawn other agents")
        } else {
            format!("role '{parent}' may spawn only {}", spawns.join(", "))
        });
    }
    if let Some(by) = &child_rule.spawned_by
        && !by.iter().any(|s| s == parent)
    {
        return Some(format!(
            "role '{child}' may be spawned only by {}",
            by.join(", ")
        ));
    }
    None
}

/// `clampToRoleLimits`: a role's limits only ever lower the budget.
#[must_use]
pub fn clamp_to_role_limits(
    roles: &RoleRegistry,
    role: &str,
    tokens: u64,
    wall_clock_ms: u64,
) -> (u64, u64) {
    let Some(limits) = roles.get(role) else {
        return (tokens, wall_clock_ms);
    };
    // JS truthiness: a 0 limit means "unset" (the schema forbids 0 anyway).
    let lower = |v: u64, limit: Option<u64>| limit.filter(|l| *l > 0).map_or(v, |l| v.min(l));
    (
        lower(tokens, limits.max_tokens),
        lower(wall_clock_ms, limits.max_wall_clock_ms),
    )
}

// ── Global concurrency ─────────────────────────────────────────────────

/// Running agents in this process (`AgentManager.getRunningCount`). Every
/// worker holds an [`AgentPermit`] while it runs; spawn admission takes one
/// only if the count is below the cap, atomically.
#[derive(Debug, Default)]
pub struct RunningAgents(AtomicUsize);

/// One running agent; released on drop.
#[derive(Debug)]
pub struct AgentPermit<'a>(&'a RunningAgents);

impl Drop for AgentPermit<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl RunningAgents {
    #[must_use]
    pub fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    /// Count a worker that is not subject to the cap (a root turn).
    #[must_use]
    pub fn enter(&self) -> AgentPermit<'_> {
        self.0.fetch_add(1, Ordering::AcqRel);
        AgentPermit(self)
    }

    /// A permit if fewer than `max` agents run.
    ///
    /// # Errors
    ///
    /// The running count, when it has reached `max`.
    pub fn try_enter(&self, max: usize) -> Result<AgentPermit<'_>, usize> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .map(|_| AgentPermit(self))
    }
}

/// `checkConcurrency`'s refusal.
#[must_use]
pub fn concurrency_refusal(kind: ChildKind, max: usize) -> ChildResult {
    ChildResult::refused(
        kind,
        ChildStatus::ConcurrencyLimit,
        format!("Max concurrent agents ({max}) reached"),
    )
}

// ── Per-user fan-out rate ──────────────────────────────────────────────

/// `RateLimitResult` of `RateLimiter.checkSwarmFanOutBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateDecision {
    pub allowed: bool,
    pub remaining: u32,
    pub retry_after_s: u64,
}

/// The per-user window (`swarmFanOutBudget:<userId>`, 60 s). Implemented
/// over the KV rate counter by the runtime.
pub trait FanOutLimiter: Send + Sync {
    fn check<'a>(
        &'a self,
        user_id: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<RateDecision, String>>;
}

/// `checkUserFanOutBudget`: `None` = may spawn; otherwise the refusal for
/// the parent. An unidentified user is never limited and a limiter failure
/// fails open (a KV blip must not wedge every swarm).
pub async fn check_user_fan_out(
    limiter: &dyn FanOutLimiter,
    user_id: &str,
    limit: u32,
    parent_node_id: &str,
    topic_path: &str,
) -> Option<ChildResult> {
    if user_id.is_empty() {
        return None;
    }
    match limiter.check(user_id, limit).await {
        Ok(d) if d.allowed => None,
        Ok(d) => {
            tracing::warn!(
                user_id,
                parent_node_id,
                topic_path,
                limit,
                retry_after = d.retry_after_s,
                "Swarm per-user fan-out budget exhausted — rejecting spawn"
            );
            Some(ChildResult::refused(
                ChildKind::Agent,
                ChildStatus::ConcurrencyLimit,
                format!(
                    "user_rate_limit: max {limit} spawns/minute per user (retry in {}s)",
                    d.retry_after_s
                ),
            ))
        }
        Err(error) => {
            tracing::error!(user_id, %error, "Swarm fan-out budget check failed — allowing spawn (fail-open)");
            None
        }
    }
}

/// [`FanOutLimiter`] over the `kv_store` rate counter Node's `RateLimiter`
/// shares (`checkSwarmFanOutBudget` → `check('swarmFanOutBudget:<user>',
/// limit, 60)`), so a user's spawns in either process draw on one window.
#[derive(Clone)]
pub struct KvFanOutLimiter {
    db: sqlx::PgPool,
}

impl KvFanOutLimiter {
    /// Fixed window opened by a key's first hit (`RateLimiter.check`).
    const WINDOW_SECS: i64 = 60;

    #[must_use]
    pub const fn new(db: sqlx::PgPool) -> Self {
        Self { db }
    }

    /// `RateLimiter.check`: one atomic increment; a refused hit still counts
    /// and does not extend the window. A counter left without an expiry gets
    /// one, so it cannot refuse the user for good.
    async fn check_window(&self, user_id: &str, limit: u32) -> Result<RateDecision, sqlx::Error> {
        use octipus_db::kv;
        let key = format!("ratecount:swarmFanOutBudget:{user_id}");
        let count = kv::increment(&self.db, &key, 1).await?;
        if count == 1 {
            kv::expire(&self.db, &key, Self::WINDOW_SECS).await?;
        }
        if count <= i64::from(limit) {
            return Ok(RateDecision {
                allowed: true,
                remaining: u32::try_from(i64::from(limit) - count).unwrap_or(0),
                retry_after_s: 0,
            });
        }
        let mut ttl = kv::ttl(&self.db, &key).await?;
        if ttl == -1 {
            tracing::warn!(
                key,
                "Rate-limit counter had no expiry; restarting its window"
            );
            kv::expire(&self.db, &key, Self::WINDOW_SECS).await?;
            ttl = Self::WINDOW_SECS;
        }
        Ok(RateDecision {
            allowed: false,
            remaining: 0,
            retry_after_s: u64::try_from(ttl.max(1)).unwrap_or(1),
        })
    }
}

impl FanOutLimiter for KvFanOutLimiter {
    fn check<'a>(
        &'a self,
        user_id: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<RateDecision, String>> {
        Box::pin(async move {
            // `checkSwarmFanOutBudget`: never limit an unidentified user.
            if user_id.is_empty() {
                return Ok(RateDecision {
                    allowed: true,
                    remaining: limit,
                    retry_after_s: 0,
                });
            }
            self.check_window(user_id, limit)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

// ── Result cache ───────────────────────────────────────────────────────

/// `lookupCacheHit`'s store: the latest `completed` node of the same root
/// session with the same brief hash, its stored `ChildResult`, and its
/// `cache_hits` incremented. Owned by the `swarm_nodes` persistence.
pub trait SpawnCache: Send + Sync {
    fn lookup<'a>(
        &'a self,
        root_session_id: &'a str,
        brief_hash: &'a str,
    ) -> BoxFuture<'a, Result<Option<ChildResult>, String>>;
}

// ── Tool scope ─────────────────────────────────────────────────────────

/// The file-mutating handlers (`FILE_CHANGE_TOOLS`).
pub const FILE_CHANGE_TOOLS: [&str; 7] = [
    "filesystem__write_file",
    "filesystem__edit_file",
    "filesystem__append_file",
    "filesystem__delete_file",
    "filesystem__copy_file",
    "filesystem__move_file",
    "filesystem__create_directory",
];

/// A handler's `permissionAction`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolAction {
    /// Not declared: the bare tool name is the action.
    #[default]
    Default,
    Named(String),
    /// Decided per call from the arguments (`mcp_call_tool`).
    Dynamic,
}

/// What the scope filters read of a `ToolHandler`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolScope {
    /// Handler name (`notes__read_note`, `update_skill`).
    pub name: String,
    /// Container id; `None` = a global meta-tool (`agent`).
    pub tool_id: Option<String>,
    pub action: ToolAction,
    /// `replaySafety === 'read_only'`.
    pub read_only: bool,
}

impl AsRef<Self> for ToolScope {
    fn as_ref(&self) -> &Self {
        self
    }
}

/// `resolveChildTools`: the role's tools the parent holds (by `toolId`,
/// else name).
#[must_use]
pub fn resolve_child_tools<T: AsRef<ToolScope>, S: BuildHasher>(
    parent_allowed: &HashSet<String, S>,
    role_tools: Vec<T>,
) -> Vec<T> {
    role_tools
        .into_iter()
        .filter(|t| {
            let s = t.as_ref();
            parent_allowed.contains(s.tool_id.as_deref().unwrap_or(&s.name))
        })
        .collect()
}

/// `stripMutatingTools`.
#[must_use]
pub fn strip_mutating_tools<T: AsRef<ToolScope>>(tools: Vec<T>) -> Vec<T> {
    tools
        .into_iter()
        .filter(|t| !FILE_CHANGE_TOOLS.contains(&t.as_ref().name.as_str()))
        .collect()
}

/// `SpaceRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceRole {
    Owner,
    Editor,
    Commenter,
    Viewer,
    Guest,
}

impl SpaceRole {
    /// `can(role, 'run_agent_write')`.
    #[must_use]
    pub const fn may_run_agent_write(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

/// `writesWithheld`: a role that cannot write, or a `listen` turn.
#[must_use]
pub fn writes_withheld(role: SpaceRole, trigger: Option<&str>) -> bool {
    !role.may_run_agent_write() || trigger == Some("listen")
}

/// One call as the space approval path sees it (`SpaceToolCall`, no args).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceToolCall<'a> {
    pub tool_id: &'a str,
    pub action: &'a str,
    pub tool_name: Option<&'a str>,
}

const COMMENTER_TOOLS: &[&str] = &[
    "notes:read_note",
    "notes:list_notes",
    "notes:search_notes",
    "notes:query_notes",
    "notes:suggest_links",
    "tasks:list_tasks",
    "tasks:add_task_comment",
    "cases:list_cases",
    "cases:get_case",
    "cases:find_contacts",
    "cases:get_contact",
    "records:list_record_types",
    "records:list_records",
    "records:get_record",
    "mail:list_mail_accounts",
    "mail:list_mail",
    "mail:read_mail",
    "documents:list_documents",
    "documents:get_document",
    "documents:search_documents",
    "knowledge:knowledge_stats",
    "knowledge:search_knowledge",
    "knowledge:read_knowledge",
    "knowledge:get_backlinks",
    "knowledge:traverse_knowledge",
    "artifacts:list_live_artifacts",
    "artifacts:get_live_artifact",
    "filesystem:read_file",
    "filesystem:list_directory",
    "filesystem:file_info",
    "filesystem:search_files",
    "websearch:search",
    "websearch:fetch_page",
    "task_state:list_recent_session_tasks",
    "task_state:read_task_state",
    "skill_runtime:read_resource",
    "project_connections:list",
    "project_connections:read",
];
const READ_SUFFIX_TOOL_IDS: &[&str] = &["google-workspace", "microsoft365"];
const READ_ACTIONS: &[&str] = &["read", "list", "search", "fetch", "inspect", "read_file"];
const CLI_READERS: &[&str] = &["Read", "Grep", "Glob", "NotebookRead", "LS"];
const SPACE_CONNECTION_TOOL_IDS: &[&str] = &["github"];
const SPACE_TOOL_IDS: &[&str] = &[
    "notes",
    "tasks",
    "cases",
    "records",
    "mail",
    "protection",
    "documents",
    "knowledge",
    "artifacts",
    "artifacts_toolbox",
    "task_state",
    "plan",
    "filesystem",
    "shell",
    "git",
    "docker",
    "browser",
    "websearch",
    "visual",
    "repo_registry",
    "skill_runtime",
    "test_container",
    "action_recovery",
    "github",
    "space_memory",
    "project_connections",
];
const PERSONAL_ONLY_TOOL_IDS: &[&str] = &[
    "scheduling",
    "monitor",
    "profiles",
    "mcp_admin",
    "skill-distill",
];
const PERSONAL_ONLY_TOOL_NAMES: &[&str] = &[
    "create_pipeline",
    "list_pipeline_templates",
    "list_recipes",
    "invoke_recipe",
    "remember_this",
    "remember_about_self",
    "reflect",
    "update_skill",
    "notes__sync_vault",
    "knowledge__index_file",
    "knowledge__index_directory",
    "notes__write_meeting_note",
    "notes__import_calendar_meetings",
];
const PERSONAL_SOURCE_TOOL_IDS: &[&str] = &[
    "google-workspace",
    "microsoft365",
    "messaging",
    "email-processor",
    "voice",
    "mcp",
    "browser-ext",
    "data",
];

static MCP_READ_VERB_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(get|list|search|read|fetch|query|find|describe|lookup|view|show|count|retrieve)(_|-|[A-Z]|$)",
    )
    .unwrap_or_else(|e| unreachable!("static regex: {e}"))
});
static SOURCE_READ_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(get|list|search|read|view|fetch|query|find|lookup|show|count|retrieve)(_|$)|_(list|search|read|view|get|info|history|labels|folders|diff|checks|log|lists|tasks|events)$",
    )
    .unwrap_or_else(|e| unreachable!("static regex: {e}"))
});

/// `commenterMayRun`.
#[must_use]
pub fn commenter_may_run(call: &SpaceToolCall<'_>) -> bool {
    if READ_SUFFIX_TOOL_IDS.contains(&call.tool_id) && call.action.ends_with("_read") {
        return true;
    }
    call.tool_name
        .is_some_and(|n| COMMENTER_TOOLS.contains(&format!("{}:{n}", call.tool_id).as_str()))
}

/// `isReadCall`.
#[must_use]
pub fn is_read_call(call: &SpaceToolCall<'_>) -> bool {
    if let Some(cli) = call.tool_id.strip_prefix("cli-native:") {
        return CLI_READERS.contains(&cli);
    }
    if call.tool_id == "mcp" {
        let tool = call.action.rsplit('.').next().unwrap_or(call.action);
        return tool == "mcp_list_tools" || MCP_READ_VERB_RE.is_match(tool);
    }
    let source_read = match call.tool_id {
        "browser-ext" => ["screenshot", "extract"].contains(&call.action),
        "data" => call.action == "query",
        _ => false,
    };
    if source_read || READ_ACTIONS.contains(&call.action) || call.action.ends_with("_read") {
        return true;
    }
    if (PERSONAL_SOURCE_TOOL_IDS.contains(&call.tool_id)
        || SPACE_CONNECTION_TOOL_IDS.contains(&call.tool_id))
        && Some(call.action) == call.tool_name
        && SOURCE_READ_NAME_RE.is_match(call.action)
    {
        return true;
    }
    commenter_may_run(call) && call.tool_name != Some("add_task_comment")
}

/// `personalSourceRead`: a read through one of the requester's personal
/// connections (not a space tool, not a CLI built-in).
#[must_use]
pub fn personal_source_read(call: &SpaceToolCall<'_>) -> bool {
    !call.tool_id.starts_with("cli-native:")
        && !SPACE_TOOL_IDS.contains(&call.tool_id)
        && is_read_call(call)
}

/// `personalOnlyReason`: why the call is not available in a shared space.
#[must_use]
pub fn personal_only_reason(call: &SpaceToolCall<'_>) -> Option<String> {
    let name = call.tool_name;
    let named = name.is_some_and(|n| {
        PERSONAL_ONLY_TOOL_NAMES.contains(&n)
            || PERSONAL_ONLY_TOOL_NAMES.contains(&format!("{}__{n}", call.tool_id).as_str())
    });
    if PERSONAL_ONLY_TOOL_IDS.contains(&call.tool_id) || named {
        return Some(format!(
            "{} acts on your personal account and automation, so it is not available in a shared space",
            name.unwrap_or(call.tool_id)
        ));
    }
    if call.tool_id.starts_with("cli-native:") {
        return None;
    }
    if PERSONAL_SOURCE_TOOL_IDS.contains(&call.tool_id) {
        return (!is_read_call(call)).then(|| {
            format!(
                "{} writes through your personal connection, so it is not available in a shared space",
                call.tool_id
            )
        });
    }
    (!SPACE_TOOL_IDS.contains(&call.tool_id) && !is_read_call(call)).then(|| {
        format!(
            "{} is not known to act only on the space, so its writes are not available in a shared space",
            call.tool_id
        )
    })
}

/// `withoutPersonalOnlyTools`: the handlers a space session is offered.
#[must_use]
pub fn without_personal_only_tools<T: AsRef<ToolScope>>(tools: Vec<T>) -> Vec<T> {
    tools
        .into_iter()
        .filter(|t| {
            let h = t.as_ref();
            let Some(tool_id) = h.tool_id.as_deref().filter(|id| *id != "agent") else {
                return !PERSONAL_ONLY_TOOL_NAMES.contains(&h.name.as_str());
            };
            let tool_name = h.name.split_once("__").map_or(h.name.as_str(), |(_, n)| n);
            let action = match &h.action {
                ToolAction::Dynamic => return !PERSONAL_ONLY_TOOL_IDS.contains(&tool_id),
                _ if h.read_only => "read",
                ToolAction::Named(a) => a.as_str(),
                ToolAction::Default => tool_name,
            };
            personal_only_reason(&SpaceToolCall {
                tool_id,
                action,
                tool_name: Some(tool_name),
            })
            .is_none()
        })
        .collect()
}

/// The parent's session facts the child's scope depends on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopeContext<'a> {
    /// `session.context.planMode === true`.
    pub plan_mode: bool,
    /// The parent runs in a shared space as this member.
    pub space: Option<SpaceRole>,
    /// `AgentContext.trigger`.
    pub trigger: Option<&'a str>,
}

/// The child's tool set before the model-dependent steps (small-model cap,
/// skill loader, lazy discovery), in Node's order: parent ∩ role, plan mode,
/// then the space filters.
#[must_use]
pub fn child_tools<T: AsRef<ToolScope>, S: BuildHasher>(
    parent_allowed: &HashSet<String, S>,
    role_tools: Vec<T>,
    ctx: ScopeContext<'_>,
) -> Vec<T> {
    let mut tools = resolve_child_tools(parent_allowed, role_tools);
    if ctx.plan_mode {
        tools = strip_mutating_tools(tools);
    }
    if let Some(role) = ctx.space {
        tools = without_personal_only_tools(tools);
        if writes_withheld(role, ctx.trigger) {
            tools = strip_mutating_tools(tools);
        }
    }
    tools
}
