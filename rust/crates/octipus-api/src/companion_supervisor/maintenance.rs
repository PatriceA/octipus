//! The maintenance runtime (`maintenance.ts`) and the checkout and
//! maintenance-path claims (`scheduling.ts`): what `maintenance_run` and
//! `maintenance_inspect` execute under, and what the dispatcher reserves
//! before it starts a supervised session.
//!
//! The runtime is the operator's: `security.companionMaintenance` names its
//! owner, directories and host services, and every call re-reads it. A
//! session acts only while [`maintenance_profile`] still holds (binding,
//! repair settings' revision, incident strategy, owner link); a command is
//! judged as the shell run it is and never auto-approved beyond that
//! delegated profile.

use std::collections::BTreeSet;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use octipus_tools::ToolContext;
use octipus_tools::companion::{MaintenanceProfile, MaintenanceRuntime, maintenance_profile};
use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::paths::is_inside;
use octipus_tools::permissions::{Rules, Scope, check};
use octipus_tools::shell::exec::{self, ExecOptions, ShellExecResult};
use octipus_tools::shell::policy::{command_policy_violation, permission_action};
use octipus_tools::shell::sandbox::{CliRuntime, SandboxMode, approved_cli_runtimes};
use octipus_tools::workspace_fs::WorkspaceFs;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::project_folder::{Error as ProjectError, checkout};

/// What `maintenance_inspect` reads at most (a file larger than this is refused).
pub(crate) const INSPECT_LIMIT: u64 = 2 * 1024 * 1024;
/// A maintenance directory holding the activation receipts could forge them.
pub(crate) const STATE_DIR_REFUSED: &str =
    "A maintenance directory contains Octipus's activation state; choose another directory";
/// One page of a file, in UTF-16 units.
const PAGE: usize = 16_000;

/// The install's `security.companionMaintenance`, the shell's sandbox
/// settings and the permission rules, as of this call (Node's `getConfig()`).
pub(crate) struct Host {
    pub config: Option<Value>,
    rules: Rules,
    sandbox: SandboxMode,
    ssh_agent: bool,
    /// `security.cliRuntimes` as configured (approved per run).
    cli_runtimes: Vec<CliRuntime>,
}

impl Host {
    /// `None`: no live settings, which grant nothing.
    pub(crate) async fn read(state: &AppState) -> Option<Self> {
        let settings = state.native.as_ref()?.settings().current().await?;
        let s = &settings.service;
        let configured: Vec<CliRuntime> = s
            .get("security.cliRuntimes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(CliRuntime {
                    name: e.get("name")?.as_str()?.to_owned(),
                    path: e.get("path")?.as_str()?.to_owned(),
                    resolved_path: e.get("resolvedPath")?.as_str()?.to_owned(),
                })
            })
            .collect();
        Some(Self {
            config: s.get("security.companionMaintenance").cloned(),
            rules: Rules::from_setting(Some(&settings.permission_rules)),
            sandbox: SandboxMode::from_setting(
                s.get("security.shellSandbox").and_then(Value::as_str),
            ),
            ssh_agent: s.get("security.shellSshAgent") == Some(&Value::Bool(true)),
            cli_runtimes: configured,
        })
    }

    /// `maintenanceRuntime({ userId })`.
    pub(crate) fn runtime(&self, user: &str) -> Result<MaintenanceRuntime, String> {
        let runtime = octipus_tools::companion::maintenance_runtime(self.config.as_ref(), user)?;
        if super::activation::overlaps_state_dir(runtime.roots.iter().map(String::as_str)) {
            return Err(STATE_DIR_REFUSED.into());
        }
        Ok(runtime)
    }

    /// The configured roots, as written, reach Octipus's activation state.
    pub(crate) fn roots_hold_state_dir(&self) -> bool {
        let roots = self.config.as_ref().and_then(|c| c.get("roots"));
        super::activation::overlaps_state_dir(
            roots
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
    }

    /// `interruptionPolicy === 'wait'` (the default; a config that does not
    /// parse has no runtime at all).
    pub(crate) fn waits(&self) -> bool {
        self.config
            .as_ref()
            .and_then(|c| c.get("interruptionPolicy"))
            .and_then(Value::as_str)
            != Some("interrupt")
    }

    /// The caller a maintenance tool acts as: a background session that
    /// cannot be asked (a call must already be covered, never prompted).
    pub(crate) fn caller(&self, ctx: &ToolContext) -> Caller {
        Caller {
            agent_id: ctx.agent_id.clone(),
            user_id: ctx.user_id.clone(),
            session_id: ctx.session_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            role: ctx.role.clone(),
            root: ctx.root,
            attended: Some(false),
            trigger: ctx.trigger.clone(),
            companion_maintenance: self.config.clone(),
            ..Caller::default()
        }
    }
}

