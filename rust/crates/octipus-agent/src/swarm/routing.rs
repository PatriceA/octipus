//! Where a swarm child runs, decided before it is spawned: the model
//! resolver (`resolveModel` in `src/models/resolve-model.ts`, topic and
//! name shapes), the child's lane routing (`SwarmSpawner.resolveChildModel`
//! in `src/core/swarm/spawner.ts`, its model part), the pre-spawn
//! availability check (`src/core/swarm/lane-availability.ts`) and the
//! spawn's refusals (`routePolicy.primaryModel` mismatch, unavailable lane).
//!
//! Not here: the skill index, the capability gate (tool-support reroute,
//! small tier) and the system prompt `resolveChildModel` also assembles;
//! `fallbackToDefault` (root agent only).

use chrono::{DateTime, SecondsFormat};
use futures_util::future::BoxFuture;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, Sponsor, is_plugin_model_name};
use octipus_models::resolve::resolve_bound_plugin;
use octipus_models::workspace::{ResolveError, Slot, workspace_setting};
use octipus_models::{BreakerStatus, CircuitState};

use super::attempts::{BackupResolver, ModelChoice, Route};
use super::policy::SpaceRole;
use crate::text::{js_len, js_slice};

/// The text lanes (`TOPICS` of kind `text`, also `LANES`): the only topics
/// a personal row may bind and a parent may route a child to.
const TEXT_LANES: [&str; 4] = ["build", "everyday", "verify", "research"];

/// `canonicalTopic`: a retired topic value to its lane; others unchanged.
#[must_use]
pub fn canonical_topic(topic: &str) -> &str {
    match topic {
        "agents" | "coding" | "architecture" | "design" | "devops" | "security" | "data" | "ai"
        | "finance" | "automation" => "build",
        "writing" | "chat" | "voice" | "general" | "communication" | "pm" | "simple" | "local" => {
            "everyday"
        }
        "review" | "qa" => "verify",
        "memory_extraction" | "knowledge_review" | "evaluation" | "summarization"
        | "tool_translation" | "skill_distillation" => "background",
        t => t,
    }
}

/// `isPersonalBindableTopic`.
#[must_use]
pub fn is_personal_bindable_topic(topic: &str) -> bool {
    TEXT_LANES.contains(&canonical_topic(topic))
}

/// `asLane`: the lane a caller named, or `None` when the string is not one.
#[must_use]
pub fn as_lane(requested: Option<&str>) -> Option<&'static str> {
    let canonical = canonical_topic(requested.filter(|r| !r.is_empty())?);
    TEXT_LANES.into_iter().find(|l| *l == canonical)
}

/// What the router needs from the rest of the install.
pub trait RouteHost: Send + Sync {
    /// `getCLIToolConfig(modelId).binaryPath`; `None` when no CLI tool matches.
    fn cli_binary(&self, model_id: &str) -> Option<String>;
    /// The matched CLI tool's adapter has a `CLI_SPACE_MODES` entry.
    fn cli_space_mode(&self, model_id: &str) -> bool;
    /// `cliToolAvailable` for the tool with that binary (cached by the host).
    fn cli_installed<'a>(&'a self, binary: &'a str) -> BoxFuture<'a, bool>;
    /// The existing breaker for `key` (`getAllStatuses`, never creating one).
    fn breaker(&self, key: &str) -> Option<BreakerStatus>;
    /// `getExtensionRoute(name).providerKey`.
    fn extension_provider_key(&self, name: &str) -> Option<String>;
    /// `getTopicConfig(lane).executorModel` for a canonical lane.
    fn executor_model(&self, lane: &str) -> Option<String>;
}

/// Who a resolution serves.
#[derive(Debug, Clone, Default)]
pub struct Requester {
    /// Absent (system work) ⇒ install rows only.
    pub user_id: Option<String>,
    /// The session runs in a shared space (D14 applies to install CLI rows).
    pub in_space: bool,
    pub space_role: Option<SpaceRole>,
    /// A sponsored turn: the sponsor's models replace the requester's.
    pub sponsor: Option<Sponsor>,
    /// The conversation's workspace, whose model settings come first.
    pub workspace_id: Option<String>,
    /// The role that runs: the workspace may set a model for it.
    pub role: Option<String>,
}

