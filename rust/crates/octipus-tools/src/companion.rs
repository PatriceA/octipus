//! The companion's grants in the approval route
//! (src/core/companion/permissions.ts, tool-policy.ts `companionControllerTools`,
//! maintenance.ts `maintenanceRuntime`): owner-enabled coordination, a
//! maintenance session's activation and delegated profile, and a companion
//! goal's approved execution policy.
//!
//! Every check re-reads its rows (scope, settings, session, goal, incident)
//! at decision time, so a disabled companion, a paused goal, a changed
//! maintenance binding or an archived workspace bites at the next call. A
//! failed lookup grants nothing: the call keeps asking.

use std::collections::BTreeSet;

use octipus_models::js::stringify;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::middleware::Caller;
use crate::run_profile::{Call, PermissionProfile};
use crate::workspace_fs::{WorkspaceFs, is_real_user_id};

/// `maintenanceRuntime(scope)`: the owner's maintenance directories,
/// resolved, and the binding (sha256 of the parsed configuration) a
/// maintenance session was started under.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // the configuration's own flags
pub struct MaintenanceRuntime {
    pub roots: Vec<String>,
    pub host_services: bool,
    pub ssh_agent: bool,
    pub allow_activation: bool,
    pub binding: String,
}

/// `companionMaintenanceSchema.parse(value)` in schema key order (the
/// binding hashes this form), or why it does not parse.
fn parse_maintenance(value: Option<&Value>) -> Result<Value, String> {
    const KEYS: [&str; 7] = [
        "enabled",
        "userId",
        "roots",
        "hostServices",
        "sshAgent",
        "allowActivation",
        "interruptionPolicy",
    ];
    let empty = Map::new();
    let o = match value {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(o)) => o,
        Some(_) => return Err("not an object".into()),
    };
    if let Some(k) = o.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!("unrecognized key {k}"));
    }
    let flag = |k: &str| match o.get(k) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{k} is not a boolean")),
    };
    let user = match o.get("userId") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if is_real_user_id(s) => json!(s),
        Some(_) => return Err("userId is not a uuid".into()),
    };
    let roots = match o.get("roots") {
        None => Vec::new(),
        Some(Value::Array(a))
            if a.len() <= 30
                && a.iter().all(|r| {
                    r.as_str()
                        .is_some_and(|s| s.starts_with('/') && s.encode_utf16().count() <= 2000)
                }) =>
        {
            a.clone()
        }
        Some(_) => return Err("roots are invalid".into()),
    };
    let policy = match o.get("interruptionPolicy") {
        None => json!("wait"),
        Some(Value::String(s)) if s == "wait" || s == "interrupt" => json!(s),
        Some(_) => return Err("interruptionPolicy is invalid".into()),
    };
    let enabled = flag("enabled")?;
    if enabled && (user.is_null() || roots.is_empty()) {
        return Err("Choose an owner and at least one maintenance directory".into());
    }
    Ok(json!({
        "enabled": enabled,
        "userId": user,
        "roots": roots,
        "hostServices": flag("hostServices")?,
        "sshAgent": flag("sshAgent")?,
        "allowActivation": flag("allowActivation")?,
        "interruptionPolicy": policy,
    }))
}