/// `maintenanceDirectory(scope, path)`: `path` resolved inside the approved
/// roots. The result is a real path: a lexical or symlink escape is refused.
///
/// # Errors
/// Node's message for a path outside the roots.
pub(crate) fn directory(runtime: &MaintenanceRuntime, path: &str) -> Result<String, String> {
    WorkspaceFs::with_root(&runtime.roots[0], &runtime.roots[1..])
        .resolve(path)
        .map_err(|_| format!("Path is outside the workspace: {path}"))
}

/// What `maintenance_run` takes.
pub(crate) struct Run {
    pub command: String,
    pub cwd: String,
    pub timeout_ms: Option<u64>,
    pub network: bool,
    pub use_shell: bool,
}

/// `maintenance_run`'s result, as the shell tool answers.
pub(crate) fn result_json(r: &ShellExecResult) -> Value {
    json!({
        "stdout": &r.stdout, "stderr": &r.stderr, "exitCode": r.exit_code, "killed": r.killed,
        "timedOut": r.timed_out, "aborted": r.aborted, "signal": r.signal,
    })
}

/// The sandbox a maintenance command runs in: never weaker than `auto`
/// (`required` without host services), and no command runs unconfined.
///
/// # Errors
/// No sandbox runner is available.
fn confinement(
    configured: SandboxMode,
    host_services: bool,
    runner: bool,
) -> Result<SandboxMode, String> {
    if !runner {
        return Err(
            "Maintenance commands need a process sandbox (bwrap or firejail); none is available"
                .into(),
        );
    }
    let floor = if host_services {
        SandboxMode::Auto
    } else {
        SandboxMode::Required
    };
    Ok(if configured == SandboxMode::Required {
        configured
    } else {
        floor
    })
}

/// `companionMaintenanceProfile(context)`.
async fn profile(db: &PgPool, host: &Host, ctx: &ToolContext) -> Option<MaintenanceProfile> {
    maintenance_profile(db, &host.caller(ctx)).await
}

/// The same runtime binding and a maintenance profile that still holds.
async fn authority_holds(state: &AppState, db: &PgPool, ctx: &ToolContext, binding: &str) -> bool {
    let Some(h) = Host::read(state).await else {
        return false;
    };
    h.runtime(&ctx.user_id).is_ok_and(|r| r.binding == binding)
        && profile(db, &h, ctx).await.is_some()
}