impl Requester {
    fn user(&self) -> Option<&str> {
        self.user_id.as_deref().filter(|u| !u.is_empty())
    }
}

/// `personalRowAllowed`: an install row always; a personal row for its
/// owner, or in a sponsored turn when it is one of the sponsor's models (a
/// personal CLI row only for the sponsor themself).
#[must_use]
pub fn personal_row_allowed(
    row: &ModelConfigRow,
    user: Option<&str>,
    sponsor: Option<&Sponsor>,
) -> bool {
    let Some(owner) = row.owner_user_id.as_deref() else {
        return true;
    };
    if let Some(s) = sponsor {
        if row.provider == "cli" && Some(s.user_id.as_str()) != user {
            return false;
        }
        return owner == s.user_id && s.models.contains(&row.name);
    }
    Some(owner) == user
}

/// `usableInSpace`: API rows always; a CLI row not for a commenter, not
/// without an adapter space mode, and as an install row only when marked
/// `cliAgent.sharedUse`.
fn usable_in_space(host: &dyn RouteHost, row: &ModelConfigRow, role: Option<SpaceRole>) -> bool {
    if row.provider != "cli" {
        return true;
    }
    if role.is_some_and(|r| !r.may_run_agent_write()) || !host.cli_space_mode(&row.model_id) {
        return false;
    }
    row.owner_user_id.is_some() || row.metadata["cliAgent"]["sharedUse"] == true
}

fn is_real_user(u: Option<&str>) -> bool {
    u.is_some_and(|u| !u.is_empty() && u != "system")
}

async fn setting(
    registry: &ModelRegistry,
    who: &Requester,
    topic: &str,
    slot: Slot,
) -> Result<Option<octipus_models::workspace::Setting>, sqlx::Error> {
    workspace_setting(
        registry,
        who.workspace_id.as_deref(),
        who.user(),
        topic,
        who.role.as_deref(),
        slot,
    )
    .await
}

/// `resolveModel({ userId, topic, backup })`: the model the conversation's
/// workspace sets for the role or the lane, else the payer's personal binding
/// (text lanes, not for a backup), their own first enabled row when the
/// install's models are not for them, else the install binding.
///
/// # Errors
/// Database failure, or a workspace setting whose model cannot be used.
pub async fn resolve_by_topic(
    registry: &ModelRegistry,
    host: &dyn RouteHost,
    who: &Requester,
    topic: &str,
    backup: bool,
) -> Result<Option<ModelConfigRow>, ResolveError> {
    let user = who.user();
    let slot = if backup { Slot::Backup } else { Slot::Primary };
    if let Some(set) = setting(registry, who, topic, slot).await? {
        return set.model(registry).await.map(Some);
    }
    let usable = |r: &ModelConfigRow| !who.in_space || usable_in_space(host, r, who.space_role);
    let payer = who
        .sponsor
        .as_ref()
        .map_or(user, |s| Some(s.user_id.as_str()));
    let canonical = canonical_topic(topic);
    let bindable = is_personal_bindable_topic(topic);
    if let Some(payer) = payer.filter(|p| bindable && is_real_user(Some(p))) {
        if !backup
            && let Some(personal) = registry.get_user_binding(payer, canonical).await?
            && usable(&personal)
            && personal_row_allowed(&personal, user, who.sponsor.as_ref())
        {
            return Ok(Some(personal));
        }
        if !registry.may_use_install_models(Some(payer)).await? {
            if backup {
                return Ok(None);
            }
            return Ok(registry
                .get_personal_models(payer)
                .await?
                .into_iter()
                .find(|r| {
                    r.is_enabled && usable(r) && personal_row_allowed(r, user, who.sponsor.as_ref())
                }));
        }
    }
    let install = if backup {
        registry.get_backup_model_for_topic(canonical).await?
    } else {
        registry.get_model_for_topic(canonical).await?
    };
    Ok(install.filter(|r| usable(r)))
}