/// `maintenanceRuntime({ userId })` over the raw
/// `security.companionMaintenance` setting.
///
/// # Errors
/// Node's message when the runtime is not configured for this user or a
/// directory is unavailable or moved.
pub fn maintenance_runtime(
    config: Option<&Value>,
    user_id: &str,
) -> Result<MaintenanceRuntime, String> {
    let config = parse_maintenance(config)?;
    let roots: Vec<String> = config["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if config["enabled"] != Value::Bool(true)
        || config["userId"].as_str() != Some(user_id)
        || roots.is_empty()
    {
        return Err("Configure your maintenance runtime in Settings → CLI tools".into());
    }
    let mut resolved = Vec::with_capacity(roots.len());
    for root in &roots {
        let path = std::fs::canonicalize(root)
            .map_err(|_| "A maintenance directory is unavailable".to_owned())?;
        if !path.is_dir() {
            return Err("A maintenance directory is unavailable".into());
        }
        let path = path.to_string_lossy().into_owned();
        if *root != path {
            return Err(
                "Maintenance directory target changed; save the resolved directory in Settings"
                    .into(),
            );
        }
        resolved.push(path);
    }
    let binding = crate::cli_agent::args::hex(&Sha256::digest(stringify(&config).as_bytes()));
    Ok(MaintenanceRuntime {
        roots: resolved,
        host_services: config["hostServices"] == Value::Bool(true),
        ssh_agent: config["sshAgent"] == Value::Bool(true),
        allow_activation: config["allowActivation"] == Value::Bool(true),
        binding,
    })
}

/// `companionControllerTools(mode, enabled, userTurn)`.
#[must_use]
pub fn controller_tools(mode: &str, enabled: bool, user_turn: bool) -> BTreeSet<&'static str> {
    const READS: [&str; 7] = [
        "companion__list",
        "companion__read",
        "companion__inspect_session",
        "companion__read_part",
        "companion__read_report",
        "companion__heartbeat_status",
        "tasks__list_tasks",
    ];
    const WRITES: [&str; 8] = [
        "companion__request_briefing",
        "companion__update",
        "companion__adopt",
        "companion__start_session",
        "companion__message_session",
        "companion__control_session",
        "companion__detect_incident",
        "companion__advance_incident",
    ];
    let mut set: BTreeSet<&'static str> = READS.into_iter().collect();
    if user_turn {
        set.extend([
            "companion__find_sessions",
            "companion__read_session",
            "tasks__create_task",
            "tasks__add_tasks",
            "companion__remember_instruction",
            "companion__retire_instruction",
        ]);
    } else {
        set.insert("companion__report");
    }
    if enabled && mode != "observe" {
        set.extend(WRITES);
        if mode == "repair" {
            set.extend(["companion__verify_incident", "companion__start_maintenance"]);
        }
        if user_turn {
            set.extend([
                "companion__create",
                "companion__start_thread",
                "companion__reopen_incident",
            ]);
        }
    }
    set.extend(["send_status_update", "request_user_approval"]);
    set
}

/// The caller may hold a companion grant at all: a personal-workspace,
/// local turn with a session (Node's shared preconditions).
fn eligible(caller: &Caller) -> Option<(&str, &str)> {
    let ws = caller.workspace_id.as_deref()?;
    (is_real_user_id(&caller.session_id)
        && is_real_user_id(ws)
        && is_real_user_id(&caller.user_id)
        && caller.trigger != "remote")
        .then_some((caller.session_id.as_str(), ws))
}

fn lookup<T>(result: Result<T, sqlx::Error>, what: &str) -> Option<T> {
    result
        .map_err(|err| tracing::warn!(%err, what, "Companion grant lookup failed; asking instead"))
        .ok()
}

/// `companionScopeAvailable`: the caller's own, unarchived personal
/// workspace, and an active local account.
async fn scope_available(db: &PgPool, caller: &Caller, ws: &str) -> bool {
    let found = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM workspaces w JOIN users u ON u.id = w.user_id
           WHERE w.id = $1::uuid AND w.user_id = $2::uuid AND w.kind = 'personal'
             AND w.archived_at IS NULL AND u.is_active AND u.kind = 'local')",
    )
    .bind(ws)
    .bind(&caller.user_id)
    .fetch_one(db)
    .await;
    lookup(found, "scope").unwrap_or(false)
}

/// A companion goal's approved run profile (`companionGoalProfile`).
#[derive(Debug, Clone)]
pub struct GoalProfile {
    pub goal_id: String,
    pub profile: PermissionProfile,
}

/// `companionGoalProfile(caller)`: the session is the active owner link of
/// a live goal whose execution policy this user approved with
/// `executionScope: run`.
pub async fn goal_profile(db: &PgPool, caller: &Caller) -> Option<GoalProfile> {
    let (session, ws) = eligible(caller)?;
    if !scope_available(db, caller, ws).await {
        return None;
    }
    let row: Option<(String, Option<String>)> = lookup(
        sqlx::query_as(
            "SELECT g.id::text, g.execution_policy::text FROM companion_goals g
               JOIN companion_session_links l ON l.goal_id = g.id
               JOIN sessions s ON s.id = l.session_id
             WHERE g.user_id = $1::uuid AND g.workspace_id = $2::uuid
               AND g.state IN ('active', 'queued', 'waiting') AND l.session_id = $3::uuid
               AND l.pipeline_id IS NULL AND l.active AND l.ownership = 'owner'
               AND s.user_id = $1::uuid AND s.workspace_id = $2::uuid AND s.status = 'active'
               AND s.group_channel_id IS NULL
             LIMIT 1",
        )
        .bind(&caller.user_id)
        .bind(ws)
        .bind(session)
        .fetch_optional(db)
        .await,
        "goal",
    )?;
    let (goal_id, policy) = row?;
    let policy: Value = serde_json::from_str(&policy?).ok()?;
    let profile = PermissionProfile::parse(policy.get("profile")?)?;
    (policy.get("approvedBy").and_then(Value::as_str) == Some(caller.user_id.as_str())
        && profile.run())
    .then_some(GoalProfile { goal_id, profile })
}