/// `runMaintenance`: the command in the session's maintenance runtime.
/// Refused unless the maintenance profile holds now and the shell policy
/// (content, DENY, and a covering approval; none is ever asked for) lets
/// this exact call run, then re-checked just before it starts.
///
/// # Errors
/// Node's refusals, as the message the model reads.
#[allow(clippy::too_many_lines)] // Node's `runMaintenance` steps, in Node's order
pub(crate) async fn run(
    state: &AppState,
    ctx: &ToolContext,
    input: Run,
) -> Result<ShellExecResult, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    // Every refusal here is before anything ran: a definite no-op.
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let runtime = host.runtime(&ctx.user_id).map_err(|e| fail(&e))?;
    if profile(db, &host, ctx).await.is_none() {
        return Err(fail("Maintenance binding was revoked, paused or changed"));
    }
    let cwd = directory(&runtime, &input.cwd).map_err(|e| fail(&e))?;
    if let Some(violation) = command_policy_violation(&input.command) {
        return Err(ToolError::NotExecuted(violation));
    }
    let action = permission_action(&input.command);
    let mut args = Map::new();
    args.insert("command".into(), json!(input.command));
    args.insert("cwd".into(), json!(cwd));
    if let Some(t) = input.timeout_ms {
        args.insert("timeout".into(), json!(t));
    }
    args.insert("network".into(), json!(input.network));
    args.insert("useShell".into(), json!(input.use_shell));
    let scope = Scope {
        user_id: ctx.user_id.clone(),
        session_id: ctx.session_id.clone(),
        workspace_id: ctx.workspace_id.clone(),
        email: false,
        account_authority: false,
    };
    // The shell's own manifest: `execute_elevated` stays DENY by default.
    let manifest = octipus_tools::shell::tool::PERMISSIONS
        .iter()
        .find(|p| p.action == action);
    let checked = check(
        db,
        &host.rules,
        &scope,
        "shell",
        action,
        &args,
        manifest,
        true,
    )
    .await
    .map_err(ToolError::NotExecuted)?;
    let decision = route_approval(
        db,
        &host.caller(ctx),
        &ApprovalCall {
            tool_id: "shell".into(),
            action: action.into(),
            tool_name: Some("run".into()),
            args: Some(args.clone()),
            scoped_args: args,
            ..ApprovalCall::default()
        },
        checked.level,
        checked.reason,
        checked.source,
    )
    .await
    .map_err(|e| ToolError::NotExecuted(e.message().to_owned()))?;
    if decision.route != Route::Execute {
        return Err(ToolError::NotExecuted(decision.reason.unwrap_or_else(
            || "Shell operation is outside maintenance authority".into(),
        )));
    }
    reserve_maintenance_paths(
        state,
        db,
        &host,
        &ctx.user_id,
        ctx.workspace_id.as_deref(),
        &ctx.session_id,
    )
    .await
    .map_err(|e| ToolError::NotExecuted(e.to_string()))?
    .map_or(Ok(()), |reason| {
        Err(ToolError::NotExecuted(format!(
            "Another supervised execution owns an overlapping maintenance directory ({reason})"
        )))
    })?;
    // Authority could change while waiting for the claim.
    if !authority_holds(state, db, ctx, &runtime.binding).await {
        return Err(fail("Maintenance authority changed before dispatch"));
    }
    let host_services = runtime.host_services;
    let abort = Arc::new(AtomicBool::new(false));
    let mut extra = runtime.roots.clone();
    if host_services {
        extra.push("/var/run/docker.sock".into());
    }
    let options = ExecOptions {
        timeout: Some(Duration::from_millis(input.timeout_ms.unwrap_or(120_000))),
        unsafe_shell: input.use_shell,
        allow_network: input.network || host_services,
        allow_host_usb: host_services,
        allow_host_ssh_agent: Some(runtime.ssh_agent),
        allowed_cwd_roots: Some(runtime.roots.clone()),
        extra_read_write: extra,
        sandbox_mode: confinement(
            host.sandbox,
            host_services,
            // A runner that starts here: one that is only installed (bwrap in
            // Docker) would make `auto` run the command unconfined.
            octipus_tools::shell::sandbox::runner_for(SandboxMode::Auto).is_some(),
        )
        .map_err(|e| fail(&e))?,
        abort: Some(Arc::clone(&abort)),
        ssh_agent_enabled: host.ssh_agent,
        cli_runtimes: approved_cli_runtimes(&host.cli_runtimes),
        ..ExecOptions::default()
    };
    let command = input.command;
    let mut running = tokio::task::spawn_blocking(move || exec::exec(&command, &cwd, &options));
    // The command dies with its authority: re-checked while it runs.
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            done = &mut running => {
                return done.map_err(|e| ToolError::Failed(e.to_string()))?;
            }
            _ = tick.tick() => {
                if !authority_holds(state, db, ctx, &runtime.binding).await {
                    abort.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

enum Inspected {
    Dir(Vec<String>),
    File(Vec<u8>),
}

/// A directory listing or the bytes of a regular file at the real path
/// `real`. The file is opened without following a symlink or waiting on a
/// FIFO, and must be the very inode the path named a moment ago.
fn read_path(real: &str) -> Result<Inspected, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    let io = |e: std::io::Error| ToolError::Failed(e.to_string());
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let meta = std::fs::metadata(real).map_err(io)?;
    if meta.is_dir() {
        let mut names: Vec<String> = std::fs::read_dir(real)
            .map_err(io)?
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        names.truncate(200);
        return Ok(Inspected::Dir(names));
    }
    if !meta.is_file() || meta.len() > INSPECT_LIMIT {
        return Err(fail("Choose a text file smaller than 2 MiB"));
    }
    let fd = rustix::fs::open(
        real,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io(e.into()))?;
    let mut file = std::fs::File::from(fd);
    let opened = file.metadata().map_err(io)?;
    if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
        return Err(fail("Maintenance path changed while it was read"));
    }
    if !opened.is_file() || opened.len() > INSPECT_LIMIT {
        return Err(fail("Choose a text file smaller than 2 MiB"));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(INSPECT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > INSPECT_LIMIT {
        return Err(fail("Choose a text file smaller than 2 MiB"));
    }
    Ok(Inspected::File(bytes))
}

/// `inspectMaintenance`: a directory listing or one page of a text file in
/// the approved roots. The path is resolved to a real path inside the
/// roots first, and the opened file must still be that path.
///
/// # Errors
/// Node's refusals.
pub(crate) async fn inspect(
    state: &AppState,
    ctx: &ToolContext,
    path: &str,
    offset: usize,
) -> Result<(Value, bool), octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    // Every refusal here is before anything ran: a definite no-op.
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let Some(p) = profile(db, &host, ctx).await else {
        return Err(fail("Maintenance authority is unavailable"));
    };
    let real = directory(&p.runtime, path).map_err(|e| fail(&e))?;
    let target = real.clone();
    let found = tokio::task::spawn_blocking(move || read_path(&target))
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))??;
    let bytes = match found {
        Inspected::Dir(names) => return Ok((json!({ "path": real, "entries": names }), false)),
        Inspected::File(bytes) => bytes,
    };
    let units: Vec<u16> = String::from_utf8_lossy(&bytes).encode_utf16().collect();
    let end = offset.saturating_add(PAGE).min(units.len());
    let content =
        String::from_utf16_lossy(units.get(offset.min(units.len())..end).unwrap_or_default());
    let lower = real.to_lowercase();
    let secret = [".env", "credential", "kubeconfig", "id_rsa", "id_ed25519"]
        .iter()
        .any(|k| lower.contains(k));
    Ok((
        json!({
            "path": real, "offset": offset, "content": content,
            "nextOffset": (offset + PAGE < units.len()).then_some(offset + PAGE),
        }),
        secret,
    ))
}