/// `resolveModel({ userId, name })`: an explicit choice resolves only to a
/// row `user` may see (a sponsor model in a sponsored turn).
///
/// # Errors
/// Database failure.
pub async fn resolve_by_name(
    registry: &ModelRegistry,
    host: &dyn RouteHost,
    who: &Requester,
    user: &str,
    name: &str,
) -> Result<Option<ModelConfigRow>, sqlx::Error> {
    let sponsor = who.sponsor.as_ref();
    let sponsor_row = match sponsor {
        Some(s) if s.models.iter().any(|m| m == name) => registry
            .get_model(name)
            .await?
            .filter(|r| personal_row_allowed(r, Some(user), sponsor)),
        _ => None,
    };
    let viewer = match sponsor {
        Some(s) if !registry.may_use_install_models(Some(user)).await? => s.user_id.as_str(),
        _ => user,
    };
    let install_only = |r: Option<ModelConfigRow>| r.filter(|r| r.owner_user_id.is_none());
    let mut row = sponsor_row;
    if row.is_none() {
        row = registry.get_model_visible_to(name, user).await?;
    }
    if row.is_none() && viewer != user {
        row = install_only(registry.get_model_visible_to(name, viewer).await?);
    }
    if row.is_none() {
        row = registry
            .get_model_by_model_id_visible_to(name, user)
            .await?;
    }
    if row.is_none() && viewer != user {
        row = install_only(
            registry
                .get_model_by_model_id_visible_to(name, viewer)
                .await?,
        );
    }
    let Some(row) = row.filter(|r| r.is_enabled) else {
        return Ok(None);
    };
    if !personal_row_allowed(&row, Some(user), sponsor)
        || (who.in_space && !usable_in_space(host, &row, who.space_role))
    {
        return Ok(None);
    }
    let payer = sponsor.map_or(user, |s| s.user_id.as_str());
    if row.owner_user_id.is_none() && !registry.may_use_install_models(Some(payer)).await? {
        return Ok(None);
    }
    Ok(Some(row))
}

/// The lane's backup binding over the registry, with the requester's scope
/// (`resolveModel({ topic: lane, backup: true })`).
pub struct RegistryBackup<'a> {
    pub registry: &'a ModelRegistry,
    pub host: &'a dyn RouteHost,
    pub who: &'a Requester,
}

impl BackupResolver for RegistryBackup<'_> {
    fn backup_for<'a>(
        &'a self,
        lane: &'a str,
    ) -> BoxFuture<'a, Result<Option<ModelChoice>, ResolveError>> {
        Box::pin(async move {
            resolve_by_topic(self.registry, self.host, self.who, lane, true)
                .await
                .map(|r| r.map(|r| choice(&r)))
        })
    }
}

fn choice(r: &ModelConfigRow) -> ModelChoice {
    ModelChoice {
        model_id: r.model_id.clone(),
        name: r.name.clone(),
        from_workspace: r.from_workspace,
    }
}

// ── lane-availability.ts ────────────────────────────────────────────────

/// Reasons travel into denials and attempt history: keep them short.
pub const MAX_REASON_CHARS: usize = 500;

fn cap(s: String) -> String {
    if js_len(&s) > MAX_REASON_CHARS {
        format!("{}…", js_slice(&s, 0, MAX_REASON_CHARS - 1))
    } else {
        s
    }
}

/// A model whose availability is judged (`AvailabilityTarget`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub model_id: String,
    pub name: String,
    /// `None`: unknown, only the CLI-pattern check runs.
    pub provider: Option<String>,
    /// [`ModelConfigRow::from_workspace`].
    pub from_workspace: bool,
}

impl From<&ModelConfigRow> for Target {
    fn from(r: &ModelConfigRow) -> Self {
        Self {
            model_id: r.model_id.clone(),
            name: r.name.clone(),
            provider: Some(r.provider.clone()),
            from_workspace: r.from_workspace,
        }
    }
}