/// `companionCoordinationAllowed(caller, call)`: a scoped controller
/// operation of the session the owner enabled as supervisor.
pub async fn coordination_allowed(db: &PgPool, caller: &Caller, call: &Call) -> bool {
    if call.tool_id != "companion" {
        return false;
    }
    let Some((session, ws)) = eligible(caller) else {
        return false;
    };
    if !scope_available(db, caller, ws).await {
        return false;
    }
    let autonomy: Option<String> = lookup(
        sqlx::query_scalar(
            "SELECT c.autonomy FROM companion_settings c JOIN sessions s ON s.id = c.supervisor_session_id
             WHERE c.user_id = $1::uuid AND c.workspace_id = $2::uuid
               AND c.supervisor_session_id = $3::uuid AND c.enabled AND s.status = 'active'
               AND s.user_id = $1::uuid AND s.workspace_id = $2::uuid AND s.group_channel_id IS NULL
             LIMIT 1",
        )
        .bind(&caller.user_id)
        .bind(ws)
        .bind(session)
        .fetch_optional(db)
        .await,
        "coordination",
    )
    .flatten();
    let Some(autonomy) = autonomy else {
        return false;
    };
    let name = format!(
        "companion__{}",
        call.tool_name.as_deref().unwrap_or_default()
    );
    autonomy != "observe"
        && controller_tools(&autonomy, true, caller.trigger == "user").contains(name.as_str())
}

/// `companionExecutionCall(call)`: a companion verification or maintenance
/// run is judged as the shell run it performs.
#[must_use]
pub fn execution_call(call: &Call) -> Call {
    let maintenance = ["verify_incident", "maintenance_run", "maintenance_check"];
    if call.tool_id != "companion"
        || !maintenance.contains(&call.tool_name.as_deref().unwrap_or_default())
    {
        return call.clone();
    }
    let a = call.args.clone().unwrap_or_default();
    let mut args = Map::new();
    // JSON keeps a key that is present (even `null`); `cwd ?? root` falls back.
    let mut put = |k: &str, v: Option<&Value>| {
        if let Some(v) = v {
            args.insert(k.into(), v.clone());
        }
    };
    put("command", a.get("command"));
    put(
        "cwd",
        a.get("cwd").filter(|v| !v.is_null()).or(a.get("root")),
    );
    put("timeout", a.get("timeout"));
    put("network", a.get("network"));
    put("useShell", a.get("useShell"));
    Call {
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("run".into()),
        args: Some(args),
    }
}

/// A maintenance session's delegated profile (`companionMaintenanceProfile`).
#[derive(Debug, Clone)]
pub struct MaintenanceProfile {
    pub goal_id: String,
    pub runtime: MaintenanceRuntime,
    pub profile: PermissionProfile,
}