// ── claims (`scheduling.ts`) ────────────────────────────────────────────

/// Nothing else holds a finished action's paths or a stopped pipeline's
/// stage tokens (`releaseCompanionClaims`).
///
/// # Errors
/// A failed statement; the next tick retries.
pub(crate) async fn release_claims(db: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM companion_stage_reservations r USING pipelines p
          WHERE p.id = r.pipeline_id AND p.status NOT IN ('running','awaiting_approval')",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "DELETE FROM companion_claims c USING companion_actions a
          WHERE a.id = c.action_id AND a.status IN ('completed','failed','cancelled','unknown')
            AND NOT EXISTS (SELECT 1 FROM agents w WHERE w.session_id = a.session_id AND w.status = 'running')
            AND NOT EXISTS (SELECT 1 FROM pipelines p WHERE p.session_id = a.session_id
              AND p.status IN ('running','awaiting_approval'))",
    )
    .execute(db)
    .await?;
    Ok(())
}

fn path_of(resource: &str) -> Option<&str> {
    resource
        .strip_prefix("checkout:")
        .or_else(|| resource.strip_prefix("maintenance-root:"))
}

/// The environment and path of a checkout on another machine.
fn remote_of(resource: &str) -> Option<(&str, &str)> {
    resource.strip_prefix("remote:")?.split_once(":/")
}

/// Two resources collide when equal or one directory holds the other on the
/// same machine.
pub(crate) fn overlaps(a: &str, b: &str) -> bool {
    let nested = |x: &str, y: &str| is_inside(x, y) || is_inside(y, x);
    a == b
        || matches!((path_of(a), path_of(b)), (Some(x), Some(y)) if nested(x, y))
        || matches!((remote_of(a), remote_of(b)), (Some(x), Some(y))
            if x.0 == y.0 && nested(&format!("/{}", x.1), &format!("/{}", y.1)))
}