/// `breakerKeyFor`: the breaker a child on this model is judged by, or
/// `None` (CLI, `LiteLLM`, unknown provider).
fn breaker_key_for(host: &dyn RouteHost, t: &Target) -> Option<String> {
    if let Some(key) = [t.name.as_str(), t.model_id.as_str()]
        .into_iter()
        .find(|n| octipus_models::registry::is_extension_model_name(n))
        .and_then(|n| host.extension_provider_key(n))
    {
        return Some(key);
    }
    t.provider
        .as_deref()
        .filter(|p| !p.is_empty() && *p != "litellm" && *p != "cli")
        .map(str::to_owned)
}

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(
        || "Invalid Date".to_owned(),
        |d| d.to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

/// `checkModelAvailability`: `Err(reason)` when the model's CLI binary is
/// missing or its direct provider's breaker is open; fails open otherwise.
///
/// # Errors
/// The model is unavailable, with the reason.
pub async fn check_model_availability(host: &dyn RouteHost, t: &Target) -> Result<(), String> {
    let tool = host.cli_binary(&t.model_id);
    let cli = t.provider.as_deref().map_or(tool.is_some(), |p| p == "cli");
    if cli {
        if let Some(bin) = tool
            && !host.cli_installed(&bin).await
        {
            return Err(format!("CLI '{bin}' not installed"));
        }
        return Ok(());
    }
    if let Some(key) = breaker_key_for(host, t)
        && let Some(s) = host.breaker(&key)
        && s.state == CircuitState::Open
    {
        let since = s.opened_at.map_or_else(|| "recently".to_owned(), iso);
        let retry = s
            .next_retry_at
            .map(|t| format!(", retry after {}", iso(t)))
            .unwrap_or_default();
        return Err(cap(format!(
            "circuit breaker for '{key}' open since {since}{retry}"
        )));
    }
    Ok(())
}

/// `describeModel`: `name (modelId)`, or the id alone when they agree.
#[must_use]
pub fn describe_model(model_id: &str, name: &str) -> String {
    if !name.is_empty() && name != model_id {
        format!("{name} ({model_id})")
    } else {
        model_id.to_owned()
    }
}

fn describe(row: Option<&ModelChoice>) -> String {
    row.map_or_else(
        || "none".to_owned(),
        |r| describe_model(&r.model_id, &r.name),
    )
}

/// What decided the model a child runs on.
#[derive(Debug, Clone, Copy)]
pub enum RoutedBy<'a> {
    /// The lane's primary.
    Lane,
    /// The lane's executor, for a child with a plan; with the primary, if any.
    Executor(Option<&'a ModelChoice>),
    /// The workspace's model for this role.
    Role(&'a str),
}

/// `routeMismatchMessage`.
#[must_use]
pub fn route_mismatch_message(
    requested: &str,
    lane: &str,
    resolved: &ModelChoice,
    by: RoutedBy<'_>,
) -> String {
    let bound = match by {
        RoutedBy::Executor(primary) => format!(
            "Planned children of the '{lane}' lane run on its executor '{}' (primary '{}')",
            describe(Some(resolved)),
            describe(primary)
        ),
        RoutedBy::Lane => format!(
            "The '{lane}' lane is bound to '{}'",
            describe(Some(resolved))
        ),
        RoutedBy::Role(role) => format!(
            "This workspace runs the role '{role}' on '{}', whatever the lane",
            describe(Some(resolved))
        ),
    };
    cap(format!(
        "Requested primaryModel '{requested}' does not match the configured route. No child was started. \
         {bound}; pass that, omit routePolicy.primaryModel, or ask the user to change the binding."
    ))
}

/// `PreSpawnRoute`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreSpawnRoute {
    Primary,
    Backup { target: Target, reason: String },
    Deny(String),
}

/// `routeAroundUnavailable`: only the lane's own backup binding is ever
/// offered, and only when the caller allows one. A backup the workspace sets
/// but nobody can use is named in the denial.
pub async fn route_around_unavailable<F>(
    host: &dyn RouteHost,
    lane: &str,
    primary: &Target,
    allow_backup: bool,
    resolve_backup: F,
) -> PreSpawnRoute
where
    F: Future<Output = Result<Option<Target>, ResolveError>>,
{
    let Err(reason) = check_model_availability(host, primary).await else {
        return PreSpawnRoute::Primary;
    };
    let label = format!(
        "lane '{lane}' model {} unavailable: {reason}",
        describe_model(&primary.model_id, &primary.name)
    );
    if !allow_backup {
        return PreSpawnRoute::Deny(cap(format!("{label}; backup disabled by routePolicy")));
    }
    let backup = match resolve_backup.await {
        Err(ResolveError::Workspace(why)) => {
            return PreSpawnRoute::Deny(cap(format!("{label}; {why}")));
        }
        found => found.ok().flatten().filter(|b| {
            b.model_id != primary.model_id || (!b.name.is_empty() && b.name != primary.name)
        }),
    };
    let Some(backup) = backup else {
        return PreSpawnRoute::Deny(cap(format!("{label}; no backup bound")));
    };
    if let Err(why) = check_model_availability(host, &backup).await {
        return PreSpawnRoute::Deny(cap(format!(
            "{label}; backup {} also unavailable: {why}",
            describe_model(&backup.model_id, &backup.name)
        )));
    }
    PreSpawnRoute::Backup {
        target: backup,
        reason: cap(label),
    }
}

// ── resolveChildModel (model part) ──────────────────────────────────────

/// Where the child runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRoute {
    /// The model it starts on (the backup when `fallback_reason` is set).
    pub model: ModelChoice,
    /// The requested lane when it named one, else the child role (raw).
    pub lane: String,
    /// What the lane resolved to before any backup substitution.
    pub routed: ModelChoice,
    /// `routed` is the lane's `executorModel` (a planned child).
    pub via_executor: bool,
    /// The lane has an executor, whether or not this child runs on it.
    pub has_executor: bool,
    /// The routed model was unavailable; the child moved to the lane backup.
    pub fallback_reason: Option<String>,
    /// The routed model is unavailable and no backup may be used.
    pub unavailable: Option<String>,
}