/// `companionMaintenanceProfile(caller)`: an active chat session started
/// for maintenance under the current runtime binding and the repair
/// settings' current revision, its incident (if any) still repairing at
/// this strategy, and an active owner link to a live goal.
#[allow(clippy::too_many_lines)] // Node's checks, in Node's order
pub async fn maintenance_profile(db: &PgPool, caller: &Caller) -> Option<MaintenanceProfile> {
    let (session, ws) = eligible(caller)?;
    if !scope_available(db, caller, ws).await {
        return None;
    }
    let context: Option<Option<String>> = lookup(
        sqlx::query_scalar(
            "SELECT (context->'companionMaintenance')::text FROM sessions
             WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid
               AND status = 'active' AND kind = 'chat' AND group_channel_id IS NULL",
        )
        .bind(session)
        .bind(&caller.user_id)
        .bind(ws)
        .fetch_optional(db)
        .await,
        "maintenance session",
    )?;
    let repair: Value = serde_json::from_str(&context??).ok()?;
    if !repair.is_object() {
        return None;
    }
    let runtime =
        maintenance_runtime(caller.companion_maintenance.as_ref(), &caller.user_id).ok()?;
    if repair.get("binding").and_then(Value::as_str) != Some(runtime.binding.as_str()) {
        return None;
    }
    let revision: Option<i32> = lookup(
        sqlx::query_scalar(
            "SELECT revision FROM companion_settings
             WHERE user_id = $1::uuid AND workspace_id = $2::uuid AND enabled AND autonomy = 'repair'
             LIMIT 1",
        )
        .bind(&caller.user_id)
        .bind(ws)
        .fetch_optional(db)
        .await,
        "repair settings",
    )?;
    if revision.map(i64::from) != repair.get("authorityRevision").and_then(Value::as_i64) {
        return None;
    }
    if let Some(incident) = repair.get("incidentId").and_then(Value::as_str) {
        if !is_real_user_id(incident) {
            return None;
        }
        let row: Option<(String, i32, String)> = lookup(
            sqlx::query_as(
                "SELECT state, jsonb_array_length(strategies), session_id::text
                   FROM companion_incidents WHERE id = $1::uuid",
            )
            .bind(incident)
            .fetch_optional(db)
            .await,
            "incident",
        )?;
        let (state, strategies, affected) = row?;
        if state != "repairing"
            || Some(i64::from(strategies)) != repair.get("strategyIndex").and_then(Value::as_i64)
        {
            return None;
        }
        let status: Option<String> = lookup(
            sqlx::query_scalar(
                "SELECT status::text FROM sessions
                 WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid",
            )
            .bind(&affected)
            .bind(&caller.user_id)
            .bind(ws)
            .fetch_optional(db)
            .await,
            "affected session",
        )?;
        if status.as_deref() != Some("active") {
            return None;
        }
    }
    let goal_id: Option<String> = lookup(
        sqlx::query_scalar(
            "SELECT g.id::text FROM companion_goals g
               JOIN companion_session_links l ON l.goal_id = g.id
             WHERE l.session_id = $1::uuid AND l.active AND l.ownership = 'owner'
               AND g.user_id = $2::uuid AND g.workspace_id = $3::uuid
               AND g.state IN ('active', 'queued', 'waiting')
             LIMIT 1",
        )
        .bind(session)
        .bind(&caller.user_id)
        .bind(ws)
        .fetch_optional(db)
        .await,
        "maintenance goal",
    )?;
    let profile = PermissionProfile::parse(&json!({
        "executionScope": "run",
        "repoPath": runtime.roots[0],
        "repoPaths": runtime.roots[1..],
        "hostServices": runtime.host_services,
        "overnight": true,
    }))?;
    Some(MaintenanceProfile {
        goal_id: goal_id?,
        runtime,
        profile,
    })
}

/// `companionActivationAllowed(caller, call)`.
pub async fn activation_allowed(db: &PgPool, caller: &Caller, call: &Call) -> bool {
    let name = call.tool_name.as_deref().unwrap_or_default();
    if call.tool_id != "companion"
        || !["activate", "maintenance_review", "reconcile_activation"].contains(&name)
    {
        return false;
    }
    let Some(m) = maintenance_profile(db, caller).await else {
        return false;
    };
    name != "activate" || m.runtime.allow_activation
}

/// `companionProfileCall(caller, call, true)`: the execution call with its
/// working directory resolved inside the maintenance roots.
///
/// # Errors
/// A working directory outside the roots (Node's `WorkspaceFS.resolve`
/// throws, which fails the call).
pub fn maintenance_profile_call(runtime: &MaintenanceRuntime, call: &Call) -> Result<Call, String> {
    let mut normalized = execution_call(call);
    let fs = WorkspaceFs::with_root(&runtime.roots[0], &runtime.roots[1..]);
    let args = normalized.args.get_or_insert_with(Map::new);
    let wanted = args
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or(&runtime.roots[0])
        .to_owned();
    let cwd = fs
        .resolve(&wanted)
        .map_err(|_| format!("Path is outside the workspace: {wanted}"))?;
    args.insert("cwd".into(), json!(cwd));
    Ok(normalized)
}