/// The checkout the action's session works in, to claim; `Err(reason)`: the
/// action waits, or it failed because its folder is not its owner's, for
/// which it would wait forever.
async fn own_checkout(
    state: &AppState,
    tx: &mut sqlx::PgTransaction<'_>,
    action: &str,
    (user, ws, session): (&str, Option<&str>, &str),
) -> Result<Result<Option<String>, String>, sqlx::Error> {
    let why = match checkout(state, tx, user, ws, session).await {
        Ok(folder) => return Ok(Ok(folder)),
        Err(ProjectError::Failed(why)) => {
            tracing::error!(session, "The project folder cannot be checked: {why}");
            return Ok(Err(
                "Waiting: the project folder cannot be checked".to_owned()
            ));
        }
        Err(ProjectError::Refused(why)) => format!("Failed: {why}"),
    };
    sqlx::query(
        "UPDATE companion_actions SET status = 'failed', result = $2, updated_at = now()
          WHERE id = $1::uuid AND status = 'queued'",
    )
    .bind(action)
    .bind(&why)
    .execute(&mut **tx)
    .await?;
    Ok(Err(why))
}

/// Whether another session at work holds one of `resources` without a claim.
/// A session's context is its user's, so only what that user may do counts.
async fn held_by_peers(
    state: &AppState,
    tx: &mut sqlx::PgTransaction<'_>,
    host: Option<&Host>,
    session: &str,
    resources: &[String],
) -> Result<bool, sqlx::Error> {
    let peers: Vec<(bool, String, Option<String>, String)> = sqlx::query_as(
        "SELECT coalesce(s.context->>'companionMaintenance', 'false') <> 'false', s.user_id::text,
                s.workspace_id::text, s.id::text
           FROM sessions s WHERE s.id <> $1::uuid
            AND EXISTS (SELECT 1 FROM companion_session_links l WHERE l.session_id = s.id AND l.active AND l.ownership = 'owner')
            AND (EXISTS (SELECT 1 FROM agents a WHERE a.session_id = s.id AND a.status = 'running')
              OR EXISTS (SELECT 1 FROM pipelines p WHERE p.session_id = s.id AND p.status IN ('running','awaiting_approval')))",
    )
    .bind(session)
    .fetch_all(&mut **tx)
    .await?;
    for (peer_maintenance, owner, peer_ws, peer) in peers {
        if peer_maintenance
            && resources.iter().any(|r| r.starts_with("maintenance:"))
            && host.is_some_and(|h| h.runtime(&owner).is_ok())
        {
            return Ok(true);
        }
        match checkout(state, tx, &owner, peer_ws.as_deref(), &peer).await {
            Ok(Some(key)) => {
                if resources.iter().any(|r| overlaps(r, &key)) {
                    return Ok(true);
                }
            }
            Ok(None) | Err(ProjectError::Refused(_)) => {}
            Err(ProjectError::Failed(why)) => {
                tracing::error!(
                    session = peer,
                    "The project folder cannot be checked: {why}"
                );
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `reserveCompanionPaths`, called with the `dispatch` claim mutex held:
/// `Ok(None)` and the action's paths are claimed; `Some(reason)` it waits.
/// It takes no other connection than `tx`: read `host` before the transaction
/// begins, which also loads the settings a first time.
///
/// # Errors
/// A failed query.
pub(crate) async fn reserve(
    state: &AppState,
    tx: &mut sqlx::PgTransaction<'_>,
    host: Option<&Host>,
    action: &str,
) -> Result<Option<String>, sqlx::Error> {
    const BUSY: &str = "Waiting: another session is working in the same folder";
    let busy = || Ok(Some(BUSY.to_owned()));
    let found: Option<(String, bool, Option<String>, String)> = sqlx::query_as(
        "SELECT a.session_id::text, coalesce(s.context->>'companionMaintenance', 'false') <> 'false',
                g.workspace_id::text, g.user_id::text
           FROM companion_actions a JOIN sessions s ON s.id = a.session_id
           JOIN companion_goals g ON g.id = a.goal_id WHERE a.id = $1::uuid",
    )
    .bind(action)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((session, maintenance, ws, user)) = found else {
        return busy();
    };
    let mut resources: Vec<String> = Vec::new();
    if maintenance {
        let Some(runtime) = host.and_then(|h| h.runtime(&user).ok()) else {
            return Ok(Some(
                "Waiting: the maintenance runtime is not configured, or its directory changed"
                    .to_owned(),
            ));
        };
        resources.push(format!("maintenance:{user}"));
        resources.extend(
            runtime
                .roots
                .iter()
                .map(|r| format!("maintenance-root:{r}")),
        );
    } else {
        match own_checkout(state, tx, action, (&user, ws.as_deref(), &session)).await? {
            Ok(own) => resources.extend(own),
            Err(waits) => return Ok(Some(waits)),
        }
    }
    if resources.is_empty() {
        return Ok(None);
    }
    let claims: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.resource, a.session_id::text FROM companion_claims c
           JOIN companion_actions a ON a.id = c.action_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    if claims
        .iter()
        .any(|(r, s)| *s != session && resources.iter().any(|x| overlaps(x, r)))
    {
        return busy();
    }
    if held_by_peers(state, tx, host, &session, &resources).await? {
        return busy();
    }
    for resource in resources {
        sqlx::query(
            "INSERT INTO companion_claims (resource, action_id) VALUES ($1, $2::uuid)
             ON CONFLICT (resource) DO UPDATE SET action_id = EXCLUDED.action_id",
        )
        .bind(resource)
        .bind(action)
        .execute(&mut **tx)
        .await?;
    }
    Ok(None)
}

/// `reserveMaintenancePaths`: before a maintenance command runs, its
/// session's latest action must hold the runtime's paths. `Some(reason)`:
/// another execution owns them.
///
/// # Errors
/// A failed query.
pub(crate) async fn reserve_maintenance_paths(
    state: &AppState,
    db: &PgPool,
    host: &Host,
    user: &str,
    workspace: Option<&str>,
    session: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT id FROM companion_claim_mutex WHERE id = 'dispatch' FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let action: Option<String> = sqlx::query_scalar(
        "SELECT a.id::text FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
          WHERE a.session_id = $1::uuid AND g.user_id = $2::uuid AND g.workspace_id = $3::uuid
          ORDER BY a.created_at DESC LIMIT 1",
    )
    .bind(session)
    .bind(user)
    .bind(workspace)
    .fetch_optional(&mut *tx)
    .await?;
    let out = match action {
        Some(id) => reserve(state, &mut tx, Some(host), &id).await?,
        None => Some("Waiting: this session has no Companion action".to_owned()),
    };
    if out.is_none() {
        tx.commit().await?;
    }
    Ok(out)
}

/// The set of owner-linked pipelines a launch would interrupt, with their
/// session's conversation generation: `(pipeline id, generation)`.
///
/// # Errors
/// A failed query.
pub(crate) async fn owned_runs(
    db: &PgPool,
    goal: &str,
    user: &str,
    workspace: &str,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.id::text, coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '')
           FROM pipelines p JOIN sessions s ON s.id = p.session_id
           JOIN companion_session_links l ON l.session_id = p.session_id
            AND (l.pipeline_id = p.id OR l.pipeline_id IS NULL)
          WHERE p.user_id = $2::uuid AND p.workspace_id = $3::uuid AND l.goal_id = $1::uuid
            AND l.active AND l.ownership = 'owner' AND p.status IN ('running','awaiting_approval')",
    )
    .bind(goal)
    .bind(user)
    .bind(workspace)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_is_equality_or_containment_of_paths_only() {
        assert!(overlaps("checkout:/a/b", "checkout:/a/b"));
        assert!(overlaps("checkout:/a", "maintenance-root:/a/b"));
        assert!(overlaps("maintenance-root:/a/b", "checkout:/a"));
        assert!(!overlaps("checkout:/a/b", "checkout:/a/bc"));
        assert!(!overlaps("maintenance:u", "checkout:/a"));
        assert!(overlaps("maintenance:u", "maintenance:u"));
    }

    #[test]
    fn commands_never_run_unconfined() {
        use SandboxMode::{Auto, Off, Required};
        assert!(confinement(Off, false, false).is_err());
        assert_eq!(confinement(Off, false, true), Ok(Required));
        assert_eq!(confinement(Auto, false, true), Ok(Required));
        assert_eq!(confinement(Off, true, true), Ok(Auto));
        assert_eq!(confinement(Required, true, true), Ok(Required));
    }

    #[test]
    fn inspect_refuses_a_fifo_and_a_symlink_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fifo = root.join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(read_path(&fifo.to_string_lossy()).is_err());
        std::fs::write(root.join("f"), "hi").unwrap();
        assert!(matches!(
            read_path(&root.join("f").to_string_lossy()),
            Ok(Inspected::File(b)) if b == b"hi"
        ));
        // A path swapped for a symlink after resolution is not followed.
        std::os::unix::fs::symlink(root.join("f"), root.join("l")).unwrap();
        assert!(read_path(&root.join("l").to_string_lossy()).is_err());
    }
}