impl ChildRoute {
    /// The binding the first attempt runs on.
    #[must_use]
    pub const fn route(&self) -> Route {
        if self.fallback_reason.is_some() {
            Route::Backup
        } else {
            Route::Primary
        }
    }
}

/// The pre-spawn availability check's inputs; `skip` for a real fork,
/// which runs on the parent's model.
#[derive(Debug, Clone, Copy)]
pub struct PreSpawn {
    pub allow_backup: bool,
    pub skip: bool,
}

/// The executor row by explicit name: only a row the requester may see;
/// without a requester an install row by name, else by model id. A plugin
/// row is found only because the lane's executor binding names it.
async fn executor_row(
    registry: &ModelRegistry,
    host: &dyn RouteHost,
    who: &Requester,
    name: &str,
) -> Result<Option<ModelConfigRow>, sqlx::Error> {
    if is_plugin_model_name(name) {
        let payer = who.sponsor.as_ref().map(|s| s.user_id.as_str());
        return resolve_bound_plugin(registry, payer.or(who.user()), name).await;
    }
    if let Some(user) = who.user() {
        return resolve_by_name(registry, host, who, user, name).await;
    }
    match registry
        .get_model(name)
        .await?
        .filter(|m| m.owner_user_id.is_none())
    {
        Some(m) => Ok(Some(m)),
        None => registry.get_model_by_model_id(name, None).await,
    }
}