/// `classifyCompanionBlocker`: a hint for investigation, never proof of a cause.
#[must_use]
pub fn classify_blocker(text: &str) -> &'static str {
    use std::sync::LazyLock;
    static RULES: LazyLock<Vec<(&str, Option<fancy_regex::Regex>)>> = LazyLock::new(|| {
        [
            ("unknown_outcome", r"unknown outcome|receipt.*interrupt|uncertain|suspected_command_outcome"),
            ("authentication", r"permission denied \(publickey\)|missing or incomplete configuration|unauthorized|authentication"),
            ("authorization", r"flow.guard|approval|outside.*profile|policy|consent"),
            ("environment", r"sdk location|read.only file system|no such file|not found|bwrap|device|adb|gradle.*lock"),
            ("model", r"model.*unavailable|no local model|model.*bound"),
            ("test", r"test.*fail|assertion|FAIL|expected.*received"),
        ]
        .map(|(c, r)| (c, fancy_regex::Regex::new(&format!("(?i){r}")).ok()))
        .into()
    });
    RULES
        .iter()
        .find(|(_, re)| {
            re.as_ref()
                .is_some_and(|re| re.is_match(text).unwrap_or(false))
        })
        .map_or("execution", |(c, _)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_tools_follow_node() {
        let observe = controller_tools("observe", true, true);
        assert!(observe.contains("companion__read") && observe.contains("tasks__create_task"));
        assert!(!observe.contains("companion__update"));
        let coord = controller_tools("coordinate", true, false);
        assert!(coord.contains("companion__update") && coord.contains("companion__report"));
        assert!(
            !coord.contains("companion__verify_incident") && !coord.contains("companion__create")
        );
        let repair = controller_tools("repair", true, true);
        assert!(
            repair.contains("companion__start_maintenance") && repair.contains("companion__create")
        );
        assert!(!repair.contains("companion__report"));
        // Only on the owner's turn, with supervision on and more than observing.
        let thread = "companion__start_thread";
        assert!(
            repair.contains(thread) && controller_tools("coordinate", true, true).contains(thread)
        );
        assert!(!coord.contains(thread) && !observe.contains(thread));
        assert!(!controller_tools("repair", false, true).contains(thread));
    }

    #[test]
    fn maintenance_config_parses_like_zod() {
        assert!(parse_maintenance(None).is_ok());
        assert!(parse_maintenance(Some(&json!({ "extra": 1 }))).is_err());
        assert!(parse_maintenance(Some(&json!({ "enabled": true }))).is_err());
        assert!(parse_maintenance(Some(&json!({ "roots": ["rel"] }))).is_err());
        let parsed = parse_maintenance(Some(&json!({
            "roots": ["/r"], "enabled": true, "userId": "11111111-1111-4111-8111-111111111111"
        })))
        .unwrap();
        // Schema order with defaults: the binding hashes this exact text.
        assert_eq!(
            stringify(&parsed),
            r#"{"enabled":true,"userId":"11111111-1111-4111-8111-111111111111","roots":["/r"],"hostServices":false,"sshAgent":false,"allowActivation":false,"interruptionPolicy":"wait"}"#
        );
    }

    #[test]
    fn execution_call_maps_maintenance_runs_to_shell() {
        let call = Call {
            tool_id: "companion".into(),
            tool_name: Some("maintenance_run".into()),
            action: "maintenance_run".into(),
            args: json!({ "command": "make", "root": "/r", "cwd": null, "extra": 1 })
                .as_object()
                .cloned(),
        };
        let shell = execution_call(&call);
        assert_eq!(
            (shell.tool_id.as_str(), shell.action.as_str()),
            ("shell", "execute")
        );
        assert_eq!(
            Value::Object(shell.args.unwrap()),
            json!({ "command": "make", "cwd": "/r" })
        );
        let other = Call {
            tool_name: Some("update".into()),
            ..call
        };
        assert_eq!(execution_call(&other).tool_id, "companion");
    }
}

#[cfg(test)]
mod classify_tests {
    use super::classify_blocker;

    #[test]
    fn classifies_in_node_order() {
        for (text, want) in [
            (
                "Execution receipt interrupted; inspect effects",
                "unknown_outcome",
            ),
            ("Permission denied (publickey)", "authentication"),
            ("blocked by policy", "authorization"),
            ("No such file or directory", "environment"),
            ("model is unavailable", "model"),
            ("2 tests failed", "test"),
            ("exploded", "execution"),
        ] {
            assert_eq!(classify_blocker(text), want, "{text}");
        }
    }
}