/// `resolveChildModel`'s routing: the lane's executor for a planned child (the
/// workspace's, else `executorModel`), else the workspace's, the requester's
/// then the install's binding for the lane;
/// no binding fails loud (never the parent's model). Then the pre-spawn
/// availability check.
///
/// # Errors
/// Node's thrown messages (unregistered executor, unbound lane), or a
/// database failure.
pub async fn resolve_child_model(
    registry: &ModelRegistry,
    host: &dyn RouteHost,
    who: &Requester,
    child_role: &str,
    has_plan: bool,
    requested_lane: Option<&str>,
    pre_spawn: PreSpawn,
) -> Result<ChildRoute, String> {
    let db = |e: sqlx::Error| e.to_string();
    let lane_requested = as_lane(requested_lane);
    if requested_lane.is_some_and(|r| !r.is_empty()) && lane_requested.is_none() {
        tracing::info!(
            child_role,
            ?requested_lane,
            "Spawn topic is not a model lane — using it for the topic path only"
        );
    }
    let lane = lane_requested.unwrap_or(child_role).to_owned();
    let own = setting(registry, who, &lane, Slot::Executor)
        .await
        .map_err(db)?;
    let executor = match &own {
        Some(set) => Some(set.model_name.clone()),
        None => host
            .executor_model(canonical_topic(&lane))
            .filter(|e| !e.is_empty()),
    };
    let mut candidate: Option<ModelConfigRow> = None;
    let mut via_executor = false;
    if let Some(name) = executor.as_deref() {
        if has_plan {
            let row = match &own {
                Some(set) => set.model(registry).await.map_err(|e| e.to_string())?,
                None => executor_row(registry, host, who, name)
                    .await
                    .map_err(db)?
                    .ok_or_else(|| {
                        format!(
                            "Topic '{lane}' has executorModel '{name}' but no such model is registered. \
                             Fix it on the Topics page or clear the executor binding."
                        )
                    })?,
            };
            tracing::info!(%lane, child_role, executor_model = %row.model_id, "Planned child routed to the lane executorModel (cheap executor path)");
            candidate = Some(row);
            via_executor = true;
        } else {
            tracing::info!(%lane, child_role, executor_model = name, "Plan-less child: skipping configured executorModel, resolving topic primary (recon path)");
        }
    }
    if candidate.is_none() {
        candidate = resolve_by_topic(registry, host, who, &lane, false)
            .await
            .map_err(|e| e.to_string())?;
    }
    let Some(row) = candidate.filter(|r| !r.model_id.is_empty()) else {
        return Err(format!(
            "No model bound to the '{lane}' lane, which is where a '{child_role}' child runs. \
             Bind one on the Topics page."
        ));
    };
    let routed = choice(&row);
    let mut model = routed.clone();
    let mut fallback_reason = None;
    let mut unavailable = None;
    if !pre_spawn.skip {
        let backup = async {
            resolve_by_topic(registry, host, who, &lane, true)
                .await
                .map(|r| r.as_ref().map(Target::from))
        };
        match route_around_unavailable(
            host,
            &lane,
            &Target::from(&row),
            pre_spawn.allow_backup,
            backup,
        )
        .await
        {
            PreSpawnRoute::Primary => {}
            PreSpawnRoute::Deny(reason) => unavailable = Some(reason),
            PreSpawnRoute::Backup { target, reason } => {
                tracing::warn!(%lane, child_role, from = %row.model_id, to = %target.model_id, %reason, "Lane model unavailable before spawn — the child starts on the lane backup");
                model = ModelChoice {
                    model_id: target.model_id,
                    name: target.name,
                    from_workspace: target.from_workspace,
                };
                fallback_reason = Some(reason);
            }
        }
    }
    Ok(ChildRoute {
        model,
        lane,
        routed,
        via_executor,
        has_executor: executor.is_some(),
        fallback_reason,
        unavailable,
    })
}

/// The spawn's refusal after routing, in Node's order: a
/// `routePolicy.primaryModel` that is not the route, then an unavailable
/// lane. `None`: the child may start.
pub async fn route_refusal(
    registry: &ModelRegistry,
    host: &dyn RouteHost,
    who: &Requester,
    route: &ChildRoute,
    primary_model: Option<&str>,
) -> Option<String> {
    if let Some(requested) = primary_model.filter(|p| !p.is_empty())
        && requested != route.routed.model_id
        && requested != route.routed.name
    {
        // A planned child is checked against its executor; name the lane's
        // primary beside it, not the model of the child's role.
        let (primary, role);
        let by = if route.via_executor {
            let lane = Requester {
                role: None,
                ..who.clone()
            };
            primary = resolve_by_topic(registry, host, &lane, &route.lane, false)
                .await
                .ok()
                .flatten()
                .map(|r| choice(&r));
            RoutedBy::Executor(primary.as_ref())
        } else {
            role = setting(registry, who, &route.lane, Slot::Primary)
                .await
                .ok()
                .flatten()
                .and_then(|set| set.role);
            role.as_deref().map_or(RoutedBy::Lane, RoutedBy::Role)
        };
        return Some(route_mismatch_message(
            requested,
            &route.lane,
            &route.routed,
            by,
        ));
    }
    route
        .unavailable
        .as_ref()
        .map(|u| format!("{u}. No child was started; ask the user to fix or rebind the lane."))
}
